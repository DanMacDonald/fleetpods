use fleetpods::fleet::route::{Phase, Routing, Start};
use fleetpods::pods::link::{Claim, Connection, FailReason, Stage};
use fleetpods::types::{Address, MonoMs, UnixMs};
use stateright::{Checker, Model, Property};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bug {
    None,
    /// Historical bug 3c70235: an admitted route (`Phase::Connecting`) keeps
    /// `connection_intended == true` even after `Connection` exhausts its
    /// retry budget and enters `Stage::Failed`, causing an infinite 16 s redial
    /// loop on unreachable pods.
    InfiniteRedialOnFailedLink,
    /// Historical bug d466528: a late/stale BLE `Admission(Err)` packet
    /// rewinds a requester that has already moved on to `Phase::Connecting`.
    StaleAdmissionRewindsConnecting,
    /// Historical bug ddf2ebc: a stale `seated` peer cache causes the helper
    /// to retain the requester itself instead of filtering it out.
    SelfRetainOnStaleSeatedCache,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct HandoffState {
    routing: Routing,
    conn: Connection,
    now: MonoMs,
    open_count: u8,
    admitted_tx: Option<u64>,
    stale_tx: Option<u64>,
    retained_self: bool,
    rewound_connecting: bool,
    ticks: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum HandoffAction {
    StartRoute,
    AdmitSuccess,
    DeliverStaleAdmissionFailure,
    LinkConnectFails,
    LinkBecomesReady,
    HelperAdmitsRequester { stale_cache_contains_requester: bool },
    Tick(u64),
}

struct FleetHandoffModel {
    bug: Bug,
}

fn local_addr() -> Address {
    Address::new([0x10, 0, 0, 0, 0, 1]).unwrap()
}

fn peer_addr() -> Address {
    Address::new([0x20, 0, 0, 0, 0, 1]).unwrap()
}

impl FleetHandoffModel {
    fn advance_session(&self, next: &mut HandoffState) {
        let intended = next.routing.intent() == fleetpods::fleet::route::Intent::Claim
            || matches!(next.routing.phase(), Phase::Connecting | Phase::WaitingCompletion);
        let prev_gen = next.conn.generation();
        let prev_stage = next.conn.stage();
        next.conn.on_tick(next.now, intended);
        if next.conn.generation() != prev_gen
            || (!prev_stage.is_opening() && next.conn.stage().is_opening())
        {
            next.open_count = next.open_count.saturating_add(1);
        }
        if self.bug != Bug::InfiniteRedialOnFailedLink
            && next.conn.stage() == Stage::Failed
            && matches!(next.routing.phase(), Phase::Connecting | Phase::WaitingCompletion)
        {
            next.routing.restart();
        }
    }
}

impl Model for FleetHandoffModel {
    type State = HandoffState;
    type Action = HandoffAction;

    fn init_states(&self) -> Vec<Self::State> {
        vec![HandoffState {
            routing: Routing::new(),
            conn: Connection::new(),
            now: MonoMs(0),
            open_count: 0,
            admitted_tx: None,
            stale_tx: None,
            retained_self: false,
            rewound_connecting: false,
            ticks: 0,
        }]
    }

    fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
        if state.routing.phase() == Phase::Idle {
            actions.push(HandoffAction::StartRoute);
        }
        if state.routing.phase() == Phase::WaitingAdmission {
            actions.push(HandoffAction::AdmitSuccess);
        }
        if state.stale_tx.is_some() && state.routing.phase() == Phase::Connecting {
            actions.push(HandoffAction::DeliverStaleAdmissionFailure);
        }
        if state.conn.stage().is_opening() {
            actions.push(HandoffAction::LinkConnectFails);
            actions.push(HandoffAction::LinkBecomesReady);
        }
        if !state.retained_self && state.ticks == 0 && state.routing.phase() == Phase::Idle {
            actions.push(HandoffAction::HelperAdmitsRequester {
                stale_cache_contains_requester: true,
            });
            actions.push(HandoffAction::HelperAdmitsRequester {
                stale_cache_contains_requester: false,
            });
        }
        if state.ticks < 6 {
            actions.push(HandoffAction::Tick(1_000));
            actions.push(HandoffAction::Tick(16_000));
        }
    }

    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut next = state.clone();
        match action {
            HandoffAction::StartRoute => {
                if let Start::Sent { tx } = next.routing.start(peer_addr()) {
                    next.stale_tx = Some(tx.saturating_sub(1));
                }
            }
            HandoffAction::AdmitSuccess => {
                let tx = next.routing.tx();
                let _ = next.routing.admit(tx, true, None);
                next.admitted_tx = Some(tx);
                if let Claim::Started(_) = next.conn.claim(next.now) {
                    next.open_count = next.open_count.saturating_add(1);
                }
            }
            HandoffAction::DeliverStaleAdmissionFailure => {
                let stale = next.stale_tx.take()?;
                let current_tx = next.routing.tx();
                let before = next.routing.phase();
                if self.bug == Bug::StaleAdmissionRewindsConnecting {
                    next.routing.restart();
                } else {
                    let _ = next.routing.fail(stale, "busy", UnixMs(next.now.0));
                    let _ = next.routing.fail(current_tx, "busy", UnixMs(next.now.0));
                }
                if before == Phase::Connecting && next.routing.phase() != Phase::Connecting {
                    next.rewound_connecting = true;
                }
            }
            HandoffAction::LinkConnectFails => {
                let gen = next.conn.generation();
                next.conn.setup_failed(gen, FailReason::Transport, next.now, true);
            }
            HandoffAction::LinkBecomesReady => {
                let gen = next.conn.generation();
                next.conn.note_bluez(true);
                next.conn.note_socket(true, gen);
                let _ = next.conn.mark_ready(gen);
                if let Some(tx) = next.admitted_tx {
                    let _ = next.routing.note_connecting(tx);
                    let _ = next.routing.complete(tx, true, UnixMs(next.now.0));
                }
            }
            HandoffAction::HelperAdmitsRequester { stale_cache_contains_requester } => {
                let requester = local_addr();
                let mut helper = Routing::new();
                assert!(helper.accept_request(requester, 1));
                let seated = if stale_cache_contains_requester {
                    vec![peer_addr(), requester]
                } else {
                    vec![peer_addr()]
                };
                let retain = if self.bug == Bug::SelfRetainOnStaleSeatedCache {
                    seated.iter().copied().find(|p| *p != peer_addr())
                } else {
                    // Production filter: never retain the requester itself.
                    seated.iter().copied().find(|p| *p != peer_addr() && *p != requester)
                };
                assert!(helper.grant(1, retain));
                if helper.retain() == Some(requester) {
                    next.retained_self = true;
                }
            }
            HandoffAction::Tick(ms) => {
                next.ticks += 1;
                next.now = next.now.saturating_add(ms);
            }
        }
        self.advance_session(&mut next);
        Some(next)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::<Self>::always(
                "unreachable pods bound link opens to retry budget (<= 5)",
                |_, s| s.open_count <= 5,
            ),
            Property::<Self>::always(
                "stale admission failure never rewinds Connecting phase",
                |_, s| !s.rewound_connecting,
            ),
            Property::<Self>::always("helper never retains the requester itself", |_, s| {
                !s.retained_self
            }),
            Property::<Self>::always(
                "failed link retires Connecting/WaitingCompletion route",
                |_, s| {
                    if s.conn.stage() == Stage::Failed {
                        !matches!(s.routing.phase(), Phase::Connecting | Phase::WaitingCompletion)
                    } else {
                        true
                    }
                },
            ),
        ]
    }
}

#[test]
fn production_fleet_handoff_satisfies_all_invariants() {
    let checker =
        FleetHandoffModel { bug: Bug::None }.checker().threads(num_cpus()).spawn_bfs().join();
    checker.assert_properties();
    eprintln!(
        "fleet_handoff: verified {} unique states ({} total)",
        checker.unique_state_count(),
        checker.state_count()
    );
}

#[test]
fn replays_historical_fleet_handoff_bugs_and_catches_each_one() {
    for (bug, prop) in [
        (
            Bug::InfiniteRedialOnFailedLink,
            "unreachable pods bound link opens to retry budget (<= 5)",
        ),
        (
            Bug::StaleAdmissionRewindsConnecting,
            "stale admission failure never rewinds Connecting phase",
        ),
        (Bug::SelfRetainOnStaleSeatedCache, "helper never retains the requester itself"),
    ] {
        let checker = FleetHandoffModel { bug }.checker().threads(num_cpus()).spawn_bfs().join();
        let path = checker
            .discovery(prop)
            .unwrap_or_else(|| panic!("expected counterexample for {bug:?} on {prop:?}"));
        eprintln!(
            "fleet_handoff negative test {bug:?}: caught in {} steps",
            path.into_actions().len()
        );
    }
}

fn num_cpus() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}
