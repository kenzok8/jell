use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr as StdSocketAddr};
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
use hickory_proto::rr::Name;
use hickory_proto::rr::TSigner;
use hickory_proto::rr::rdata::tsig::TsigAlgorithm;
use observer::{NeighbourEvent, Observer};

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
    if_ipv4_in_private_subnet, if_ipv6_in_private_subnet, ipv6_passes_active_prefix, is_gua_ipv6,
};
use iface::{
    get_active_lan_prefixes, get_iface_index, register_router_addresses, wait_for_dns_server,
};
use probe::{ProbeFailures, Prober, run_probe_scheduler};
use reconcile::{
    do_delete_dns, prefers_new_ula, process_new_neigh, prune_renamed, prune_ula_for_host,
    reconcile_dns, ula_at_limit,
};
use types::{HostIpMap, Neigh, RegisteredEntry, format_mac, stable_jitter_offset};

#[derive(Debug, Parser)]
#[clap()]
struct Cli {
    /// Restrict IPv4 neighbours to private subnets only (10/8, 172.16/12, 192.168/16, 127/8)
    #[clap(long)]
    private_subnet_v4: bool,

    /// Also publish GUA (Global Unicast Address) AAAA records; by default only
    /// ULA (fc00::/7) is published
    #[clap(long)]
    publish_gua: bool,

    /// hickory-dns server address for DNS updates (e.g. "[::1]:53")
    #[clap(short, long, default_value = "[::1]:53")]
    dns_server: StdSocketAddr,

    /// DNS zone to update (e.g. "lan")
    #[clap(short, long, default_value = "lan")]
    zone: String,

    /// Path to TSIG key file (raw HMAC secret)
    #[clap(short, long, default_value = "/etc/hickory-dns/update.key")]
    key_file: std::path::PathBuf,

    /// TSIG key name
    #[clap(short = 'n', long, default_value = "update-key.")]
    key_name: String,

    /// Log level (error, warn, info, debug, trace)
    #[clap(short = 'l', long, default_value = "info")]
    log_level: String,

    /// Probe interval in seconds for active reachability checks (0 to disable)
    #[clap(long, default_value = "15")]
    probe_interval: u64,

    /// Network interface to read the router's own addresses from
    #[clap(long, default_value = "br-lan")]
    router_iface: String,

    /// Additional DNS name to register router addresses under; aliases are DNS labels or FQDNs
    /// reduced to their first label (e.g. "router" or "router.lan" -> "router.lan"); repeatable,
    /// e.g. `--router-alias router --router-alias ns`
    #[clap(long)]
    router_alias: Vec<String>,

    /// Also publish the router's addresses at the zone apex (e.g. "lan." itself)
    #[clap(long)]
    zone_apex: bool,

    /// Maintain learned LAN GUA neighbours using an independent NDP worker
    #[clap(long)]
    keepalive_gua: bool,

    /// Maintain learned LAN ULA neighbours with the same worker (off by default:
    /// it takes over probing DNS-published ULAs from the DNS scheduler)
    #[clap(long)]
    keepalive_ula: bool,

    /// Base NDP probe interval in seconds, applied to both GUA and ULA
    /// (0 disables the keepalive worker for both families)
    #[clap(long, default_value = "30", value_parser = clap::value_parser!(u64).range(0..=86400))]
    keepalive_interval: u64,

    /// Maximum candidates retained per MAC, counted separately for GUA and ULA
    /// (0 disables the keepalive worker for both families)
    #[clap(long, default_value = "8")]
    keepalive_per_host: usize,

    /// Seconds without REACHABLE confirmation before retiring a GUA or ULA candidate
    #[clap(long, default_value = "1800", value_parser = clap::value_parser!(u64).range(1..=604800))]
    keepalive_retention: u64,

    /// Maximum number of ULA AAAA records to publish per device/MAC (oldest pruned first)
    #[clap(long, default_value = "1")]
    max_ula_per_host: usize,

    /// IPv4 subnets for PTR reverse DNS (CIDR notation, e.g. "192.168.3.0/24", repeatable)
    #[clap(long, value_name = "SUBNET")]
    ptr_ipv4_subnet: Vec<String>,

    /// Enable PTR reverse DNS for ULA IPv6 addresses (fc00::/7) via d.f.ip6.arpa
    #[clap(long)]
    ptr_ula: bool,

    /// Query a running daemon's runtime status as JSON and exit
    #[clap(long)]
    status: bool,

    /// Unix socket path used by the daemon status server and CLI client
    #[clap(
        long,
        value_name = "PATH",
        default_value = "/var/run/hickory-dns/ipv6-neigh.sock"
    )]
    status_socket: std::path::PathBuf,
}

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

/// Whether this NUD state indicates the neighbour is definitely gone (remove from DNS).
#[must_use = "predicate result is discarded"]
fn is_failed_state(state: NeighbourState) -> bool {
    matches!(state, NeighbourState::Failed)
}

/// Inactive neighbours need one initial discovery probe.
#[must_use = "predicate result is discarded"]
fn needs_discovery_probe(state: NeighbourState) -> bool {
    matches!(
        state,
        NeighbourState::Stale | NeighbourState::Delay | NeighbourState::Probe
    )
}

/// Only REACHABLE entries are published (awake-device DNS policy).
#[must_use = "predicate result is discarded"]
fn should_publish_state(state: NeighbourState) -> bool {
    state == NeighbourState::Reachable
}

/// Find the registered key to remove for a (mac, ip) neighbour event.
///
/// Prefers the key implied by the current lease, then falls back to an entry
/// with the same MAC+IP (renamed host).  The IP-only fallback is used only
/// when the event carries no MAC (FAILED events may arrive without a
/// link-layer address); a non-empty unmatched MAC returns `None`.
fn registered_key_for(
    registered: &HostIpMap<RegisteredEntry>,
    leases: &HashMap<String, String>,
    mac: &str,
    ip_str: &str,
) -> Option<(String, String)> {
    if let Some(hostname) = leases.get(mac)
        && registered.contains_key(hostname, ip_str)
    {
        return Some((hostname.clone(), ip_str.to_owned()));
    }
    if !mac.is_empty() {
        return registered.iter().find_map(|((hostname, ip), entry)| {
            (ip == ip_str && entry.mac == mac).then(|| (hostname.to_owned(), ip.to_owned()))
        });
    }
    registered.iter().find_map(|((hostname, ip), _)| {
        (ip == ip_str).then(|| (hostname.to_owned(), ip.to_owned()))
    })
}

fn displaced_records(
    registered: &HostIpMap<RegisteredEntry>,
    leases: &HashMap<String, String>,
    neigh: &Neigh,
    ip: &str,
) -> Vec<(String, String)> {
    if !types::parse_mac(&neigh.mac).is_some_and(|mac| {
        let [first, ..] = mac;
        mac != [0; 6] && (first & 1) == 0
    }) {
        return Vec::new();
    }
    registered
        .iter()
        .filter_map(|((host, addr), entry)| {
            let displaced = addr == ip
                && entry.ifindex == neigh.ifindex
                && entry.mac != neigh.mac
                && leases.get(&neigh.mac).map(String::as_str) != Some(host);
            displaced.then(|| (host.to_owned(), addr.to_owned()))
        })
        .collect()
}

/// Delete old-owner DNS records displaced by a validated neighbour owner.
///
/// Must only be called once the new owner's `(hostname, ip)` record is
/// registered (either already present or just published), so a failed update
/// can never remove the existing owner's records.  PTR cleanup remains
/// conditional on the reverse record still pointing at the old hostname.
async fn delete_displaced_records(
    registered: &mut HostIpMap<RegisteredEntry>,
    leases: &HashMap<String, String>,
    neigh: &Neigh,
    ip_str: &str,
    updater: &db::DnsUpdater,
) {
    for key in displaced_records(registered, leases, neigh, ip_str) {
        if reconcile::delete_owned_record(&key.0, &neigh.inet, updater).await {
            registered.remove(&key.0, &key.1);
        }
    }
}

/// Parse an IPv4 CIDR string like "192.168.3.0/24" into (network_addr, prefix_len).
///
/// # Errors
///
/// Returns an error when the input is not a valid IPv4 CIDR string.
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

/// Normalize a router hostname or alias into one valid DNS label.
///
/// Trims surrounding whitespace and trailing dots, keeps the leftmost label of
/// an FQDN, lowercases, and requires 1..=63 ASCII alphanumeric/hyphen
/// characters that neither start nor end with a hyphen.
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

/// Normalize router aliases into unique valid DNS labels.
///
/// Invalid aliases are reported through `on_invalid` and omitted; aliases
/// equal to the (already normalized) `hostname` are dropped.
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

/// Compute the initial `next_probe_due` for a (mac, ip) pair using a stable
/// jitter offset. When `interval` is 0 (probing disabled), returns a far-future
/// sentinel so the scheduler never reaches it.
fn initial_next_probe_due(now: Instant, mac: &str, ip: &str, interval: u64) -> Instant {
    if interval == 0 {
        return now + Duration::from_secs(365 * 24 * 3600);
    }
    now + stable_jitter_offset(mac, ip, interval)
}

/// Tick an optional interval timer; when `None`, await forever (branch disabled).
async fn option_tick(timer: &mut Option<time::Interval>) {
    match timer {
        Some(t) => {
            t.tick().await;
        }
        None => std::future::pending().await,
    }
}

/// Wait for an optional task; when absent, await forever (branch disabled).
async fn option_join<T>(
    task: &mut Option<tokio::task::JoinHandle<T>>,
) -> Result<T, tokio::task::JoinError> {
    match task {
        Some(task) => task.await,
        None => std::future::pending().await,
    }
}

/// Maximum time to wait for a DHCP lease refresh before logging a warning; the
/// in-flight ubus call is still awaited so only one refresh is ever active.
const LEASE_REFRESH_TIMEOUT: Duration = Duration::from_secs(5);

/// Refresh the DHCP lease table via ubus in a blocking task.
///
/// # Errors
///
/// Returns the ubus error string, or a message if the blocking task failed.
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

/// Load the initial DHCP lease table, starting retries until a 30-second deadline.
///
/// On boot the daemon can start before odhcpd publishes its ubus leases;
/// start retries until a real 30s deadline instead of silently proceeding with
/// an empty table.  Each attempt awaits one `spawn_blocking(op::get_lease)`
/// call to completion rather than cancelling it with a per-attempt timeout, so
/// detached blocking threads cannot accumulate (ubus calls are themselves
/// bounded); a final in-flight attempt may finish after the deadline.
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
            Ok(Ok(leases)) if !leases.hostnames.is_empty() => {
                info!(
                    "loaded {} DHCP leases after {} attempt(s)",
                    leases.hostnames.len(),
                    attempt
                );
                return leases;
            }
            Ok(Ok(_)) => {
                debug!("no DHCP leases yet (attempt {})", attempt);
            }
            Ok(Err(e)) => {
                warn!("failed to load DHCP leases (attempt {}): {}", attempt, e);
            }
            Err(e) => {
                warn!("DHCP lease task failed (attempt {}): {}", attempt, e);
            }
        }

        // Sleep only between attempts; never sleep after the final attempt.
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining <= RETRY_INTERVAL {
            break;
        }
        tokio::time::sleep(remaining.min(RETRY_INTERVAL)).await;
    }
    warn!(
        "no DHCP leases after {} attempt(s); starting with an empty table",
        attempt
    );
    op::Leases::default()
}

/// Whether an old MAC -> hostname lease mapping survives a non-empty refresh.
///
/// A MAC present in the refreshed table is always kept.  A MAC absent from it
/// is kept only while no refreshed MAC claims the same hostname and the
/// hostname is still referenced by `registered` or the last AXFR.  Reusing a
/// hostname for a new device therefore drops the old MAC instead of keeping a
/// stale mapping alive through the orphan fallback.
#[must_use = "predicate result is discarded"]
fn lease_mapping_is_retained(
    mac: &str,
    hostname: &str,
    new_leases: &HashMap<String, String>,
    registered: &HostIpMap<RegisteredEntry>,
    last_axfr_hostnames: &HashSet<String>,
) -> bool {
    if new_leases.contains_key(mac) {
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

/// Whether a newly REACHABLE address may be published to DNS.
///
/// Only ULA is capped.  At `max_ula_per_host` the already-registered ULA for
/// this device is kept unless the new address is the DHCPv6-preferred one for
/// this MAC.  This is what stops two live addresses from swapping on every NUD
/// refresh; more frequent REACHABLE observations (for example from keepalive
/// probing ULA) therefore cannot cause DNS churn for the same device.
///
/// `max_ula_per_host == 0` disables ULA publishing, but that is enforced by
/// `try_register_neigh`; this gate never has to special-case it.
fn admits_new_record(
    neigh: &Neigh,
    _hostname: &str,
    registered: &HostIpMap<RegisteredEntry>,
    preferred_v6: &HashMap<String, Ipv6Addr>,
    max_ula_per_host: usize,
) -> bool {
    let NeighbourAddress::Inet6(addr) = &neigh.inet else {
        return true;
    };
    if !if_ipv6_in_private_subnet(addr) {
        return true;
    }
    !ula_at_limit(registered, &neigh.mac, max_ula_per_host)
        || prefers_new_ula(&neigh.mac, *addr, registered, preferred_v6)
}

/// Register a new REACHABLE neighbour in DNS and add it to `registered`.
///
/// The DNS update runs first: a failure leaves `registered` and any existing
/// ULA records untouched.  After a successful upsert the new `(hostname, ip)`
/// key is inserted and the per-device ULA limit is enforced with the new key
/// protected.  Returns whether the neighbour was registered.
/// Caller must ensure the (hostname, ip) key is not already in `registered`.
#[allow(clippy::too_many_arguments)]
async fn try_register_neigh(
    neigh: &Neigh,
    hostname: &str,
    ip_str: &str,
    registered: &mut HostIpMap<RegisteredEntry>,
    leases: &HashMap<String, String>,
    updater: &db::DnsUpdater,
    max_ula_per_host: usize,
    private_subnet_v6: bool,
    probe_interval: u64,
) -> bool {
    // max_ula_per_host=0 means ULA publishing is entirely disabled.
    if max_ula_per_host == 0
        && let NeighbourAddress::Inet6(addr) = &neigh.inet
        && if_ipv6_in_private_subnet(addr)
    {
        trace!(
            "ULA publish disabled (max_ula_per_host=0) for host {}",
            hostname
        );
        return false;
    }

    if !process_new_neigh(neigh, updater, leases, private_subnet_v6).await {
        return false;
    }

    let now = Instant::now();
    let key = (hostname.to_owned(), ip_str.to_owned());
    registered.insert(
        key.clone(),
        RegisteredEntry {
            hostname: hostname.to_owned(),
            mac: neigh.mac.clone(),
            last_confirmed: neigh.observed_at,
            next_probe_due: initial_next_probe_due(now, &neigh.mac, ip_str, probe_interval),
            ifindex: neigh.ifindex,
        },
    );

    // Enforce the per-device ULA limit after the new record is in DNS so a
    // failed publish never evicts an existing ULA.  The new key is protected
    // even when its confirmation timestamp is the oldest.
    if let NeighbourAddress::Inet6(addr) = &neigh.inet
        && if_ipv6_in_private_subnet(addr)
    {
        prune_ula_for_host(&neigh.mac, max_ula_per_host, &key, registered, updater).await;
    }
    true
}

/// Convert a neighbour address into its textual IP representation.
#[must_use = "converted address is discarded"]
fn to_ip_string(addr: &NeighbourAddress) -> String {
    match addr {
        NeighbourAddress::Inet(ip) => ip.to_string(),
        NeighbourAddress::Inet6(ip) => ip.to_string(),
        other => format!("{other:?}"),
    }
}

/// Convert a neighbour address into its IP address, or `None` for non-IP families.
#[must_use = "converted address is discarded"]
fn to_ip_addr(addr: &NeighbourAddress) -> Option<IpAddr> {
    match addr {
        NeighbourAddress::Inet(ip) => Some(IpAddr::V4(*ip)),
        NeighbourAddress::Inet6(ip) => Some(IpAddr::V6(*ip)),
        _ => None,
    }
}

#[must_use = "predicate result is discarded"]
fn is_link_local_neigh_addr(addr: &NeighbourAddress) -> bool {
    matches!(addr, NeighbourAddress::Inet6(ip) if filter::is_link_local_ipv6(ip))
}

fn parse_neighbour_message(neigh: &NeighbourMessage, private_subnet_v4: bool) -> Option<Neigh> {
    let state = neigh.header.state;

    // Filter out static and incomplete entries
    if matches!(state, NeighbourState::Permanent | NeighbourState::Noarp) {
        return None;
    }

    let addr: NeighbourAddress = neigh.attributes.iter().find_map(|attr| match attr {
        NeighbourAttribute::Destination(inet) => Some(inet.to_owned()),
        _ => None,
    })?;

    // Link-local IPv6 addresses are interface-scoped and useless in DNS
    if is_link_local_neigh_addr(&addr) {
        return None;
    }

    // IPv4 private-subnet filter stays here (no keepalive concept for IPv4 GUA)
    if let NeighbourAddress::Inet(ipv4) = &addr
        && private_subnet_v4
        && !if_ipv4_in_private_subnet(ipv4)
    {
        return None;
    }

    let kind = neigh.header.kind;
    let ifindex = neigh.header.ifindex;

    let mac_str = neigh.attributes.iter().find_map(|attr| match attr {
        NeighbourAttribute::LinkLayerAddress(mac) => Some(format_mac(mac)),
        _ => None,
    });

    // FAILED events may arrive without a hardware address (e.g. when ARP/NDP never
    // succeeded, or the kernel cleared the lladdr on failure). Allow them through
    // with an empty MAC so the FAILED handler can fall back to IP-based lookup.
    let mac_str = match mac_str {
        Some(mac) => mac,
        None if matches!(state, NeighbourState::Failed) => String::new(),
        None => return None,
    };

    // Filter out empty or all-zero MACs for non-FAILED states
    // (router own addresses, incomplete entries).
    if !matches!(state, NeighbourState::Failed)
        && (mac_str.is_empty() || mac_str == "00:00:00:00:00:00")
    {
        return None;
    }

    Some(Neigh {
        ifindex,
        state,
        kind,
        inet: addr,
        mac: mac_str,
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
    let mut rows: Vec<(&str, &str, &RegisteredEntry)> = registered
        .iter()
        .map(|((hostname, ip), entry)| (hostname, ip, entry))
        .collect();
    rows.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
    let entries: Vec<_> = rows
        .into_iter()
        .map(|(hostname, ip, entry)| {
            // A zero probe interval disables probing, so no next probe is scheduled.
            let next_probe_in_secs = (probe_interval > 0).then(|| {
                entry
                    .next_probe_due
                    .saturating_duration_since(now)
                    .as_secs()
            });
            serde_json::json!({
                "hostname": hostname,
                "ip": ip,
                "mac": entry.mac,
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
    leases: &HashMap<String, String>,
    preferred_v6: &HashMap<String, Ipv6Addr>,
) -> serde_json::Value {
    let mut hostnames: Vec<_> = leases.iter().collect();
    hostnames.sort();
    let hostname_entries: Vec<_> = hostnames
        .into_iter()
        .map(|(mac, hostname)| {
            serde_json::json!({
                "mac": mac,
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
                "mac": mac,
                "addr": addr.to_string(),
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
                "ip": candidate.ip.to_string(),
                "mac": candidate.mac,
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
        .with_context(|| format!("failed to read TSIG key file {:?}", args.key_file))?;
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

    // Create reusable ICMP probe sockets once at startup.
    let mut prober = Prober::new()?;
    let mut probe_failures = ProbeFailures::default();

    // Wait for the DNS server to become available before sending any updates.
    wait_for_dns_server(args.dns_server).await;

    let (connection, handle, _) = new_connection()?;

    tokio::spawn(connection);

    // Look up the router interface index for use as a fallback in DNS-orphan probes.
    let router_ifindex = get_iface_index(handle.clone(), &args.router_iface)
        .await
        .unwrap_or_else(|e| {
            warn!(
                "could not get ifindex for {}: {}, using 0 as fallback",
                args.router_iface, e
            );
            0
        });

    // Register router's own addresses in DNS.  The kernel hostname and every
    // --router-alias are reduced to one valid DNS label so a stray FQDN or
    // whitespace cannot produce an invalid DNS update.
    let raw_router_hostname = tokio::fs::read_to_string("/proc/sys/kernel/hostname")
        .await
        .unwrap_or_default();
    if let Some(router_hostname) = normalize_dns_label(&raw_router_hostname) {
        let aliases =
            normalize_router_aliases(&router_hostname, args.router_alias.as_slice(), |raw| {
                warn!("ignoring invalid --router-alias {raw:?}: not a valid DNS label or FQDN")
            });
        register_router_addresses(
            handle.clone(),
            &args.router_iface,
            &router_hostname,
            &aliases,
            args.zone_apex,
            &updater,
            private_subnet_v6,
        )
        .await;
    } else {
        warn!("could not read a valid router hostname from /proc/sys/kernel/hostname");
    }

    // Load DHCP leases (mac -> hostname) and the DHCPv6 preferred ULA map.
    let initial_leases = load_initial_leases().await;
    let mut leases: HashMap<String, String> = initial_leases.hostnames;
    let mut preferred_v6: HashMap<String, Ipv6Addr> = initial_leases.preferred_v6;

    let mut registered: HostIpMap<RegisteredEntry> = HostIpMap::new();
    let mut dns_orphan_since: HostIpMap<Instant> = HostIpMap::new();
    let mut last_axfr_hostnames: HashSet<String> = HashSet::new();

    let active_prefixes =
        get_active_lan_prefixes(handle.clone(), &args.router_iface, private_subnet_v6).await;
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

    // Initial registration uses the same subscription replay as live events.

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
    // Retain a sender so a failed bind leaves the select branch idle instead of
    // spinning on a closed channel.
    let _status_sender = status_sender;

    // ---- timers ----

    // 1-second scheduler tick for per-IP stable-jitter probes + socket drain.
    let mut scheduler_tick = time::interval(Duration::from_secs(1));
    scheduler_tick.tick().await; // skip the immediate first tick (consistent with other timers)

    // Probe timer: now only runs reconcile_dns + cached neighbour reconciliation (no batch probes).
    // Uses Option<Interval> instead of a u64::MAX/2 sentinel to avoid relying on
    // tokio Instant overflow behaviour for far-future durations.
    let mut probe_timer: Option<time::Interval> =
        (probe_interval > 0).then(|| time::interval(Duration::from_secs(probe_interval)));
    if let Some(ref mut t) = probe_timer {
        t.tick().await;
    }

    let mut lease_refresh_timer = time::interval(Duration::from_secs(60));
    lease_refresh_timer.tick().await;
    let mut lease_refresh_task: Option<tokio::task::JoinHandle<Result<op::Leases, String>>> = None;

    loop {
        tokio::select! {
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

                            let ip_str = to_ip_string(&neigh.inet);

                            if let NeighbourAddress::Inet6(addr) = &neigh.inet
                                && !ipv6_passes_active_prefix(*addr, &active_prefixes) {
                                    trace!(
                                        "event: skipping {} -- not in any active LAN prefix",
                                        addr
                                    );
                                    let key_opt = registered_key_for(
                                        &registered,
                                        &leases,
                                        &neigh.mac,
                                        &ip_str,
                                    );
                                    if let Some(key) = key_opt
                                        && let Some(entry) = registered.remove(&key.0, &key.1)
                                        && !do_delete_dns(&entry.hostname, &neigh.inet, &updater)
                                            .await
                                    {
                                        registered.insert(key, entry);
                                    }

                                    continue;
                                }

                            if let NeighbourAddress::Inet6(addr) = &neigh.inet
                                && is_gua_ipv6(addr) && private_subnet_v6 {
                                continue;
                            }

                            // Probe once on first delivery, including startup replay.
                            // Repeated calibration does not send additional probes.
                            if first_seen && needs_discovery_probe(neigh.state) {
                                match &neigh.inet {
                                    NeighbourAddress::Inet6(addr) => {
                                        if let Err(error) =
                                            prober.send_icmpv6_echo(*addr, neigh.ifindex)
                                        {
                                            warn!(
                                                "discovery probe failed for {}: {}",
                                                ip_str, error
                                            );
                                        }
                                    }
                                    NeighbourAddress::Inet(addr) => {
                                        let ip = IpAddr::V4(*addr);
                                        let result = probe::probe_known_neighbour(
                                            &handle,
                                            neigh.ifindex,
                                            ip,
                                            &neigh.mac,
                                            Some(neigh.state),
                                        )
                                        .await;
                                        probe_failures.report(ip, &result);
                                    }
                                    _ => continue,
                                }
                            }

                            if is_failed_state(neigh.state) {
                                // Look up hostname via MAC (preferred) or fall back to IP-based
                                // search in `registered` (handles FAILED events without lladdr).
                                let key_opt = registered_key_for(
                                    &registered,
                                    &leases,
                                    &neigh.mac,
                                    &ip_str,
                                );
                                if let Some(key) = key_opt
                                    && let Some(entry) = registered.remove(&key.0, &key.1) {
                                        info!(
                                            "FAILED: removing {} -> {:?}",
                                            entry.hostname, neigh.inet
                                        );
                                        if !do_delete_dns(&entry.hostname, &neigh.inet, &updater)
                                            .await
                                        {
                                            registered.insert(key, entry);
                                        }
                                    }
                                continue;
                            }

                            if should_publish_state(neigh.state) {
                                if let Some(hostname) = leases.get(&neigh.mac) {
                                    let mut owner_registered = false;
                                    if let Some(entry) = registered.get_mut(hostname, &ip_str) {
                                        // Already registered — only update reachability
                                        // timestamp.
                                        entry.last_confirmed = neigh.observed_at;
                                        entry.ifindex = neigh.ifindex;
                                        if entry.mac != neigh.mac {
                                            entry.mac.clone_from(&neigh.mac);
                                        }
                                        owner_registered = true;
                                    } else {
                                        trace!("New neighbour: {:?}", neigh);
                                        // If the host is already at the ULA limit, don't prune+add.
                                        // Both addresses are live in the kernel; evicting the
                                        // registered one would cause them to swap every NUD
                                        // refresh cycle (~30s) as REACHABLE events alternate.
                                        if !admits_new_record(
                                            &neigh,
                                            hostname,
                                            &registered,
                                            &preferred_v6,
                                            max_ula_per_host,
                                        ) {
                                            trace!(
                                                "event: host {} already at ULA limit ({}), \
                                                 keeping registered address over {}",
                                                hostname,
                                                max_ula_per_host,
                                                ip_str
                                            );
                                        } else {
                                            owner_registered = try_register_neigh(
                                                &neigh,
                                                hostname,
                                                &ip_str,
                                                &mut registered,
                                                &leases,
                                                &updater,
                                                max_ula_per_host,
                                                private_subnet_v6,
                                                probe_interval,
                                            )
                                            .await;
                                        }
                                    }
                                    if owner_registered {
                                        // The observer can coalesce a delete/add into the latest
                                        // owner; only the validated, published owner may displace
                                        // records still published for the previous owner.
                                        delete_displaced_records(
                                            &mut registered,
                                            &leases,
                                            &neigh,
                                            &ip_str,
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
                            ) && let Some(hostname) = leases.get(&neigh.mac)
                                && let Some(entry) = registered.get_mut(hostname, &ip_str)
                            {
                                entry.ifindex = neigh.ifindex;
                                if entry.mac != neigh.mac {
                                    entry.mac.clone_from(&neigh.mac);
                                }
                            }
                        }
                        NeighbourEvent::Del(del_neigh) => {
                            let Some(neigh) =
                                parse_neighbour_message(&del_neigh, private_subnet_v4)
                            else {
                                continue;
                            };
                            if should_skip_neigh(&neigh) {
                                continue;
                            }

                            let ip_str = to_ip_string(&neigh.inet);
                            let key_opt = registered_key_for(
                                &registered,
                                &leases,
                                &neigh.mac,
                                &ip_str,
                            );

                            trace!("Del neighbour: {:?}", neigh);
                            if let Some(key) = key_opt
                                && let Some(entry) = registered.remove(&key.0, &key.1)
                                && !do_delete_dns(&entry.hostname, &neigh.inet, &updater).await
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
                    trace!("scheduler: sent {} probes", sent);
                }
            }
            _ = option_tick(&mut probe_timer) => {
                let grace_period = Duration::from_secs(probe_interval.saturating_mul(2));
                let neighbours = cached_neighbours(&observer, private_subnet_v4);
                if neighbours.is_none() { continue; }
                let reachable_entries: Option<HashSet<(u32, IpAddr)>> = neighbours
                    .as_ref()
                    .map(|neighbours| {
                        neighbours
                            .iter()
                            .filter(|neigh| should_publish_state(neigh.state))
                            .filter_map(|neigh| {
                                to_ip_addr(&neigh.inet).map(|ip| (neigh.ifindex, ip))
                            })
                            .collect()
                    });
                reconcile_dns(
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
                )
                .await;

                if let Some(neighbours) = neighbours {
                    let all_cached_neighbours: HashSet<(u32, IpAddr)> = neighbours
                        .iter()
                        .filter_map(|n| to_ip_addr(&n.inet).map(|ip| (n.ifindex, ip)))
                        .collect();

                    for neigh in &neighbours {
                        if should_skip_neigh(neigh) {
                            continue;
                        }
                        if is_failed_state(neigh.state) {
                            let ip_str = to_ip_string(&neigh.inet);
                            let key_opt = registered_key_for(
                                &registered,
                                &leases,
                                &neigh.mac,
                                &ip_str,
                            );
                            if let Some(key) = key_opt
                                && let Some(entry) = registered.remove(&key.0, &key.1) {
                                    info!(
                                        "reconcile neigh: kernel FAILED {} -> {:?}",
                                        entry.hostname, neigh.inet
                                    );
                                    if !do_delete_dns(&entry.hostname, &neigh.inet, &updater)
                                        .await
                                    {
                                        registered.insert(key, entry);
                                    }
                                }
                            continue;
                        }
                        if let NeighbourAddress::Inet6(addr) = &neigh.inet {
                            if !ipv6_passes_active_prefix(*addr, &active_prefixes) {
                                continue;
                            }
                            if is_gua_ipv6(addr) && private_subnet_v6 {
                                continue;
                            }
                        }
                        if !should_publish_state(neigh.state) {
                            continue;
                        }
                        let ip_str = to_ip_string(&neigh.inet);
                        let Some(hostname) = leases.get(&neigh.mac) else {
                            continue;
                        };
                        let mut owner_registered = false;
                        if let Some(entry) = registered.get_mut(hostname, &ip_str) {
                            // Already registered — only update reachability timestamp.
                            entry.last_confirmed = neigh.observed_at;
                            entry.ifindex = neigh.ifindex;
                            if entry.mac != neigh.mac {
                                entry.mac.clone_from(&neigh.mac);
                            }
                            owner_registered = true;
                        } else if !admits_new_record(
                            neigh,
                            hostname,
                            &registered,
                            &preferred_v6,
                            max_ula_per_host,
                        ) {
                            // Prefer the DHCPv6-assigned ULA when the host is at
                            // max_ula_per_host; otherwise skip to avoid flip-flop.
                            trace!(
                                "reconcile: host {} already at ULA limit ({}), keeping \
                                 registered address over {}",
                                hostname,
                                max_ula_per_host,
                                ip_str
                            );
                        } else {
                            info!(
                                "reconcile neigh: kernel orphan {} -> {:?}",
                                hostname, neigh.inet
                            );
                            owner_registered = try_register_neigh(
                                neigh,
                                hostname,
                                &ip_str,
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
                            // Only a validated, published owner may displace
                            // old-owner records for this address.
                            delete_displaced_records(
                                &mut registered,
                                &leases,
                                neigh,
                                &ip_str,
                                &updater,
                            )
                            .await;
                        }
                    }

                    let stale_cutoff = Duration::from_secs(probe_interval.saturating_mul(2));
                    let now = Instant::now();
                    let to_remove: Vec<(String, String)> = registered
                        .iter()
                        .filter_map(|((hostname, ip_str), entry)| {
                            let absent = !ip_str
                                .parse::<IpAddr>()
                                .is_ok_and(|ip| all_cached_neighbours.contains(&(entry.ifindex, ip)));
                            (absent && now.duration_since(entry.last_confirmed) > stale_cutoff)
                                .then(|| (hostname.to_owned(), ip_str.to_owned()))
                        })
                        .collect();
                    for key in to_remove {
                        if let Some(entry) = registered.remove(&key.0, &key.1) {
                            let ip_str = &key.1;
                            let inet = if let Ok(addr) = ip_str.parse::<std::net::Ipv6Addr>() {
                                NeighbourAddress::Inet6(addr)
                            } else if let Ok(addr) = ip_str.parse::<std::net::Ipv4Addr>() {
                                NeighbourAddress::Inet(addr)
                            } else {
                                registered.insert(key, entry);
                                continue;
                            };
                            warn!("reconcile neigh: evicted {} -> {}", entry.hostname, ip_str);
                            if !do_delete_dns(&entry.hostname, &inet, &updater).await {
                                registered.insert(key, entry);
                            }
                        }
                    }
                }
            }
            _ = lease_refresh_timer.tick() => {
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
                        let new_leases = new.hostnames;
                        if !new.preferred_v6.is_empty() {
                            preferred_v6 = new.preferred_v6;
                        }
                        if new_leases.is_empty() && !leases.is_empty() {
                            warn!(
                                "DHCP lease table is empty (server restart?); \
                                 keeping previous {} leases",
                                leases.len()
                            );
                        } else {
                            // Merge: new ubus entries overwrite matching MACs,
                            // old entries for MACs not yet re-leased are preserved.
                            // This avoids losing mappings when the DHCP server
                            // restarts and only some clients have renewed.
                            let old_count = leases.len();
                            let new_count = new_leases.len();
                            for (mac, hostname) in &new_leases {
                                // Reuse the existing hostname buffer when the MAC
                                // is already known; only new MACs allocate a value.
                                match leases.get_mut(mac) {
                                    Some(existing) => existing.clone_from(hostname),
                                    None => {
                                        leases.insert(mac.clone(), hostname.clone());
                                    }
                                }
                            }
                            // Remove MACs absent from ubus unless their hostname
                            // is still referenced and not reused by a refreshed
                            // MAC.  Guarded by probe_interval > 0: AXFR must be
                            // running for the DNS cross-reference to be meaningful.
                            if !new_leases.is_empty() && probe_interval > 0 {
                                leases.retain(|mac, hostname| {
                                    lease_mapping_is_retained(
                                        mac,
                                        hostname,
                                        &new_leases,
                                        &registered,
                                        &last_axfr_hostnames,
                                    )
                                });
                            }
                            debug!("refreshed DHCP leases: {} from ubus, {} total (had {})",
                                new_count, leases.len(), old_count);
                        }
                        prune_renamed(&mut registered, &leases, &updater).await;
                    }
                    Ok(Err(e)) => warn!("failed to refresh DHCP leases from ubus: {}", e),
                    Err(e) => warn!("DHCP lease refresh task panicked: {}", e),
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
        assert_eq!(neigh.mac, "02:00:00:00:00:01");

        let without_mac = neighbour_message(NeighbourState::Reachable, None);
        assert!(parse_neighbour_message(&without_mac, false).is_none());

        let failed = neighbour_message(NeighbourState::Failed, None);
        let neigh = parse_neighbour_message(&failed, false).expect("FAILED may omit lladdr");
        assert!(neigh.mac.is_empty());
    }

    #[test]
    fn coalesced_new_owner_displaces_only_the_previous_dns_name() {
        let ip = "192.0.2.11";
        let now = Instant::now();
        let mut registered = HostIpMap::new();
        for (host, mac) in [("old", "02:00:00:00:00:01"), ("new", "02:00:00:00:00:02")] {
            registered.insert(
                (host.to_owned(), ip.to_owned()),
                RegisteredEntry {
                    hostname: host.to_owned(),
                    mac: mac.to_owned(),
                    ifindex: 3,
                    next_probe_due: now,
                    last_confirmed: now,
                },
            );
        }
        let mut neigh = Neigh {
            ifindex: 3,
            mac: "02:00:00:00:00:02".into(),
            inet: NeighbourAddress::Inet(ip.parse().unwrap()),
            kind: RouteType::Unicast,
            state: NeighbourState::Reachable,
            observed_at: now,
        };
        let leases = HashMap::from([(neigh.mac.clone(), "new".into())]);
        assert_eq!(
            displaced_records(&registered, &leases, &neigh, ip),
            vec![("old".into(), ip.into())]
        );
        neigh.ifindex = 4;
        assert!(displaced_records(&registered, &leases, &neigh, ip).is_empty());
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
    fn to_ip_addr_converts_ip_neighbour_addresses() {
        let v4: Ipv4Addr = "192.0.2.1".parse().unwrap();
        let v6: Ipv6Addr = "2001:db8::1".parse().unwrap();
        assert_eq!(
            to_ip_addr(&NeighbourAddress::Inet(v4)),
            Some(IpAddr::V4(v4))
        );
        assert_eq!(
            to_ip_addr(&NeighbourAddress::Inet6(v6)),
            Some(IpAddr::V6(v6))
        );
    }

    #[test]
    fn repeated_reachable_ula_does_not_churn_dns_for_one_host() {
        // Keepalive probing ULA makes REACHABLE observations more frequent.
        // That must never rotate the address published for a host at its limit.
        fn neigh(ip: &str, mac: &str, at: Instant) -> Neigh {
            Neigh {
                ifindex: 3,
                mac: mac.into(),
                inet: NeighbourAddress::Inet6(ip.parse().unwrap()),
                kind: RouteType::Unicast,
                state: NeighbourState::Reachable,
                observed_at: at,
            }
        }
        fn entry(hostname: &str, mac: &str, at: Instant) -> RegisteredEntry {
            RegisteredEntry {
                hostname: hostname.into(),
                mac: mac.into(),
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
        let mut registered = HostIpMap::new();
        registered.insert(
            ("phone".into(), registered_addr.into()),
            entry("phone", MAC, now),
        );
        let preferred = HashMap::new();

        // A different, non-preferred ULA becoming REACHABLE is rejected every time.
        for n in 0..10 {
            let at = now + Duration::from_secs(n * 30);
            assert!(!admits_new_record(
                &neigh(other_addr, MAC, at),
                "phone",
                &registered,
                &preferred,
                1
            ));
            // ...and so is the registered address itself (it is not a new record).
            assert!(!admits_new_record(
                &neigh(registered_addr, MAC, at),
                "phone",
                &registered,
                &preferred,
                1
            ));
        }
        assert_eq!(registered.iter().count(), 1);

        // The DHCPv6-preferred address replaces it exactly once.
        let preferred = HashMap::from([(MAC.to_owned(), preferred_addr.parse().unwrap())]);
        let at = now + Duration::from_secs(300);
        assert!(admits_new_record(
            &neigh(preferred_addr, MAC, at),
            "phone",
            &registered,
            &preferred,
            1
        ));
        registered.remove("phone", registered_addr);
        registered.insert(
            ("phone".into(), preferred_addr.into()),
            entry("phone", MAC, at),
        );
        // After the replacement it can never swap back.
        for n in 0..10 {
            let later = at + Duration::from_secs(n * 30);
            assert!(!admits_new_record(
                &neigh(registered_addr, MAC, later),
                "phone",
                &registered,
                &preferred,
                1
            ));
            assert!(!admits_new_record(
                &neigh(preferred_addr, MAC, later),
                "phone",
                &registered,
                &preferred,
                1
            ));
        }
        assert_eq!(registered.iter().count(), 1);
    }

    #[test]
    fn registered_key_for_handles_renames_and_empty_mac() {
        fn entry(hostname: &str, mac: &str) -> RegisteredEntry {
            RegisteredEntry {
                hostname: hostname.to_owned(),
                mac: mac.to_owned(),
                last_confirmed: Instant::now(),
                next_probe_due: Instant::now(),
                ifindex: 1,
            }
        }

        let mut registered = HostIpMap::new();
        registered.insert(
            ("old".to_string(), "10.0.0.5".to_string()),
            entry("old", "aa:aa:aa:aa:aa:aa"),
        );
        let mut leases = HashMap::new();
        leases.insert("aa:aa:aa:aa:aa:aa".to_string(), "new".to_string());

        // Renamed: exact new key is absent, MAC+IP finds the old entry.
        assert_eq!(
            registered_key_for(&registered, &leases, "aa:aa:aa:aa:aa:aa", "10.0.0.5"),
            Some(("old".to_string(), "10.0.0.5".to_string()))
        );

        // Once the new key exists it wins.
        registered.insert(
            ("new".to_string(), "10.0.0.5".to_string()),
            entry("new", "aa:aa:aa:aa:aa:aa"),
        );
        assert_eq!(
            registered_key_for(&registered, &leases, "aa:aa:aa:aa:aa:aa", "10.0.0.5"),
            Some(("new".to_string(), "10.0.0.5".to_string()))
        );

        // FAILED without lladdr: IP-only fallback still works.
        let mut only_old = HostIpMap::new();
        only_old.insert(
            ("old".to_string(), "10.0.0.5".to_string()),
            entry("old", "aa:aa:aa:aa:aa:aa"),
        );
        assert_eq!(
            registered_key_for(&only_old, &leases, "", "10.0.0.5"),
            Some(("old".to_string(), "10.0.0.5".to_string()))
        );
        assert_eq!(registered_key_for(&only_old, &leases, "", "10.0.0.6"), None);

        // A non-empty MAC that matches no registered entry must not fall back
        // to another owner's IP-only record.
        assert_eq!(
            registered_key_for(&only_old, &leases, "bb:bb:bb:bb:bb:bb", "10.0.0.5"),
            None
        );
        leases.insert("bb:bb:bb:bb:bb:bb".to_string(), "new".to_string());
        assert_eq!(
            registered_key_for(&only_old, &leases, "bb:bb:bb:bb:bb:bb", "10.0.0.5"),
            None
        );
    }

    #[test]
    fn lease_mapping_retention_drops_reused_hostname() {
        fn entry(hostname: &str, mac: &str) -> RegisteredEntry {
            RegisteredEntry {
                hostname: hostname.to_owned(),
                mac: mac.to_owned(),
                last_confirmed: Instant::now(),
                next_probe_due: Instant::now(),
                ifindex: 1,
            }
        }

        let new_leases = HashMap::from([
            ("aa:aa:aa:aa:aa:aa".to_string(), "kept".to_string()),
            ("bb:bb:bb:bb:bb:bb".to_string(), "reused".to_string()),
        ]);
        let mut registered = HostIpMap::new();
        registered.insert(
            ("reused".to_string(), "192.0.2.9".to_string()),
            entry("reused", "bb:bb:bb:bb:bb:bb"),
        );
        registered.insert(
            ("registered-only".to_string(), "192.0.2.10".to_string()),
            entry("registered-only", "cc:cc:cc:cc:cc:cc"),
        );
        let axfr = HashSet::from(["reused".to_string(), "axfr-only".to_string()]);

        // A MAC present in the refreshed table always survives.
        assert!(lease_mapping_is_retained(
            "aa:aa:aa:aa:aa:aa",
            "reused",
            &new_leases,
            &registered,
            &axfr
        ));

        // An old MAC is dropped when a refreshed MAC now claims the hostname,
        // even though the hostname still appears in registered and AXFR.
        assert!(!lease_mapping_is_retained(
            "dd:dd:dd:dd:dd:dd",
            "reused",
            &new_leases,
            &registered,
            &axfr
        ));

        // Without hostname reuse, registered/AXFR references keep the mapping.
        assert!(lease_mapping_is_retained(
            "cc:cc:cc:cc:cc:cc",
            "registered-only",
            &new_leases,
            &registered,
            &axfr
        ));
        assert!(lease_mapping_is_retained(
            "ee:ee:ee:ee:ee:ee",
            "axfr-only",
            &new_leases,
            &registered,
            &axfr
        ));

        // No reference left: the stale MAC mapping is dropped.
        assert!(!lease_mapping_is_retained(
            "ff:ff:ff:ff:ff:ff",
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
            ("phone".to_owned(), "192.0.2.20".to_owned()),
            RegisteredEntry {
                hostname: "phone".to_owned(),
                mac: "02:00:00:00:00:01".to_owned(),
                ifindex: 3,
                next_probe_due: now + Duration::from_secs(45),
                last_confirmed: now,
            },
        );

        let disabled = status_registered(&registered, now, 0);
        let disabled_entries = disabled["entries"].as_array().unwrap();
        assert_eq!(disabled_entries.len(), 1);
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
}
