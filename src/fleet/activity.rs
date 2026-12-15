use std::collections::BTreeMap;

use super::crypto::{fresh_within, Reader};
use super::presence::SKEW_MS;
use crate::types::{Address, MonoMs, UnixMs};

const LIFETIME_MS: u64 = 15_000;
const SETTLE_MS: u64 = 2_000;
const MAGIC_V1: &[u8] = b"FPAC1";
const MAGIC_V2: &[u8] = b"FPAC2";
const MAX_RECORDS: usize = 16;
const MAX_FLOORS: usize = MAX_RECORDS * 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Record {
    pub fleet: [u8; 16],
    pub accessory: Address,
    pub owner: Address,
    pub at: UnixMs,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Preference {
    records: BTreeMap<Address, Record>,
    floors: BTreeMap<([u8; 16], Address), UnixMs>,
    dirty: bool,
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
        super::crypto::cap_oldest(&mut self.floors, MAX_RECORDS * 2, |&at| at);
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
        super::crypto::cap_oldest(&mut self.records, MAX_RECORDS, |r| r.at);
        self.raise_floor(record.fleet, record.accessory, record.at);
        self.dirty = true;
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
        if self.attempted.is_some_and(|r| r.owner == owner) {
            self.attempted = None;
        }
    }
    pub fn select_accessory(&mut self, _accessory: Option<Address>) {
        self.available_since = None;
        self.attempted = None;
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
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn hear_beacon(
        &mut self,
        sender: Address,
        session: [u8; 16],
        sent: UnixMs,
        record: Record,
        known_accessory: impl Fn(Address) -> bool,
        local: Option<Address>,
        now: UnixMs,
        member: impl Fn(Address) -> bool,
        session_ok: impl Fn(Address, [u8; 16]) -> bool,
    ) -> bool {
        let valid = Some(sender) != local
            && session != [0; 16]
            && known_accessory(record.accessory)
            && sender != record.accessory
            && record.owner != record.accessory
            && member(sender)
            && member(record.owner)
            && session_ok(sender, session)
            && fresh_within(sent, now, SKEW_MS, LIFETIME_MS, false)
            && record.at.0 != 0
            && record.at.0 <= sent.0.saturating_add(SKEW_MS)
            && record.at.0 <= now.0.saturating_add(SKEW_MS);
        valid && self.merge(record)
    }
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }
    pub fn take_save(&mut self) -> Option<Vec<u8>> {
        if !std::mem::take(&mut self.dirty) {
            return None;
        }
        let mut bytes = MAGIC_V2.to_vec();
        let rec_count = self.records.len().min(MAX_RECORDS);
        bytes.push(rec_count as u8);
        for record in self.records.values().take(rec_count) {
            bytes.extend(record.fleet);
            bytes.extend(record.accessory.bytes());
            bytes.extend(record.owner.bytes());
            bytes.extend(record.at.0.to_be_bytes());
        }
        let floor_count = self.floors.len().min(MAX_FLOORS);
        bytes.push(floor_count as u8);
        for (&(fleet, accessory), &at) in self.floors.iter().take(floor_count) {
            bytes.extend(fleet);
            bytes.extend(accessory.bytes());
            bytes.extend(at.0.to_be_bytes());
        }
        Some(bytes)
    }
    pub fn restore(&mut self, bytes: &[u8]) -> bool {
        if let Some(rest) = bytes.strip_prefix(MAGIC_V2) {
            let mut r = Reader::new(rest);
            let Some(rec_count) = r.u8().map(usize::from).filter(|&n| n <= MAX_RECORDS) else {
                return false;
            };
            let mut parsed = BTreeMap::new();
            let mut floors = BTreeMap::new();
            for _ in 0..rec_count {
                let (Some(fleet), Some(accessory), Some(owner), Some(at)) =
                    (r.take::<16>(), r.addr(), r.addr(), r.unix())
                else {
                    return false;
                };
                if at.0 != 0 && accessory != owner {
                    parsed.insert(accessory, Record { fleet, accessory, owner, at });
                    floors.insert((fleet, accessory), at);
                }
            }
            let Some(floor_count) = r.u8().map(usize::from).filter(|&n| n <= MAX_FLOORS) else {
                return false;
            };
            for _ in 0..floor_count {
                let (Some(fleet), Some(accessory), Some(at)) = (r.take::<16>(), r.addr(), r.unix())
                else {
                    return false;
                };
                if at.0 != 0 {
                    floors
                        .entry((fleet, accessory))
                        .and_modify(|prev: &mut UnixMs| *prev = (*prev).max(at))
                        .or_insert(at);
                }
            }
            if !r.rest().is_empty() {
                return false;
            }
            self.records = parsed;
            self.floors = floors;
            return true;
        }
        let Some(rest) = bytes.strip_prefix(MAGIC_V1) else { return false };
        if rest.is_empty() {
            *self = Self::default();
            return true;
        }
        let (chunks, rem) = rest.as_chunks::<36>();
        if !rem.is_empty() || chunks.len() > MAX_RECORDS {
            return false;
        }
        let mut parsed = BTreeMap::new();
        let mut floors = BTreeMap::new();
        for chunk in chunks {
            let mut r = Reader::new(chunk);
            let (Some(fleet), Some(accessory), Some(owner), Some(at)) =
                (r.take::<16>(), r.addr(), r.addr(), r.unix())
            else {
                return false;
            };
            if at.0 != 0 && accessory != owner {
                parsed.insert(accessory, Record { fleet, accessory, owner, at });
                floors.insert((fleet, accessory), at);
            }
        }
        self.records = parsed;
        self.floors = floors;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(n: u8) -> Address {
        Address::new([2, 0, 0, 0, 0, n]).unwrap()
    }
    fn fleet_id() -> [u8; 16] {
        [3; 16]
    }
    fn rec(owner: u8, at: u64) -> Record {
        Record { fleet: fleet_id(), accessory: addr(9), owner: addr(owner), at: UnixMs(at) }
    }
    fn hear(p: &mut Preference, record: Record, sent: u64, now: u64) -> bool {
        p.hear_beacon(
            addr(1),
            [4; 16],
            UnixMs(sent),
            record,
            |a| a == addr(9),
            Some(addr(2)),
            UnixMs(now),
            |_| true,
            |_, _| true,
        )
    }

    #[test]
    fn rejects_wrong_scope_nonmember_expired_and_future_reports() {
        let valid = rec(2, 1_000);
        let mut p = Preference::default();
        assert!(!p.hear_beacon(
            addr(1),
            [4; 16],
            UnixMs(1_000),
            valid,
            |a| a == addr(8),
            Some(addr(2)),
            UnixMs(1_000),
            |_| true,
            |_, _| true,
        ));
        for excluded in [addr(1), addr(2)] {
            assert!(!p.hear_beacon(
                addr(1),
                [4; 16],
                UnixMs(1_000),
                valid,
                |a| a == addr(9),
                Some(addr(3)),
                UnixMs(1_000),
                |a| a != excluded,
                |_, _| true,
            ));
        }
        assert!(!p.hear_beacon(
            addr(1),
            [4; 16],
            UnixMs(1_000),
            valid,
            |a| a == addr(9),
            Some(addr(2)),
            UnixMs(1_000),
            |_| true,
            |_, _| false,
        ));
        assert!(!hear(&mut p, valid, 1_000, 16_000));
        assert!(!hear(&mut p, rec(2, 9_000), 9_000, 1_000));
        assert!(!hear(&mut p, rec(2, 9_000), 1_000, 1_000));
        assert!(p.record(fleet_id(), addr(9)).is_none());
    }

    #[test]
    fn rejects_self_sender_and_replays_below_cleared_floor() {
        let mut p = Preference::default();
        let valid = rec(2, 1_000);
        assert!(!p.hear_beacon(
            addr(1),
            [4; 16],
            UnixMs(1_000),
            valid,
            |a| a == addr(9),
            Some(addr(1)),
            UnixMs(1_000),
            |_| true,
            |_, _| true,
        ));
        assert!(hear(&mut p, valid, 1_000, 1_000));
        p.clear();
        assert!(!hear(&mut p, valid, 1_500, 1_500));
        let saved = p.take_save().unwrap();
        let mut restarted = Preference::default();
        restarted.restore(&saved);
        assert!(!hear(&mut restarted, valid, 1_500, 1_500));
        assert!(hear(&mut restarted, rec(2, 2_000), 2_000, 2_000));
    }

    #[test]
    fn switching_accessories_preserves_each_pairs_preference_and_round_trips() {
        let mut p = Preference::default();
        let (pro, max) = (addr(9), addr(10));
        p.note_local(fleet_id(), pro, addr(1), UnixMs(1_000));
        p.select_accessory(Some(max));
        p.note_local(fleet_id(), max, addr(2), UnixMs(2_000));
        p.select_accessory(Some(pro));
        assert_eq!(p.record(fleet_id(), pro).map(|r| r.owner), Some(addr(1)));
        assert_eq!(p.record(fleet_id(), max).map(|r| r.owner), Some(addr(2)));
        let saved = p.take_save().unwrap();
        let mut restored = Preference::default();
        restored.restore(&saved);
        assert_eq!(restored.record(fleet_id(), pro).map(|r| r.owner), Some(addr(1)));
        assert_eq!(restored.record(fleet_id(), max).map(|r| r.owner), Some(addr(2)));
    }
}
