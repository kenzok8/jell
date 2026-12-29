use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::num::NonZeroU32;
use std::time::{Duration, Instant};

use log::trace;
use netlink_packet_route::neighbour::{NeighbourAttribute, NeighbourMessage, NeighbourState};
use rtnetlink::Handle;
use socket2::{Domain, Protocol, SockAddr, Socket, Type};

use crate::observer::Observer;
use crate::types::{HostIpMap, RegisteredEntry, format_mac};

/// Caps probes per 1s scheduler tick: interval N with M entries needs ceil(M / N) per second.
#[must_use = "probe budget is discarded"]
fn per_tick_budget(entry_count: usize, interval_secs: u64) -> usize {
    if interval_secs == 0 || entry_count == 0 {
        return 0;
    }
    let entry_count = u64::try_from(entry_count).unwrap_or(u64::MAX);
    let budget = entry_count.div_ceil(interval_secs).max(1);
    usize::try_from(budget).unwrap_or(usize::MAX)
}

/// `socket2` treats `None` as "unbind the device", so zero is rejected explicitly.
fn checked_ifindex(ifindex: u32) -> std::io::Result<NonZeroU32> {
    NonZeroU32::new(ifindex).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "interface index must not be zero",
        )
    })
}

fn compute_icmpv4_checksum(packet: &mut [u8; 8]) {
    if let Some(field) = packet.get_mut(2) {
        *field = 0;
    }
    if let Some(field) = packet.get_mut(3) {
        *field = 0;
    }
    let mut sum = 0u32;
    for chunk in packet.chunks(2) {
        let high = chunk.first().copied().unwrap_or(0);
        let low = chunk.get(1).copied().unwrap_or(0);
        let word = u16::from_be_bytes([high, low]);
        sum = sum.wrapping_add(u32::from(word));
    }
    while (sum >> 16) > 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    let folded = u16::try_from(sum).expect("folded ICMP checksum fits in u16");
    let checksum = !folded;
    if let Some(field) = packet.get_mut(2..4) {
        field.copy_from_slice(&checksum.to_be_bytes());
    }
}

#[cfg(any(target_os = "linux", test))]
const ICMP6_FILTER: libc::c_int = 1;
#[cfg(any(target_os = "linux", test))]
const ICMP6_FILTER_BLOCK_ALL: [u8; 32] = [0xff; 32];
#[cfg(any(target_os = "linux", test))]
const BPF_RET_K: u16 = 0x06; // BPF_RET | BPF_K

#[cfg(any(target_os = "linux", test))]
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SockFilter {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

#[cfg(any(target_os = "linux", test))]
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct SockFprog {
    len: u16,
    filter: *const SockFilter,
}

#[cfg(any(target_os = "linux", test))]
const DROP_ALL_BPF: [SockFilter; 1] = [SockFilter {
    code: BPF_RET_K,
    jt: 0,
    jf: 0,
    k: 0,
}];

#[cfg(target_os = "linux")]
fn install_icmpv6_drop_filter(socket: &Socket) -> bool {
    use std::os::fd::AsRawFd;

    let len = libc::socklen_t::try_from(std::mem::size_of_val(&ICMP6_FILTER_BLOCK_ALL))
        .expect("ICMP6_FILTER payload fits in socklen_t");
    // SAFETY: `socket` is a valid open ICMPv6 raw socket for the duration of this call,
    // and `ICMP6_FILTER_BLOCK_ALL` is a properly initialized 32-byte `icmp6_filter`.
    let rc = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_ICMPV6,
            ICMP6_FILTER,
            ICMP6_FILTER_BLOCK_ALL.as_ptr().cast::<libc::c_void>(),
            len,
        )
    };
    if rc != 0 {
        log::warn!(
            "failed to install ICMPv6 drop filter on probe socket: {}",
            std::io::Error::last_os_error()
        );
        return false;
    }
    true
}

#[cfg(not(target_os = "linux"))]
fn install_icmpv6_drop_filter(_socket: &Socket) -> bool {
    false
}

#[cfg(target_os = "linux")]
fn install_bpf_drop_filter(socket: &Socket) -> bool {
    use std::os::fd::AsRawFd;

    let prog = SockFprog {
        len: 1,
        filter: DROP_ALL_BPF.as_ptr(),
    };
    let len = libc::socklen_t::try_from(std::mem::size_of_val(&prog))
        .expect("sock_fprog fits in socklen_t");
    // SAFETY: `socket` is a valid open raw socket, and both `prog` and `DROP_ALL_BPF` are
    // initialized, properly aligned, and live for the entire synchronous setsockopt call.
    let rc = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_ATTACH_FILTER,
            std::ptr::from_ref(&prog).cast::<libc::c_void>(),
            len,
        )
    };
    if rc != 0 {
        log::warn!(
            "failed to install BPF drop filter on ICMPv4 probe socket: {}",
            std::io::Error::last_os_error()
        );
        return false;
    }
    true
}

#[cfg(not(target_os = "linux"))]
fn install_bpf_drop_filter(_socket: &Socket) -> bool {
    false
}

/// Reusable raw ICMP probe sockets. Binding the device before each send mutates
/// socket state; the probe methods take `&mut self` to guarantee exclusive use.
pub(crate) struct Prober {
    v6: Socket,
    v4: Socket,
    v6_filtered: bool,
    v4_filtered: bool,
    icmp_id: u16,
    icmp_seq: u16,
}

impl Prober {
    pub fn new() -> std::io::Result<Self> {
        // RAW ICMP avoids DGRAM ping_group_range restrictions; ICMPv6 checksum is kernel-computed.
        let v6 = Socket::new(Domain::IPV6, Type::RAW, Some(Protocol::ICMPV6))?;
        v6.set_nonblocking(true)?;
        let _ = v6.set_recv_buffer_size(4096);
        let v6_filtered = install_icmpv6_drop_filter(&v6);

        let v4 = Socket::new(Domain::IPV4, Type::RAW, Some(Protocol::ICMPV4))?;
        v4.set_nonblocking(true)?;
        let _ = v4.set_recv_buffer_size(4096);
        let v4_filtered = install_bpf_drop_filter(&v4);

        let icmp_id = u16::try_from(std::process::id() & u32::from(u16::MAX))
            .expect("masked process id fits in u16");

        Ok(Self {
            v6,
            v4,
            v6_filtered,
            v4_filtered,
            icmp_id,
            icmp_seq: 1,
        })
    }

    pub fn send_icmpv6_echo(&mut self, addr: Ipv6Addr, ifindex: u32) -> std::io::Result<u16> {
        let ifindex = checked_ifindex(ifindex)?;
        self.v6.bind_device_by_index_v6(Some(ifindex))?;

        let seq = self.icmp_seq;
        self.icmp_seq = self.icmp_seq.wrapping_add(1);
        let [id_hi, id_lo] = self.icmp_id.to_be_bytes();
        let [seq_hi, seq_lo] = seq.to_be_bytes();

        let packet: [u8; 8] = [128, 0, 0, 0, id_hi, id_lo, seq_hi, seq_lo];
        let dest = SockAddr::from(std::net::SocketAddrV6::new(addr, 0, 0, 0));
        self.v6.send_to(&packet, &dest)?;
        Ok(seq)
    }

    pub fn send_icmpv4_echo(&mut self, addr: Ipv4Addr, ifindex: u32) -> std::io::Result<u16> {
        let ifindex = checked_ifindex(ifindex)?;
        self.v4.bind_device_by_index_v4(Some(ifindex))?;

        let seq = self.icmp_seq;
        self.icmp_seq = self.icmp_seq.wrapping_add(1);
        let [id_hi, id_lo] = self.icmp_id.to_be_bytes();
        let [seq_hi, seq_lo] = seq.to_be_bytes();

        let mut packet: [u8; 8] = [8, 0, 0, 0, id_hi, id_lo, seq_hi, seq_lo];
        compute_icmpv4_checksum(&mut packet);
        let dest = SockAddr::from(std::net::SocketAddrV4::new(addr, 0));
        self.v4.send_to(&packet, &dest)?;
        Ok(seq)
    }

    /// Drain pending ICMP Echo Replies periodically to prevent kernel receive-buffer accumulation.
    /// Sockets with an active kernel drop filter are skipped.
    pub fn drain_replies(&mut self, max: usize) {
        if self.v6_filtered && self.v4_filtered {
            return;
        }
        let mut buf = [std::mem::MaybeUninit::<u8>::uninit(); 2048];
        if !self.v6_filtered {
            for _ in 0..max {
                match self.v6.recv_from(&mut buf) {
                    Ok(_) => {}
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        }
        if !self.v4_filtered {
            for _ in 0..max {
                match self.v4.recv_from(&mut buf) {
                    Ok(_) => {}
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        }
    }
}

/// Only inactive/unresolved dynamic states need an explicit probe.
fn needs_probe(state: Option<NeighbourState>) -> bool {
    matches!(
        state,
        None | Some(
            NeighbourState::None
                | NeighbourState::Incomplete
                | NeighbourState::Stale
                | NeighbourState::Failed
        )
    )
}

fn is_unicast_mac(bytes: [u8; 6]) -> bool {
    let [first, ..] = bytes;
    bytes != [0; 6] && (first & 1) == 0
}

/// Must be six bytes, non-zero, and unicast.
pub(crate) fn known_unicast_mac_bytes(mac: &[u8]) -> Result<[u8; 6], String> {
    let Ok(bytes) = <[u8; 6]>::try_from(mac) else {
        return Err(format!("invalid mac {}", format_mac(mac)));
    };
    if !is_unicast_mac(bytes) {
        return Err(format!("not a unicast neighbour mac: {}", format_mac(mac)));
    }
    Ok(bytes)
}

#[must_use = "link-layer address is discarded"]
pub(crate) fn link_layer_mac(message: &NeighbourMessage) -> Option<&[u8]> {
    message.attributes.iter().find_map(|attr| match attr {
        NeighbourAttribute::LinkLayerAddress(mac) => Some(mac.as_slice()),
        _ => None,
    })
}

/// Bounded per-worker diagnostic sampling. Tracks one failing target so a success
/// for a different device cannot falsely report recovery.
#[derive(Default)]
pub(crate) struct ProbeFailures {
    target: Option<IpAddr>,
    last_warning: Option<Instant>,
}
impl ProbeFailures {
    fn notice(
        &mut self,
        addr: IpAddr,
        result: &Result<bool, String>,
        now: Instant,
    ) -> Option<bool> {
        match result {
            Err(_) => {
                if self
                    .last_warning
                    .is_none_or(|at| now.saturating_duration_since(at) >= Duration::from_secs(60))
                {
                    self.target = Some(addr);
                    self.last_warning = Some(now);
                    return Some(false);
                }
            }
            Ok(true) if self.target == Some(addr) => {
                self.target = None;
                return Some(true);
            }
            _ => {}
        }
        None
    }
    pub(crate) fn report(&mut self, addr: IpAddr, result: &Result<bool, String>) {
        match self.notice(addr, result, Instant::now()) {
            Some(false) => {
                if let Err(error) = result {
                    log::warn!(
                        "neighbour probe request failed for {addr}: {error}; \
                         further warnings limited to once per minute"
                    );
                }
            }
            Some(true) => log::info!(
                "neighbour probe requests accepted again for {addr} \
                 (awaiting kernel reachability confirmation)"
            ),
            None => {}
        }
    }
}

/// Request NUD probing from a learned MAC and recent kernel state; an ACK is not
/// reachability confirmation. Using the known MAC lets the kernel resolve via unicast NS
/// (some clients ignore multicast NS for addresses in a new prefix). Active probes/static
/// entries are skipped; only REACHABLE confirms.
pub(crate) async fn probe_known_neighbour(
    handle: &Handle,
    ifindex: u32,
    addr: IpAddr,
    mac: [u8; 6],
    state: Option<NeighbourState>,
) -> Result<bool, String> {
    if ifindex == 0 {
        return Err("ifindex 0".to_owned());
    }
    if !is_unicast_mac(mac) {
        return Err(format!("not a unicast neighbour mac: {}", format_mac(&mac)));
    }
    if !needs_probe(state) {
        return Ok(false);
    }
    let request = handle
        .neighbours()
        .add(ifindex, addr)
        .state(NeighbourState::Probe)
        .link_layer_address(&mac)
        .replace()
        .execute();
    match tokio::time::timeout(Duration::from_secs(2), request).await {
        Ok(Ok(())) => Ok(true),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => Err("neighbour probe request timed out".to_owned()),
    }
}

fn owner_matches(known: [u8; 6], observed: Option<&[u8]>) -> bool {
    observed.is_none_or(|mac| mac.is_empty() || mac == known.as_slice())
}

fn advance_due(due: &mut Instant, now: Instant, interval: Duration) {
    if now.duration_since(*due) > interval.saturating_mul(4) {
        *due = now + interval;
    } else {
        while *due <= now {
            *due += interval;
        }
    }
}

/// Probes DNS-registered entries; GUA keepalive has its own task. Returns the count
/// of requests accepted/sent, not successful responses.
#[must_use = "returns the number of probes sent"]
pub(crate) async fn run_probe_scheduler(
    handle: &Handle,
    registered: &mut HostIpMap<RegisteredEntry>,
    probe_interval: u64,
    managed: &crate::keepalive::Managed,
    observer: &Observer,
    failures: &mut ProbeFailures,
) -> usize {
    if probe_interval == 0 {
        return 0;
    }
    let now = Instant::now();
    let eligible = |ip: IpAddr, entry: &RegisteredEntry| !matches!(ip, IpAddr::V6(addr) if managed.handles(entry.ifindex, addr, entry.mac));
    let budget = per_tick_budget(
        registered
            .iter()
            .filter(|((_, ip), entry)| eligible(*ip, entry))
            .count(),
        probe_interval,
    );
    let mut due: Vec<_> = registered
        .iter_mut()
        .filter(|((_, ip), entry)| entry.next_probe_due <= now && eligible(*ip, entry))
        .collect();
    due.sort_by_key(|(_, entry)| entry.next_probe_due);
    due.truncate(budget);
    if due.is_empty() {
        return 0;
    }
    let mut sent: usize = 0;
    for ((_hostname, addr), entry) in due {
        let result = match observer.lookup(entry.ifindex, addr) {
            Ok(observed) => {
                let kernel_mac = observed
                    .as_ref()
                    .and_then(|entry| link_layer_mac(&entry.message));
                match known_unicast_mac_bytes(&entry.mac) {
                    Ok(mac) if !owner_matches(mac, kernel_mac) => Ok(false),
                    Err(error) => Err(error),
                    Ok(mac) => {
                        let state = observed.as_ref().map(|entry| entry.message.header.state);
                        if let Some(observed) = &observed
                            && observed.message.header.state == NeighbourState::Reachable
                        {
                            entry.last_confirmed = observed.observed_at;
                        }
                        let result =
                            probe_known_neighbour(handle, entry.ifindex, addr, mac, state).await;
                        failures.report(addr, &result);
                        result
                    }
                }
            }
            Err(()) => Err("neighbour observer not synchronized".to_owned()),
        };
        let completed_at = Instant::now();
        match result {
            Ok(requested) => {
                sent += usize::from(requested);
                advance_due(
                    &mut entry.next_probe_due,
                    completed_at,
                    Duration::from_secs(probe_interval),
                );
            }
            Err(error) => {
                trace!("registered probe failed for {addr}: {error}");
                entry.next_probe_due = completed_at + Duration::from_secs(5);
            }
        }
    }
    sent
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_failure_logs_are_bounded_and_recovery_requires_same_target_ack() {
        let mut log = ProbeFailures::default();
        let a: IpAddr = "2001:db8::1".parse().unwrap();
        let b: IpAddr = "2001:db8::2".parse().unwrap();
        let now = Instant::now();
        assert_eq!(log.notice(a, &Err("denied".into()), now), Some(false));
        for n in 1..60 {
            assert_eq!(
                log.notice(b, &Err(format!("error {n}")), now + Duration::from_secs(n)),
                None
            );
        }
        assert_eq!(log.notice(b, &Ok(true), now), None);
        assert_eq!(log.notice(a, &Ok(false), now), None);
        assert_eq!(log.notice(a, &Ok(true), now), Some(true));
        assert_eq!(log.notice(a, &Err("denied".into()), now), None);
        assert_eq!(log.notice(a, &Ok(true), now), None);
        assert_eq!(
            log.notice(b, &Err("denied".into()), now + Duration::from_secs(60)),
            Some(false)
        );
    }

    #[test]
    fn probe_failure_limiting_covers_both_address_families() {
        let mut log = ProbeFailures::default();
        let v4: IpAddr = "192.0.2.1".parse().unwrap();
        let v6: IpAddr = "2001:db8::1".parse().unwrap();
        let now = Instant::now();
        assert_eq!(log.notice(v4, &Err("denied".into()), now), Some(false));
        assert_eq!(
            log.notice(v6, &Err("denied".into()), now + Duration::from_secs(1)),
            None
        );
        assert_eq!(
            log.notice(v4, &Ok(true), now + Duration::from_secs(2)),
            Some(true)
        );
        assert_eq!(
            log.notice(v6, &Err("denied".into()), now + Duration::from_secs(60)),
            Some(false)
        );
    }

    #[test]
    fn per_tick_budget_meets_interval() {
        assert_eq!(per_tick_budget(0, 15), 0);
        assert_eq!(per_tick_budget(9, 0), 0);
        assert_eq!(per_tick_budget(9, 15), 1);
        assert_eq!(per_tick_budget(15, 15), 1);
        assert_eq!(per_tick_budget(16, 15), 2);
        assert_eq!(per_tick_budget(30, 15), 2);
        assert_eq!(per_tick_budget(100, 15), 7);
        assert_eq!(per_tick_budget(1, 3600), 1);
    }
    #[test]
    fn interface_index_zero_is_rejected_and_nonzero_is_preserved() {
        let error = checked_ifindex(0).expect_err("zero ifindex must be rejected");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(checked_ifindex(1).expect("nonzero ifindex").get(), 1);
        assert_eq!(
            checked_ifindex(u32::MAX).expect("max ifindex").get(),
            u32::MAX
        );
    }
    #[test]
    fn icmpv4_checksum_known_vector() {
        let mut packet = [8u8, 0, 0, 0, 0x12, 0x34, 0x00, 0x01];
        compute_icmpv4_checksum(&mut packet);
        assert_eq!(&packet[2..4], &[0xe5, 0xca]);
    }
    #[test]
    fn probes_recover_missing_or_failed_entries() {
        assert!(needs_probe(None));
        for state in [
            NeighbourState::None,
            NeighbourState::Incomplete,
            NeighbourState::Stale,
            NeighbourState::Failed,
        ] {
            assert!(needs_probe(Some(state)));
        }
    }
    #[test]
    fn probes_preserve_health_active_probes_and_admin_state() {
        for state in [
            NeighbourState::Reachable,
            NeighbourState::Delay,
            NeighbourState::Probe,
            NeighbourState::Permanent,
            NeighbourState::Noarp,
        ] {
            assert!(!needs_probe(Some(state)));
        }
    }
    #[test]
    fn known_mac_bytes_must_be_six_bytes_nonzero_unicast() {
        assert_eq!(
            known_unicast_mac_bytes(&[2, 0, 0, 0, 0, 1]),
            Ok([2, 0, 0, 0, 0, 1])
        );
        for mac in [
            &[0u8, 0, 0, 0, 0, 0][..],
            &[0xffu8; 6][..],
            &[0x33, 0x33, 0, 0, 0, 1][..],
            &[2u8, 0, 0, 0, 0][..],
            &[][..],
        ] {
            assert!(known_unicast_mac_bytes(mac).is_err(), "{mac:?}");
        }
    }
    #[test]
    fn link_layer_address_is_extracted_from_neighbour_message() {
        let mut message = NeighbourMessage::default();
        assert_eq!(link_layer_mac(&message), None);
        message
            .attributes
            .push(NeighbourAttribute::LinkLayerAddress(vec![2, 0, 0, 0, 0, 1]));
        assert_eq!(link_layer_mac(&message), Some(&[2u8, 0, 0, 0, 0, 1][..]));
    }
    #[test]
    fn learned_owner_change_blocks_stale_mac_reinstallation() {
        let old = [2, 0, 0, 0, 0, 1];
        let new = [2, 0, 0, 0, 0, 2];
        assert!(owner_matches(old, Some(&old)));
        assert!(!owner_matches(old, Some(&new)));
        assert!(owner_matches(old, None));
        assert!(owner_matches(old, Some(&[])));
    }
    #[test]
    fn servicing_a_healthy_entry_advances_its_deadline() {
        let now = Instant::now() + Duration::from_secs(120);
        let mut due = now
            .checked_sub(Duration::from_secs(2))
            .expect("future-anchored test instant is 120s ahead");
        advance_due(&mut due, now, Duration::from_secs(15));
        assert_eq!(due, now + Duration::from_secs(13));
        due = now
            .checked_sub(Duration::from_secs(100))
            .expect("future-anchored test instant is 120s ahead");
        advance_due(&mut due, now, Duration::from_secs(15));
        assert_eq!(due, now + Duration::from_secs(15));
    }

    #[test]
    fn drop_filter_abi_layout_and_constants_match_linux_uapi() {
        assert_eq!(ICMP6_FILTER, 1);
        assert_eq!(ICMP6_FILTER_BLOCK_ALL, [0xffu8; 32]);
        assert_eq!(std::mem::size_of::<SockFilter>(), 8);
        assert_eq!(std::mem::align_of::<SockFilter>(), 4);
        assert_eq!(
            std::mem::size_of::<SockFprog>(),
            2 * std::mem::size_of::<usize>()
        );
        assert_eq!(
            std::mem::align_of::<SockFprog>(),
            std::mem::align_of::<*const SockFilter>()
        );
        assert_eq!(DROP_ALL_BPF.len(), 1);
        assert_eq!(
            DROP_ALL_BPF[0],
            SockFilter {
                code: 0x06,
                jt: 0,
                jf: 0,
                k: 0,
            }
        );
        let prog = SockFprog {
            len: 1,
            filter: DROP_ALL_BPF.as_ptr(),
        };
        assert_eq!(prog.len, 1);
        assert_eq!(prog.filter, DROP_ALL_BPF.as_ptr());
    }
}
