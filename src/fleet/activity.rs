use super::crypto::{address_at, fresh_within, open_fixed_frame, seal_frame, u64_be_at};
use super::presence::{FleetKeys, SKEW_MS};
use crate::types::{Address, MonoMs, UnixMs};

pub const VERSION: u8 = 9;
pub const REFRESH_MS: u64 = 3_000;
const DOMAIN: &[u8] = b"fleetpods-activity-v1";
const LIFETIME_MS: u64 = 15_000;
const SETTLE_MS: u64 = 2_000;
const MAGIC: &[u8] = b"FPAC1";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

#[derive(Default)]
pub struct Preference {
    record: Option<Record>,
    dirty: bool,
    offered_at: Option<MonoMs>,
    available_since: Option<MonoMs>,
    attempted: Option<Record>,
}

impl Preference {
    pub fn record(&self, fleet: [u8; 16], accessory: Address) -> Option<Record> {
        self.record.filter(|r| r.fleet == fleet && r.accessory == accessory)
    }

    pub fn note_local(&mut self, fleet: [u8; 16], accessory: Address, owner: Address, now: UnixMs) {
        let previous = self.record(fleet, accessory).map(|r| r.at.0).unwrap_or(0);
        let at = UnixMs(now.0.max(previous.saturating_add(1)));
        self.merge(Record { fleet, accessory, owner, at });
    }

    fn merge(&mut self, record: Record) -> bool {
        if self
            .record(record.fleet, record.accessory)
            .is_some_and(|old| (old.at, old.owner.bytes()) >= (record.at, record.owner.bytes()))
        {
            return false;
        }
        self.record = Some(record);
        self.dirty = true;
        self.offered_at = None;
        true
    }

    pub fn clear(&mut self) {
        *self = Self { dirty: true, ..Self::default() };
    }

    pub fn select_accessory(&mut self, accessory: Option<Address>) {
        if accessory.is_none() || self.record.is_some_and(|r| Some(r.accessory) != accessory) {
            self.clear();
        }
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
        let frame = seal_frame(VERSION, DOMAIN, &keys.id, &keys.key, &body)?;
        let changed = self.offered_at.is_none();
        self.offered_at = Some(now.mono);
        Some(Offer { frame, changed })
    }

    pub fn hear(
        &mut self,
        bytes: &[u8],
        keys: &FleetKeys,
        accessory: Address,
        now: UnixMs,
        member: impl Fn(Address) -> bool,
    ) -> bool {
        let Some(body) = open_fixed_frame(VERSION, 34, DOMAIN, &keys.id, &keys.key, bytes) else {
            return false;
        };
        let (Some(sender), Some(pods), Some(owner)) =
            (address_at(&body, 0), address_at(&body, 6), address_at(&body, 12))
        else {
            return false;
        };
        let (Some(at), Some(sent)) = (u64_be_at(&body, 18).map(UnixMs), u64_be_at(&body, 26))
        else {
            return false;
        };
        if pods != accessory
            || sender == pods
            || owner == pods
            || !member(sender)
            || !member(owner)
            || !fresh_within(UnixMs(sent), now, SKEW_MS, LIFETIME_MS, false)
            || at.0 == 0
            || at.0 > sent.saturating_add(SKEW_MS)
            || at.0 > now.0.saturating_add(SKEW_MS)
        {
            return false;
        }
        self.merge(Record { fleet: keys.id, accessory, owner, at })
    }

    pub fn take_save(&mut self) -> Option<Vec<u8>> {
        if !std::mem::take(&mut self.dirty) {
            return None;
        }
        let mut bytes = MAGIC.to_vec();
        if let Some(record) = self.record {
            bytes.extend(record.fleet);
            bytes.extend(record.accessory.bytes());
            bytes.extend(record.owner.bytes());
            bytes.extend(record.at.0.to_be_bytes());
        }
        Some(bytes)
    }

    pub fn restore(&mut self, bytes: &[u8]) {
        if bytes == MAGIC {
            *self = Self::default();
            return;
        }
        if bytes.len() != 41 || !bytes.starts_with(MAGIC) {
            return;
        }
        let (Some(accessory), Some(owner)) = (
            Address::new(bytes[21..27].try_into().unwrap()),
            Address::new(bytes[27..33].try_into().unwrap()),
        ) else {
            return;
        };
        let at = UnixMs(u64::from_be_bytes(bytes[33..41].try_into().unwrap()));
        if at.0 == 0 || accessory == owner {
            return;
        }
        self.record =
            Some(Record { fleet: bytes[5..21].try_into().unwrap(), accessory, owner, at });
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
        assert!(!p.hear(&bad, &keys(), addr(9), UnixMs(1_000), |_| true));
        assert!(!p.hear(
            &valid,
            &FleetKeys { id: [4; 16], key: [7; 32] },
            addr(9),
            UnixMs(1_000),
            |_| true
        ));
        assert!(!p.hear(&valid, &keys(), addr(8), UnixMs(1_000), |_| true));
        for excluded in [addr(1), addr(2)] {
            assert!(!p.hear(&valid, &keys(), addr(9), UnixMs(1_000), |a| a != excluded));
        }
        assert!(!p.hear(&valid, &keys(), addr(9), UnixMs(16_000), |_| true));
        assert!(!p.hear(&frame(2, 9_000, 9_000), &keys(), addr(9), UnixMs(1_000), |_| true));
        assert!(!p.hear(&frame(2, 9_000, 1_000), &keys(), addr(9), UnixMs(1_000), |_| true));
        assert!(p.record(keys().id, addr(9)).is_none());
    }
}
