use fleetpods::fleet::route::{Intent, Phase, Routing, Start};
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
enum Act {
    StartRoute,
    AdmitSuccess,
    DeliverStaleAdmissionFailure,
    LinkConnectFails,
    LinkBecomesReady,
    HelperAdmitsRequester(bool),
    Tick(u64),
}

struct FleetHandoffModel {
    bug: Bug,
}

impl Model for FleetHandoffModel {
    type State = HandoffState;
    type Action = Act;

    fn init_states(&self) -> Vec<Self::State> {
        vec![HandoffState::default()]
    }

    fn actions(&self, s: &Self::State, actions: &mut Vec<Self::Action>) {
        if s.routing.phase() == Phase::Idle {
            actions.push(Act::StartRoute);
        }
        if s.routing.phase() == Phase::WaitingAdmission {
            actions.push(Act::AdmitSuccess);
        }
        if s.stale_tx.is_some() && s.routing.phase() == Phase::Connecting {
            actions.push(Act::DeliverStaleAdmissionFailure);
        }
        if s.conn.stage().is_opening() {
            actions.extend([Act::LinkConnectFails, Act::LinkBecomesReady]);
        }
        if !s.retained_self && s.ticks == 0 && s.routing.phase() == Phase::Idle {
            actions.extend([Act::HelperAdmitsRequester(true), Act::HelperAdmitsRequester(false)]);
        }
        if s.ticks < 6 {
            actions.extend([Act::Tick(1_000), Act::Tick(16_000)]);
        }
    }

    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let (local, peer) =
            (super::addr([0x10, 0, 0, 0, 0, 1]), super::addr([0x20, 0, 0, 0, 0, 1]));
        let mut next = state.clone();
        match action {
            Act::StartRoute => {
                if let Start::Sent { tx } = next.routing.start(peer) {
                    next.stale_tx = Some(tx.saturating_sub(1));
                }
            }
            Act::AdmitSuccess => {
                let tx = next.routing.tx();
                let _ = next.routing.admit(tx, true, None);
                next.admitted_tx = Some(tx);
                if let Claim::Started(_) = next.conn.claim(next.now) {
                    next.open_count = next.open_count.saturating_add(1);
                }
            }
            Act::DeliverStaleAdmissionFailure => {
                let stale = next.stale_tx.take()?;
                let (cur, before) = (next.routing.tx(), next.routing.phase());
                if self.bug == Bug::StaleAdmissionRewindsConnecting {
                    next.routing.restart();
                } else {
                    let _ = next.routing.fail(stale, "busy", UnixMs(next.now.0));
                    let _ = next.routing.fail(cur, "busy", UnixMs(next.now.0));
                }
                next.rewound_connecting |=
                    before == Phase::Connecting && next.routing.phase() != Phase::Connecting;
            }
            Act::LinkConnectFails => {
                let gen = next.conn.generation();
                next.conn.setup_failed(gen, FailReason::Transport, next.now, true);
            }
            Act::LinkBecomesReady => {
                let gen = next.conn.generation();
                next.conn.note_bluez(true);
                next.conn.note_socket(true, gen);
                let _ = next.conn.mark_ready(gen);
                if let Some(tx) = next.admitted_tx {
                    let _ = next.routing.note_connecting(tx);
                    let _ = next.routing.complete(tx, true, UnixMs(next.now.0));
                }
            }
            Act::HelperAdmitsRequester(stale_cache) => {
                let mut helper = Routing::new();
                assert!(helper.accept_request(local, 1));
                let seated = if stale_cache { vec![peer, local] } else { vec![peer] };
                let retain = seated.into_iter().find(|&p| {
                    p != peer && (self.bug == Bug::SelfRetainOnStaleSeatedCache || p != local)
                });
                assert!(helper.grant(1, retain));
                next.retained_self |= helper.retain() == Some(local);
            }
            Act::Tick(ms) => {
                next.ticks += 1;
                next.now = next.now.saturating_add(ms);
            }
        }
        let intended = next.routing.intent() == Intent::Claim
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
        Some(next)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            prop!("unreachable pods bound link opens to retry budget (<= 5)", |s| {
                s.open_count <= 5
            }),
            prop!("stale admission failure never rewinds Connecting phase", |s| {
                !s.rewound_connecting
            }),
            prop!("helper never retains the requester itself", |s| !s.retained_self),
            prop!("failed link retires Connecting/WaitingCompletion route", |s| {
                s.conn.stage() != Stage::Failed
                    || !matches!(s.routing.phase(), Phase::Connecting | Phase::WaitingCompletion)
            }),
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
