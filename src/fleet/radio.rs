use super::crypto::Reader;
use crate::types::{Address, MonoMs};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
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
pub fn fragments(frame: &[u8], source: Address, target: Address, id: [u8; 8]) -> Vec<Vec<u8>> {
    let count = frame.len().div_ceil(CHUNK);
    ret!(frame.is_empty() || frame.len() > MAX_FRAME || count > MAX_PARTS, Vec::new());
    let digest = Sha256::digest(frame);
    frame
        .chunks(CHUNK)
        .enumerate()
        .map(|(p, c)| {
            [
                &[1][..],
                &source.bytes(),
                &target.bytes(),
                &id,
                &[p as u8, count as u8],
                &digest[..8],
                c,
            ]
            .concat()
        })
        .collect()
}
pub struct AssembledFrame {
    pub source: Address,
    pub msg_id: [u8; 8],
    pub payload: Vec<u8>,
}
type PendingKey = (Address, [u8; 8], [u8; 8], u8);
#[derive(Default)]
struct Assembly {
    parts: BTreeMap<u8, Vec<u8>>,
    seen: MonoMs,
}
#[derive(Default)]
pub struct Inbox {
    pending: BTreeMap<PendingKey, Assembly>,
    done: VecDeque<(Address, [u8; 8])>,
}
impl Inbox {
    pub fn accept(
        &mut self,
        data: &[u8],
        local: Option<Address>,
        now: MonoMs,
    ) -> Option<AssembledFrame> {
        self.pending.retain(|_, a| now.saturating_since(a.seen) <= EXPIRE_MS);
        ret!(data.len() <= HEADER || data.len() > HEADER + CHUNK, None);
        let mut r = Reader::new(data);
        ret!(r.u8()? != 1, None);
        let (local, source, target, msg_id) = (local?, r.addr()?, r.addr()?, r.take::<8>()?);
        ret!(target != local || source == local || self.done.contains(&(source, msg_id)), None);
        let (part, count, digest) = (r.u8()?, r.u8()?, r.take::<8>()?);
        ret!(count == 0 || usize::from(count) > MAX_PARTS || part >= count, None);
        let key = (source, msg_id, digest, count);
        if !self.pending.contains_key(&key) {
            super::crypto::cap_oldest(&mut self.pending, MAX_PENDING - 1, |a| a.seen);
        }
        let a = self.pending.entry(key).or_default();
        a.seen = now;
        a.parts.entry(part).or_insert_with(|| r.rest().to_vec());
        ret!(a.parts.len() != usize::from(count), None);
        let payload: Vec<u8> = self.pending.remove(&key)?.parts.into_values().flatten().collect();
        (!payload.is_empty()
            && payload.len() <= MAX_FRAME
            && Sha256::digest(&payload)[..8] == digest)
            .then_some(AssembledFrame { source, msg_id, payload })
    }
    pub fn confirm_done(&mut self, source: Address, msg_id: [u8; 8]) {
        self.pending.retain(|k, _| (k.0, k.1) != (source, msg_id));
        if !self.done.contains(&(source, msg_id)) {
            self.done.push_back((source, msg_id));
            if self.done.len() > MAX_DONE {
                self.done.pop_front();
            }
        }
    }
    pub fn progress_from(&self, source: Address) -> Option<(usize, usize)> {
        self.pending
            .iter()
            .filter(|(k, _)| k.0 == source && k.3 > 1)
            .max_by_key(|(_, a)| (a.seen, a.parts.len()))
            .map(|(k, a)| (a.parts.len(), usize::from(k.3)))
    }
}
struct LetterTx {
    to: Address,
    parts: Vec<Vec<u8>>,
    next: usize,
    kind: RepeatKind,
    until: Option<MonoMs>,
}
pub(crate) struct RouteSlot {
    frame: Vec<u8>,
    burst: u8,
    pub(crate) until: MonoMs,
}
#[derive(Default)]
pub struct Schedule {
    waiting: VecDeque<(Address, Vec<u8>, RepeatKind)>,
    parts: VecDeque<LetterTx>,
    repeats: VecDeque<LetterTx>,
    on_air: Option<MonoMs>,
    pub(crate) route: Option<RouteSlot>,
}
impl Schedule {
    pub fn offer_route(&mut self, frame: Vec<u8>, until: MonoMs) {
        if let Some(e) = self.route.as_mut().filter(|e| e.frame == frame) {
            e.until = until;
        } else {
            self.route = Some(RouteSlot { frame, burst: 0, until });
        }
    }
    pub fn prioritize_route(&mut self) {
        if let Some(r) = self.route.as_mut() {
            r.burst = 0;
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
        self.waiting.retain(|(to, _, k)| (*to, *k) != (peer, kind));
        self.parts.retain(|p| (p.to, p.kind) != (peer, kind));
        self.repeats.retain(|r| (r.to, r.kind) != (peer, kind));
    }
    pub fn stop_enrollment_repeat(&mut self) {
        self.repeats.retain(|r| r.kind != RepeatKind::Enrollment);
    }
    pub fn retire_all(&mut self) -> bool {
        std::mem::take(self).on_air.is_some()
    }
    pub fn outbound_progress(&self) -> Option<(usize, usize)> {
        if let Some(f) = self.parts.front() {
            return (f.parts.len() > 1).then_some((f.next, f.parts.len()));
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
            if parts.is_empty() {
                continue;
            }
            if kind == RepeatKind::Enrollment {
                self.repeats
                    .retain(|r| !matches!(r.kind, RepeatKind::Enrollment | RepeatKind::Terminal));
            } else if kind == RepeatKind::Terminal
                && !self.repeats.iter().any(|r| r.kind == RepeatKind::RosterSync)
            {
                self.repeats.retain(|r| r.kind != RepeatKind::Enrollment);
            }
            self.parts.push_back(LetterTx { to, parts, next: 0, kind, until: None });
        }
    }
    pub fn due(&mut self, now: MonoMs) -> Duty {
        self.route.take_if(|r| now.0 > r.until.0);
        self.repeats.retain(|r| r.until.is_some_and(|u| now.0 <= u.0));
        ret!(self.on_air.is_some_and(|at| now.saturating_since(at) < AIR_MS), Duty::Hold);
        if let Some(item) = self.take_part(now) {
            return Duty::Publish(item);
        }
        ret!(
            !self.waiting.is_empty()
                && !self.route.as_ref().is_some_and(|r| r.burst < ROUTE_DWELL_SLOTS),
            Duty::Hold
        );
        let next = if let Some(route) = self.route.as_mut() {
            route.burst = if route.burst < ROUTE_DWELL_SLOTS { route.burst + 1 } else { 0 };
            Some(Item::Route(route.frame.clone()))
        } else if let Some(mut r) = self.repeats.pop_front() {
            let part = r.parts[r.next % r.parts.len()].clone();
            r.next = (r.next + 1) % r.parts.len();
            self.repeats.push_back(r);
            Some(Item::Letter(part))
        } else {
            None
        };
        if let Some(item) = next {
            self.on_air = Some(now);
            Duty::Publish(item)
        } else if self.on_air.take().is_some() {
            Duty::Release
        } else {
            Duty::Hold
        }
    }
    fn take_part(&mut self, now: MonoMs) -> Option<Item> {
        let has_sync = self.repeats.iter().any(|r| r.kind == RepeatKind::RosterSync);
        let front = self.parts.front_mut()?;
        let part = front.parts[front.next].clone();
        front.next += 1;
        if front.next >= front.parts.len() {
            let mut l = self.parts.pop_front()?;
            let ttl = match l.kind {
                RepeatKind::Terminal if has_sync => None,
                RepeatKind::Enrollment => Some(REPEAT_MS),
                RepeatKind::Terminal => Some(TERMINAL_REPEAT_MS),
                RepeatKind::RosterSync => Some(ROSTER_SYNC_REPEAT_MS),
            };
            if let Some(ttl) = ttl {
                (l.next, l.until) = (0, Some(now.saturating_add(ttl)));
                self.repeats.retain(|r| (r.to, r.kind) != (l.to, l.kind));
                while self.repeats.len() >= MAX_REPEATS {
                    self.repeats.pop_front();
                }
                self.repeats.push_back(l);
            }
        }
        self.on_air = Some(now);
        Some(Item::Letter(part))
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    Letter(Vec<u8>),
    Route(Vec<u8>),
}
impl Item {
    pub fn into_bytes(self) -> Vec<u8> {
        match self {
            Self::Letter(b) | Self::Route(b) => b,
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
    fn addr(b: u8) -> Address {
        Address::new([b, 0, 0, 0, 0, 1]).unwrap()
    }
    fn enqueue(s: &mut Schedule, to: u8, body: Vec<u8>, kind: RepeatKind, id: u8) {
        s.push(addr(to), body, kind);
        s.note_source(addr(1), || Some([id; 8]));
    }
    fn is_letter(d: Duty) -> bool {
        matches!(d, Duty::Publish(Item::Letter(_)))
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
        let mut parts = fragments(b"pf1\n{}", addr(1), addr(2), [3; 8]);
        assert!(Inbox::default().accept(&parts[0], Some(addr(4)), MonoMs(0)).is_none());
        parts[0][23] ^= 0xff;
        assert!(Inbox::default().accept(&parts[0], Some(addr(2)), MonoMs(0)).is_none());
        assert!(fragments(&vec![1u8; MAX_FRAME + 1], addr(1), addr(2), [0; 8]).is_empty());
    }
    #[test]
    fn non_terminal_repeats_stop_immediately_and_terminal_repeats_expire_early() {
        let mut s = Schedule::default();
        enqueue(&mut s, 2, b"offer".to_vec(), RepeatKind::Enrollment, 1);
        assert!(is_letter(s.due(MonoMs(0))));
        s.stop_enrollment_repeat();
        assert_eq!((s.due(MonoMs(AIR_MS)), s.due(MonoMs(AIR_MS * 2))), (Duty::Release, Duty::Hold));
        enqueue(&mut s, 2, b"done".to_vec(), RepeatKind::Terminal, 2);
        assert!(is_letter(s.due(MonoMs(2_000))));
        s.stop_enrollment_repeat();
        assert!(is_letter(s.due(MonoMs(2_000 + AIR_MS))));
        assert_eq!(s.due(MonoMs(2_000 + TERMINAL_REPEAT_MS + 1)), Duty::Release);
        enqueue(&mut s, 3, vec![9u8; 200], RepeatKind::RosterSync, 3);
        assert!(is_letter(s.due(MonoMs(20_000))) && is_letter(s.due(MonoMs(20_000 + AIR_MS))));
        enqueue(&mut s, 2, b"dismiss".to_vec(), RepeatKind::Terminal, 4);
        s.stop_enrollment_repeat();
        assert!(is_letter(s.due(MonoMs(20_000 + AIR_MS * 2))));
        assert!(is_letter(s.due(MonoMs(20_000 + AIR_MS + TERMINAL_REPEAT_MS + 1_000))));
        assert_eq!(s.due(MonoMs(20_000 + AIR_MS + ROSTER_SYNC_REPEAT_MS + 1)), Duty::Release);
    }
    #[test]
    fn spoofed_fragment_with_mismatched_digest_does_not_evict_valid_assembly() {
        let frame = vec![7u8; 200];
        let parts = fragments(&frame, addr(1), addr(2), [9; 8]);
        let mut spoofed = parts[0].clone();
        spoofed[23] ^= 0xff;
        let mut inbox = Inbox::default();
        assert!(inbox.accept(&parts[0], Some(addr(2)), MonoMs(0)).is_none());
        assert!(inbox.accept(&spoofed, Some(addr(2)), MonoMs(5)).is_none());
        let got = inbox.accept(&parts[1], Some(addr(2)), MonoMs(10)).unwrap();
        assert_eq!((got.source, got.payload), (addr(1), frame));
        let mut s = Schedule::default();
        enqueue(&mut s, 2, vec![3u8; 300], RepeatKind::Enrollment, 4);
        for step in 0..3 {
            assert_eq!(s.outbound_progress(), Some((step, 3)));
            assert!(is_letter(s.due(MonoMs(AIR_MS * step as u64))));
        }
        assert_eq!(s.outbound_progress(), Some((3, 3)));
        s.stop_repeat();
        assert_eq!(s.outbound_progress(), None);
    }
    #[test]
    fn unauthenticated_garbage_cannot_poison_done_or_corrupt_live_assembly() {
        let frame = vec![7u8; 200];
        let parts = fragments(&frame, addr(1), addr(2), [9; 8]);
        let mut inbox = Inbox::default();
        assert!(inbox.accept(&parts[0], Some(addr(2)), MonoMs(0)).is_none());
        let garbage = fragments(b"garbage", addr(1), addr(2), [9; 8]);
        assert_eq!(
            inbox.accept(&garbage[0], Some(addr(2)), MonoMs(2)).unwrap().payload,
            b"garbage"
        );
        let mut corrupt = parts[0].clone();
        corrupt[HEADER] ^= 0xff;
        assert!(inbox.accept(&corrupt, Some(addr(2)), MonoMs(4)).is_none());
        let got = inbox.accept(&parts[1], Some(addr(2)), MonoMs(10)).unwrap();
        assert_eq!((got.source, got.payload), (addr(1), frame));
        inbox.confirm_done(got.source, got.msg_id);
        assert!(inbox.accept(&parts[1], Some(addr(2)), MonoMs(15)).is_none());
    }
    #[test]
    fn multi_peer_roster_sync_and_revoked_repeats_round_robin_without_clobbering() {
        let mut s = Schedule::default();
        s.push(addr(2), b"roster-sync-peer2".to_vec(), RepeatKind::RosterSync);
        s.push(addr(3), b"revoked-peer3".to_vec(), RepeatKind::RosterSync);
        s.note_source(addr(1), || Some([0x77; 8]));
        let (p2, p3) = (s.due(MonoMs(0)), s.due(MonoMs(AIR_MS)));
        assert!(is_letter(p2.clone()) && is_letter(p3.clone()) && p2 != p3);
        assert_eq!(
            (s.due(MonoMs(2 * AIR_MS)), s.due(MonoMs(3 * AIR_MS)), s.due(MonoMs(4 * AIR_MS))),
            (p2.clone(), p3.clone(), p2)
        );
        s.stop_repeat_for(addr(2), RepeatKind::RosterSync);
        assert_eq!(s.due(MonoMs(5 * AIR_MS)), p3);
        s.stop_repeat_for(addr(3), RepeatKind::RosterSync);
        assert_eq!(
            (s.due(MonoMs(6 * AIR_MS)), s.due(MonoMs(7 * AIR_MS))),
            (Duty::Release, Duty::Hold)
        );
    }
}
