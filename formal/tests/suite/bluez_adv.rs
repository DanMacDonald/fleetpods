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
    fn in_settle(&self, settle_ms: u64) -> bool {
        self.last_prop_change.is_some_and(|prev| self.now.saturating_since(prev) < settle_ms)
    }
}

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
            let cur = s.adv.channel_payload(Channel::Beacon);
            if cur != [1] {
                actions.push(Act::Request(1));
            }
            if cur != [2] && !cur.is_empty() {
                actions.push(Act::Request(2));
            }
            if s.adv.channel_wanted(Channel::Beacon) {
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
        let settle_ms =
            if next.adv.channel_tx_power_reported(Channel::Beacon) { 5_000 } else { 1_000 };
        match action {
            Act::Request(p) => {
                next.req_ops += 1;
                next.adv.request_channel(Channel::Beacon, vec![p]);
                if self.0 == Bug::MutateInFlight
                    && (next.adv.channel_registered(Channel::Beacon) || next.in_flight.is_some())
                {
                    next.mutated_in_flight |= next.in_flight.is_some();
                    next.adv.force_update_at(at);
                    next.last_prop_change = Some(next.now);
                } else if self.0 == Bug::OverlapUpdate
                    && next.adv.channel_registered(Channel::Beacon)
                    && next.in_flight.is_none()
                {
                    next.overlapped_update |= next.in_settle(settle_ms);
                    next.adv.force_update_at(at);
                    next.last_prop_change = Some(next.now);
                }
            }
            Act::Release => {
                next.req_ops += 1;
                next.adv.release_channel(Channel::Beacon);
                next.withdrew_before_settle |= self.0 == Bug::SkipUpdateSettle
                    && next.in_flight.is_none()
                    && next.adv.channel_registered(Channel::Beacon)
                    && next.in_settle(settle_ms);
            }
            Act::Advance => {
                if let Some(op) =
                    next.adv.advance_channel(Channel::Beacon, at, next.in_flight.is_some())
                {
                    next.mutated_in_flight |= next.in_flight.is_some();
                    match op {
                        Action::Register(id) => {
                            next.overlapped_slot |= next.bluez_has_slot;
                            next.in_flight = Some(InFlight::Register(id));
                        }
                        Action::Update => {
                            next.overlapped_update |= next.in_settle(settle_ms);
                            next.last_prop_change = Some(next.now);
                        }
                        Action::Unregister(id) => {
                            next.withdrew_before_settle |= next.in_settle(settle_ms);
                            next.in_flight = Some(InFlight::Unregister(id));
                        }
                    }
                }
            }
            Act::RegisterReply(accepted) => {
                let Some(InFlight::Register(id)) = next.in_flight.take() else { return None };
                next.bluez_has_slot |= accepted;
                next.adv.channel_reply(Channel::Beacon, id, accepted, at);
            }
            Act::RegisterTimeout(kept) => {
                let Some(InFlight::Register(id)) = next.in_flight.take() else { return None };
                next.bluez_has_slot |= kept;
                next.adv.channel_reply(Channel::Beacon, id, false, at);
                if self.0 != Bug::SkipTimeoutCleanup {
                    next.adv.retire_channel(Channel::Beacon);
                }
            }
            Act::UnregisterReply(removed) => {
                let Some(InFlight::Unregister(id)) = next.in_flight.take() else { return None };
                if removed {
                    next.bluez_has_slot = false;
                    next.last_prop_change = None;
                }
                next.adv.channel_removal_reply(Channel::Beacon, id, removed, at);
            }
            Act::TxPowerSet => {
                next.adv.note_channel_settled(Channel::Beacon);
                next.last_prop_change = None;
            }
            Act::BluezRelease => {
                next.restarts += 1;
                next.bluez_has_slot = false;
                next.last_prop_change = None;
                next.adv.channel_removed(Channel::Beacon);
            }
            Act::BluezRestart => {
                next.restarts += 1;
                (next.bluez_has_slot, next.in_flight, next.last_prop_change) = (false, None, None);
                next.adv.channel_removed(Channel::Beacon);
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
    use fleetpods::types::MonoMs;
    use stateright::{Model, Property};

    use super::super::addr;
    use super::{Channel, InFlight};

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
        fn should_stop_scan(&self, air: &Air, at: std::time::Instant) -> bool {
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
            let mut duty_air = Air::default();
            duty_air.set_scan_duty(Some(ScanDuty {
                on: Duration::from_secs(10),
                off: Duration::from_secs(30),
            }));
            [Air::default(), duty_air]
                .into_iter()
                .map(|air| RadioState { air, ..Default::default() })
                .collect()
        }

        fn actions(&self, s: &Self::State, actions: &mut Vec<Self::Action>) {
            if s.steps >= 6 {
                return;
            }
            actions.extend([
                Act::ServiceRadio,
                Act::SetWantScan(!s.air.want_scan()),
                if !s.air.channel_wanted(Channel::Beacon) {
                    Act::RequestAdv
                } else {
                    Act::ReleaseAdv
                },
                Act::SetAdvBlocked(!s.air.adv_blocked),
            ]);
            let at = s.air.instant(s.now);
            if !s.air.hold().pairing_active(at) {
                actions.push(Act::StartPairingHold);
            }
            actions.extend([
                Act::SetExternalPause(!s.air.hold().active(at)),
                Act::ForeignConnect,
                Act::ForeignBond,
            ]);
            match s.scan_call {
                Some(ScanCall::Start) => {
                    actions.extend([Act::ScanReply(true), Act::ScanReply(false)])
                }
                Some(ScanCall::Stop) => actions.push(Act::StopScanReply),
                None => {}
            }
            match s.adv_call {
                Some(InFlight::Register(_)) => {
                    actions.extend([Act::AdvReply(true), Act::AdvReply(false)])
                }
                Some(InFlight::Unregister(_)) => {
                    actions.extend([Act::UnadvReply(true), Act::UnadvReply(false)])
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
                Act::RequestAdv => next.air.request_channel(Channel::Beacon, vec![1]),
                Act::ReleaseAdv => next.air.release_channel(Channel::Beacon),
                Act::SetAdvBlocked(blocked) => next.air.adv_blocked = blocked,
                Act::StartPairingHold => next.air.hold_mut().pause_pairing(at),
                Act::SetExternalPause(paused) => next.air.hold_mut().set_external(paused, at),
                Act::ForeignConnect => {
                    next.air.hold_mut().observe_foreign(foreign, true, false, at)
                }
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
                    if let Some(op) =
                        next.air.advance_channel(Channel::Beacon, at, next.adv_call.is_some())
                    {
                        match op {
                            Action::Register(_) | Action::Update => {
                                next.launched_during_hold |= hold_active;
                                next.adv_launched_while_blocked |= next.air.adv_blocked;
                                if let Action::Register(id) = op {
                                    next.adv_call = Some(InFlight::Register(id));
                                }
                            }
                            Action::Unregister(id) => {
                                next.adv_call = Some(InFlight::Unregister(id))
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
                        next.air.channel_wake(Channel::Beacon, at)
                    };
                    if hold_active && next.air.want_scan() && scan_wake.is_none() {
                        next.missed_wake = true;
                    }
                    if hold_active
                        && next.air.channel_wanted(Channel::Beacon)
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
                    let Some(InFlight::Register(id)) = next.adv_call.take() else { return None };
                    next.air.channel_reply(Channel::Beacon, id, accepted, at);
                }
                Act::UnadvReply(removed) => {
                    let Some(InFlight::Unregister(id)) = next.adv_call.take() else { return None };
                    next.air.channel_removal_reply(Channel::Beacon, id, removed, at);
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

mod dual_channel {
    use fleetpods::linux::session::formal_air::{Action, Air, Channel};
    use fleetpods::pods::lifecycle::RequestId;
    use fleetpods::types::MonoMs;
    use stateright::{Model, Property};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Bug {
        None,
        ShareControlPayloadIntoBeacon,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    enum Call {
        Register(RequestId),
        Unregister(RequestId),
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
    struct State {
        air: Air,
        now: MonoMs,
        beacon_call: Option<Call>,
        control_call: Option<Call>,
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
        AdvBeacon,
        AdvControl,
        BeaconReply(bool),
        ControlReply(bool),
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

        fn actions(&self, s: &Self::State, actions: &mut Vec<Self::Action>) {
            if s.ticks < 2 {
                actions.push(Act::Tick(1_000));
            }
            if s.ops < 3 {
                if s.air.channel_payload(Channel::Beacon) != [11, 1] {
                    actions.push(Act::ReqBeacon(1));
                }
                if s.air.channel_payload(Channel::Beacon) == [11, 1] {
                    actions.push(Act::ReqBeacon(2));
                }
                if s.air.channel_payload(Channel::Control) != [8, 1] {
                    actions.push(Act::ReqControl(1));
                }
                if s.air.channel_registered(Channel::Control) {
                    actions.push(Act::RelControl);
                }
            }
            actions.push(Act::AdvBeacon);
            actions.push(Act::AdvControl);
            if let Some(Call::Register(_)) = s.beacon_call {
                actions.push(Act::BeaconReply(true));
            }
            match s.control_call {
                Some(Call::Register(_)) => {
                    actions.extend([Act::ControlReply(true), Act::ControlReply(false)]);
                }
                Some(Call::Unregister(_)) => actions.push(Act::ControlUnregReply(true)),
                None => {}
            }
        }

        fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
            let mut next = state.clone();
            let at = next.air.instant(next.now);
            match action {
                Act::ReqBeacon(v) => {
                    next.ops += 1;
                    next.air.request_channel(Channel::Beacon, vec![11, v]);
                }
                Act::ReqControl(v) => {
                    next.ops += 1;
                    next.control_wanted = true;
                    if self.0 == Bug::ShareControlPayloadIntoBeacon {
                        next.air.request_channel(Channel::Beacon, vec![8, v]);
                    } else {
                        next.air.request_channel(Channel::Control, vec![8, v]);
                    }
                }
                Act::RelControl => {
                    next.ops += 1;
                    next.control_wanted = false;
                    next.air.release_channel(Channel::Control);
                }
                Act::AdvBeacon => {
                    if let Some(op) =
                        next.air.advance_channel(Channel::Beacon, at, next.beacon_call.is_some())
                    {
                        match op {
                            Action::Register(id) => next.beacon_call = Some(Call::Register(id)),
                            Action::Update => {}
                            Action::Unregister(id) => next.beacon_call = Some(Call::Unregister(id)),
                        }
                    }
                }
                Act::AdvControl => {
                    let should_register = next.control_wanted
                        && !next.control_failed
                        && !next.air.channel_registered(Channel::Control)
                        && self.0 == Bug::None;
                    let op =
                        next.air.advance_channel(Channel::Control, at, next.control_call.is_some());
                    if should_register
                        && next.control_call.is_none()
                        && next.beacon_call.is_some()
                        && op.is_none()
                    {
                        next.control_blocked_by_beacon = true;
                    }
                    if let Some(op) = op {
                        match op {
                            Action::Register(id) => next.control_call = Some(Call::Register(id)),
                            Action::Update => {}
                            Action::Unregister(id) => {
                                next.control_call = Some(Call::Unregister(id))
                            }
                        }
                    }
                }
                Act::BeaconReply(ok) => {
                    let Some(Call::Register(id)) = next.beacon_call.take() else { return None };
                    next.air.channel_reply(Channel::Beacon, id, ok, at);
                }
                Act::ControlReply(ok) => {
                    let Some(Call::Register(id)) = next.control_call.take() else { return None };
                    next.control_failed = !ok;
                    next.air.channel_reply(Channel::Control, id, ok, at);
                }
                Act::ControlUnregReply(ok) => {
                    let Some(Call::Unregister(id)) = next.control_call.take() else { return None };
                    next.air.channel_removal_reply(Channel::Control, id, ok, at);
                }
                Act::Tick(ms) => {
                    next.ticks += 1;
                    next.now = next.now.saturating_add(ms);
                }
            }
            let b = next.air.channel_payload(Channel::Beacon);
            let c = next.air.channel_payload(Channel::Control);
            next.beacon_stomped |= !b.is_empty() && b[0] != 11;
            next.control_stomped |= !c.is_empty() && c[0] != 8;
            Some(next)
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
