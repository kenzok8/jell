use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::{Duration, Instant};

use anyhow::Context;
use log::{debug, info, trace, warn};
use netlink_packet_route::neighbour::NeighbourMessage;
use netlink_packet_route::neighbour::{NeighbourAddress, NeighbourAttribute, NeighbourState};
use netlink_packet_route::route::RouteType;
use rtnetlink::new_connection;
use tokio::sync::mpsc;
use tokio::time;

use clap::Parser;
use cli::Cli;
use hickory_proto::rr::Name;
use hickory_proto::rr::TSigner;
use hickory_proto::rr::rdata::tsig::TsigAlgorithm;
use observer::{NeighbourEvent, Observer};

mod cli;
mod db;
mod filter;
mod iface;
mod keepalive;
mod observer;
mod op;
mod probe;
mod reconcile;
mod status;
mod types;

use filter::{
    if_ipv4_in_private_subnet, if_ipv6_in_private_subnet, ipv6_passes_active_prefix, should_skip_v6,
};
use iface::{
    RouterIfaceState, delete_router_ip, get_router_iface_state, register_router_ip,
    wait_for_dns_server,
};
use probe::{ProbeFailures, Prober, run_probe_scheduler};
use reconcile::{
    do_delete_dns, prefers_new_ula, process_new_neigh, prune_renamed, prune_ula_for_host,
    reconcile_dns, ula_at_limit,
};
use types::{HostIpMap, Neigh, ObservedMac, RegisteredEntry, format_mac, stable_jitter_offset};

#[must_use = "predicate result is discarded"]
fn should_skip_route_type(route_type: RouteType) -> bool {
    matches!(
        route_type,
        RouteType::Multicast | RouteType::Broadcast | RouteType::Local
    )
}

#[must_use = "predicate result is discarded"]
fn should_skip_neigh(neigh: &Neigh) -> bool {
    should_skip_route_type(neigh.kind)
}

#[must_use = "predicate result is discarded"]
fn is_failed_state(state: NeighbourState) -> bool {
    matches!(state, NeighbourState::Failed)
}

#[must_use = "predicate result is discarded"]
fn needs_discovery_probe(state: NeighbourState) -> bool {
    matches!(
        state,
        NeighbourState::Stale | NeighbourState::Delay | NeighbourState::Probe
    )
}

/// Only REACHABLE states are published (awake-device DNS policy).
#[must_use = "predicate result is discarded"]
fn should_publish_state(state: NeighbourState) -> bool {
    state == NeighbourState::Reachable
}

/// IP-only fallback is used only when the event carries no MAC (FAILED may omit lladdr);
/// a non-empty unmatched MAC returns `None`.
fn remove_registered_key(
    registered: &mut HostIpMap<RegisteredEntry>,
    leases: &HashMap<[u8; 6], String>,
    mac: ObservedMac,
    ip: IpAddr,
) -> Option<((String, IpAddr), RegisteredEntry)> {
    if let Some(mac) = mac.bytes()
        && let Some(hostname) = leases.get(&mac)
        && let Some(removed) = registered.remove_entry(hostname.as_str(), ip)
    {
        return Some(removed);
    }
    match mac {
        ObservedMac::Empty => registered.remove_first_entry_by_ip(ip, |_| true),
        ObservedMac::Bytes(mac) => {
            registered.remove_first_entry_by_ip(ip, |entry| entry.mac == mac)
        }
        ObservedMac::Invalid => None,
    }
}

fn extract_displaced_records(
    registered: &mut HostIpMap<RegisteredEntry>,
    leases: &HashMap<[u8; 6], String>,
    neigh: &Neigh,
) -> Vec<((String, IpAddr), RegisteredEntry)> {
    let Some(mac) = neigh.mac.valid_unicast() else {
        return Vec::new();
    };
    let owner_hostname = leases.get(&mac).map(String::as_str);
    registered.extract_if(|host, addr, entry| {
        addr == neigh.inet
            && entry.ifindex == neigh.ifindex
            && entry.mac != mac
            && owner_hostname != Some(host)
    })
}

/// Must run only after the new owner's record is registered so failed updates cannot remove it.
async fn delete_displaced_records(
    registered: &mut HostIpMap<RegisteredEntry>,
    leases: &HashMap<[u8; 6], String>,
    neigh: &Neigh,
    updater: &db::DnsUpdater,
) {
    for (key, entry) in extract_displaced_records(registered, leases, neigh) {
        if !reconcile::delete_owned_record(&key.0, neigh.inet, updater).await {
            registered.insert(key, entry);
        }
    }
}

/// Valid CIDR prefix lengths are 0..=32; host bits need not be zero.
fn parse_ipv4_cidr(s: &str) -> anyhow::Result<(Ipv4Addr, u8)> {
    let (addr_str, prefix_str) = s.split_once('/').ok_or_else(|| {
        anyhow::anyhow!(
            "invalid --ptr-ipv4-subnet \"{s}\": expected CIDR notation like \"192.168.3.0/24\""
        )
    })?;
    let addr: Ipv4Addr = addr_str.parse().map_err(|_| {
        anyhow::anyhow!(
            "invalid --ptr-ipv4-subnet \"{s}\": \"{addr_str}\" is not a valid IPv4 address"
        )
    })?;
    let prefix_len: u8 = prefix_str.parse().map_err(|_| {
        anyhow::anyhow!("invalid --ptr-ipv4-subnet \"{s}\": prefix length must be 0-32")
    })?;
    if prefix_len > 32 {
        anyhow::bail!("invalid --ptr-ipv4-subnet \"{s}\": prefix length {prefix_len} > 32");
    }
    Ok((addr, prefix_len))
}

/// Leftmost FQDN label only: 1..=63 ASCII alnum/hyphen chars, no leading/trailing '-'.
#[must_use = "normalized label is discarded"]
fn normalize_dns_label(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('.');
    let label = trimmed.split('.').next().unwrap_or_default();
    if label.is_empty() || label.len() > 63 {
        return None;
    }
    if label.starts_with('-') || label.ends_with('-') {
        return None;
    }
    if !label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return None;
    }
    Some(label.to_ascii_lowercase())
}

fn normalize_router_aliases(
    hostname: &str,
    raw_aliases: &[String],
    mut on_invalid: impl FnMut(&str),
) -> Vec<String> {
    let mut aliases: Vec<String> = Vec::new();
    for raw_alias in raw_aliases {
        let Some(alias) = normalize_dns_label(raw_alias) else {
            on_invalid(raw_alias.as_str());
            continue;
        };
        if alias == hostname || aliases.contains(&alias) {
            continue;
        }
        aliases.push(alias);
    }
    aliases
}

/// `interval` 0 (probing disabled) returns a far-future sentinel so the probe never fires.
fn initial_next_probe_due(now: Instant, mac: [u8; 6], ip: IpAddr, interval: u64) -> Instant {
    if interval == 0 {
        return now + Duration::from_secs(365 * 24 * 3600);
    }
    now + stable_jitter_offset(mac, ip, interval)
}

/// `None` (timer disabled) awaits forever instead of ticking.
async fn option_tick(timer: &mut Option<time::Interval>) {
    match timer {
        Some(t) => {
            t.tick().await;
        }
        None => std::future::pending().await,
    }
}

/// `None` (task absent) awaits forever so the select branch never completes.
async fn option_join<T>(
    task: &mut Option<tokio::task::JoinHandle<T>>,
) -> Result<T, tokio::task::JoinError> {
    match task {
        Some(task) => task.await,
        None => std::future::pending().await,
    }
}

/// On timeout the in-flight ubus call is still awaited, so only one refresh runs at a time.
const LEASE_REFRESH_TIMEOUT: Duration = Duration::from_secs(5);

async fn refresh_leases() -> Result<op::Leases, String> {
    let mut task = tokio::task::spawn_blocking(op::get_lease);
    match tokio::time::timeout(LEASE_REFRESH_TIMEOUT, &mut task).await {
        Ok(Ok(Ok(leases))) => Ok(leases),
        Ok(Ok(Err(error))) => Err(error),
        Ok(Err(error)) => Err(format!("DHCP lease refresh task failed: {error}")),
        Err(_) => {
            warn!("DHCP lease refresh timed out after 5s; waiting for the in-flight ubus call");
            match task.await {
                Ok(Ok(leases)) => Ok(leases),
                Ok(Err(error)) => Err(error),
                Err(error) => Err(format!(
                    "DHCP lease refresh task failed after timeout: {error}"
                )),
            }
        }
    }
}

async fn load_initial_leases() -> op::Leases {
    const LOAD_TIMEOUT: Duration = Duration::from_secs(30);
    const RETRY_INTERVAL: Duration = Duration::from_secs(2);

    let deadline = Instant::now() + LOAD_TIMEOUT;
    let mut attempt: u32 = 0;
    loop {
        if Instant::now() >= deadline {
            break;
        }
        attempt = attempt.saturating_add(1);
        match tokio::task::spawn_blocking(op::get_lease).await {
            Ok(Ok(leases)) => {
                info!(
                    "loaded {} DHCP leases after {} attempt(s)",
                    leases.hostnames.len(),
                    attempt
                );
                return leases;
            }
            Ok(Err(e)) => {
                warn!("failed to load DHCP leases (attempt {attempt}): {e}");
            }
            Err(e) => {
                warn!("DHCP lease task failed (attempt {attempt}): {e}");
            }
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining <= RETRY_INTERVAL {
            break;
        }
        tokio::time::sleep(remaining.min(RETRY_INTERVAL)).await;
    }
    warn!("no DHCP leases after {attempt} attempt(s); starting with an empty table");
    op::Leases::default()
}

/// Absent MAC is kept only if no refreshed MAC reuses its hostname and it is still referenced.
#[must_use = "predicate result is discarded"]
fn lease_mapping_is_retained(
    mac: [u8; 6],
    hostname: &str,
    new_leases: &HashMap<[u8; 6], String>,
    registered: &HostIpMap<RegisteredEntry>,
    last_axfr_hostnames: &HashSet<String>,
) -> bool {
    if new_leases.contains_key(&mac) {
        return true;
    }
    if new_leases.values().any(|current| current == hostname) {
        return false;
    }
    let hostname_registered = registered
        .iter()
        .any(|((registered_hostname, _), _)| registered_hostname == hostname);
    hostname_registered || last_axfr_hostnames.contains(hostname)
}

/// Prunes retained MACs before merging (only for a non-empty refresh with probing enabled);
/// old MACs not yet re-leased survive so a DHCP server restart loses no mappings.
fn merge_refreshed_leases(
    leases: &mut HashMap<[u8; 6], String>,
    new_leases: HashMap<[u8; 6], String>,
    registered: &HostIpMap<RegisteredEntry>,
    last_axfr_hostnames: &HashSet<String>,
    probe_interval: u64,
) {
    if !new_leases.is_empty() && probe_interval > 0 {
        leases.retain(|mac, hostname| {
            lease_mapping_is_retained(*mac, hostname, &new_leases, registered, last_axfr_hostnames)
        });
    }
    for (mac, hostname) in new_leases {
        match leases.entry(mac) {
            Entry::Occupied(mut occupied) => {
                if occupied.get() != &hostname {
                    occupied.insert(hostname);
                }
            }
            Entry::Vacant(vacant) => {
                vacant.insert(hostname);
            }
        }
    }
}

/// Applies a completed DHCP lease refresh. When `new.hostnames` is empty while
/// `leases` is non-empty (suspected DHCP server restart), both `leases` and
/// `preferred_v6` are preserved; otherwise `preferred_v6` is replaced unconditionally
/// so expired DHCPv6 leases are cleared.
fn apply_refreshed_leases(
    leases: &mut HashMap<[u8; 6], String>,
    preferred_v6: &mut HashMap<[u8; 6], Ipv6Addr>,
    new: op::Leases,
    registered: &HostIpMap<RegisteredEntry>,
    last_axfr_hostnames: &HashSet<String>,
    probe_interval: u64,
) {
    let new_leases = new.hostnames;
    if new_leases.is_empty() && !leases.is_empty() {
        warn!(
            "DHCP lease table is empty (server restart?); \
             keeping previous {} leases",
            leases.len()
        );
        return;
    }
    *preferred_v6 = new.preferred_v6;
    let old_count = leases.len();
    let new_count = new_leases.len();
    merge_refreshed_leases(
        leases,
        new_leases,
        registered,
        last_axfr_hostnames,
        probe_interval,
    );
    debug!(
        "refreshed DHCP leases: {} from ubus, {} total (had {})",
        new_count,
        leases.len(),
        old_count
    );
}

/// Only ULA is capped; at `max_ula_per_host` the registered address is kept unless the new
/// one is DHCPv6-preferred, preventing swap churn on repeated REACHABLE events.
fn admits_new_record(
    neigh: &Neigh,
    registered: &HostIpMap<RegisteredEntry>,
    preferred_v6: &HashMap<[u8; 6], Ipv6Addr>,
    max_ula_per_host: usize,
) -> bool {
    let IpAddr::V6(addr) = neigh.inet else {
        return true;
    };
    if !if_ipv6_in_private_subnet(&addr) {
        return true;
    }
    let Some(mac) = neigh.mac.bytes() else {
        return true;
    };
    !ula_at_limit(registered, mac, max_ula_per_host)
        || prefers_new_ula(mac, addr, registered, preferred_v6)
}

/// DNS update runs first: a failure leaves `registered` and existing ULA records untouched.
/// Caller must ensure the key is absent from `registered`; returns whether registered.
#[allow(
    clippy::too_many_arguments,
    reason = "single registration entry point threads shared daemon state"
)]
async fn try_register_neigh(
    neigh: &Neigh,
    hostname: &str,
    registered: &mut HostIpMap<RegisteredEntry>,
    leases: &HashMap<[u8; 6], String>,
    updater: &db::DnsUpdater,
    max_ula_per_host: usize,
    private_subnet_v6: bool,
    probe_interval: u64,
) -> bool {
    // max_ula_per_host == 0 disables ULA publishing entirely.
    if max_ula_per_host == 0
        && let IpAddr::V6(addr) = neigh.inet
        && if_ipv6_in_private_subnet(&addr)
    {
        trace!("ULA publish disabled (max_ula_per_host=0) for host {hostname}");
        return false;
    }

    let Some(mac) = neigh.mac.bytes() else {
        trace!("no lease for mac {}, skipping DNS update", neigh.mac);
        return false;
    };
    if !process_new_neigh(neigh, updater, leases, private_subnet_v6).await {
        return false;
    }

    let now = Instant::now();
    registered.insert(
        (hostname.to_owned(), neigh.inet),
        RegisteredEntry {
            mac,
            last_confirmed: neigh.observed_at,
            next_probe_due: initial_next_probe_due(now, mac, neigh.inet, probe_interval),
            ifindex: neigh.ifindex,
        },
    );

    // Enforce the ULA limit only after publish so a failed update cannot evict an existing ULA.
    if let IpAddr::V6(addr) = neigh.inet
        && if_ipv6_in_private_subnet(&addr)
    {
        prune_ula_for_host(
            mac,
            max_ula_per_host,
            (hostname, neigh.inet),
            registered,
            updater,
        )
        .await;
    }
    true
}

fn parse_neighbour_message(neigh: &NeighbourMessage, private_subnet_v4: bool) -> Option<Neigh> {
    parse_neighbour_message_for_state(neigh, private_subnet_v4, neigh.header.state)
}

/// Treats deletions as FAILED so entries removed without lladdr still match by IP.
fn parse_deleted_neighbour_message(
    neigh: &NeighbourMessage,
    private_subnet_v4: bool,
) -> Option<Neigh> {
    parse_neighbour_message_for_state(neigh, private_subnet_v4, NeighbourState::Failed)
}

fn parse_neighbour_message_for_state(
    neigh: &NeighbourMessage,
    private_subnet_v4: bool,
    state: NeighbourState,
) -> Option<Neigh> {
    if matches!(state, NeighbourState::Permanent | NeighbourState::Noarp) {
        return None;
    }

    let addr: IpAddr = neigh.attributes.iter().find_map(|attr| match attr {
        NeighbourAttribute::Destination(NeighbourAddress::Inet(ip)) => Some(IpAddr::V4(*ip)),
        NeighbourAttribute::Destination(NeighbourAddress::Inet6(ip)) => Some(IpAddr::V6(*ip)),
        _ => None,
    })?;

    // Link-local IPv6 is interface-scoped and never published.
    if matches!(addr, IpAddr::V6(ip) if filter::is_link_local_ipv6(&ip)) {
        return None;
    }

    // IPv4 private-subnet filter stays here (keepalive has no IPv4 GUA concept).
    if let IpAddr::V4(ipv4) = addr
        && private_subnet_v4
        && !if_ipv4_in_private_subnet(ipv4)
    {
        return None;
    }

    let kind = neigh.header.kind;
    let ifindex = neigh.header.ifindex;

    let mac = neigh.attributes.iter().find_map(|attr| match attr {
        NeighbourAttribute::LinkLayerAddress(mac) => Some(ObservedMac::from_raw(mac)),
        _ => None,
    });

    // FAILED events may arrive without lladdr; allow empty MAC for IP-only cleanup.
    let mac = match mac {
        Some(mac) => mac,
        None if matches!(state, NeighbourState::Failed) => ObservedMac::Empty,
        None => return None,
    };

    // Reject empty or all-zero MACs for non-FAILED states (router/incomplete entries).
    if !matches!(state, NeighbourState::Failed)
        && (mac.is_empty() || mac == ObservedMac::Bytes([0; 6]))
    {
        return None;
    }

    Some(Neigh {
        ifindex,
        state,
        kind,
        inet: addr,
        mac,
        observed_at: Instant::now(),
    })
}

fn cached_neighbours(observer: &Observer, private_subnet_v4: bool) -> Option<Vec<Neigh>> {
    observer.map_snapshot(|entries| {
        entries
            .values()
            .filter_map(|entry| {
                let mut neigh = parse_neighbour_message(&entry.message, private_subnet_v4)?;
                neigh.observed_at = entry.observed_at;
                (!should_skip_neigh(&neigh)).then_some(neigh)
            })
            .collect()
    })
}

fn status_registered(
    registered: &HostIpMap<RegisteredEntry>,
    now: Instant,
    probe_interval: u64,
) -> serde_json::Value {
    let mut rows: Vec<(&str, IpAddr, &RegisteredEntry)> = registered
        .iter()
        .map(|((hostname, ip), entry)| (hostname, ip, entry))
        .collect();
    rows.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
    let entries: Vec<_> = rows
        .into_iter()
        .map(|(hostname, ip, entry)| {
            let next_probe_in_secs = (probe_interval > 0).then(|| {
                entry
                    .next_probe_due
                    .saturating_duration_since(now)
                    .as_secs()
            });
            serde_json::json!({
                "hostname": hostname,
                "ip": ip,
                "mac": format_mac(&entry.mac),
                "ifindex": entry.ifindex,
                "last_confirmed_ago_secs": now
                    .saturating_duration_since(entry.last_confirmed)
                    .as_secs(),
                "next_probe_in_secs": next_probe_in_secs,
            })
        })
        .collect();
    serde_json::json!({
        "count": entries.len(),
        "entries": entries,
    })
}

fn status_leases(
    leases: &HashMap<[u8; 6], String>,
    preferred_v6: &HashMap<[u8; 6], Ipv6Addr>,
) -> serde_json::Value {
    let mut hostnames: Vec<_> = leases.iter().collect();
    hostnames.sort();
    let hostname_entries: Vec<_> = hostnames
        .into_iter()
        .map(|(mac, hostname)| {
            serde_json::json!({
                "mac": format_mac(mac),
                "hostname": hostname,
            })
        })
        .collect();
    let mut preferred: Vec<_> = preferred_v6.iter().collect();
    preferred.sort();
    let preferred_entries: Vec<_> = preferred
        .into_iter()
        .map(|(mac, addr)| {
            serde_json::json!({
                "mac": format_mac(mac),
                "addr": addr,
            })
        })
        .collect();
    serde_json::json!({
        "hostnames_count": hostname_entries.len(),
        "hostnames": hostname_entries,
        "preferred_v6_count": preferred_entries.len(),
        "preferred_v6": preferred_entries,
    })
}

fn status_keepalive(enabled: bool, managed: &keepalive::Managed) -> serde_json::Value {
    let snapshot = managed.snapshot();
    let candidates: Vec<_> = snapshot
        .candidates
        .into_iter()
        .map(|candidate| {
            serde_json::json!({
                "ip": candidate.ip,
                "mac": format_mac(&candidate.mac),
                "state": candidate.state.map(|state| state.to_string()),
                "last_confirmed_ago_secs": candidate.last_confirmed_ago_secs,
                "attempts": candidate.attempts,
            })
        })
        .collect();
    serde_json::json!({
        "enabled": enabled,
        "active": snapshot.active,
        "ifindex": snapshot.ifindex,
        "candidates_count": candidates.len(),
        "candidates": candidates,
        "tombstones_count": snapshot.tombstones_count,
    })
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let args = Cli::parse();

    env_logger::Builder::new()
        .filter_level(args.log_level.parse().map_err(|_| {
            anyhow::anyhow!("invalid log level (use: error, warn, info, debug, trace)")
        })?)
        // Newer kernels may send NLA data unknown to netlink_packet_route; suppress its warnings.
        .filter_module("netlink_packet_route", log::LevelFilter::Error)
        .format_timestamp_secs()
        .init();

    if args.status {
        let snapshot = status::query(&args.status_socket).await?;
        println!("{}", serde_json::to_string_pretty(&snapshot)?);
        return Ok(());
    }
    let started_at = Instant::now();

    let observer = Observer::new();
    let mut observer_task = tokio::spawn(observer.clone().run());
    let mut neighbour_events = observer.subscribe();
    let private_subnet_v4 = args.private_subnet_v4;
    let private_subnet_v6 = !args.publish_gua;
    let keepalive_enabled = (args.keepalive_gua || args.keepalive_ula)
        && args.keepalive_interval > 0
        && args.keepalive_per_host > 0;
    let managed = keepalive::Managed::default();
    let mut keepalive_task = keepalive_enabled.then(|| {
        tokio::spawn(keepalive::run(
            keepalive::Config {
                iface: args.router_iface.clone(),
                interval_secs: args.keepalive_interval,
                per_host: args.keepalive_per_host,
                retention_secs: args.keepalive_retention,
                track_gua: args.keepalive_gua,
                track_ula: args.keepalive_ula,
            },
            observer.clone(),
            managed.clone(),
        ))
    });
    let max_ula_per_host = args.max_ula_per_host;
    let probe_interval = args.probe_interval;

    let zone = Name::from_ascii(&args.zone)
        .map_err(|error| anyhow::anyhow!("invalid zone name: {error}"))?;
    let key_data = tokio::fs::read(&args.key_file)
        .await
        .with_context(|| format!("failed to read TSIG key file {}", args.key_file.display()))?;
    let key_name = Name::from_ascii(&args.key_name)
        .map_err(|error| anyhow::anyhow!("invalid TSIG key name: {error}"))?;
    let signer = TSigner::new(key_data, TsigAlgorithm::HmacSha256, key_name, 300)
        .map_err(|error| anyhow::anyhow!("invalid TSIG key: {error}"))?;

    let ipv4_ptr_subnets: Vec<(Ipv4Addr, u8)> = args
        .ptr_ipv4_subnet
        .iter()
        .map(|s| parse_ipv4_cidr(s))
        .collect::<anyhow::Result<_>>()?;

    let updater = db::DnsUpdater::new(args.dns_server, zone, signer)
        .with_ptr_zones(&ipv4_ptr_subnets, args.ptr_ula);

    let mut prober = Prober::new()?;
    let mut probe_failures = ProbeFailures::default();

    wait_for_dns_server(args.dns_server).await;

    let (connection, handle, _) = new_connection()?;

    let mut rtnetlink_task = tokio::spawn(connection);

    let raw_router_hostname = tokio::fs::read_to_string("/proc/sys/kernel/hostname")
        .await
        .unwrap_or_default();
    let router_hostname: Option<String> = normalize_dns_label(&raw_router_hostname);
    let router_aliases: Vec<String> = if let Some(ref hostname) = router_hostname {
        normalize_router_aliases(hostname, args.router_alias.as_slice(), |raw| {
            warn!("ignoring invalid --router-alias {raw:?}: not a valid DNS label or FQDN");
        })
    } else {
        warn!("could not read a valid router hostname from /proc/sys/kernel/hostname");
        Vec::new()
    };

    let RouterIfaceState {
        ifindex: mut router_ifindex,
        mut active_prefixes,
        mut router_addrs,
    } = get_router_iface_state(&handle, &args.router_iface, private_subnet_v6)
        .await
        .unwrap_or_else(|e| {
            warn!(
                "could not read interface state for {}: {}, using empty fallback",
                args.router_iface, e
            );
            RouterIfaceState::default()
        });

    if let Some(ref hostname) = router_hostname {
        for &ip in &router_addrs {
            register_router_ip(ip, hostname, &router_aliases, args.zone_apex, &updater).await;
        }
    }

    let initial_leases = load_initial_leases().await;
    let mut leases: HashMap<[u8; 6], String> = initial_leases.hostnames;
    let mut preferred_v6: HashMap<[u8; 6], Ipv6Addr> = initial_leases.preferred_v6;

    let mut registered: HostIpMap<RegisteredEntry> = HostIpMap::new();
    let mut dns_orphan_since: HostIpMap<Instant> = HostIpMap::new();
    let mut last_axfr_hostnames: HashSet<String> = HashSet::new();

    if active_prefixes.is_empty() {
        warn!(
            "no active IPv6 prefixes found on {}, neighbour prefix-filtering disabled",
            args.router_iface
        );
    } else {
        info!(
            "active LAN IPv6 prefixes: {}",
            active_prefixes
                .iter()
                .map(|p| format!("{}/{}", p.addr, p.prefix_len))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    let (status_sender, mut status_requests) =
        mpsc::channel::<status::StatusRequest>(status::REQUEST_QUEUE_CAPACITY);
    let mut status_listener =
        match status::start_listener(&args.status_socket, status_sender.clone()).await {
            Ok(listener) => Some(listener),
            Err(error) => {
                warn!(
                    "status socket {} unavailable: {error}",
                    args.status_socket.display()
                );
                None
            }
        };
    // Retain a sender so a failed bind leaves the channel open and the select branch idle.
    let _status_sender = status_sender;

    let mut scheduler_tick = time::interval(Duration::from_secs(1));
    scheduler_tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    // Skip the immediate first tick (consistent with other timers).
    scheduler_tick.tick().await;

    let mut probe_timer: Option<time::Interval> =
        (probe_interval > 0).then(|| time::interval(Duration::from_secs(probe_interval)));
    if let Some(ref mut t) = probe_timer {
        t.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        // Skip immediate tick; first probe after one interval.
        t.tick().await;
    }

    let mut lease_refresh_timer = time::interval(Duration::from_secs(60));
    lease_refresh_timer.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    lease_refresh_timer.tick().await;
    let mut lease_refresh_task: Option<tokio::task::JoinHandle<Result<op::Leases, String>>> = None;

    loop {
        tokio::select! {
            result = &mut rtnetlink_task => {
                return Err(anyhow::anyhow!("rtnetlink request connection stopped: {result:?}"));
            }
            result = &mut observer_task => {
                return Err(anyhow::anyhow!("neighbour observer stopped: {result:?}"));
            }
            result = option_join(&mut keepalive_task) => {
                return Err(anyhow::anyhow!("GUA/ULA keepalive task stopped: {result:?}"));
            }
            event = neighbour_events.next() => {
                let (event, observed_at, _, first_seen) = event.map_err(anyhow::Error::msg)?;
                {
                    match event {
                        NeighbourEvent::New(observed) => {
                            let Some(mut neigh) =
                                parse_neighbour_message(&observed.message, private_subnet_v4)
                            else {
                                continue;
                            };
                            neigh.observed_at = observed_at;
                            if should_skip_neigh(&neigh) {
                                continue;
                            }

                            // Skip IPv6 outside active LAN prefixes and prune stale entries.
                            if let IpAddr::V6(addr) = neigh.inet
                                && !ipv6_passes_active_prefix(addr, &active_prefixes) {
                                    trace!(
                                        "event: skipping {addr} -- not in any active LAN prefix"
                                    );
                                    if let Some((key, entry)) = remove_registered_key(
                                        &mut registered,
                                        &leases,
                                        neigh.mac,
                                        neigh.inet,
                                    ) && !do_delete_dns(&key.0, neigh.inet, &updater).await
                                    {
                                        registered.insert(key, entry);
                                    }

                                    continue;
                                }

                            if let IpAddr::V6(addr) = neigh.inet
                                && should_skip_v6(&addr, private_subnet_v6)
                            {
                                continue;
                            }

                            if first_seen
                                && needs_discovery_probe(neigh.state)
                                && let Some(mac) = neigh.mac.valid_unicast()
                            {
                                let skip_keepalive = matches!(
                                    neigh.inet,
                                    IpAddr::V6(addr) if managed.handles(neigh.ifindex, addr, mac)
                                );
                                if !skip_keepalive {
                                    let result = probe::probe_known_neighbour(
                                        &handle,
                                        neigh.ifindex,
                                        neigh.inet,
                                        mac,
                                        Some(neigh.state),
                                    )
                                    .await;
                                    probe_failures.report(neigh.inet, &result);
                                }
                            }

                            if is_failed_state(neigh.state) {
                                if let Some((key, entry)) = remove_registered_key(
                                    &mut registered,
                                    &leases,
                                    neigh.mac,
                                    neigh.inet,
                                ) {
                                    info!("FAILED: removing {} -> {}", key.0, neigh.inet);
                                    if !do_delete_dns(&key.0, neigh.inet, &updater).await {
                                        registered.insert(key, entry);
                                    }
                                }
                                continue;
                            }

                            if should_publish_state(neigh.state) {
                                let lease = neigh
                                    .mac
                                    .bytes()
                                    .and_then(|mac| leases.get(&mac).map(|hostname| (mac, hostname)));
                                if let Some((mac, hostname)) = lease {
                                    let mut owner_registered = false;
                                    if let Some(entry) = registered.get_mut(hostname, neigh.inet) {
                                        entry.last_confirmed = neigh.observed_at;
                                        entry.ifindex = neigh.ifindex;
                                        entry.mac = mac;
                                        owner_registered = true;
                                    } else {
                                        trace!("New neighbour: {neigh:?}");
                                        if admits_new_record(
                                            &neigh,
                                            &registered,
                                            &preferred_v6,
                                            max_ula_per_host,
                                        ) {
                                            owner_registered = try_register_neigh(
                                                &neigh,
                                                hostname,
                                                &mut registered,
                                                &leases,
                                                &updater,
                                                max_ula_per_host,
                                                private_subnet_v6,
                                                probe_interval,
                                            )
                                            .await;
                                        } else {
                                            trace!(
                                                "event: host {hostname} already at ULA limit ({max_ula_per_host}), \
                                                 keeping registered address over {}",
                                                neigh.inet
                                            );
                                        }
                                    }
                                    if owner_registered {
                                        delete_displaced_records(
                                            &mut registered,
                                            &leases,
                                            &neigh,
                                            &updater,
                                        )
                                        .await;
                                    }
                                } else {
                                    trace!("no lease for mac {}, skipping DNS update", neigh.mac);
                                }
                            } else if matches!(
                                neigh.state,
                                NeighbourState::Stale
                                    | NeighbourState::Delay
                                    | NeighbourState::Probe
                            ) && let Some(mac) = neigh.mac.bytes()
                                && let Some(hostname) = leases.get(&mac)
                                && let Some(entry) = registered.get_mut(hostname, neigh.inet)
                            {
                                entry.ifindex = neigh.ifindex;
                                entry.mac = mac;
                            }
                        }
                        NeighbourEvent::Del(observed) => {
                            let Some(neigh) =
                                parse_deleted_neighbour_message(&observed.message, private_subnet_v4)
                            else {
                                continue;
                            };
                            if should_skip_neigh(&neigh) {
                                continue;
                            }

                            trace!("Del neighbour: {neigh:?}");
                            if let Some((key, entry)) = remove_registered_key(
                                &mut registered,
                                &leases,
                                neigh.mac,
                                neigh.inet,
                            ) && !do_delete_dns(&key.0, neigh.inet, &updater).await
                            {
                                registered.insert(key, entry);
                            }
                        }
                    }
                }
            }
            _ = scheduler_tick.tick() => {
                prober.drain_replies(128);
                let sent = run_probe_scheduler(
                    &handle,
                    &mut registered,
                    probe_interval,
                    &managed,
                    &observer,
                    &mut probe_failures,
                )
                .await;
                if sent > 0 {
                    trace!("scheduler: sent {sent} probes");
                }
            }
            () = option_tick(&mut probe_timer) => {
                let grace_period = Duration::from_secs(probe_interval.saturating_mul(2));
                let neighbours = cached_neighbours(&observer, private_subnet_v4);
                if neighbours.is_none() { continue; }
                let reachable_entries: Option<HashSet<(u32, IpAddr)>> = neighbours
                    .as_ref()
                    .map(|neighbours| {
                        neighbours
                            .iter()
                            .filter(|neigh| should_publish_state(neigh.state))
                            .map(|neigh| (neigh.ifindex, neigh.inet))
                            .collect()
                    });
                let router_identity = router_hostname
                    .as_deref()
                    .map(|hostname| (hostname, &router_addrs));
                let router_records_missing = reconcile_dns(
                    &updater,
                    &mut registered,
                    &leases,
                    &active_prefixes,
                    private_subnet_v4,
                    private_subnet_v6,
                    &mut prober,
                    &handle,
                    &observer,
                    &mut probe_failures,
                    router_ifindex,
                    &mut dns_orphan_since,
                    grace_period,
                    &mut last_axfr_hostnames,
                    reachable_entries.as_ref(),
                    router_identity,
                )
                .await;
                if router_records_missing
                    && let Some(ref hostname) = router_hostname
                {
                    info!(
                        "reconcile: router DNS records missing for {hostname}, re-registering {} address(es)",
                        router_addrs.len()
                    );
                    for &ip in &router_addrs {
                        register_router_ip(ip, hostname, &router_aliases, args.zone_apex, &updater)
                            .await;
                    }
                }

                if let Some(neighbours) = neighbours {
                    let all_cached_neighbours: HashSet<(u32, IpAddr)> = neighbours
                        .iter()
                        .map(|n| (n.ifindex, n.inet))
                        .collect();

                    for neigh in &neighbours {
                        if should_skip_neigh(neigh) {
                            continue;
                        }
                        // Catch FAILED entries whose real-time notification was lost.
                        if is_failed_state(neigh.state) {
                            if let Some((key, entry)) = remove_registered_key(
                                &mut registered,
                                &leases,
                                neigh.mac,
                                neigh.inet,
                            ) {
                                info!(
                                    "reconcile neigh: kernel FAILED {} -> {}",
                                    key.0, neigh.inet
                                );
                                if !do_delete_dns(&key.0, neigh.inet, &updater).await {
                                    registered.insert(key, entry);
                                }
                            }
                            continue;
                        }
                        if let IpAddr::V6(addr) = neigh.inet {
                            if !ipv6_passes_active_prefix(addr, &active_prefixes) {
                                continue;
                            }
                            if should_skip_v6(&addr, private_subnet_v6) {
                                continue;
                            }
                        }
                        if !should_publish_state(neigh.state) {
                            continue;
                        }
                        let Some(mac) = neigh.mac.bytes() else {
                            continue;
                        };
                        let Some(hostname) = leases.get(&mac) else {
                            continue;
                        };
                        let mut owner_registered = false;
                        if let Some(entry) = registered.get_mut(hostname, neigh.inet) {
                            entry.last_confirmed = neigh.observed_at;
                            entry.ifindex = neigh.ifindex;
                            entry.mac = mac;
                            owner_registered = true;
                        } else if !admits_new_record(
                            neigh,
                            &registered,
                            &preferred_v6,
                            max_ula_per_host,
                        ) {
                            trace!(
                                "reconcile: host {hostname} already at ULA limit ({max_ula_per_host}), keeping \
                                registered address over {}",
                                neigh.inet
                            );
                        } else {
                            // A REACHABLE kernel entry missing from registered/DNS can follow
                            // a lost netlink event or the startup race; AXFR cannot find it
                            // because there is no DNS record to probe.
                            info!(
                                "reconcile neigh: kernel orphan {} -> {}",
                                hostname, neigh.inet
                            );
                            owner_registered = try_register_neigh(
                                neigh,
                                hostname,
                                &mut registered,
                                &leases,
                                &updater,
                                max_ula_per_host,
                                private_subnet_v6,
                                probe_interval,
                            )
                            .await;
                        }
                        if owner_registered {
                            delete_displaced_records(
                                &mut registered,
                                &leases,
                                neigh,
                                &updater,
                            )
                            .await;
                        }
                    }

                    // Sweep entries absent from the full dump after >2x probe_interval:
                    // catches lost FAILED/GC without racing STALE->REACHABLE transitions.
                    let stale_cutoff = Duration::from_secs(probe_interval.saturating_mul(2));
                    let now = Instant::now();
                    let to_remove = registered.extract_if(|_, ip, entry| {
                        !all_cached_neighbours.contains(&(entry.ifindex, ip))
                            && now.duration_since(entry.last_confirmed) > stale_cutoff
                    });
                    for ((hostname, ip), entry) in to_remove {
                        warn!("reconcile neigh: evicted {hostname} -> {ip}");
                        if !do_delete_dns(&hostname, ip, &updater).await {
                            registered.insert((hostname, ip), entry);
                        }
                    }
                }
            }
            _ = lease_refresh_timer.tick() => {
                match get_router_iface_state(&handle, &args.router_iface, private_subnet_v6).await {
                    Ok(state) => {
                        if state.ifindex != router_ifindex {
                            info!(
                                "router interface {} ifindex changed: {} -> {}",
                                args.router_iface, router_ifindex, state.ifindex
                            );
                        }
                        if state.active_prefixes != active_prefixes {
                            info!(
                                "updated active LAN IPv6 prefixes: {}",
                                if state.active_prefixes.is_empty() {
                                    "none (prefix-filtering disabled)".to_owned()
                                } else {
                                    state
                                        .active_prefixes
                                        .iter()
                                        .map(|p| format!("{}/{}", p.addr, p.prefix_len))
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                }
                            );
                        }
                        router_ifindex = state.ifindex;
                        active_prefixes = state.active_prefixes;
                        if let Some(ref hostname) = router_hostname {
                            for &ip in router_addrs.difference(&state.router_addrs) {
                                delete_router_ip(
                                    ip,
                                    hostname,
                                    &router_aliases,
                                    args.zone_apex,
                                    &updater,
                                )
                                .await;
                            }
                            for &ip in state.router_addrs.difference(&router_addrs) {
                                register_router_ip(
                                    ip,
                                    hostname,
                                    &router_aliases,
                                    args.zone_apex,
                                    &updater,
                                )
                                .await;
                            }
                        }
                        router_addrs = state.router_addrs;
                    }
                    Err(e) => {
                        warn!(
                            "failed to refresh router interface state for {}: {e}",
                            args.router_iface
                        );
                    }
                }
                if lease_refresh_task.is_some() {
                    warn!("DHCP lease refresh still running; skipping this tick");
                } else {
                    lease_refresh_task = Some(tokio::spawn(refresh_leases()));
                }
            }
            result = option_join(&mut lease_refresh_task) => {
                lease_refresh_task = None;
                match result {
                    Ok(Ok(new)) => {
                        apply_refreshed_leases(
                            &mut leases,
                            &mut preferred_v6,
                            new,
                            &registered,
                            &last_axfr_hostnames,
                            probe_interval,
                        );
                        prune_renamed(&mut registered, &leases, &updater).await;
                    }
                    Ok(Err(e)) => warn!("failed to refresh DHCP leases from ubus: {e}"),
                    Err(e) => warn!("DHCP lease refresh task panicked: {e}"),
                }
            }
            request = status_requests.recv() => {
                let Some(responder) = request else {
                    continue;
                };
                let now = Instant::now();
                let active_prefix_cidrs: Vec<String> = active_prefixes
                    .iter()
                    .map(|prefix| format!("{}/{}", prefix.addr, prefix.prefix_len))
                    .collect();
                let snapshot = serde_json::json!({
                    "daemon": {
                        "uptime_secs": started_at.elapsed().as_secs(),
                        "observer_ready": observer.ready(),
                        "zone": args.zone,
                        "router_iface": args.router_iface,
                        "probe_interval": probe_interval,
                        "private_subnet_v4": private_subnet_v4,
                        "private_subnet_v6": private_subnet_v6,
                        "max_ula_per_host": max_ula_per_host,
                        "keepalive_gua": args.keepalive_gua,
                        "keepalive_ula": args.keepalive_ula,
                    },
                    "active_prefixes": active_prefix_cidrs,
                    "registered": status_registered(&registered, now, probe_interval),
                    "leases": status_leases(&leases, &preferred_v6),
                    "keepalive": status_keepalive(keepalive_enabled, &managed),
                });
                let _ = responder.send(snapshot);
            }
            result = async {
                match status_listener.as_mut() {
                    Some(listener) => listener.wait().await,
                    None => std::future::pending().await,
                }
            } => {
                warn!("status socket listener stopped: {result:?}");
                status_listener = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_mac(value: &str) -> [u8; 6] {
        types::parse_mac(value).expect("valid test MAC")
    }

    fn neighbour_message(state: NeighbourState, lladdr: Option<&[u8]>) -> NeighbourMessage {
        let mut msg = NeighbourMessage::default();
        msg.header.ifindex = 3;
        msg.header.state = state;
        msg.attributes
            .push(NeighbourAttribute::Destination(NeighbourAddress::Inet6(
                "2001:db8::1".parse().unwrap(),
            )));
        if let Some(mac) = lladdr {
            msg.attributes
                .push(NeighbourAttribute::LinkLayerAddress(mac.to_vec()));
        }
        msg
    }

    #[test]
    fn parse_neighbour_message_formats_lladdr_and_allows_failed_without_one() {
        let with_mac = neighbour_message(NeighbourState::Reachable, Some(&[2, 0, 0, 0, 0, 1]));
        let neigh =
            parse_neighbour_message(&with_mac, false).expect("reachable neighbour with lladdr");
        assert_eq!(neigh.mac, ObservedMac::Bytes([2, 0, 0, 0, 0, 1]));
        assert_eq!(neigh.inet, IpAddr::V6("2001:db8::1".parse().unwrap()));

        let without_mac = neighbour_message(NeighbourState::Reachable, None);
        assert!(parse_neighbour_message(&without_mac, false).is_none());

        let failed = neighbour_message(NeighbourState::Failed, None);
        let neigh = parse_neighbour_message(&failed, false).expect("FAILED may omit lladdr");
        assert!(neigh.mac.is_empty());
    }

    #[test]
    fn parse_deleted_neighbour_message_applies_failed_semantics_without_copying() {
        let last_known = neighbour_message(NeighbourState::Permanent, None);
        assert!(parse_neighbour_message(&last_known, false).is_none());
        let neigh = parse_deleted_neighbour_message(&last_known, false)
            .expect("deletion treats the last state as FAILED");
        assert_eq!(neigh.state, NeighbourState::Failed);
        assert!(neigh.mac.is_empty());
    }

    #[test]
    fn parse_neighbour_message_rejects_non_ip_destination() {
        let mut msg = NeighbourMessage::default();
        msg.header.ifindex = 3;
        msg.header.state = NeighbourState::Reachable;
        msg.attributes
            .push(NeighbourAttribute::Destination(NeighbourAddress::Other(
                vec![1, 2, 3, 4],
            )));
        msg.attributes
            .push(NeighbourAttribute::LinkLayerAddress(vec![2, 0, 0, 0, 0, 1]));
        assert!(parse_neighbour_message(&msg, false).is_none());
    }

    #[test]
    fn coalesced_new_owner_displaces_only_the_previous_dns_name() {
        let ip: IpAddr = "192.0.2.11".parse().unwrap();
        let now = Instant::now();
        let mut registered = HostIpMap::new();
        for (host, mac) in [("old", "02:00:00:00:00:01"), ("new", "02:00:00:00:00:02")] {
            registered.insert(
                (host.to_owned(), ip),
                RegisteredEntry {
                    mac: test_mac(mac),
                    ifindex: 3,
                    next_probe_due: now,
                    last_confirmed: now,
                },
            );
        }
        let mut neigh = Neigh {
            ifindex: 3,
            mac: "02:00:00:00:00:02".into(),
            inet: ip,
            kind: RouteType::Unicast,
            state: NeighbourState::Reachable,
            observed_at: now,
        };
        let leases = HashMap::from([(test_mac("02:00:00:00:00:02"), "new".into())]);
        neigh.ifindex = 4;
        assert!(extract_displaced_records(&mut registered, &leases, &neigh).is_empty());
        assert!(registered.get("old", ip).is_some());
        assert!(registered.get("new", ip).is_some());

        neigh.ifindex = 3;
        let displaced: Vec<_> = extract_displaced_records(&mut registered, &leases, &neigh)
            .into_iter()
            .map(|((host, addr), _)| (host, addr))
            .collect();
        assert_eq!(displaced, vec![("old".to_string(), ip)]);
        assert!(registered.get("old", ip).is_none());
        assert!(registered.get("new", ip).is_some());
    }

    #[test]
    fn only_reachable_is_published() {
        assert!(should_publish_state(NeighbourState::Reachable));
        for state in [
            NeighbourState::Stale,
            NeighbourState::Delay,
            NeighbourState::Probe,
            NeighbourState::Failed,
        ] {
            assert!(!should_publish_state(state));
        }
    }

    #[test]
    fn repeated_reachable_ula_does_not_churn_dns_for_one_host() {
        fn neigh(ip: &str, mac: &str, at: Instant) -> Neigh {
            Neigh {
                ifindex: 3,
                mac: mac.into(),
                inet: IpAddr::V6(ip.parse().unwrap()),
                kind: RouteType::Unicast,
                state: NeighbourState::Reachable,
                observed_at: at,
            }
        }
        fn entry(mac: &str, at: Instant) -> RegisteredEntry {
            RegisteredEntry {
                mac: test_mac(mac),
                last_confirmed: at,
                next_probe_due: at,
                ifindex: 3,
            }
        }
        const MAC: &str = "02:00:00:00:00:01";
        let now = Instant::now();
        let registered_addr = "fd12:3456:789a::10";
        let other_addr = "fd12:3456:789a::20";
        let preferred_addr = "fd12:3456:789a::ff3";
        let registered_ip: IpAddr = registered_addr.parse().unwrap();
        let preferred_ip: IpAddr = preferred_addr.parse().unwrap();
        let mut registered = HostIpMap::new();
        registered.insert(("phone".into(), registered_ip), entry(MAC, now));
        let preferred = HashMap::new();

        for n in 0..10 {
            let at = now + Duration::from_secs(n * 30);
            assert!(!admits_new_record(
                &neigh(other_addr, MAC, at),
                &registered,
                &preferred,
                1
            ));
            assert!(!admits_new_record(
                &neigh(registered_addr, MAC, at),
                &registered,
                &preferred,
                1
            ));
        }
        assert_eq!(registered.iter().count(), 1);

        let preferred = HashMap::from([(test_mac(MAC), preferred_addr.parse().unwrap())]);
        let at = now + Duration::from_secs(300);
        assert!(admits_new_record(
            &neigh(preferred_addr, MAC, at),
            &registered,
            &preferred,
            1
        ));
        registered.remove("phone", registered_ip);
        registered.insert(("phone".into(), preferred_ip), entry(MAC, at));
        for n in 0..10 {
            let later = at + Duration::from_secs(n * 30);
            assert!(!admits_new_record(
                &neigh(registered_addr, MAC, later),
                &registered,
                &preferred,
                1
            ));
            assert!(!admits_new_record(
                &neigh(preferred_addr, MAC, later),
                &registered,
                &preferred,
                1
            ));
        }
        assert_eq!(registered.iter().count(), 1);
    }

    #[test]
    fn merge_refreshed_leases_prunes_before_merging_and_consumes_entries() {
        let new_leases = HashMap::from([
            (test_mac("aa:aa:aa:aa:aa:aa"), "updated".to_string()),
            (test_mac("bb:bb:bb:bb:bb:bb"), "reused".to_string()),
        ]);
        let mut leases = HashMap::from([
            (test_mac("aa:aa:aa:aa:aa:aa"), "old".to_string()),
            (test_mac("cc:cc:cc:cc:cc:cc"), "reused".to_string()),
            (test_mac("dd:dd:dd:dd:dd:dd"), "kept".to_string()),
            (test_mac("ee:ee:ee:ee:ee:ee"), "gone".to_string()),
        ]);
        let mut registered = HostIpMap::new();
        registered.insert(
            ("kept".to_string(), "192.0.2.10".parse().unwrap()),
            RegisteredEntry {
                mac: test_mac("dd:dd:dd:dd:dd:dd"),
                last_confirmed: Instant::now(),
                next_probe_due: Instant::now(),
                ifindex: 1,
            },
        );
        let axfr = HashSet::new();

        merge_refreshed_leases(&mut leases, new_leases, &registered, &axfr, 15);
        assert_eq!(
            leases
                .get(&test_mac("aa:aa:aa:aa:aa:aa"))
                .map(String::as_str),
            Some("updated")
        );
        assert_eq!(
            leases
                .get(&test_mac("bb:bb:bb:bb:bb:bb"))
                .map(String::as_str),
            Some("reused")
        );
        assert_eq!(leases.get(&test_mac("cc:cc:cc:cc:cc:cc")), None);
        assert_eq!(
            leases
                .get(&test_mac("dd:dd:dd:dd:dd:dd"))
                .map(String::as_str),
            Some("kept")
        );
        assert_eq!(leases.get(&test_mac("ee:ee:ee:ee:ee:ee")), None);

        let mut leases = HashMap::from([
            (test_mac("cc:cc:cc:cc:cc:cc"), "reused".to_string()),
            (test_mac("ee:ee:ee:ee:ee:ee"), "gone".to_string()),
        ]);
        let refreshed = HashMap::from([(test_mac("aa:aa:aa:aa:aa:aa"), "new".to_string())]);
        merge_refreshed_leases(&mut leases, refreshed, &HostIpMap::new(), &axfr, 0);
        assert_eq!(leases.len(), 3);
        assert_eq!(
            leases
                .get(&test_mac("aa:aa:aa:aa:aa:aa"))
                .map(String::as_str),
            Some("new")
        );
        assert_eq!(
            leases
                .get(&test_mac("cc:cc:cc:cc:cc:cc"))
                .map(String::as_str),
            Some("reused")
        );
        assert_eq!(
            leases
                .get(&test_mac("ee:ee:ee:ee:ee:ee"))
                .map(String::as_str),
            Some("gone")
        );
    }

    #[test]
    fn remove_registered_key_handles_renames_and_empty_mac() {
        fn entry(mac: &str) -> RegisteredEntry {
            RegisteredEntry {
                mac: test_mac(mac),
                last_confirmed: Instant::now(),
                next_probe_due: Instant::now(),
                ifindex: 1,
            }
        }

        let ip5: IpAddr = "10.0.0.5".parse().unwrap();
        let ip6: IpAddr = "10.0.0.6".parse().unwrap();
        let mut registered = HostIpMap::new();
        registered.insert(("old".to_string(), ip5), entry("aa:aa:aa:aa:aa:aa"));
        let mut leases = HashMap::new();
        leases.insert(test_mac("aa:aa:aa:aa:aa:aa"), "new".to_string());

        let ((host, ip), _) = remove_registered_key(
            &mut registered,
            &leases,
            ObservedMac::Bytes(test_mac("aa:aa:aa:aa:aa:aa")),
            ip5,
        )
        .expect("renamed key removed");
        assert_eq!((host.as_str(), ip), ("old", ip5));
        assert!(registered.get("old", ip5).is_none());

        registered.insert(("old".to_string(), ip5), entry("aa:aa:aa:aa:aa:aa"));
        registered.insert(("new".to_string(), ip5), entry("aa:aa:aa:aa:aa:aa"));
        let ((host, ip), _) = remove_registered_key(
            &mut registered,
            &leases,
            ObservedMac::Bytes(test_mac("aa:aa:aa:aa:aa:aa")),
            ip5,
        )
        .expect("new key removed");
        assert_eq!((host.as_str(), ip), ("new", ip5));
        assert!(registered.get("old", ip5).is_some());

        let mut only_old = HostIpMap::new();
        only_old.insert(("old".to_string(), ip5), entry("aa:aa:aa:aa:aa:aa"));
        let ((host, ip), _) =
            remove_registered_key(&mut only_old, &leases, ObservedMac::Empty, ip5)
                .expect("IP-only fallback removes old key");
        assert_eq!((host.as_str(), ip), ("old", ip5));
        assert!(remove_registered_key(&mut only_old, &leases, ObservedMac::Empty, ip6).is_none());

        let mut only_old = HostIpMap::new();
        only_old.insert(("old".to_string(), ip5), entry("aa:aa:aa:aa:aa:aa"));
        let bb_mac = ObservedMac::Bytes(test_mac("bb:bb:bb:bb:bb:bb"));
        assert!(remove_registered_key(&mut only_old, &leases, bb_mac, ip5).is_none());
        assert!(only_old.get("old", ip5).is_some());
        leases.insert(test_mac("bb:bb:bb:bb:bb:bb"), "new".to_string());
        assert!(remove_registered_key(&mut only_old, &leases, bb_mac, ip5).is_none());
        assert!(only_old.get("old", ip5).is_some());
    }

    #[test]
    fn lease_mapping_retention_drops_reused_hostname() {
        fn entry(mac: &str) -> RegisteredEntry {
            RegisteredEntry {
                mac: test_mac(mac),
                last_confirmed: Instant::now(),
                next_probe_due: Instant::now(),
                ifindex: 1,
            }
        }

        let new_leases = HashMap::from([
            (test_mac("aa:aa:aa:aa:aa:aa"), "kept".to_string()),
            (test_mac("bb:bb:bb:bb:bb:bb"), "reused".to_string()),
        ]);
        let mut registered = HostIpMap::new();
        registered.insert(
            ("reused".to_string(), "192.0.2.9".parse().unwrap()),
            entry("bb:bb:bb:bb:bb:bb"),
        );
        registered.insert(
            ("registered-only".to_string(), "192.0.2.10".parse().unwrap()),
            entry("cc:cc:cc:cc:cc:cc"),
        );
        let axfr = HashSet::from(["reused".to_string(), "axfr-only".to_string()]);

        assert!(lease_mapping_is_retained(
            test_mac("aa:aa:aa:aa:aa:aa"),
            "reused",
            &new_leases,
            &registered,
            &axfr
        ));

        assert!(!lease_mapping_is_retained(
            test_mac("dd:dd:dd:dd:dd:dd"),
            "reused",
            &new_leases,
            &registered,
            &axfr
        ));

        assert!(lease_mapping_is_retained(
            test_mac("cc:cc:cc:cc:cc:cc"),
            "registered-only",
            &new_leases,
            &registered,
            &axfr
        ));
        assert!(lease_mapping_is_retained(
            test_mac("ee:ee:ee:ee:ee:ee"),
            "axfr-only",
            &new_leases,
            &registered,
            &axfr
        ));

        assert!(!lease_mapping_is_retained(
            test_mac("ff:ff:ff:ff:ff:ff"),
            "gone",
            &new_leases,
            &registered,
            &axfr
        ));
    }

    #[test]
    fn normalize_dns_label_accepts_labels_and_fqdns() {
        assert_eq!(normalize_dns_label("router").as_deref(), Some("router"));
        assert_eq!(
            normalize_dns_label("  Router.LAN.  ").as_deref(),
            Some("router")
        );
        assert_eq!(
            normalize_dns_label("my-router").as_deref(),
            Some("my-router")
        );
        let max_label = "a".repeat(63);
        assert_eq!(
            normalize_dns_label(&max_label).as_deref(),
            Some(max_label.as_str())
        );
    }

    #[test]
    fn normalize_dns_label_rejects_invalid_labels() {
        for invalid in [
            "",
            "   ",
            ".",
            ".router",
            "-router",
            "router-",
            "ro_uter",
            "router alias",
            "router/alias",
        ] {
            assert!(
                normalize_dns_label(invalid).is_none(),
                "accepted {invalid:?}"
            );
        }
        assert!(normalize_dns_label(&"a".repeat(64)).is_none());
        assert!(normalize_dns_label("routér").is_none());
    }

    #[test]
    fn router_aliases_normalize_deduplicate_and_drop_hostname() {
        let raw = [
            "Router.LAN".to_string(),
            "ns".to_string(),
            "NS.".to_string(),
            "router.".to_string(),
            "-bad".to_string(),
            "gw.lan".to_string(),
        ];
        let mut invalid = Vec::new();
        let aliases = normalize_router_aliases("router", &raw, |raw| {
            invalid.push(raw.to_owned());
        });
        assert_eq!(aliases, vec!["ns".to_string(), "gw".to_string()]);
        assert_eq!(invalid, vec!["-bad".to_string()]);
    }

    #[test]
    fn status_cli_parses_default_and_overridden_socket_paths() {
        use clap::Parser;
        let daemon = Cli::try_parse_from(["ipv6-neigh"]).unwrap();
        assert!(!daemon.status);
        assert_eq!(
            daemon.status_socket,
            std::path::PathBuf::from("/var/run/hickory-dns/ipv6-neigh.sock")
        );
        let client = Cli::try_parse_from([
            "ipv6-neigh",
            "--status",
            "--status-socket",
            "/tmp/custom-status.sock",
        ])
        .unwrap();
        assert!(client.status);
        assert_eq!(
            client.status_socket,
            std::path::PathBuf::from("/tmp/custom-status.sock")
        );
    }

    #[test]
    fn status_registered_reports_null_next_probe_when_probing_is_disabled() {
        let now = Instant::now();
        let mut registered = HostIpMap::new();
        registered.insert(
            ("phone".to_owned(), "192.0.2.20".parse().unwrap()),
            RegisteredEntry {
                mac: test_mac("02:00:00:00:00:01"),
                ifindex: 3,
                next_probe_due: now + Duration::from_secs(45),
                last_confirmed: now,
            },
        );

        let disabled = status_registered(&registered, now, 0);
        let disabled_entries = disabled["entries"].as_array().unwrap();
        assert_eq!(disabled_entries.len(), 1);
        assert_eq!(disabled_entries[0]["mac"], "02:00:00:00:00:01");
        assert_eq!(
            disabled_entries[0]["next_probe_in_secs"],
            serde_json::Value::Null
        );

        let enabled = status_registered(&registered, now, 30);
        let enabled_entries = enabled["entries"].as_array().unwrap();
        assert_eq!(enabled_entries.len(), 1);
        let next_probe_in_secs = enabled_entries[0]["next_probe_in_secs"].as_u64().unwrap();
        assert!((44..=45).contains(&next_probe_in_secs));
    }

    #[test]
    fn status_leases_formats_raw_mac_keys_as_canonical_hex() {
        let leases = HashMap::from([
            (test_mac("02:00:00:00:00:02"), "phone".to_owned()),
            (test_mac("02:00:00:00:00:01"), "laptop".to_owned()),
        ]);
        let preferred = HashMap::from([(
            test_mac("02:00:00:00:00:02"),
            "fd00::2".parse::<Ipv6Addr>().unwrap(),
        )]);
        let status = status_leases(&leases, &preferred);
        let entries = status["hostnames"].as_array().unwrap();
        assert_eq!(entries[0]["mac"], "02:00:00:00:00:01");
        assert_eq!(entries[0]["hostname"], "laptop");
        assert_eq!(entries[1]["mac"], "02:00:00:00:00:02");
        assert_eq!(status["preferred_v6"][0]["mac"], "02:00:00:00:00:02");
        assert_eq!(status["preferred_v6"][0]["addr"], "fd00::2");
    }

    #[test]
    fn status_keepalive_formats_candidate_ip_as_canonical_string() {
        let managed = keepalive::Managed::default();
        managed.insert_test_candidate(
            "2001:db8::2".parse().unwrap(),
            test_mac("02:00:00:00:00:09"),
            NeighbourState::Reachable,
        );

        let status = status_keepalive(true, &managed);
        assert_eq!(status["enabled"], true);
        assert_eq!(status["candidates_count"], 1);
        assert_eq!(status["candidates"][0]["ip"], "2001:db8::2");
        assert_eq!(status["candidates"][0]["mac"], "02:00:00:00:00:09");
    }

    #[test]
    fn parse_ipv4_cidr_returns_address_and_prefix_len() {
        let cases = [
            ("192.168.3.0/24", (Ipv4Addr::new(192, 168, 3, 0), 24u8)),
            ("0.0.0.0/0", (Ipv4Addr::UNSPECIFIED, 0)),
            ("10.1.2.3/8", (Ipv4Addr::new(10, 1, 2, 3), 8)),
            ("172.16.255.255/32", (Ipv4Addr::new(172, 16, 255, 255), 32)),
        ];
        for (input, expected) in cases {
            assert_eq!(
                parse_ipv4_cidr(input).expect("valid IPv4 CIDR"),
                expected,
                "input: {input}"
            );
        }
    }

    #[test]
    fn parse_ipv4_cidr_rejects_malformed_input() {
        for input in [
            "192.168.3.0",
            "not-an-ip/24",
            "192.168.3.0/33",
            "192.168.3.0/abc",
        ] {
            let Err(err) = parse_ipv4_cidr(input) else {
                panic!("expected {input} to be rejected");
            };
            assert!(
                err.to_string().contains("--ptr-ipv4-subnet"),
                "input {input} produced unexpected error: {err}"
            );
        }
    }

    #[test]
    fn apply_refreshed_leases_clears_or_preserves_preferred_v6() {
        let mac = test_mac("02:00:00:00:00:01");
        let old_pref: Ipv6Addr = "fd00::10".parse().unwrap();
        let new_pref: Ipv6Addr = "fd00::20".parse().unwrap();
        let registered = HostIpMap::new();
        let axfr = HashSet::new();

        // Non-empty hostnames + empty preferred_v6 clears old preferred_v6.
        let mut leases = HashMap::from([(mac, "host".to_owned())]);
        let mut preferred_v6 = HashMap::from([(mac, old_pref)]);
        let new = op::Leases {
            hostnames: HashMap::from([(mac, "host".to_owned())]),
            preferred_v6: HashMap::new(),
        };
        apply_refreshed_leases(&mut leases, &mut preferred_v6, new, &registered, &axfr, 15);
        assert!(preferred_v6.is_empty());
        assert_eq!(leases.get(&mac).map(String::as_str), Some("host"));

        // Non-empty hostnames + new preferred_v6 replaces old preferred_v6.
        preferred_v6.insert(mac, old_pref);
        let new = op::Leases {
            hostnames: HashMap::from([(mac, "host".to_owned())]),
            preferred_v6: HashMap::from([(mac, new_pref)]),
        };
        apply_refreshed_leases(&mut leases, &mut preferred_v6, new, &registered, &axfr, 15);
        assert_eq!(preferred_v6.get(&mac).copied(), Some(new_pref));

        // Empty previous leases + empty hostnames clears stale preferred_v6.
        let mut empty_leases = HashMap::new();
        let mut stale_pref = HashMap::from([(mac, old_pref)]);
        apply_refreshed_leases(
            &mut empty_leases,
            &mut stale_pref,
            op::Leases::default(),
            &registered,
            &axfr,
            15,
        );
        assert!(empty_leases.is_empty());
        assert!(stale_pref.is_empty());

        // Non-empty previous leases + empty hostnames preserves both (suspected restart).
        let mut kept_leases = HashMap::from([(mac, "host".to_owned())]);
        let mut kept_pref = HashMap::from([(mac, old_pref)]);
        apply_refreshed_leases(
            &mut kept_leases,
            &mut kept_pref,
            op::Leases::default(),
            &registered,
            &axfr,
            15,
        );
        assert_eq!(kept_leases.get(&mac).map(String::as_str), Some("host"));
        assert_eq!(kept_pref.get(&mac).copied(), Some(old_pref));
    }
}
