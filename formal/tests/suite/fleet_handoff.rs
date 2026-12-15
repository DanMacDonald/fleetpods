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
enum Act {
    StartRoute,
    AdmitSuccess,
    DeliverStaleAdmissionFailure,
    LinkConnectFails,
    LinkBecomesReady,
    HelperAdmitsRequester(bool),
    Tick(u64),
}
struct FleetHandoffModel(Bug);
impl Model for FleetHandoffModel {
    type State = HandoffState;
    type Action = Act;
    fn init_states(&self) -> Vec<Self::State> {
        vec![HandoffState::default()]
    }
    fn actions(&self, s: &Self::State, out: &mut Vec<Self::Action>) {
        if s.routing.phase == Phase::Idle {
            out.push(Act::StartRoute);
            if !s.retained_self && s.ticks == 0 {
                out.extend([Act::HelperAdmitsRequester(true), Act::HelperAdmitsRequester(false)]);
            }
        }
        if s.routing.phase == Phase::WaitingAdmission {
            out.push(Act::AdmitSuccess);
        }
        if s.stale_tx.is_some() && s.routing.phase == Phase::Connecting {
            out.push(Act::DeliverStaleAdmissionFailure);
        }
        if s.conn.stage().is_opening() {
            out.extend([Act::LinkConnectFails, Act::LinkBecomesReady]);
        }
        if s.ticks < 6 {
            out.extend([Act::Tick(1_000), Act::Tick(16_000)]);
        }
    }
    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let (local, peer) = (super::host(1), super::host(2));
        let mut s = state.clone();
        match action {
            Act::StartRoute => {
                if let Start::Sent { tx } = s.routing.start(peer) {
                    s.stale_tx = Some(tx.saturating_sub(1));
                }
            }
            Act::AdmitSuccess => {
                let tx = s.routing.tx;
                let _ = s.routing.admit(tx, None);
                s.admitted_tx = Some(tx);
                if matches!(s.conn.claim(s.now), Claim::Started(_)) {
                    s.open_count = s.open_count.saturating_add(1);
                }
            }
            Act::DeliverStaleAdmissionFailure => {
                let stale = s.stale_tx.take()?;
                let (cur, before) = (s.routing.tx, s.routing.phase);
                if self.0 == Bug::StaleAdmissionRewindsConnecting {
                    s.routing.restart();
                } else {
                    let _ = s.routing.fail(stale, "busy", UnixMs(s.now.0));
                    let _ = s.routing.fail(cur, "busy", UnixMs(s.now.0));
                }
                s.rewound_connecting |=
                    before == Phase::Connecting && s.routing.phase != Phase::Connecting;
            }
            Act::LinkConnectFails => {
                let gen = s.conn.generation;
                s.conn.setup_failed(gen, FailReason::Transport, s.now, true);
            }
            Act::LinkBecomesReady => {
                let gen = s.conn.generation;
                s.conn.bluez = Some(true);
                s.conn.note_socket(true, gen);
                let _ = s.conn.mark_ready(gen);
                if let Some(tx) = s.admitted_tx {
                    let _ = s.routing.note_connecting(tx);
                    let _ = s.routing.complete(tx, true, UnixMs(s.now.0));
                }
            }
            Act::HelperAdmitsRequester(stale) => {
                let mut helper = Routing::default();
                assert!(helper.accept_request(local, 1));
                let seated = if stale { vec![peer, local] } else { vec![peer] };
                let retain = seated.into_iter().find(|&p| {
                    p != peer && (self.0 == Bug::SelfRetainOnStaleSeatedCache || p != local)
                });
                assert!(helper.grant(1, retain));
                s.retained_self |= helper.retain == Some(local);
            }
            Act::Tick(ms) => {
                s.ticks += 1;
                s.now = s.now.saturating_add(ms);
            }
        }
        let intended = matches!(s.routing.phase, Phase::Connecting | Phase::WaitingCompletion);
        let (prev_gen, prev_stage) = (s.conn.generation, s.conn.stage());
        s.conn.on_tick(s.now, intended);
        if s.conn.generation != prev_gen
            || (!prev_stage.is_opening() && s.conn.stage().is_opening())
        {
            s.open_count = s.open_count.saturating_add(1);
        }
        if self.0 != Bug::InfiniteRedialOnFailedLink && s.conn.stage() == Stage::Failed && intended
        {
            s.routing.restart();
        }
        Some(s)
    }
    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            prop!("unreachable pods bound link opens to retry budget (<= 5)", |s| s.open_count
                <= 5),
            prop!("stale admission failure never rewinds Connecting phase", |s| {
                !s.rewound_connecting
            }),
            prop!("helper never retains the requester itself", |s| !s.retained_self),
            prop!("failed link retires Connecting/WaitingCompletion route", |s| {
                s.conn.stage() != Stage::Failed
                    || !matches!(s.routing.phase, Phase::Connecting | Phase::WaitingCompletion)
            }),
        ]
    }
}
suite_tests!(
    "fleet_handoff",
    FleetHandoffModel,
    [
        (
            Bug::InfiniteRedialOnFailedLink,
            "unreachable pods bound link opens to retry budget (<= 5)"
        ),
        (
            Bug::StaleAdmissionRewindsConnecting,
            "stale admission failure never rewinds Connecting phase"
        ),
        (Bug::SelfRetainOnStaleSeatedCache, "helper never retains the requester itself"),
    ]
);
mod three_host {
    use super::super::host;
    use fleetpods::fleet::route::{Intent, Phase, Routing, Start};
    use fleetpods::types::{MonoMs, UnixMs};
    use stateright::{Model, Property};
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Bug {
        None,
        EvictIdleRemoteAudioOwner,
        StuckPendingAdmission,
        UpgradeRestartsTx,
    }
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    enum Host {
        A,
        B,
    }
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    enum Prereq {
        LinkRelease(MonoMs),
        PriorityAck(MonoMs),
    }
    #[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
    struct ThreeHostState {
        audio_owner: Option<Host>,
        audio_playing: bool,
        helper: Routing,
        requester: Routing,
        requester_intent: Intent,
        pending: Option<Prereq>,
        now: MonoMs,
        steps: u8,
        evicted_remote_owner: bool,
        pending_stuck_after_timeout: bool,
        upgrade_broke_or_restarted_tx: bool,
    }
    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    enum Act {
        RequesterStartsBackground,
        RequesterUpgradesToClaim(bool),
        HelperReceivesRequest,
        PrereqSucceeds,
        PrereqLinkLost,
        Tick(u64),
    }
    struct ThreeHostAdmissionModel(Bug);
    fn fail_both(s: &mut ThreeHostState, reason: &'static str) {
        let tx = s.helper.tx;
        let _ = s.helper.fail(tx, reason, UnixMs(s.now.0));
        let _ = s.requester.fail(tx, reason, UnixMs(s.now.0));
    }
    impl Model for ThreeHostAdmissionModel {
        type State = ThreeHostState;
        type Action = Act;
        fn init_states(&self) -> Vec<Self::State> {
            [
                (Some(Host::B), true),
                (Some(Host::B), false),
                (Some(Host::A), true),
                (Some(Host::A), false),
                (None, false),
            ]
            .into_iter()
            .map(|(audio_owner, audio_playing)| ThreeHostState {
                audio_owner,
                audio_playing,
                now: MonoMs(1_000),
                ..Default::default()
            })
            .collect()
        }
        fn actions(&self, s: &Self::State, out: &mut Vec<Self::Action>) {
            if s.steps >= 5 {
                return;
            }
            if s.requester.phase == Phase::Idle {
                out.push(Act::RequesterStartsBackground);
            }
            if matches!(
                s.requester.phase,
                Phase::WaitingAdmission | Phase::Connecting | Phase::WaitingCompletion
            ) {
                out.extend([
                    Act::RequesterUpgradesToClaim(false),
                    Act::RequesterUpgradesToClaim(true),
                ]);
            }
            if s.requester.phase == Phase::WaitingAdmission && s.helper.phase == Phase::Idle {
                out.push(Act::HelperReceivesRequest);
            }
            if s.pending.is_some() {
                out.extend([Act::PrereqSucceeds, Act::PrereqLinkLost]);
            }
            out.extend([Act::Tick(5_000), Act::Tick(8_000)]);
        }
        fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
            let (a, b, c) = (host(1), host(2), host(3));
            let mut s = state.clone();
            s.steps += 1;
            match action {
                Act::RequesterStartsBackground => {
                    let _ = s.requester.start(a);
                }
                Act::RequesterUpgradesToClaim(claim_seat) => {
                    let before_tx = s.requester.tx;
                    let ok =
                        matches!(s.requester.phase, Phase::WaitingAdmission | Phase::Connecting)
                            || (!claim_seat && s.requester.phase == Phase::WaitingCompletion);
                    if ok {
                        if self.0 == Bug::UpgradeRestartsTx {
                            s.requester.restart();
                            if matches!(s.requester.start(a), Start::Sent { .. }) {
                                s.requester_intent = Intent::Claim;
                            }
                            s.upgrade_broke_or_restarted_tx |= s.requester.tx != before_tx;
                        } else {
                            s.requester_intent = Intent::Claim;
                            s.upgrade_broke_or_restarted_tx |=
                                s.requester.tx != before_tx || s.requester_intent != Intent::Claim;
                        }
                    }
                }
                Act::HelperReceivesRequest => {
                    let tx = s.requester.tx;
                    let keep_remote = s.audio_owner == Some(Host::B)
                        && (s.audio_playing || self.0 != Bug::EvictIdleRemoteAudioOwner);
                    let retain = if keep_remote { b } else { a };
                    s.evicted_remote_owner |= s.audio_owner == Some(Host::B) && retain != b;
                    assert!(s.helper.accept_request(c, tx));
                    assert!(s.helper.grant(tx, Some(retain)));
                    s.pending = Some(if retain != a {
                        Prereq::LinkRelease(s.now.saturating_add(8_000))
                    } else {
                        Prereq::PriorityAck(s.now.saturating_add(5_000))
                    });
                }
                Act::PrereqSucceeds => {
                    s.pending.take()?;
                    let _ = s.requester.admit(s.helper.tx, s.helper.retain);
                }
                Act::PrereqLinkLost => {
                    s.pending.take()?;
                    fail_both(&mut s, "control_unavailable");
                }
                Act::Tick(ms) => {
                    s.now = s.now.saturating_add(ms);
                    if let Some(Prereq::LinkRelease(u) | Prereq::PriorityAck(u)) = s.pending {
                        if s.now >= u {
                            if self.0 == Bug::StuckPendingAdmission {
                                s.pending_stuck_after_timeout = true;
                            } else {
                                s.pending = None;
                                fail_both(&mut s, "timed_out");
                            }
                        }
                    }
                }
            }
            Some(s)
        }
        fn properties(&self) -> Vec<Property<Self>> {
            vec![
                prop!(
                    "full-seat admission retains seated remote audio owner (idle or playing)",
                    |s| { !s.evicted_remote_owner }
                ),
                prop!("PendingAdmission always retires on timeout or link loss", |s| {
                    !s.pending_stuck_after_timeout
                }),
                prop!("upgrading an in-flight route claims audio without restarting tx", |s| {
                    !s.upgrade_broke_or_restarted_tx
                }),
            ]
        }
    }
    suite_tests!(
        "fleet_handoff_three_host",
        ThreeHostAdmissionModel,
        [
            (
                Bug::EvictIdleRemoteAudioOwner,
                "full-seat admission retains seated remote audio owner (idle or playing)",
            ),
            (Bug::StuckPendingAdmission, "PendingAdmission always retires on timeout or link loss"),
            (
                Bug::UpgradeRestartsTx,
                "upgrading an in-flight route claims audio without restarting tx",
            ),
        ]
    );
}
