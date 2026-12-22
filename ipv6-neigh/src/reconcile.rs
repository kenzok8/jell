use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv6Addr};
use std::time::{Duration, Instant};

use log::{debug, error, info, trace, warn};
use rtnetlink::Handle;

use crate::db::DnsUpdater;
use crate::filter::{
    if_ipv4_in_private_subnet, if_ipv6_in_private_subnet, ipv6_passes_active_prefix, is_gua_ipv6,
};
use crate::observer::Observer;
use crate::probe::{
    ProbeFailures, Prober, known_unicast_mac_bytes, link_layer_mac, probe_known_neighbour,
};
use crate::types::{DEFAULT_TTL, HostIpMap, LanPrefix, Neigh, RegisteredEntry, format_mac};

/// Maximum tracked orphans re-probed per reconcile run during grace.
const MAX_ORPHAN_PROBES_PER_RECONCILE: usize = 2;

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

    // Guard: never publish GUA to DNS when private_subnet_v6 is set.
    if let IpAddr::V6(addr) = neigh.inet
        && private_subnet_v6
        && is_gua_ipv6(&addr)
    {
        debug!("skipping GUA DNS publish for {hostname} (private_subnet_v6)");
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
            .filter(|((_, ip), entry)| {
                entry.mac == mac
                    && ip
                        .parse::<Ipv6Addr>()
                        .is_ok_and(|a| if_ipv6_in_private_subnet(&a))
            })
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
        .any(|((_, ip), entry)| entry.mac == mac && ip.parse::<Ipv6Addr>().ok() == Some(preferred))
}

/// Keys whose MAC maps to a different hostname; new hostname must already be registered
/// so periodic cleanup does not allocate keys `prune_renamed` would discard.
fn renamed_keys<'a>(
    registered: &HostIpMap<RegisteredEntry>,
    leases: &'a HashMap<[u8; 6], String>,
) -> Vec<((String, String), &'a str)> {
    registered
        .iter()
        .filter_map(|(key, entry)| {
            let current = leases.get(&entry.mac)?;
            (current.as_str() != key.0 && registered.contains_key(current.as_str(), key.1))
                .then(|| ((key.0.to_owned(), key.1.to_owned()), current.as_str()))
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
    for (old_key, new_hostname) in renamed_keys(registered, leases) {
        let ip_str = &old_key.1;
        let Ok(ip) = ip_str.parse::<IpAddr>() else {
            continue;
        };
        let old_hostname = &old_key.0;
        if delete_owned_record(old_hostname.as_str(), ip, updater).await {
            registered.remove(old_hostname, ip_str);
            info!("rename cleanup: removed {old_hostname} -> {ip_str} (new name {new_hostname})");
        }
    }
}

/// Select excess ULA keys for `mac`, oldest `last_confirmed` first; `protected` is never chosen.
fn ula_prune_keys(
    registered: &HostIpMap<RegisteredEntry>,
    mac: [u8; 6],
    max: usize,
    protected: Option<(&str, &str)>,
) -> Vec<(String, String)> {
    let mut ula_keys: Vec<((&str, &str), Instant)> = registered
        .iter()
        .filter(|((_, ip_str), entry)| {
            entry.mac == mac
                && ip_str
                    .parse::<Ipv6Addr>()
                    .is_ok_and(|a| if_ipv6_in_private_subnet(&a))
        })
        .map(|(key, entry)| (key, entry.last_confirmed))
        .collect();

    let excess = ula_keys.len().saturating_sub(max);
    if excess == 0 {
        return Vec::new();
    }

    ula_keys.sort_by_key(|(_, last_confirmed)| *last_confirmed);
    ula_keys
        .into_iter()
        .filter(|(key, _)| protected != Some(*key))
        .take(excess)
        .map(|(key, _)| (key.0.to_owned(), key.1.to_owned()))
        .collect()
}

/// Prune `mac` ULA records to `max`; failed deletes are reinserted (temporary excess, no gap).
pub(crate) async fn prune_ula_for_host(
    mac: [u8; 6],
    max: usize,
    protected: (&str, &str),
    registered: &mut HostIpMap<RegisteredEntry>,
    updater: &DnsUpdater,
) {
    for key in ula_prune_keys(registered, mac, max, Some(protected)) {
        let Ok(addr) = key.1.parse::<Ipv6Addr>() else {
            continue;
        };
        let Some(entry) = registered.remove(&key.0, &key.1) else {
            continue;
        };
        if do_delete_dns(&key.0, IpAddr::V6(addr), updater).await {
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
) {
    prune_renamed(registered, leases, updater).await;

    let now = Instant::now();

    let dns_records = match updater.axfr_records().await {
        Ok(r) => r,
        Err(e) => {
            warn!("AXFR reconciliation failed: {e}");
            return;
        }
    };

    // Only records under a leased hostname are touched (avoids manual/router records).
    let lease_hostnames: HashSet<&str> = leases.values().map(String::as_str).collect();

    last_axfr_hostnames.clear();
    for (hostname, _) in &dns_records {
        if lease_hostnames.contains(hostname.as_str())
            && !last_axfr_hostnames.contains(hostname.as_str())
        {
            last_axfr_hostnames.insert(hostname.clone());
        }
    }

    let mut dns_keys: Vec<(String, String)> = Vec::new();

    for (hostname, ip) in dns_records {
        if !lease_hostnames.contains(hostname.as_str()) {
            last_axfr_hostnames.insert(hostname);
            continue;
        }
        let passes = match ip {
            IpAddr::V6(addr) => {
                let subnet_ok = !private_subnet_v6 || if_ipv6_in_private_subnet(&addr);
                let prefix_ok = ipv6_passes_active_prefix(addr, active_prefixes);
                subnet_ok && prefix_ok
            }
            IpAddr::V4(addr) => !private_subnet_v4 || if_ipv4_in_private_subnet(addr),
        };

        if passes {
            dns_keys.push((hostname, ip.to_string()));
        } else {
            // Stale record (wrong prefix/subnet) -- delete immediately.
            let result = match ip {
                IpAddr::V6(addr) => updater.delete_aaaa(&hostname, addr).await,
                IpAddr::V4(addr) => updater.delete_a(&hostname, addr).await,
            };
            match result {
                Ok(()) => {
                    info!("reconcile: deleted stale DNS {hostname} -> {ip}");
                    if let Err(e) = updater.delete_ptr_if_target(ip, &hostname).await {
                        warn!("reconcile: PTR delete failed for stale {hostname} {ip}: {e}");
                    }
                }
                Err(e) => warn!("reconcile: failed to delete stale DNS {hostname} {ip}: {e}"),
            }
        }
    }
    // Sorted so contains_dns_key can binary-search by borrowed (&str, &str) parts.
    dns_keys.sort_unstable();
    dns_keys.dedup();

    let mut orphan_probe_sent = 0usize;

    for (hostname, ip_str) in &dns_keys {
        if registered.contains_key(hostname, ip_str) {
            orphan_since.remove(hostname, ip_str);
            continue;
        }

        let Some(first_seen) = orphan_since.get(hostname, ip_str).copied() else {
            info!("reconcile: DNS orphan {hostname} -> {ip_str}, probing");
            if let Ok(ip) = ip_str.parse::<IpAddr>()
                && let Err(error) =
                    probe_orphan(handle, observer, &mut *prober, failures, router_ifindex, ip).await
            {
                trace!("reconcile: DNS orphan probe failed for {hostname} -> {ip_str}: {error}");
            }
            let ts = Instant::now();
            orphan_since.insert((hostname.clone(), ip_str.clone()), ts);
            continue;
        };

        if now.duration_since(first_seen) < grace_period {
            if orphan_probe_sent < MAX_ORPHAN_PROBES_PER_RECONCILE {
                if let Ok(ip) = ip_str.parse::<IpAddr>()
                    && let Err(error) =
                        probe_orphan(handle, observer, &mut *prober, failures, router_ifindex, ip)
                            .await
                {
                    trace!(
                        "reconcile: DNS orphan probe failed for {hostname} -> {ip_str}: {error}"
                    );
                }
                orphan_probe_sent = orphan_probe_sent.saturating_add(1);
                trace!("reconcile: re-probed DNS orphan {hostname} -> {ip_str} during grace");
            }
            continue;
        }

        info!("reconcile: DNS orphan {hostname} -> {ip_str} expired grace, deleting");
        let del_result = match ip_str.parse::<IpAddr>() {
            Ok(IpAddr::V6(addr)) => updater.delete_aaaa(hostname, addr).await,
            Ok(IpAddr::V4(addr)) => updater.delete_a(hostname, addr).await,
            _ => continue,
        };
        match del_result {
            Ok(()) => {
                info!("reconcile: deleted orphan DNS {hostname} -> {ip_str}");
                if let Ok(ip) = ip_str.parse::<IpAddr>()
                    && let Err(e) = updater.delete_ptr_if_target(ip, hostname).await
                {
                    warn!("reconcile: PTR delete failed for orphan {hostname} {ip_str}: {e}");
                }
            }
            Err(e) => warn!("reconcile: failed to delete orphan {hostname} {ip_str}: {e}"),
        }
        orphan_since.remove(hostname, ip_str);
    }

    // Drop orphan_since entries whose DNS record vanished from AXFR (prevents leak).
    orphan_since.retain(|hostname, ip_str, _| contains_dns_key(&dns_keys, hostname, ip_str));

    for ((hostname, ip_str), entry) in registered.iter() {
        if contains_dns_key(&dns_keys, hostname, ip_str) {
            continue;
        }
        // Never re-push a record whose hostname is already stale.
        if let Some(current) = leases.get(&entry.mac)
            && current != hostname
        {
            continue;
        }
        if let Some(reachable) = reachable_entries
            && !ip_str
                .parse::<IpAddr>()
                .is_ok_and(|ip| reachable.contains(&(entry.ifindex, ip)))
        {
            // Skip re-push when not currently Reachable.
            trace!("reconcile: skip re-push {hostname} -> {ip_str} (not currently Reachable)");
            continue;
        }

        trace!("reconcile: registered orphan {hostname} -> {ip_str}, re-pushing");

        let result = match ip_str.parse::<IpAddr>() {
            Ok(IpAddr::V6(addr)) => updater.upsert_aaaa(hostname, addr, DEFAULT_TTL).await,
            Ok(IpAddr::V4(addr)) => updater.upsert_a(hostname, addr, DEFAULT_TTL).await,
            _ => continue,
        };
        match result {
            Ok(()) => {
                info!("reconcile: re-pushed {hostname} -> {ip_str}");
                if let Ok(ip) = ip_str.parse::<IpAddr>()
                    && let Err(e) = updater.upsert_ptr(ip, hostname, DEFAULT_TTL).await
                {
                    warn!("reconcile: PTR re-push failed for {hostname} {ip_str}: {e}");
                }
            }
            Err(e) => warn!("reconcile: failed to re-push {hostname} {ip_str}: {e}"),
        }
    }
}

fn contains_dns_key(dns_keys: &[(String, String)], hostname: &str, ip_str: &str) -> bool {
    dns_keys
        .binary_search_by(|(candidate_hostname, candidate_ip)| {
            (candidate_hostname.as_str(), candidate_ip.as_str()).cmp(&(hostname, ip_str))
        })
        .is_ok()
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
    fn renamed_keys_only_returns_changed_macs() {
        let mut registered = HostIpMap::new();
        registered.insert(
            ("old".to_string(), "10.0.0.5".to_string()),
            entry("aa:aa:aa:aa:aa:aa"),
        );
        registered.insert(
            ("same".to_string(), "10.0.0.6".to_string()),
            entry("bb:bb:bb:bb:bb:bb"),
        );
        registered.insert(
            ("orphan".to_string(), "10.0.0.7".to_string()),
            entry("cc:cc:cc:cc:cc:cc"),
        );

        let mut leases = HashMap::new();
        leases.insert(test_mac("aa:aa:aa:aa:aa:aa"), "new".to_string());
        leases.insert(test_mac("bb:bb:bb:bb:bb:bb"), "same".to_string());

        assert_eq!(
            renamed_keys(&registered, &leases),
            [] as [((String, String), &str); 0]
        );

        registered.insert(
            ("new".to_string(), "10.0.0.5".to_string()),
            entry("aa:aa:aa:aa:aa:aa"),
        );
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
            ("h".to_string(), preferred_addr.to_string()),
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
            ("h".to_string(), "fd12:3456:789a::1".to_string()),
            entry("aa:aa:aa:aa:aa:aa"),
        );
        registered.insert(
            ("h".to_string(), "10.0.0.5".to_string()),
            entry("aa:aa:aa:aa:aa:aa"),
        );
        registered.insert(
            ("h".to_string(), "fd12:3456:789a::2".to_string()),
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
    fn ula_prune_keys_protects_oldest_entry() {
        let mac = "aa:aa:aa:aa:aa:aa";
        let now = Instant::now();
        let protected = ("new".to_string(), "fd12:3456:789a::3".to_string());
        let other = ("mid".to_string(), "fd12:3456:789a::2".to_string());
        let mut registered = HostIpMap::new();
        registered.insert(protected.clone(), entry_at(mac, now));
        registered.insert(other.clone(), entry_at(mac, now + Duration::from_secs(1)));
        registered.insert(
            ("newest".to_string(), "fd12:3456:789a::4".to_string()),
            entry_at(mac, now + Duration::from_secs(2)),
        );

        assert_eq!(
            ula_prune_keys(
                &registered,
                test_mac(mac),
                2,
                Some((protected.0.as_str(), protected.1.as_str()))
            ),
            vec![other]
        );
    }

    #[test]
    fn ula_prune_keys_selects_nothing_at_exact_max() {
        let mac = "aa:aa:aa:aa:aa:aa";
        let now = Instant::now();
        let protected = ("h1".to_string(), "fd12:3456:789a::1".to_string());
        let mut registered = HostIpMap::new();
        registered.insert(protected.clone(), entry_at(mac, now));
        registered.insert(
            ("h2".to_string(), "fd12:3456:789a::2".to_string()),
            entry_at(mac, now + Duration::from_secs(1)),
        );

        assert_eq!(
            ula_prune_keys(
                &registered,
                test_mac(mac),
                2,
                Some((protected.0.as_str(), protected.1.as_str()))
            ),
            [] as [(String, String); 0]
        );
    }

    #[test]
    fn ula_prune_keys_selects_oldest_first_for_excess() {
        let mac = "aa:aa:aa:aa:aa:aa";
        let other_mac = "bb:bb:bb:bb:bb:bb";
        let now = Instant::now();
        let mut registered = HostIpMap::new();
        registered.insert(
            ("v4".to_string(), "10.0.0.5".to_string()),
            entry_at(mac, now),
        );
        registered.insert(
            ("foreign".to_string(), "fd12:3456:789a::9".to_string()),
            entry_at(other_mac, now),
        );
        registered.insert(
            ("old".to_string(), "fd12:3456:789a::1".to_string()),
            entry_at(mac, now + Duration::from_secs(1)),
        );
        registered.insert(
            ("mid".to_string(), "fd12:3456:789a::2".to_string()),
            entry_at(mac, now + Duration::from_secs(2)),
        );
        registered.insert(
            ("newest".to_string(), "fd12:3456:789a::3".to_string()),
            entry_at(mac, now + Duration::from_secs(3)),
        );

        assert_eq!(
            ula_prune_keys(&registered, test_mac(mac), 1, None),
            vec![
                ("old".to_string(), "fd12:3456:789a::1".to_string()),
                ("mid".to_string(), "fd12:3456:789a::2".to_string()),
            ]
        );
    }

    #[test]
    fn sorted_dns_keys_support_borrowed_part_lookup() {
        let mut dns_keys = vec![
            ("b".to_string(), "192.0.2.2".to_string()),
            ("a".to_string(), "192.0.2.1".to_string()),
            ("a".to_string(), "192.0.2.1".to_string()),
        ];
        dns_keys.sort_unstable();
        dns_keys.dedup();
        assert_eq!(dns_keys.len(), 2);
        assert!(contains_dns_key(&dns_keys, "a", "192.0.2.1"));
        assert!(contains_dns_key(&dns_keys, "b", "192.0.2.2"));
        assert!(!contains_dns_key(&dns_keys, "a", "192.0.2.2"));
        assert!(!contains_dns_key(&dns_keys, "c", "192.0.2.1"));
    }

    #[tokio::test]
    async fn prune_renamed_skips_records_without_registered_new_key() {
        use hickory_proto::rr::Name;
        use hickory_proto::rr::TSigner;
        use hickory_proto::rr::rdata::tsig::TsigAlgorithm;

        let mut registered = HostIpMap::new();
        registered.insert(
            ("old".to_string(), "10.0.0.5".to_string()),
            entry("aa:aa:aa:aa:aa:aa"),
        );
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
        assert!(registered.get("old", "10.0.0.5").is_some());
        assert!(registered.get("new", "10.0.0.5").is_none());
    }
}
