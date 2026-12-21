use super::crypto::{fresh_within, Reader};
use super::presence::SKEW_MS;
use crate::types::{Address, MonoMs, UnixMs};
use std::collections::BTreeMap;
const LIFETIME_MS: u64 = 15_000;
const SETTLE_MS: u64 = 2_000;
const UNAVAILABLE_RESET_MS: u64 = 15_000;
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
    unavailable_since: Option<MonoMs>,
    attempted: Option<Record>,
}
type FloorMap = BTreeMap<([u8; 16], Address), UnixMs>;
fn parse_records(r: &mut Reader<'_>, n: usize) -> Option<(BTreeMap<Address, Record>, FloorMap)> {
    let (mut records, mut floors) = (BTreeMap::new(), BTreeMap::new());
    for _ in 0..n {
        let (fleet, accessory, owner, at) = (r.take::<16>()?, r.addr()?, r.addr()?, r.unix()?);
        if at.0 != 0 && accessory != owner {
            records.insert(accessory, Record { fleet, accessory, owner, at });
            floors.insert((fleet, accessory), at);
        }
    }
    Some((records, floors))
}
impl Preference {
    pub fn record(&self, fleet: [u8; 16], accessory: Address) -> Option<Record> {
        self.records.get(&accessory).copied().filter(|r| r.fleet == fleet)
    }
    fn raise_floor(&mut self, fleet: [u8; 16], accessory: Address, at: UnixMs) {
        self.floors.entry((fleet, accessory)).and_modify(|f| *f = (*f).max(at)).or_insert(at);
        super::crypto::cap_oldest(&mut self.floors, MAX_FLOORS, |&at| at);
    }
    pub fn note_local(&mut self, fleet: [u8; 16], acc: Address, owner: Address, now: UnixMs) {
        let prev = self
            .record(fleet, acc)
            .map(|r| r.at.0)
            .max(self.floors.get(&(fleet, acc)).map(|at| at.0))
            .unwrap_or(0);
        let at = UnixMs(now.0.max(prev.saturating_add(1)));
        self.merge(Record { fleet, accessory: acc, owner, at });
    }
    #[cfg(feature = "formal")]
    pub fn merge_record(&mut self, record: Record) -> bool {
        self.merge(record)
    }
    fn merge(&mut self, r: Record) -> bool {
        let floor = self.floors.get(&(r.fleet, r.accessory)).is_some_and(|&f| r.at <= f);
        let stale = self
            .record(r.fleet, r.accessory)
            .map_or(floor, |o| (o.at, o.owner.bytes()) >= (r.at, r.owner.bytes()));
        ret!(stale, false);
        self.records.insert(r.accessory, r);
        super::crypto::cap_oldest(&mut self.records, MAX_RECORDS, |r| r.at);
        self.raise_floor(r.fleet, r.accessory, r.at);
        self.dirty = true;
        true
    }
    pub fn clear(&mut self) {
        for (_, r) in std::mem::take(&mut self.records) {
            self.raise_floor(r.fleet, r.accessory, r.at);
        }
        let floors = std::mem::take(&mut self.floors);
        *self = Self { dirty: true, floors, ..Self::default() };
    }
    pub fn forget_owner(&mut self, owner: Address) {
        let removed: Vec<_> = self.records.values().copied().filter(|r| r.owner == owner).collect();
        ret!(removed.is_empty());
        for r in removed {
            self.records.remove(&r.accessory);
            self.raise_floor(r.fleet, r.accessory, r.at);
        }
        self.dirty = true;
        self.attempted.take_if(|r| r.owner == owner);
    }
    pub fn select_accessory(&mut self, _accessory: Option<Address>) {
        (self.available_since, self.unavailable_since, self.attempted) = (None, None, None);
    }
    pub fn mark_attempted(&mut self, record: Record) {
        self.attempted = Some(record);
    }
    pub fn observe_availability(&mut self, available: bool, now: MonoMs) {
        if available {
            self.unavailable_since = None;
            self.available_since.get_or_insert(now);
        } else {
            self.available_since = None;
            let since = *self.unavailable_since.get_or_insert(now);
            if now.saturating_since(since) >= UNAVAILABLE_RESET_MS {
                self.attempted = None;
            }
        }
    }
    pub fn take_wake(&mut self, record: Record, local: Address, now: MonoMs) -> bool {
        (record.owner == local
            && self.attempted != Some(record)
            && self.available_since.is_some_and(|at| now.saturating_since(at) >= SETTLE_MS))
        .then(|| self.attempted = Some(record))
        .is_some()
    }
    pub(crate) fn hear_beacon(
        &mut self,
        sent: UnixMs,
        r: Record,
        known: impl Fn(Address) -> bool,
        now: UnixMs,
        mem: impl Fn(Address) -> bool,
    ) -> bool {
        known(r.accessory)
            && r.owner != r.accessory
            && mem(r.owner)
            && fresh_within(sent, now, SKEW_MS, LIFETIME_MS, false)
            && r.at.0 != 0
            && r.at.0 <= sent.0.saturating_add(SKEW_MS)
            && r.at.0 <= now.0.saturating_add(SKEW_MS)
            && self.merge(r)
    }
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }
    pub fn take_save(&mut self) -> Option<Vec<u8>> {
        ret!(!std::mem::take(&mut self.dirty), None);
        let mut bytes = MAGIC_V2.to_vec();
        let (rc, fc) = (self.records.len().min(MAX_RECORDS), self.floors.len().min(MAX_FLOORS));
        bytes.push(rc as u8);
        for r in self.records.values().take(rc) {
            bytes.extend(r.fleet);
            bytes.extend(r.accessory.bytes());
            bytes.extend(r.owner.bytes());
            bytes.extend(r.at.0.to_be_bytes());
        }
        bytes.push(fc as u8);
        for (&(fleet, accessory), &at) in self.floors.iter().take(fc) {
            bytes.extend(fleet);
            bytes.extend(accessory.bytes());
            bytes.extend(at.0.to_be_bytes());
        }
        Some(bytes)
    }
    pub fn restore(&mut self, bytes: &[u8]) -> bool {
        let parsed = if let Some(rest) = bytes.strip_prefix(MAGIC_V2) {
            (|| -> Option<_> {
                let mut r = Reader::new(rest);
                let rc = r.u8().map(usize::from).filter(|&n| n <= MAX_RECORDS)?;
                let (records, mut floors) = parse_records(&mut r, rc)?;
                for _ in 0..r.u8().map(usize::from).filter(|&n| n <= MAX_FLOORS)? {
                    let (fleet, acc, at) = (r.take::<16>()?, r.addr()?, r.unix()?);
                    if at.0 != 0 {
                        floors.entry((fleet, acc)).and_modify(|p| *p = (*p).max(at)).or_insert(at);
                    }
                }
                r.finish().then_some((records, floors))
            })()
        } else if let Some(rest) = bytes.strip_prefix(MAGIC_V1) {
            if rest.is_empty() {
                *self = Self::default();
                return true;
            }
            (rest.len().is_multiple_of(36) && rest.len() / 36 <= MAX_RECORDS)
                .then(|| parse_records(&mut Reader::new(rest), rest.len() / 36))
                .flatten()
        } else {
            None
        };
        parsed.map(|(r, f)| (self.records, self.floors) = (r, f)).is_some()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::testutil::addr;
    fn rec(owner: u8, at: u64) -> Record {
        Record { fleet: [3; 16], accessory: addr(9), owner: addr(owner), at: UnixMs(at) }
    }
    fn hear(p: &mut Preference, record: Record, sent: u64, now: u64) -> bool {
        p.hear_beacon(UnixMs(sent), record, |a| a == addr(9), UnixMs(now), |_| true)
    }
    #[test]
    fn rejects_wrong_scope_nonmember_expired_and_future_reports() {
        let (valid, mut p) = (rec(2, 1_000), Preference::default());
        assert!(!p.hear_beacon(UnixMs(1_000), valid, |a| a == addr(8), UnixMs(1_000), |_| true));
        assert!(!p.hear_beacon(
            UnixMs(1_000),
            valid,
            |a| a == addr(9),
            UnixMs(1_000),
            |a| a != addr(2)
        ));
        assert!(!hear(&mut p, valid, 1_000, 16_000));
        assert!(
            !hear(&mut p, rec(2, 9_000), 9_000, 1_000)
                && !hear(&mut p, rec(2, 9_000), 1_000, 1_000)
        );
        assert!(p.record([3; 16], addr(9)).is_none());
    }
    #[test]
    fn rejects_replays_below_cleared_floor() {
        let (mut p, valid) = (Preference::default(), rec(2, 1_000));
        assert!(hear(&mut p, valid, 1_000, 1_000));
        p.clear();
        assert!(!hear(&mut p, valid, 1_500, 1_500));
        let mut restarted = Preference::default();
        restarted.restore(&p.take_save().unwrap());
        assert!(
            !hear(&mut restarted, valid, 1_500, 1_500)
                && hear(&mut restarted, rec(2, 2_000), 2_000, 2_000)
        );
    }
    #[test]
    fn switching_accessories_preserves_each_pairs_preference_and_round_trips() {
        let (mut p, pro, max) = (Preference::default(), addr(9), addr(10));
        p.note_local([3; 16], pro, addr(1), UnixMs(1_000));
        p.select_accessory(Some(max));
        p.note_local([3; 16], max, addr(2), UnixMs(2_000));
        p.select_accessory(Some(pro));
        let owners = |x: &Preference| {
            (x.record([3; 16], pro).map(|r| r.owner), x.record([3; 16], max).map(|r| r.owner))
        };
        assert_eq!(owners(&p), (Some(addr(1)), Some(addr(2))));
        let mut restored = Preference::default();
        restored.restore(&p.take_save().unwrap());
        assert_eq!(owners(&restored), (Some(addr(1)), Some(addr(2))));
    }
    #[test]
    fn transient_unavailability_does_not_reset_wake_attempt() {
        let mut p = Preference::default();
        p.note_local([3; 16], addr(9), addr(1), UnixMs(1_000));
        let r = p.record([3; 16], addr(9)).unwrap();
        p.mark_attempted(r);
        p.observe_availability(false, MonoMs(2_000));
        p.observe_availability(false, MonoMs(16_999));
        p.observe_availability(true, MonoMs(17_000));
        assert!(!p.take_wake(r, addr(1), MonoMs(20_000)));
        p.observe_availability(false, MonoMs(21_000));
        p.observe_availability(false, MonoMs(21_000 + UNAVAILABLE_RESET_MS));
        p.observe_availability(true, MonoMs(40_000));
        assert!(p.take_wake(r, addr(1), MonoMs(40_000 + SETTLE_MS)));
    }
}
