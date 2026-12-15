use std::collections::{BTreeMap, VecDeque};

use sha2::{Digest, Sha256};

use super::crypto::Reader;
use crate::types::{Address, MonoMs};

#[derive(Clone, PartialEq, Eq)]
pub struct PresenceMark {
    pub address: Address,
    pub name: String,
}

pub struct AirStamp<M> {
    pub(crate) mark: Option<M>,
    pub(crate) aired: Option<MonoMs>,
}

impl<M> Default for AirStamp<M> {
    fn default() -> Self {
        Self { mark: None, aired: None }
    }
}

impl<M: PartialEq> AirStamp<M> {
    pub fn aged(&self, now: MonoMs, refresh_ms: u64) -> bool {
        self.aired.is_none_or(|at| now.saturating_since(at) >= refresh_ms)
    }
    pub fn due(&self, mark: &M, now: MonoMs, refresh_ms: u64) -> bool {
        self.mark.as_ref() != Some(mark) || self.aged(now, refresh_ms)
    }
}

pub type PresenceAir = AirStamp<PresenceMark>;

pub const CHUNK: usize = 112;
pub const HEADER: usize = 31;
pub const MAX_FRAME: usize = 8192;
pub const MAX_PARTS: usize = 80;
const MAX_PENDING: usize = 8;
const MAX_DONE: usize = 64;
const EXPIRE_MS: u64 = 15_000;

const AIR_MS: u64 = 500;
const ROUTE_DWELL_SLOTS: u8 = 4;
const MAX_LETTERS: usize = 32;
const MAX_REPEATS: usize = 16;
const REPEAT_MS: u64 = 120_000;
const TERMINAL_REPEAT_MS: u64 = 10_000;
const ROSTER_SYNC_REPEAT_MS: u64 = 18_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepeatKind {
    Enrollment,
    Terminal,
    RosterSync,
}

impl RepeatKind {
    fn repeat_ms(self, has_roster_sync: bool) -> Option<u64> {
        match self {
            Self::Terminal if has_roster_sync => None,
            Self::Enrollment => Some(REPEAT_MS),
            Self::Terminal => Some(TERMINAL_REPEAT_MS),
            Self::RosterSync => Some(ROSTER_SYNC_REPEAT_MS),
        }
    }
}

pub fn fragments(frame: &[u8], source: Address, target: Address, id: [u8; 8]) -> Vec<Vec<u8>> {
    let count = frame.len().div_ceil(CHUNK);
    if frame.is_empty() || frame.len() > MAX_FRAME || count > MAX_PARTS {
        return Vec::new();
    }
    let digest = Sha256::digest(frame);
    frame
        .chunks(CHUNK)
        .enumerate()
        .map(|(part, chunk)| {
            let mut b = Vec::with_capacity(HEADER + chunk.len());
            b.push(1);
            b.extend(source.bytes());
            b.extend(target.bytes());
            b.extend(id);
            b.extend([part as u8, count as u8]);
            b.extend(&digest[..8]);
            b.extend(chunk);
            b
        })
        .collect()
}

pub struct AssembledFrame {
    pub source: Address,
    pub msg_id: [u8; 8],
    pub payload: Vec<u8>,
}

#[derive(Default)]
struct Assembly {
    count: u8,
    digest: [u8; 8],
    parts: BTreeMap<u8, Vec<u8>>,
    seen: MonoMs,
}

#[derive(Default)]
pub struct Inbox {
    pending: BTreeMap<[u8; 23], Assembly>,
    done: VecDeque<[u8; 14]>,
}

impl Inbox {
    pub fn accept(
        &mut self,
        data: &[u8],
        local: Option<Address>,
        now: MonoMs,
    ) -> Option<AssembledFrame> {
        self.pending.retain(|_, a| now.saturating_since(a.seen) <= EXPIRE_MS);
        if data.len() <= HEADER || data.len() > HEADER + CHUNK {
            return None;
        }
        let mut r = Reader::new(data);
        if r.u8()? != 1 {
            return None;
        }
        let local = local?;
        let source = r.addr()?;
        let target = r.addr()?;
        if target != local || source == local {
            return None;
        }
        let msg_id = r.take::<8>()?;
        let mut id = [0u8; 14];
        id[..6].copy_from_slice(&source.bytes());
        id[6..].copy_from_slice(&msg_id);
        if self.done.iter().any(|seen| seen == &id) {
            return None;
        }
        let (part, count) = (r.u8()?, r.u8()?);
        if count == 0 || count as usize > MAX_PARTS || part >= count {
            return None;
        }
        let digest = r.take::<8>()?;
        let mut pending_key = [0u8; 23];
        pending_key[..14].copy_from_slice(&id);
        pending_key[14..22].copy_from_slice(&digest);
        pending_key[22] = count;
        if !self.pending.contains_key(&pending_key) {
            super::crypto::cap_oldest(&mut self.pending, MAX_PENDING - 1, |a| a.seen);
        }
        let a = self.pending.entry(pending_key).or_default();
        (a.count, a.digest, a.seen) = (count, digest, now);
        a.parts.entry(part).or_insert_with(|| r.rest().to_vec());
        if a.parts.len() != count as usize {
            return None;
        }
        let payload: Vec<u8> =
            self.pending.remove(&pending_key)?.parts.into_values().flatten().collect();
        if payload.is_empty()
            || payload.len() > MAX_FRAME
            || Sha256::digest(&payload)[..8] != digest
        {
            return None;
        }
        Some(AssembledFrame { source, msg_id, payload })
    }
    /// Mark `(source, msg_id)` as accepted and drop any remaining spoofed assemblies
    /// sharing that ID. Called only after higher-layer decoding and admission succeed.
    pub fn confirm_done(&mut self, source: Address, msg_id: [u8; 8]) {
        let mut id = [0u8; 14];
        id[..6].copy_from_slice(&source.bytes());
        id[6..].copy_from_slice(&msg_id);
        self.pending.retain(|k, _| k[..14] != id);
        if !self.done.iter().any(|seen| seen == &id) {
            self.done.push_back(id);
            if self.done.len() > MAX_DONE {
                self.done.pop_front();
            }
        }
    }
    pub fn progress_from(&self, source: Address) -> Option<(usize, usize)> {
        let src = source.bytes();
        self.pending
            .iter()
            .filter(|(k, a)| k[..6] == src && a.count > 1)
            .max_by_key(|(_, a)| (a.seen, a.parts.len()))
            .map(|(_, a)| (a.parts.len(), usize::from(a.count)))
    }
}

struct QueuedLetter {
    to: Address,
    parts: Vec<Vec<u8>>,
    next: usize,
    kind: RepeatKind,
}

struct RepeatSlot {
    to: Address,
    parts: Vec<Vec<u8>>,
    next: usize,
    until: MonoMs,
    kind: RepeatKind,
}

pub(crate) struct RouteSlot {
    frame: Vec<u8>,
    burst: u8,
    pub(crate) until: MonoMs,
}

#[derive(Default)]
pub struct Schedule {
    waiting: VecDeque<(Address, Vec<u8>, RepeatKind)>,
    parts: VecDeque<QueuedLetter>,
    repeats: VecDeque<RepeatSlot>,
    letter_slot: u8,
    on_air: Option<MonoMs>,
    pub(crate) presence: Option<Vec<u8>>,
    pub(crate) defer_routine: bool,
    pub(crate) route: Option<RouteSlot>,
}

impl Schedule {
    pub fn offer_route(&mut self, frame: Vec<u8>, until: MonoMs) {
        if let Some(existing) = self.route.as_mut().filter(|e| e.frame == frame) {
            existing.until = until;
        } else {
            self.route = Some(RouteSlot { frame, burst: 0, until });
        }
    }
    pub fn prioritize_route(&mut self) {
        if let Some(route) = self.route.as_mut() {
            route.burst = 0;
        }
    }
    pub fn push(&mut self, to: Address, frame: Vec<u8>, kind: RepeatKind) {
        while self.waiting.len() + self.parts.len() >= MAX_LETTERS {
            if self.waiting.pop_front().is_none() {
                self.parts.pop_front();
            }
        }
        self.waiting.push_back((to, frame, kind));
    }
    pub fn has_repeat(&self) -> bool {
        !self.repeats.is_empty()
    }
    pub fn has_control_work(&self) -> bool {
        self.route.is_some()
            || !self.waiting.is_empty()
            || !self.parts.is_empty()
            || !self.repeats.is_empty()
    }
    pub fn stop_repeat(&mut self) {
        self.repeats.clear();
    }
    pub fn stop_repeat_for(&mut self, peer: Address, kind: RepeatKind) {
        self.waiting.retain(|(to, _, k)| !(*to == peer && *k == kind));
        self.parts.retain(|p| !(p.to == peer && p.kind == kind));
        self.repeats.retain(|r| !(r.to == peer && r.kind == kind));
    }
    pub fn stop_enrollment_repeat(&mut self) {
        self.repeats.retain(|r| r.kind != RepeatKind::Enrollment);
    }
    /// Retire all queued outbound fleet transmissions, returning whether an active air slot
    /// should be released.
    pub fn retire_all(&mut self) -> bool {
        let was_on_air = self.on_air.is_some();
        *self = Self::default();
        was_on_air
    }
    pub fn outbound_progress(&self) -> Option<(usize, usize)> {
        if let Some(front) = self.parts.front() {
            return (front.parts.len() > 1).then_some((front.next, front.parts.len()));
        }
        self.repeats
            .front()
            .and_then(|r| (r.parts.len() > 1).then_some((r.parts.len(), r.parts.len())))
    }
    pub fn note_source(&mut self, source: Address, mut ident: impl FnMut() -> Option<[u8; 8]>) {
        for (to, frame, kind) in std::mem::take(&mut self.waiting) {
            let Some(id) = ident() else {
                self.waiting.push_back((to, frame, kind));
                continue;
            };
            let parts = fragments(&frame, source, to, id);
            if !parts.is_empty() {
                if kind == RepeatKind::Enrollment {
                    self.repeats.retain(|r| {
                        !matches!(r.kind, RepeatKind::Enrollment | RepeatKind::Terminal)
                    });
                } else if kind == RepeatKind::Terminal
                    && !self.repeats.iter().any(|r| r.kind == RepeatKind::RosterSync)
                {
                    self.repeats.retain(|r| r.kind != RepeatKind::Enrollment);
                }
                self.parts.push_back(QueuedLetter { to, parts, next: 0, kind });
            }
        }
    }
    pub fn due(&mut self, now: MonoMs) -> Duty {
        self.due_inner(now, true)
    }
    /// Dedicated Control channel schedule (Route + Letters only, unregistered when idle).
    pub fn due_control(&mut self, now: MonoMs) -> Duty {
        self.due_inner(now, false)
    }
    fn due_inner(&mut self, now: MonoMs, include_presence: bool) -> Duty {
        self.route.take_if(|r| now.0 > r.until.0);
        self.repeats.retain(|r| now.0 <= r.until.0);
        if self.on_air.is_some_and(|at| now.saturating_since(at) < AIR_MS) {
            return Duty::Hold;
        }
        if let Some(item) = self.take_part(now) {
            return Duty::Publish(item);
        }
        if !self.waiting.is_empty()
            && !self.route.as_ref().is_some_and(|r| r.burst < ROUTE_DWELL_SLOTS)
        {
            return Duty::Hold;
        }
        if let Some(item) = self.take_route_slot(now, include_presence) {
            return Duty::Publish(item);
        }
        if include_presence {
            if self.defer_routine {
                if let Some(item) = self.take_repeat(now) {
                    return Duty::Publish(item);
                }
            } else if !self.repeats.is_empty() {
                let slot = self.letter_slot % 4;
                self.letter_slot = self.letter_slot.wrapping_add(1);
                if slot == 0 {
                    if let Some(item) = self.take_presence(now) {
                        return Duty::Publish(item);
                    }
                }
                if let Some(item) = self.take_repeat(now) {
                    return Duty::Publish(item);
                }
            } else if let Some(item) = self.take_presence(now) {
                return Duty::Publish(item);
            }
        } else if let Some(item) = self.take_repeat(now) {
            return Duty::Publish(item);
        }
        if self.on_air.take().is_some() {
            return Duty::Release;
        }
        Duty::Hold
    }
    fn emit(&mut self, now: MonoMs, item: Item) -> Option<Item> {
        self.on_air = Some(now);
        Some(item)
    }
    fn take_part(&mut self, now: MonoMs) -> Option<Item> {
        let has_roster_sync = self.repeats.iter().any(|r| r.kind == RepeatKind::RosterSync);
        let front = self.parts.front_mut()?;
        let part = front.parts[front.next].clone();
        front.next += 1;
        let done = front.next >= front.parts.len();
        let until = front.kind.repeat_ms(has_roster_sync).map(|ttl| now.saturating_add(ttl));
        if done {
            let letter = self.parts.pop_front()?;
            if let Some(until) = until {
                let slot = RepeatSlot {
                    to: letter.to,
                    parts: letter.parts,
                    next: 0,
                    until,
                    kind: letter.kind,
                };
                self.repeats.retain(|r| !(r.to == slot.to && r.kind == slot.kind));
                while self.repeats.len() >= MAX_REPEATS {
                    self.repeats.pop_front();
                }
                self.repeats.push_back(slot);
            }
        }
        self.emit(now, Item::Letter(part))
    }
    fn take_repeat(&mut self, now: MonoMs) -> Option<Item> {
        let mut r = self.repeats.pop_front()?;
        let part = r.parts[r.next % r.parts.len()].clone();
        r.next = (r.next + 1) % r.parts.len();
        self.repeats.push_back(r);
        self.emit(now, Item::Letter(part))
    }
    fn take_route_slot(&mut self, now: MonoMs, include_presence: bool) -> Option<Item> {
        let (in_burst, bytes) = {
            let route = self.route.as_mut()?;
            let in_burst = route.burst < ROUTE_DWELL_SLOTS;
            route.burst = if in_burst { route.burst + 1 } else { 0 };
            (in_burst, route.frame.clone())
        };
        if !in_burst && include_presence {
            if let Some(item) = self.take_presence(now) {
                return Some(item);
            }
        }
        self.emit(now, Item::Route(bytes))
    }
    fn take_presence(&mut self, now: MonoMs) -> Option<Item> {
        let frame = self.presence.take()?;
        self.emit(now, Item::Presence(frame))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    Letter(Vec<u8>),
    Presence(Vec<u8>),
    Route(Vec<u8>),
}

impl Item {
    pub fn into_bytes(self) -> Vec<u8> {
        match self {
            Self::Letter(b) | Self::Presence(b) | Self::Route(b) => b,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Duty {
    Hold,
    Publish(Item),
    Release,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(byte: u8) -> Address {
        Address::new([byte, 0, 0, 0, 0, 1]).unwrap()
    }

    #[test]
    fn a_split_frame_returns_once_and_a_replay_does_not() {
        let frame = vec![7u8; 200];
        let parts = fragments(&frame, addr(1), addr(2), [9; 8]);
        assert_eq!(parts.len(), 2);
        let mut inbox = Inbox::default();
        assert!(inbox.accept(&parts[0], Some(addr(2)), MonoMs(0)).is_none());
        let got = inbox.accept(&parts[1], Some(addr(2)), MonoMs(10)).unwrap();
        assert_eq!((got.source, got.payload), (addr(1), frame));
        inbox.confirm_done(got.source, got.msg_id);
        assert!(inbox.accept(&parts[0], Some(addr(2)), MonoMs(20)).is_none());
        assert!(inbox.accept(&parts[1], Some(addr(2)), MonoMs(20)).is_none());
    }

    #[test]
    fn the_wrong_host_a_bad_checksum_and_an_oversized_frame_are_dropped() {
        let frame = b"pf1\n{}".to_vec();
        let mut parts = fragments(&frame, addr(1), addr(2), [3; 8]);
        assert!(Inbox::default().accept(&parts[0], Some(addr(4)), MonoMs(0)).is_none());
        parts[0][23] ^= 0xff;
        assert!(Inbox::default().accept(&parts[0], Some(addr(2)), MonoMs(0)).is_none());
        assert!(fragments(&vec![1u8; MAX_FRAME + 1], addr(1), addr(2), [0; 8]).is_empty());
    }

    #[test]
    fn non_terminal_repeats_stop_immediately_and_terminal_repeats_expire_early() {
        let mut sched = Schedule::default();
        sched.push(addr(2), b"offer".to_vec(), RepeatKind::Enrollment);
        sched.note_source(addr(1), || Some([1; 8]));
        assert!(matches!(sched.due(MonoMs(0)), Duty::Publish(Item::Letter(_))));
        sched.stop_enrollment_repeat();
        assert_eq!(sched.due(MonoMs(AIR_MS)), Duty::Release);
        assert_eq!(sched.due(MonoMs(AIR_MS * 2)), Duty::Hold);

        sched.push(addr(2), b"done".to_vec(), RepeatKind::Terminal);
        sched.note_source(addr(1), || Some([2; 8]));
        assert!(matches!(sched.due(MonoMs(2_000)), Duty::Publish(Item::Letter(_))));
        sched.stop_enrollment_repeat();
        assert!(matches!(sched.due(MonoMs(2_000 + AIR_MS)), Duty::Publish(Item::Letter(_))));
        assert_eq!(sched.due(MonoMs(2_000 + TERMINAL_REPEAT_MS + 1)), Duty::Release);

        // RosterSync survives enrollment end and a concurrent terminal Dismiss, repeating up to 18s.
        sched.push(addr(3), vec![9u8; 200], RepeatKind::RosterSync);
        sched.note_source(addr(1), || Some([3; 8]));
        assert!(matches!(sched.due(MonoMs(20_000)), Duty::Publish(Item::Letter(_))));
        assert!(matches!(sched.due(MonoMs(20_000 + AIR_MS)), Duty::Publish(Item::Letter(_))));
        sched.push(addr(2), b"dismiss".to_vec(), RepeatKind::Terminal);
        sched.note_source(addr(1), || Some([4; 8]));
        sched.stop_enrollment_repeat();
        assert!(matches!(sched.due(MonoMs(20_000 + AIR_MS * 2)), Duty::Publish(Item::Letter(_))));
        assert!(matches!(
            sched.due(MonoMs(20_000 + AIR_MS + TERMINAL_REPEAT_MS + 1_000)),
            Duty::Publish(Item::Letter(_))
        ));
        assert_eq!(sched.due(MonoMs(20_000 + AIR_MS + ROSTER_SYNC_REPEAT_MS + 1)), Duty::Release);
    }

    #[test]
    fn spoofed_fragment_with_mismatched_digest_does_not_evict_valid_assembly() {
        let frame = vec![7u8; 200];
        let parts = fragments(&frame, addr(1), addr(2), [9; 8]);
        assert_eq!(parts.len(), 2);
        let mut spoofed = parts[0].clone();
        spoofed[23] ^= 0xff;
        let mut inbox = Inbox::default();
        assert!(inbox.accept(&parts[0], Some(addr(2)), MonoMs(0)).is_none());
        assert!(inbox.accept(&spoofed, Some(addr(2)), MonoMs(5)).is_none());
        let got = inbox.accept(&parts[1], Some(addr(2)), MonoMs(10)).unwrap();
        assert_eq!((got.source, got.payload), (addr(1), frame));

        let mut sched = Schedule::default();
        sched.push(addr(2), vec![3u8; 300], RepeatKind::Enrollment);
        sched.note_source(addr(1), || Some([4; 8]));
        assert_eq!(sched.outbound_progress(), Some((0, 3)));
        assert!(matches!(sched.due(MonoMs(0)), Duty::Publish(Item::Letter(_))));
        assert_eq!(sched.outbound_progress(), Some((1, 3)));
        assert!(matches!(sched.due(MonoMs(AIR_MS)), Duty::Publish(Item::Letter(_))));
        assert_eq!(sched.outbound_progress(), Some((2, 3)));
        assert!(matches!(sched.due(MonoMs(AIR_MS * 2)), Duty::Publish(Item::Letter(_))));
        assert_eq!(sched.outbound_progress(), Some((3, 3)));
        sched.stop_repeat();
        assert_eq!(sched.outbound_progress(), None);
    }

    #[test]
    fn unauthenticated_garbage_cannot_poison_done_or_corrupt_live_assembly() {
        let frame = vec![7u8; 200];
        let parts = fragments(&frame, addr(1), addr(2), [9; 8]);
        assert_eq!(parts.len(), 2);
        let mut inbox = Inbox::default();
        assert!(inbox.accept(&parts[0], Some(addr(2)), MonoMs(0)).is_none());

        let garbage = fragments(b"garbage", addr(1), addr(2), [9; 8]);
        assert_eq!(garbage.len(), 1);
        let got_garbage = inbox.accept(&garbage[0], Some(addr(2)), MonoMs(2)).unwrap();
        assert_eq!(got_garbage.payload, b"garbage");
        let mut corrupt_part0 = parts[0].clone();
        corrupt_part0[HEADER] ^= 0xff;
        assert!(inbox.accept(&corrupt_part0, Some(addr(2)), MonoMs(4)).is_none());

        let got = inbox.accept(&parts[1], Some(addr(2)), MonoMs(10)).unwrap();
        assert_eq!((got.source, got.payload), (addr(1), frame));
        inbox.confirm_done(got.source, got.msg_id);
        assert!(inbox.accept(&parts[1], Some(addr(2)), MonoMs(15)).is_none());
    }

    #[test]
    fn multi_peer_roster_sync_and_revoked_repeats_round_robin_without_clobbering() {
        let mut sched = Schedule::default();
        sched.push(addr(2), b"roster-sync-peer2".to_vec(), RepeatKind::RosterSync);
        sched.push(addr(3), b"revoked-peer3".to_vec(), RepeatKind::RosterSync);
        sched.note_source(addr(1), || Some([0x77; 8]));

        let p2 = sched.due_control(MonoMs(0));
        let p3 = sched.due_control(MonoMs(AIR_MS));
        assert!(matches!(p2, Duty::Publish(Item::Letter(_))));
        assert!(matches!(p3, Duty::Publish(Item::Letter(_))));
        assert_ne!(p2, p3);

        assert_eq!(sched.due_control(MonoMs(2 * AIR_MS)), p2);
        assert_eq!(sched.due_control(MonoMs(3 * AIR_MS)), p3);
        assert_eq!(sched.due_control(MonoMs(4 * AIR_MS)), p2);

        sched.stop_repeat_for(addr(2), RepeatKind::RosterSync);
        assert_eq!(sched.due_control(MonoMs(5 * AIR_MS)), p3);
        sched.stop_repeat_for(addr(3), RepeatKind::RosterSync);
        assert_eq!(sched.due_control(MonoMs(6 * AIR_MS)), Duty::Release);
        assert_eq!(sched.due_control(MonoMs(7 * AIR_MS)), Duty::Hold);
    }
}
