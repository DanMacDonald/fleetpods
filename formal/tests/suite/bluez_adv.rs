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
