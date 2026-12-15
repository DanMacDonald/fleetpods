use std::collections::HashMap;

use super::crypto::{fresh_within, Reader};
use super::presence::SKEW_MS;
use crate::pods::reports::{Accessory, Placement, Pod, REPORT_TTL_MS};
use crate::types::{Address, Battery, Clock, Evidence, LidState, MonoMs, UnixMs};

pub const TTL_MS: u64 = 15_000;
pub(crate) const CHANGE_MS: u64 = 1_000;
pub(crate) const COMPACT_STATE_LEN: usize = 24;
const COMPACT_ABSENT: u16 = u16::MAX;
const COMPACT_AGE_UNIT_MS: u64 = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Reading<T> {
    value: T,
    observed: UnixMs,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct State {
    left: Option<Reading<Battery>>,
    right: Option<Reading<Battery>>,
    left_place: Option<Reading<Placement>>,
    right_place: Option<Reading<Placement>>,
    case: Option<Reading<Battery>>,
    lid: Option<Reading<LidState>>,
}

fn reading<T: Copy>(evidence: &Evidence<T>, now: Clock) -> Option<Reading<T>> {
    Some(Reading { value: *evidence.as_fresh()?, observed: now.unix_at(evidence.at()?) })
}

impl State {
    pub(crate) fn capture(direct: &Accessory, now: Clock) -> Self {
        let battery = |pod: &Evidence<Pod>| {
            reading(pod, now).map(|r| Reading { value: r.value.battery, observed: r.observed })
        };
        Self {
            left: battery(&direct.left),
            right: battery(&direct.right),
            left_place: reading(&direct.left_placement, now),
            right_place: reading(&direct.right_placement, now),
            case: reading(&direct.case_battery, now),
            lid: reading(&direct.lid.latest, now)
                .filter(|r| now.unix.0.saturating_sub(r.observed.0) <= REPORT_TTL_MS),
        }
    }
    pub(crate) fn same_values(&self, other: &Self) -> bool {
        self.left.map(|r| r.value) == other.left.map(|r| r.value)
            && self.right.map(|r| r.value) == other.right.map(|r| r.value)
            && self.left_place.map(|r| r.value) == other.left_place.map(|r| r.value)
            && self.right_place.map(|r| r.value) == other.right_place.map(|r| r.value)
            && self.case.map(|r| r.value) == other.case.map(|r| r.value)
            && self.lid.map(|r| r.value) == other.lid.map(|r| r.value)
    }
    pub(crate) fn encode_compact(&self, sent: UnixMs, out: &mut Vec<u8>) {
        fn push_compact<T>(
            bytes: &mut Vec<u8>,
            sent: UnixMs,
            r: Option<Reading<T>>,
            encode: impl Fn(T) -> [u8; 2],
        ) {
            let encoded = r.and_then(|r| {
                let age_ms = sent.0.saturating_sub(r.observed.0);
                let age_units = age_ms / COMPACT_AGE_UNIT_MS;
                let age = u16::try_from(age_units).ok().filter(|&u| u < COMPACT_ABSENT)?;
                Some((encode(r.value), age))
            });
            let (value, age) = encoded.unwrap_or(([255; 2], COMPACT_ABSENT));
            bytes.extend(value);
            bytes.extend(age.to_be_bytes());
        }
        let bat = |v: Battery| [v.level(), u8::from(v.charging)];
        let plc = |v: Placement| [v.in_ear.map_or(255, u8::from), v.in_case.map_or(255, u8::from)];
        push_compact(out, sent, self.left, bat);
        push_compact(out, sent, self.right, bat);
        push_compact(out, sent, self.left_place, plc);
        push_compact(out, sent, self.right_place, plc);
        push_compact(out, sent, self.case, bat);
        push_compact(out, sent, self.lid, |v| [v.wire() as u8, 255]);
    }
    pub(crate) fn decode_compact(r: &mut Reader<'_>, sent: UnixMs, now: UnixMs) -> Option<Self> {
        fn parse_compact<T>(
            r: &mut Reader<'_>,
            sent: UnixMs,
            now: UnixMs,
            decode: impl Fn([u8; 2]) -> Option<T>,
        ) -> Option<Option<Reading<T>>> {
            let value = r.take::<2>()?;
            let age = u16::from_be_bytes(r.take::<2>()?);
            if age == COMPACT_ABSENT {
                return (value == [255; 2]).then_some(None);
            }
            let at = sent.0.saturating_sub(u64::from(age) * COMPACT_AGE_UNIT_MS);
            if at == 0 || at > now.0.saturating_add(SKEW_MS) {
                return None;
            }
            Some(Some(Reading { value: decode(value)?, observed: UnixMs(at) }))
        }
        let cell = |v: [u8; 2]| (v[1] <= 1).then(|| Battery::new(v[0], v[1] == 1)).flatten();
        let bit = |v| match v {
            0 => Some(Some(false)),
            1 => Some(Some(true)),
            255 => Some(None),
            _ => None,
        };
        let place = |v: [u8; 2]| {
            Some(Placement { in_ear: bit(v[0])?, in_case: bit(v[1])?, from_control: false })
        };
        let lid = |v: [u8; 2]| match v {
            [0, 255] => Some(LidState::Open),
            [1, 255] => Some(LidState::Closed),
            _ => None,
        };
        Some(Self {
            left: parse_compact(r, sent, now, cell)?,
            right: parse_compact(r, sent, now, cell)?,
            left_place: parse_compact(r, sent, now, place)?,
            right_place: parse_compact(r, sent, now, place)?,
            case: parse_compact(r, sent, now, cell)?,
            lid: parse_compact(r, sent, now, lid)?,
        })
    }
    fn apply(&self, direct: &mut Accessory, linked: bool, now: Clock) -> Vec<&'static str> {
        let mut used = Vec::new();
        let later = |observed: UnixMs, prior: Option<MonoMs>| {
            !linked || prior.is_none_or(|at| observed > now.unix_at(at))
        };
        for (right, battery, placement, label) in [
            (false, self.left, self.left_place, "left"),
            (true, self.right, self.right_place, "right"),
        ] {
            let (slot, place_at) = if right {
                (&mut direct.right, direct.right_placement.at())
            } else {
                (&mut direct.left, direct.left_placement.at())
            };
            let pod_at = slot.at();
            let battery = battery.filter(|r| later(r.observed, pod_at));
            let placement = placement.filter(|r| later(r.observed, place_at));
            let held = slot.known().copied().filter(|_| linked);
            if let Some(r) = battery {
                *slot = Evidence::fresh(
                    Pod {
                        battery: r.value,
                        in_ear: placement.map_or(held.and_then(|p| p.in_ear), |p| p.value.in_ear),
                        in_case: placement
                            .map_or(held.and_then(|p| p.in_case), |p| p.value.in_case),
                    },
                    mono_at(now, r.observed),
                );
            } else if let (Some(p), Some(pod), Some(at)) = (placement, held, pod_at) {
                *slot = Evidence::fresh(
                    Pod { in_ear: p.value.in_ear, in_case: p.value.in_case, ..pod },
                    at,
                );
            }
            if let Some(r) = placement {
                direct.note_placement(
                    right,
                    r.value.in_ear,
                    r.value.in_case,
                    mono_at(now, r.observed),
                );
            }
            if battery.is_some() || placement.is_some() {
                used.push(label);
            }
        }
        let newer = |observed: UnixMs, prior: Option<MonoMs>| {
            now.unix.0.saturating_sub(observed.0) <= REPORT_TTL_MS
                && prior.is_none_or(|at| observed > now.unix_at(at))
        };
        if let Some(r) = self.case.filter(|r| newer(r.observed, direct.case_battery.at())) {
            direct.case_battery = Evidence::fresh(r.value, mono_at(now, r.observed));
            used.push("case");
        }
        if let Some(r) = self.lid.filter(|r| newer(r.observed, direct.lid.latest.at())) {
            direct.lid.observe(r.value, mono_at(now, r.observed));
            used.push("lid");
        }
        used
    }
}

fn mono_at(now: Clock, observed: UnixMs) -> MonoMs {
    MonoMs(now.mono.0.saturating_sub(now.unix.0.saturating_sub(observed.0)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identity {
    pub reporter: Address,
    pub accessory: Address,
    pub session: [u8; 16],
}

#[derive(Clone, Debug)]
pub struct Packet {
    pub identity: Identity,
    pub sequence: u64,
    pub sent: UnixMs,
    pub(crate) state: State,
}

const MAX_WATER: usize = 64;
type WaterKey = ([u8; 16], Address, Address);
type WaterMark = ([u8; 16], u64, UnixMs);

#[derive(Default)]
pub struct Sharing {
    scope: Option<([u8; 16], Address)>,
    received: HashMap<Address, (Packet, MonoMs)>,
    water: std::collections::BTreeMap<WaterKey, WaterMark>,
}

impl Sharing {
    pub fn scope(&mut self, scope: Option<([u8; 16], Address)>) {
        if self.scope != scope {
            self.scope = scope;
            self.received.clear();
        }
    }
    pub(crate) fn hear_packet(
        &mut self,
        packet: Packet,
        fleet_id: [u8; 16],
        accessory: Address,
        now: Clock,
        member: impl Fn(Address) -> bool,
        session_ok: impl Fn(Address, [u8; 16]) -> bool,
    ) -> Option<Address> {
        self.scope(Some((fleet_id, accessory)));
        self.received.retain(|reporter, _| member(*reporter));
        let id = packet.identity;
        if id.accessory != accessory
            || id.reporter == id.accessory
            || id.session == [0; 16]
            || packet.sequence == 0
            || !fresh_within(packet.sent, now.unix, SKEW_MS, TTL_MS, false)
            || !member(id.reporter)
            || !session_ok(id.reporter, id.session)
        {
            return None;
        }
        let water_key = (fleet_id, accessory, id.reporter);
        if let Some(&(old_session, old_seq, old_sent)) = self.water.get(&water_key) {
            let stale = packet.sent < old_sent
                || if id.session == old_session {
                    packet.sequence <= old_seq
                } else {
                    packet.sent == old_sent
                };
            if stale {
                return None;
            }
        }
        self.water.insert(water_key, (id.session, packet.sequence, packet.sent));
        super::crypto::cap_oldest(&mut self.water, MAX_WATER, |&(_, _, sent)| sent);
        self.received.insert(id.reporter, (packet, now.mono));
        Some(id.reporter)
    }
    pub fn current(&self, keys: [u8; 16], identity: Identity, now: Clock) -> Option<&Packet> {
        if self.scope != Some((keys, identity.accessory)) {
            return None;
        }
        let (packet, at) = self.received.get(&identity.reporter)?;
        (packet.identity == identity
            && fresh_within(packet.sent, now.unix, SKEW_MS, TTL_MS, false)
            && now.mono.saturating_since(*at) < TTL_MS)
            .then_some(packet)
    }
    pub fn project(
        packet: &Packet,
        direct: &Accessory,
        linked: bool,
        now: Clock,
    ) -> (Accessory, Vec<&'static str>) {
        let mut resolved = direct.clone();
        let used = packet.state.apply(&mut resolved, linked, now);
        (resolved, used)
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
    fn identity() -> Identity {
        Identity { reporter: addr(1), accessory: addr(9), session: [2; 16] }
    }
    fn clock(ms: u64) -> Clock {
        Clock::new(ms, ms + 1_000_000)
    }
    fn direct(now: Clock) -> Accessory {
        let mut a = Accessory::default();
        a.note_pod(
            false,
            Pod {
                battery: Battery::new(65, false).unwrap(),
                in_ear: Some(true),
                in_case: Some(false),
            },
            now.mono,
        );
        a.note_placement(true, None, Some(true), now.mono);
        a.case_battery = Evidence::fresh(Battery::new(80, true).unwrap(), now.mono);
        a.lid.observe(LidState::Open, now.mono);
        a
    }
    fn packet(now: Clock) -> Packet {
        Packet {
            identity: identity(),
            sequence: 1,
            sent: now.unix,
            state: State::capture(&direct(now), now),
        }
    }

    #[test]
    fn compact_state_rejects_invalid_values_and_future_readings() {
        let now = clock(1000);
        let state = State::capture(&direct(now), now);
        let mut buf = Vec::new();
        state.encode_compact(now.unix, &mut buf);
        assert_eq!(buf.len(), COMPACT_STATE_LEN);
        let decoded = State::decode_compact(&mut Reader::new(&buf), now.unix, now.unix).unwrap();
        let mut reencoded = Vec::new();
        decoded.encode_compact(now.unix, &mut reencoded);
        assert_eq!(reencoded, buf);
        for (offset, value) in [(0, 101), (1, 2), (8, 3), (20, 2), (21, 0)] {
            let mut invalid = buf.clone();
            invalid[offset] = value;
            assert!(
                State::decode_compact(&mut Reader::new(&invalid), now.unix, now.unix).is_none(),
                "offset {offset}"
            );
        }
        assert!(State::decode_compact(
            &mut Reader::new(&buf),
            UnixMs(now.unix.0 + SKEW_MS + 1),
            now.unix
        )
        .is_none());
    }

    #[test]
    fn membership_scope_replay_and_session_bound_the_cache() {
        let now = clock(1000);
        let p = packet(now);
        let mut sharing = Sharing::default();
        let hear = |s: &mut Sharing, pkt: Packet, at: Clock| {
            s.hear_packet(pkt, fleet_id(), addr(9), at, |_| true, |_, _| true)
        };
        assert!(sharing
            .hear_packet(p.clone(), fleet_id(), addr(8), now, |_| true, |_, _| true)
            .is_none());
        assert!(sharing
            .hear_packet(p.clone(), fleet_id(), addr(9), now, |_| false, |_, _| true)
            .is_none());
        assert!(sharing
            .hear_packet(p.clone(), fleet_id(), addr(9), now, |_| true, |_, _| false)
            .is_none());
        assert_eq!(hear(&mut sharing, p.clone(), now), Some(addr(1)));
        assert!(hear(&mut sharing, p.clone(), clock(1100)).is_none());
        assert!(sharing.current(fleet_id(), identity(), now).is_some());
        let id = Identity { session: [4; 16], ..identity() };
        assert!(sharing.current(fleet_id(), id, now).is_none());
        let newer = Packet { identity: id, sent: clock(1500).unix, ..p.clone() };
        assert!(hear(&mut sharing, newer.clone(), clock(1500)).is_some());
        assert!(hear(&mut sharing, p, clock(1600)).is_none());
        assert!(sharing.current(fleet_id(), id, clock(1500 + TTL_MS)).is_none());
        sharing.scope(None);
        assert!(sharing.current(fleet_id(), id, clock(1600)).is_none());
        assert!(hear(&mut sharing, newer, clock(1700)).is_none());
    }
}
