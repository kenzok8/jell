use netlink_packet_route::neighbour::NeighbourState;
use netlink_packet_route::route::RouteType;
use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::fmt::{self, Write};
use std::hash::{Hash, Hasher};
use std::net::{IpAddr, Ipv6Addr};
use std::time::{Duration, Instant};

pub(crate) const RTNLGRP_NEIGH: u32 = 3;
pub(crate) const DEFAULT_TTL: u32 = 60;

/// Convert a netlink multicast group number to the kernel bitmask.
///
/// # Panics
///
/// Panics when `group` is greater than 31; use
/// `netlink_sys::Socket::add_membership()` for larger groups.
pub(crate) const fn nl_mgrp(group: u32) -> u32 {
    if group > 31 {
        panic!("use netlink_sys::Socket::add_membership() for this group");
    }
    if group == 0 { 0 } else { 1u32 << (group - 1) }
}

/// Format raw MAC bytes as colon-separated hex string, e.g. "02:00:00:00:00:03".
/// Shared across modules to avoid duplicate formatting logic.
#[must_use = "formatted MAC address is discarded"]
pub(crate) fn format_mac(mac: &[u8]) -> String {
    let mut s = String::with_capacity(mac.len() * 3);
    for (i, byte) in mac.iter().enumerate() {
        if i > 0 {
            s.push(':');
        }
        write!(s, "{byte:02x}").expect("writing to a String cannot fail");
    }
    s
}

/// Parse a colon-separated MAC address ("aa:bb:cc:dd:ee:ff", either case)
/// into its six raw bytes. Returns `None` for malformed input.
#[cfg(test)]
pub(crate) fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let mut out = [0u8; 6];
    let mut parts = s.split(':');
    for byte in out.iter_mut() {
        let part = parts.next()?;
        if part.len() != 2 {
            return None;
        }
        *byte = u8::from_str_radix(part, 16).ok()?;
    }
    if parts.next().is_some() {
        return None;
    }
    Some(out)
}

/// MAC address carried by a neighbour observation.
///
/// `Empty` preserves the legacy "missing or zero-length lladdr" sentinel,
/// `Bytes` holds a six-byte address (which may still fail unicast validation),
/// and `Invalid` marks an unusable non-empty length.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ObservedMac {
    Empty,
    Bytes([u8; 6]),
    Invalid,
}

impl ObservedMac {
    pub(crate) fn from_raw(raw: &[u8]) -> Self {
        if raw.is_empty() {
            Self::Empty
        } else {
            match <[u8; 6]>::try_from(raw) {
                Ok(bytes) => Self::Bytes(bytes),
                Err(_) => Self::Invalid,
            }
        }
    }

    pub(crate) fn is_empty(self) -> bool {
        matches!(self, Self::Empty)
    }

    pub(crate) fn bytes(self) -> Option<[u8; 6]> {
        match self {
            Self::Bytes(bytes) => Some(bytes),
            Self::Empty | Self::Invalid => None,
        }
    }

    pub(crate) fn valid_unicast(self) -> Option<[u8; 6]> {
        let bytes = self.bytes()?;
        let [first, ..] = bytes;
        (bytes != [0; 6] && (first & 1) == 0).then_some(bytes)
    }

    pub(crate) fn matches(self, mac: [u8; 6]) -> bool {
        self.bytes() == Some(mac)
    }
}

impl fmt::Display for ObservedMac {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("empty"),
            Self::Invalid => f.write_str("invalid"),
            Self::Bytes(bytes) => {
                for (index, byte) in bytes.iter().enumerate() {
                    if index > 0 {
                        f.write_str(":")?;
                    }
                    write!(f, "{byte:02x}")?;
                }
                Ok(())
            }
        }
    }
}

#[cfg(test)]
impl From<&str> for ObservedMac {
    fn from(mac: &str) -> Self {
        if mac.is_empty() {
            Self::Empty
        } else {
            parse_mac(mac).map_or(Self::Invalid, Self::Bytes)
        }
    }
}

/// Whether a neighbour is eligible for keepalive tracking.
///
/// Unlike DNS publication (REACHABLE only), keepalive tracks every NUD state in
/// which the kernel still considers the device usable: a merely STALE/DELAY/
/// PROBE device is alive, and dropping it would lose the unicast-NS fast path
/// for a newly learned address.  PERMANENT/NOARP entries are static admin state,
/// while FAILED/INCOMPLETE/NONE carry no usable reachability.  FAILED
/// notifications usually arrive without a link-layer address, hence the
/// empty-MAC guard.  Address-family admission is decided by the keepalive scope.
pub(crate) fn should_track_neighbour(state: NeighbourState, mac_present: bool) -> bool {
    mac_present
        && matches!(
            state,
            NeighbourState::Reachable
                | NeighbourState::Stale
                | NeighbourState::Delay
                | NeighbourState::Probe
        )
}

#[derive(Debug)]
pub(crate) struct Neigh {
    pub(crate) ifindex: u32,
    pub(crate) state: NeighbourState,
    pub(crate) kind: RouteType,
    pub(crate) inet: IpAddr,
    pub(crate) mac: ObservedMac,
    pub(crate) observed_at: Instant,
}

/// An IPv6 prefix (address + length) representing an active LAN prefix on the router interface.
pub(crate) struct LanPrefix {
    pub(crate) addr: Ipv6Addr,
    pub(crate) prefix_len: u8,
}

/// State tracked for each (hostname, ip) pair that has been successfully registered in DNS.
///
/// Timestamp semantics:
/// - last_confirmed: updated only by netlink Reachable events (or the periodic
///   dump when the kernel reports Reachable) -- true reachability signal
/// - next_probe_due: computed by the scheduler; next time this entry should be probed
pub(crate) struct RegisteredEntry {
    /// MAC address from the neighbour entry; used to detect DHCP hostname renames.
    pub(crate) mac: [u8; 6],
    pub(crate) last_confirmed: Instant,
    pub(crate) next_probe_due: Instant,
    pub(crate) ifindex: u32,
}

/// Table keyed by `(hostname, ip)` pairs supporting allocation-free lookups by
/// borrowed parts.
///
/// A nested map is used instead of `HashMap<(String, String), V>` because a
/// tuple key cannot be borrowed as `(&str, &str)` for `get`/`remove` lookups.
pub(crate) struct HostIpMap<V> {
    entries: HashMap<String, HashMap<String, V>>,
}

impl<V> Default for HostIpMap<V> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }
}

impl<V> HostIpMap<V> {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn get(&self, hostname: &str, ip: &str) -> Option<&V> {
        self.entries.get(hostname).and_then(|by_ip| by_ip.get(ip))
    }

    pub(crate) fn get_mut(&mut self, hostname: &str, ip: &str) -> Option<&mut V> {
        self.entries
            .get_mut(hostname)
            .and_then(|by_ip| by_ip.get_mut(ip))
    }

    #[must_use = "lookup result is discarded"]
    pub(crate) fn contains_key(&self, hostname: &str, ip: &str) -> bool {
        self.get(hostname, ip).is_some()
    }

    pub(crate) fn insert(&mut self, key: (String, String), value: V) -> Option<V> {
        let (hostname, ip) = key;
        self.entries.entry(hostname).or_default().insert(ip, value)
    }

    pub(crate) fn remove(&mut self, hostname: &str, ip: &str) -> Option<V> {
        let (value, remove_hostname) = {
            let by_ip = self.entries.get_mut(hostname)?;
            let value = by_ip.remove(ip);
            (value, by_ip.is_empty())
        };
        if remove_hostname {
            self.entries.remove(hostname);
        }
        value
    }

    /// Remove an entry and return its stored `(hostname, ip)` key with the value.
    ///
    /// The stored inner IP key is moved out directly. The outer hostname key is
    /// moved out when the hostname bucket becomes empty, and cloned only when
    /// other IP entries keep the bucket alive.
    pub(crate) fn remove_entry(
        &mut self,
        hostname: &str,
        ip: &str,
    ) -> Option<((String, String), V)> {
        let (by_ip_empty, ip_key, value) = {
            let by_ip = self.entries.get_mut(hostname)?;
            let (ip_key, value) = by_ip.remove_entry(ip)?;
            (by_ip.is_empty(), ip_key, value)
        };
        let hostname_key = if by_ip_empty {
            let (stored_hostname, _) = self.entries.remove_entry(hostname)?;
            stored_hostname
        } else {
            hostname.to_owned()
        };
        Some(((hostname_key, ip_key), value))
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = ((&str, &str), &V)> {
        self.entries.iter().flat_map(|(hostname, by_ip)| {
            by_ip
                .iter()
                .map(move |(ip, value)| ((hostname.as_str(), ip.as_str()), value))
        })
    }

    pub(crate) fn iter_mut(&mut self) -> impl Iterator<Item = ((&str, &str), &mut V)> {
        self.entries.iter_mut().flat_map(|(hostname, by_ip)| {
            by_ip
                .iter_mut()
                .map(move |(ip, value)| ((hostname.as_str(), ip.as_str()), value))
        })
    }

    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&str, &str, &mut V) -> bool) {
        self.entries.retain(|hostname, by_ip| {
            by_ip.retain(|ip, value| keep(hostname.as_str(), ip.as_str(), value));
            !by_ip.is_empty()
        });
    }
}

/// Compute a stable jitter offset for a (mac, ip) pair within the given interval window.
/// Uses a deterministic hash so the phase is preserved across daemon restarts.
/// Hashing the typed values directly avoids formatting MAC and IP strings.
///
/// interval_secs must be > 0; passing 0 will panic (the caller is expected to
/// guard this via initial_next_probe_due() which returns a far-future sentinel).
///
/// # Panics
///
/// Panics when `interval_secs` is 0.
#[must_use = "jitter offset is discarded"]
pub(crate) fn stable_jitter_offset(mac: [u8; 6], ip: impl Hash, interval_secs: u64) -> Duration {
    assert!(
        interval_secs > 0,
        "stable_jitter_offset: interval_secs must be > 0"
    );
    let mut hasher = DefaultHasher::new();
    mac.hash(&mut hasher);
    ip.hash(&mut hasher);
    let offset_ms: u64 = hasher.finish() % (interval_secs.saturating_mul(1000));
    Duration::from_millis(offset_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_mac_pads_and_joins() {
        assert_eq!(format_mac(&[0x02, 0x00, 0x00]), "02:00:00");
        assert_eq!(format_mac(&[0x00, 0x0a]), "00:0a");
        assert_eq!(format_mac(&[]), "");
    }

    #[test]
    fn parse_mac_lowercase() {
        assert_eq!(
            parse_mac("aa:bb:cc:dd:ee:ff"),
            Some([0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff])
        );
    }

    #[test]
    fn parse_mac_uppercase() {
        assert_eq!(
            parse_mac("AA:BB:CC:DD:EE:FF"),
            Some([0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff])
        );
        assert_eq!(
            parse_mac("02:00:00:00:00:03"),
            Some([0x02, 0x00, 0x00, 0x00, 0x00, 0x03])
        );
    }

    #[test]
    fn parse_mac_rejects_missing_segment() {
        assert_eq!(parse_mac("aa:bb:cc:dd:ee"), None);
        assert_eq!(parse_mac(""), None);
    }

    #[test]
    fn parse_mac_rejects_non_hex() {
        assert_eq!(parse_mac("aa:bb:cc:dd:ee:gg"), None);
        assert_eq!(parse_mac("aa:bb:cc:dd:ee:f"), None);
    }

    #[test]
    fn parse_mac_rejects_too_long() {
        assert_eq!(parse_mac("aa:bb:cc:dd:ee:ff:00"), None);
        assert_eq!(parse_mac("aa:bb:cc:dd:ee:fff"), None);
    }

    #[test]
    fn jitter_is_deterministic_and_in_range() {
        let mac = [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff];
        let ip: IpAddr = "fd0f::1".parse().unwrap();
        let a = stable_jitter_offset(mac, ip, 15);
        let b = stable_jitter_offset(mac, ip, 15);
        assert_eq!(a, b);
        assert!(a < Duration::from_secs(15));
    }

    #[test]
    fn jitter_differs_for_different_pairs() {
        let ip: Ipv6Addr = "fd0f::1".parse().unwrap();
        let a = stable_jitter_offset([0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff], ip, 3600);
        let b = stable_jitter_offset([0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xfe], ip, 3600);
        assert_ne!(a, b);
    }

    #[test]
    fn observed_mac_formats_canonical_hex_and_tracks_empty_invalid() {
        assert_eq!(ObservedMac::Empty.to_string(), "empty");
        assert_eq!(ObservedMac::Invalid.to_string(), "invalid");
        let mac = ObservedMac::Bytes([0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]);
        assert_eq!(mac.to_string(), "aa:bb:cc:dd:ee:ff");
        assert_eq!(mac.bytes(), Some([0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]));
        assert_eq!(
            mac.valid_unicast(),
            Some([0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff])
        );
        assert!(ObservedMac::from_raw(&[1, 2]).bytes().is_none());
        assert!(ObservedMac::from_raw(&[]).is_empty());
    }

    #[test]
    fn should_track_neighbour_accepts_live_states() {
        for state in [
            NeighbourState::Reachable,
            NeighbourState::Stale,
            NeighbourState::Delay,
            NeighbourState::Probe,
        ] {
            assert!(should_track_neighbour(state, true));
        }
    }

    #[test]
    fn should_track_neighbour_rejects_empty_mac() {
        for state in [
            NeighbourState::Reachable,
            NeighbourState::Stale,
            NeighbourState::Delay,
            NeighbourState::Probe,
        ] {
            assert!(!should_track_neighbour(state, false));
        }
    }

    #[test]
    fn should_track_neighbour_rejects_dead_states() {
        for state in [
            NeighbourState::Failed,
            NeighbourState::Permanent,
            NeighbourState::Noarp,
            NeighbourState::Incomplete,
            NeighbourState::None,
        ] {
            assert!(!should_track_neighbour(state, true));
        }
    }

    #[test]
    fn host_ip_map_supports_borrowed_lookup_and_empty_host_cleanup() {
        let mut map = HostIpMap::new();
        assert_eq!(
            map.insert(("host".to_owned(), "10.0.0.5".to_owned()), 1),
            None
        );
        assert_eq!(
            map.insert(("host".to_owned(), "fd00::1".to_owned()), 2),
            None
        );
        assert_eq!(map.get("host", "10.0.0.5"), Some(&1));
        assert!(map.contains_key("host", "fd00::1"));
        assert!(!map.contains_key("other", "10.0.0.5"));
        assert_eq!(map.iter().count(), 2);
        *map.get_mut("host", "10.0.0.5").expect("entry exists") = 3;
        assert_eq!(map.get("host", "10.0.0.5"), Some(&3));
        let entries: Vec<_> = map
            .iter()
            .map(|((host, ip), value)| (host, ip, *value))
            .collect();
        assert_eq!(entries.len(), 2);
        assert!(entries.contains(&("host", "10.0.0.5", 3)));
        assert_eq!(map.remove("host", "10.0.0.5"), Some(3));
        assert_eq!(map.remove("host", "10.0.0.5"), None);
        assert_eq!(map.iter().count(), 1);
        map.retain(|_, ip, _| ip == "fd00::1");
        assert_eq!(map.remove("host", "fd00::1"), Some(2));
        assert_eq!(map.iter().count(), 0);
        assert!(map.iter().next().is_none());
    }

    #[test]
    fn host_ip_map_iter_mut_mutates_values_with_borrowed_keys() {
        let mut map = HostIpMap::new();
        map.insert(("host".to_owned(), "10.0.0.5".to_owned()), 1);
        for ((host, ip), value) in map.iter_mut() {
            assert_eq!(host, "host");
            assert_eq!(ip, "10.0.0.5");
            *value += 1;
        }
        assert_eq!(map.get("host", "10.0.0.5"), Some(&2));
    }

    #[test]
    fn host_ip_map_remove_entry_returns_stored_keys_and_cleans_up() {
        let mut map = HostIpMap::new();
        map.insert(("host".to_owned(), "10.0.0.5".to_owned()), 1);
        map.insert(("host".to_owned(), "fd00::1".to_owned()), 2);

        let ((host, ip), value) = map.remove_entry("host", "10.0.0.5").expect("entry exists");
        assert_eq!((host.as_str(), ip.as_str()), ("host", "10.0.0.5"));
        assert_eq!(value, 1);
        assert!(map.contains_key("host", "fd00::1"));
        assert_eq!(map.remove_entry("host", "10.0.0.5"), None);
        assert!(map.contains_key("host", "fd00::1"));

        let ((host, ip), value) = map.remove_entry("host", "fd00::1").expect("entry exists");
        assert_eq!((host.as_str(), ip.as_str()), ("host", "fd00::1"));
        assert_eq!(value, 2);
        assert!(map.iter().next().is_none());
    }
}
