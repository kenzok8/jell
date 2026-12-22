//! One event-driven neighbour view shared by DNS and keepalive.
//! Only this module performs full neighbour dumps.
use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use log::{debug, warn};
use netlink_packet_core::{
    NLM_F_DUMP, NLM_F_DUMP_INTR, NLM_F_REQUEST, NetlinkMessage, NetlinkPayload,
};
use netlink_packet_route::RouteNetlinkMessage;
use netlink_packet_route::neighbour::{
    NeighbourAddress, NeighbourAttribute, NeighbourMessage, NeighbourState,
};
use netlink_sys::{AsyncSocket, AsyncSocketExt, SocketAddr, TokioSocket};
use tokio::sync::broadcast;
use tokio::time::{self, MissedTickBehavior};

use crate::types::{RTNLGRP_NEIGH, nl_mgrp};

pub(crate) const CALIBRATION_INTERVAL: Duration = Duration::from_secs(30);
const MAX_AGE: Duration = Duration::from_secs(40);
const DUMP_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_NEIGHBOURS: usize = 16384;
const EVENT_CAPACITY: usize = 256;
type Key = (u32, IpAddr);

#[derive(Clone, Debug)]
pub(crate) struct Observed {
    pub message: NeighbourMessage,
    pub observed_at: Instant,
}
/// One neighbour change handed to a subscriber.
pub(crate) enum NeighbourEvent {
    /// The neighbour is present. The shared observation is handed out as-is,
    /// so no netlink message is copied per event.
    New(Arc<Observed>),
    /// The neighbour was removed. The last shared observation is handed out
    /// unchanged; consumers must apply deletion semantics (for example treat
    /// the state as FAILED) so cleanup also works when the deletion omitted
    /// the link-layer address.
    Del(Arc<Observed>),
}
#[derive(Clone, Debug)]
enum Change {
    Neighbour(Arc<Observed>),
    Resynced,
    Unavailable,
}
#[derive(Default)]
struct State {
    entries: HashMap<Key, Arc<Observed>>,
    last_dump: Option<Instant>,
    connected: bool,
}
impl State {
    #[must_use = "readiness result is discarded"]
    fn ready(&self, now: Instant) -> bool {
        self.connected
            && self
                .last_dump
                .is_some_and(|at| now.saturating_duration_since(at) <= MAX_AGE)
    }
}
#[derive(Clone)]
pub(crate) struct Observer {
    state: Arc<RwLock<State>>,
    changes: broadcast::Sender<Change>,
    #[cfg(test)]
    dump_requests: Arc<std::sync::atomic::AtomicUsize>,
}
pub(crate) struct Subscription {
    observer: Observer,
    receiver: broadcast::Receiver<Change>,
    pending: VecDeque<PendingEvent>,
    delivered: HashMap<Key, Arc<Observed>>,
}
struct PendingEvent {
    key: Key,
    observed: Arc<Observed>,
    event_at: Option<Instant>,
}

fn key(message: &NeighbourMessage) -> Option<Key> {
    let addr = message.attributes.iter().find_map(|attr| match attr {
        NeighbourAttribute::Destination(NeighbourAddress::Inet(ip)) => Some(IpAddr::V4(*ip)),
        NeighbourAttribute::Destination(NeighbourAddress::Inet6(ip)) => Some(IpAddr::V6(*ip)),
        _ => None,
    })?;
    Some((message.header.ifindex, addr))
}

impl Observer {
    #[must_use = "observer handle is discarded"]
    pub(crate) fn new() -> Self {
        let (changes, _) = broadcast::channel(EVENT_CAPACITY);
        Self {
            state: Arc::new(RwLock::new(State::default())),
            changes,
            #[cfg(test)]
            dump_requests: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }
    #[must_use = "subscription handle is discarded"]
    pub(crate) fn subscribe(&self) -> Subscription {
        let receiver = self.changes.subscribe();
        let mut sub = Subscription {
            observer: self.clone(),
            receiver,
            pending: VecDeque::new(),
            delivered: HashMap::new(),
        };
        sub.resync();
        sub
    }
    #[must_use = "readiness result is discarded"]
    pub(crate) fn ready(&self) -> bool {
        self.state
            .read()
            .is_ok_and(|state| state.ready(Instant::now()))
    }
    /// Run `f` against a complete snapshot under the read lock, or return `None`
    /// when the view is not synchronized.
    ///
    /// `f` executes synchronously while the observer read lock is held. It must
    /// not await, call back into this observer, or block for long, since that
    /// would deadlock the lock or stall neighbour updates.
    pub(crate) fn map_snapshot<R>(
        &self,
        f: impl FnOnce(&HashMap<Key, Arc<Observed>>) -> R,
    ) -> Option<R> {
        let state = self.state.read().ok()?;
        state.ready(Instant::now()).then(|| f(&state.entries))
    }
    /// Err means unknown, Ok(None) means absent in a complete usable view.
    ///
    /// # Errors
    ///
    /// Returns `Err(())` when the neighbour view is not currently usable.
    pub(crate) fn lookup(&self, ifindex: u32, addr: IpAddr) -> Result<Option<Arc<Observed>>, ()> {
        let state = self.state.read().map_err(|_| ())?;
        if !state.ready(Instant::now()) {
            return Err(());
        }
        Ok(state.entries.get(&(ifindex, addr)).cloned())
    }
    fn invalidate(&self) {
        {
            let mut state = match self.state.write() {
                Ok(state) => state,
                Err(poisoned) => poisoned.into_inner(),
            };
            state.connected = false;
        }
        let _ = self.changes.send(Change::Unavailable);
    }
    fn changed(
        &self,
        message: NeighbourMessage,
        deleted: bool,
        now: Instant,
    ) -> Result<(), String> {
        let Some(key) = key(&message) else {
            return Ok(());
        };
        let observed = Arc::new(Observed {
            message,
            observed_at: now,
        });
        {
            let mut state = self
                .state
                .write()
                .map_err(|_| "neighbour cache lock poisoned")?;
            if deleted {
                state.entries.remove(&key);
            } else {
                if state.entries.len() >= MAX_NEIGHBOURS && !state.entries.contains_key(&key) {
                    return Err("neighbour cache capacity exceeded".into());
                }
                state.entries.insert(key, Arc::clone(&observed));
            }
        }
        // Consumers re-read the current value rather than replaying historical state.
        let _ = self.changes.send(Change::Neighbour(observed));
        Ok(())
    }
    fn commit(&self, entries: HashMap<Key, Arc<Observed>>, now: Instant) -> Result<(), String> {
        if entries.len() > MAX_NEIGHBOURS {
            return Err("neighbour snapshot capacity exceeded".into());
        }
        {
            let mut state = self
                .state
                .write()
                .map_err(|_| "neighbour cache lock poisoned")?;
            state.entries = entries;
            state.last_dump = Some(now);
            state.connected = true;
        }
        let _ = self.changes.send(Change::Resynced);
        Ok(())
    }
    pub(crate) async fn run(self) {
        loop {
            self.invalidate();
            if let Err(error) = self.connected().await {
                warn!("neighbour observer: {error}; retrying in 5s");
            }
            self.invalidate();
            time::sleep(Duration::from_secs(5)).await;
        }
    }
    async fn connected(&self) -> Result<(), String> {
        // One receive stream preserves order across dump replies and notifications.
        // Separate channels lose that order and can replay old events over a dump.
        let mut socket =
            TokioSocket::new(netlink_sys::protocols::NETLINK_ROUTE).map_err(|e| e.to_string())?;
        socket
            .socket_mut()
            .bind(&SocketAddr::new(0, nl_mgrp(RTNLGRP_NEIGH)))
            .map_err(|e| e.to_string())?;
        let mut calibration = time::interval(CALIBRATION_INTERVAL);
        calibration.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut sequence = 0u32;
        loop {
            tokio::select! {
                _ = calibration.tick() => {
                    sequence = sequence.wrapping_add(1).max(1);
                    // Keep the last committed view usable until this dump commits. Routine
                    // calibration must not publish Change::Unavailable; dump and commit
                    // failures return from `connected()`, and `run()` still invalidates them.
                    let view = time::timeout(DUMP_TIMEOUT, self.dump(&socket, sequence))
                        .await.map_err(|_| "neighbour dump timed out")??;
                    debug!("neighbour observer: calibrated {} entries", view.entries.len());
                    let live: Vec<_> = view.live.iter().filter_map(|(key, at)| {
                        view.entries.get(key).filter(|entry| entry.observed_at == *at).cloned()
                    }).collect();
                    self.commit(view.entries, Instant::now())?;
                    // Preserve genuine STALE hints without exposing a partial dump.
                    for entry in live {
                        let _ = self.changes.send(Change::Neighbour(entry));
                    }
                }
                packet = socket.recv_from_full() => {
                    let (bytes, source) = packet.map_err(|e| e.to_string())?;
                    if source.port_number() != 0 { continue; }
                    for message in decode_datagram(&bytes)? {
                        if let Some((message, deleted)) = neighbour_event(message)? {
                            self.changed(message, deleted, Instant::now())?;
                        }
                    }
                }
            }
        }
    }
    async fn dump(&self, socket: &TokioSocket, sequence: u32) -> Result<DumpView, String> {
        #[cfg(test)]
        self.dump_requests
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut request = NetlinkMessage::from(RouteNetlinkMessage::GetNeighbour(
            NeighbourMessage::default(),
        ));
        request.header.flags = NLM_F_REQUEST | NLM_F_DUMP;
        request.header.sequence_number = sequence;
        request.finalize();
        let mut bytes = vec![0; request.buffer_len()];
        request.serialize(&mut bytes);
        let sent = socket
            .send_to(&bytes, &SocketAddr::new(0, 0))
            .await
            .map_err(|e| e.to_string())?;
        if sent != bytes.len() {
            return Err("short neighbour dump request".into());
        }
        let mut view = DumpView::default();
        let mut remaining = MAX_NEIGHBOURS * 2;
        let mut done = false;
        loop {
            let (bytes, source) = socket.recv_from_full().await.map_err(|e| e.to_string())?;
            if source.port_number() != 0 {
                continue;
            }
            for message in decode_datagram(&bytes)? {
                consume_budget(&mut remaining)?;
                let reply =
                    source.multicast_groups() == 0 && message.header.sequence_number == sequence;
                if reply && done {
                    return Err("dump response after DONE".into());
                }
                done |= view.apply(message, reply, Instant::now())?;
            }
            if done {
                return Ok(view);
            }
        }
    }
}

// Socket receive order, not select! scheduling order. This fixes queued old
// notifications; it does not make the kernel's table traversal atomic.
#[derive(Default)]
struct DumpView {
    started: bool,
    entries: HashMap<Key, Arc<Observed>>,
    live: HashMap<Key, Instant>,
    stale_owners: HashMap<Key, [u8; 6]>,
}
impl DumpView {
    /// Fold one decoded message into the view and return whether the dump is complete.
    fn apply(
        &mut self,
        packet: NetlinkMessage<RouteNetlinkMessage>,
        reply: bool,
        now: Instant,
    ) -> Result<bool, String> {
        let (message, deleted) = if reply {
            match dump_item(packet)? {
                DumpItem::Neighbour(message) => {
                    self.started = true;
                    (message, false)
                }
                DumpItem::Done => return Ok(true),
                // A NOOP carries no row, so it neither starts nor ends the dump.
                DumpItem::Ignore => return Ok(false),
            }
        } else {
            let Some(event) = neighbour_event(packet)? else {
                return Ok(false);
            };
            event
        };
        let Some(key) = key(&message) else {
            return Ok(false);
        };
        // Keep a recovery hint only if the authoritative row still reports
        // STALE for the very same owner. A hint alone never creates a row.
        let stale_owner = (message.header.state == NeighbourState::Stale)
            .then(|| {
                message.attributes.iter().find_map(|attr| match attr {
                    NeighbourAttribute::LinkLayerAddress(bytes) => bytes.as_slice().try_into().ok(),
                    _ => None,
                })
            })
            .flatten();
        let corroborated =
            reply && stale_owner.is_some() && self.stale_owners.get(&key) == stale_owner.as_ref();
        if !reply
            && !deleted
            && let Some(mac) = stale_owner
        {
            self.stale_owners.insert(key, mac);
        } else if !corroborated {
            self.stale_owners.remove(&key);
        }
        if !self.started {
            return Ok(false);
        }
        if deleted {
            self.entries.remove(&key);
            self.live.remove(&key);
        } else {
            if self.entries.len() >= MAX_NEIGHBOURS && !self.entries.contains_key(&key) {
                return Err("neighbour dump capacity exceeded".into());
            }
            self.entries.insert(
                key,
                Arc::new(Observed {
                    message,
                    observed_at: now,
                }),
            );
            if reply && !corroborated {
                self.live.remove(&key);
            } else {
                self.live.insert(key, now);
            }
        }
        Ok(false)
    }
}
fn neighbour_event(
    packet: NetlinkMessage<RouteNetlinkMessage>,
) -> Result<Option<(NeighbourMessage, bool)>, String> {
    match packet.payload {
        NetlinkPayload::InnerMessage(RouteNetlinkMessage::NewNeighbour(message)) => {
            Ok(Some((message, false)))
        }
        NetlinkPayload::InnerMessage(RouteNetlinkMessage::DelNeighbour(message)) => {
            Ok(Some((message, true)))
        }
        NetlinkPayload::Overrun(_) | NetlinkPayload::Error(_) => {
            Err("netlink event loss/error".into())
        }
        _ => Ok(None),
    }
}
fn decode_datagram(bytes: &[u8]) -> Result<Vec<NetlinkMessage<RouteNetlinkMessage>>, String> {
    let mut messages = Vec::new();
    let mut offset: usize = 0;
    while offset < bytes.len() {
        let Some(rest) = bytes.get(offset..) else {
            return Err("invalid netlink message offset".into());
        };
        if rest.len() < 16 {
            return Err("truncated netlink header".into());
        }
        let len_bytes: [u8; 4] = rest
            .get(..4)
            .and_then(|header| header.try_into().ok())
            .ok_or("truncated netlink header length")?;
        let len = usize::try_from(u32::from_ne_bytes(len_bytes))
            .map_err(|_| "netlink message length does not fit in usize".to_owned())?;
        if len < 16 || len > rest.len() {
            return Err("invalid netlink message length".into());
        }
        let message = rest.get(..len).ok_or("invalid netlink message length")?;
        messages.push(NetlinkMessage::deserialize(message).map_err(|e| e.to_string())?);
        if len == rest.len() {
            break;
        }
        let aligned = (len + 3) & !3;
        if aligned > rest.len() {
            return Err("truncated netlink padding".into());
        }
        offset = offset
            .checked_add(aligned)
            .ok_or("netlink message offset overflow")?;
    }
    if messages.is_empty() {
        return Err("empty netlink datagram".into());
    }
    Ok(messages)
}

fn consume_budget(remaining: &mut usize) -> Result<(), String> {
    *remaining = remaining
        .checked_sub(1)
        .ok_or("neighbour dump message budget exceeded")?;
    Ok(())
}

/// One item decoded from a neighbour dump reply.
enum DumpItem {
    /// A neighbour row to fold into the dump view.
    Neighbour(NeighbourMessage),
    /// The dump completed successfully.
    Done,
    /// A no-op reply carrying no row or completion.
    Ignore,
}
fn dump_item(response: NetlinkMessage<RouteNetlinkMessage>) -> Result<DumpItem, String> {
    if response.header.flags & NLM_F_DUMP_INTR != 0 {
        return Err("neighbour dump interrupted".into());
    }
    match response.payload {
        NetlinkPayload::InnerMessage(RouteNetlinkMessage::NewNeighbour(message)) => {
            Ok(DumpItem::Neighbour(message))
        }
        NetlinkPayload::Done(done) if done.code == 0 => Ok(DumpItem::Done),
        NetlinkPayload::Noop => Ok(DumpItem::Ignore),
        NetlinkPayload::Done(done) => Err(format!("dump completion error {}", done.code)),
        NetlinkPayload::Error(error) => Err(format!("neighbour dump error: {error:?}")),
        NetlinkPayload::Overrun(_) => Err("neighbour dump overrun".into()),
        _ => Err("unexpected neighbour dump payload".into()),
    }
}

impl Subscription {
    fn resync(&mut self) {
        self.pending.clear();
        let pending = &mut self.pending;
        let delivered = &self.delivered;
        let _ = self.observer.map_snapshot(|entries| {
            pending.extend(
                delivered
                    .iter()
                    .filter(|(key, _)| !entries.contains_key(key))
                    .map(|(key, observed)| PendingEvent {
                        key: *key,
                        observed: Arc::clone(observed),
                        event_at: None,
                    }),
            );
            pending.extend(entries.iter().map(|(key, observed)| PendingEvent {
                key: *key,
                observed: Arc::clone(observed),
                event_at: None,
            }));
        });
    }
    /// Yield the next ordered neighbour event.
    ///
    /// # Errors
    ///
    /// Returns an error if the observer subscription is closed.
    pub(crate) async fn next(&mut self) -> Result<(NeighbourEvent, Instant, bool, bool), String> {
        loop {
            if let Some(event) = self.pending.pop_front() {
                match self.observer.lookup(event.key.0, event.key.1) {
                    Ok(Some(observed)) => {
                        let first_seen = self
                            .delivered
                            .insert(event.key, Arc::clone(&observed))
                            .is_none();
                        let observed_at = observed.observed_at;
                        let live = event.event_at == Some(observed_at);
                        return Ok((NeighbourEvent::New(observed), observed_at, live, first_seen));
                    }
                    Ok(None) => {
                        self.delivered.remove(&event.key);
                        let live = event.event_at.is_some();
                        return Ok((
                            NeighbourEvent::Del(event.observed),
                            Instant::now(),
                            live,
                            false,
                        ));
                    }
                    Err(()) => {
                        self.pending.clear();
                    }
                }
            }
            match self.receiver.recv().await {
                Ok(Change::Neighbour(observed)) => {
                    let Some(key) = key(&observed.message) else {
                        continue;
                    };
                    let event_at = Some(observed.observed_at);
                    self.pending.push_back(PendingEvent {
                        key,
                        observed,
                        event_at,
                    });
                }
                Ok(Change::Resynced) | Err(broadcast::error::RecvError::Lagged(_)) => self.resync(),
                Ok(Change::Unavailable) => self.pending.clear(),
                Err(broadcast::error::RecvError::Closed) => {
                    return Err("neighbour subscription closed".into());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(msg: NeighbourMessage, deleted: bool) -> NetlinkMessage<RouteNetlinkMessage> {
        NetlinkMessage::from(if deleted {
            RouteNetlinkMessage::DelNeighbour(msg)
        } else {
            RouteNetlinkMessage::NewNeighbour(msg)
        })
    }
    #[test]
    fn queued_old_events_cannot_override_dump_or_resurrect_absent_entries() {
        let now = Instant::now();
        for deleted in [false, true] {
            let mut view = DumpView::default();
            let old = message(1, NeighbourState::Failed);
            let absent = message(2, NeighbourState::Stale);
            view.apply(packet(old.clone(), deleted), false, now)
                .unwrap();
            view.apply(packet(absent.clone(), false), false, now)
                .unwrap();
            let mut current = message(1, NeighbourState::Reachable);
            current
                .attributes
                .retain(|a| !matches!(a, NeighbourAttribute::LinkLayerAddress(_)));
            current
                .attributes
                .push(NeighbourAttribute::LinkLayerAddress(vec![2, 0, 0, 0, 0, 9]));
            view.apply(packet(current.clone(), false), true, now)
                .unwrap();
            assert_eq!(view.entries[&key(&old).unwrap()].message, current);
            assert!(!view.entries.contains_key(&key(&absent).unwrap()));
            assert!(view.live.is_empty());
        }
    }
    #[test]
    fn queued_stale_hint_requires_matching_snapshot_owner_and_state() {
        let now = Instant::now();
        let stale = message(1, NeighbourState::Stale);
        for (state, owner, expected) in [
            (NeighbourState::Stale, 1, true),
            (NeighbourState::Stale, 2, false),
            (NeighbourState::Reachable, 1, false),
        ] {
            let mut view = DumpView::default();
            view.apply(packet(stale.clone(), false), false, now)
                .unwrap();
            let mut row = message(1, state);
            for attr in &mut row.attributes {
                if let NeighbourAttribute::LinkLayerAddress(mac) = attr {
                    mac[5] = owner;
                }
            }
            view.apply(packet(row, false), true, now).unwrap();
            assert_eq!(view.live.contains_key(&key(&stale).unwrap()), expected);
        }
    }
    #[test]
    fn events_after_dump_rows_preserve_deletion_owner_and_live_provenance() {
        let now = Instant::now();
        let a = message(1, NeighbourState::Stale);
        let b = message(2, NeighbourState::Stale);
        let mut view = DumpView::default();
        view.apply(packet(a.clone(), false), true, now).unwrap();
        view.apply(packet(b.clone(), false), true, now).unwrap();
        view.apply(packet(a.clone(), true), false, now).unwrap();
        let mut owner = message(2, NeighbourState::Reachable);
        owner
            .attributes
            .retain(|a| !matches!(a, NeighbourAttribute::LinkLayerAddress(_)));
        owner
            .attributes
            .push(NeighbourAttribute::LinkLayerAddress(vec![2, 0, 0, 0, 0, 9]));
        view.apply(packet(owner.clone(), false), false, now)
            .unwrap();
        assert!(!view.entries.contains_key(&key(&a).unwrap()));
        assert_eq!(view.entries[&key(&b).unwrap()].message, owner);
        assert_eq!(view.live.get(&key(&b).unwrap()), Some(&now));
        // A subsequently received dump row supersedes an earlier notification.
        view.apply(packet(b.clone(), false), true, now).unwrap();
        assert_eq!(view.entries[&key(&b).unwrap()].message, b);
        assert!(view.live.is_empty());
    }
    #[test]
    fn datagram_decoder_preserves_order_and_rejects_truncation() {
        let mut bytes = Vec::new();
        for state in [NeighbourState::Failed, NeighbourState::Reachable] {
            let mut msg = packet(message(1, state), false);
            msg.finalize();
            let mut buffer = vec![0; msg.buffer_len()];
            msg.serialize(&mut buffer);
            bytes.extend(buffer);
            bytes.resize((bytes.len() + 3) & !3, 0);
        }
        let messages = decode_datagram(&bytes).unwrap();
        assert_eq!(messages.len(), 2);
        let mut view = DumpView::default();
        for msg in messages {
            view.apply(msg, true, Instant::now()).unwrap();
        }
        assert_eq!(
            view.entries.values().next().unwrap().message.header.state,
            NeighbourState::Reachable
        );
        bytes.pop();
        assert!(decode_datagram(&bytes).is_err());
        assert!(decode_datagram(&[]).is_err());
        assert!(decode_datagram(&[0; 16]).is_err());
    }
    #[tokio::test]
    async fn initial_inactive_neighbours_are_discovered_once_across_replays() {
        for state in [
            NeighbourState::Stale,
            NeighbourState::Delay,
            NeighbourState::Probe,
        ] {
            let observer = Observer::new();
            let now = Instant::now();
            ready(&observer, message(1, state), now);
            let mut sub = observer.subscribe();
            let (_, _, _, first) = sub.next().await.unwrap();
            assert!(first && crate::needs_discovery_probe(state));
            ready(&observer, message(1, state), now);
            let (_, _, _, first) = sub.next().await.unwrap();
            assert!(!first);
            observer.changed(message(1, state), false, now).unwrap();
            let (_, _, _, first) = sub.next().await.unwrap();
            assert!(!first);
        }
    }

    #[tokio::test]
    async fn unavailable_pending_replay_does_not_synthesize_a_deletion() {
        let observer = Observer::new();
        let now = Instant::now();
        let a = message(1, NeighbourState::Reachable);
        let b = message(2, NeighbourState::Reachable);
        observer
            .commit(
                HashMap::from([
                    (
                        key(&a).unwrap(),
                        Arc::new(Observed {
                            message: a,
                            observed_at: now,
                        }),
                    ),
                    (
                        key(&b).unwrap(),
                        Arc::new(Observed {
                            message: b,
                            observed_at: now,
                        }),
                    ),
                ]),
                now,
            )
            .unwrap();
        let mut sub = observer.subscribe();
        let _ = sub.next().await.unwrap(); // one delivered, one still pending
        observer.invalidate();
        assert!(
            time::timeout(Duration::from_millis(2), sub.next())
                .await
                .is_err()
        );
        observer.commit(HashMap::new(), now).unwrap();
        let (event, _, _, _) = sub.next().await.unwrap();
        assert!(matches!(event, NeighbourEvent::Del(_)));
    }

    #[tokio::test]
    async fn present_and_deleted_events_share_the_cached_observation() {
        let observer = Observer::new();
        let now = Instant::now();
        ready(&observer, message(1, NeighbourState::Reachable), now);
        let mut sub = observer.subscribe();
        let (event, at, live, first) = sub.next().await.unwrap();
        let NeighbourEvent::New(observed) = event else {
            panic!("expected a present neighbour event");
        };
        let cached_key = key(&observed.message).expect("observation carries a destination");
        let cached = observer
            .lookup(cached_key.0, cached_key.1)
            .unwrap()
            .expect("observation is still cached");
        // The event must hand out the cached handle, not a copy of the message.
        assert!(Arc::ptr_eq(&observed, &cached));
        assert_eq!(at, now);
        assert!(!live && first);

        observer.commit(HashMap::new(), now).unwrap();
        let (event, _, _, _) = sub.next().await.unwrap();
        let NeighbourEvent::Del(removed) = event else {
            panic!("expected a removed neighbour event");
        };
        // Consumers apply deletion semantics; the observer itself does not clone
        // or rewrite the cached message.
        assert!(Arc::ptr_eq(&removed, &cached));
        assert_eq!(removed.message.header.state, NeighbourState::Reachable);
    }

    #[test]
    fn interrupted_or_failed_done_is_never_accepted_as_complete() {
        let mut response = NetlinkMessage::from(RouteNetlinkMessage::NewNeighbour(message(
            1,
            NeighbourState::Reachable,
        )));
        response.header.flags = NLM_F_DUMP_INTR;
        assert!(dump_item(response).is_err());
        assert!(dump_item(done_packet(-4)).is_err());
        assert!(matches!(dump_item(done_packet(0)).unwrap(), DumpItem::Done));
    }
    #[test]
    fn dump_item_distinguishes_noop_rows_done_and_errors() {
        assert!(matches!(
            dump_item(noop_packet()).unwrap(),
            DumpItem::Ignore
        ));
        let row = message(1, NeighbourState::Reachable);
        assert!(matches!(
            dump_item(packet(row.clone(), false)).unwrap(),
            DumpItem::Neighbour(_)
        ));
        assert!(matches!(dump_item(done_packet(0)).unwrap(), DumpItem::Done));
        assert!(dump_item(packet(row, true)).is_err());
        let error = NetlinkMessage::<RouteNetlinkMessage>::new(
            Default::default(),
            NetlinkPayload::Error(Default::default()),
        );
        assert!(dump_item(error).is_err());
        let overrun = NetlinkMessage::<RouteNetlinkMessage>::new(
            Default::default(),
            NetlinkPayload::Overrun(vec![0]),
        );
        assert!(dump_item(overrun).is_err());
    }
    #[test]
    fn noop_reply_is_ignored_without_starting_or_finishing_dump() {
        let now = Instant::now();
        let mut view = DumpView::default();
        assert!(!view.apply(noop_packet(), true, now).unwrap());
        assert!(!view.started);
        let queued = message(2, NeighbourState::Reachable);
        view.apply(packet(queued, false), false, now).unwrap();
        assert!(view.entries.is_empty());
        let row = message(1, NeighbourState::Reachable);
        assert!(!view.apply(packet(row.clone(), false), true, now).unwrap());
        assert!(view.started);
        assert!(view.apply(done_packet(0), true, now).unwrap());
        assert_eq!(view.entries[&key(&row).unwrap()].message, row);
    }
    #[tokio::test]
    async fn calibration_replay_is_not_a_new_stale_recovery_signal() {
        let observer = Observer::new();
        let now = Instant::now();
        ready(&observer, message(1, NeighbourState::Stale), now);
        let mut subscriber = observer.subscribe();
        let (_, at, live, _) = subscriber.next().await.unwrap();
        assert_eq!(at, now);
        assert!(!live);
        observer
            .changed(message(1, NeighbourState::Stale), false, now)
            .unwrap();
        let (_, _, live, _) = subscriber.next().await.unwrap();
        assert!(live);
    }
    #[tokio::test]
    #[ignore = "requires access to Linux route netlink; read-only, no neighbour mutation"]
    async fn live_observer_consumers_do_not_request_extra_dumps() {
        use std::sync::atomic::Ordering;
        let observer = Observer::new();
        let task = tokio::spawn(observer.clone().run());
        let result = time::timeout(Duration::from_secs(5), async {
            while !observer.ready() {
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        if result.is_ok() {
            let initial = observer.dump_requests.load(Ordering::Relaxed);
            assert_eq!(initial, 1);
            for _ in 0..60 {
                let _ = observer.lookup(999999, "::1".parse().unwrap());
                let mut subscriber = observer.subscribe();
                if observer
                    .map_snapshot(|entries| !entries.is_empty())
                    .unwrap_or(false)
                {
                    let _ = subscriber.next().await.unwrap();
                }
                tokio::task::yield_now().await;
            }
            assert_eq!(observer.dump_requests.load(Ordering::Relaxed), initial);
        }
        task.abort();
        let _ = task.await;
        assert!(
            result.is_ok(),
            "route netlink observer did not synchronize in this environment"
        );
    }

    fn done_packet(code: i32) -> NetlinkMessage<RouteNetlinkMessage> {
        let mut done = netlink_packet_core::DoneMessage::default();
        done.code = code;
        NetlinkMessage::new(Default::default(), NetlinkPayload::Done(done))
    }
    fn noop_packet() -> NetlinkMessage<RouteNetlinkMessage> {
        NetlinkMessage::new(Default::default(), NetlinkPayload::Noop)
    }
    fn message(n: u8, state: NeighbourState) -> NeighbourMessage {
        let mut msg = NeighbourMessage::default();
        msg.header.family = netlink_packet_route::AddressFamily::Inet6;
        msg.header.ifindex = 7;
        msg.header.state = state;
        msg.attributes
            .push(NeighbourAttribute::Destination(NeighbourAddress::Inet6(
                format!("2001:db8::{n}").parse().unwrap(),
            )));
        msg.attributes
            .push(NeighbourAttribute::LinkLayerAddress(vec![2, 0, 0, 0, 0, n]));
        msg
    }
    fn ready(observer: &Observer, msg: NeighbourMessage, now: Instant) {
        observer
            .commit(
                HashMap::from([(
                    key(&msg).unwrap(),
                    Arc::new(Observed {
                        message: msg,
                        observed_at: now,
                    }),
                )]),
                now,
            )
            .unwrap();
    }
    #[test]
    fn repeated_cache_reads_do_not_extend_confirmation() {
        let observer = Observer::new();
        let now = Instant::now();
        let msg = message(1, NeighbourState::Reachable);
        let k = key(&msg).unwrap();
        ready(&observer, msg, now);
        for _ in 0..100 {
            assert_eq!(observer.lookup(k.0, k.1).unwrap().unwrap().observed_at, now);
        }
    }
    #[test]
    fn invalidation_is_unknown_not_an_empty_snapshot() {
        let observer = Observer::new();
        let now = Instant::now();
        let msg = message(1, NeighbourState::Stale);
        let k = key(&msg).unwrap();
        ready(&observer, msg, now);
        observer.invalidate();
        assert!(observer.lookup(k.0, k.1).is_err());
        assert!(observer.map_snapshot(|_| ()).is_none());
        assert_eq!(observer.state.read().unwrap().entries.len(), 1);
    }
    // `connected()` needs a real NETLINK_ROUTE socket, so its calibration branch has no
    // unit-test seam. This pins the contract that branch relies on: a successful commit
    // keeps the view usable and publishes only Resynced, never Unavailable. Real failures
    // still reach `run()`, which invalidates as covered by the test above.
    #[test]
    fn successful_calibration_commit_keeps_view_usable_without_unavailable() {
        let observer = Observer::new();
        let now = Instant::now();
        let previous = message(1, NeighbourState::Reachable);
        let replacement = message(2, NeighbourState::Reachable);
        let previous_key = key(&previous).unwrap();
        let replacement_key = key(&replacement).unwrap();
        ready(&observer, previous, now);
        let mut changes = observer.changes.subscribe();
        assert!(
            observer
                .lookup(previous_key.0, previous_key.1)
                .unwrap()
                .is_some()
        );
        let entries = HashMap::from([(
            replacement_key,
            Arc::new(Observed {
                message: replacement.clone(),
                observed_at: now,
            }),
        )]);
        observer.commit(entries, now).unwrap();
        assert!(matches!(changes.try_recv(), Ok(Change::Resynced)));
        assert!(changes.try_recv().is_err());
        assert!(
            observer
                .lookup(previous_key.0, previous_key.1)
                .unwrap()
                .is_none()
        );
        let observed = observer
            .lookup(replacement_key.0, replacement_key.1)
            .unwrap()
            .unwrap();
        assert_eq!(observed.message, replacement);
        assert!(observer.map_snapshot(|_| ()).is_some());
    }
    #[test]
    fn stale_calibration_disables_missing_entry_restoration() {
        let state = State {
            connected: true,
            last_dump: Some(Instant::now() - Duration::from_secs(41)),
            ..State::default()
        };
        assert!(!state.ready(Instant::now()));
    }
    #[tokio::test]
    async fn queued_failed_event_cannot_override_new_reachable_owner() {
        let observer = Observer::new();
        let now = Instant::now();
        ready(&observer, message(1, NeighbourState::Stale), now);
        let mut subscriber = observer.subscribe();
        let _ = subscriber.next().await.unwrap();
        observer
            .changed(message(1, NeighbourState::Failed), true, now)
            .unwrap();
        observer
            .changed(message(1, NeighbourState::Reachable), false, now)
            .unwrap();
        let (latest, _, _, _) = subscriber.next().await.unwrap();
        assert!(matches!(
            latest,
            NeighbourEvent::New(observed)
                if observed.message.header.state == NeighbourState::Reachable
        ));
    }
    #[tokio::test]
    async fn lagged_subscriber_resyncs_memory_without_kernel_requests() {
        let observer = Observer::new();
        let now = Instant::now();
        ready(&observer, message(1, NeighbourState::Stale), now);
        let mut subscriber = observer.subscribe();
        let _ = subscriber.next().await.unwrap();
        for _ in 0..EVENT_CAPACITY + 1 {
            observer
                .changed(message(1, NeighbourState::Reachable), false, now)
                .unwrap();
        }
        let (latest, _, _, _) = subscriber.next().await.unwrap();
        assert!(matches!(
            latest,
            NeighbourEvent::New(observed)
                if observed.message.header.state == NeighbourState::Reachable
        ));
    }
    #[tokio::test]
    async fn calibration_deletion_is_delivered_even_without_dns_probe_timer() {
        let observer = Observer::new();
        let now = Instant::now();
        ready(&observer, message(1, NeighbourState::Reachable), now);
        let mut subscriber = observer.subscribe();
        let _ = subscriber.next().await.unwrap();
        observer.commit(HashMap::new(), now).unwrap();
        let (latest, _, _, _) = subscriber.next().await.unwrap();
        assert!(matches!(latest, NeighbourEvent::Del(_)));
    }
    #[test]
    fn map_snapshot_borrows_cache_and_lookup_shares_value() {
        let observer = Observer::new();
        let now = Instant::now();
        let msg = message(1, NeighbourState::Reachable);
        let k = key(&msg).unwrap();
        ready(&observer, msg, now);
        let snapshot: Vec<_> = observer
            .map_snapshot(|entries| entries.values().cloned().collect())
            .expect("ready observer exposes a snapshot");
        assert_eq!(snapshot.len(), 1);
        let looked_up = observer.lookup(k.0, k.1).unwrap().unwrap();
        assert!(Arc::ptr_eq(&snapshot[0], &looked_up));
        observer.invalidate();
        assert!(observer.map_snapshot(|_| ()).is_none());
    }
    #[tokio::test]
    async fn resync_reuses_shared_observation_handles() {
        let observer = Observer::new();
        let now = Instant::now();
        ready(&observer, message(1, NeighbourState::Reachable), now);
        let mut sub = observer.subscribe();
        let queued = sub.pending.front().expect("snapshot event queued");
        let cached = observer
            .lookup(queued.key.0, queued.key.1)
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&queued.observed, &cached));
        let _ = sub.next().await.unwrap();
        let delivered = Arc::clone(sub.delivered.values().next().expect("delivered handle"));
        observer.commit(HashMap::new(), now).unwrap();
        sub.resync();
        let removed = sub.pending.front().expect("removed event queued");
        assert!(Arc::ptr_eq(&removed.observed, &delivered));
        assert!(removed.event_at.is_none());
    }
}
