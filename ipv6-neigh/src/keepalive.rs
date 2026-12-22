//! GUA/ULA neighbour maintenance independent of DNS publication and DHCP names.
use crate::filter::{if_ipv6_in_private_subnet, ipv6_in_prefix, is_gua_ipv6};
use crate::iface::is_addr_deprecated;
use crate::observer::{CALIBRATION_INTERVAL, NeighbourEvent, Observer};
use crate::probe::{ProbeFailures, probe_known_neighbour};
use crate::types::{LanPrefix, ObservedMac, should_track_neighbour, stable_jitter_offset};
use futures::TryStreamExt;
use log::{debug, warn};
use netlink_packet_route::address::AddressAttribute;
use netlink_packet_route::neighbour::{
    NeighbourAddress, NeighbourAttribute, NeighbourMessage, NeighbourState,
};
use rtnetlink::{Handle, new_connection};
use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::time::{self, MissedTickBehavior};

const MAX_CANDIDATES: usize = 4096;
const MAX_TOMBSTONES: usize = 4096;
const RETRY_INTERVAL: Duration = Duration::from_secs(5);
const NETLINK_TIMEOUT: Duration = Duration::from_secs(3);
const TICK_WORK_BUDGET: Duration = Duration::from_secs(1);

#[derive(Clone)]
pub(crate) struct Config {
    pub iface: String,
    pub interval_secs: u64,
    pub per_host: usize,
    pub retention_secs: u64,
    /// Maintain GUA (2000::/3) neighbours.
    pub track_gua: bool,
    /// Maintain ULA (fc00::/7) neighbours.
    pub track_ula: bool,
}
struct Candidate {
    mac: [u8; 6],
    state: Option<NeighbourState>,
    first_seen: Instant,
    last_confirmed: Option<Instant>,
    next_due: Instant,
    attempts: u32,
}
struct Retired {
    until: Instant,
    next_retry: Instant,
    pending: bool,
}
#[derive(Default)]
struct Candidates {
    entries: HashMap<Ipv6Addr, Candidate>,
    tombstones: HashMap<(Ipv6Addr, [u8; 6]), Retired>,
    ifindex: Option<u32>,
    active: bool,
}

#[derive(Clone, Default)]
pub(crate) struct Managed(Arc<Mutex<Candidates>>);

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CandidateSnapshot {
    pub(crate) ip: Ipv6Addr,
    pub(crate) mac: [u8; 6],
    pub(crate) state: Option<NeighbourState>,
    pub(crate) last_confirmed_ago_secs: Option<u64>,
    pub(crate) attempts: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub(crate) active: bool,
    pub(crate) ifindex: Option<u32>,
    pub(crate) candidates: Vec<CandidateSnapshot>,
    pub(crate) tombstones_count: usize,
}

impl Managed {
    fn lock(&self) -> MutexGuard<'_, Candidates> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn handles(&self, ifindex: u32, addr: Ipv6Addr, mac: [u8; 6]) -> bool {
        let table = self.lock();
        table.active
            && table.ifindex == Some(ifindex)
            && table.entries.get(&addr).is_some_and(|e| e.mac == mac)
    }

    /// Capture a read-only view of the current candidate and tombstone tables.
    pub(crate) fn snapshot(&self) -> Snapshot {
        let table = self.lock();
        let now = Instant::now();
        let mut candidates: Vec<_> = table
            .entries
            .iter()
            .map(|(addr, entry)| CandidateSnapshot {
                ip: *addr,
                mac: entry.mac,
                state: entry.state,
                last_confirmed_ago_secs: entry
                    .last_confirmed
                    .map(|at| now.saturating_duration_since(at).as_secs()),
                attempts: entry.attempts,
            })
            .collect();
        candidates.sort_by_key(|candidate| candidate.ip);
        Snapshot {
            active: table.active,
            ifindex: table.ifindex,
            candidates,
            tombstones_count: table.tombstones.len(),
        }
    }
}

impl Candidates {
    fn observe(
        &mut self,
        addr: Ipv6Addr,
        mac: impl Into<ObservedMac>,
        state: NeighbourState,
        now: Instant,
        config: &Config,
    ) {
        let mac = mac.into();
        let mac_bytes = mac.bytes();
        let mac_valid = mac.valid_unicast();
        // Respect administrative entries and learned ownership even when the
        // new owner's NUD state is not yet eligible for admission.
        if matches!(state, NeighbourState::Permanent | NeighbourState::Noarp) {
            self.entries.remove(&addr);
            self.tombstones.retain(|(ip, _), _| *ip != addr);
            return;
        }
        if let Some(valid) = mac_valid
            && self
                .entries
                .get(&addr)
                .is_some_and(|entry| entry.mac != valid)
        {
            self.entries.remove(&addr);
        }
        if let Some(valid) = mac_valid
            && !self.tombstones.is_empty()
        {
            self.tombstones
                .retain(|(ip, owner), _| *ip != addr || *owner == valid);
            if matches!(
                state,
                NeighbourState::Reachable | NeighbourState::Delay | NeighbourState::Probe
            ) && let Some(retired) = self.tombstones.get_mut(&(addr, valid))
            {
                retired.pending = false;
            }
        }
        // A valid unicast MAC is always non-empty, so the presence flag is true here.
        if mac_valid.is_none() || !should_track_neighbour(state, true) {
            if let Some(entry) = self.entries.get_mut(&addr)
                && (mac.is_empty() || mac_bytes == Some(entry.mac))
            {
                entry.state = if matches!(
                    state,
                    NeighbourState::Failed | NeighbourState::Incomplete | NeighbourState::None
                ) {
                    Some(state)
                } else {
                    None
                };
            }
            return;
        }
        let Some(mac) = mac_valid else {
            return;
        };
        if let Some(entry) = self.entries.get_mut(&addr) {
            entry.state = Some(state);
            if state == NeighbourState::Reachable {
                entry.last_confirmed = Some(now);
                entry.attempts = 0;
            }
            return;
        }
        if config.per_host == 0 || self.entries.len() >= MAX_CANDIDATES {
            return;
        }
        // Quota is per (MAC, address family) so a full GUA set cannot starve ULA.
        // Guard here as well as in Scope::permits so a direct caller can never
        // park an unmaintainable address in a shared "no family" quota bucket.
        let Some(family) = family_of(&addr) else {
            return;
        };
        let key = (addr, mac);
        if state != NeighbourState::Reachable
            && self
                .tombstones
                .get(&key)
                .is_some_and(|retired| retired.until > now)
        {
            return;
        }
        if self
            .entries
            .iter()
            .filter(|(other, entry)| entry.mac == mac && family_of(other) == Some(family))
            .count()
            >= config.per_host
        {
            // Confirmed rotation can replace a candidate never confirmed at all.
            // Repeated dump order cannot displace other confirmed addresses.
            let evict = (state == NeighbourState::Reachable)
                .then(|| {
                    self.entries
                        .iter()
                        .filter(|(other, e)| {
                            e.mac == mac
                                && family_of(other) == Some(family)
                                && e.last_confirmed.is_none()
                        })
                        .min_by_key(|(addr, e)| (e.first_seen, **addr))
                        .map(|(addr, _)| *addr)
                })
                .flatten();
            if let Some(victim) = evict {
                self.entries.remove(&victim);
            } else {
                return;
            }
        }
        self.tombstones.remove(&key);
        self.entries.insert(
            addr,
            Candidate {
                mac,
                state: Some(state),
                first_seen: now,
                last_confirmed: (state == NeighbourState::Reachable).then_some(now),
                next_due: now + stable_jitter_offset(mac, addr, config.interval_secs),
                attempts: 0,
            },
        );
    }

    // A genuinely new STALE notification after retirement warrants one bounded
    // recovery probe. Repeated snapshots and our own PROBE events do not.
    fn recovery_hint(
        &mut self,
        addr: Ipv6Addr,
        mac: impl Into<ObservedMac>,
        state: NeighbourState,
    ) {
        let mac = mac.into();
        if state == NeighbourState::Stale
            && let Some(mac) = mac.valid_unicast()
            && !self.tombstones.is_empty()
            && let Some(retired) = self.tombstones.get_mut(&(addr, mac))
        {
            retired.pending = true;
        }
    }
    fn recovery_due(&mut self, now: Instant) -> Option<(Ipv6Addr, [u8; 6])> {
        let (key, retired) = self
            .tombstones
            .iter_mut()
            .filter(|(_, entry)| entry.pending && entry.next_retry <= now && entry.until > now)
            .min_by(|(key_a, entry_a), (key_b, entry_b)| {
                (entry_a.next_retry, key_a).cmp(&(entry_b.next_retry, key_b))
            })?;
        retired.pending = false;
        retired.next_retry = now + Duration::from_secs(60);
        Some(*key)
    }

    fn missing(&mut self, addr: Ipv6Addr, mac: impl Into<ObservedMac>) {
        let mac = mac.into();
        if let Some(entry) = self.entries.get_mut(&addr)
            && (mac.is_empty() || mac.matches(entry.mac))
        {
            entry.state = None;
        }
    }
    fn expire(&mut self, now: Instant, config: &Config) {
        self.tombstones.retain(|_, retired| retired.until > now);
        let retention = Duration::from_secs(config.retention_secs);
        let expired: Vec<Ipv6Addr> = self
            .entries
            .iter()
            .filter(|(_, entry)| {
                now.saturating_duration_since(entry.last_confirmed.unwrap_or(entry.first_seen))
                    >= retention
            })
            .map(|(addr, _)| *addr)
            .collect();
        for addr in expired {
            let Some(entry) = self.entries.remove(&addr) else {
                continue;
            };
            let mac = entry.mac;
            if self.tombstones.len() >= MAX_TOMBSTONES
                && let Some(key) = self
                    .tombstones
                    .iter()
                    .min_by_key(|(_, retired)| retired.until)
                    .map(|(key, _)| *key)
            {
                self.tombstones.remove(&key);
            }
            self.tombstones.insert(
                (addr, mac),
                Retired {
                    until: now + retention,
                    next_retry: now,
                    pending: false,
                },
            );
            debug!("keepalive: retired unconfirmed address {addr}");
        }
    }
    fn due(&self, now: Instant, config: &Config) -> Vec<Ipv6Addr> {
        // The 1s tick services at most 16 candidates, so the sweep rate is
        // capped at a fixed 16 probes/s regardless of entry count.  At the
        // default 30s interval more than roughly 480 candidates can no longer
        // be serviced within the configured interval, and the actual sweep
        // period exceeds it.
        let interval_secs = usize::try_from(config.interval_secs)
            .unwrap_or(usize::MAX)
            .max(1);
        let budget: usize = self.entries.len().div_ceil(interval_secs).clamp(1, 16);
        let mut due: Vec<_> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.next_due <= now)
            .map(|(addr, entry)| (*addr, entry.next_due))
            .collect();
        due.sort_by_key(|(addr, when)| (*when, *addr));
        due.into_iter().take(budget).map(|(addr, _)| addr).collect()
    }
    fn attempted(&mut self, addr: Ipv6Addr, now: Instant, config: &Config, sent_or_error: bool) {
        if let Some(entry) = self.entries.get_mut(&addr) {
            let delay = if sent_or_error {
                entry.attempts = entry.attempts.saturating_add(1);
                retry_delay(config.interval_secs, entry.attempts)
            } else if matches!(
                entry.state,
                Some(NeighbourState::Delay | NeighbourState::Probe)
            ) {
                RETRY_INTERVAL
            } else {
                Duration::from_secs(config.interval_secs)
            };
            entry.next_due = now + delay;
        }
    }
}
fn retry_delay(interval: u64, attempts: u32) -> Duration {
    Duration::from_secs(
        interval
            .saturating_mul(1u64 << (attempts.saturating_sub(1).min(5)))
            .min(interval.max(60)),
    )
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Family {
    Gua,
    Ula,
}
/// Address families keepalive may maintain; link-local and everything else is None.
fn family_of(addr: &Ipv6Addr) -> Option<Family> {
    if is_gua_ipv6(addr) {
        Some(Family::Gua)
    } else if if_ipv6_in_private_subnet(addr) {
        Some(Family::Ula)
    } else {
        None
    }
}
struct Scope {
    ifindex: u32,
    prefixes: Vec<LanPrefix>,
    track_gua: bool,
    track_ula: bool,
}
impl Scope {
    fn tracks(&self, family: Family) -> bool {
        match family {
            Family::Gua => self.track_gua,
            Family::Ula => self.track_ula,
        }
    }
    fn permits(&self, ifindex: u32, addr: Ipv6Addr) -> bool {
        ifindex == self.ifindex
            && family_of(&addr).is_some_and(|family| self.tracks(family))
            && self
                .prefixes
                .iter()
                .any(|prefix| ipv6_in_prefix(addr, prefix))
    }
}
async fn scope(
    handle: &Handle,
    iface: &str,
    track_gua: bool,
    track_ula: bool,
) -> Result<Scope, String> {
    time::timeout(NETLINK_TIMEOUT, async {
        let mut links = handle.link().get().match_name(iface).execute();
        let link = links
            .try_next()
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("interface {iface} not available"))?;
        let ifindex = link.header.index;
        let messages: Vec<_> = handle
            .address()
            .get()
            .set_link_index_filter(ifindex)
            .execute()
            .try_collect()
            .await
            .map_err(|e| e.to_string())?;
        let mut prefixes = Vec::new();
        for message in messages {
            if is_addr_deprecated(&message) {
                continue;
            }
            for attr in message.attributes {
                if let AddressAttribute::Address(IpAddr::V6(addr)) = attr
                    && family_of(&addr).is_some_and(|family| match family {
                        Family::Gua => track_gua,
                        Family::Ula => track_ula,
                    })
                {
                    prefixes.push(LanPrefix {
                        addr,
                        prefix_len: message.header.prefix_len,
                    });
                }
            }
        }
        Ok(Scope {
            ifindex,
            prefixes,
            track_gua,
            track_ula,
        })
    })
    .await
    .map_err(|_| "interface snapshot timed out".to_owned())?
}
fn observation(message: &NeighbourMessage, scope: &Scope) -> Option<(Ipv6Addr, ObservedMac)> {
    if crate::should_skip_route_type(message.header.kind) {
        return None;
    }
    let addr = message.attributes.iter().find_map(|attr| match attr {
        NeighbourAttribute::Destination(NeighbourAddress::Inet6(addr)) => Some(*addr),
        _ => None,
    })?;
    if !scope.permits(message.header.ifindex, addr) {
        return None;
    }
    let mac = message
        .attributes
        .iter()
        .find_map(|attr| match attr {
            NeighbourAttribute::LinkLayerAddress(mac) => Some(ObservedMac::from_raw(mac)),
            _ => None,
        })
        .unwrap_or(ObservedMac::Empty);
    Some((addr, mac))
}

type Observation = (Ipv6Addr, ObservedMac, NeighbourState, Instant);

fn sort_observations(observations: &mut [Observation]) {
    observations.sort_by(|a, b| {
        (a.2 != NeighbourState::Reachable, a.0, a.1).cmp(&(
            b.2 != NeighbourState::Reachable,
            b.0,
            b.1,
        ))
    });
}

fn apply_snapshot(
    table: &mut Candidates,
    observations: Option<Vec<Observation>>,
    scope: &Scope,
    _now: Instant,
    config: &Config,
) {
    // Keep interface identity across connection retries, not just one session.
    if table.ifindex.is_some_and(|old| old != scope.ifindex) {
        table.entries.clear();
        table.tombstones.clear();
    }
    table.ifindex = Some(scope.ifindex);
    table.active = !scope.prefixes.is_empty();
    if !table.active {
        return;
    }
    table
        .entries
        .retain(|addr, _| scope.permits(scope.ifindex, *addr));
    table
        .tombstones
        .retain(|(addr, _), _| scope.permits(scope.ifindex, *addr));
    let Some(mut observations) = observations else {
        return;
    };
    for entry in table.entries.values_mut() {
        entry.state = None;
    }
    sort_observations(&mut observations);
    for (addr, mac, state, observed_at) in observations {
        table.observe(addr, mac, state, observed_at, config);
    }
}
pub(crate) async fn run(config: Config, observer: Observer, managed: Managed) {
    if config.interval_secs == 0 || config.retention_secs == 0 || config.per_host == 0 {
        return;
    }
    let mut failures = ProbeFailures::default();
    loop {
        if let Err(error) = connected(&config, &managed, &observer, &mut failures).await {
            warn!("keepalive: {error}; reconnecting in 5s");
        }
        managed.lock().active = false;
        time::sleep(RETRY_INTERVAL).await;
    }
}
struct ConnectionGuard(tokio::task::JoinHandle<()>);
impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Remaining work time before this tick must yield, or `None` when the
/// deadline has already passed.
fn remaining_tick_budget(deadline: Instant) -> Option<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    (!remaining.is_zero()).then_some(remaining)
}

/// Await `probe` under the remaining tick budget.
///
/// A timeout is converted into a probe error so the caller can report it and
/// back the target off.  When no budget remains the probe is not polled and
/// this returns `None`, leaving an unstarted target due for a later tick.
async fn probe_within_budget<F>(deadline: Instant, probe: F) -> Option<Result<bool, String>>
where
    F: Future<Output = Result<bool, String>>,
{
    let remaining = remaining_tick_budget(deadline)?;
    let result = match time::timeout(remaining, probe).await {
        Ok(result) => result,
        Err(_) => Err("keepalive probe exceeded tick work budget".to_owned()),
    };
    Some(result)
}

/// Select a pending recovery probe only while tick budget remains; without
/// budget the tombstone's pending hint is left for a later tick.
fn recovery_due_within_budget(
    candidates: &mut Candidates,
    deadline: Instant,
    now: Instant,
) -> Option<(Ipv6Addr, [u8; 6])> {
    if deadline.saturating_duration_since(now).is_zero() {
        return None;
    }
    candidates.recovery_due(now)
}

async fn connected(
    config: &Config,
    managed: &Managed,
    observer: &Observer,
    failures: &mut ProbeFailures,
) -> Result<(), String> {
    // Request-only connection: the shared observer owns multicast and dumps.
    let (connection, handle, _) = new_connection().map_err(|e| e.to_string())?;
    let mut connection = ConnectionGuard(tokio::spawn(connection));
    let mut events = observer.subscribe();
    let mut current_scope: Option<Scope> = None;
    let mut refresh = time::interval(CALIBRATION_INTERVAL);
    let mut tick = time::interval(Duration::from_secs(1));
    refresh.set_missed_tick_behavior(MissedTickBehavior::Skip);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = &mut connection.0 => return Err("netlink request connection ended".into()),
            _ = refresh.tick() => {
                let updated = scope(
                    &handle,
                    &config.iface,
                    config.track_gua,
                    config.track_ula,
                )
                .await?;
                let now = Instant::now();
                // Snapshot the observer before locking managed to keep a single lock order.
                let observations: Option<Vec<Observation>> = observer.map_snapshot(|entries| {
                    entries
                        .values()
                        .filter_map(|entry| {
                            observation(&entry.message, &updated).map(|(addr, mac)| {
                                (addr, mac, entry.message.header.state, entry.observed_at)
                            })
                        })
                        .collect()
                });
                let mut candidates = managed.lock();
                candidates.expire(now, config);
                apply_snapshot(&mut candidates, observations, &updated, now, config);
                current_scope = Some(updated);
            }
            event = events.next() => {
                let (event, observed_at, live_event, _) = event?;
                let Some(scope) = current_scope.as_ref() else { continue; };
                let mut candidates = managed.lock();
                match event {
                    NeighbourEvent::New(observed) => {
                        let message = &observed.message;
                        if let Some((addr, mac)) = observation(message, scope) {
                            candidates.observe(
                                addr,
                                mac,
                                message.header.state,
                                observed_at,
                                config,
                            );
                            if live_event {
                                candidates.recovery_hint(addr, mac, message.header.state);
                            }
                        }
                    }
                    NeighbourEvent::Del(observed) => {
                        if let Some((addr, mac)) = observation(&observed.message, scope) {
                            candidates.missing(addr, mac);
                        }
                    }
                }
            }
            _ = tick.tick() => {
                let now = Instant::now();
                // Bound all probe awaits started by this tick so a hung probe
                // cannot stall neighbour event handling.
                let tick_deadline = now + TICK_WORK_BUDGET;
                let due = {
                    let mut candidates = managed.lock();
                    candidates.expire(now, config);
                    candidates.due(now, config)
                };
                let Some(scope) = current_scope.as_ref() else { continue; };
                if scope.prefixes.is_empty() || !observer.ready() { continue; }
                for addr in due {
                    if remaining_tick_budget(tick_deadline).is_none() {
                        break;
                    }
                    if !scope.permits(scope.ifindex, addr) { continue; }
                    // Only a key lookup, no dump or whole-cache clone on scheduler ticks.
                    // Query the observer before locking managed to keep a single lock order.
                    let looked_up = match observer.lookup(scope.ifindex, IpAddr::V6(addr)) {
                        Err(()) => break,
                        Ok(entry) => entry,
                    };
                    let (mac, state) = {
                        let mut candidates = managed.lock();
                        match looked_up {
                            None => candidates.missing(addr, ObservedMac::Empty),
                            Some(entry) => {
                                if let Some((addr, mac)) = observation(&entry.message, scope) {
                                    candidates.observe(
                                        addr,
                                        mac,
                                        entry.message.header.state,
                                        entry.observed_at,
                                        config,
                                    );
                                } else {
                                    candidates.entries.remove(&addr);
                                }
                            }
                        }
                        let Some(entry) = candidates.entries.get(&addr) else { continue; };
                        (entry.mac, entry.state)
                    };
                    let Some(result) = probe_within_budget(
                        tick_deadline,
                        probe_known_neighbour(
                            &handle,
                            scope.ifindex,
                            IpAddr::V6(addr),
                            mac,
                            state,
                        ),
                    )
                    .await
                    else {
                        break;
                    };
                    failures.report(IpAddr::V6(addr), &result);
                    managed.lock().attempted(
                        addr,
                        Instant::now(),
                        config,
                        !matches!(&result, Ok(false)),
                    );
                }
                if !observer.ready() { continue; }
                let recovery = {
                    let mut candidates = managed.lock();
                    recovery_due_within_budget(&mut candidates, tick_deadline, Instant::now())
                };
                if let Some((addr, mac)) = recovery
                    && scope.permits(scope.ifindex, addr) {
                    // Recheck ownership/active NUD rather than replaying a stale recovery hint.
                    let state = match observer.lookup(scope.ifindex, IpAddr::V6(addr)) {
                        Err(()) => continue,
                        Ok(None) => None,
                        Ok(Some(entry)) => {
                            let Some((_, owner)) = observation(&entry.message, scope) else {
                                continue;
                            };
                            if !owner.is_empty() && !owner.matches(mac) { continue; }
                            Some(entry.message.header.state)
                        }
                    };
                    let Some(result) = probe_within_budget(
                        tick_deadline,
                        probe_known_neighbour(
                            &handle,
                            scope.ifindex,
                            IpAddr::V6(addr),
                            mac,
                            state,
                        ),
                    )
                    .await
                    else {
                        continue;
                    };
                    failures.report(IpAddr::V6(addr), &result);
                }
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn config() -> Config {
        Config {
            iface: "br-lan".into(),
            interval_secs: 30,
            per_host: 2,
            retention_secs: 1800,
            track_gua: true,
            track_ula: true,
        }
    }
    fn addr(n: u16) -> Ipv6Addr {
        Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, n)
    }
    const MAC: &str = "02:00:00:00:00:01";
    const MAC_BYTES: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];

    #[test]
    fn active_nud_cancels_retired_recovery_and_full_confirmed_set_stays_stable() {
        let mut table = Candidates::default();
        let mut config = config();
        let now = Instant::now();
        table.observe(addr(1), MAC, NeighbourState::Stale, now, &config);
        let later = now + Duration::from_secs(1800);
        table.expire(later, &config);
        table.recovery_hint(addr(1), MAC, NeighbourState::Stale);
        table.observe(addr(1), MAC, NeighbourState::Probe, later, &config);
        assert!(table.recovery_due(later).is_none());
        table.observe(addr(1), MAC, NeighbourState::Reachable, later, &config);
        config.per_host = 1;
        table.observe(addr(2), MAC, NeighbourState::Reachable, later, &config);
        assert!(table.entries.contains_key(&addr(1)));
        assert!(!table.entries.contains_key(&addr(2)));
    }

    #[test]
    fn returned_stale_phone_gets_bounded_recovery_without_false_confirmation() {
        let mut table = Candidates::default();
        let config = config();
        let now = Instant::now();
        table.observe(addr(1), MAC, NeighbourState::Stale, now, &config);
        let expired = now + Duration::from_secs(1800);
        table.expire(expired, &config);
        table.observe(addr(1), MAC, NeighbourState::Stale, expired, &config);
        assert!(table.recovery_due(expired).is_none()); // dump alone cannot revive
        table.recovery_hint(addr(1), MAC, NeighbourState::Probe);
        assert!(table.recovery_due(expired).is_none()); // own request isn't evidence
        table.recovery_hint(addr(1), MAC, NeighbourState::Stale);
        assert_eq!(table.recovery_due(expired), Some((addr(1), MAC_BYTES)));
        table.recovery_hint(addr(1), MAC, NeighbourState::Stale);
        assert!(
            table
                .recovery_due(expired + Duration::from_secs(1))
                .is_none()
        );
        assert!(table.entries.is_empty()); // no confirmation, no renewed retention
        table.observe(addr(1), MAC, NeighbourState::Reachable, expired, &config);
        assert_eq!(table.entries[&addr(1)].last_confirmed, Some(expired));
        assert!(
            table
                .recovery_due(expired + Duration::from_secs(60))
                .is_none()
        );
    }

    #[test]
    fn administrative_and_changed_failed_owner_are_not_overwritten() {
        let mut table = Candidates::default();
        let config = config();
        let now = Instant::now();
        table.observe(addr(1), MAC, NeighbourState::Reachable, now, &config);
        table.observe(
            addr(1),
            "02:00:00:00:00:02",
            NeighbourState::Permanent,
            now,
            &config,
        );
        assert!(table.entries.is_empty());
        table.observe(addr(1), MAC, NeighbourState::Reachable, now, &config);
        table.observe(
            addr(1),
            "02:00:00:00:00:02",
            NeighbourState::Failed,
            now,
            &config,
        );
        assert!(table.entries.is_empty());
    }
    #[test]
    fn missing_mac_cannot_suppress_recovery_as_healthy() {
        let mut table = Candidates::default();
        let config = config();
        let now = Instant::now();
        table.observe(addr(1), MAC, NeighbourState::Stale, now, &config);
        table.observe(addr(1), "", NeighbourState::Reachable, now, &config);
        assert_eq!(table.entries[&addr(1)].state, None);
        assert_eq!(table.entries[&addr(1)].last_confirmed, None);
    }
    #[test]
    fn only_admitted_candidates_in_the_current_scope_own_probes() {
        let managed = Managed::default();
        let now = Instant::now();
        let mut cfg = config();
        cfg.per_host = 1;
        let mut scope = Scope {
            ifindex: 7,
            prefixes: vec![LanPrefix {
                addr: addr(1),
                prefix_len: 64,
            }],
            track_gua: true,
            track_ula: false,
        };
        {
            let mut table = managed.lock();
            apply_snapshot(&mut table, None, &scope, now, &cfg);
            table.observe(addr(1), MAC, NeighbourState::Reachable, now, &cfg);
            table.observe(addr(2), MAC, NeighbourState::Reachable, now, &cfg);
        }
        assert!(managed.handles(7, addr(1), MAC_BYTES));
        assert!(!managed.handles(7, addr(2), MAC_BYTES));
        assert!(!managed.handles(8, addr(1), MAC_BYTES));
        scope.prefixes[0].addr = "2001:db8:abcd::1".parse().unwrap();
        apply_snapshot(&mut managed.lock(), None, &scope, now, &cfg);
        assert!(!managed.handles(7, addr(1), MAC_BYTES));
    }
    #[test]
    fn empty_prefix_pauses_and_interface_replacement_discards_old_scope() {
        let mut table = Candidates::default();
        let config = config();
        let now = Instant::now();
        table.ifindex = Some(7);
        table.observe(addr(1), MAC, NeighbourState::Reachable, now, &config);
        apply_snapshot(
            &mut table,
            Some(vec![]),
            &Scope {
                ifindex: 7,
                prefixes: vec![],
                track_gua: true,
                track_ula: true,
            },
            now,
            &config,
        );
        assert_eq!(table.entries.len(), 1);
        apply_snapshot(
            &mut table,
            None,
            &Scope {
                ifindex: 8,
                prefixes: vec![],
                track_gua: true,
                track_ula: true,
            },
            now,
            &config,
        );
        assert!(table.entries.is_empty());
    }
    #[test]
    fn confirmed_new_address_can_replace_unconfirmed_candidate_without_churn() {
        let mut table = Candidates::default();
        let mut config = config();
        let now = Instant::now();
        config.per_host = 1;
        table.observe(addr(1), MAC, NeighbourState::Stale, now, &config);
        table.observe(addr(2), MAC, NeighbourState::Reachable, now, &config);
        assert!(table.entries.contains_key(&addr(2)));
        table.observe(addr(1), MAC, NeighbourState::Stale, now, &config);
        assert_eq!(table.entries.len(), 1);
        assert!(table.entries.contains_key(&addr(2)));
    }
    #[test]
    fn cli_parameters_preserve_safe_keepalive_defaults() {
        use clap::Parser;
        let args = crate::Cli::try_parse_from(["ipv6-neigh", "--keepalive-gua"]).unwrap();
        assert_eq!(args.keepalive_per_host, 8);
        assert_eq!(args.keepalive_retention, 1800);
        assert_eq!(args.keepalive_interval, 30);
        // ULA maintenance is opt-in: enabling GUA keepalive must not change it.
        assert!(!args.keepalive_ula);
        assert!(
            crate::Cli::try_parse_from(["ipv6-neigh", "--keepalive-gua", "--keepalive-ula"])
                .unwrap()
                .keepalive_ula
        );
        assert!(crate::Cli::try_parse_from(["ipv6-neigh", "--keepalive-retention", "0"]).is_err());
        assert!(
            crate::Cli::try_parse_from([
                "ipv6-neigh",
                "--keepalive-interval",
                "18446744073709551615"
            ])
            .is_err()
        );
    }

    #[test]
    fn retired_keepalive_flag_names_are_rejected() {
        use clap::Parser;
        // The tuning flags were renamed when they started governing both
        // families.  No aliases: a stale args file must fail loudly rather
        // than silently start with the wrong cadence.
        for flag in [
            "--keepalive-gua-interval",
            "--keepalive-gua-per-host",
            "--keepalive-gua-retention",
        ] {
            assert!(
                crate::Cli::try_parse_from(["ipv6-neigh", flag, "30"]).is_err(),
                "{flag} must no longer be accepted"
            );
        }
    }

    #[test]
    fn repeated_snapshots_do_not_rotate_candidates_or_reset_confirmation() {
        let mut table = Candidates::default();
        let mut config = config();
        config.per_host = 1;
        let now = Instant::now();
        table.observe(addr(1), MAC, NeighbourState::Reachable, now, &config);
        for n in 1..5 {
            let later = now + Duration::from_secs(n * 10);
            table.observe(addr(2), MAC, NeighbourState::Stale, later, &config);
            table.observe(addr(1), MAC, NeighbourState::Stale, later, &config);
        }
        assert_eq!(table.entries.len(), 1);
        assert_eq!(table.entries[&addr(1)].last_confirmed, Some(now));
    }
    #[test]
    fn multiple_addresses_are_retained_without_a_hostname() {
        let mut table = Candidates::default();
        let config = config();
        let now = Instant::now();
        table.observe(addr(1), MAC, NeighbourState::Stale, now, &config);
        table.observe(addr(2), MAC, NeighbourState::Reachable, now, &config);
        assert_eq!(table.entries.len(), 2);
        assert_eq!(table.due(now + Duration::from_secs(31), &config).len(), 1);
    }
    #[test]
    fn failed_and_deleted_addresses_keep_mapping_until_retention() {
        let mut table = Candidates::default();
        let config = config();
        let now = Instant::now();
        table.observe(addr(1), MAC, NeighbourState::Reachable, now, &config);
        table.observe(
            addr(1),
            "",
            NeighbourState::Failed,
            now + Duration::from_secs(20),
            &config,
        );
        table.missing(addr(1), "");
        assert_eq!(table.entries[&addr(1)].mac, MAC_BYTES);
        assert_eq!(table.entries[&addr(1)].state, None);
        table.expire(now + Duration::from_secs(1799), &config);
        assert_eq!(table.entries.len(), 1);
        table.expire(now + Duration::from_secs(1800), &config);
        assert!(table.entries.is_empty());
    }
    #[test]
    fn own_probe_notifications_do_not_extend_lifetime_or_clear_backoff() {
        let mut table = Candidates::default();
        let config = config();
        let now = Instant::now();
        table.observe(addr(1), MAC, NeighbourState::Stale, now, &config);
        table.attempted(addr(1), now, &config, true);
        let due = table.entries[&addr(1)].next_due;
        table.observe(
            addr(1),
            MAC,
            NeighbourState::Probe,
            now + Duration::from_secs(2),
            &config,
        );
        assert_eq!(table.entries[&addr(1)].last_confirmed, None);
        assert_eq!(table.entries[&addr(1)].next_due, due);
        assert_eq!(table.entries[&addr(1)].attempts, 1);
        let expired = now + Duration::from_secs(1800);
        table.expire(expired, &config);
        table.observe(addr(1), MAC, NeighbourState::Stale, expired, &config);
        assert!(table.entries.is_empty());
        table.observe(addr(1), MAC, NeighbourState::Reachable, expired, &config);
        assert_eq!(table.entries.len(), 1);
    }
    #[test]
    fn learned_new_owner_replaces_old_mac_and_invalid_macs_are_rejected() {
        let mut table = Candidates::default();
        let config = config();
        let now = Instant::now();
        table.observe(addr(1), MAC, NeighbourState::Stale, now, &config);
        let new_mac = "02:00:00:00:00:02";
        table.observe(addr(1), new_mac, NeighbourState::Reachable, now, &config);
        assert_eq!(
            table.entries[&addr(1)].mac,
            [0x02, 0x00, 0x00, 0x00, 0x00, 0x02]
        );
        for mac in ["", "00:00:00:00:00:00", "01:00:00:00:00:01", "bad"] {
            table.observe(addr(2), mac, NeighbourState::Reachable, now, &config);
        }
        assert_eq!(table.entries.len(), 1);
    }
    #[test]
    fn probes_back_off_but_default_recovery_wait_is_bounded() {
        assert_eq!(retry_delay(30, 1), Duration::from_secs(30));
        assert_eq!(retry_delay(30, 2), Duration::from_secs(60));
        assert_eq!(retry_delay(30, 99), Duration::from_secs(60));
    }
    #[test]
    fn expire_moves_entry_mac_into_retired_tombstone() {
        let mut table = Candidates::default();
        let config = config();
        let now = Instant::now();
        table.observe(addr(1), MAC, NeighbourState::Stale, now, &config);
        let expired = now + Duration::from_secs(config.retention_secs);
        table.expire(expired, &config);
        assert!(table.entries.is_empty());
        let retired = table
            .tombstones
            .get(&(addr(1), MAC_BYTES))
            .expect("expired candidate is tombstoned under its MAC");
        assert_eq!(
            retired.until,
            expired + Duration::from_secs(config.retention_secs)
        );
        assert_eq!(retired.next_retry, expired);
        assert!(!retired.pending);
    }
    #[test]
    fn recovery_due_orders_by_retry_then_key() {
        let mut table = Candidates::default();
        let config = config();
        let now = Instant::now();
        let mac_a = "02:00:00:00:00:01";
        let mac_b = "02:00:00:00:00:02";
        let mac_a_bytes = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];
        let mac_b_bytes = [0x02, 0x00, 0x00, 0x00, 0x00, 0x02];
        table.observe(addr(2), mac_b, NeighbourState::Stale, now, &config);
        table.observe(addr(1), mac_a, NeighbourState::Stale, now, &config);
        let expired = now + Duration::from_secs(config.retention_secs);
        table.expire(expired, &config);
        table.recovery_hint(addr(2), mac_b, NeighbourState::Stale);
        table.recovery_hint(addr(1), mac_a, NeighbourState::Stale);
        let query_at = expired + Duration::from_secs(1);
        // Same next_retry: the lexicographically smaller (address, mac) wins.
        assert_eq!(table.recovery_due(query_at), Some((addr(1), mac_a_bytes)));
        assert!(!table.tombstones[&(addr(1), mac_a_bytes)].pending);
        assert!(table.tombstones[&(addr(2), mac_b_bytes)].pending);
        // The winner was rescheduled; the remaining pending tombstone is next.
        assert_eq!(table.recovery_due(query_at), Some((addr(2), mac_b_bytes)));
        // An earlier next_retry wins even when its key sorts later.
        table.recovery_hint(addr(1), mac_a, NeighbourState::Stale);
        table.recovery_hint(addr(2), mac_b, NeighbourState::Stale);
        table
            .tombstones
            .get_mut(&(addr(1), mac_a_bytes))
            .expect("addr(1) tombstone exists")
            .next_retry = query_at + Duration::from_secs(5);
        table
            .tombstones
            .get_mut(&(addr(2), mac_b_bytes))
            .expect("addr(2) tombstone exists")
            .next_retry = query_at;
        assert_eq!(
            table.recovery_due(query_at + Duration::from_secs(10)),
            Some((addr(2), mac_b_bytes))
        );
    }
    #[test]
    fn sort_observations_orders_reachable_first_then_address_and_mac() {
        let now = Instant::now();
        let mut observations: Vec<Observation> = vec![
            (
                addr(2),
                ObservedMac::from("02:00:00:00:00:02"),
                NeighbourState::Reachable,
                now,
            ),
            (
                addr(2),
                ObservedMac::from("02:00:00:00:00:01"),
                NeighbourState::Reachable,
                now,
            ),
            (
                addr(1),
                ObservedMac::from("02:00:00:00:00:09"),
                NeighbourState::Stale,
                now,
            ),
            (
                addr(1),
                ObservedMac::from("02:00:00:00:00:01"),
                NeighbourState::Reachable,
                now,
            ),
        ];
        sort_observations(&mut observations);
        let order: Vec<_> = observations
            .iter()
            .map(|(addr, mac, state, _)| (*addr, *mac, *state))
            .collect();
        assert_eq!(
            order,
            vec![
                (
                    addr(1),
                    ObservedMac::from("02:00:00:00:00:01"),
                    NeighbourState::Reachable
                ),
                (
                    addr(2),
                    ObservedMac::from("02:00:00:00:00:01"),
                    NeighbourState::Reachable
                ),
                (
                    addr(2),
                    ObservedMac::from("02:00:00:00:00:02"),
                    NeighbourState::Reachable
                ),
                (
                    addr(1),
                    ObservedMac::from("02:00:00:00:00:09"),
                    NeighbourState::Stale
                ),
            ]
        );
    }
    #[test]
    fn ula_is_admitted_only_inside_an_active_prefix_and_when_enabled() {
        let ula_prefix = || LanPrefix {
            addr: "fd12:3456:789a::1".parse().unwrap(),
            prefix_len: 64,
        };
        let inside: Ipv6Addr = "fd12:3456:789a::5".parse().unwrap();
        let outside: Ipv6Addr = "fd12:3456:789b::5".parse().unwrap();
        let enabled = Scope {
            ifindex: 7,
            prefixes: vec![ula_prefix()],
            track_gua: true,
            track_ula: true,
        };
        assert!(enabled.permits(7, inside));
        assert!(!enabled.permits(8, inside));
        assert!(!enabled.permits(7, outside));
        // Link-local, multicast and loopback are never maintainable families.
        for other in ["fe80::1", "ff02::1", "::1"] {
            assert!(!enabled.permits(7, other.parse().unwrap()));
        }
        let disabled = Scope {
            ifindex: 7,
            prefixes: vec![ula_prefix()],
            track_gua: true,
            track_ula: false,
        };
        assert!(!disabled.permits(7, inside));
        // The families switch independently: ULA-only must ignore GUA.
        let ula_only = Scope {
            ifindex: 7,
            prefixes: vec![ula_prefix()],
            track_gua: false,
            track_ula: true,
        };
        assert!(ula_only.permits(7, inside));
        assert!(!ula_only.permits(7, addr(2)));
    }
    #[test]
    fn ula_quota_is_separate_from_gua_quota() {
        let mut table = Candidates::default();
        let mut config = config();
        config.per_host = 1;
        let now = Instant::now();
        let ula: Ipv6Addr = "fd12:3456:789a::5".parse().unwrap();
        table.observe(addr(1), MAC, NeighbourState::Reachable, now, &config);
        // A full GUA set must not reject a ULA candidate for the same MAC.
        table.observe(ula, MAC, NeighbourState::Reachable, now, &config);
        assert!(table.entries.contains_key(&addr(1)));
        assert!(table.entries.contains_key(&ula));
        // The quota still applies within the family.
        table.observe(
            "fd12:3456:789a::6".parse().unwrap(),
            MAC,
            NeighbourState::Reachable,
            now,
            &config,
        );
        assert_eq!(table.entries.len(), 2);
    }
    #[test]
    fn unmaintainable_addresses_never_enter_candidates() {
        // observe() is reachable directly, so it must not rely on Scope::permits
        // to reject families keepalive cannot maintain.
        let mut table = Candidates::default();
        let config = config();
        let now = Instant::now();
        for ip in ["fe80::1", "ff02::1", "::1", "fec0::1"] {
            let addr: Ipv6Addr = ip.parse().unwrap();
            assert_eq!(family_of(&addr), None, "{ip}");
            table.observe(addr, MAC, NeighbourState::Reachable, now, &config);
            assert!(!table.entries.contains_key(&addr), "{ip}");
            assert!(table.tombstones.is_empty(), "{ip}");
        }
        // The guard must not disturb legitimate admission for either family.
        let ula: Ipv6Addr = "fd12:3456:789a::5".parse().unwrap();
        table.observe(addr(1), MAC, NeighbourState::Reachable, now, &config);
        table.observe(ula, MAC, NeighbourState::Reachable, now, &config);
        assert_eq!(table.entries.len(), 2);
    }
    #[test]
    fn ula_candidates_are_owned_by_keepalive_only_inside_scope() {
        let managed = Managed::default();
        let now = Instant::now();
        let ula: Ipv6Addr = "fd12:3456:789a::5".parse().unwrap();
        let scope = Scope {
            ifindex: 7,
            prefixes: vec![LanPrefix {
                addr: "fd12:3456:789a::1".parse().unwrap(),
                prefix_len: 64,
            }],
            track_gua: true,
            track_ula: true,
        };
        {
            let mut table = managed.lock();
            apply_snapshot(&mut table, None, &scope, now, &config());
            table.observe(ula, MAC, NeighbourState::Reachable, now, &config());
        }
        // The DNS scheduler must stand down for an address keepalive owns.
        assert!(managed.handles(7, ula, MAC_BYTES));
        assert!(!managed.handles(8, ula, MAC_BYTES));
        let disabled = Scope {
            track_ula: false,
            ..scope
        };
        assert!(!disabled.permits(7, ula));
        apply_snapshot(&mut managed.lock(), None, &disabled, now, &config());
        assert!(!managed.handles(7, ula, MAC_BYTES));
    }
    #[test]
    fn ula_candidates_retire_and_recover_like_gua() {
        let mut table = Candidates::default();
        let config = config();
        let now = Instant::now();
        let ula: Ipv6Addr = "fd12:3456:789a::5".parse().unwrap();
        table.observe(ula, MAC, NeighbourState::Stale, now, &config);
        let expired = now + Duration::from_secs(1800);
        table.expire(expired, &config);
        assert!(table.entries.is_empty());
        table.observe(ula, MAC, NeighbourState::Stale, expired, &config);
        assert!(table.entries.is_empty()); // a dump alone cannot revive it
        table.recovery_hint(ula, MAC, NeighbourState::Stale);
        assert_eq!(table.recovery_due(expired), Some((ula, MAC_BYTES)));
        table.observe(ula, MAC, NeighbourState::Reachable, expired, &config);
        assert_eq!(table.entries[&ula].last_confirmed, Some(expired));
    }
    #[test]
    fn scope_excludes_other_interfaces_and_non_gua() {
        let scope = Scope {
            ifindex: 7,
            prefixes: vec![LanPrefix {
                addr: addr(1),
                prefix_len: 64,
            }],
            track_gua: true,
            track_ula: false,
        };
        assert!(scope.permits(7, addr(2)));
        assert!(!scope.permits(8, addr(2)));
        assert!(!scope.permits(7, "fd00::1".parse().unwrap()));
        assert!(
            !Scope {
                ifindex: 7,
                prefixes: vec![],
                track_gua: true,
                track_ula: false
            }
            .permits(7, addr(2))
        );
    }

    #[test]
    fn status_snapshot_reports_candidates_and_tombstones() {
        let managed = Managed::default();
        let config = config();
        let now = Instant::now();
        {
            let mut table = managed.lock();
            table.ifindex = Some(7);
            table.active = true;
            table.observe(
                addr(1),
                MAC,
                NeighbourState::Reachable,
                now - Duration::from_secs(10),
                &config,
            );
            table.attempted(addr(1), now, &config, true);
            table.observe(addr(2), MAC, NeighbourState::Probe, now, &config);
            table.tombstones.insert(
                (addr(3), MAC_BYTES),
                Retired {
                    until: now + Duration::from_secs(60),
                    next_retry: now,
                    pending: false,
                },
            );
        }
        let snapshot = managed.snapshot();
        assert!(snapshot.active);
        assert_eq!(snapshot.ifindex, Some(7));
        assert_eq!(snapshot.candidates.len(), 2);
        assert_eq!(snapshot.tombstones_count, 1);
        let confirmed = snapshot
            .candidates
            .iter()
            .find(|candidate| candidate.ip == addr(1))
            .expect("confirmed candidate is present");
        assert_eq!(confirmed.mac, MAC_BYTES);
        assert_eq!(confirmed.state, Some(NeighbourState::Reachable));
        assert_eq!(confirmed.attempts, 1);
        assert!(
            confirmed
                .last_confirmed_ago_secs
                .is_some_and(|secs| secs >= 10)
        );
        let probing = snapshot
            .candidates
            .iter()
            .find(|candidate| candidate.ip == addr(2))
            .expect("probing candidate is present");
        assert_eq!(probing.state, Some(NeighbourState::Probe));
        assert_eq!(probing.attempts, 0);
        assert_eq!(probing.last_confirmed_ago_secs, None);
    }

    #[tokio::test]
    async fn tick_budget_bounds_probe_work_and_leaves_unstarted_entries_due() {
        use std::cell::Cell;

        let mut config = config();
        config.interval_secs = 1;
        let mut table = Candidates::default();
        let start = Instant::now();
        table.observe(addr(1), MAC, NeighbourState::Reachable, start, &config);
        table.observe(addr(2), MAC, NeighbourState::Reachable, start, &config);
        for entry in table.entries.values_mut() {
            entry.next_due = start;
        }
        let due = table.due(start, &config);
        assert_eq!(due, vec![addr(1), addr(2)]);

        let probe_starts = Cell::new(0usize);
        let mut results = Vec::new();
        let budget_started = Instant::now();
        let deadline = budget_started + Duration::from_millis(100);
        for addr in due {
            let Some(result) = probe_within_budget(deadline, async {
                probe_starts.set(probe_starts.get() + 1);
                std::future::pending::<Result<bool, String>>().await
            })
            .await
            else {
                break;
            };
            table.attempted(addr, Instant::now(), &config, !matches!(&result, Ok(false)));
            results.push((addr, result));
        }
        assert!(
            budget_started.elapsed() < Duration::from_secs(2),
            "tick work exceeded its budget"
        );
        assert_eq!(probe_starts.get(), 1);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0, addr(1));
        assert!(results[0].1.is_err());
        let now = Instant::now();
        assert_eq!(table.entries[&addr(1)].attempts, 1);
        assert!(table.entries[&addr(1)].next_due > now);
        assert_eq!(table.entries[&addr(2)].attempts, 0);
        assert!(table.entries[&addr(2)].next_due <= now);
    }

    #[tokio::test]
    async fn exhausted_tick_budget_does_not_start_or_record_a_probe() {
        let deadline = Instant::now() - Duration::from_millis(1);
        let result =
            probe_within_budget(deadline, std::future::ready(Ok::<bool, String>(true))).await;
        assert!(result.is_none());
    }

    #[test]
    fn exhausted_tick_budget_keeps_pending_recovery_hint() {
        let mut table = Candidates::default();
        let config = config();
        let now = Instant::now();
        table.observe(addr(1), MAC, NeighbourState::Stale, now, &config);
        let expired = now + Duration::from_secs(1800);
        table.expire(expired, &config);
        table.recovery_hint(addr(1), MAC, NeighbourState::Stale);
        let key = (addr(1), MAC_BYTES);
        assert!(
            table
                .tombstones
                .get(&key)
                .is_some_and(|retired| retired.pending)
        );
        assert!(
            recovery_due_within_budget(&mut table, expired - Duration::from_millis(1), expired,)
                .is_none()
        );
        assert!(
            table
                .tombstones
                .get(&key)
                .is_some_and(|retired| retired.pending)
        );
        let available = expired + Duration::from_secs(1);
        assert_eq!(
            recovery_due_within_budget(&mut table, available, expired),
            Some((addr(1), MAC_BYTES))
        );
        assert!(!table.tombstones[&key].pending);
        assert!(recovery_due_within_budget(&mut table, available, expired).is_none());
    }
}
