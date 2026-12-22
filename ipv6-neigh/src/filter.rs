use crate::types::LanPrefix;
use std::net::{Ipv4Addr, Ipv6Addr};

/// Link-local range (fe80::/10).
#[must_use = "filter predicate result is discarded"]
pub(crate) fn is_link_local_ipv6(addr: &Ipv6Addr) -> bool {
    let [first, ..] = addr.segments();
    (first & 0xffc0) == 0xfe80
}

/// Unique-local range (fc00::/7).
#[must_use = "filter predicate result is discarded"]
pub(crate) fn if_ipv6_in_private_subnet(ip: &Ipv6Addr) -> bool {
    let [first, ..] = ip.segments();
    (first & 0xfe00) == 0xfc00
}

/// Global unicast range (2000::/3).
#[must_use = "filter predicate result is discarded"]
pub(crate) fn is_gua_ipv6(addr: &Ipv6Addr) -> bool {
    let [first, ..] = addr.segments();
    (first & 0xe000) == 0x2000
}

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
pub(crate) fn if_ipv4_in_private_subnet(ip: Ipv4Addr) -> bool {
    // 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 127.0.0.0/8 (loopback).
    let [first, second, _, _] = ip.octets();
    if first == 10 {
        return true;
    }
    if first == 172 && (16..=31).contains(&second) {
        return true;
    }
    if first == 192 && second == 168 {
        return true;
    }
    if first == 127 {
        return true;
    }
    false
}

/// Prefix length 0 matches all addresses; length >=128 compares all 128 bits.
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

/// Empty active-prefix list disables prefix filtering (address passes).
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

    #[test]
    fn ipv4_private_subnet_boundaries() {
        for addr in [
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "127.0.0.1",
        ] {
            assert!(
                if_ipv4_in_private_subnet(addr.parse().unwrap()),
                "{addr} should be treated as private"
            );
        }
        for addr in ["172.15.255.255", "172.32.0.1", "192.167.255.255", "8.8.8.8"] {
            assert!(
                !if_ipv4_in_private_subnet(addr.parse().unwrap()),
                "{addr} should not be treated as private"
            );
        }
    }

    #[test]
    fn should_skip_v6_respects_link_local_and_private_subnet_flag() {
        assert!(should_skip_v6(&"fe80::1".parse().unwrap(), false));
        assert!(should_skip_v6(&"fe80::1".parse().unwrap(), true));
        assert!(!should_skip_v6(&"fd0f::1".parse().unwrap(), false));
        assert!(!should_skip_v6(&"fd0f::1".parse().unwrap(), true));
        assert!(!should_skip_v6(&"2409::1".parse().unwrap(), false));
        assert!(should_skip_v6(&"2409::1".parse().unwrap(), true));
    }

    #[test]
    fn ipv6_passes_active_prefix_handles_empty_and_matching_prefixes() {
        let in_prefix = "fd12:3456:789a::1".parse().unwrap();
        let outside = "fd12:3456:789b::1".parse().unwrap();
        let prefixes = [prefix("fd12:3456:789a::", 60)];
        assert!(ipv6_passes_active_prefix(in_prefix, &[]));
        assert!(ipv6_passes_active_prefix(in_prefix, &prefixes));
        assert!(!ipv6_passes_active_prefix(outside, &prefixes));
    }
}
