use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv6Addr};
use std::time::{Duration, Instant};

use log::{debug, error, info, trace, warn};
use netlink_packet_route::neighbour::NeighbourAddress;
use rtnetlink::Handle;

use crate::db::DnsUpdater;
use crate::filter::{
    if_ipv4_in_private_subnet, if_ipv6_in_private_subnet, ipv6_passes_active_prefix, is_gua_ipv6,
};
use crate::observer::Observer;
use crate::probe::{
    ProbeFailures, Prober, known_unicast_mac, link_layer_mac, probe_known_neighbour,
};
use crate::types::{DEFAULT_TTL, LanPrefix, Neigh, RegisteredEntry, format_mac};

pub(crate) async fn process_new_neigh(
    neigh: &Neigh,
    updater: &DnsUpdater,
    leases: &HashMap<String, String>,
    private_subnet_v6: bool,
) -> bool {
    let Some(hostname) = leases.get(&neigh.mac) else {
        trace!("no lease for mac {}, skipping DNS update", neigh.mac);
        return false;
    };

    // Guard: never publish GUA to DNS when private_subnet_v6 is set.
    if let NeighbourAddress::Inet6(addr) = &neigh.inet
        && private_subnet_v6
        && is_gua_ipv6(addr)
    {
        debug!(
            "skipping GUA DNS publish for {} (private_subnet_v6)",
            hostname
        );
        return false;
    }

    let result = match &neigh.inet {
        NeighbourAddress::Inet6(addr) => updater.upsert_aaaa(hostname, *addr, DEFAULT_TTL).await,
        NeighbourAddress::Inet(addr) => updater.upsert_a(hostname, *addr, DEFAULT_TTL).await,
        _ => return false,
    };

    match result {
        Ok(()) => {
            info!("DNS update: added {} -> {:?}", hostname, neigh.inet);
            let ip = match &neigh.inet {
                NeighbourAddress::Inet6(addr) => IpAddr::V6(*addr),
                NeighbourAddress::Inet(addr) => IpAddr::V4(*addr),
                _ => return true,
            };
            if let Err(e) = updater.upsert_ptr(ip, hostname, DEFAULT_TTL).await {
                warn!("PTR update failed for {} ({}): {}", hostname, ip, e);
            }
            true
        }
        Err(e) => {
            error!("DNS update failed for {}: {}", hostname, e);
            false
        }
    }
}

/// Delete a specific DNS record directly by hostname and address.
pub(crate) async fn do_delete_dns(
    hostname: &str,
    inet: &NeighbourAddress,
    updater: &DnsUpdater,
) -> bool {
    let result = match inet {
        NeighbourAddress::Inet6(addr) => updater.delete_aaaa(hostname, *addr).await,
        NeighbourAddress::Inet(addr) => updater.delete_a(hostname, *addr).await,
        _ => return true,
    };

    match result {
        Ok(()) => {
            info!("DNS update: removed {} -> {:?}", hostname, inet);
            let ip = match inet {
                NeighbourAddress::Inet6(addr) => IpAddr::V6(*addr),
                NeighbourAddress::Inet(addr) => IpAddr::V4(*addr),
                _ => return true,
            };
            if let Err(e) = updater.delete_ptr_if_target(ip, hostname).await {
                warn!("PTR delete failed for {} ({}): {}", hostname, ip, e);
            }
            true
        }
        Err(e) => {
            error!("DNS delete failed for {}: {}", hostname, e);
            false
        }
    }
}

/// Whether the device with `mac` already has max (or more) ULA AAAA entries registered.
///
/// The ULA quota is per device (MAC), not per hostname: several clients can
/// share a sanitized DHCP name without competing for the same limit.
#[must_use = "predicate result is discarded"]
pub(crate) fn ula_at_limit(
    registered: &HashMap<(String, String), RegisteredEntry>,
    mac: &str,
    max: usize,
) -> bool {
    max > 0
        && registered
            .iter()
            .filter(|((_, ip), entry)| {
                entry.mac == mac
                    && ip
                        .parse::<Ipv6Addr>()
                        .is_ok_and(|a| if_ipv6_in_private_subnet(&a))
            })
            .count()
            >= max
}

/// Whether new_addr should replace an already-registered ULA address.
///
/// True only when new_addr is the DHCPv6-assigned address for this MAC and
/// that address is not already among the host's registered ULA entries.
#[must_use = "predicate result is discarded"]
pub(crate) fn prefers_new_ula(
    mac: &str,
    new_addr: Ipv6Addr,
    registered: &HashMap<(String, String), RegisteredEntry>,
    preferred_v6: &HashMap<String, Ipv6Addr>,
) -> bool {
    let Some(preferred) = preferred_v6.get(mac).copied() else {
        return false;
    };
    if preferred != new_addr {
        return false;
    }
    !registered
        .iter()
        .any(|((_, ip), entry)| entry.mac == mac && ip.parse::<Ipv6Addr>().ok() == Some(preferred))
}

/// Entries whose MAC now maps to a different hostname in the lease table.
fn renamed_keys(
    registered: &HashMap<(String, String), RegisteredEntry>,
    leases: &HashMap<String, String>,
) -> Vec<((String, String), String)> {
    registered
        .iter()
        .filter_map(|(key, entry)| {
            let current = leases.get(&entry.mac)?;
            (current != &entry.hostname).then(|| (key.clone(), current.clone()))
        })
        .collect()
}

/// Delete the A/AAAA for a renamed host and remove its PTR only when it still
/// points at the old name.
pub(crate) async fn delete_owned_record(
    hostname: &str,
    inet: &NeighbourAddress,
    updater: &DnsUpdater,
) -> bool {
    let result = match inet {
        NeighbourAddress::Inet6(addr) => updater.delete_aaaa(hostname, *addr).await,
        NeighbourAddress::Inet(addr) => updater.delete_a(hostname, *addr).await,
        _ => return true,
    };
    let ip = match inet {
        NeighbourAddress::Inet6(addr) => IpAddr::V6(*addr),
        NeighbourAddress::Inet(addr) => IpAddr::V4(*addr),
        _ => return true,
    };
    match result {
        Ok(()) => {
            if let Err(e) = updater.delete_ptr_if_target(ip, hostname).await {
                warn!("PTR cleanup failed for {} ({}): {}", hostname, ip, e);
            }
            true
        }
        Err(e) => {
            warn!(
                "rename cleanup: failed to delete {} -> {:?}: {}",
                hostname, inet, e
            );
            false
        }
    }
}

/// Remove DNS records for a host whose DHCP hostname changed.
///
/// The new (hostname, ip) key must already be registered before the old one is
/// removed, so a rename does not create a DNS gap.  Failed deletes are retried
/// on the next reconcile.
pub(crate) async fn prune_renamed(
    registered: &mut HashMap<(String, String), RegisteredEntry>,
    leases: &HashMap<String, String>,
    updater: &DnsUpdater,
) {
    for (old_key, new_hostname) in renamed_keys(registered, leases) {
        let ip_str = old_key.1.clone();
        let Ok(ip) = ip_str.parse::<IpAddr>() else {
            continue;
        };
        if !registered.contains_key(&(new_hostname.clone(), ip_str.clone())) {
            continue;
        }
        let Some(entry) = registered.get(&old_key) else {
            continue;
        };
        let old_hostname = entry.hostname.clone();
        let inet = match ip {
            IpAddr::V6(addr) => NeighbourAddress::Inet6(addr),
            IpAddr::V4(addr) => NeighbourAddress::Inet(addr),
        };
        if delete_owned_record(&old_hostname, &inet, updater).await {
            registered.remove(&old_key);
            info!(
                "rename cleanup: removed {} -> {} (new name {})",
                old_hostname, ip_str, new_hostname
            );
        }
    }
}

/// Select ULA AAAA keys to prune for the device `mac` so at most `max` remain.
///
/// Oldest entries (by `last_confirmed`) are selected first, and `protected`
/// (the just-registered key) is never selected even when it is the oldest.
fn ula_prune_keys(
    registered: &HashMap<(String, String), RegisteredEntry>,
    mac: &str,
    max: usize,
    protected: Option<&(String, String)>,
) -> Vec<(String, String)> {
    let mut ula_keys: Vec<((String, String), Instant)> = registered
        .iter()
        .filter(|((_, ip_str), entry)| {
            entry.mac == mac
                && ip_str
                    .parse::<Ipv6Addr>()
                    .is_ok_and(|a| if_ipv6_in_private_subnet(&a))
        })
        .map(|(key, entry)| (key.clone(), entry.last_confirmed))
        .collect();

    let excess = ula_keys.len().saturating_sub(max);
    if excess == 0 {
        return Vec::new();
    }

    // Sort oldest first (by last_confirmed asc).
    ula_keys.sort_by_key(|(_, last_confirmed)| *last_confirmed);
    ula_keys
        .into_iter()
        .filter(|(key, _)| protected != Some(key))
        .take(excess)
        .map(|(key, _)| key)
        .collect()
}

/// Enforce the per-device ULA AAAA limit after the new record is registered.
///
/// Prunes entries for `mac` down to `max`, oldest (`last_confirmed`) first,
/// while never selecting `protected`.  Records are deleted from DNS with
/// `do_delete_dns`; a failed delete is reinserted into `registered` so a
/// transient DNS failure leaves only a temporary excess, never a gap.
pub(crate) async fn prune_ula_for_host(
    mac: &str,
    max: usize,
    protected: &(String, String),
    registered: &mut HashMap<(String, String), RegisteredEntry>,
    updater: &DnsUpdater,
) {
    for key in ula_prune_keys(registered, mac, max, Some(protected)) {
        let Ok(addr) = key.1.parse::<Ipv6Addr>() else {
            continue;
        };
        let Some(entry) = registered.remove(&key) else {
            continue;
        };
        let inet = NeighbourAddress::Inet6(addr);
        if do_delete_dns(&entry.hostname, &inet, updater).await {
            info!(
                "ULA pruning: removed oldest {} -> {} for mac {}",
                entry.hostname, key.1, mac
            );
        } else {
            // DNS delete failed — reinsert so we don't leak an orphan.
            registered.insert(key, entry);
        }
    }
}

/// Probe a DNS orphan through the unicast NUD path when the cached kernel
/// entry still carries a valid unicast MAC; otherwise retain the raw ICMP
/// Echo fallback for entries the kernel no longer knows.
///
/// # Errors
///
/// Returns an error when the router interface index is unavailable or the
/// fallback ICMP Echo send fails.
async fn probe_orphan(
    handle: &Handle,
    observer: &Observer,
    prober: &mut Prober,
    failures: &mut ProbeFailures,
    router_ifindex: u32,
    ip: IpAddr,
) -> Result<bool, String> {
    if router_ifindex == 0 {
        return Err("router interface index unavailable (0)".to_owned());
    }
    if let Ok(Some(observed)) = observer.lookup(router_ifindex, ip)
        && let Some(mac) = link_layer_mac(&observed.message).map(format_mac)
        && known_unicast_mac(&mac).is_ok()
    {
        let state = Some(observed.message.header.state);
        let result = probe_known_neighbour(handle, router_ifindex, ip, &mac, state).await;
        failures.report(ip, &result);
        return result;
    }
    let result = match ip {
        IpAddr::V6(addr) => prober.send_icmpv6_echo(addr, router_ifindex),
        IpAddr::V4(addr) => prober.send_icmpv4_echo(addr, router_ifindex),
    };
    result.map(|_| true).map_err(|error| error.to_string())
}

/// Reconcile the in-memory `registered` map against the live DNS zone obtained via AXFR.
///
/// Corrections are made on each call:
/// 1. **Stale records** -- DNS records that fail prefix/subnet filtering are deleted
///    immediately (they belong to a prefix that is no longer active on the router).
/// 2. **DNS orphans** -- records present in DNS but absent from `registered`.
///    These are probed first; only deleted after a grace period (2× probe_interval)
///    of persistent absence, avoiding transient DNS churn.
/// 3. **Registered orphans** -- entries in `registered` that are missing from DNS (e.g.
///    because hickory-dns restarted and lost its in-memory state).  These are re-pushed
///    via DNS UPDATE so the zone stays consistent.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn reconcile_dns(
    updater: &DnsUpdater,
    registered: &mut HashMap<(String, String), RegisteredEntry>,
    leases: &HashMap<String, String>,
    active_prefixes: &[LanPrefix],
    private_subnet_v4: bool,
    private_subnet_v6: bool,
    prober: &mut Prober,
    handle: &Handle,
    observer: &Observer,
    failures: &mut ProbeFailures,
    router_ifindex: u32,
    orphan_since: &mut HashMap<(String, String), Instant>,
    grace_period: Duration,
    last_axfr_hostnames: &mut HashSet<String>,
    reachable_entries: Option<&HashSet<(u32, String)>>,
) {
    // Drop DNS records for hostnames that changed while keeping the new name.
    prune_renamed(registered, leases, updater).await;

    let now = Instant::now();

    let dns_records = match updater.axfr_records().await {
        Ok(r) => r,
        Err(e) => {
            warn!("AXFR reconciliation failed: {}", e);
            return;
        }
    };

    // Cache hostnames seen in AXFR for lease cleanup cross-reference.
    last_axfr_hostnames.clear();
    for (hostname, _) in &dns_records {
        last_axfr_hostnames.insert(hostname.clone());
    }

    // Only consider records whose hostname appears in the lease table; this avoids
    // accidentally touching manually-added records or the router's own addresses.
    let lease_hostnames: HashSet<&str> = leases.values().map(String::as_str).collect();

    // Set of (hostname, ip_str) tuples for DNS records that pass all filters.
    // Uses (hostname, ip) as the key to avoid shadowing when two different
    // hostnames share the same IP.
    let mut dns_keys: HashSet<(String, String)> = HashSet::new();

    for (hostname, ip) in &dns_records {
        if !lease_hostnames.contains(hostname.as_str()) {
            continue;
        }
        let passes = match ip {
            IpAddr::V6(addr) => {
                let subnet_ok = !private_subnet_v6 || if_ipv6_in_private_subnet(addr);
                let prefix_ok = ipv6_passes_active_prefix(*addr, active_prefixes);
                subnet_ok && prefix_ok
            }
            IpAddr::V4(addr) => !private_subnet_v4 || if_ipv4_in_private_subnet(addr),
        };

        if passes {
            dns_keys.insert((hostname.clone(), ip.to_string()));
        } else {
            // Stale record (wrong prefix / subnet) -- remove from DNS.
            let result = match ip {
                IpAddr::V6(addr) => updater.delete_aaaa(hostname, *addr).await,
                IpAddr::V4(addr) => updater.delete_a(hostname, *addr).await,
            };
            match result {
                Ok(()) => {
                    info!("reconcile: deleted stale DNS {} -> {}", hostname, ip);
                    if let Err(e) = updater.delete_ptr_if_target(*ip, hostname).await {
                        warn!(
                            "reconcile: PTR delete failed for stale {} {}: {}",
                            hostname, ip, e
                        );
                    }
                }
                Err(e) => warn!(
                    "reconcile: failed to delete stale DNS {} {}: {}",
                    hostname, ip, e
                ),
            }
        }
    }

    // --- DNS orphans (in DNS but not in registered) ---
    // Two-pass with limited repeat-probing during grace:
    //  - First time: probe and start tracking.
    //  - Within grace: up to MAX_ORPHAN_PROBES_PER_RECONCILE tracked orphans
    //    are re-probed each reconcile run so a single dropped probe doesn't
    //    cause premature deletion.
    //  - Grace expired and still not registered: delete from DNS.
    const MAX_ORPHAN_PROBES_PER_RECONCILE: usize = 2;
    let mut orphan_probe_sent = 0usize;

    for (hostname, ip_str) in &dns_keys {
        let key = (hostname.clone(), ip_str.clone());
        if registered.contains_key(&key) {
            // No longer orphan — clear tracking.
            orphan_since.remove(&key);
            continue;
        }

        let first_seen = match orphan_since.get(&key) {
            Some(ts) => *ts,
            None => {
                // First time seeing this orphan — probe, don't delete yet.
                info!("reconcile: DNS orphan {} -> {}, probing", hostname, ip_str);
                if let Ok(ip) = ip_str.parse::<IpAddr>()
                    && let Err(error) =
                        probe_orphan(handle, observer, &mut *prober, failures, router_ifindex, ip)
                            .await
                {
                    trace!(
                        "reconcile: DNS orphan probe failed for {} -> {}: {}",
                        hostname, ip_str, error
                    );
                }
                let ts = Instant::now();
                orphan_since.insert(key, ts);
                continue;
            }
        };

        // Already tracked — check if grace period expired.
        if now.duration_since(first_seen) < grace_period {
            // Within grace: re-probe a limited number of tracked orphans per run
            // so a single lost probe doesn't cause spurious deletion.
            if orphan_probe_sent < MAX_ORPHAN_PROBES_PER_RECONCILE {
                if let Ok(ip) = ip_str.parse::<IpAddr>()
                    && let Err(error) =
                        probe_orphan(handle, observer, &mut *prober, failures, router_ifindex, ip)
                            .await
                {
                    trace!(
                        "reconcile: DNS orphan probe failed for {} -> {}: {}",
                        hostname, ip_str, error
                    );
                }
                orphan_probe_sent = orphan_probe_sent.saturating_add(1);
                trace!(
                    "reconcile: re-probed DNS orphan {} -> {} during grace",
                    hostname, ip_str
                );
            }
            continue;
        }

        // Grace period expired — delete from DNS.
        info!(
            "reconcile: DNS orphan {} -> {} expired grace, deleting",
            hostname, ip_str
        );
        let del_result = match ip_str.parse::<IpAddr>() {
            Ok(IpAddr::V6(addr)) => updater.delete_aaaa(hostname, addr).await,
            Ok(IpAddr::V4(addr)) => updater.delete_a(hostname, addr).await,
            _ => continue,
        };
        match del_result {
            Ok(()) => {
                info!("reconcile: deleted orphan DNS {} -> {}", hostname, ip_str);
                if let Ok(ip) = ip_str.parse::<IpAddr>()
                    && let Err(e) = updater.delete_ptr_if_target(ip, hostname).await
                {
                    warn!(
                        "reconcile: PTR delete failed for orphan {} {}: {}",
                        hostname, ip_str, e
                    );
                }
            }
            Err(e) => warn!(
                "reconcile: failed to delete orphan {} {}: {}",
                hostname, ip_str, e
            ),
        }
        orphan_since.remove(&key);
    }

    // Prune orphan_since entries whose DNS record no longer appears in AXFR
    // (e.g. deleted externally or the hostname fell out of the lease table).
    // Without this, orphan_since would leak small entries indefinitely.
    orphan_since.retain(|key, _| dns_keys.contains(key));

    // --- Registered orphans (in registered but not in DNS) ---
    for ((hostname, ip_str), entry) in registered.iter() {
        if dns_keys.contains(&(hostname.clone(), ip_str.clone())) {
            continue;
        }
        // Never re-push a record whose hostname is already stale.
        if let Some(current) = leases.get(&entry.mac)
            && current != hostname
        {
            continue;
        }
        if let Some(reachable) = reachable_entries
            && !reachable.contains(&(entry.ifindex, ip_str.clone()))
        {
            trace!(
                "reconcile: skip re-push {} -> {} (not currently Reachable)",
                hostname, ip_str
            );
            continue;
        }

        trace!(
            "reconcile: registered orphan {} -> {}, re-pushing",
            hostname, ip_str
        );

        let result = match ip_str.parse::<IpAddr>() {
            Ok(IpAddr::V6(addr)) => updater.upsert_aaaa(hostname, addr, DEFAULT_TTL).await,
            Ok(IpAddr::V4(addr)) => updater.upsert_a(hostname, addr, DEFAULT_TTL).await,
            _ => continue,
        };
        match result {
            Ok(()) => {
                info!("reconcile: re-pushed {} -> {}", hostname, ip_str);
                if let Ok(ip) = ip_str.parse::<IpAddr>()
                    && let Err(e) = updater.upsert_ptr(ip, hostname, DEFAULT_TTL).await
                {
                    warn!(
                        "reconcile: PTR re-push failed for {} {}: {}",
                        hostname, ip_str, e
                    );
                }
            }
            Err(e) => warn!(
                "reconcile: failed to re-push {} {}: {}",
                hostname, ip_str, e
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(hostname: &str, mac: &str) -> RegisteredEntry {
        RegisteredEntry {
            hostname: hostname.to_owned(),
            mac: mac.to_owned(),
            last_confirmed: Instant::now(),
            next_probe_due: Instant::now(),
            ifindex: 1,
        }
    }

    fn entry_at(hostname: &str, mac: &str, last_confirmed: Instant) -> RegisteredEntry {
        RegisteredEntry {
            hostname: hostname.to_owned(),
            mac: mac.to_owned(),
            last_confirmed,
            next_probe_due: last_confirmed,
            ifindex: 1,
        }
    }

    #[test]
    fn renamed_keys_only_returns_changed_macs() {
        let mut registered = HashMap::new();
        registered.insert(
            ("old".to_string(), "10.0.0.5".to_string()),
            entry("old", "aa:aa:aa:aa:aa:aa"),
        );
        registered.insert(
            ("same".to_string(), "10.0.0.6".to_string()),
            entry("same", "bb:bb:bb:bb:bb:bb"),
        );
        registered.insert(
            ("orphan".to_string(), "10.0.0.7".to_string()),
            entry("orphan", "cc:cc:cc:cc:cc:cc"),
        );

        let mut leases = HashMap::new();
        leases.insert("aa:aa:aa:aa:aa:aa".to_string(), "new".to_string());
        leases.insert("bb:bb:bb:bb:bb:bb".to_string(), "same".to_string());

        let keys = renamed_keys(&registered, &leases);
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].0.0, "old");
        assert_eq!(keys[0].1, "new");
    }

    #[test]
    fn prefers_new_ula_cases() {
        let preferred_addr: Ipv6Addr = "fd12:3456:789a::ff3".parse().unwrap();
        let other_addr: Ipv6Addr = "fd12:3456:789a::1234".parse().unwrap();
        let mut preferred = HashMap::new();
        preferred.insert("aa:aa:aa:aa:aa:aa".to_string(), preferred_addr);

        let empty = HashMap::new();
        assert!(prefers_new_ula(
            "aa:aa:aa:aa:aa:aa",
            preferred_addr,
            &empty,
            &preferred
        ));
        assert!(!prefers_new_ula(
            "aa:aa:aa:aa:aa:aa",
            other_addr,
            &empty,
            &preferred
        ));
        assert!(!prefers_new_ula(
            "bb:bb:bb:bb:bb:bb",
            preferred_addr,
            &empty,
            &preferred
        ));

        let mut registered = HashMap::new();
        registered.insert(
            ("h".to_string(), preferred_addr.to_string()),
            entry("h", "aa:aa:aa:aa:aa:aa"),
        );
        assert!(!prefers_new_ula(
            "aa:aa:aa:aa:aa:aa",
            preferred_addr,
            &registered,
            &preferred
        ));
    }

    #[test]
    fn ula_at_limit_counts_only_ula_for_mac() {
        let mut registered = HashMap::new();
        registered.insert(
            ("h".to_string(), "fd12:3456:789a::1".to_string()),
            entry("h", "aa:aa:aa:aa:aa:aa"),
        );
        registered.insert(
            ("h".to_string(), "10.0.0.5".to_string()),
            entry("h", "aa:aa:aa:aa:aa:aa"),
        );
        registered.insert(
            ("h".to_string(), "fd12:3456:789a::2".to_string()),
            entry("h", "bb:bb:bb:bb:bb:bb"),
        );

        assert!(ula_at_limit(&registered, "aa:aa:aa:aa:aa:aa", 1));
        assert!(!ula_at_limit(&registered, "aa:aa:aa:aa:aa:aa", 2));
        assert!(ula_at_limit(&registered, "bb:bb:bb:bb:bb:bb", 1));
        assert!(!ula_at_limit(&registered, "bb:bb:bb:bb:bb:bb", 2));
        assert!(!ula_at_limit(&registered, "cc:cc:cc:cc:cc:cc", 1));
        assert!(!ula_at_limit(&registered, "aa:aa:aa:aa:aa:aa", 0));
    }

    #[test]
    fn ula_prune_keys_protects_oldest_entry() {
        let mac = "aa:aa:aa:aa:aa:aa";
        let now = Instant::now();
        let protected = ("new".to_string(), "fd12:3456:789a::3".to_string());
        let other = ("mid".to_string(), "fd12:3456:789a::2".to_string());
        let mut registered = HashMap::new();
        registered.insert(protected.clone(), entry_at("new", mac, now));
        registered.insert(
            other.clone(),
            entry_at("mid", mac, now + Duration::from_secs(1)),
        );
        registered.insert(
            ("newest".to_string(), "fd12:3456:789a::4".to_string()),
            entry_at("newest", mac, now + Duration::from_secs(2)),
        );

        // The protected key is the oldest, but the next-oldest key is pruned
        // instead so the newly registered address always survives.
        assert_eq!(
            ula_prune_keys(&registered, mac, 2, Some(&protected)),
            vec![other]
        );
    }

    #[test]
    fn ula_prune_keys_selects_nothing_at_exact_max() {
        let mac = "aa:aa:aa:aa:aa:aa";
        let now = Instant::now();
        let protected = ("h1".to_string(), "fd12:3456:789a::1".to_string());
        let mut registered = HashMap::new();
        registered.insert(protected.clone(), entry_at("h1", mac, now));
        registered.insert(
            ("h2".to_string(), "fd12:3456:789a::2".to_string()),
            entry_at("h2", mac, now + Duration::from_secs(1)),
        );

        assert!(ula_prune_keys(&registered, mac, 2, Some(&protected)).is_empty());
    }

    #[test]
    fn ula_prune_keys_selects_oldest_first_for_excess() {
        let mac = "aa:aa:aa:aa:aa:aa";
        let other_mac = "bb:bb:bb:bb:bb:bb";
        let now = Instant::now();
        let mut registered = HashMap::new();
        // IPv4 and other-device entries are never candidates.
        registered.insert(
            ("v4".to_string(), "10.0.0.5".to_string()),
            entry_at("v4", mac, now),
        );
        registered.insert(
            ("foreign".to_string(), "fd12:3456:789a::9".to_string()),
            entry_at("foreign", other_mac, now),
        );
        registered.insert(
            ("old".to_string(), "fd12:3456:789a::1".to_string()),
            entry_at("old", mac, now + Duration::from_secs(1)),
        );
        registered.insert(
            ("mid".to_string(), "fd12:3456:789a::2".to_string()),
            entry_at("mid", mac, now + Duration::from_secs(2)),
        );
        registered.insert(
            ("newest".to_string(), "fd12:3456:789a::3".to_string()),
            entry_at("newest", mac, now + Duration::from_secs(3)),
        );

        // Three ULA records for this MAC, max 1 -> excess 2, oldest first.
        assert_eq!(
            ula_prune_keys(&registered, mac, 1, None),
            vec![
                ("old".to_string(), "fd12:3456:789a::1".to_string()),
                ("mid".to_string(), "fd12:3456:789a::2".to_string()),
            ]
        );
    }
}
