use futures::stream::TryStreamExt;
use log::{info, warn};
use netlink_packet_route::address::{
    AddressAttribute, AddressFlags, AddressHeaderFlags, AddressMessage,
};
use rtnetlink::Handle;
use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use tokio::time::{self, Duration};

use crate::db::DnsUpdater;
use crate::filter::should_skip_v6;
use crate::types::{DEFAULT_TTL, LanPrefix};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RouterIfaceState {
    pub ifindex: u32,
    pub active_prefixes: Vec<LanPrefix>,
    pub router_addrs: HashSet<IpAddr>,
}

/// Deprecated when header/attribute flag is set or preferred lifetime (`ifa_preferred`) is 0.
pub(crate) fn is_addr_deprecated(msg: &AddressMessage) -> bool {
    if msg.header.flags.contains(AddressHeaderFlags::Deprecated) {
        return true;
    }
    for attr in &msg.attributes {
        match attr {
            AddressAttribute::Flags(f) if f.contains(AddressFlags::Deprecated) => return true,
            AddressAttribute::CacheInfo(ci) if ci.ifa_preferred == 0 => return true,
            _ => {}
        }
    }
    false
}

async fn get_iface_addresses(
    handle: &Handle,
    iface: &str,
) -> Result<(u32, Vec<AddressMessage>), String> {
    let mut links = handle.link().get().match_name(iface).execute();
    let link = match links.try_next().await {
        Ok(Some(l)) => l,
        Ok(None) => return Err(format!("interface {iface} not found")),
        Err(e) => return Err(format!("failed to find interface {iface}: {e}")),
    };
    let ifindex = link.header.index;
    let mut addr_stream = handle
        .address()
        .get()
        .set_link_index_filter(ifindex)
        .execute();
    let mut msgs = Vec::new();
    loop {
        match addr_stream.try_next().await {
            Ok(Some(msg)) => msgs.push(msg),
            Ok(None) => break,
            Err(error) => {
                return Err(format!(
                    "failed to enumerate addresses for interface {iface}: {error}"
                ));
            }
        }
    }
    Ok((ifindex, msgs))
}

/// Unified snapshot of the router interface index, active IPv6 LAN prefixes, and
/// non-deprecated router addresses from a single netlink dump.
pub(crate) async fn get_router_iface_state(
    handle: &Handle,
    iface: &str,
    private_subnet_v6: bool,
) -> Result<RouterIfaceState, String> {
    let (ifindex, msgs) = get_iface_addresses(handle, iface).await?;

    let mut active_prefixes = Vec::new();
    let mut router_addrs = HashSet::new();
    for msg in &msgs {
        if is_addr_deprecated(msg) {
            continue;
        }
        let prefix_len = msg.header.prefix_len;
        for attr in &msg.attributes {
            let AddressAttribute::Address(ip) = attr else {
                continue;
            };
            match ip {
                IpAddr::V6(addr) => {
                    if should_skip_v6(addr, private_subnet_v6) {
                        continue;
                    }
                    active_prefixes.push(LanPrefix {
                        addr: *addr,
                        prefix_len,
                    });
                    router_addrs.insert(IpAddr::V6(*addr));
                }
                IpAddr::V4(addr) => {
                    router_addrs.insert(IpAddr::V4(*addr));
                }
            }
        }
    }

    Ok(RouterIfaceState {
        ifindex,
        active_prefixes,
        router_addrs,
    })
}

pub(crate) async fn register_router_ip(
    ip: IpAddr,
    hostname: &str,
    aliases: &[String],
    register_apex: bool,
    updater: &DnsUpdater,
) {
    let names = std::iter::once(hostname).chain(aliases.iter().map(String::as_str));
    match ip {
        IpAddr::V6(addr) => {
            for name in names {
                match updater.upsert_aaaa(name, addr, DEFAULT_TTL).await {
                    Ok(()) => info!("registered router {name} AAAA {addr}"),
                    Err(e) => {
                        warn!("failed to register router AAAA {addr} for {name}: {e}");
                    }
                }
            }
            if register_apex && let Err(e) = updater.upsert_apex_aaaa(addr, DEFAULT_TTL).await {
                warn!("failed to register zone apex AAAA for {addr}: {e}");
            }
            if let Err(e) = updater.upsert_ptr(ip, hostname, DEFAULT_TTL).await {
                warn!("failed to register router PTR for {addr}: {e}");
            }
        }
        IpAddr::V4(addr) => {
            for name in names {
                match updater.upsert_a(name, addr, DEFAULT_TTL).await {
                    Ok(()) => info!("registered router {name} A {addr}"),
                    Err(e) => {
                        warn!("failed to register router A {addr} for {name}: {e}");
                    }
                }
            }
            if register_apex && let Err(e) = updater.upsert_apex_a(addr, DEFAULT_TTL).await {
                warn!("failed to register zone apex A for {addr}: {e}");
            }
            if let Err(e) = updater.upsert_ptr(ip, hostname, DEFAULT_TTL).await {
                warn!("failed to register router PTR for {addr}: {e}");
            }
        }
    }
}

pub(crate) async fn delete_router_ip(
    ip: IpAddr,
    hostname: &str,
    aliases: &[String],
    register_apex: bool,
    updater: &DnsUpdater,
) {
    let names = std::iter::once(hostname).chain(aliases.iter().map(String::as_str));
    match ip {
        IpAddr::V6(addr) => {
            for name in names {
                match updater.delete_aaaa(name, addr).await {
                    Ok(()) => info!("removed router {name} AAAA {addr}"),
                    Err(e) => {
                        warn!("failed to remove router AAAA {addr} for {name}: {e}");
                    }
                }
            }
            if register_apex && let Err(e) = updater.delete_apex_aaaa(addr).await {
                warn!("failed to remove zone apex AAAA for {addr}: {e}");
            }
            if let Err(e) = updater.delete_ptr_if_target(ip, hostname).await {
                warn!("failed to remove router PTR for {addr}: {e}");
            }
        }
        IpAddr::V4(addr) => {
            for name in names {
                match updater.delete_a(name, addr).await {
                    Ok(()) => info!("removed router {name} A {addr}"),
                    Err(e) => {
                        warn!("failed to remove router A {addr} for {name}: {e}");
                    }
                }
            }
            if register_apex && let Err(e) = updater.delete_apex_a(addr).await {
                warn!("failed to remove zone apex A for {addr}: {e}");
            }
            if let Err(e) = updater.delete_ptr_if_target(ip, hostname).await {
                warn!("failed to remove router PTR for {addr}: {e}");
            }
        }
    }
}

/// Blocks until TCP connect succeeds, retrying every 2s; call before DNS updates.
pub(crate) async fn wait_for_dns_server(addr: SocketAddr) {
    use tokio::net::TcpStream;
    loop {
        match TcpStream::connect(addr).await {
            Ok(_) => {
                info!("DNS server at {addr} is reachable, proceeding");
                return;
            }
            Err(e) => {
                warn!("DNS server at {addr} not ready ({e}), retrying in 2s...");
                time::sleep(Duration::from_secs(2)).await;
            }
        }
    }
}
