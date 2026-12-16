use crate::types::LanPrefix;
use std::net::{Ipv4Addr, Ipv6Addr};

/// Returns true if `addr` is link-local (fe80::/10).
/// Centralised here so every module uses the same check.
#[must_use = "filter predicate result is discarded"]
pub(crate) fn is_link_local_ipv6(addr: &Ipv6Addr) -> bool {
    let [first, ..] = addr.segments();
    (first & 0xffc0) == 0xfe80
}

/// Returns true if `addr` is ULA (fc00::/7).
#[must_use = "filter predicate result is discarded"]
pub(crate) fn if_ipv6_in_private_subnet(ip: &Ipv6Addr) -> bool {
    let [first, ..] = ip.segments();
    (first & 0xfe00) == 0xfc00
}

/// Returns true if `addr` is a Global Unicast Address (2000::/3).
#[must_use = "filter predicate result is discarded"]
pub(crate) fn is_gua_ipv6(addr: &Ipv6Addr) -> bool {
    let [first, ..] = addr.segments();
    (first & 0xe000) == 0x2000
}

/// Returns true if this IPv6 address should be skipped for LAN purposes.
/// Skips link-local always; skips non-ULA when `private_subnet_v6` is set.
#[must_use = "filter predicate result is discarded"]
pub(crate) fn should_skip_v6(addr: &Ipv6Addr, private_subnet_v6: bool) -> bool {
    if is_link_local_ipv6(addr) {
        return true;
    }
    if private_subnet_v6 && !if_ipv6_in_private_subnet(addr) {
        return true;
    }
    false
}

#[must_use = "filter predicate result is discarded"]
pub(crate) fn if_ipv4_in_private_subnet(ip: &Ipv4Addr) -> bool {
    let [first, second, _, _] = ip.octets();
    // 10.0.0.0/8
    if first == 10 {
        return true;
    }
    // 172.16.0.0/12
    if first == 172 && (16..=31).contains(&second) {
        return true;
    }
    // 192.168.0.0/16
    if first == 192 && second == 168 {
        return true;
    }
    // 127.0.0.0/8 (loopback)
    if first == 127 {
        return true;
    }
    false
}

/// Returns true if `addr` falls within the given IPv6 prefix.
#[must_use = "filter predicate result is discarded"]
pub(crate) fn ipv6_in_prefix(addr: Ipv6Addr, prefix: &LanPrefix) -> bool {
    let mask: u128 = if prefix.prefix_len == 0 {
        0
    } else if prefix.prefix_len >= 128 {
        u128::MAX
    } else {
        !0u128 << (128 - prefix.prefix_len)
    };
    (u128::from(addr) & mask) == (u128::from(prefix.addr) & mask)
}

/// Returns true if `addr` is within any active LAN prefix, or if the prefix list is empty
/// (in which case prefix-based filtering is disabled).
#[must_use = "filter predicate result is discarded"]
pub(crate) fn ipv6_passes_active_prefix(addr: Ipv6Addr, active_prefixes: &[LanPrefix]) -> bool {
    active_prefixes.is_empty() || active_prefixes.iter().any(|p| ipv6_in_prefix(addr, p))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::LanPrefix;

    fn prefix(addr: &str, prefix_len: u8) -> LanPrefix {
        LanPrefix {
            addr: addr.parse().unwrap(),
            prefix_len,
        }
    }

    #[test]
    fn ipv6_in_prefix_boundaries() {
        let p = prefix("fd12:3456:789a::", 60);
        assert!(ipv6_in_prefix("fd12:3456:789a::1".parse().unwrap(), &p));
        assert!(ipv6_in_prefix("fd12:3456:789a:f::1".parse().unwrap(), &p));
        assert!(!ipv6_in_prefix("fd12:3456:789b::1".parse().unwrap(), &p));
        assert!(ipv6_in_prefix(
            "2001:db8::1".parse().unwrap(),
            &prefix("::", 0)
        ));
        assert!(ipv6_in_prefix(
            "fd0f::1".parse().unwrap(),
            &prefix("fd0f::1", 128)
        ));
        assert!(!ipv6_in_prefix(
            "fd0f::2".parse().unwrap(),
            &prefix("fd0f::1", 128)
        ));
    }

    #[test]
    fn address_classes() {
        assert!(if_ipv6_in_private_subnet(&"fd0f::1".parse().unwrap()));
        assert!(!if_ipv6_in_private_subnet(&"2409::1".parse().unwrap()));
        assert!(is_gua_ipv6(&"2409::1".parse().unwrap()));
        assert!(!is_gua_ipv6(&"fd0f::1".parse().unwrap()));
        assert!(is_link_local_ipv6(&"fe80::1".parse().unwrap()));
        assert!(!is_link_local_ipv6(&"fd0f::1".parse().unwrap()));
    }
}
