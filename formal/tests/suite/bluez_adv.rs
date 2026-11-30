use fleetpods::linux::session::formal_air::{Action, AdvMachine, InFlight};
use fleetpods::types::MonoMs;
use stateright::{Model, Property};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bug {
    None,
    MutateInFlight,
    SkipUpdateSettle,
    SkipTimeoutCleanup,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct AdvState {
    adv: AdvMachine,
    now: MonoMs,
    in_flight: Option<InFlight>,
    bluez_has_slot: bool,
    last_prop_change: Option<MonoMs>,
    ticks: u8,
    req_ops: u8,
    restarts: u8,
    mutated_in_flight: bool,
    withdrew_before_settle: bool,
    overlapped_slot: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum AdvAction {
    Request(u8),
    Release,
    Advance,
    RegisterReply { accepted: bool },
    RegisterTimeout { bluez_kept_slot: bool },
    UnregisterReply { removed: bool },
    BluezRelease,
    BluezRestart,
    Tick(u64),
}

struct BluezAdvModel {
    bug: Bug,
}

impl Model for BluezAdvModel {
    type State = AdvState;
    type Action = AdvAction;

    fn init_states(&self) -> Vec<Self::State> {
        vec![AdvState::default()]
    }

    fn actions(&self, s: &Self::State, actions: &mut Vec<Self::Action>) {
        if s.ticks < 3 {
            actions.extend([AdvAction::Tick(500), AdvAction::Tick(1_000), AdvAction::Tick(5_000)]);
        }
        if s.req_ops < 3 {
            if s.adv.payload() != [1] {
                actions.push(AdvAction::Request(1));
            }
            if s.adv.payload() != [2] && !s.adv.payload().is_empty() {
                actions.push(AdvAction::Request(2));
            }
            if s.adv.wanted() {
                actions.push(AdvAction::Release);
            }
        }
        actions.push(AdvAction::Advance);
        match s.in_flight {
            Some(InFlight::Register(_)) => actions.extend([
                AdvAction::RegisterReply { accepted: true },
                AdvAction::RegisterReply { accepted: false },
                AdvAction::RegisterTimeout { bluez_kept_slot: true },
                AdvAction::RegisterTimeout { bluez_kept_slot: false },
            ]),
            Some(InFlight::Unregister(_)) => actions.extend([
                AdvAction::UnregisterReply { removed: true },
                AdvAction::UnregisterReply { removed: false },
            ]),
            None => {}
        }
        if s.restarts < 1 && s.bluez_has_slot && s.in_flight.is_none() {
            actions.push(AdvAction::BluezRelease);
        }
        if s.restarts < 1 && (s.bluez_has_slot || s.in_flight.is_some()) {
            actions.push(AdvAction::BluezRestart);
        }
    }

    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut next = state.clone();
        match action {
            AdvAction::Request(payload) => {
                next.req_ops += 1;
                next.adv.request(vec![payload]);
                let can_update = match self.bug {
                    Bug::MutateInFlight => next.adv.registered() || next.in_flight.is_some(),
                    _ => next.adv.can_update(next.in_flight),
                };
                if can_update {
                    if next.in_flight.is_some() {
                        next.mutated_in_flight = true;
                    }
                    next.adv.note_update_sent(next.now);
                    next.last_prop_change = Some(next.now);
                } else if matches!(next.in_flight, Some(InFlight::Register(_))) {
                    next.adv.defer_update();
                }
            }
            AdvAction::Release => {
                next.req_ops += 1;
                next.adv.release();
                if self.bug == Bug::SkipUpdateSettle
                    && next.in_flight.is_none()
                    && next.adv.registered()
                    && next.last_prop_change.is_some_and(|at| next.now.saturating_since(at) < 1_000)
                {
                    next.withdrew_before_settle = true;
                }
            }
            AdvAction::Advance => {
                if let Some(op) = next.adv.advance(next.now, next.in_flight) {
                    if next.in_flight.is_some() {
                        next.mutated_in_flight = true;
                    }
                    match op {
                        Action::Register(id) => {
                            if next.bluez_has_slot {
                                next.overlapped_slot = true;
                            }
                            next.in_flight = Some(InFlight::Register(id));
                        }
                        Action::Unregister(id) => {
                            if next
                                .last_prop_change
                                .is_some_and(|at| next.now.saturating_since(at) < 1_000)
                            {
                                next.withdrew_before_settle = true;
                            }
                            next.in_flight = Some(InFlight::Unregister(id));
                        }
                    }
                }
            }
            AdvAction::RegisterReply { accepted } => {
                let Some(InFlight::Register(id)) = next.in_flight.take() else { return None };
                if accepted {
                    next.bluez_has_slot = true;
                }
                next.adv.register_reply(id, accepted, next.now);
                if next.adv.take_deferred_update() && next.adv.can_update(next.in_flight) {
                    next.adv.note_update_sent(next.now);
                    next.last_prop_change = Some(next.now);
                }
            }
            AdvAction::RegisterTimeout { bluez_kept_slot } => {
                let Some(InFlight::Register(id)) = next.in_flight.take() else { return None };
                if bluez_kept_slot {
                    next.bluez_has_slot = true;
                }
                if self.bug == Bug::SkipTimeoutCleanup {
                    next.adv.register_reply(id, false, next.now);
                } else {
                    next.adv.register_timeout(id, next.now);
                }
            }
            AdvAction::UnregisterReply { removed } => {
                let Some(InFlight::Unregister(id)) = next.in_flight.take() else { return None };
                if removed {
                    next.bluez_has_slot = false;
                }
                next.adv.unregister_reply(id, removed, next.now);
            }
            AdvAction::BluezRelease => {
                next.restarts += 1;
                next.bluez_has_slot = false;
                next.adv.release_callback();
            }
            AdvAction::BluezRestart => {
                next.restarts += 1;
                (next.bluez_has_slot, next.in_flight, next.last_prop_change) = (false, None, None);
                next.adv.bluez_restarted();
            }
            AdvAction::Tick(ms) => {
                next.ticks += 1;
                next.now = next.now.saturating_add(ms);
            }
        }
        Some(next)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::<Self>::always("never mutate or overlap in-flight adv call", |_, s| {
                !s.mutated_in_flight
            }),
            Property::<Self>::always("never withdraw inside 1s update settle window", |_, s| {
                !s.withdrew_before_settle
            }),
            Property::<Self>::always("never re-register over an uncleared BlueZ slot", |_, s| {
                !s.overlapped_slot
            }),
            Property::<Self>::always("attempt budget stays within policy limit", |_, s| {
                s.adv.budget() <= 5
            }),
        ]
    }
}

#[test]
fn production_bluez_advertisement_satisfies_all_invariants() {
    super::verify("bluez_adv", BluezAdvModel { bug: Bug::None });
}

#[test]
fn replays_historical_bluez_adv_bugs_and_catches_each_one() {
    super::replay(
        "bluez_adv",
        [
            (Bug::MutateInFlight, "never mutate or overlap in-flight adv call"),
            (Bug::SkipUpdateSettle, "never withdraw inside 1s update settle window"),
            (Bug::SkipTimeoutCleanup, "never re-register over an uncleared BlueZ slot"),
        ]
        .map(|(b, p)| (b, p, BluezAdvModel { bug: b })),
    );
}
