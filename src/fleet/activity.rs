use std::collections::BTreeMap;

use super::crypto::{fresh_within, FleetKeys, Reader};
use super::presence::SKEW_MS;
use crate::types::{Address, MonoMs, UnixMs};

pub const VERSION: u8 = 9;
pub const REFRESH_MS: u64 = 3_000;
const DOMAIN: &[u8] = b"fleetpods-activity-v1";
const LIFETIME_MS: u64 = 15_000;
const SETTLE_MS: u64 = 2_000;
const MAGIC: &[u8] = b"FPAC1";
const MAX_RECORDS: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Record {
    pub fleet: [u8; 16],
    pub accessory: Address,
    pub owner: Address,
    pub at: UnixMs,
}

pub struct Offer {
    pub frame: Vec<u8>,
    pub changed: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Preference {
    records: BTreeMap<Address, Record>,
    floors: BTreeMap<([u8; 16], Address), UnixMs>,
    dirty: bool,
    offered_at: Option<MonoMs>,
    available_since: Option<MonoMs>,
    attempted: Option<Record>,
}

impl Preference {
    pub fn record(&self, fleet: [u8; 16], accessory: Address) -> Option<Record> {
        self.records.get(&accessory).copied().filter(|r| r.fleet == fleet)
    }
    fn floor_for(&self, fleet: [u8; 16], accessory: Address) -> Option<UnixMs> {
        self.floors.get(&(fleet, accessory)).copied()
    }
    fn raise_floor(&mut self, fleet: [u8; 16], accessory: Address, at: UnixMs) {
        let next = self.floor_for(fleet, accessory).map_or(at, |f| f.max(at));
        self.floors.insert((fleet, accessory), next);
        while self.floors.len() > MAX_RECORDS * 2 {
            if let Some(oldest) = self.floors.iter().min_by_key(|(_, at)| **at).map(|(&k, _)| k) {
                self.floors.remove(&oldest);
            } else {
                break;
            }
        }
    }
    pub fn note_local(&mut self, fleet: [u8; 16], accessory: Address, owner: Address, now: UnixMs) {
        let previous = self
            .record(fleet, accessory)
            .map(|r| r.at.0)
            .max(self.floor_for(fleet, accessory).map(|at| at.0))
            .unwrap_or(0);
        let at = UnixMs(now.0.max(previous.saturating_add(1)));
        self.merge(Record { fleet, accessory, owner, at });
    }
    #[cfg(feature = "formal")]
    pub fn merge_record(&mut self, record: Record) -> bool {
        self.merge(record)
    }
    fn merge(&mut self, record: Record) -> bool {
        if self.floor_for(record.fleet, record.accessory).is_some_and(|floor| {
            record.at <= floor && self.record(record.fleet, record.accessory).is_none()
        }) {
            return false;
        }
        if self
            .record(record.fleet, record.accessory)
            .is_some_and(|old| (old.at, old.owner.bytes()) >= (record.at, record.owner.bytes()))
        {
            return false;
        }
        self.records.insert(record.accessory, record);
        while self.records.len() > MAX_RECORDS {
            if let Some(oldest) = self.records.iter().min_by_key(|(_, r)| r.at).map(|(&a, _)| a) {
                self.records.remove(&oldest);
            } else {
                break;
            }
        }
        self.raise_floor(record.fleet, record.accessory, record.at);
        self.dirty = true;
        self.offered_at = None;
        true
    }
    pub fn clear(&mut self) {
        let records = std::mem::take(&mut self.records);
        for (_, r) in records {
            self.raise_floor(r.fleet, r.accessory, r.at);
        }
        let floors = std::mem::take(&mut self.floors);
        *self = Self { dirty: true, floors, ..Self::default() };
    }
    pub fn forget_owner(&mut self, owner: Address) {
        let removed: Vec<Record> =
            self.records.values().copied().filter(|r| r.owner == owner).collect();
        if removed.is_empty() {
            return;
        }
        for r in removed {
            self.records.remove(&r.accessory);
            self.raise_floor(r.fleet, r.accessory, r.at);
        }
        self.dirty = true;
        self.offered_at = None;
        if self.attempted.is_some_and(|r| r.owner == owner) {
            self.attempted = None;
        }
    }
    pub fn select_accessory(&mut self, _accessory: Option<Address>) {
        self.available_since = None;
        self.attempted = None;
        self.offered_at = None;
    }
    pub fn observe_availability(&mut self, available: bool, now: MonoMs) {
        if available {
            self.available_since.get_or_insert(now);
        } else {
            self.available_since = None;
            self.attempted = None;
        }
    }
    pub fn take_wake(&mut self, record: Record, local: Address, now: MonoMs) -> bool {
        if record.owner != local
            || self.attempted == Some(record)
            || self.available_since.is_none_or(|at| now.saturating_since(at) < SETTLE_MS)
        {
            return false;
        }
        self.attempted = Some(record);
        true
    }
    pub fn offer(
        &mut self,
        record: Record,
        sender: Address,
        now: crate::types::Clock,
        keys: &FleetKeys,
    ) -> Option<Offer> {
        if self.offered_at.is_some_and(|at| now.mono.saturating_since(at) < REFRESH_MS) {
            return None;
        }
        let mut body = Vec::new();
        body.extend(sender.bytes());
        body.extend(record.accessory.bytes());
        body.extend(record.owner.bytes());
        body.extend(record.at.0.to_be_bytes());
        body.extend(now.unix.0.to_be_bytes());
        let frame = keys.seal(VERSION, DOMAIN, &body)?;
        let changed = self.offered_at.is_none();
        self.offered_at = Some(now.mono);
        Some(Offer { frame, changed })
    }
    pub fn hear(
        &mut self,
        bytes: &[u8],
        keys: &FleetKeys,
        known_accessory: impl Fn(Address) -> bool,
        local: Option<Address>,
        now: UnixMs,
        member: impl Fn(Address) -> bool,
    ) -> bool {
        let parse = || -> Option<Record> {
            let body = keys.open_fixed(VERSION, 34, DOMAIN, bytes)?;
            let mut r = Reader::new(&body);
            let (sender, pods, owner, at, sent) =
                (r.addr()?, r.addr()?, r.addr()?, r.unix()?, r.unix()?);
            (Some(sender) != local
                && known_accessory(pods)
                && sender != pods
                && owner != pods
                && member(sender)
                && member(owner)
                && fresh_within(sent, now, SKEW_MS, LIFETIME_MS, false)
                && at.0 != 0
                && at.0 <= sent.0.saturating_add(SKEW_MS)
                && at.0 <= now.0.saturating_add(SKEW_MS))
            .then_some(Record { fleet: keys.id, accessory: pods, owner, at })
        };
        parse().is_some_and(|record| self.merge(record))
    }
    pub fn take_save(&mut self) -> Option<Vec<u8>> {
        if !std::mem::take(&mut self.dirty) {
            return None;
        }
        let mut bytes = MAGIC.to_vec();
        for record in self.records.values() {
            bytes.extend(record.fleet);
            bytes.extend(record.accessory.bytes());
            bytes.extend(record.owner.bytes());
            bytes.extend(record.at.0.to_be_bytes());
        }
        Some(bytes)
    }
    pub fn restore(&mut self, bytes: &[u8]) {
        let Some(rest) = bytes.strip_prefix(MAGIC) else { return };
        if rest.is_empty() {
            *self = Self::default();
            return;
        }
        let (chunks, rem) = rest.as_chunks::<36>();
        if !rem.is_empty() || chunks.len() > MAX_RECORDS {
            return;
        }
        let mut parsed = BTreeMap::new();
        for chunk in chunks {
            let mut r = Reader::new(chunk);
            let (Some(fleet), Some(accessory), Some(owner), Some(at)) =
                (r.take::<16>(), r.addr(), r.addr(), r.unix())
            else {
                return;
            };
            if at.0 != 0 && accessory != owner {
                parsed.insert(accessory, Record { fleet, accessory, owner, at });
            }
        }
        self.records = parsed;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Clock;

    fn addr(n: u8) -> Address {
        Address::new([2, 0, 0, 0, 0, n]).unwrap()
    }
    fn keys() -> FleetKeys {
        FleetKeys { id: [3; 16], key: [7; 32] }
    }
    fn frame(owner: u8, at: u64, sent: u64) -> Vec<u8> {
        let mut p = Preference::default();
        p.note_local(keys().id, addr(9), addr(owner), UnixMs(at));
        let r = p.record(keys().id, addr(9)).unwrap();
        p.offer(r, addr(1), Clock::new(sent, sent), &keys()).unwrap().frame
    }

    #[test]
    fn rejects_unauthenticated_wrong_scope_nonmember_expired_and_future_reports() {
        let valid = frame(2, 1_000, 1_000);
        let mut p = Preference::default();
        let mut bad = valid.clone();
        bad[20] ^= 1;
        assert!(!p.hear(&bad, &keys(), |a| a == addr(9), Some(addr(2)), UnixMs(1_000), |_| true));
        assert!(!p.hear(
            &valid,
            &FleetKeys { id: [4; 16], key: [7; 32] },
            |a| a == addr(9),
            Some(addr(2)),
            UnixMs(1_000),
            |_| true
        ));
        assert!(!p.hear(&valid, &keys(), |a| a == addr(8), Some(addr(2)), UnixMs(1_000), |_| true));
        for excluded in [addr(1), addr(2)] {
            assert!(!p.hear(
                &valid,
                &keys(),
                |a| a == addr(9),
                Some(addr(3)),
                UnixMs(1_000),
                |a| a != excluded
            ));
        }
        assert!(!p.hear(
            &valid,
            &keys(),
            |a| a == addr(9),
            Some(addr(2)),
            UnixMs(16_000),
            |_| true
        ));
        assert!(!p.hear(
            &frame(2, 9_000, 9_000),
            &keys(),
            |a| a == addr(9),
            Some(addr(2)),
            UnixMs(1_000),
            |_| true
        ));
        assert!(!p.hear(
            &frame(2, 9_000, 1_000),
            &keys(),
            |a| a == addr(9),
            Some(addr(2)),
            UnixMs(1_000),
            |_| true
        ));
        assert!(p.record(keys().id, addr(9)).is_none());
    }

    #[test]
    fn rejects_self_sender_and_replays_below_cleared_floor() {
        let mut p = Preference::default();
        let valid = frame(2, 1_000, 1_000);
        // Self-sender (addr(1)) is rejected.
        assert!(!p.hear(&valid, &keys(), |a| a == addr(9), Some(addr(1)), UnixMs(1_000), |_| true));
        // Another peer accepts it, then clears; replaying the old timestamp is rejected.
        assert!(p.hear(&valid, &keys(), |a| a == addr(9), Some(addr(2)), UnixMs(1_000), |_| true));
        p.clear();
        assert!(!p.hear(&valid, &keys(), |a| a == addr(9), Some(addr(2)), UnixMs(1_500), |_| true));
        // Strictly newer timestamp is accepted.
        let newer = frame(2, 2_000, 2_000);
        assert!(p.hear(&newer, &keys(), |a| a == addr(9), Some(addr(2)), UnixMs(2_000), |_| true));
    }

    #[test]
    fn switching_accessories_preserves_each_pairs_preference_and_round_trips() {
        let mut p = Preference::default();
        let (pro, max) = (addr(9), addr(10));
        p.note_local(keys().id, pro, addr(1), UnixMs(1_000));
        p.select_accessory(Some(max));
        p.note_local(keys().id, max, addr(2), UnixMs(2_000));
        p.select_accessory(Some(pro));
        assert_eq!(p.record(keys().id, pro).map(|r| r.owner), Some(addr(1)));
        assert_eq!(p.record(keys().id, max).map(|r| r.owner), Some(addr(2)));
        let saved = p.take_save().unwrap();
        let mut restored = Preference::default();
        restored.restore(&saved);
        assert_eq!(restored.record(keys().id, pro).map(|r| r.owner), Some(addr(1)));
        assert_eq!(restored.record(keys().id, max).map(|r| r.owner), Some(addr(2)));
    }
}
