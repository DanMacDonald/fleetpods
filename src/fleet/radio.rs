use std::collections::{BTreeMap, VecDeque};

use sha2::{Digest, Sha256};

use super::roster::RosterFlag;
use crate::types::{Address, FleetId, MonoMs};

#[derive(Clone, PartialEq, Eq)]
pub struct PresenceMark {
    pub address: Address,
    pub name: String,
    pub fleet: Option<FleetId>,
    pub session: Option<[u8; 16]>,
    pub handoff: bool,
}

#[derive(Default)]
pub struct PresenceAir {
    pub(crate) mark: Option<PresenceMark>,
    pub(crate) aired: Option<MonoMs>,
}

impl PresenceAir {
    pub fn due(&self, mark: &PresenceMark, now: MonoMs, refresh_ms: u64) -> bool {
        self.mark.as_ref() != Some(mark)
            || self.aired.is_none_or(|at| now.saturating_since(at) >= refresh_ms)
    }
}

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
    pub mark: Option<RosterMark>,
    pub aired: Option<MonoMs>,
    pub seq: u64,
}

pub const CHUNK: usize = 112;
pub const HEADER: usize = 31;
pub const MAX_FRAME: usize = 8192;
pub const MAX_PARTS: usize = 80;
const MAX_PENDING: usize = 8;
const MAX_DONE: usize = 64;
const EXPIRE_MS: u64 = 10_000;

const AIR_MS: u64 = 500;
const MAX_LETTERS: usize = 4;
const REPEAT_MS: u64 = 120_000;
const TERMINAL_REPEAT_MS: u64 = 10_000;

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

#[derive(Default)]
struct Assembly {
    count: u8,
    digest: [u8; 8],
    parts: BTreeMap<u8, Vec<u8>>,
    seen: MonoMs,
}

#[derive(Default)]
pub struct Inbox {
    pending: BTreeMap<Vec<u8>, Assembly>,
    done: VecDeque<Vec<u8>>,
}

impl Inbox {
    pub fn accept(
        &mut self,
        data: &[u8],
        local: Option<Address>,
        now: MonoMs,
    ) -> Option<(Address, Vec<u8>)> {
        self.pending.retain(|_, a| now.saturating_since(a.seen) <= EXPIRE_MS);
        if data.len() <= HEADER || data.len() > HEADER + CHUNK || data[0] != 1 {
            return None;
        }
        let local = local?;
        let target = Address::new(data[7..13].try_into().ok()?)?;
        let source = Address::new(data[1..7].try_into().ok()?)?;
        if target != local || source == local {
            return None;
        }
        let id = [&data[1..7], &data[13..21]].concat();
        if self.done.iter().any(|seen| seen == &id) {
            return None;
        }
        let (part, count) = (data[21], data[22]);
        if count == 0 || count as usize > MAX_PARTS || part >= count {
            return None;
        }
        let digest: [u8; 8] = data[23..31].try_into().ok()?;
        if !self.pending.contains_key(&id) && self.pending.len() >= MAX_PENDING {
            self.pending.pop_first();
        }
        if self.pending.get(&id).is_some_and(|e| e.count != count || e.digest != digest) {
            self.pending.remove(&id);
            return None;
        }
        let a = self.pending.entry(id.clone()).or_default();
        (a.count, a.digest, a.seen) = (count, digest, now);
        a.parts.insert(part, data[HEADER..].to_vec());
        if a.parts.len() != count as usize {
            return None;
        }
        let mut payload = Vec::new();
        for i in 0..count {
            payload.extend(a.parts.get(&i)?.as_slice());
        }
        self.pending.remove(&id);
        if payload.is_empty()
            || payload.len() > MAX_FRAME
            || Sha256::digest(&payload)[..8] != digest
        {
            return None;
        }
        self.done.push_back(id);
        if self.done.len() > MAX_DONE {
            self.done.pop_front();
        }
        Some((source, payload))
    }
}

struct RepeatSlot {
    parts: Vec<Vec<u8>>,
    next: usize,
    until: MonoMs,
    terminal: bool,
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
    urgent: bool,
    kind: RosterKind,
}

pub(crate) struct RouteSlot {
    frame: Vec<u8>,
    urgent: bool,
    pub(crate) until: MonoMs,
    slot: u8,
}

#[derive(Default)]
pub struct Schedule {
    waiting: VecDeque<(Address, Vec<u8>, bool)>,
    parts: VecDeque<(Vec<Vec<u8>>, bool)>,
    part_at: usize,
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
        let urgent = kind != RosterKind::Routine;
        self.roster =
            Some(RosterSlot { frame, remaining: if urgent { 3 } else { 1 }, urgent, kind });
    }
    pub fn clear_roster(&mut self) {
        self.roster = None;
    }
    pub fn offer_route(&mut self, frame: Vec<u8>, until: MonoMs) {
        if let Some(existing) = self.route.as_mut().filter(|e| e.frame == frame) {
            existing.until = until;
        } else {
            self.route = Some(RouteSlot { frame, urgent: true, until, slot: 2 });
        }
    }
    pub fn push(&mut self, to: Address, frame: Vec<u8>) {
        self.enqueue(to, frame, false);
    }
    pub fn push_terminal(&mut self, to: Address, frame: Vec<u8>) {
        self.enqueue(to, frame, true);
    }
    pub fn stop_repeat(&mut self) {
        self.repeat = None;
    }
    pub fn stop_non_terminal_repeat(&mut self) {
        self.repeat.take_if(|r| !r.terminal);
    }
    fn enqueue(&mut self, to: Address, frame: Vec<u8>, terminal: bool) {
        while self.waiting.len() + self.parts.len() >= MAX_LETTERS {
            if self.waiting.pop_front().is_none() {
                self.parts.pop_front();
                self.part_at = 0;
            }
        }
        self.waiting.push_back((to, frame, terminal));
    }
    pub fn note_source(&mut self, source: Address, mut ident: impl FnMut() -> Option<[u8; 8]>) {
        for (to, frame, terminal) in std::mem::take(&mut self.waiting) {
            let Some(id) = ident() else {
                self.waiting.push_back((to, frame, terminal));
                continue;
            };
            let parts = fragments(&frame, source, to, id);
            if !parts.is_empty() {
                self.repeat = None;
                self.parts.push_back((parts, terminal));
            }
        }
    }
    pub fn due(&mut self, now: MonoMs) -> Duty {
        self.route.take_if(|r| now.0 > r.until.0);
        self.repeat.take_if(|r| now.0 > r.until.0);
        if let Some(bytes) = self.take_part(now) {
            return Duty::Publish(Item::Letter(bytes));
        }
        if !self.waiting.is_empty() || !self.parts.is_empty() {
            return Duty::Hold;
        }
        if let Some(item) = self.take_idle(now) {
            return Duty::Publish(item);
        }
        if self.on_air.take_if(|at| now.saturating_since(*at) >= AIR_MS).is_some() {
            return Duty::Release;
        }
        Duty::Hold
    }
    fn air_busy(&self, now: MonoMs) -> bool {
        self.on_air.is_some_and(|at| now.saturating_since(at) < AIR_MS)
    }
    fn emit(&mut self, now: MonoMs, item: Item) -> Option<Item> {
        self.on_air = Some(now);
        Some(item)
    }
    fn take_part(&mut self, now: MonoMs) -> Option<Vec<u8>> {
        if self.parts.is_empty() || self.air_busy(now) {
            return None;
        }
        let (letter, _) = self.parts.front()?;
        if self.part_at >= letter.len() {
            self.parts.pop_front();
            self.part_at = 0;
            return self.take_part(now);
        }
        let part = letter[self.part_at].clone();
        self.part_at += 1;
        if self.part_at >= letter.len() {
            if let Some((parts, terminal)) = self.parts.pop_front() {
                let ttl = if terminal { TERMINAL_REPEAT_MS } else { REPEAT_MS };
                self.repeat =
                    Some(RepeatSlot { parts, next: 0, until: now.saturating_add(ttl), terminal });
            }
            self.part_at = 0;
        }
        self.on_air = Some(now);
        Some(part)
    }
    fn take_repeat(&mut self, now: MonoMs) -> Option<Item> {
        if self.air_busy(now) {
            return None;
        }
        let r = self.repeat.as_mut().filter(|r| !r.parts.is_empty())?;
        let part = r.parts[r.next % r.parts.len()].clone();
        r.next = (r.next + 1) % r.parts.len();
        self.emit(now, Item::Letter(part))
    }
    fn take_idle(&mut self, now: MonoMs) -> Option<Item> {
        if self.air_busy(now) {
            return None;
        }
        if self.roster.as_ref().is_some_and(|r| r.urgent && r.kind == RosterKind::Intent) {
            return self.take_roster(now);
        }
        if let Some(route) = self.route.as_mut().filter(|r| r.urgent) {
            (route.urgent, route.slot) = (false, 0);
            let bytes = route.frame.clone();
            return self.emit(now, Item::Route(bytes));
        }
        if self.roster.as_ref().is_some_and(|r| r.urgent) {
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
        let slot = route.slot % 3;
        route.slot = route.slot.wrapping_add(1);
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
        slot.urgent = false;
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
        assert_eq!(got, (addr(1), frame));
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
        sched.push(addr(2), b"offer".to_vec());
        sched.note_source(addr(1), || Some([1; 8]));
        assert!(matches!(sched.due(MonoMs(0)), Duty::Publish(Item::Letter(_))));
        sched.stop_non_terminal_repeat();
        assert_eq!(sched.due(MonoMs(AIR_MS)), Duty::Release);
        assert_eq!(sched.due(MonoMs(AIR_MS * 2)), Duty::Hold);

        sched.push_terminal(addr(2), b"done".to_vec());
        sched.note_source(addr(1), || Some([2; 8]));
        assert!(matches!(sched.due(MonoMs(2_000)), Duty::Publish(Item::Letter(_))));
        sched.stop_non_terminal_repeat();
        assert!(matches!(sched.due(MonoMs(2_000 + AIR_MS)), Duty::Publish(Item::Letter(_))));
        assert_eq!(sched.due(MonoMs(2_000 + TERMINAL_REPEAT_MS + 1)), Duty::Release);
    }
}
