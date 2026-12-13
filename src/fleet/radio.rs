use std::collections::{BTreeMap, VecDeque};

use sha2::{Digest, Sha256};

use super::crypto::Reader;
use super::roster::RosterFlag;
use crate::types::{Address, FleetId, MonoMs};

#[derive(Clone, PartialEq, Eq)]
pub struct PresenceMark {
    pub address: Address,
    pub name: String,
    pub fleet: Option<FleetId>,
    pub session: Option<[u8; 16]>,
    pub handoff: bool,
    pub public_setup: bool,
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

#[derive(Clone, PartialEq, Eq)]
pub struct RosterMark {
    pub fleet: FleetId,
    pub session: [u8; 16],
    pub accessory: Address,
    pub peers: Vec<Address>,
    pub audio_source: Option<Address>,
    pub flag: RosterFlag,
}

#[derive(Default)]
pub struct RosterAir {
    pub stamp: AirStamp<RosterMark>,
    pub seq: u64,
}

pub const CHUNK: usize = 112;
pub const HEADER: usize = 31;
pub const MAX_FRAME: usize = 8192;
pub const MAX_PARTS: usize = 80;
const MAX_PENDING: usize = 8;
const MAX_DONE: usize = 64;
const EXPIRE_MS: u64 = 15_000;

const AIR_MS: u64 = 500;
const MAX_LETTERS: usize = 32;
const CHECK_REPEAT_MS: u64 = 2_000;
const REPEAT_MS: u64 = 120_000;
const TERMINAL_REPEAT_MS: u64 = 10_000;
const ROSTER_SYNC_REPEAT_MS: u64 = 18_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepeatKind {
    Check,
    Enrollment,
    Terminal,
    RosterSync,
}

impl RepeatKind {
    fn repeat_ms(self, current: Option<&RepeatSlot>) -> Option<u64> {
        match self {
            Self::Check
                if current
                    .is_some_and(|r| matches!(r.kind, Self::RosterSync | Self::Enrollment)) =>
            {
                None
            }
            Self::Check => Some(CHECK_REPEAT_MS),
            Self::Terminal if current.is_some_and(|r| r.kind == Self::RosterSync) => None,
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

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RosterKind {
    Routine,
    Change,
    Intent,
}

pub(crate) struct RosterSlot {
    frame: Vec<u8>,
    remaining: u8,
    kind: RosterKind,
}

impl RosterSlot {
    fn is_urgent(&self) -> bool {
        self.kind != RosterKind::Routine && self.remaining == 3
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RoutePace {
    Urgent,
    Cycling(u8),
}

pub(crate) struct RouteSlot {
    frame: Vec<u8>,
    pace: RoutePace,
    pub(crate) until: MonoMs,
}

#[derive(Default)]
pub struct Schedule {
    waiting: VecDeque<(Address, Vec<u8>, RepeatKind)>,
    parts: VecDeque<QueuedLetter>,
    repeat: Option<RepeatSlot>,
    letter_slot: u8,
    on_air: Option<MonoMs>,
    pub(crate) presence: Option<(Vec<u8>, bool)>,
    pub(crate) activity: Option<super::activity::Offer>,
    pub(crate) pod_state: Option<Vec<u8>>,
    pub(crate) roster: Option<RosterSlot>,
    pub(crate) defer_routine: bool,
    roster_next: bool,
    pub(crate) route: Option<RouteSlot>,
}

impl Schedule {
    pub fn offer_activity(&mut self, mut offer: super::activity::Offer) {
        offer.changed |= self.activity.as_ref().is_some_and(|p| p.changed);
        self.activity = Some(offer);
    }
    pub fn offer_roster(&mut self, frame: Vec<u8>, kind: RosterKind) {
        let remaining = if kind != RosterKind::Routine { 3 } else { 1 };
        self.roster = Some(RosterSlot { frame, remaining, kind });
    }
    pub fn offer_route(&mut self, frame: Vec<u8>, until: MonoMs) {
        if let Some(existing) = self.route.as_mut().filter(|e| e.frame == frame) {
            existing.until = until;
        } else {
            self.route = Some(RouteSlot { frame, pace: RoutePace::Urgent, until });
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
        self.repeat.is_some()
    }
    pub fn stop_repeat(&mut self) {
        self.repeat = None;
    }
    pub fn stop_repeat_for(&mut self, peer: Address) {
        self.repeat.take_if(|r| r.to == peer);
    }
    pub fn stop_enrollment_repeat(&mut self) {
        self.repeat.take_if(|r| r.kind == RepeatKind::Enrollment);
    }
    /// Retire all queued outbound fleet transmissions (letters, repeats, presence, activity,
    /// pod state, roster, and route), returning whether an active air slot should be released.
    pub fn retire_all(&mut self) -> bool {
        let was_on_air = self.on_air.is_some();
        *self = Self::default();
        was_on_air
    }
    pub fn outbound_progress(&self) -> Option<(usize, usize)> {
        if let Some(front) = self.parts.front() {
            return (front.parts.len() > 1).then_some((front.next, front.parts.len()));
        }
        self.repeat
            .as_ref()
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
                if kind.repeat_ms(self.repeat.as_ref()).is_some() {
                    self.repeat = None;
                }
                self.parts.push_back(QueuedLetter { to, parts, next: 0, kind });
            }
        }
    }
    pub fn due(&mut self, now: MonoMs) -> Duty {
        self.route.take_if(|r| now.0 > r.until.0);
        self.repeat.take_if(|r| now.0 > r.until.0);
        if self.on_air.is_some_and(|at| now.saturating_since(at) < AIR_MS) {
            return Duty::Hold;
        }
        if let Some(item) = self.take_part(now) {
            return Duty::Publish(item);
        }
        if !self.waiting.is_empty() {
            return Duty::Hold;
        }
        if let Some(item) = self.take_idle(now) {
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
        let front = self.parts.front_mut()?;
        let part = front.parts[front.next].clone();
        front.next += 1;
        if front.next >= front.parts.len() {
            let letter = self.parts.pop_front()?;
            if let Some(ttl) = letter.kind.repeat_ms(self.repeat.as_ref()) {
                self.repeat = Some(RepeatSlot {
                    to: letter.to,
                    parts: letter.parts,
                    next: 0,
                    until: now.saturating_add(ttl),
                    kind: letter.kind,
                });
            }
        }
        self.emit(now, Item::Letter(part))
    }
    fn take_repeat(&mut self, now: MonoMs) -> Option<Item> {
        let r = self.repeat.as_mut()?;
        let part = r.parts[r.next % r.parts.len()].clone();
        r.next = (r.next + 1) % r.parts.len();
        self.emit(now, Item::Letter(part))
    }
    fn take_idle(&mut self, now: MonoMs) -> Option<Item> {
        if self.roster.as_ref().is_some_and(|r| r.is_urgent() && r.kind == RosterKind::Intent) {
            return self.take_roster(now);
        }
        if let Some(route) = self.route.as_mut().filter(|r| r.pace == RoutePace::Urgent) {
            route.pace = RoutePace::Cycling(0);
            let bytes = route.frame.clone();
            return self.emit(now, Item::Route(bytes));
        }
        if self.roster.as_ref().is_some_and(RosterSlot::is_urgent) {
            return self.take_roster(now);
        }
        if self.presence.as_ref().is_some_and(|(_, u)| *u) && self.route.is_none() {
            return self.take_presence(now);
        }
        if self.activity.as_ref().is_some_and(|o| o.changed || !self.defer_routine) {
            let offer = self.activity.take().unwrap();
            return self.emit(now, Item::Activity(offer.frame));
        }
        if self.defer_routine && self.route.is_none() {
            return if self.roster.as_ref().is_some_and(|r| r.kind != RosterKind::Routine) {
                self.take_roster(now)
            } else {
                self.take_repeat(now)
            };
        }
        if self.route.is_none() {
            if let Some(bytes) = self.pod_state.take() {
                return self.emit(now, Item::PodState(bytes));
            }
            if self.repeat.is_some() {
                let slot = self.letter_slot % 4;
                self.letter_slot = self.letter_slot.wrapping_add(1);
                if slot == 0 && self.presence.is_some() {
                    return self.take_announcement(now);
                }
                if slot == 1 && self.roster.is_some() {
                    return self.take_roster(now);
                }
                return self.take_repeat(now);
            }
            return self.take_announcement(now);
        }
        let route = self.route.as_mut().unwrap();
        let RoutePace::Cycling(ref mut counter) = route.pace else {
            unreachable!("urgent route handled above");
        };
        let slot = *counter % 3;
        *counter = counter.wrapping_add(1);
        let bytes = route.frame.clone();
        match slot {
            0 => self.take_presence(now),
            1 => self.take_roster(now),
            _ => None,
        }
        .or_else(|| self.emit(now, Item::Route(bytes)))
    }
    fn take_announcement(&mut self, now: MonoMs) -> Option<Item> {
        if self.roster_next && self.roster.is_some() {
            return self.take_roster(now);
        }
        self.take_presence(now).or_else(|| self.take_roster(now))
    }
    fn take_presence(&mut self, now: MonoMs) -> Option<Item> {
        let (frame, _) = self.presence.take()?;
        self.roster_next = self.roster.is_some();
        self.emit(now, Item::Presence(frame))
    }
    fn take_roster(&mut self, now: MonoMs) -> Option<Item> {
        let slot = self.roster.as_mut()?;
        let bytes = slot.frame.clone();
        slot.remaining = slot.remaining.saturating_sub(1);
        if slot.remaining == 0 {
            self.roster = None;
        }
        self.roster_next = false;
        self.emit(now, Item::Roster(bytes))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    PodState(Vec<u8>),
    Activity(Vec<u8>),
    Letter(Vec<u8>),
    Presence(Vec<u8>),
    Roster(Vec<u8>),
    Route(Vec<u8>),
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
    fn check_repeats_briefly_and_leaves_roster_sync_alone() {
        let mut sched = Schedule::default();
        sched.push(addr(2), vec![1], RepeatKind::Check);
        sched.note_source(addr(1), || Some([1; 8]));
        let check = sched.due(MonoMs(0));
        assert!(matches!(check, Duty::Publish(Item::Letter(_))));
        assert_eq!(sched.due(MonoMs(AIR_MS)), check);
        assert_eq!(sched.due(MonoMs(CHECK_REPEAT_MS + AIR_MS)), Duty::Release);
        sched.push(addr(2), vec![2], RepeatKind::RosterSync);
        sched.note_source(addr(1), || Some([2; 8]));
        let sync = sched.due(MonoMs(CHECK_REPEAT_MS + 2 * AIR_MS));
        sched.push(addr(3), vec![3], RepeatKind::Check);
        sched.note_source(addr(1), || Some([3; 8]));
        assert_ne!(sched.due(MonoMs(CHECK_REPEAT_MS + 3 * AIR_MS)), sync);
        assert_eq!(sched.due(MonoMs(CHECK_REPEAT_MS + 4 * AIR_MS)), sync);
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
        // Dismiss goes out once, then RosterSync keeps repeating past TERMINAL_REPEAT_MS until 18s.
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

        // Attacker injects a 1-part garbage frame sharing (source, target, msg_id) with valid digest.
        let garbage = fragments(b"garbage", addr(1), addr(2), [9; 8]);
        assert_eq!(garbage.len(), 1);
        let got_garbage = inbox.accept(&garbage[0], Some(addr(2)), MonoMs(2)).unwrap();
        assert_eq!(got_garbage.payload, b"garbage");
        // Higher layer rejects garbage -> confirm_done is NOT called!
        // Attacker also tries to overwrite part 0 with corrupt payload sharing digest+count.
        let mut corrupt_part0 = parts[0].clone();
        corrupt_part0[HEADER] ^= 0xff;
        assert!(inbox.accept(&corrupt_part0, Some(addr(2)), MonoMs(4)).is_none());

        // Real part 1 still completes the untouched legitimate assembly!
        let got = inbox.accept(&parts[1], Some(addr(2)), MonoMs(10)).unwrap();
        assert_eq!((got.source, got.payload), (addr(1), frame));
        inbox.confirm_done(got.source, got.msg_id);
        assert!(inbox.accept(&parts[1], Some(addr(2)), MonoMs(15)).is_none());
    }
}
