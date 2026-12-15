use fleetpods::linux::session::formal_air::{Action, Air, Channel};
use fleetpods::pods::lifecycle::RequestId;
use fleetpods::types::MonoMs;
use stateright::{Model, Property};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bug {
    None,
    MutateInFlight,
    SkipUpdateSettle,
    OverlapUpdate,
    SkipTimeoutCleanup,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum InFlight {
    Register(RequestId),
    Unregister(RequestId),
}
fn store_op(slot: &mut Option<InFlight>, op: Action) {
    match op {
        Action::Register(id) => *slot = Some(InFlight::Register(id)),
        Action::Update => {}
        Action::Unregister(id) => *slot = Some(InFlight::Unregister(id)),
    }
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct AdvState {
    adv: Air,
    now: MonoMs,
    in_flight: Option<InFlight>,
    bluez_has_slot: bool,
    last_prop_change: Option<MonoMs>,
    ticks: u8,
    req_ops: u8,
    restarts: u8,
    mutated_in_flight: bool,
    withdrew_before_settle: bool,
    overlapped_update: bool,
    overlapped_slot: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Act {
    Request(u8),
    Release,
    Advance,
    RegisterReply(bool),
    RegisterTimeout(bool),
    UnregisterReply(bool),
    TxPowerSet,
    BluezRelease,
    BluezRestart,
    Tick(u64),
}
struct BluezAdvModel(Bug);
impl AdvState {
    fn in_settle(&self, ms: u64) -> bool {
        self.last_prop_change.is_some_and(|p| self.now.saturating_since(p) < ms)
    }
}
impl Model for BluezAdvModel {
    type State = AdvState;
    type Action = Act;
    fn init_states(&self) -> Vec<Self::State> {
        vec![AdvState::default()]
    }
    fn actions(&self, s: &Self::State, out: &mut Vec<Self::Action>) {
        if s.ticks < 3 {
            out.extend([Act::Tick(500), Act::Tick(1_000), Act::Tick(5_000)]);
        }
        if s.req_ops < 3 {
            let cur = s.adv.channel_payload(Channel::Beacon);
            if cur != [1] {
                out.push(Act::Request(1));
            }
            if cur != [2] && !cur.is_empty() {
                out.push(Act::Request(2));
            }
            if s.adv.channel_wanted(Channel::Beacon) {
                out.push(Act::Release);
            }
        }
        out.push(Act::Advance);
        match s.in_flight {
            Some(InFlight::Register(_)) => out.extend([
                Act::RegisterReply(true),
                Act::RegisterReply(false),
                Act::RegisterTimeout(true),
                Act::RegisterTimeout(false),
            ]),
            Some(InFlight::Unregister(_)) => {
                out.extend([Act::UnregisterReply(true), Act::UnregisterReply(false)])
            }
            None => {}
        }
        if s.bluez_has_slot && s.in_flight.is_none() {
            if s.last_prop_change.is_some() {
                out.push(Act::TxPowerSet);
            }
            if s.restarts < 1 {
                out.push(Act::BluezRelease);
            }
        }
        if s.restarts < 1 && (s.bluez_has_slot || s.in_flight.is_some()) {
            out.push(Act::BluezRestart);
        }
    }
    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut s = state.clone();
        let at = s.adv.instant(s.now);
        let ch = Channel::Beacon;
        let settle = if s.adv.channel_tx_power_reported(ch) { 5_000 } else { 1_000 };
        match action {
            Act::Request(p) => {
                s.req_ops += 1;
                s.adv.request_channel(ch, vec![p]);
                let reg = s.adv.channel_registered(ch);
                if self.0 == Bug::MutateInFlight && (reg || s.in_flight.is_some()) {
                    s.mutated_in_flight |= s.in_flight.is_some();
                    s.adv.force_update_at(at);
                    s.last_prop_change = Some(s.now);
                } else if self.0 == Bug::OverlapUpdate && reg && s.in_flight.is_none() {
                    s.overlapped_update |= s.in_settle(settle);
                    s.adv.force_update_at(at);
                    s.last_prop_change = Some(s.now);
                }
            }
            Act::Release => {
                s.req_ops += 1;
                s.adv.release_channel(ch);
                s.withdrew_before_settle |= self.0 == Bug::SkipUpdateSettle
                    && s.in_flight.is_none()
                    && s.adv.channel_registered(ch)
                    && s.in_settle(settle);
            }
            Act::Advance => {
                if let Some(op) = s.adv.advance_channel(ch, at, s.in_flight.is_some()) {
                    s.mutated_in_flight |= s.in_flight.is_some();
                    match op {
                        Action::Register(_) => s.overlapped_slot |= s.bluez_has_slot,
                        Action::Update => {
                            s.overlapped_update |= s.in_settle(settle);
                            s.last_prop_change = Some(s.now);
                        }
                        Action::Unregister(_) => s.withdrew_before_settle |= s.in_settle(settle),
                    }
                    store_op(&mut s.in_flight, op);
                }
            }
            Act::RegisterReply(ok) => {
                let Some(InFlight::Register(id)) = s.in_flight.take() else { return None };
                s.bluez_has_slot |= ok;
                s.adv.channel_reply(ch, id, ok, at);
            }
            Act::RegisterTimeout(kept) => {
                let Some(InFlight::Register(id)) = s.in_flight.take() else { return None };
                s.bluez_has_slot |= kept;
                s.adv.channel_reply(ch, id, false, at);
                if self.0 != Bug::SkipTimeoutCleanup {
                    s.adv.retire_channel(ch);
                }
            }
            Act::UnregisterReply(rm) => {
                let Some(InFlight::Unregister(id)) = s.in_flight.take() else { return None };
                if rm {
                    (s.bluez_has_slot, s.last_prop_change) = (false, None);
                }
                s.adv.channel_removal_reply(ch, id, rm, at);
            }
            Act::TxPowerSet => {
                s.adv.note_channel_settled(ch);
                s.last_prop_change = None;
            }
            Act::BluezRelease => {
                s.restarts += 1;
                (s.bluez_has_slot, s.last_prop_change) = (false, None);
                s.adv.channel_removed(ch);
            }
            Act::BluezRestart => {
                s.restarts += 1;
                (s.bluez_has_slot, s.in_flight, s.last_prop_change) = (false, None, None);
                s.adv.channel_removed(ch);
                s.adv.reset_advertisement();
            }
            Act::Tick(ms) => {
                s.ticks += 1;
                s.now = s.now.saturating_add(ms);
            }
        }
        Some(s)
    }
    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            prop!("never mutate or overlap in-flight adv call", |s| !s.mutated_in_flight),
            prop!("never withdraw inside update settle window", |s| !s.withdrew_before_settle),
            prop!("never overlap property refreshes before settle", |s| !s.overlapped_update),
            prop!("never re-register over an uncleared BlueZ slot", |s| !s.overlapped_slot),
            prop!("attempt budget stays within policy limit", |s| s.adv.budget() <= 5),
        ]
    }
}
suite_tests!(
    "bluez_adv",
    BluezAdvModel,
    [
        (Bug::MutateInFlight, "never mutate or overlap in-flight adv call"),
        (Bug::SkipUpdateSettle, "never withdraw inside update settle window"),
        (Bug::OverlapUpdate, "never overlap property refreshes before settle"),
        (Bug::SkipTimeoutCleanup, "never re-register over an uncleared BlueZ slot"),
    ]
);
mod radio {
    use super::super::addr;
    use super::{store_op, Channel, InFlight};
    use fleetpods::linux::session::formal_air::{Action, Air, ScanDuty, ScanPhase};
    use fleetpods::types::MonoMs;
    use stateright::{Model, Property};
    use std::time::{Duration, Instant};
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Bug {
        None,
        WantedKeepsScanRunningWhenWantScanFalse,
        ExternalPauseArmsPairable,
        OmitHoldFromWake,
    }
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    enum ScanCall {
        Start,
        Stop,
    }
    #[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
    struct RadioState {
        air: Air,
        now: MonoMs,
        scan_call: Option<ScanCall>,
        adv_call: Option<InFlight>,
        pairable_armed: bool,
        steps: u8,
        launched_during_hold: bool,
        adv_launched_while_blocked: bool,
        pairable_without_pairing_hold: bool,
        scan_kept_running_when_unwanted: bool,
        missed_wake: bool,
    }
    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    enum Act {
        SetWantScan(bool),
        RequestAdv,
        ReleaseAdv,
        SetAdvBlocked(bool),
        StartPairingHold,
        SetExternalPause(bool),
        ForeignConnect,
        ForeignBond,
        ServiceRadio,
        ScanReply(bool),
        StopScanReply,
        AdvReply(bool),
        UnadvReply(bool),
        Tick(u64),
    }
    struct BluezRadioModel(Bug);
    impl BluezRadioModel {
        fn should_stop_scan(&self, air: &Air, at: Instant) -> bool {
            if self.0 == Bug::WantedKeepsScanRunningWhenWantScanFalse {
                (!air.want_scan() && !air.channel_wanted(Channel::Beacon)) || air.pairing_paused(at)
            } else {
                air.should_stop_scan(at)
            }
        }
    }
    impl Model for BluezRadioModel {
        type State = RadioState;
        type Action = Act;
        fn init_states(&self) -> Vec<Self::State> {
            let mut duty = Air::default();
            duty.set_scan_duty(Some(ScanDuty {
                on: Duration::from_secs(10),
                off: Duration::from_secs(30),
            }));
            [Air::default(), duty]
                .into_iter()
                .map(|air| RadioState { air, ..Default::default() })
                .collect()
        }
        fn actions(&self, s: &Self::State, out: &mut Vec<Self::Action>) {
            if s.steps >= 6 {
                return;
            }
            let at = s.air.instant(s.now);
            out.extend([
                Act::ServiceRadio,
                Act::SetWantScan(!s.air.want_scan()),
                if !s.air.channel_wanted(Channel::Beacon) {
                    Act::RequestAdv
                } else {
                    Act::ReleaseAdv
                },
                Act::SetAdvBlocked(!s.air.adv_blocked),
                Act::SetExternalPause(!s.air.hold().active(at)),
                Act::ForeignConnect,
                Act::ForeignBond,
            ]);
            if !s.air.hold().pairing_active(at) {
                out.push(Act::StartPairingHold);
            }
            match s.scan_call {
                Some(ScanCall::Start) => out.extend([Act::ScanReply(true), Act::ScanReply(false)]),
                Some(ScanCall::Stop) => out.push(Act::StopScanReply),
                None => {}
            }
            match s.adv_call {
                Some(InFlight::Register(_)) => {
                    out.extend([Act::AdvReply(true), Act::AdvReply(false)])
                }
                Some(InFlight::Unregister(_)) => {
                    out.extend([Act::UnadvReply(true), Act::UnadvReply(false)])
                }
                None => {}
            }
            out.extend([Act::Tick(10_000), Act::Tick(30_000), Act::Tick(120_000)]);
        }
        fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
            let mut s = state.clone();
            s.steps += 1;
            let foreign = addr([0x99, 0, 0, 0, 0, 1]);
            let at = s.air.instant(s.now);
            let ch = Channel::Beacon;
            match action {
                Act::SetWantScan(w) => s.air.set_want_scan(w),
                Act::RequestAdv => s.air.request_channel(ch, vec![1]),
                Act::ReleaseAdv => s.air.release_channel(ch),
                Act::SetAdvBlocked(b) => s.air.adv_blocked = b,
                Act::StartPairingHold => s.air.hold_mut().pause_pairing(at),
                Act::SetExternalPause(p) => s.air.hold_mut().set_external(p, at),
                Act::ForeignConnect => s.air.hold_mut().observe_foreign(foreign, true, false, at),
                Act::ForeignBond => s.air.hold_mut().observe_foreign(foreign, true, true, at),
                Act::ServiceRadio => {
                    let held = s.air.hold().active(at);
                    let pairing = s.air.hold().pairing_active(at);
                    s.pairable_armed =
                        if self.0 == Bug::ExternalPauseArmsPairable { held } else { pairing };
                    s.pairable_without_pairing_hold |= s.pairable_armed && !pairing;
                    if self.should_stop_scan(&s.air, at) || s.air.duty_stop_due(at) {
                        if s.air.scanning() && s.scan_call.is_none() {
                            s.scan_call = Some(ScanCall::Stop);
                        }
                    } else if s.air.scanning() && !s.air.want_scan() {
                        s.scan_kept_running_when_unwanted = true;
                    } else if !s.air.duty_resting(at)
                        && !s.air.scan_backoff_active(at)
                        && !s.air.scanning()
                        && s.scan_call.is_none()
                    {
                        s.launched_during_hold |= held;
                        s.scan_call = Some(ScanCall::Start);
                    }
                    if let Some(op) = s.air.advance_channel(ch, at, s.adv_call.is_some()) {
                        if matches!(op, Action::Register(_) | Action::Update) {
                            s.launched_during_hold |= held;
                            s.adv_launched_while_blocked |= s.air.adv_blocked;
                        }
                        store_op(&mut s.adv_call, op);
                    }
                    let scan_wake = if self.0 == Bug::OmitHoldFromWake {
                        match s.air.scan_phase() {
                            ScanPhase::Idle => None,
                            ScanPhase::Active { duty_until, .. } => duty_until,
                            ScanPhase::Resting { until } | ScanPhase::Backoff { until } => {
                                Some(until)
                            }
                        }
                        .filter(|w| *w > at)
                    } else {
                        s.air.scan_wake(at)
                    };
                    let adv_wake = (self.0 != Bug::OmitHoldFromWake)
                        .then(|| s.air.channel_wake(ch, at))
                        .flatten();
                    s.missed_wake |= (held && s.air.want_scan() && scan_wake.is_none())
                        || (held
                            && s.air.channel_wanted(ch)
                            && !s.air.adv_blocked
                            && s.adv_call.is_none()
                            && adv_wake.is_none())
                        || (s.air.want_scan()
                            && (s.air.duty_resting(at) || s.air.scan_backoff_active(at))
                            && scan_wake.is_none());
                }
                Act::ScanReply(ok) => {
                    let Some(ScanCall::Start) = s.scan_call.take() else { return None };
                    s.air.scan_result(ok, at);
                    if ok && self.should_stop_scan(&s.air, at) {
                        s.scan_call = Some(ScanCall::Stop);
                    } else if ok && !s.air.want_scan() {
                        s.scan_kept_running_when_unwanted = true;
                    }
                }
                Act::StopScanReply => {
                    let Some(ScanCall::Stop) = s.scan_call.take() else { return None };
                    s.air.scan_stopped(at);
                }
                Act::AdvReply(ok) => {
                    let Some(InFlight::Register(id)) = s.adv_call.take() else { return None };
                    s.air.channel_reply(ch, id, ok, at);
                }
                Act::UnadvReply(rm) => {
                    let Some(InFlight::Unregister(id)) = s.adv_call.take() else { return None };
                    s.air.channel_removal_reply(ch, id, rm, at);
                }
                Act::Tick(ms) => s.now = s.now.saturating_add(ms),
            }
            Some(s)
        }
        fn properties(&self) -> Vec<Property<Self>> {
            vec![
                prop!("radio hold blocks scan and adv launches", |s| !s.launched_during_hold),
                prop!("adv_blocked blocks adv without blocking scan", |s| {
                    !s.adv_launched_while_blocked
                }),
                prop!("pairable only armed for pairing hold, never external/foreign", |s| {
                    !s.pairable_without_pairing_hold
                }),
                prop!("!want_scan stops discovery even while advertising", |s| {
                    !s.scan_kept_running_when_unwanted
                }),
                prop!("wake deadline exists whenever radio waits on hold, duty, or backoff", |s| {
                    !s.missed_wake
                }),
            ]
        }
    }
    suite_tests!(
        "bluez_radio",
        BluezRadioModel,
        [
            (
                Bug::WantedKeepsScanRunningWhenWantScanFalse,
                "!want_scan stops discovery even while advertising",
            ),
            (
                Bug::ExternalPauseArmsPairable,
                "pairable only armed for pairing hold, never external/foreign",
            ),
            (
                Bug::OmitHoldFromWake,
                "wake deadline exists whenever radio waits on hold, duty, or backoff",
            ),
        ]
    );
}
mod dual_channel {
    use super::{store_op, InFlight};
    use fleetpods::linux::session::formal_air::{Air, Channel};
    use fleetpods::types::MonoMs;
    use stateright::{Model, Property};
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Bug {
        None,
        ShareControlPayloadIntoBeacon,
    }
    #[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
    struct State {
        air: Air,
        now: MonoMs,
        beacon_call: Option<InFlight>,
        control_call: Option<InFlight>,
        control_wanted: bool,
        control_failed: bool,
        ops: u8,
        ticks: u8,
        beacon_stomped: bool,
        control_stomped: bool,
        control_blocked_by_beacon: bool,
    }
    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    enum Act {
        ReqBeacon(u8),
        ReqControl(u8),
        RelControl,
        Adv(Channel),
        Reply(Channel, bool),
        ControlUnregReply(bool),
        Tick(u64),
    }
    struct DualChannelModel(Bug);
    impl Model for DualChannelModel {
        type State = State;
        type Action = Act;
        fn init_states(&self) -> Vec<Self::State> {
            vec![State::default()]
        }
        fn actions(&self, s: &Self::State, out: &mut Vec<Self::Action>) {
            if s.ticks < 2 {
                out.push(Act::Tick(1_000));
            }
            if s.ops < 3 {
                let b = s.air.channel_payload(Channel::Beacon);
                out.push(Act::ReqBeacon(if b != [11, 1] { 1 } else { 2 }));
                if s.air.channel_payload(Channel::Control) != [8, 1] {
                    out.push(Act::ReqControl(1));
                }
                if s.air.channel_registered(Channel::Control) {
                    out.push(Act::RelControl);
                }
            }
            out.extend([Act::Adv(Channel::Beacon), Act::Adv(Channel::Control)]);
            if matches!(s.beacon_call, Some(InFlight::Register(_))) {
                out.push(Act::Reply(Channel::Beacon, true));
            }
            match s.control_call {
                Some(InFlight::Register(_)) => out.extend([
                    Act::Reply(Channel::Control, true),
                    Act::Reply(Channel::Control, false),
                ]),
                Some(InFlight::Unregister(_)) => out.push(Act::ControlUnregReply(true)),
                None => {}
            }
        }
        fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
            let mut s = state.clone();
            let at = s.air.instant(s.now);
            match action {
                Act::ReqBeacon(v) => {
                    s.ops += 1;
                    s.air.request_channel(Channel::Beacon, vec![11, v]);
                }
                Act::ReqControl(v) => {
                    s.ops += 1;
                    s.control_wanted = true;
                    let ch = if self.0 == Bug::ShareControlPayloadIntoBeacon {
                        Channel::Beacon
                    } else {
                        Channel::Control
                    };
                    s.air.request_channel(ch, vec![8, v]);
                }
                Act::RelControl => {
                    s.ops += 1;
                    s.control_wanted = false;
                    s.air.release_channel(Channel::Control);
                }
                Act::Adv(ch) => {
                    let beacon_busy = s.beacon_call.is_some();
                    let call = match ch {
                        Channel::Beacon => &mut s.beacon_call,
                        Channel::Control => &mut s.control_call,
                        Channel::Setup => return None,
                    };
                    let check = ch == Channel::Control
                        && s.control_wanted
                        && !s.control_failed
                        && !s.air.channel_registered(ch)
                        && self.0 == Bug::None;
                    let op = s.air.advance_channel(ch, at, call.is_some());
                    s.control_blocked_by_beacon |=
                        check && call.is_none() && beacon_busy && op.is_none();
                    if let Some(op) = op {
                        store_op(call, op);
                    }
                }
                Act::Reply(ch, ok) => {
                    let slot = match ch {
                        Channel::Beacon => &mut s.beacon_call,
                        Channel::Control => &mut s.control_call,
                        Channel::Setup => return None,
                    };
                    let Some(InFlight::Register(id)) = slot.take() else { return None };
                    if ch == Channel::Control {
                        s.control_failed = !ok;
                    }
                    s.air.channel_reply(ch, id, ok, at);
                }
                Act::ControlUnregReply(ok) => {
                    let Some(InFlight::Unregister(id)) = s.control_call.take() else { return None };
                    s.air.channel_removal_reply(Channel::Control, id, ok, at);
                }
                Act::Tick(ms) => {
                    s.ticks += 1;
                    s.now = s.now.saturating_add(ms);
                }
            }
            let b = s.air.channel_payload(Channel::Beacon);
            let c = s.air.channel_payload(Channel::Control);
            s.beacon_stomped |= !b.is_empty() && b[0] != 11;
            s.control_stomped |= !c.is_empty() && c[0] != 8;
            Some(s)
        }
        fn properties(&self) -> Vec<Property<Self>> {
            vec![
                prop!("beacon payload is never stomped by control channel", |s| !s.beacon_stomped),
                prop!("control payload is never stomped by beacon channel", |s| !s.control_stomped),
                prop!("in-flight beacon register never blocks control channel", |s| {
                    !s.control_blocked_by_beacon
                }),
            ]
        }
    }
    suite_tests!(
        "bluez_dual_channel",
        DualChannelModel,
        [(
            Bug::ShareControlPayloadIntoBeacon,
            "beacon payload is never stomped by control channel",
        )]
    );
}
