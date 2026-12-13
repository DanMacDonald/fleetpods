use std::collections::HashMap;

use super::crypto::{fresh_within, FleetKeys, Reader};
use super::presence::SKEW_MS;
use crate::pods::reports::{Accessory, Placement, Pod, REPORT_TTL_MS};
use crate::types::{Address, Battery, Clock, Evidence, LidState, MonoMs, UnixMs};

pub const VERSION: u8 = 10;
pub const TTL_MS: u64 = 10_000;
const REFRESH_MS: u64 = 3_000;
const CHANGE_MS: u64 = 1_000;
const DOMAIN: &[u8] = b"fleetpods-pod-state-v1";
const BODY_LEN: usize = 104;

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
    fn capture(direct: &Accessory, now: Clock) -> Self {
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
    fn same_values(&self, other: &Self) -> bool {
        self.left.map(|r| r.value) == other.left.map(|r| r.value)
            && self.right.map(|r| r.value) == other.right.map(|r| r.value)
            && self.left_place.map(|r| r.value) == other.left_place.map(|r| r.value)
            && self.right_place.map(|r| r.value) == other.right_place.map(|r| r.value)
            && self.case.map(|r| r.value) == other.case.map(|r| r.value)
            && self.lid.map(|r| r.value) == other.lid.map(|r| r.value)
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
    state: State,
}

fn push<T>(bytes: &mut Vec<u8>, r: Option<Reading<T>>, encode: impl Fn(T) -> [u8; 2]) {
    let (value, at) = r.map(|r| (encode(r.value), r.observed.0)).unwrap_or(([255; 2], 0));
    bytes.extend(value);
    bytes.extend(at.to_be_bytes());
}

fn seal(packet: &Packet, keys: &FleetKeys) -> Option<Vec<u8>> {
    let mut body = Vec::with_capacity(BODY_LEN);
    body.extend(packet.identity.reporter.bytes());
    body.extend(packet.identity.accessory.bytes());
    body.extend(packet.identity.session);
    body.extend(packet.sequence.to_be_bytes());
    body.extend(packet.sent.0.to_be_bytes());
    let s = packet.state;
    let bat = |v: Battery| [v.level(), u8::from(v.charging)];
    let plc = |v: Placement| [v.in_ear.map_or(255, u8::from), v.in_case.map_or(255, u8::from)];
    push(&mut body, s.left, bat);
    push(&mut body, s.right, bat);
    push(&mut body, s.left_place, plc);
    push(&mut body, s.right_place, plc);
    push(&mut body, s.case, bat);
    push(&mut body, s.lid, |v| [v.wire() as u8, 255]);
    keys.seal(VERSION, DOMAIN, &body)
}

fn parse_reading<T>(
    r: &mut Reader<'_>,
    sent: UnixMs,
    now: UnixMs,
    decode: impl Fn([u8; 2]) -> Option<T>,
) -> Option<Option<Reading<T>>> {
    let value = r.take::<2>()?;
    let at = r.u64()?;
    if at == 0 {
        return (value == [255; 2]).then_some(None);
    }
    if at > sent.0.saturating_add(SKEW_MS) || at > now.0.saturating_add(SKEW_MS) {
        return None;
    }
    Some(Some(Reading { value: decode(value)?, observed: UnixMs(at) }))
}

fn read(bytes: &[u8], keys: &FleetKeys, now: UnixMs) -> Option<Packet> {
    let b = keys.open_fixed(VERSION, BODY_LEN, DOMAIN, bytes)?;
    let mut r = Reader::new(&b);
    let identity = Identity { reporter: r.addr()?, accessory: r.addr()?, session: r.take::<16>()? };
    let sequence = r.u64()?;
    let sent = r.unix()?;
    if identity.reporter == identity.accessory
        || identity.session == [0; 16]
        || sequence == 0
        || !fresh_within(sent, now, SKEW_MS, TTL_MS, false)
    {
        return None;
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
    Some(Packet {
        identity,
        sequence,
        sent,
        state: State {
            left: parse_reading(&mut r, sent, now, cell)?,
            right: parse_reading(&mut r, sent, now, cell)?,
            left_place: parse_reading(&mut r, sent, now, place)?,
            right_place: parse_reading(&mut r, sent, now, place)?,
            case: parse_reading(&mut r, sent, now, cell)?,
            lid: parse_reading(&mut r, sent, now, lid)?,
        },
    })
}

const MAX_WATER: usize = 64;
type WaterKey = ([u8; 16], Address, Address);
type WaterMark = ([u8; 16], u64, UnixMs);

#[derive(Default)]
pub struct Sharing {
    scope: Option<([u8; 16], Address)>,
    pub(crate) offered: Option<(Identity, State, MonoMs)>,
    sequence: u64,
    received: HashMap<Address, (Packet, MonoMs)>,
    water: std::collections::BTreeMap<WaterKey, WaterMark>,
}

impl Sharing {
    pub fn scope(&mut self, scope: Option<([u8; 16], Address)>) {
        if self.scope != scope {
            self.scope = scope;
            self.offered = None;
            self.received.clear();
        }
    }
    pub fn offer(
        &mut self,
        identity: Identity,
        direct: &Accessory,
        now: Clock,
        keys: &FleetKeys,
    ) -> Option<Vec<u8>> {
        self.scope(Some((keys.id, identity.accessory)));
        let state = State::capture(direct, now);
        if state == State::default() && self.offered.is_none() {
            return None;
        }
        if let Some((old_id, old, at)) = self.offered {
            let elapsed = now.mono.saturating_since(at);
            if elapsed < CHANGE_MS
                || (old_id == identity && old.same_values(&state) && elapsed < REFRESH_MS)
            {
                return None;
            }
        }
        self.sequence = self.sequence.saturating_add(1);
        let packet = Packet { identity, sequence: self.sequence, sent: now.unix, state };
        let frame = seal(&packet, keys)?;
        self.offered = Some((identity, state, now.mono));
        Some(frame)
    }
    pub fn hear(
        &mut self,
        bytes: &[u8],
        keys: &FleetKeys,
        accessory: Address,
        now: Clock,
        member: impl Fn(Address) -> bool,
        session_ok: impl Fn(Address, [u8; 16]) -> bool,
    ) -> Option<Address> {
        self.scope(Some((keys.id, accessory)));
        self.received.retain(|reporter, _| member(*reporter));
        let packet = read(bytes, keys, now.unix)?;
        let id = packet.identity;
        if id.accessory != accessory || !member(id.reporter) || !session_ok(id.reporter, id.session)
        {
            return None;
        }
        let water_key = (keys.id, accessory, id.reporter);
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
    fn keys() -> FleetKeys {
        FleetKeys { id: [3; 16], key: [7; 32] }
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
    fn rejects_tampering_invalid_values_expiry_and_future_envelopes() {
        let now = clock(1000);
        let frame = seal(&packet(now), &keys()).unwrap();
        assert_eq!(frame.len(), 133);
        for i in [0, 12, frame.len() - 1] {
            let mut altered = frame.clone();
            altered[i] ^= 1;
            assert!(read(&altered, &keys(), now.unix).is_none());
        }
        assert!(read(&frame, &keys(), clock(1000 + TTL_MS).unix).is_none());
        assert!(read(&frame, &keys(), UnixMs(now.unix.0 - SKEW_MS - 1)).is_none());
        let body = keys().open(VERSION, DOMAIN, &frame[1..]).unwrap();
        for (offset, value) in [(44, 101), (45, 2), (64, 3), (94, 2), (95, 0)] {
            let mut invalid = body.clone();
            invalid[offset] = value;
            let f = keys().seal(VERSION, DOMAIN, &invalid).unwrap();
            assert!(read(&f, &keys(), now.unix).is_none(), "offset {offset}");
        }
    }

    #[test]
    fn membership_scope_replay_and_session_bound_the_cache() {
        let now = clock(1000);
        let p = packet(now);
        let frame = seal(&p, &keys()).unwrap();
        let mut sharing = Sharing::default();
        let hear = |s: &mut Sharing, f: &[u8], at: Clock| {
            s.hear(f, &keys(), addr(9), at, |_| true, |_, _| true)
        };
        assert!(sharing.hear(&frame, &keys(), addr(8), now, |_| true, |_, _| true).is_none());
        assert!(sharing.hear(&frame, &keys(), addr(9), now, |_| false, |_, _| true).is_none());
        assert!(sharing.hear(&frame, &keys(), addr(9), now, |_| true, |_, _| false).is_none());
        assert_eq!(hear(&mut sharing, &frame, now), Some(addr(1)));
        assert!(hear(&mut sharing, &frame, clock(1100)).is_none());
        assert!(sharing.current(keys().id, identity(), now).is_some());
        let id = Identity { session: [4; 16], ..identity() };
        assert!(sharing.current(keys().id, id, now).is_none());
        let newer = Packet { identity: id, sent: clock(1500).unix, ..p };
        assert!(hear(&mut sharing, &seal(&newer, &keys()).unwrap(), clock(1500)).is_some());
        assert!(hear(&mut sharing, &frame, clock(1600)).is_none());
        assert!(sharing.current(keys().id, id, clock(1500 + TTL_MS)).is_none());
        sharing.scope(None);
        assert!(sharing.current(keys().id, id, clock(1600)).is_none());

        // Switching accessory back preserves replay watermarks and monotonic sequence.
        assert!(hear(&mut sharing, &seal(&newer, &keys()).unwrap(), clock(1700)).is_none());
        // Readings more than SKEW_MS ahead of `now` (even if within SKEW_MS of `sent`) are rejected.
        let mut future_reading = packet(clock(1000 + SKEW_MS));
        future_reading.state.left.as_mut().unwrap().observed =
            UnixMs(clock(1000).unix.0 + SKEW_MS + 1);
        assert!(read(&seal(&future_reading, &keys()).unwrap(), &keys(), clock(1000).unix).is_none());
    }
}
