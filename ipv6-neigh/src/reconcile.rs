use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv6Addr};
use std::time::{Duration, Instant};

use log::{debug, error, info, trace, warn};
use rtnetlink::Handle;

use crate::db::DnsUpdater;
use crate::filter::{
    if_ipv4_in_private_subnet, if_ipv6_in_private_subnet, ipv6_passes_active_prefix, should_skip_v6,
};
use crate::observer::Observer;
use crate::probe::{
    ProbeFailures, Prober, known_unicast_mac_bytes, link_layer_mac, probe_known_neighbour,
};
use crate::types::{DEFAULT_TTL, HostIpMap, LanPrefix, Neigh, RegisteredEntry, format_mac};

/// Maximum tracked orphans re-probed per reconcile run during grace.
const MAX_ORPHAN_PROBES_PER_RECONCILE: usize = 2;
/// Stop issuing further DNS updates in one reconcile pass after this many consecutive errors.
const MAX_CONSECUTIVE_DNS_ERRORS: usize = 3;

#[derive(Default)]
struct DnsCircuitBreaker {
    consecutive_errors: usize,
}

impl DnsCircuitBreaker {
    fn record_ok(&mut self) {
        self.consecutive_errors = 0;
    }

    /// Increments the consecutive error count; returns `true` when the circuit trips.
    #[must_use = "circuit breaker trip status is discarded"]
    fn record_err(&mut self) -> bool {
        self.consecutive_errors = self.consecutive_errors.saturating_add(1);
        self.consecutive_errors >= MAX_CONSECUTIVE_DNS_ERRORS
    }
}

/// True when every router IP has a matching `(router_hostname, ip)` record in AXFR.
#[must_use = "router record check result is discarded"]
fn has_all_router_records(
    dns_records: &[(String, IpAddr)],
    router_hostname: &str,
    router_addrs: &HashSet<IpAddr>,
) -> bool {
    router_addrs.iter().all(|ip| {
        dns_records
            .iter()
            .any(|(host, rec_ip)| host == router_hostname && rec_ip == ip)
    })
}

pub(crate) async fn process_new_neigh(
    neigh: &Neigh,
    updater: &DnsUpdater,
    leases: &HashMap<[u8; 6], String>,
    private_subnet_v6: bool,
) -> bool {
    let Some(hostname) = neigh.mac.bytes().and_then(|mac| leases.get(&mac)) else {
        trace!("no lease for mac {}, skipping DNS update", neigh.mac);
        return false;
    };

    // Guard: never publish non-ULA (when private_subnet_v6) or link-local IPv6 to DNS.
    if let IpAddr::V6(addr) = neigh.inet
        && should_skip_v6(&addr, private_subnet_v6)
    {
        debug!("skipping IPv6 DNS publish for {hostname} ({addr})");
        return false;
    }

    let result = match neigh.inet {
        IpAddr::V6(addr) => updater.upsert_aaaa(hostname, addr, DEFAULT_TTL).await,
        IpAddr::V4(addr) => updater.upsert_a(hostname, addr, DEFAULT_TTL).await,
    };

    match result {
        Ok(()) => {
            info!("DNS update: added {} -> {}", hostname, neigh.inet);
            // PTR update is best-effort after A/AAAA succeeds.
            if let Err(e) = updater.upsert_ptr(neigh.inet, hostname, DEFAULT_TTL).await {
                warn!("PTR update failed for {} ({}): {}", hostname, neigh.inet, e);
            }
            true
        }
        Err(e) => {
            error!("DNS update failed for {hostname}: {e}");
            false
        }
    }
}

pub(crate) async fn do_delete_dns(hostname: &str, ip: IpAddr, updater: &DnsUpdater) -> bool {
    let result = match ip {
        IpAddr::V6(addr) => updater.delete_aaaa(hostname, addr).await,
        IpAddr::V4(addr) => updater.delete_a(hostname, addr).await,
    };

    match result {
        Ok(()) => {
            info!("DNS update: removed {hostname} -> {ip}");
            if let Err(e) = updater.delete_ptr_if_target(ip, hostname).await {
                warn!("PTR delete failed for {hostname} ({ip}): {e}");
            }
            true
        }
        Err(e) => {
            error!("DNS delete failed for {hostname}: {e}");
            false
        }
    }
}

fn is_ula(ip: IpAddr) -> bool {
    matches!(ip, IpAddr::V6(addr) if if_ipv6_in_private_subnet(&addr))
}

/// Whether `mac` already has `max` ULA entries. Quota is per device MAC, not per
/// hostname: several clients can share a sanitized DHCP name.
#[must_use = "predicate result is discarded"]
pub(crate) fn ula_at_limit(
    registered: &HostIpMap<RegisteredEntry>,
    mac: [u8; 6],
    max: usize,
) -> bool {
    max > 0
        && registered
            .iter()
            .filter(|((_, ip), entry)| entry.mac == mac && is_ula(*ip))
            .count()
            >= max
}

/// True only when `new_addr` is the DHCPv6-preferred address for `mac` and not yet registered.
#[must_use = "predicate result is discarded"]
pub(crate) fn prefers_new_ula(
    mac: [u8; 6],
    new_addr: Ipv6Addr,
    registered: &HostIpMap<RegisteredEntry>,
    preferred_v6: &HashMap<[u8; 6], Ipv6Addr>,
) -> bool {
    let Some(preferred) = preferred_v6.get(&mac).copied() else {
        return false;
    };
    if preferred != new_addr {
        return false;
    }
    !registered
        .iter()
        .any(|((_, ip), entry)| entry.mac == mac && ip == IpAddr::V6(preferred))
}

/// New `(hostname, ip)` targets whose old-hostname entry can be pruned without a DNS gap.
/// Borrows strings from `leases` so callers do not clone registered keys before extraction.
fn ready_renamed_targets<'a>(
    registered: &HostIpMap<RegisteredEntry>,
    leases: &'a HashMap<[u8; 6], String>,
) -> HashSet<(&'a str, IpAddr)> {
    registered
        .iter()
        .filter_map(|((hostname, ip), entry)| {
            let current = leases.get(&entry.mac)?.as_str();
            (current != hostname && registered.contains_key(current, ip)).then_some((current, ip))
        })
        .collect()
}

pub(crate) async fn delete_owned_record(hostname: &str, ip: IpAddr, updater: &DnsUpdater) -> bool {
    let result = match ip {
        IpAddr::V6(addr) => updater.delete_aaaa(hostname, addr).await,
        IpAddr::V4(addr) => updater.delete_a(hostname, addr).await,
    };
    match result {
        Ok(()) => {
            if let Err(e) = updater.delete_ptr_if_target(ip, hostname).await {
                warn!("PTR cleanup failed for {hostname} ({ip}): {e}");
            }
            true
        }
        Err(e) => {
            warn!("rename cleanup: failed to delete {hostname} -> {ip}: {e}");
            false
        }
    }
}

/// Delete old-name DNS records; new key must be registered (no DNS gap); failed deletes retry.
pub(crate) async fn prune_renamed(
    registered: &mut HostIpMap<RegisteredEntry>,
    leases: &HashMap<[u8; 6], String>,
    updater: &DnsUpdater,
) {
    let ready_targets = ready_renamed_targets(registered, leases);
    if ready_targets.is_empty() {
        return;
    }
    let renamed = registered.extract_if(|old_hostname, ip, entry| {
        leases.get(&entry.mac).is_some_and(|current| {
            current != old_hostname && ready_targets.contains(&(current, ip))
        })
    });
    for ((old_hostname, ip), entry) in renamed {
        let new_hostname = leases.get(&entry.mac).map_or("", String::as_str);
        if delete_owned_record(&old_hostname, ip, updater).await {
            info!("rename cleanup: removed {old_hostname} -> {ip} (new name {new_hostname})");
        } else {
            registered.insert((old_hostname, ip), entry);
        }
    }
}

type KeyedEntry = ((String, IpAddr), RegisteredEntry);

/// Split candidate ULA entries into `(to_prune, to_keep)`, oldest `last_confirmed` first;
/// `protected` is never chosen.
fn split_ula_prune_entries(
    mut candidates: Vec<KeyedEntry>,
    excess: usize,
    protected: Option<(&str, IpAddr)>,
) -> (Vec<KeyedEntry>, Vec<KeyedEntry>) {
    if excess == 0 {
        return (Vec::new(), candidates);
    }
    candidates.sort_by_key(|(_, entry)| entry.last_confirmed);
    let mut to_prune = Vec::with_capacity(excess.min(candidates.len()));
    let mut to_keep = Vec::with_capacity(candidates.len().saturating_sub(excess));
    for item in candidates {
        let is_protected = protected == Some((item.0.0.as_str(), item.0.1));
        if !is_protected && to_prune.len() < excess {
            to_prune.push(item);
        } else {
            to_keep.push(item);
        }
    }
    (to_prune, to_keep)
}

/// Prune `mac` ULA records to `max`; failed deletes are reinserted (temporary excess, no gap).
pub(crate) async fn prune_ula_for_host(
    mac: [u8; 6],
    max: usize,
    protected: (&str, IpAddr),
    registered: &mut HostIpMap<RegisteredEntry>,
    updater: &DnsUpdater,
) {
    let ula_count: usize = registered
        .iter()
        .filter(|((_, ip), entry)| entry.mac == mac && is_ula(*ip))
        .count();
    let excess: usize = ula_count.saturating_sub(max);
    if excess == 0 {
        return;
    }
    let candidates = registered.extract_if(|hostname, ip, entry| {
        entry.mac == mac && is_ula(ip) && (hostname, ip) != protected
    });
    let (to_prune, to_keep) = split_ula_prune_entries(candidates, excess, Some(protected));
    for (key, entry) in to_keep {
        registered.insert(key, entry);
    }
    for (key, entry) in to_prune {
        if do_delete_dns(&key.0, key.1, updater).await {
            info!(
                "ULA pruning: removed oldest {} -> {} for mac {}",
                key.0,
                key.1,
                format_mac(&mac)
            );
        } else {
            registered.insert(key, entry);
        }
    }
}

/// Probe via unicast NUD when a cached kernel entry has a valid unicast MAC; else raw ICMP Echo.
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
        && let Some(mac) = link_layer_mac(&observed.message)
        && let Ok(mac) = known_unicast_mac_bytes(mac)
    {
        let state = Some(observed.message.header.state);
        let result = probe_known_neighbour(handle, router_ifindex, ip, mac, state).await;
        failures.report(ip, &result);
        return result;
    }
    let result = match ip {
        IpAddr::V6(addr) => prober.send_icmpv6_echo(addr, router_ifindex),
        IpAddr::V4(addr) => prober.send_icmpv4_echo(addr, router_ifindex),
    };
    result.map(|_| true).map_err(|error| error.to_string())
}

/// Reconcile `registered` against the AXFR zone: stale records are deleted immediately,
/// DNS orphans are probed and deleted after the grace period, registered orphans re-pushed.
/// TTL only bounds resolver caches, not authoritative records; hickory-dns restart can
/// lose its journal, so records missing from DNS are re-pushed.
/// Returns `true` when any expected router record `(router_hostname, ip)` was absent
/// from the AXFR snapshot (and the reconcile pass did not trip the DNS circuit breaker).
#[allow(
    clippy::too_many_arguments,
    reason = "single reconciliation entry point threads shared daemon state"
)]
pub(crate) async fn reconcile_dns(
    updater: &DnsUpdater,
    registered: &mut HostIpMap<RegisteredEntry>,
    leases: &HashMap<[u8; 6], String>,
    active_prefixes: &[LanPrefix],
    private_subnet_v4: bool,
    private_subnet_v6: bool,
    prober: &mut Prober,
    handle: &Handle,
    observer: &Observer,
    failures: &mut ProbeFailures,
    router_ifindex: u32,
    orphan_since: &mut HostIpMap<Instant>,
    grace_period: Duration,
    last_axfr_hostnames: &mut HashSet<String>,
    reachable_entries: Option<&HashSet<(u32, IpAddr)>>,
    router_identity: Option<(&str, &HashSet<IpAddr>)>,
) -> bool {
    prune_renamed(registered, leases, updater).await;

    let now = Instant::now();

    let dns_records = match updater.axfr_records().await {
        Ok(r) => r,
        Err(e) => {
            warn!("AXFR reconciliation failed: {e}");
            return false;
        }
    };

    // Check router's own records before filtering AXFR down to leased hostnames.
    let router_records_missing = router_identity
        .is_some_and(|(hostname, addrs)| !has_all_router_records(&dns_records, hostname, addrs));

    // Only records under a leased hostname are touched (avoids manual/router records).
    let lease_hostnames: HashSet<&str> = leases.values().map(String::as_str).collect();

    last_axfr_hostnames.clear();

    let mut dns_keys: Vec<(&str, IpAddr)> = Vec::new();
    let mut breaker = DnsCircuitBreaker::default();

    for (hostname, ip) in dns_records {
        let Some(&lease_hostname) = lease_hostnames.get(hostname.as_str()) else {
            continue;
        };
        // Only leased hostnames are tracked for DHCP lease retention.
        last_axfr_hostnames.insert(hostname);
        let passes = match ip {
            IpAddr::V6(addr) => {
                let subnet_ok = !private_subnet_v6 || if_ipv6_in_private_subnet(&addr);
                let prefix_ok = ipv6_passes_active_prefix(addr, active_prefixes);
                subnet_ok && prefix_ok
            }
            IpAddr::V4(addr) => !private_subnet_v4 || if_ipv4_in_private_subnet(addr),
        };

        if passes {
            dns_keys.push((lease_hostname, ip));
        } else {
            // Stale record (wrong prefix/subnet) -- delete immediately.
            let result = match ip {
                IpAddr::V6(addr) => updater.delete_aaaa(lease_hostname, addr).await,
                IpAddr::V4(addr) => updater.delete_a(lease_hostname, addr).await,
            };
            match result {
                Ok(()) => {
                    breaker.record_ok();
                    info!("reconcile: deleted stale DNS {lease_hostname} -> {ip}");
                    if let Err(e) = updater.delete_ptr_if_target(ip, lease_hostname).await {
                        warn!("reconcile: PTR delete failed for stale {lease_hostname} {ip}: {e}");
                    }
                }
                Err(e) => {
                    warn!("reconcile: failed to delete stale DNS {lease_hostname} {ip}: {e}");
                    if breaker.record_err() {
                        warn!(
                            "reconcile: aborting pass after {MAX_CONSECUTIVE_DNS_ERRORS} consecutive DNS errors"
                        );
                        return false;
                    }
                }
            }
        }
    }
    // Sorted so contains_dns_key can binary-search by (&str, IpAddr) parts.
    dns_keys.sort_unstable();
    dns_keys.dedup();

    let mut orphan_probe_sent = 0usize;

    for &(hostname, ip) in &dns_keys {
        if registered.contains_key(hostname, ip) {
            orphan_since.remove(hostname, ip);
            continue;
        }

        let Some(first_seen) = orphan_since.get(hostname, ip).copied() else {
            info!("reconcile: DNS orphan {hostname} -> {ip}, probing");
            if let Err(error) =
                probe_orphan(handle, observer, &mut *prober, failures, router_ifindex, ip).await
            {
                trace!("reconcile: DNS orphan probe failed for {hostname} -> {ip}: {error}");
            }
            let ts = Instant::now();
            orphan_since.insert((hostname.to_owned(), ip), ts);
            continue;
        };

        if now.duration_since(first_seen) < grace_period {
            if orphan_probe_sent < MAX_ORPHAN_PROBES_PER_RECONCILE {
                if let Err(error) =
                    probe_orphan(handle, observer, &mut *prober, failures, router_ifindex, ip).await
                {
                    trace!("reconcile: DNS orphan probe failed for {hostname} -> {ip}: {error}");
                }
                orphan_probe_sent = orphan_probe_sent.saturating_add(1);
                trace!("reconcile: re-probed DNS orphan {hostname} -> {ip} during grace");
            }
            continue;
        }

        info!("reconcile: DNS orphan {hostname} -> {ip} expired grace, deleting");
        let del_result = match ip {
            IpAddr::V6(addr) => updater.delete_aaaa(hostname, addr).await,
            IpAddr::V4(addr) => updater.delete_a(hostname, addr).await,
        };
        match del_result {
            Ok(()) => {
                breaker.record_ok();
                info!("reconcile: deleted orphan DNS {hostname} -> {ip}");
                if let Err(e) = updater.delete_ptr_if_target(ip, hostname).await {
                    warn!("reconcile: PTR delete failed for orphan {hostname} {ip}: {e}");
                }
            }
            Err(e) => {
                warn!("reconcile: failed to delete orphan {hostname} {ip}: {e}");
                if breaker.record_err() {
                    warn!(
                        "reconcile: aborting pass after {MAX_CONSECUTIVE_DNS_ERRORS} consecutive DNS errors"
                    );
                    orphan_since.remove(hostname, ip);
                    return false;
                }
            }
        }
        orphan_since.remove(hostname, ip);
    }

    // Drop orphan_since entries whose DNS record vanished from AXFR (prevents leak).
    orphan_since.retain(|hostname, ip, _| contains_dns_key(&dns_keys, hostname, ip));

    for ((hostname, ip), entry) in registered.iter() {
        if contains_dns_key(&dns_keys, hostname, ip) {
            continue;
        }
        // Never re-push a record whose hostname is already stale.
        if let Some(current) = leases.get(&entry.mac)
            && current != hostname
        {
            continue;
        }
        if let Some(reachable) = reachable_entries
            && !reachable.contains(&(entry.ifindex, ip))
        {
            // Skip re-push when not currently Reachable.
            trace!("reconcile: skip re-push {hostname} -> {ip} (not currently Reachable)");
            continue;
        }

        trace!("reconcile: registered orphan {hostname} -> {ip}, re-pushing");

        let result = match ip {
            IpAddr::V6(addr) => updater.upsert_aaaa(hostname, addr, DEFAULT_TTL).await,
            IpAddr::V4(addr) => updater.upsert_a(hostname, addr, DEFAULT_TTL).await,
        };
        match result {
            Ok(()) => {
                breaker.record_ok();
                info!("reconcile: re-pushed {hostname} -> {ip}");
                if let Err(e) = updater.upsert_ptr(ip, hostname, DEFAULT_TTL).await {
                    warn!("reconcile: PTR re-push failed for {hostname} {ip}: {e}");
                }
            }
            Err(e) => {
                warn!("reconcile: failed to re-push {hostname} {ip}: {e}");
                if breaker.record_err() {
                    warn!(
                        "reconcile: aborting pass after {MAX_CONSECUTIVE_DNS_ERRORS} consecutive DNS errors"
                    );
                    return false;
                }
            }
        }
    }

    router_records_missing
}

fn contains_dns_key(dns_keys: &[(&str, IpAddr)], hostname: &str, ip: IpAddr) -> bool {
    dns_keys.binary_search(&(hostname, ip)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_mac(value: &str) -> [u8; 6] {
        crate::types::parse_mac(value).expect("valid test MAC")
    }

    fn entry(mac: &str) -> RegisteredEntry {
        RegisteredEntry {
            mac: test_mac(mac),
            last_confirmed: Instant::now(),
            next_probe_due: Instant::now(),
            ifindex: 1,
        }
    }

    fn entry_at(mac: &str, last_confirmed: Instant) -> RegisteredEntry {
        RegisteredEntry {
            mac: test_mac(mac),
            last_confirmed,
            next_probe_due: last_confirmed,
            ifindex: 1,
        }
    }

    #[test]
    fn ready_renamed_targets_only_returns_changed_registered_macs() {
        let ip5: IpAddr = "10.0.0.5".parse().unwrap();
        let ip6: IpAddr = "10.0.0.6".parse().unwrap();
        let ip7: IpAddr = "10.0.0.7".parse().unwrap();
        let mut registered = HostIpMap::new();
        registered.insert(("old".to_string(), ip5), entry("aa:aa:aa:aa:aa:aa"));
        registered.insert(("same".to_string(), ip6), entry("bb:bb:bb:bb:bb:bb"));
        registered.insert(("orphan".to_string(), ip7), entry("cc:cc:cc:cc:cc:cc"));

        let mut leases = HashMap::new();
        leases.insert(test_mac("aa:aa:aa:aa:aa:aa"), "new".to_string());
        leases.insert(test_mac("bb:bb:bb:bb:bb:bb"), "same".to_string());

        assert!(ready_renamed_targets(&registered, &leases).is_empty());

        registered.insert(("new".to_string(), ip5), entry("aa:aa:aa:aa:aa:aa"));
        assert_eq!(
            ready_renamed_targets(&registered, &leases),
            HashSet::from([("new", ip5)])
        );
    }

    #[test]
    fn prefers_new_ula_cases() {
        let preferred_addr: Ipv6Addr = "fd12:3456:789a::ff3".parse().unwrap();
        let other_addr: Ipv6Addr = "fd12:3456:789a::1234".parse().unwrap();
        let mut preferred = HashMap::new();
        preferred.insert(test_mac("aa:aa:aa:aa:aa:aa"), preferred_addr);

        let empty = HostIpMap::new();
        assert!(prefers_new_ula(
            test_mac("aa:aa:aa:aa:aa:aa"),
            preferred_addr,
            &empty,
            &preferred
        ));
        assert!(!prefers_new_ula(
            test_mac("aa:aa:aa:aa:aa:aa"),
            other_addr,
            &empty,
            &preferred
        ));
        assert!(!prefers_new_ula(
            test_mac("bb:bb:bb:bb:bb:bb"),
            preferred_addr,
            &empty,
            &preferred
        ));

        let mut registered = HostIpMap::new();
        registered.insert(
            ("h".to_string(), IpAddr::V6(preferred_addr)),
            entry("aa:aa:aa:aa:aa:aa"),
        );
        assert!(!prefers_new_ula(
            test_mac("aa:aa:aa:aa:aa:aa"),
            preferred_addr,
            &registered,
            &preferred
        ));
    }

    #[test]
    fn ula_at_limit_counts_only_ula_for_mac() {
        let mut registered = HostIpMap::new();
        registered.insert(
            ("h".to_string(), "fd12:3456:789a::1".parse().unwrap()),
            entry("aa:aa:aa:aa:aa:aa"),
        );
        registered.insert(
            ("h".to_string(), "10.0.0.5".parse().unwrap()),
            entry("aa:aa:aa:aa:aa:aa"),
        );
        registered.insert(
            ("h".to_string(), "fd12:3456:789a::2".parse().unwrap()),
            entry("bb:bb:bb:bb:bb:bb"),
        );

        assert!(ula_at_limit(&registered, test_mac("aa:aa:aa:aa:aa:aa"), 1));
        assert!(!ula_at_limit(&registered, test_mac("aa:aa:aa:aa:aa:aa"), 2));
        assert!(ula_at_limit(&registered, test_mac("bb:bb:bb:bb:bb:bb"), 1));
        assert!(!ula_at_limit(&registered, test_mac("bb:bb:bb:bb:bb:bb"), 2));
        assert!(!ula_at_limit(&registered, test_mac("cc:cc:cc:cc:cc:cc"), 1));
        assert!(!ula_at_limit(&registered, test_mac("aa:aa:aa:aa:aa:aa"), 0));
    }

    #[test]
    fn split_ula_prune_entries_protects_oldest_entry() {
        let mac = "aa:aa:aa:aa:aa:aa";
        let now = Instant::now();
        let protected = ("new".to_string(), "fd12:3456:789a::3".parse().unwrap());
        let other = ("mid".to_string(), "fd12:3456:789a::2".parse().unwrap());
        let candidates = vec![
            (protected.clone(), entry_at(mac, now)),
            (other.clone(), entry_at(mac, now + Duration::from_secs(1))),
            (
                ("newest".to_string(), "fd12:3456:789a::4".parse().unwrap()),
                entry_at(mac, now + Duration::from_secs(2)),
            ),
        ];

        let (to_prune, to_keep) =
            split_ula_prune_entries(candidates, 1, Some((protected.0.as_str(), protected.1)));
        let pruned_keys: Vec<_> = to_prune.into_iter().map(|(key, _)| key).collect();
        assert_eq!(pruned_keys, vec![other]);
        assert_eq!(to_keep.len(), 2);
    }

    #[test]
    fn split_ula_prune_entries_selects_nothing_at_zero_excess() {
        let mac = "aa:aa:aa:aa:aa:aa";
        let now = Instant::now();
        let protected = ("h1".to_string(), "fd12:3456:789a::1".parse().unwrap());
        let candidates = vec![
            (protected.clone(), entry_at(mac, now)),
            (
                ("h2".to_string(), "fd12:3456:789a::2".parse().unwrap()),
                entry_at(mac, now + Duration::from_secs(1)),
            ),
        ];

        let (to_prune, to_keep) =
            split_ula_prune_entries(candidates, 0, Some((protected.0.as_str(), protected.1)));
        assert!(to_prune.is_empty());
        assert_eq!(to_keep.len(), 2);
    }

    #[test]
    fn split_ula_prune_entries_selects_oldest_first_for_excess() {
        let mac = "aa:aa:aa:aa:aa:aa";
        let now = Instant::now();
        let old = ("old".to_string(), "fd12:3456:789a::1".parse().unwrap());
        let mid = ("mid".to_string(), "fd12:3456:789a::2".parse().unwrap());
        let newest = ("newest".to_string(), "fd12:3456:789a::3".parse().unwrap());
        let candidates = vec![
            (newest.clone(), entry_at(mac, now + Duration::from_secs(3))),
            (old.clone(), entry_at(mac, now + Duration::from_secs(1))),
            (mid.clone(), entry_at(mac, now + Duration::from_secs(2))),
        ];

        let (to_prune, to_keep) = split_ula_prune_entries(candidates, 2, None);
        let pruned_keys: Vec<_> = to_prune.into_iter().map(|(key, _)| key).collect();
        let kept_keys: Vec<_> = to_keep.into_iter().map(|(key, _)| key).collect();
        assert_eq!(pruned_keys, vec![old, mid]);
        assert_eq!(kept_keys, vec![newest]);
    }

    #[test]
    fn sorted_dns_keys_support_ip_lookup() {
        let ip1: IpAddr = "192.0.2.1".parse().unwrap();
        let ip2: IpAddr = "192.0.2.2".parse().unwrap();
        let mut dns_keys = vec![("b", ip2), ("a", ip1), ("a", ip1)];
        dns_keys.sort_unstable();
        dns_keys.dedup();
        assert_eq!(dns_keys.len(), 2);
        assert!(contains_dns_key(&dns_keys, "a", ip1));
        assert!(contains_dns_key(&dns_keys, "b", ip2));
        assert!(!contains_dns_key(&dns_keys, "a", ip2));
        assert!(!contains_dns_key(&dns_keys, "c", ip1));
    }

    #[tokio::test]
    async fn prune_renamed_skips_records_without_registered_new_key() {
        use hickory_proto::rr::Name;
        use hickory_proto::rr::TSigner;
        use hickory_proto::rr::rdata::tsig::TsigAlgorithm;

        let ip: IpAddr = "10.0.0.5".parse().unwrap();
        let mut registered = HostIpMap::new();
        registered.insert(("old".to_string(), ip), entry("aa:aa:aa:aa:aa:aa"));
        let leases = HashMap::from([(test_mac("aa:aa:aa:aa:aa:aa"), "new".to_string())]);
        let signer = TSigner::new(
            b"test-update-key".to_vec(),
            TsigAlgorithm::HmacSha256,
            Name::from_ascii("update-key.").unwrap(),
            300,
        )
        .expect("test TSIG signer is valid");
        let updater = DnsUpdater::new(
            "127.0.0.1:9".parse().expect("valid test address"),
            Name::from_ascii("lan.").unwrap(),
            signer,
        );
        prune_renamed(&mut registered, &leases, &updater).await;
        assert!(registered.get("old", ip).is_some());
        assert!(registered.get("new", ip).is_none());
    }

    #[test]
    fn should_skip_v6_rejects_non_ula_non_gua_when_private_subnet_enabled() {
        for addr in ["64:ff9b::1", "fec0::1", "2001:db8::1", "fe80::1"] {
            let parsed: Ipv6Addr = addr.parse().unwrap();
            assert!(
                should_skip_v6(&parsed, true),
                "{addr} must be skipped when private_subnet_v6=true"
            );
        }
        assert!(!should_skip_v6(&"fd12:3456:789a::1".parse().unwrap(), true));
        assert!(!should_skip_v6(&"64:ff9b::1".parse().unwrap(), false));
        assert!(!should_skip_v6(&"fec0::1".parse().unwrap(), false));
    }

    #[test]
    fn has_all_router_records_checks_every_router_ip() {
        let v4: IpAddr = "192.168.1.1".parse().unwrap();
        let v6: IpAddr = "fd00::1".parse().unwrap();
        let router_addrs = HashSet::from([v4, v6]);

        assert!(has_all_router_records(&[], "router", &HashSet::new()));
        assert!(!has_all_router_records(&[], "router", &router_addrs));
        assert!(!has_all_router_records(
            &[("router".to_string(), v4), ("other".to_string(), v6)],
            "router",
            &router_addrs
        ));
        assert!(has_all_router_records(
            &[("router".to_string(), v4), ("router".to_string(), v6)],
            "router",
            &router_addrs
        ));
    }

    #[test]
    fn dns_circuit_breaker_trips_at_threshold_and_resets_on_ok() {
        let mut breaker = DnsCircuitBreaker::default();
        assert!(!breaker.record_err());
        assert!(!breaker.record_err());
        breaker.record_ok();
        assert!(!breaker.record_err());
        assert!(!breaker.record_err());
        assert!(breaker.record_err());
        assert!(breaker.record_err());
        breaker.record_ok();
        assert!(!breaker.record_err());
    }
}
