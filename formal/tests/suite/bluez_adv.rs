use super::{Props, Spec};
use fleetpods::linux::session::formal_air::{Action, Air, Channel};
use fleetpods::pods::lifecycle::RequestId;
use fleetpods::types::MonoMs;
use std::time::Instant;
const P: &[&str] = &[
    "never mutate or overlap in-flight adv call",
    "never withdraw inside update settle window",
    "never overlap property refreshes before settle",
    "never re-register over an uncleared BlueZ slot",
    "attempt budget stays within policy limit",
];
bugs!(MutateInFlight, SkipUpdateSettle, OverlapUpdate, SkipTimeoutCleanup);
acts!(#[derive(Copy)] InFlight { Register(RequestId), Unregister(RequestId) });
fn store_op(slot: &mut Option<InFlight>, op: Action) {
    match op {
        Action::Register(id) => *slot = Some(InFlight::Register(id)),
        Action::Update => {}
        Action::Unregister(id) => *slot = Some(InFlight::Unregister(id)),
    }
}
fn push_inflight<A: Copy>(slot: Option<InFlight>, out: &mut Vec<A>, reg: &[A], unreg: &[A]) {
    match slot {
        Some(InFlight::Register(_)) => out.extend_from_slice(reg),
        Some(InFlight::Unregister(_)) => out.extend_from_slice(unreg),
        None => {}
    }
}
fn finish_op(
    air: &mut Air,
    ch: Channel,
    slot: &mut Option<InFlight>,
    op: (bool, bool),
    at: Instant,
) -> Option<()> {
    match (op.0, slot.take()?) {
        (true, InFlight::Register(id)) => air.channel_reply(ch, id, op.1, at),
        (false, InFlight::Unregister(id)) => air.channel_removal_reply(ch, id, op.1, at),
        _ => return None,
    }
    Some(())
}
state!(viol AdvState {
    adv: Air, now: MonoMs, in_flight: Option<InFlight>, bluez_has_slot: bool,
    last_prop_change: Option<MonoMs>, ticks: u8, req_ops: u8, restarts: u8,
});
acts!(#[derive(Copy)] Act {
    Request(u8), Release, Advance, Reply(bool, bool), RegTimeout(bool),
    TxPowerSet, BluezDrop(bool), Tick(u64),
});
impl AdvState {
    fn in_settle(&self, ms: u64) -> bool {
        self.last_prop_change.is_some_and(|p| self.now.saturating_since(p) < ms)
    }
}
impl Spec for Bug {
    type State = AdvState;
    type Action = Act;
    const PROPS: &'static [&'static str] = P.split_at(4).0;
    fn actions(self, s: &AdvState, out: &mut Vec<Act>) {
        use Act::*;
        let cur = s.adv.channel_payload(Channel::Beacon);
        let idle = s.bluez_has_slot && s.in_flight.is_none();
        out.push(Advance);
        push_if!(out,
            s.ticks < 3 => [Tick(500), Tick(1_000), Tick(5_000)],
            s.req_ops < 3 && cur != [1] => Request(1),
            s.req_ops < 3 && cur != [2] && !cur.is_empty() => Request(2),
            s.req_ops < 3 && s.adv.channel_wanted(Channel::Beacon) => Release,
            idle && s.last_prop_change.is_some() => TxPowerSet,
            idle && s.restarts < 1 => BluezDrop(false),
            s.restarts < 1 && (s.bluez_has_slot || s.in_flight.is_some()) => BluezDrop(true),
        );
        let reg = [Reply(true, true), Reply(true, false), RegTimeout(true), RegTimeout(false)];
        push_inflight(s.in_flight, out, &reg, &[Reply(false, true), Reply(false, false)]);
    }
    fn step(self, s: &mut AdvState, action: Act) -> Option<()> {
        use Act::*;
        let (at, ch) = (s.adv.instant(s.now), Channel::Beacon);
        let settle = if s.adv.channel_tx_power_reported(ch) { 5_000 } else { 1_000 };
        match action {
            Request(p) => {
                s.req_ops += 1;
                s.adv.request_channel(ch, vec![p]);
                let reg = s.adv.channel_registered(ch);
                let bug_mut = self == Bug::MutateInFlight && (reg || s.in_flight.is_some());
                if bug_mut || (self == Bug::OverlapUpdate && reg && s.in_flight.is_none()) {
                    s.viol |= if bug_mut {
                        u8::from(s.in_flight.is_some())
                    } else {
                        u8::from(s.in_settle(settle)) << 2
                    };
                    s.adv.force_update_at(at);
                    s.last_prop_change = Some(s.now);
                }
            }
            Release => {
                s.req_ops += 1;
                s.adv.release_channel(ch);
                s.viol |= u8::from(
                    self == Bug::SkipUpdateSettle
                        && s.in_flight.is_none()
                        && s.adv.channel_registered(ch)
                        && s.in_settle(settle),
                ) << 1;
            }
            Advance => {
                if let Some(op) = s.adv.advance_channel(ch, at, s.in_flight.is_some()) {
                    s.viol |= u8::from(s.in_flight.is_some());
                    match op {
                        Action::Register(_) => s.viol |= u8::from(s.bluez_has_slot) << 3,
                        Action::Update => {
                            s.viol |= u8::from(s.in_settle(settle)) << 2;
                            s.last_prop_change = Some(s.now);
                        }
                        Action::Unregister(_) => s.viol |= u8::from(s.in_settle(settle)) << 1,
                    }
                    store_op(&mut s.in_flight, op);
                }
            }
            Reply(reg, ok) => {
                finish_op(&mut s.adv, ch, &mut s.in_flight, (reg, ok), at)?;
                if reg {
                    s.bluez_has_slot |= ok;
                } else if ok {
                    (s.bluez_has_slot, s.last_prop_change) = (false, None);
                }
            }
            RegTimeout(kept) => {
                finish_op(&mut s.adv, ch, &mut s.in_flight, (true, false), at)?;
                s.bluez_has_slot |= kept;
                if self != Bug::SkipTimeoutCleanup {
                    s.adv.retire_channel(ch);
                }
            }
            TxPowerSet => {
                s.adv.note_channel_settled(ch);
                s.last_prop_change = None;
            }
            BluezDrop(restart) => {
                s.restarts += 1;
                (s.bluez_has_slot, s.last_prop_change) = (false, None);
                s.adv.channel_removed(ch);
                if restart {
                    s.in_flight = None;
                    s.adv.reset_advertisement();
                }
            }
            Tick(ms) => (s.ticks, s.now) = (s.ticks + 1, s.now.saturating_add(ms)),
        }
        Some(())
    }
    fn extra_props(self) -> Props<Self> {
        vec![prop!(P[4], |s| s.adv.budget() <= 5)]
    }
}
suite_tests!("bluez_adv", [
    MutateInFlight => 0, SkipUpdateSettle => 1, OverlapUpdate => 2, SkipTimeoutCleanup => 3
]);
mod radio {
    use super::super::{addr, Spec};
    use super::{finish_op, push_inflight, store_op, Channel, InFlight};
    use fleetpods::linux::session::formal_air::{Action, Air, ScanDuty, ScanPhase};
    use fleetpods::types::MonoMs;
    use std::time::{Duration, Instant};
    const P: &[&str] = &[
        "radio hold blocks scan and adv launches",
        "adv_blocked blocks adv without blocking scan",
        "pairable only armed for pairing hold, never external/foreign",
        "!want_scan stops discovery even while advertising",
        "wake deadline exists whenever radio waits on hold, duty, or backoff",
    ];
    bugs!(WantedKeepsScanRunningWhenWantScanFalse, ExternalPauseArmsPairable, OmitHoldFromWake);
    acts!(
        #[derive(Copy)]
        ScanCall { Start, Stop }
    );
    state!(viol RadioState {
        air: Air, now: MonoMs, scan_call: Option<ScanCall>, adv_call: Option<InFlight>,
        pairable_armed: bool, steps: u8,
    });
    acts!(#[derive(Copy)] Act {
        SetWantScan(bool), SetAdvWanted(bool), SetAdvBlocked(bool), StartPairingHold,
        SetExternalPause(bool), Foreign(bool), ServiceRadio, ScanReply(Option<bool>),
        AdvReply(bool, bool), Tick(u64),
    });
    impl Bug {
        fn should_stop_scan(self, air: &Air, at: Instant) -> bool {
            if self == Bug::WantedKeepsScanRunningWhenWantScanFalse {
                (!air.want_scan() && !air.channel_wanted(Channel::Beacon)) || air.pairing_paused(at)
            } else {
                air.should_stop_scan(at)
            }
        }
    }
    impl Spec for Bug {
        type State = RadioState;
        type Action = Act;
        const PROPS: &'static [&'static str] = P;
        fn init(self) -> Vec<RadioState> {
            let mut duty = Air::default();
            let s = Duration::from_secs;
            duty.set_scan_duty(Some(ScanDuty { on: s(10), off: s(30) }));
            [Air::default(), duty].map(|air| RadioState { air, ..Default::default() }).into()
        }
        fn actions(self, s: &RadioState, out: &mut Vec<Act>) {
            use Act::*;
            if s.steps >= 6 {
                return;
            }
            let (a, at) = (&s.air, s.air.instant(s.now));
            out.extend([ServiceRadio, SetWantScan(!a.want_scan()), SetAdvBlocked(!a.adv_blocked)]);
            out.extend([
                SetAdvWanted(!a.channel_wanted(Channel::Beacon)),
                SetExternalPause(!a.hold().active(at)),
            ]);
            out.extend([Foreign(false), Foreign(true), Tick(10_000), Tick(30_000), Tick(120_000)]);
            push_if!(out,
                !a.hold().pairing_active(at) => StartPairingHold,
                s.scan_call == Some(ScanCall::Start) => [ScanReply(Some(true)), ScanReply(Some(false))],
                s.scan_call == Some(ScanCall::Stop) => ScanReply(None),
            );
            let (r, u) = (
                [AdvReply(true, true), AdvReply(true, false)],
                [AdvReply(false, true), AdvReply(false, false)],
            );
            push_inflight(s.adv_call, out, &r, &u);
        }
        fn step(self, s: &mut RadioState, action: Act) -> Option<()> {
            use Act::*;
            s.steps += 1;
            let (at, ch) = (s.air.instant(s.now), Channel::Beacon);
            match action {
                SetWantScan(w) => s.air.set_want_scan(w),
                SetAdvWanted(true) => s.air.request_channel(ch, vec![1]),
                SetAdvWanted(false) => s.air.release_channel(ch),
                SetAdvBlocked(b) => s.air.adv_blocked = b,
                StartPairingHold => s.air.hold_mut().pause_pairing(at),
                SetExternalPause(p) => s.air.hold_mut().set_external(p, at),
                Foreign(b) => {
                    s.air.hold_mut().observe_foreign(addr([0x99, 0, 0, 0, 0, 1]), true, b, at)
                }
                ServiceRadio => {
                    let (held, pairing) =
                        (s.air.hold().active(at), s.air.hold().pairing_active(at));
                    s.pairable_armed =
                        if self == Bug::ExternalPauseArmsPairable { held } else { pairing };
                    s.viol |= u8::from(s.pairable_armed && !pairing) << 2;
                    if self.should_stop_scan(&s.air, at) || s.air.duty_stop_due(at) {
                        if s.air.scanning() && s.scan_call.is_none() {
                            s.scan_call = Some(ScanCall::Stop);
                        }
                    } else if s.air.scanning() && !s.air.want_scan() {
                        s.viol |= 8;
                    } else if !s.air.duty_resting(at)
                        && !s.air.scan_backoff_active(at)
                        && !s.air.scanning()
                        && s.scan_call.is_none()
                    {
                        s.viol |= u8::from(held);
                        s.scan_call = Some(ScanCall::Start);
                    }
                    if let Some(op) = s.air.advance_channel(ch, at, s.adv_call.is_some()) {
                        if matches!(op, Action::Register(_) | Action::Update) {
                            s.viol |= u8::from(held) | (u8::from(s.air.adv_blocked) << 1);
                        }
                        store_op(&mut s.adv_call, op);
                    }
                    let omit = self == Bug::OmitHoldFromWake;
                    let scan_wake = if omit {
                        use ScanPhase::*;
                        match s.air.scan_phase() {
                            Idle => None,
                            Active { duty_until, .. } => duty_until,
                            Resting { until } | Backoff { until } => Some(until),
                        }
                        .filter(|w| *w > at)
                    } else {
                        s.air.scan_wake(at)
                    };
                    let wait = held || s.air.duty_resting(at) || s.air.scan_backoff_active(at);
                    let miss_adv = held
                        && s.air.channel_wanted(ch)
                        && !s.air.adv_blocked
                        && s.adv_call.is_none()
                        && (omit || s.air.channel_wake(ch, at).is_none());
                    s.viol |=
                        u8::from((s.air.want_scan() && scan_wake.is_none() && wait) || miss_adv)
                            << 4;
                }
                ScanReply(Some(ok)) => {
                    let Some(ScanCall::Start) = s.scan_call.take() else { return None };
                    s.air.scan_result(ok, at);
                    if ok && self.should_stop_scan(&s.air, at) {
                        s.scan_call = Some(ScanCall::Stop);
                    } else if ok && !s.air.want_scan() {
                        s.viol |= 8;
                    }
                }
                ScanReply(None) => {
                    let Some(ScanCall::Stop) = s.scan_call.take() else { return None };
                    s.air.scan_stopped(at);
                }
                AdvReply(reg, ok) => finish_op(&mut s.air, ch, &mut s.adv_call, (reg, ok), at)?,
                Tick(ms) => s.now = s.now.saturating_add(ms),
            }
            Some(())
        }
    }
    suite_tests!("bluez_radio", [
        WantedKeepsScanRunningWhenWantScanFalse => 3, ExternalPauseArmsPairable => 2, OmitHoldFromWake => 4
    ]);
}
mod dual_channel {
    use super::super::{guard, Spec};
    use super::{finish_op, push_inflight, store_op, InFlight};
    use fleetpods::linux::session::formal_air::{Air, Channel};
    use fleetpods::types::MonoMs;
    const P: &[&str] = &[
        "beacon payload is never stomped by control channel",
        "control payload is never stomped by beacon channel",
        "in-flight beacon register never blocks control channel",
    ];
    bugs!(ShareControlPayloadIntoBeacon);
    state!(viol State {
        air: Air, now: MonoMs, calls: [Option<InFlight>; 2],
        control_wanted: bool, control_failed: bool, ops: u8, ticks: u8,
    });
    acts!(#[derive(Copy)] Act {
        ReqBeacon(u8), ReqControl(u8), RelControl, Adv(Channel), Reply(Channel, bool, bool), Tick(u64),
    });
    impl Spec for Bug {
        type State = State;
        type Action = Act;
        const PROPS: &'static [&'static str] = P;
        fn actions(self, s: &State, out: &mut Vec<Act>) {
            use Act::*;
            use Channel::{Beacon, Control};
            out.extend([Adv(Beacon), Adv(Control)]);
            let b_val = if s.air.channel_payload(Beacon) != [11, 1] { 1 } else { 2 };
            push_if!(out,
                s.ticks < 2 => Tick(1_000),
                s.ops < 3 => ReqBeacon(b_val),
                s.ops < 3 && s.air.channel_payload(Control) != [8, 1] => ReqControl(1),
                s.ops < 3 && s.air.channel_registered(Control) => RelControl,
            );
            push_inflight(s.calls[0], out, &[Reply(Beacon, true, true)], &[]);
            let r = [Reply(Control, true, true), Reply(Control, true, false)];
            push_inflight(s.calls[1], out, &r, &[Reply(Control, false, true)]);
        }
        fn step(self, s: &mut State, action: Act) -> Option<()> {
            use Act::*;
            use Channel::{Beacon, Control, Setup};
            let at = s.air.instant(s.now);
            match action {
                ReqBeacon(v) => {
                    s.ops += 1;
                    s.air.request_channel(Beacon, vec![11, v]);
                }
                ReqControl(v) => {
                    (s.ops, s.control_wanted) = (s.ops + 1, true);
                    let ch =
                        if self == Bug::ShareControlPayloadIntoBeacon { Beacon } else { Control };
                    s.air.request_channel(ch, vec![8, v]);
                }
                RelControl => {
                    (s.ops, s.control_wanted) = (s.ops + 1, false);
                    s.air.release_channel(Control);
                }
                Adv(ch) => {
                    guard(ch != Setup)?;
                    let idx = usize::from(ch == Control);
                    let beacon_busy = s.calls[0].is_some();
                    let check = ch == Control
                        && s.control_wanted
                        && !s.control_failed
                        && !s.air.channel_registered(ch)
                        && self == Bug::None;
                    let op = s.air.advance_channel(ch, at, s.calls[idx].is_some());
                    s.viol |=
                        u8::from(check && s.calls[idx].is_none() && beacon_busy && op.is_none())
                            << 2;
                    if let Some(op) = op {
                        store_op(&mut s.calls[idx], op);
                    }
                }
                Reply(ch, reg, ok) => {
                    guard(ch != Setup)?;
                    let idx = usize::from(ch == Control);
                    finish_op(&mut s.air, ch, &mut s.calls[idx], (reg, ok), at)?;
                    if reg && ch == Control {
                        s.control_failed = !ok;
                    }
                }
                Tick(ms) => (s.ticks, s.now) = (s.ticks + 1, s.now.saturating_add(ms)),
            }
            let (b, c) = (s.air.channel_payload(Beacon), s.air.channel_payload(Control));
            s.viol |=
                u8::from(!b.is_empty() && b[0] != 11) | (u8::from(!c.is_empty() && c[0] != 8) << 1);
            Some(())
        }
    }
    suite_tests!("bluez_dual_channel", [ShareControlPayloadIntoBeacon => 0]);
}
