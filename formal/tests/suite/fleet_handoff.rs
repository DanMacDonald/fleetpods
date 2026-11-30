use fleetpods::fleet::route::{Phase, Routing, Start};
use fleetpods::pods::link::{Claim, Connection, FailReason, Stage};
use fleetpods::types::{MonoMs, UnixMs};
use stateright::{Model, Property};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bug {
    None,
    InfiniteRedialOnFailedLink,
    StaleAdmissionRewindsConnecting,
    SelfRetainOnStaleSeatedCache,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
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

impl FleetHandoffModel {
    fn advance_session(&self, next: &mut HandoffState) {
        let intended = next.routing.intent() == fleetpods::fleet::route::Intent::Claim
            || matches!(next.routing.phase(), Phase::Connecting | Phase::WaitingCompletion);
        let (prev_gen, prev_stage) = (next.conn.generation(), next.conn.stage());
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
        vec![HandoffState::default()]
    }

    fn actions(&self, s: &Self::State, actions: &mut Vec<Self::Action>) {
        if s.routing.phase() == Phase::Idle {
            actions.push(HandoffAction::StartRoute);
        }
        if s.routing.phase() == Phase::WaitingAdmission {
            actions.push(HandoffAction::AdmitSuccess);
        }
        if s.stale_tx.is_some() && s.routing.phase() == Phase::Connecting {
            actions.push(HandoffAction::DeliverStaleAdmissionFailure);
        }
        if s.conn.stage().is_opening() {
            actions.extend([HandoffAction::LinkConnectFails, HandoffAction::LinkBecomesReady]);
        }
        if !s.retained_self && s.ticks == 0 && s.routing.phase() == Phase::Idle {
            actions.extend([
                HandoffAction::HelperAdmitsRequester { stale_cache_contains_requester: true },
                HandoffAction::HelperAdmitsRequester { stale_cache_contains_requester: false },
            ]);
        }
        if s.ticks < 6 {
            actions.extend([HandoffAction::Tick(1_000), HandoffAction::Tick(16_000)]);
        }
    }

    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let (local, peer) =
            (super::addr([0x10, 0, 0, 0, 0, 1]), super::addr([0x20, 0, 0, 0, 0, 1]));
        let mut next = state.clone();
        match action {
            HandoffAction::StartRoute => {
                if let Start::Sent { tx } = next.routing.start(peer) {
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
                let (cur, before) = (next.routing.tx(), next.routing.phase());
                if self.bug == Bug::StaleAdmissionRewindsConnecting {
                    next.routing.restart();
                } else {
                    let _ = next.routing.fail(stale, "busy", UnixMs(next.now.0));
                    let _ = next.routing.fail(cur, "busy", UnixMs(next.now.0));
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
                let mut helper = Routing::new();
                assert!(helper.accept_request(local, 1));
                let seated =
                    if stale_cache_contains_requester { vec![peer, local] } else { vec![peer] };
                let retain = if self.bug == Bug::SelfRetainOnStaleSeatedCache {
                    seated.iter().copied().find(|p| *p != peer)
                } else {
                    seated.iter().copied().find(|p| *p != peer && *p != local)
                };
                assert!(helper.grant(1, retain));
                next.retained_self |= helper.retain() == Some(local);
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
                    s.conn.stage() != Stage::Failed
                        || !matches!(
                            s.routing.phase(),
                            Phase::Connecting | Phase::WaitingCompletion
                        )
                },
            ),
        ]
    }
}

#[test]
fn production_fleet_handoff_satisfies_all_invariants() {
    super::verify("fleet_handoff", FleetHandoffModel { bug: Bug::None });
}

#[test]
fn replays_historical_fleet_handoff_bugs_and_catches_each_one() {
    super::replay(
        "fleet_handoff",
        [
            (
                Bug::InfiniteRedialOnFailedLink,
                "unreachable pods bound link opens to retry budget (<= 5)",
            ),
            (
                Bug::StaleAdmissionRewindsConnecting,
                "stale admission failure never rewinds Connecting phase",
            ),
            (Bug::SelfRetainOnStaleSeatedCache, "helper never retains the requester itself"),
        ]
        .map(|(b, p)| (b, p, FleetHandoffModel { bug: b })),
    );
}
