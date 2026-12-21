use super::crypto::{fresh_within, Reader};
use super::presence::SKEW_MS;
use crate::pods::reports::{Accessory, Placement, REPORT_TTL_MS};
use crate::types::{Address, Battery, Clock, Evidence, LidState, MonoMs, UnixMs};
use std::collections::HashMap;
pub const TTL_MS: u64 = 15_000;
pub(crate) const CHANGE_MS: u64 = 1_000;
pub(crate) const COMPACT_STATE_LEN: usize = 24;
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
fn reading<T: Copy>(e: &Evidence<T>, now: Clock) -> Option<Reading<T>> {
    Some(Reading { value: *e.as_fresh()?, observed: now.unix_at(e.at()?) })
}
impl State {
    pub(crate) fn capture(d: &Accessory, now: Clock) -> Self {
        Self {
            left: reading(&d.left, now),
            right: reading(&d.right, now),
            left_place: reading(&d.left_placement, now),
            right_place: reading(&d.right_placement, now),
            case: reading(&d.case_battery, now),
            lid: reading(&d.lid, now)
                .filter(|r| now.unix.0.saturating_sub(r.observed.0) <= REPORT_TTL_MS),
        }
    }
    pub(crate) fn wearing(&self) -> bool {
        [self.left_place, self.right_place]
            .into_iter()
            .any(|p| p.is_some_and(|r| r.value.in_ear == Some(true)))
    }
    pub(crate) fn same_values(&self, o: &Self) -> bool {
        self.left.map(|r| r.value) == o.left.map(|r| r.value)
            && self.right.map(|r| r.value) == o.right.map(|r| r.value)
            && self.left_place.map(|r| r.value) == o.left_place.map(|r| r.value)
            && self.right_place.map(|r| r.value) == o.right_place.map(|r| r.value)
            && self.case.map(|r| r.value) == o.case.map(|r| r.value)
            && self.lid.map(|r| r.value) == o.lid.map(|r| r.value)
    }
    pub(crate) fn encode_compact(&self, sent: UnixMs, out: &mut Vec<u8>) {
        fn push<T>(out: &mut Vec<u8>, s: UnixMs, r: Option<Reading<T>>, f: impl Fn(T) -> [u8; 2]) {
            let (v, age) = r
                .and_then(|r| {
                    let a = u16::try_from(s.0.saturating_sub(r.observed.0) / 10)
                        .ok()
                        .filter(|&u| u < u16::MAX)?;
                    Some((f(r.value), a))
                })
                .unwrap_or(([255; 2], u16::MAX));
            out.extend(v);
            out.extend(age.to_be_bytes());
        }
        let bat = |v: Battery| [v.level(), u8::from(v.charging)];
        let plc = |v: Placement| [v.in_ear.map_or(255, u8::from), v.in_case.map_or(255, u8::from)];
        push(out, sent, self.left, bat);
        push(out, sent, self.right, bat);
        push(out, sent, self.left_place, plc);
        push(out, sent, self.right_place, plc);
        push(out, sent, self.case, bat);
        push(out, sent, self.lid, |v| [v.wire() as u8, 255]);
    }
    pub(crate) fn decode_compact(r: &mut Reader<'_>, sent: UnixMs, now: UnixMs) -> Option<Self> {
        fn parse<T>(
            r: &mut Reader<'_>,
            s: UnixMs,
            now: UnixMs,
            f: impl Fn([u8; 2]) -> Option<T>,
        ) -> Option<Option<Reading<T>>> {
            let (v, age) = (r.take::<2>()?, r.u16()?);
            ret!(age == u16::MAX, (v == [255; 2]).then_some(None));
            let at = s.0.saturating_sub(u64::from(age) * 10);
            (at != 0 && at <= now.0.saturating_add(SKEW_MS))
                .then(|| Some(Some(Reading { value: f(v)?, observed: UnixMs(at) })))?
        }
        let cell = |v: [u8; 2]| (v[1] <= 1).then(|| Battery::new(v[0], v[1] == 1)).flatten();
        let bit = |v| match v {
            0 | 1 => Some(Some(v == 1)),
            255 => Some(None),
            _ => None,
        };
        let place = |v: [u8; 2]| {
            Some(Placement { in_ear: bit(v[0])?, in_case: bit(v[1])?, from_control: false })
        };
        let lid = |v: [u8; 2]| {
            (v[1] == 255)
                .then(|| [LidState::Open, LidState::Closed].get(v[0] as usize).copied())
                .flatten()
        };
        Some(Self {
            left: parse(r, sent, now, cell)?,
            right: parse(r, sent, now, cell)?,
            left_place: parse(r, sent, now, place)?,
            right_place: parse(r, sent, now, place)?,
            case: parse(r, sent, now, cell)?,
            lid: parse(r, sent, now, lid)?,
        })
    }
    pub(crate) fn project(
        &self,
        dir: &Accessory,
        linked: bool,
        now: Clock,
    ) -> (Accessory, Vec<&'static str>) {
        let (mut d, mut used) = (dir.clone(), Vec::new());
        let mono =
            |obs: UnixMs| MonoMs(now.mono.0.saturating_sub(now.unix.0.saturating_sub(obs.0)));
        let later =
            |obs: UnixMs, p: Option<MonoMs>| !linked || p.is_none_or(|at| obs > now.unix_at(at));
        for (right, bat, plc, label) in [
            (false, self.left, self.left_place, "left"),
            (true, self.right, self.right_place, "right"),
        ] {
            let (ba, pa) = if right {
                (d.right.at(), d.right_placement.at())
            } else {
                (d.left.at(), d.left_placement.at())
            };
            let (bat, plc) =
                (bat.filter(|r| later(r.observed, ba)), plc.filter(|r| later(r.observed, pa)));
            if let Some(r) = bat {
                d.note_battery(right, r.value, mono(r.observed));
            }
            if let Some(r) = plc {
                d.note_placement(right, r.value.in_ear, r.value.in_case, mono(r.observed));
            }
            if bat.is_some() || plc.is_some() {
                used.push(label);
            }
        }
        let newer = |obs: UnixMs, p: Option<MonoMs>| {
            now.unix.0.saturating_sub(obs.0) <= REPORT_TTL_MS
                && p.is_none_or(|at| obs > now.unix_at(at))
        };
        if let Some(r) = self.case.filter(|r| newer(r.observed, d.case_battery.at())) {
            d.case_battery = Evidence::fresh(r.value, mono(r.observed));
            used.push("case");
        }
        if let Some(r) = self.lid.filter(|r| newer(r.observed, d.lid.at())) {
            d.lid = Evidence::fresh(r.value, mono(r.observed));
            used.push("lid");
        }
        (d, used)
    }
}
#[derive(Clone, Copy, Debug)]
pub(crate) struct Entry {
    pub(crate) reporter: Address,
    accessory: Address,
    session: [u8; 16],
    pub(crate) seq: u64,
    pub(crate) sent: UnixMs,
    at: MonoMs,
    pub(crate) state: State,
}
#[derive(Default)]
pub struct Sharing {
    scope: Option<([u8; 16], Address)>,
    received: HashMap<Address, Entry>,
}
impl Sharing {
    pub fn scope(&mut self, scope: Option<([u8; 16], Address)>) {
        if self.scope != scope {
            (self.scope, self.received) = (scope, HashMap::new());
        }
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record(
        &mut self,
        fleet_id: [u8; 16],
        selected: Address,
        reporter: Address,
        session: [u8; 16],
        seq: u64,
        sent: UnixMs,
        accessory: Address,
        state: State,
        now: Clock,
        member: impl Fn(Address) -> bool,
    ) -> bool {
        self.scope(Some((fleet_id, selected)));
        self.received.retain(|r, _| member(*r));
        ret!(
            accessory != selected
                || reporter == accessory
                || !fresh_within(sent, now.unix, SKEW_MS, TTL_MS, false)
                || !member(reporter),
            false
        );
        self.received.insert(
            reporter,
            Entry { reporter, accessory, session, seq, sent, at: now.mono, state },
        );
        true
    }
    pub(crate) fn current(
        &self,
        fid: [u8; 16],
        rep: Address,
        acc: Address,
        ses: [u8; 16],
        now: Clock,
    ) -> Option<&Entry> {
        let e = (self.scope == Some((fid, acc))).then(|| self.received.get(&rep))??;
        (e.accessory == acc
            && e.session == ses
            && fresh_within(e.sent, now.unix, SKEW_MS, TTL_MS, false)
            && now.mono.saturating_since(e.at) < TTL_MS)
            .then_some(e)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::testutil::addr;
    fn clock(ms: u64) -> Clock {
        Clock::new(ms, ms + 1_000_000)
    }
    fn direct(now: Clock) -> Accessory {
        let mut a = Accessory::default();
        a.note_battery(false, Battery::new(65, false).unwrap(), now.mono);
        a.note_placement(false, Some(true), Some(false), now.mono);
        a.note_placement(true, None, Some(true), now.mono);
        a.case_battery = Evidence::fresh(Battery::new(80, true).unwrap(), now.mono);
        a.lid = Evidence::fresh(LidState::Open, now.mono);
        a
    }
    #[test]
    fn compact_state_rejects_invalid_values_and_future_readings() {
        let now = clock(1000);
        let (mut buf, mut re) = (Vec::new(), Vec::new());
        State::capture(&direct(now), now).encode_compact(now.unix, &mut buf);
        assert_eq!(buf.len(), COMPACT_STATE_LEN);
        State::decode_compact(&mut Reader::new(&buf), now.unix, now.unix)
            .unwrap()
            .encode_compact(now.unix, &mut re);
        assert_eq!(re, buf);
        for (o, v) in [(0, 101), (1, 2), (8, 3), (20, 2), (21, 0)] {
            let mut bad = buf.clone();
            bad[o] = v;
            assert!(State::decode_compact(&mut Reader::new(&bad), now.unix, now.unix).is_none());
        }
        assert!(State::decode_compact(
            &mut Reader::new(&buf),
            UnixMs(now.unix.0 + SKEW_MS + 1),
            now.unix
        )
        .is_none());
    }
    #[test]
    fn membership_scope_ttl_and_session_bound_the_cache() {
        let now = clock(1000);
        let (st, mut sh) = (State::capture(&direct(now), now), Sharing::default());
        let rec = |s: &mut Sharing, sel, ses, seq, t: Clock, ok| {
            s.record([3; 16], addr(sel), addr(1), [ses; 16], seq, t.unix, addr(9), st, t, |_| ok)
        };
        let get =
            |s: &Sharing, ses, t| s.current([3; 16], addr(1), addr(9), [ses; 16], t).is_some();
        assert!(!rec(&mut sh, 8, 2, 1, now, true) && !rec(&mut sh, 9, 2, 1, now, false));
        assert!(rec(&mut sh, 9, 2, 1, now, true) && get(&sh, 2, now) && !get(&sh, 4, now));
        assert!(rec(&mut sh, 9, 4, 2, clock(1500), true) && !get(&sh, 4, clock(1500 + TTL_MS)));
        sh.scope(None);
        assert!(!get(&sh, 4, clock(1600)));
    }
}
