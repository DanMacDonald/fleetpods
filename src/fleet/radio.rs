use std::collections::{BTreeMap, VecDeque};

use sha2::{Digest, Sha256};

use crate::types::{Address, MonoMs};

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

pub fn fragments(frame: &[u8], source: Address, target: Address, id: [u8; 8]) -> Vec<Vec<u8>> {
    if frame.is_empty() || frame.len() > MAX_FRAME {
        return Vec::new();
    }
    let count = frame.len().div_ceil(CHUNK);
    if count > MAX_PARTS {
        return Vec::new();
    }
    let digest = Sha256::digest(frame);
    let mut out = Vec::with_capacity(count);
    for (part, chunk) in frame.chunks(CHUNK).enumerate() {
        let mut bytes = Vec::with_capacity(HEADER + chunk.len());
        bytes.push(1);
        bytes.extend_from_slice(&source.bytes());
        bytes.extend_from_slice(&target.bytes());
        bytes.extend_from_slice(&id);
        bytes.push(part as u8);
        bytes.push(count as u8);
        bytes.extend_from_slice(&digest[..8]);
        bytes.extend_from_slice(chunk);
        out.push(bytes);
    }
    out
}

struct Assembly {
    count: u8,
    digest: [u8; 8],
    parts: BTreeMap<u8, Vec<u8>>,
    seen: MonoMs,
}

impl Default for Assembly {
    fn default() -> Self {
        Self { count: 0, digest: [0; 8], parts: BTreeMap::new(), seen: MonoMs(0) }
    }
}

pub struct Inbox {
    pending: BTreeMap<Vec<u8>, Assembly>,
    done: VecDeque<Vec<u8>>,
}

impl Inbox {
    pub fn new() -> Self {
        Self { pending: BTreeMap::new(), done: VecDeque::new() }
    }

    pub fn accept(
        &mut self,
        data: &[u8],
        local: Option<Address>,
        now: MonoMs,
    ) -> Option<(Address, Vec<u8>)> {
        self.pending.retain(|_, assembly| now.saturating_since(assembly.seen) <= EXPIRE_MS);
        if data.len() <= HEADER || data.len() > HEADER + CHUNK || data[0] != 1 {
            return None;
        }
        let local = local?;
        let target = Address::new(data[7..13].try_into().ok()?)?;
        if target != local {
            return None;
        }
        let source = Address::new(data[1..7].try_into().ok()?)?;
        if source == local {
            return None;
        }
        let mut id = data[1..7].to_vec();
        id.extend_from_slice(&data[13..21]);
        if self.done.iter().any(|seen| seen == &id) {
            return None;
        }
        let part = data[21];
        let count = data[22];
        if count == 0 || count as usize > MAX_PARTS || part >= count {
            return None;
        }
        let mut digest = [0u8; 8];
        digest.copy_from_slice(&data[23..31]);
        if !self.pending.contains_key(&id) && self.pending.len() >= MAX_PENDING {
            self.pending.pop_first();
        }
        if let Some(existing) = self.pending.get(&id) {
            if existing.count != count || existing.digest != digest {
                self.pending.remove(&id);
                return None;
            }
        }
        let assembly = self.pending.entry(id.clone()).or_default();
        assembly.count = count;
        assembly.digest = digest;
        assembly.seen = now;
        assembly.parts.insert(part, data[HEADER..].to_vec());
        if assembly.parts.len() != count as usize {
            return None;
        }
        let mut payload = Vec::new();
        for index in 0..count {
            payload.extend(assembly.parts.get(&index)?.clone());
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

impl Default for Inbox {
    fn default() -> Self {
        Self::new()
    }
}

struct Queued {
    to: Address,
    frame: Vec<u8>,
}

struct RepeatSlot {
    parts: Vec<Vec<u8>>,
    next: usize,
    until: MonoMs,
}

struct PresenceSlot {
    frame: Vec<u8>,
    urgent: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RosterKind {
    Routine,
    Change,
    Intent,
}

struct RosterSlot {
    frame: Vec<u8>,
    remaining: u8,
    urgent: bool,
    kind: RosterKind,
}

struct RouteSlot {
    frame: Vec<u8>,
    urgent: bool,
    until: MonoMs,
    slot: u8,
}

pub struct Schedule {
    waiting: VecDeque<Queued>,
    parts: VecDeque<Vec<Vec<u8>>>,
    part_at: usize,
    repeat: Option<RepeatSlot>,
    letter_slot: u8,
    on_air: Option<MonoMs>,
    presence: Option<PresenceSlot>,
    activity: Option<super::activity::Offer>,
    pod_state: Option<Vec<u8>>,
    roster: Option<RosterSlot>,
    defer_routine: bool,
    roster_next: bool,
    route: Option<RouteSlot>,
}

impl Schedule {
    pub fn new() -> Self {
        Self {
            waiting: VecDeque::new(),
            parts: VecDeque::new(),
            part_at: 0,
            repeat: None,
            letter_slot: 0,
            on_air: None,
            presence: None,
            activity: None,
            pod_state: None,
            roster: None,
            defer_routine: false,
            roster_next: false,
            route: None,
        }
    }

    pub fn offer(&mut self, frame: Vec<u8>) {
        self.presence = Some(PresenceSlot { frame, urgent: false });
    }

    pub fn offer_handoff_presence(&mut self, frame: Vec<u8>) {
        self.presence = Some(PresenceSlot { frame, urgent: true });
    }

    pub fn offer_activity(&mut self, mut offer: super::activity::Offer) {
        offer.changed |= self.activity.as_ref().is_some_and(|pending| pending.changed);
        self.activity = Some(offer);
    }

    pub fn offer_pod_state(&mut self, frame: Vec<u8>) {
        self.pod_state = Some(frame);
    }

    pub fn clear_pod_state(&mut self) {
        self.pod_state = None;
    }

    pub fn clear_activity(&mut self) {
        self.activity = None;
    }

    pub fn clear_presence(&mut self) {
        self.presence = None;
    }

    pub fn offer_roster(&mut self, frame: Vec<u8>) {
        self.roster =
            Some(RosterSlot { frame, remaining: 1, urgent: false, kind: RosterKind::Routine });
    }

    pub fn offer_roster_change(&mut self, frame: Vec<u8>) {
        self.roster =
            Some(RosterSlot { frame, remaining: 3, urgent: true, kind: RosterKind::Change });
    }

    pub fn offer_roster_intent(&mut self, frame: Vec<u8>) {
        self.roster =
            Some(RosterSlot { frame, remaining: 3, urgent: true, kind: RosterKind::Intent });
    }

    pub fn clear_roster(&mut self) {
        self.roster = None;
    }

    pub fn has_roster(&self) -> bool {
        self.roster.is_some()
    }

    pub fn defer_routine(&mut self, defer: bool) -> bool {
        let changed = self.defer_routine != defer;
        self.defer_routine = defer;
        changed
    }

    pub fn offer_route(&mut self, frame: Vec<u8>, until: MonoMs) {
        if let Some(existing) = &mut self.route {
            if existing.frame == frame {
                existing.until = until;
                return;
            }
        }
        self.route = Some(RouteSlot { frame, urgent: true, until, slot: 2 });
    }

    pub fn clear_route(&mut self) {
        self.route = None;
    }

    pub fn has_live_route(&self, now: MonoMs) -> bool {
        self.route.as_ref().is_some_and(|route| now <= route.until)
    }

    pub fn push(&mut self, to: Address, frame: Vec<u8>) {
        while self.waiting.len() + self.parts.len() >= MAX_LETTERS {
            if self.waiting.pop_front().is_none() {
                self.parts.pop_front();
                self.part_at = 0;
            }
        }
        self.waiting.push_back(Queued { to, frame });
    }

    pub fn note_source(&mut self, source: Address, mut ident: impl FnMut() -> Option<[u8; 8]>) {
        let waiting = std::mem::take(&mut self.waiting);
        for letter in waiting {
            let Some(id) = ident() else {
                self.waiting.push_back(letter);
                continue;
            };
            let parts = fragments(&letter.frame, source, letter.to, id);
            if !parts.is_empty() {
                self.repeat = None;
                self.parts.push_back(parts);
            }
        }
    }

    pub fn due(&mut self, now: MonoMs) -> Duty {
        if self.route.as_ref().is_some_and(|route| now.0 > route.until.0) {
            self.clear_route();
        }
        if self.repeat.as_ref().is_some_and(|repeat| now.0 > repeat.until.0) {
            self.repeat = None;
        }
        if let Some(bytes) = self.take_part(now) {
            return Duty::Publish(Item::Letter(bytes));
        }
        if self.busy() {
            return Duty::Hold;
        }
        if let Some(item) = self.take_idle(now) {
            return Duty::Publish(item);
        }
        if self.on_air.is_some_and(|at| now.saturating_since(at) >= AIR_MS) {
            self.on_air = None;
            return Duty::Release;
        }
        Duty::Hold
    }

    fn busy(&self) -> bool {
        !self.waiting.is_empty() || !self.parts.is_empty()
    }

    fn take_part(&mut self, now: MonoMs) -> Option<Vec<u8>> {
        if self.parts.is_empty() {
            return None;
        }
        if self.on_air.is_some_and(|at| now.saturating_since(at) < AIR_MS) {
            return None;
        }
        let letter = self.parts.front()?;
        if self.part_at >= letter.len() {
            self.parts.pop_front();
            self.part_at = 0;
            return self.take_part(now);
        }
        let part = letter[self.part_at].clone();
        self.part_at += 1;
        if self.part_at >= letter.len() {
            if let Some(parts) = self.parts.pop_front() {
                self.repeat = Some(RepeatSlot {
                    parts,
                    next: 0,
                    until: MonoMs(now.0.saturating_add(REPEAT_MS)),
                });
            }
            self.part_at = 0;
        }
        self.on_air = Some(now);
        Some(part)
    }

    fn take_repeat(&mut self, now: MonoMs) -> Option<Item> {
        if self.on_air.is_some_and(|at| now.saturating_since(at) < AIR_MS) {
            return None;
        }
        let repeat = self.repeat.as_mut()?;
        if repeat.parts.is_empty() {
            return None;
        }
        let part = repeat.parts[repeat.next % repeat.parts.len()].clone();
        repeat.next = (repeat.next + 1) % repeat.parts.len();
        self.on_air = Some(now);
        Some(Item::Letter(part))
    }

    fn take_idle(&mut self, now: MonoMs) -> Option<Item> {
        if self.on_air.is_some_and(|at| now.saturating_since(at) < AIR_MS) {
            return None;
        }
        if self.roster.as_ref().is_some_and(|r| r.urgent && r.kind == RosterKind::Intent) {
            return self.take_roster(now);
        }
        if let Some(route) = self.route.as_mut().filter(|r| r.urgent) {
            route.urgent = false;
            route.slot = 0;
            let bytes = route.frame.clone();
            self.on_air = Some(now);
            return Some(Item::Route(bytes));
        }
        if self.roster.as_ref().is_some_and(|r| r.urgent) {
            return self.take_roster(now);
        }
        if self.presence.as_ref().is_some_and(|p| p.urgent) && self.route.is_none() {
            return self.take_presence(now);
        }
        if self.activity.as_ref().is_some_and(|offer| offer.changed || !self.defer_routine) {
            let offer = self.activity.take().unwrap();
            self.on_air = Some(now);
            return Some(Item::Activity(offer.frame));
        }
        if self.defer_routine && self.route.is_none() {
            if self.roster.as_ref().is_some_and(|r| r.kind != RosterKind::Routine) {
                return self.take_roster(now);
            }
            return self.take_repeat(now);
        }
        if self.route.is_none() {
            if let Some(bytes) = self.pod_state.take() {
                self.on_air = Some(now);
                return Some(Item::PodState(bytes));
            }
        }
        if self.repeat.is_some() && self.route.is_none() {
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
        if let Some(route) = self.route.as_mut() {
            let slot = route.slot % 3;
            route.slot = route.slot.wrapping_add(1);
            let bytes = route.frame.clone();
            let announcement = match slot {
                0 => self.take_presence(now),
                1 => self.take_roster(now),
                _ => None,
            };
            if let Some(item) = announcement {
                return Some(item);
            }
            self.on_air = Some(now);
            return Some(Item::Route(bytes));
        }
        self.take_announcement(now)
    }

    fn take_announcement(&mut self, now: MonoMs) -> Option<Item> {
        let roster_first = self.roster_next && self.roster.is_some();
        if roster_first {
            return self.take_roster(now);
        }
        if let Some(item) = self.take_presence(now) {
            return Some(item);
        }
        self.take_roster(now)
    }

    fn take_presence(&mut self, now: MonoMs) -> Option<Item> {
        let slot = self.presence.take()?;
        self.roster_next = self.roster.is_some();
        self.on_air = Some(now);
        Some(Item::Presence(slot.frame))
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
        self.on_air = Some(now);
        Some(Item::Roster(bytes))
    }
}

impl Default for Schedule {
    fn default() -> Self {
        Self::new()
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
    fn connecting_releases_routine_airtime_and_resumes_with_latest_snapshots() {
        let mut schedule = Schedule::new();
        schedule.offer(vec![1]);
        assert_eq!(schedule.due(MonoMs(0)), Duty::Publish(Item::Presence(vec![1])));
        schedule.defer_routine(true);
        schedule.offer(vec![2]);
        schedule.offer_roster(vec![3]);
        schedule.offer_pod_state(vec![4]);
        assert_eq!(schedule.due(MonoMs(499)), Duty::Hold);
        assert_eq!(schedule.due(MonoMs(500)), Duty::Release);
        assert_eq!(schedule.due(MonoMs(1_000)), Duty::Hold);
        schedule.offer(vec![5]);
        schedule.offer_roster(vec![6]);
        schedule.offer_pod_state(vec![7]);
        assert_eq!(schedule.due(MonoMs(5_000)), Duty::Hold);
        schedule.defer_routine(false);
        assert_eq!(schedule.due(MonoMs(5_000)), Duty::Publish(Item::PodState(vec![7])));
        assert_eq!(schedule.due(MonoMs(5_500)), Duty::Publish(Item::Presence(vec![5])));
        assert_eq!(schedule.due(MonoMs(6_000)), Duty::Publish(Item::Roster(vec![6])));
        assert_eq!(schedule.due(MonoMs(6_500)), Duty::Release);
    }

    #[test]
    fn an_intent_roster_takes_the_slot_ahead_of_route_traffic_while_connecting() {
        let mut schedule = Schedule::new();
        schedule.defer_routine(true);
        schedule.offer_route(vec![9], MonoMs(10_000));
        schedule.offer_roster_intent(vec![7]);
        assert_eq!(schedule.due(MonoMs(0)), Duty::Publish(Item::Roster(vec![7])));
        assert_eq!(schedule.due(MonoMs(500)), Duty::Publish(Item::Route(vec![9])));
    }

    #[test]
    fn connecting_preserves_preferences_seat_change_bursts_and_handoff_authentication() {
        let mut schedule = Schedule::new();
        schedule.defer_routine(true);
        schedule.offer_pod_state(vec![1]);
        schedule.offer_handoff_presence(vec![2]);
        schedule.offer_roster_change(vec![3]);
        schedule.offer_activity(crate::fleet::activity::Offer { frame: vec![4], changed: true });
        assert_eq!(schedule.due(MonoMs(0)), Duty::Publish(Item::Roster(vec![3])));
        assert_eq!(schedule.due(MonoMs(500)), Duty::Publish(Item::Presence(vec![2])));
        assert_eq!(schedule.due(MonoMs(1_000)), Duty::Publish(Item::Activity(vec![4])));
        assert_eq!(schedule.due(MonoMs(1_500)), Duty::Publish(Item::Roster(vec![3])));
        assert_eq!(schedule.due(MonoMs(2_000)), Duty::Publish(Item::Roster(vec![3])));
        assert_eq!(schedule.due(MonoMs(2_500)), Duty::Release);
        // A live handoff retains its presence/roster/route rotation, including
        // the presence needed to authenticate a peer's routing packets.
        schedule.offer_route(vec![5], MonoMs(5_000));
        schedule.offer_handoff_presence(vec![6]);
        schedule.offer_roster(vec![7]);
        assert_eq!(schedule.due(MonoMs(3_000)), Duty::Publish(Item::Route(vec![5])));
        assert_eq!(schedule.due(MonoMs(3_500)), Duty::Publish(Item::Presence(vec![6])));
        assert_eq!(schedule.due(MonoMs(4_000)), Duty::Publish(Item::Roster(vec![7])));
        assert_eq!(schedule.due(MonoMs(4_500)), Duty::Publish(Item::Route(vec![5])));
        assert_eq!(schedule.due(MonoMs(5_001)), Duty::Release);
        assert_eq!(schedule.due(MonoMs(6_000)), Duty::Hold);
        schedule.defer_routine(false);
        assert_eq!(schedule.due(MonoMs(6_000)), Duty::Publish(Item::PodState(vec![1])));
    }

    #[test]
    fn connecting_defers_preference_refreshes_but_preserves_unsent_changes() {
        let offer = |byte, changed| super::super::activity::Offer { frame: vec![byte], changed };
        let mut schedule = Schedule::new();
        schedule.defer_routine(true);
        schedule.offer_activity(offer(1, true));
        schedule.offer_activity(offer(2, false));
        assert_eq!(schedule.due(MonoMs(0)), Duty::Publish(Item::Activity(vec![2])));
        assert_eq!(schedule.due(MonoMs(500)), Duty::Release);
        schedule.offer_activity(offer(3, false));
        assert_eq!(schedule.due(MonoMs(3_000)), Duty::Hold);
        schedule.offer_activity(offer(4, false));
        assert_eq!(schedule.due(MonoMs(6_000)), Duty::Hold);
        schedule.offer_activity(offer(5, true));
        assert_eq!(schedule.due(MonoMs(6_001)), Duty::Publish(Item::Activity(vec![5])));
        assert_eq!(schedule.due(MonoMs(6_501)), Duty::Release);
        schedule.offer_activity(offer(6, false));
        assert_eq!(schedule.due(MonoMs(9_001)), Duty::Hold);
        schedule.defer_routine(false);
        assert_eq!(schedule.due(MonoMs(9_002)), Duty::Publish(Item::Activity(vec![6])));
    }

    #[test]
    fn connecting_keeps_enrollment_fragments_and_retries_airing() {
        let mut schedule = Schedule::new();
        schedule.defer_routine(true);
        schedule.offer(vec![1]);
        let frame = vec![9; 200];
        schedule.push(addr(2), frame.clone());
        schedule.note_source(addr(1), || Some([5; 8]));
        let mut inbox = Inbox::new();
        for at in [0, 500, 1_000, 1_500] {
            let Duty::Publish(Item::Letter(bytes)) = schedule.due(MonoMs(at)) else {
                panic!("enrollment must still air during connection attempts");
            };
            let received = inbox.accept(&bytes, Some(addr(2)), MonoMs(at));
            if at == 500 {
                assert_eq!(received, Some((addr(1), frame.clone())));
            } else {
                assert_eq!(received, None);
            }
        }
        assert_eq!(schedule.due(MonoMs(121_000)), Duty::Release);
    }

    #[test]
    fn a_split_frame_returns_once_and_a_replay_does_not() {
        let frame = vec![7u8; 200];
        let parts = fragments(&frame, addr(1), addr(2), [9; 8]);
        assert_eq!(parts.len(), 2);
        let mut inbox = Inbox::new();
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
        assert!(Inbox::new().accept(&parts[0], Some(addr(4)), MonoMs(0)).is_none());
        parts[0][23] ^= 0xff;
        assert!(Inbox::new().accept(&parts[0], Some(addr(2)), MonoMs(0)).is_none());
        assert!(fragments(&vec![1u8; MAX_FRAME + 1], addr(1), addr(2), [0; 8]).is_empty());
    }

    #[test]
    fn a_letter_waits_for_the_source_address_and_then_airs_one_piece_at_a_time() {
        let frame = vec![9u8; 200];
        let mut schedule = Schedule::new();
        schedule.push(addr(2), frame.clone());
        assert!(matches!(schedule.due(MonoMs(0)), Duty::Hold));
        schedule.note_source(addr(1), || Some([5; 8]));
        let Duty::Publish(Item::Letter(first)) = schedule.due(MonoMs(0)) else {
            panic!("first fragment should air as soon as the source is known");
        };
        assert!(matches!(schedule.due(MonoMs(400)), Duty::Hold));
        let Duty::Publish(Item::Letter(second)) = schedule.due(MonoMs(500)) else {
            panic!("second fragment should wait 500 ms");
        };
        let mut inbox = Inbox::new();
        assert!(inbox.accept(&first, Some(addr(2)), MonoMs(0)).is_none());
        assert_eq!(inbox.accept(&second, Some(addr(2)), MonoMs(500)).unwrap(), (addr(1), frame));
        assert!(Inbox::new().accept(&first, Some(addr(3)), MonoMs(0)).is_none());
        assert!(matches!(schedule.due(MonoMs(500)), Duty::Hold));
        // The finished packet keeps cycling, as the previous daemon airs it,
        // until its lifetime ends or a newer letter replaces it.
        let Duty::Publish(Item::Letter(repeat_first)) = schedule.due(MonoMs(1_000)) else {
            panic!("finished letter should repeat its first fragment");
        };
        assert_eq!(repeat_first, first);
        let Duty::Publish(Item::Letter(repeat_second)) = schedule.due(MonoMs(1_500)) else {
            panic!("finished letter should repeat its second fragment");
        };
        assert_eq!(repeat_second, second);
        assert!(matches!(schedule.due(MonoMs(121_000)), Duty::Release));
    }

    #[test]
    fn a_letter_airs_before_a_presence_frame_that_is_waiting() {
        let mut schedule = Schedule::new();
        schedule.push(addr(2), vec![9u8; 200]);
        schedule.note_source(addr(1), || Some([5; 8]));
        schedule.offer(vec![2, 1, 2, 3]);
        assert!(matches!(
            schedule.due(MonoMs(0)),
            Duty::Publish(Item::Letter(bytes)) if bytes[0] == 1
        ));
        assert!(matches!(schedule.due(MonoMs(400)), Duty::Hold));
        assert!(matches!(
            schedule.due(MonoMs(500)),
            Duty::Publish(Item::Letter(bytes)) if bytes[0] == 1
        ));
        assert!(matches!(
            schedule.due(MonoMs(1_000)),
            Duty::Publish(Item::Presence(bytes)) if bytes == vec![2, 1, 2, 3]
        ));
        // Presence took its rotation slot; the repeated letter takes the next.
        assert!(matches!(
            schedule.due(MonoMs(1_500)),
            Duty::Publish(Item::Letter(bytes)) if bytes[0] == 1
        ));
    }

    #[test]
    fn a_newer_letter_replaces_the_repeating_packet() {
        let mut schedule = Schedule::new();
        schedule.push(addr(2), vec![9u8; 40]);
        schedule.note_source(addr(1), || Some([5; 8]));
        let Duty::Publish(Item::Letter(first_packet)) = schedule.due(MonoMs(0)) else {
            panic!("first packet should air");
        };
        assert!(matches!(schedule.due(MonoMs(500)), Duty::Publish(Item::Letter(_))));
        schedule.push(addr(2), vec![7u8; 40]);
        schedule.note_source(addr(1), || Some([6; 8]));
        let Duty::Publish(Item::Letter(next_packet)) = schedule.due(MonoMs(1_000)) else {
            panic!("newer packet should replace the repeat");
        };
        assert_ne!(next_packet, first_packet);
    }

    #[test]
    fn presence_and_roster_alternate_after_letters() {
        let mut schedule = Schedule::new();
        schedule.offer(vec![2]);
        schedule.offer_roster(vec![7]);
        assert!(
            matches!(schedule.due(MonoMs(0)), Duty::Publish(Item::Presence(bytes)) if bytes == vec![2])
        );
        assert!(
            matches!(schedule.due(MonoMs(500)), Duty::Publish(Item::Roster(bytes)) if bytes == vec![7])
        );
        assert!(matches!(schedule.due(MonoMs(1_000)), Duty::Release));
    }

    #[test]
    fn a_route_leaves_the_next_slot_for_presence() {
        let mut schedule = Schedule::new();
        schedule.offer(vec![2]);
        schedule.offer_route(vec![5], MonoMs(30_000));
        assert!(matches!(
            schedule.due(MonoMs(0)),
            Duty::Publish(Item::Route(bytes)) if bytes == vec![5]
        ));
        assert!(matches!(
            schedule.due(MonoMs(500)),
            Duty::Publish(Item::Presence(bytes)) if bytes == vec![2]
        ));
        assert!(matches!(
            schedule.due(MonoMs(1_000)),
            Duty::Publish(Item::Route(bytes)) if bytes == vec![5]
        ));
        // The request is still queued after presence has gone out.
        assert!(matches!(
            schedule.due(MonoMs(1_500)),
            Duty::Publish(Item::Route(bytes)) if bytes == vec![5]
        ));
    }

    #[test]
    fn a_changed_roster_gets_the_next_slot_and_repeats_between_route_messages() {
        let mut schedule = Schedule::new();
        schedule.offer_route(vec![5], MonoMs(30_000));
        schedule.due(MonoMs(0));
        schedule.offer(vec![2]);
        schedule.offer_roster_change(vec![7, 1]);
        assert!(matches!(schedule.due(MonoMs(499)), Duty::Hold));
        assert!(
            matches!(schedule.due(MonoMs(500)), Duty::Publish(Item::Roster(bytes)) if bytes == vec![7, 1])
        );
        let mut rosters = 1;
        let mut routes = 0;
        let mut presence = 0;
        for at in (1_000..=4_000).step_by(500) {
            match schedule.due(MonoMs(at)) {
                Duty::Publish(Item::Roster(bytes)) => {
                    assert_eq!(bytes, vec![7, 1]);
                    rosters += 1;
                }
                Duty::Publish(Item::Route(_)) => routes += 1,
                Duty::Publish(Item::Presence(_)) => presence += 1,
                _ => {}
            }
        }
        assert_eq!(rosters, 3);
        assert!(routes > 0);
        assert_eq!(presence, 1);
        schedule.offer_roster_change(vec![7, 2]);
        assert!(
            matches!(schedule.due(MonoMs(4_500)), Duty::Publish(Item::Roster(bytes)) if bytes == vec![7, 2])
        );
        schedule.offer_roster_change(vec![7]); // Disconnection supersedes the old burst.
        assert!(
            matches!(schedule.due(MonoMs(5_000)), Duty::Publish(Item::Roster(bytes)) if bytes == vec![7])
        );
    }

    #[test]
    fn roster_repeats_get_slots_even_with_continuous_presence_and_routing() {
        let mut schedule = Schedule::new();
        schedule.offer_route(vec![5], MonoMs(30_000));
        schedule.offer_roster_change(vec![7]);
        let mut rosters = Vec::new();
        let mut routes = Vec::new();
        let mut presence = Vec::new();
        for at in (0..=4_000).step_by(500) {
            // More presence than the daemon normally queues: it still must
            // not push roster repeats or connection confirmation out of line.
            schedule.offer_handoff_presence(vec![4]);
            schedule.offer_route(vec![5], MonoMs(30_000));
            match schedule.due(MonoMs(at)) {
                Duty::Publish(Item::Roster(_)) => rosters.push(at),
                Duty::Publish(Item::Route(_)) => routes.push(at),
                Duty::Publish(Item::Presence(_)) => presence.push(at),
                _ => panic!("a queued handoff needs a broadcast at each slot"),
            }
        }
        assert_eq!(rosters.len(), 3);
        assert_eq!(routes[0], 0);
        assert_eq!(rosters[0], 500);
        assert!(rosters[1] <= 1_500 && rosters[2] <= 3_000, "rosters: {rosters:?}");
        assert!(routes.len() >= 2 && presence.len() >= 2);
        // The one-off changed roster follows the first route immediately;
        // subsequent routing packets keep their ordinary rotation slots.
        assert!(routes[1] - routes[0] <= 2_000);
        assert!(routes[1..].windows(2).all(|pair| pair[1] - pair[0] <= 1_500));
        assert!(presence.windows(2).all(|pair| pair[1] - pair[0] <= 1_500));
    }

    #[test]
    fn a_new_admission_precedes_disconnection_roster_without_starving_it() {
        let mut schedule = Schedule::new();
        schedule.offer_route(vec![5, 1], MonoMs(30_000));
        assert!(matches!(schedule.due(MonoMs(0)), Duty::Publish(Item::Route(_))));
        schedule.offer_handoff_presence(vec![4]);
        schedule.offer_roster_change(vec![7]);
        schedule.offer_route(vec![5, 2], MonoMs(30_000));
        assert!(matches!(schedule.due(MonoMs(499)), Duty::Hold));
        assert!(matches!(schedule.due(MonoMs(500)),
            Duty::Publish(Item::Route(bytes)) if bytes == vec![5, 2]));
        // Repeated requests cause the helper to offer the same admission.
        // That must not jump ahead of the roster again.
        schedule.offer_route(vec![5, 2], MonoMs(30_000));
        assert!(matches!(schedule.due(MonoMs(1_000)), Duty::Publish(Item::Roster(_))));
        assert!(matches!(schedule.due(MonoMs(1_500)), Duty::Publish(Item::Presence(_))));
        schedule.offer_route(vec![5, 3], MonoMs(30_000));
        schedule.clear_route();
        assert!(matches!(schedule.due(MonoMs(2_000)), Duty::Publish(Item::Roster(_))));
    }

    #[test]
    fn expired_route_packets_stop_competing_with_rosters() {
        let mut schedule = Schedule::new();
        schedule.offer_route(vec![5], MonoMs(30_000));
        schedule.due(MonoMs(0));
        schedule.offer_route(vec![5], MonoMs(30_000));
        schedule.offer_roster(vec![7]);
        assert!(
            matches!(schedule.due(MonoMs(30_001)), Duty::Publish(Item::Roster(bytes)) if bytes == vec![7])
        );
        assert!(matches!(schedule.due(MonoMs(30_501)), Duty::Release));
    }
    #[test]
    fn telemetry_coalesces_and_waits_for_handoff_without_speeding_up_the_radio() {
        let mut schedule = Schedule::new();
        schedule.offer_pod_state(vec![10, 1]);
        schedule.offer_pod_state(vec![10, 2]);
        schedule.offer_route(vec![6], MonoMs(1500));
        assert_eq!(schedule.due(MonoMs(0)), Duty::Publish(Item::Route(vec![6])));
        assert_eq!(schedule.due(MonoMs(499)), Duty::Hold);
        assert_eq!(schedule.due(MonoMs(500)), Duty::Publish(Item::Route(vec![6])));
        schedule.offer_roster_change(vec![7]);
        assert_eq!(schedule.due(MonoMs(1000)), Duty::Publish(Item::Roster(vec![7])));
        assert_eq!(schedule.due(MonoMs(1600)), Duty::Publish(Item::PodState(vec![10, 2])));
        assert_eq!(schedule.due(MonoMs(1700)), Duty::Hold);
        schedule.offer_pod_state(vec![10, 3]);
        schedule.clear_pod_state();
        assert!(!matches!(schedule.due(MonoMs(2100)), Duty::Publish(Item::PodState(_))));
    }

    #[test]
    fn roster_change_clears_previous_intent_priority() {
        let mut schedule = Schedule::new();
        schedule.offer_roster_intent(vec![1]);
        schedule.offer_roster_change(vec![2]);
        schedule.offer_route(vec![9], MonoMs(10_000));
        assert_eq!(schedule.due(MonoMs(0)), Duty::Publish(Item::Route(vec![9])));
    }
}
