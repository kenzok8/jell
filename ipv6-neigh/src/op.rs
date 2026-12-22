use serde_json::{Map, Value};
use std::collections::HashMap;
use std::net::Ipv6Addr;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use log::warn;

use crate::filter::if_ipv6_in_private_subnet;

/// Production ubus socket path.
const UBUS_SOCKET_PATH: &str = "/var/run/ubus/ubus.sock";
/// Maximum blocking time for one ubus I/O phase.
const UBUS_IO_TIMEOUT: Duration = Duration::from_secs(2);

/// Call a ubus object method and decode its JSON response.
///
/// # Errors
///
/// Returns an error if the ubus socket cannot be opened, the call fails, or
/// the response is not valid JSON.
pub fn call_ubus(obj_path: &str, method: &str) -> Result<Value, Box<dyn std::error::Error>> {
    call_ubus_at(
        Path::new(UBUS_SOCKET_PATH),
        UBUS_IO_TIMEOUT,
        obj_path,
        method,
    )
}

/// Call a ubus object method using `socket` and a per-I/O-phase timeout.
///
/// The timeout is installed on the `UnixStream` before `ubus::Connection::new`
/// because that constructor blocks in the HELLO read before any connection
/// timeout can be configured.  Installing it again through
/// `Connection::set_timeout` gives the subsequent lookup and invoke phases
/// per-operation deadlines.  `Connection::call` still runs those phases under
/// separate deadlines, so the worst case is finite but spans multiple phases
/// rather than one fixed total.
///
/// # Errors
///
/// Returns an error if the socket cannot be opened, the handshake or call
/// times out or fails, or the response is not valid JSON.
fn call_ubus_at(
    socket: &Path,
    timeout: Duration,
    obj_path: &str,
    method: &str,
) -> Result<Value, Box<dyn std::error::Error>> {
    let stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let mut connection = ubus::Connection::new(stream)?;
    connection.set_timeout(Some(timeout))?;
    let json = connection.call(obj_path, method, "")?;
    let parsed: Value = serde_json::from_str(&json)?;
    Ok(parsed)
}

/// DHCP lease data used by the daemon.
///
/// hostnames is the raw MAC -> DNS-label map (IPv4 leases first, IPv6
/// leases fill gaps).  preferred_v6 records the DHCPv6-assigned ULA per MAC;
/// it is only a tie-breaker for AAAA selection and never publishes an address
/// that has not been seen in the neighbour table.
#[derive(Default)]
pub struct Leases {
    pub hostnames: HashMap<[u8; 6], String>,
    pub preferred_v6: HashMap<[u8; 6], Ipv6Addr>,
}

/// Decode a twelve-hex-digit MAC string (e.g. "020000000003") into raw bytes.
fn hex_to_mac(hex: &str) -> Option<[u8; 6]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 12 {
        return None;
    }
    let mut mac = [0u8; 6];
    let (pairs, _) = bytes.as_chunks::<2>();
    for (slot, pair) in mac.iter_mut().zip(pairs) {
        let pair = std::str::from_utf8(pair).ok()?;
        *slot = u8::from_str_radix(pair, 16).ok()?;
    }
    Some(mac)
}

/// Normalize a lease MAC to raw bytes.
///
/// Accept a bare 12-hex-digit address or six two-hex-digit groups joined by
/// one consistent `:` or `-` separator.  Reject doubled, mixed, or trailing
/// separators and wrong group sizes instead of silently deleting them.  This
/// keeps the common spellings (including odhcpd's bare lowercase form) while
/// refusing malformed input that could otherwise collapse into a valid MAC.
fn normalize_mac(raw: &str) -> Option<[u8; 6]> {
    if raw.len() == 12 && raw.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return hex_to_mac(raw);
    }

    let separator = raw.chars().find(|c| matches!(c, ':' | '-'))?;
    if raw
        .chars()
        .any(|c| matches!(c, ':' | '-') && c != separator)
    {
        return None;
    }

    let mut mac = [0u8; 6];
    let mut groups = raw.split(separator);
    for slot in &mut mac {
        let group = groups.next()?;
        if group.len() != 2 || !group.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        *slot = u8::from_str_radix(group, 16).ok()?;
    }
    if groups.next().is_some() {
        return None;
    }
    Some(mac)
}

/// Sanitize a DHCP hostname into a valid DNS label.
/// Replaces invalid characters with '-', collapses consecutive hyphens,
/// strips leading/trailing hyphens, and truncates to 63 chars.
fn sanitize_hostname(raw: &str) -> String {
    let sanitized: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    // Collapse consecutive hyphens and strip leading/trailing
    let collapsed: String = sanitized
        .split('-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<&str>>()
        .join("-");
    // Truncate to 63 chars (max DNS label length), then strip a trailing '-'.
    let truncated: String = collapsed.chars().take(63).collect();
    truncated.trim_end_matches('-').to_owned()
}

/// Extract a MAC address from a DHCPv6 DUID string.
///
/// Supports DUID-LLT (type 1, 28 hex digits) and DUID-LL (type 3, 20 hex
/// digits) with Ethernet hardware type 1.  Other DUID types, non-Ethernet
/// hardware types, wrong lengths, and trailing data are rejected so arbitrary
/// bytes cannot be mistaken for a MAC.  Returns the raw MAC bytes.
fn mac_from_duid(duid: &str) -> Option<[u8; 6]> {
    // All chars must be hex digits
    if !duid.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }

    let duid_type = u16::from_str_radix(duid.get(0..4)?, 16).ok()?;

    // DUID-LLT (1): type(4) + hw_type(4) + time(8) + mac(12) = 28 hex chars.
    // DUID-LL  (3): type(4) + hw_type(4) + mac(12)           = 20 hex chars.
    let (expected_len, mac_offset) = match duid_type {
        1 => (28, 16),
        3 => (20, 8),
        _ => return None,
    };
    if duid.len() != expected_len {
        return None;
    }

    let hw_type = u16::from_str_radix(duid.get(4..8)?, 16).ok()?;
    if hw_type != 1 {
        return None;
    }

    let mac_hex = duid.get(mac_offset..mac_offset + 12)?;
    hex_to_mac(mac_hex)
}

/// Return the per-interface lease map from a `dhcp ipv4leases`/`ipv6leases`
/// response.
///
/// odhcpd 2026.12.05 moved the leases under an `interface` object keyed by the
/// UCI interface name (`lan`), with the Linux device (`br-lan`) demoted to a
/// per-interface `device` field.  Older releases keyed the same map directly
/// under `device` using the device name.  Accept both layouts so a downgrade
/// (or an older OpenWrt release) keeps working.
fn lease_groups(response: &Value) -> Option<&Map<String, Value>> {
    response
        .get("interface")
        .and_then(Value::as_object)
        .or_else(|| response.get("device").and_then(Value::as_object))
}

/// Pick a lifetime field, preferring the current odhcpd spelling and falling
/// back to the legacy one.  Null is treated as absent so older data remains
/// eligible.
fn lifetime_field<'a>(address: &'a Value, current: &str, legacy: &str) -> Option<&'a Value> {
    address
        .get(current)
        .filter(|value| !value.is_null())
        .or_else(|| address.get(legacy).filter(|value| !value.is_null()))
}

/// A present zero lifetime marks the address deprecated or expired.  Missing
/// fields stay eligible, and infinite values (such as u32::MAX or -1) are
/// nonzero so they remain eligible too.
fn lifetime_is_zero(lifetime: Option<&Value>) -> bool {
    lifetime
        .and_then(Value::as_i64)
        .is_some_and(|seconds| seconds == 0)
}

/// True when neither lifetime field marks the address as deprecated or expired.
fn address_has_usable_lifetime(address: &Value) -> bool {
    let preferred = lifetime_field(address, "preferred-lifetime", "preferred");
    let valid = lifetime_field(address, "valid-lifetime", "valid");
    !(lifetime_is_zero(preferred) || lifetime_is_zero(valid))
}

fn parse_ipv4_leases(leases: &Value) -> Result<HashMap<[u8; 6], String>, String> {
    let groups =
        lease_groups(leases).ok_or("missing 'interface'/'device' in ipv4leases response")?;

    let mut result = HashMap::new();

    for (_group, device_data) in groups {
        // A group without a leases array is not fatal; odhcpd may publish an
        // interface that currently has no active leases.
        let Some(items) = device_data["leases"].as_array() else {
            continue;
        };
        for lease in items {
            let Some(mac) = lease["mac"].as_str().and_then(normalize_mac) else {
                continue;
            };
            let Some(hostname) = lease["hostname"].as_str() else {
                continue;
            };
            let hostname = sanitize_hostname(hostname);
            if hostname.is_empty() {
                continue;
            }
            // Store bare hostname only; the zone is appended by DnsUpdater
            result.insert(mac, hostname);
        }
    }

    Ok(result)
}

/// Merge DHCPv6 lease data: fill missing hostnames and record the assigned ULA
/// (preferred address) per MAC.  IPv4 mappings take precedence.  A present
/// zero preferred or valid lifetime excludes that address as deprecated or
/// expired, while missing lifetime fields remain eligible for older data.
fn merge_ipv6_leases(leases: &mut Leases, v6leases: &Value) {
    let Some(groups) = lease_groups(v6leases) else {
        return;
    };

    for (_group, device_data) in groups {
        let Some(items) = device_data["leases"].as_array() else {
            continue;
        };
        for lease in items {
            let Some(duid) = lease["duid"].as_str() else {
                continue;
            };
            let Some(mac) = mac_from_duid(duid) else {
                continue;
            };

            // Prefer the first eligible ULA address in the lease; GUA, PD, and
            // deprecated/expired addresses are ignored (PD is a prefix, not a
            // host address).
            let ula = lease["ipv6-addr"].as_array().and_then(|addrs| {
                addrs.iter().find_map(|addr| {
                    if !address_has_usable_lifetime(addr) {
                        return None;
                    }
                    let addr = addr["address"]
                        .as_str()
                        .and_then(|s| s.parse::<Ipv6Addr>().ok())?;
                    if_ipv6_in_private_subnet(&addr).then_some(addr)
                })
            });

            let hostname = if leases.hostnames.contains_key(&mac) {
                None
            } else {
                lease["hostname"]
                    .as_str()
                    .map(sanitize_hostname)
                    .filter(|hostname| !hostname.is_empty())
            };
            // IPv4 mappings take precedence; `or_insert` keeps the first
            // eligible ULA and hostname observed for duplicate leases.
            if let Some(addr) = ula {
                leases.preferred_v6.entry(mac).or_insert(addr);
            }
            if let Some(hostname) = hostname {
                leases.hostnames.insert(mac, hostname);
            }
        }
    }
}

/// Get the MAC-to-hostname mapping and DHCPv6 preferred ULA mapping.
///
/// # Errors
///
/// Returns an error if both the IPv4 and IPv6 lease queries fail.
pub fn get_lease() -> Result<Leases, String> {
    let mut leases = Leases::default();

    let v4 = call_ubus("dhcp", "ipv4leases")
        .map_err(|e| format!("ipv4leases: {e}"))
        .and_then(|v| parse_ipv4_leases(&v));
    let v6 = call_ubus("dhcp", "ipv6leases").map_err(|e| format!("ipv6leases: {e}"));

    match (v4, v6) {
        (Ok(v4), Ok(v6)) => {
            leases.hostnames = v4;
            merge_ipv6_leases(&mut leases, &v6);
            Ok(leases)
        }
        (Ok(v4), Err(e)) => {
            warn!("{e}; continuing with IPv4 leases only");
            leases.hostnames = v4;
            Ok(leases)
        }
        (Err(e), Ok(v6)) => {
            warn!("{e}; continuing with IPv6 leases only");
            merge_ipv6_leases(&mut leases, &v6);
            Ok(leases)
        }
        (Err(e4), Err(e6)) => Err(format!("{e4}; {e6}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::net::UnixListener;
    use std::time::Instant;

    fn mac(value: &str) -> [u8; 6] {
        crate::types::parse_mac(value).expect("valid test MAC")
    }

    fn temp_ubus_socket(tag: &str) -> std::path::PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        std::env::temp_dir().join(format!(
            "ipv6-neigh-ubus-{tag}-{}-{unique}.sock",
            std::process::id()
        ))
    }

    #[test]
    fn ubus_call_times_out_when_hello_never_arrives() {
        let path = temp_ubus_socket("no-hello");
        let listener = UnixListener::bind(&path).expect("bind test ubus socket");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept test ubus client");
            // Hold the connection open without a HELLO so the client blocks in
            // its pre-HELLO read until the injected timeout expires.
            let _ = std::io::copy(&mut stream, &mut std::io::sink());
        });

        let started = Instant::now();
        let error = call_ubus_at(&path, Duration::from_millis(100), "dhcp", "ipv4leases")
            .expect_err("call must fail without a HELLO");
        let elapsed = started.elapsed();
        assert!(
            error.to_string().contains("timed out"),
            "expected a timeout error, got: {error}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "ubus call took {elapsed:?} with a 100ms injected timeout"
        );
        server.join().expect("test ubus server thread");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn ubus_call_times_out_when_lookup_gets_no_reply() {
        let path = temp_ubus_socket("no-reply");
        let listener = UnixListener::bind(&path).expect("bind test ubus socket");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept test ubus client");
            // HELLO frame: version 0, cmd 0 (HELLO), sequence 0, peer id 0,
            // followed by an empty 4-byte blob tag.  The client then sends a
            // LOOKUP request and waits for a reply this server never sends.
            let hello: [u8; 12] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4];
            std::io::Write::write_all(&mut stream, &hello).expect("write ubus HELLO");
            let _ = std::io::copy(&mut stream, &mut std::io::sink());
        });

        let started = Instant::now();
        let error = call_ubus_at(&path, Duration::from_millis(100), "dhcp", "ipv4leases")
            .expect_err("call must fail when the lookup reply never arrives");
        let elapsed = started.elapsed();
        assert!(
            error.to_string().contains("timed out"),
            "expected a timeout error, got: {error}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "ubus call took {elapsed:?} with a 100ms injected timeout"
        );
        server.join().expect("test ubus server thread");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn sanitize_hostname_lowercases_and_replaces() {
        assert_eq!(sanitize_hostname("Example-Host-A"), "example-host-a");
        assert_eq!(
            sanitize_hostname("Example-Lamp_MIBT0001"),
            "example-lamp-mibt0001"
        );
        assert_eq!(sanitize_hostname("a__b"), "a-b");
        assert_eq!(sanitize_hostname("-a--b-"), "a-b");
        assert_eq!(sanitize_hostname(""), "");
    }

    #[test]
    fn sanitize_hostname_truncates_without_trailing_hyphen() {
        let long = format!("{}-x", "a".repeat(62));
        let out = sanitize_hostname(&long);
        assert_eq!(out.len(), 62);
        assert!(!out.ends_with('-'));
    }

    #[test]
    fn mac_from_duid_llt_and_ll() {
        // DUID-LLT: type 1, hw 1, time 314241ba, mac 020000000002
        assert_eq!(
            mac_from_duid("00010001314241ba020000000002"),
            Some(mac("02:00:00:00:00:02"))
        );
        // DUID-LL: type 3, hw 1, mac 001132123456
        assert_eq!(
            mac_from_duid("00030001001132123456"),
            Some(mac("00:11:32:12:34:56"))
        );
        assert_eq!(mac_from_duid("000200010011"), None);
        assert_eq!(mac_from_duid("zzzz"), None);
    }

    #[test]
    fn mac_from_duid_requires_ethernet_type_and_exact_length() {
        // Non-Ethernet hardware types are rejected for both DUID forms.
        assert_eq!(mac_from_duid("00010006314241ba020000000002"), None);
        assert_eq!(mac_from_duid("00030002020000000001"), None);
        // Extra trailing bytes or missing bytes must not be ignored.
        assert_eq!(mac_from_duid("00010001314241ba02000000000200"), None);
        assert_eq!(mac_from_duid("0003000102000000000100"), None);
        assert_eq!(mac_from_duid("00010001314241ba0200000000"), None);
        assert_eq!(mac_from_duid("000300010200000000"), None);
    }

    #[test]
    fn parse_ipv4_leases_skips_empty_hostnames() {
        let v = json!({
            "device": {
                "br-lan": {
                    "leases": [
                        {"mac": "020000000001", "hostname": "Example-Host-A"},
                        {"mac": "dca3a21fbabb", "hostname": ""},
                        {"mac": "e4fe4394229a"}
                    ]
                }
            }
        });
        let leases = parse_ipv4_leases(&v).unwrap();
        assert_eq!(leases.len(), 1);
        assert_eq!(
            leases.get(&mac("02:00:00:00:00:01")).unwrap(),
            "example-host-a"
        );
    }

    #[test]
    fn merge_ipv6_leases_prefers_ula_and_keeps_v4_name() {
        let v = json!({
            "device": {
                "br-lan": {
                    "leases": [
                        {
                            "duid": "00010001314241ba020000000002",
                            "hostname": "EXAMPLE-DESKTOP",
                            "ipv6-addr": [
                                {"address": "2001:db8:1:2::ff3"},
                                {"address": "fd12:3456:789a::ff3"}
                            ]
                        },
                        {
                            "duid": "00030001020000000001",
                            "hostname": "",
                            "ipv6-prefix": [
                                {"address": "fd12:3456:789a:1::", "prefix-length": 64}
                            ]
                        }
                    ]
                }
            }
        });
        let mut leases = Leases::default();
        leases
            .hostnames
            .insert(mac("02:00:00:00:00:02"), "v4name".to_string());
        merge_ipv6_leases(&mut leases, &v);

        assert_eq!(
            leases.hostnames.get(&mac("02:00:00:00:00:02")).unwrap(),
            "v4name"
        );
        assert_eq!(
            leases.preferred_v6.get(&mac("02:00:00:00:00:02")),
            Some(&"fd12:3456:789a::ff3".parse::<Ipv6Addr>().unwrap())
        );
        assert!(!leases.preferred_v6.contains_key(&mac("02:00:00:00:00:01")));
    }

    #[test]
    fn normalize_mac_accepts_common_spellings() {
        let expected = Some(mac("aa:bb:cc:dd:ee:ff"));
        assert_eq!(normalize_mac("aabbccddeeff"), expected);
        assert_eq!(normalize_mac("AABBCCDDEEFF"), expected);
        assert_eq!(normalize_mac("aa:bb:cc:dd:ee:ff"), expected);
        assert_eq!(normalize_mac("AA:BB:CC:DD:EE:FF"), expected);
        assert_eq!(normalize_mac("aa-bb-cc-dd-ee-ff"), expected);
        assert_eq!(normalize_mac("aabbccddeef"), None);
        assert_eq!(normalize_mac("zzzzzzzzzzzz"), None);
        assert_eq!(normalize_mac(""), None);
    }

    #[test]
    fn normalize_mac_rejects_malformed_separators_and_group_sizes() {
        for raw in [
            "aa::bb:cc:dd:ee:ff",
            "aa:bb-cc:dd:ee:ff",
            "aa-bb:cc-dd:ee-ff",
            "aa:bb:cc:dd:ee:ff:",
            "aa:bb:cc:dd:ee:",
            "aa:bb::cc:dd:ee:ff",
            "aa:bb:cc:dd:ee:ff:00",
            "aa:bb:cc:dd:ee",
            "a:bb:cc:dd:ee:ff",
            "aa:bb:cc:dd:ee:fff",
            "aa.bb.cc.dd.ee.ff",
        ] {
            assert_eq!(normalize_mac(raw), None, "{raw}");
        }
    }

    #[test]
    fn parse_ipv4_leases_interface_layout() {
        // odhcpd 2026.12.05: top-level "interface" keyed by UCI name, the
        // Linux device moved into each entry, and the address under "address".
        let v = json!({
            "interface": {
                "lan": {
                    "device": "br-lan",
                    "leases": [
                        {
                            "mac": "020000000010",
                            "hostname": "Example-Phone",
                            "accept-reconf": false,
                            "flags": ["bound"],
                            "address": "192.0.2.10",
                            "valid": 1809609
                        },
                        {
                            "mac": "020000000011",
                            "hostname": "Example-Plug_MIBT0001",
                            "address": "192.0.2.11",
                            "valid": -1
                        }
                    ]
                },
                "iot": {
                    "device": "phy1-ap0",
                    "leases": [
                        {"mac": "aabbccddeeff", "hostname": "", "address": "192.0.2.12"}
                    ]
                },
                "wan": {"device": "eth0"}
            }
        });
        let leases = parse_ipv4_leases(&v).unwrap();
        assert_eq!(leases.len(), 2);
        assert_eq!(
            leases.get(&mac("02:00:00:00:00:10")).unwrap(),
            "example-phone"
        );
        assert_eq!(
            leases.get(&mac("02:00:00:00:00:11")).unwrap(),
            "example-plug-mibt0001"
        );
    }

    #[test]
    fn merge_ipv6_leases_interface_layout() {
        let v = json!({
            "interface": {
                "lan": {
                    "device": "br-lan",
                    "leases": [
                        {
                            "duid": "00030001020000000010",
                            "hostname": "example-ipv6-host",
                            "ipv6-addr": [
                                {"address": "2001:db8:1:2::10", "preferred": 4424},
                                {"address": "fd12:3456:789a::10", "preferred": 4424}
                            ],
                            "valid": 4424
                        }
                    ]
                }
            }
        });
        let mut leases = Leases::default();
        merge_ipv6_leases(&mut leases, &v);

        let mac = mac("02:00:00:00:00:10");
        let name = leases.hostnames.get(&mac).map(String::as_str);
        assert_eq!(name, Some("example-ipv6-host"));
        assert_eq!(
            leases.preferred_v6.get(&mac),
            Some(&"fd12:3456:789a::10".parse::<Ipv6Addr>().unwrap())
        );
    }

    #[test]
    fn merge_ipv6_leases_prefers_eligible_ula_over_deprecated_ula() {
        let v = json!({
            "interface": {
                "lan": {
                    "leases": [{
                        "duid": "00030001020000000020",
                        "hostname": "example-eligible-host",
                        "ipv6-addr": [
                            {
                                "address": "fd12:3456:789a::20",
                                "preferred-lifetime": 0,
                                "valid-lifetime": 0
                            },
                            {
                                "address": "fd12:3456:789a::21",
                                "preferred-lifetime": 3600,
                                "valid-lifetime": 7200
                            }
                        ]
                    }]
                }
            }
        });
        let mut leases = Leases::default();
        merge_ipv6_leases(&mut leases, &v);

        let mac = mac("02:00:00:00:00:20");
        assert_eq!(
            leases.preferred_v6.get(&mac),
            Some(&"fd12:3456:789a::21".parse::<Ipv6Addr>().unwrap())
        );
        assert_eq!(
            leases.hostnames.get(&mac).map(String::as_str),
            Some("example-eligible-host")
        );
    }

    #[test]
    fn merge_ipv6_leases_omits_ula_when_all_addresses_are_deprecated_or_expired() {
        let v = json!({
            "device": {
                "br-lan": {
                    "leases": [
                        {
                            "duid": "00030001020000000021",
                            "hostname": "deprecated-host",
                            "ipv6-addr": [{
                                "address": "fd12:3456:789a::22",
                                "preferred-lifetime": 0,
                                "valid-lifetime": 3600
                            }]
                        },
                        {
                            "duid": "00030001020000000022",
                            "hostname": "expired-host",
                            "ipv6-addr": [{
                                "address": "fd12:3456:789a::23",
                                "preferred-lifetime": 3600,
                                "valid-lifetime": 0
                            }]
                        },
                        {
                            "duid": "00030001020000000023",
                            "hostname": "mixed-host",
                            "ipv6-addr": [
                                {
                                    "address": "2001:db8:1:2::24",
                                    "preferred-lifetime": 3600,
                                    "valid-lifetime": 3600
                                },
                                {
                                    "address": "fd12:3456:789a::24",
                                    "preferred": 0,
                                    "valid": 3600
                                }
                            ]
                        },
                        {
                            "duid": "00030001020000000024",
                            "hostname": "legacy-overridden",
                            "ipv6-addr": [{
                                "address": "fd12:3456:789a::25",
                                "preferred-lifetime": 0,
                                "preferred": u32::MAX,
                                "valid-lifetime": 3600,
                                "valid": u32::MAX
                            }]
                        }
                    ]
                }
            }
        });
        let mut leases = Leases::default();
        merge_ipv6_leases(&mut leases, &v);

        assert!(leases.preferred_v6.is_empty());
        assert_eq!(
            leases
                .hostnames
                .get(&mac("02:00:00:00:00:21"))
                .map(String::as_str),
            Some("deprecated-host")
        );
        assert_eq!(
            leases
                .hostnames
                .get(&mac("02:00:00:00:00:22"))
                .map(String::as_str),
            Some("expired-host")
        );
        assert_eq!(
            leases
                .hostnames
                .get(&mac("02:00:00:00:00:23"))
                .map(String::as_str),
            Some("mixed-host")
        );
        assert_eq!(
            leases
                .hostnames
                .get(&mac("02:00:00:00:00:24"))
                .map(String::as_str),
            Some("legacy-overridden")
        );
    }

    #[test]
    fn merge_ipv6_leases_keeps_missing_and_infinite_lifetimes_eligible() {
        let v = json!({
            "interface": {
                "lan": {
                    "leases": [
                        {
                            "duid": "00030001020000000031",
                            "hostname": "missing-lifetimes",
                            "ipv6-addr": [
                                {"address": "fd12:3456:789a::31"},
                                {"address": "fd12:3456:789a::32"}
                            ]
                        },
                        {
                            "duid": "00030001020000000032",
                            "hostname": "infinite-lifetimes",
                            "ipv6-addr": [{
                                "address": "fd12:3456:789a::33",
                                "preferred-lifetime": u32::MAX,
                                "valid-lifetime": -1
                            }]
                        },
                        {
                            "duid": "00030001020000000033",
                            "hostname": "legacy-lifetimes",
                            "ipv6-addr": [{
                                "address": "fd12:3456:789a::34",
                                "preferred-lifetime": 3600,
                                "preferred": 0,
                                "valid-lifetime": 7200,
                                "valid": 0
                            }]
                        }
                    ]
                }
            }
        });
        let mut leases = Leases::default();
        merge_ipv6_leases(&mut leases, &v);

        assert_eq!(
            leases.preferred_v6.get(&mac("02:00:00:00:00:31")),
            Some(&"fd12:3456:789a::31".parse::<Ipv6Addr>().unwrap())
        );
        assert_eq!(
            leases.preferred_v6.get(&mac("02:00:00:00:00:32")),
            Some(&"fd12:3456:789a::33".parse::<Ipv6Addr>().unwrap())
        );
        assert_eq!(
            leases.preferred_v6.get(&mac("02:00:00:00:00:33")),
            Some(&"fd12:3456:789a::34".parse::<Ipv6Addr>().unwrap())
        );
    }

    #[test]
    fn merge_ipv6_leases_records_ula_even_without_useful_hostname() {
        let v = json!({
            "interface": {
                "lan": {
                    "leases": [
                        {
                            "duid": "00030001020000000041",
                            "hostname": "",
                            "ipv6-addr": [{"address": "fd12:3456:789a::41"}]
                        },
                        {
                            "duid": "00030001020000000042",
                            "ipv6-addr": [{"address": "fd12:3456:789a::42"}]
                        }
                    ]
                }
            }
        });
        let mut leases = Leases::default();
        merge_ipv6_leases(&mut leases, &v);

        assert!(leases.hostnames.is_empty());
        assert_eq!(
            leases.preferred_v6.get(&mac("02:00:00:00:00:41")),
            Some(&"fd12:3456:789a::41".parse::<Ipv6Addr>().unwrap())
        );
        assert_eq!(
            leases.preferred_v6.get(&mac("02:00:00:00:00:42")),
            Some(&"fd12:3456:789a::42".parse::<Ipv6Addr>().unwrap())
        );
    }

    #[test]
    fn merge_ipv6_leases_keeps_first_ula_and_hostname_for_duplicate_mac() {
        let v = json!({
            "interface": {
                "lan": {
                    "leases": [
                        {
                            "duid": "00030001020000000051",
                            "hostname": "first-name",
                            "ipv6-addr": [{"address": "fd12:3456:789a::51"}]
                        },
                        {
                            "duid": "00030001020000000051",
                            "hostname": "second-name",
                            "ipv6-addr": [{"address": "fd12:3456:789a::52"}]
                        }
                    ]
                }
            }
        });
        let mut leases = Leases::default();
        merge_ipv6_leases(&mut leases, &v);

        assert_eq!(
            leases
                .hostnames
                .get(&mac("02:00:00:00:00:51"))
                .map(String::as_str),
            Some("first-name")
        );
        assert_eq!(
            leases.preferred_v6.get(&mac("02:00:00:00:00:51")),
            Some(&"fd12:3456:789a::51".parse::<Ipv6Addr>().unwrap())
        );
    }
}
