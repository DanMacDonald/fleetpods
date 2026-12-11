use fleetpods::linux::session::formal_air::{Action, Air};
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

impl Model for BluezAdvModel {
    type State = AdvState;
    type Action = Act;

    fn init_states(&self) -> Vec<Self::State> {
        vec![AdvState::default()]
    }

    fn actions(&self, s: &Self::State, actions: &mut Vec<Self::Action>) {
        if s.ticks < 3 {
            actions.extend([Act::Tick(500), Act::Tick(1_000), Act::Tick(5_000)]);
        }
        if s.req_ops < 3 {
            if s.adv.current != [1] {
                actions.push(Act::Request(1));
            }
            if s.adv.current != [2] && !s.adv.current.is_empty() {
                actions.push(Act::Request(2));
            }
            if s.adv.wanted {
                actions.push(Act::Release);
            }
        }
        actions.push(Act::Advance);
        match s.in_flight {
            Some(InFlight::Register(_)) => actions.extend([
                Act::RegisterReply(true),
                Act::RegisterReply(false),
                Act::RegisterTimeout(true),
                Act::RegisterTimeout(false),
            ]),
            Some(InFlight::Unregister(_)) => {
                actions.extend([Act::UnregisterReply(true), Act::UnregisterReply(false)])
            }
            None => {}
        }
        if s.last_prop_change.is_some() && s.bluez_has_slot && s.in_flight.is_none() {
            actions.push(Act::TxPowerSet);
        }
        if s.restarts < 1 && s.bluez_has_slot && s.in_flight.is_none() {
            actions.push(Act::BluezRelease);
        }
        if s.restarts < 1 && (s.bluez_has_slot || s.in_flight.is_some()) {
            actions.push(Act::BluezRestart);
        }
    }

    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut next = state.clone();
        let at = next.adv.instant(next.now);
        let settle_ms = if next.adv.tx_power_reported { 5_000 } else { 1_000 };
        match action {
            Act::Request(p) => {
                next.req_ops += 1;
                next.adv.request_advertisement(vec![p]);
                if self.0 == Bug::MutateInFlight
                    && (next.adv.registered || next.in_flight.is_some())
                {
                    next.mutated_in_flight |= next.in_flight.is_some();
                    next.adv.updated_at = Some(at);
                    next.last_prop_change = Some(next.now);
                } else if self.0 == Bug::OverlapUpdate
                    && next.adv.registered
                    && next.in_flight.is_none()
                {
                    next.overlapped_update |= next
                        .last_prop_change
                        .is_some_and(|prev| next.now.saturating_since(prev) < settle_ms);
                    next.adv.pending_update = false;
                    next.adv.updated_at = Some(at);
                    next.last_prop_change = Some(next.now);
                }
            }
            Act::Release => {
                next.req_ops += 1;
                next.adv.release_advertisement();
                next.withdrew_before_settle |= self.0 == Bug::SkipUpdateSettle
                    && next.in_flight.is_none()
                    && next.adv.registered
                    && next
                        .last_prop_change
                        .is_some_and(|prev| next.now.saturating_since(prev) < settle_ms);
            }
            Act::Advance => {
                if let Some(op) = next.adv.advance_advertisement(at, next.in_flight.is_some()) {
                    next.mutated_in_flight |= next.in_flight.is_some();
                    match op {
                        Action::Register(id) => {
                            next.overlapped_slot |= next.bluez_has_slot;
                            next.in_flight = Some(InFlight::Register(id));
                        }
                        Action::Update => {
                            next.overlapped_update |= next
                                .last_prop_change
                                .is_some_and(|prev| next.now.saturating_since(prev) < settle_ms);
                            next.last_prop_change = Some(next.now);
                        }
                        Action::Unregister(id) => {
                            next.withdrew_before_settle |= next
                                .last_prop_change
                                .is_some_and(|prev| next.now.saturating_since(prev) < settle_ms);
                            next.in_flight = Some(InFlight::Unregister(id));
                        }
                    }
                }
            }
            Act::RegisterReply(accepted) => {
                let Some(InFlight::Register(id)) = next.in_flight.take() else { return None };
                next.bluez_has_slot |= accepted;
                next.adv.advertisement_reply(id, accepted, at);
            }
            Act::RegisterTimeout(kept) => {
                let Some(InFlight::Register(id)) = next.in_flight.take() else { return None };
                next.bluez_has_slot |= kept;
                next.adv.advertisement_reply(id, false, at);
                if self.0 != Bug::SkipTimeoutCleanup {
                    next.adv.retire_advertisement();
                }
            }
            Act::UnregisterReply(removed) => {
                let Some(InFlight::Unregister(id)) = next.in_flight.take() else { return None };
                if removed {
                    next.bluez_has_slot = false;
                    next.last_prop_change = None;
                }
                next.adv.advertisement_removal_reply(id, removed, at);
            }
            Act::TxPowerSet => {
                next.adv.note_refresh_settled();
                next.last_prop_change = None;
            }
            Act::BluezRelease => {
                next.restarts += 1;
                next.bluez_has_slot = false;
                next.last_prop_change = None;
                next.adv.advertisement_removed();
            }
            Act::BluezRestart => {
                next.restarts += 1;
                (next.bluez_has_slot, next.in_flight, next.last_prop_change) = (false, None, None);
                next.adv.advertisement_removed();
                next.adv.reset_advertisement();
            }
            Act::Tick(ms) => {
                next.ticks += 1;
                next.now = next.now.saturating_add(ms);
            }
        }
        Some(next)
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
    use std::time::Duration;

    use fleetpods::linux::session::formal_air::{Action, Air, ScanDuty, ScanPhase};
    use fleetpods::pods::lifecycle::RequestId;
    use fleetpods::types::MonoMs;
    use stateright::{Model, Property};

    use super::super::addr;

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

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    enum AdvCall {
        Register(RequestId),
        Unregister(RequestId),
    }

    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    struct RadioState {
        air: Air,
        now: MonoMs,
        scan_call: Option<ScanCall>,
        adv_call: Option<AdvCall>,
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
        fn should_stop_scan(&self, air: &Air, at: std::time::Instant) -> bool {
            if self.0 == Bug::WantedKeepsScanRunningWhenWantScanFalse {
                (!air.want_scan() && !air.wanted) || air.pairing_paused(at)
            } else {
                air.should_stop_scan(at)
            }
        }
    }

    impl Model for BluezRadioModel {
        type State = RadioState;
        type Action = Act;

        fn init_states(&self) -> Vec<Self::State> {
            let mut duty_air = Air::default();
            duty_air.set_scan_duty(Some(ScanDuty {
                on: Duration::from_secs(10),
                off: Duration::from_secs(30),
            }));
            [Air::default(), duty_air]
                .into_iter()
                .map(|air| RadioState {
                    air,
                    now: MonoMs(0),
                    scan_call: None,
                    adv_call: None,
                    pairable_armed: false,
                    steps: 0,
                    launched_during_hold: false,
                    adv_launched_while_blocked: false,
                    pairable_without_pairing_hold: false,
                    scan_kept_running_when_unwanted: false,
                    missed_wake: false,
                })
                .collect()
        }

        fn actions(&self, s: &Self::State, actions: &mut Vec<Self::Action>) {
            if s.steps >= 6 {
                return;
            }
            actions.push(Act::ServiceRadio);
            if !s.air.want_scan() {
                actions.push(Act::SetWantScan(true));
            } else {
                actions.push(Act::SetWantScan(false));
            }
            if !s.air.wanted {
                actions.push(Act::RequestAdv);
            } else {
                actions.push(Act::ReleaseAdv);
            }
            actions.push(Act::SetAdvBlocked(!s.air.adv_blocked));
            let at = s.air.instant(s.now);
            if !s.air.hold().pairing_active(at) {
                actions.push(Act::StartPairingHold);
            }
            actions.push(Act::SetExternalPause(!s.air.hold().active(at)));
            actions.push(Act::ForeignConnect);
            actions.push(Act::ForeignBond);
            match s.scan_call {
                Some(ScanCall::Start) => {
                    actions.extend([Act::ScanReply(true), Act::ScanReply(false)]);
                }
                Some(ScanCall::Stop) => actions.push(Act::StopScanReply),
                None => {}
            }
            match s.adv_call {
                Some(AdvCall::Register(_)) => {
                    actions.extend([Act::AdvReply(true), Act::AdvReply(false)]);
                }
                Some(AdvCall::Unregister(_)) => {
                    actions.extend([Act::UnadvReply(true), Act::UnadvReply(false)]);
                }
                None => {}
            }
            actions.extend([Act::Tick(10_000), Act::Tick(30_000), Act::Tick(120_000)]);
        }

        fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
            let mut next = state.clone();
            next.steps += 1;
            let foreign = addr([0x99, 0x00, 0x00, 0x00, 0x00, 0x01]);
            let at = next.air.instant(next.now);
            match action {
                Act::SetWantScan(want) => next.air.set_want_scan(want),
                Act::RequestAdv => next.air.request_advertisement(vec![1]),
                Act::ReleaseAdv => next.air.release_advertisement(),
                Act::SetAdvBlocked(blocked) => next.air.adv_blocked = blocked,
                Act::StartPairingHold => next.air.hold_mut().pause_pairing(at),
                Act::SetExternalPause(paused) => next.air.hold_mut().set_external(paused, at),
                Act::ForeignConnect => next.air.hold_mut().observe_foreign(foreign, true, false, at),
                Act::ForeignBond => next.air.hold_mut().observe_foreign(foreign, true, true, at),
                Act::ServiceRadio => {
                    let hold_active = next.air.hold().active(at);
                    // Pairable service: armed strictly for explicit pairing holds.
                    next.pairable_armed = if self.0 == Bug::ExternalPauseArmsPairable {
                        hold_active
                    } else {
                        next.air.hold().pairing_active(at)
                    };
                    if next.pairable_armed && !next.air.hold().pairing_active(at) {
                        next.pairable_without_pairing_hold = true;
                    }
                    // Scan service.
                    if self.should_stop_scan(&next.air, at) || next.air.duty_stop_due(at) {
                        if next.air.scanning() && next.scan_call.is_none() {
                            next.scan_call = Some(ScanCall::Stop);
                        }
                    } else if next.air.scanning() && !next.air.want_scan() {
                        next.scan_kept_running_when_unwanted = true;
                    } else if !next.air.duty_resting(at)
                        && !next.air.scan_backoff_active(at)
                        && !next.air.scanning()
                        && next.scan_call.is_none()
                    {
                        if hold_active {
                            next.launched_during_hold = true;
                        }
                        next.scan_call = Some(ScanCall::Start);
                    }
                    // Advertisement service.
                    if let Some(op) = next.air.advance_advertisement(at, next.adv_call.is_some()) {
                        match op {
                            Action::Register(id) => {
                                if hold_active {
                                    next.launched_during_hold = true;
                                }
                                if next.air.adv_blocked {
                                    next.adv_launched_while_blocked = true;
                                }
                                next.adv_call = Some(AdvCall::Register(id));
                            }
                            Action::Update => {
                                if hold_active {
                                    next.launched_during_hold = true;
                                }
                                if next.air.adv_blocked {
                                    next.adv_launched_while_blocked = true;
                                }
                            }
                            Action::Unregister(id) => {
                                next.adv_call = Some(AdvCall::Unregister(id));
                            }
                        }
                    }
                    // Wake liveness check: whenever we are waiting on a hold, duty rest/stop, or
                    // scan backoff, a future wake deadline must exist.
                    let scan_wake = if self.0 == Bug::OmitHoldFromWake {
                        match next.air.scan_phase() {
                            ScanPhase::Idle => None,
                            ScanPhase::Active { duty_until, .. } => duty_until,
                            ScanPhase::Resting { until } | ScanPhase::Backoff { until } => {
                                Some(until)
                            }
                        }
                        .filter(|w| *w > at)
                    } else {
                        next.air.scan_wake(at)
                    };
                    let adv_wake = if self.0 == Bug::OmitHoldFromWake {
                        None
                    } else {
                        next.air.advertisement_wake(at)
                    };
                    if hold_active && next.air.want_scan() && scan_wake.is_none() {
                        next.missed_wake = true;
                    }
                    if hold_active
                        && next.air.wanted
                        && !next.air.adv_blocked
                        && next.adv_call.is_none()
                        && adv_wake.is_none()
                    {
                        next.missed_wake = true;
                    }
                    if next.air.want_scan()
                        && (next.air.duty_resting(at) || next.air.scan_backoff_active(at))
                        && scan_wake.is_none()
                    {
                        next.missed_wake = true;
                    }
                }
                Act::ScanReply(accepted) => {
                    let Some(ScanCall::Start) = next.scan_call.take() else { return None };
                    next.air.scan_result(accepted, at);
                    if accepted && self.should_stop_scan(&next.air, at) {
                        next.scan_call = Some(ScanCall::Stop);
                    } else if accepted && !next.air.want_scan() {
                        next.scan_kept_running_when_unwanted = true;
                    }
                }
                Act::StopScanReply => {
                    let Some(ScanCall::Stop) = next.scan_call.take() else { return None };
                    next.air.scan_stopped(at);
                }
                Act::AdvReply(accepted) => {
                    let Some(AdvCall::Register(id)) = next.adv_call.take() else { return None };
                    next.air.advertisement_reply(id, accepted, at);
                }
                Act::UnadvReply(removed) => {
                    let Some(AdvCall::Unregister(id)) = next.adv_call.take() else { return None };
                    next.air.advertisement_removal_reply(id, removed, at);
                }
                Act::Tick(ms) => {
                    next.now = next.now.saturating_add(ms);
                }
            }
            Some(next)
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
