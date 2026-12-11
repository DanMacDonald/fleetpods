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

struct FleetHandoffModel(Bug);

impl Model for FleetHandoffModel {
    type State = HandoffState;
    type Action = Act;

    fn init_states(&self) -> Vec<Self::State> {
        vec![HandoffState::default()]
    }

    fn actions(&self, s: &Self::State, actions: &mut Vec<Self::Action>) {
        if s.routing.phase == Phase::Idle {
            actions.push(Act::StartRoute);
        }
        if s.routing.phase == Phase::WaitingAdmission {
            actions.push(Act::AdmitSuccess);
        }
        if s.stale_tx.is_some() && s.routing.phase == Phase::Connecting {
            actions.push(Act::DeliverStaleAdmissionFailure);
        }
        if s.conn.stage().is_opening() {
            actions.extend([Act::LinkConnectFails, Act::LinkBecomesReady]);
        }
        if !s.retained_self && s.ticks == 0 && s.routing.phase == Phase::Idle {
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
                let tx = next.routing.tx;
                let _ = next.routing.admit(tx, None);
                next.admitted_tx = Some(tx);
                if let Claim::Started(_) = next.conn.claim(next.now) {
                    next.open_count = next.open_count.saturating_add(1);
                }
            }
            Act::DeliverStaleAdmissionFailure => {
                let stale = next.stale_tx.take()?;
                let (cur, before) = (next.routing.tx, next.routing.phase);
                if self.0 == Bug::StaleAdmissionRewindsConnecting {
                    next.routing.restart();
                } else {
                    let _ = next.routing.fail(stale, "busy", UnixMs(next.now.0));
                    let _ = next.routing.fail(cur, "busy", UnixMs(next.now.0));
                }
                next.rewound_connecting |=
                    before == Phase::Connecting && next.routing.phase != Phase::Connecting;
            }
            Act::LinkConnectFails => {
                let gen = next.conn.generation;
                next.conn.setup_failed(gen, FailReason::Transport, next.now, true);
            }
            Act::LinkBecomesReady => {
                let gen = next.conn.generation;
                next.conn.bluez = Some(true);
                next.conn.note_socket(true, gen);
                let _ = next.conn.mark_ready(gen);
                if let Some(tx) = next.admitted_tx {
                    let _ = next.routing.note_connecting(tx);
                    let _ = next.routing.complete(tx, true, UnixMs(next.now.0));
                }
            }
            Act::HelperAdmitsRequester(stale_cache) => {
                let mut helper = Routing::default();
                assert!(helper.accept_request(local, 1));
                let seated = if stale_cache { vec![peer, local] } else { vec![peer] };
                let retain = seated.into_iter().find(|&p| {
                    p != peer && (self.0 == Bug::SelfRetainOnStaleSeatedCache || p != local)
                });
                assert!(helper.grant(1, retain));
                next.retained_self |= helper.retain == Some(local);
            }
            Act::Tick(ms) => {
                next.ticks += 1;
                next.now = next.now.saturating_add(ms);
            }
        }
        let intended = next.routing.intent == Intent::Claim
            || matches!(next.routing.phase, Phase::Connecting | Phase::WaitingCompletion);
        let (prev_gen, prev_stage) = (next.conn.generation, next.conn.stage());
        next.conn.on_tick(next.now, intended);
        if next.conn.generation != prev_gen
            || (!prev_stage.is_opening() && next.conn.stage().is_opening())
        {
            next.open_count = next.open_count.saturating_add(1);
        }
        if self.0 != Bug::InfiniteRedialOnFailedLink
            && next.conn.stage() == Stage::Failed
            && matches!(next.routing.phase, Phase::Connecting | Phase::WaitingCompletion)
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
            "unreachable pods bound link opens to retry budget (<= 5)",
        ),
        (
            Bug::StaleAdmissionRewindsConnecting,
            "stale admission failure never rewinds Connecting phase",
        ),
        (Bug::SelfRetainOnStaleSeatedCache, "helper never retains the requester itself"),
    ]
);

mod three_host {
    use fleetpods::fleet::route::{Intent, Phase, Routing, Start};
    use fleetpods::types::{Address, MonoMs, UnixMs};
    use stateright::{Model, Property};

    use super::super::addr;

    const LINK_RELEASE_TIMEOUT_MS: u64 = 8_000;
    const PRIORITY_ACK_TIMEOUT_MS: u64 = 5_000;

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
        LinkRelease { until: MonoMs },
        PriorityAck { until: MonoMs },
    }

    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    struct ThreeHostState {
        // Seated hosts: A and B. Requester: C.
        // Helper handling C's request is A.
        audio_owner: Option<Host>,
        audio_playing: bool,
        helper: Routing,
        requester: Routing,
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

    fn host_addr(h: Host) -> Address {
        match h {
            Host::A => addr([0x10, 0, 0, 0, 0, 1]),
            Host::B => addr([0x20, 0, 0, 0, 0, 2]),
        }
    }

    impl Model for ThreeHostAdmissionModel {
        type State = ThreeHostState;
        type Action = Act;

        fn init_states(&self) -> Vec<Self::State> {
            // Cover all ownership combinations on the two seated hosts A and B:
            // B owns (playing or idle), A owns (playing or idle), or neither owns.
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
                helper: Routing::default(),
                requester: Routing::default(),
                pending: None,
                now: MonoMs(1_000),
                steps: 0,
                evicted_remote_owner: false,
                pending_stuck_after_timeout: false,
                upgrade_broke_or_restarted_tx: false,
            })
            .collect()
        }

        fn actions(&self, s: &Self::State, actions: &mut Vec<Self::Action>) {
            if s.steps >= 5 {
                return;
            }
            if s.requester.phase == Phase::Idle {
                actions.push(Act::RequesterStartsBackground);
            }
            if matches!(
                s.requester.phase,
                Phase::WaitingAdmission | Phase::Connecting | Phase::WaitingCompletion
            ) {
                actions.extend([
                    Act::RequesterUpgradesToClaim(false),
                    Act::RequesterUpgradesToClaim(true),
                ]);
            }
            if s.requester.phase == Phase::WaitingAdmission && s.helper.phase == Phase::Idle {
                actions.push(Act::HelperReceivesRequest);
            }
            if s.pending.is_some() {
                actions.extend([Act::PrereqSucceeds, Act::PrereqLinkLost]);
            }
            actions.extend([Act::Tick(5_000), Act::Tick(8_000)]);
        }

        fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
            let (a, b, c) =
                (host_addr(Host::A), host_addr(Host::B), addr([0x30, 0, 0, 0, 0, 3]));
            let mut next = state.clone();
            next.steps += 1;
            match action {
                Act::RequesterStartsBackground => {
                    let _ = next.requester.start(a);
                }
                Act::RequesterUpgradesToClaim(claim_seat) => {
                    let before_tx = next.requester.tx;
                    let upgradable = if claim_seat {
                        matches!(next.requester.phase, Phase::WaitingAdmission | Phase::Connecting)
                    } else {
                        matches!(
                            next.requester.phase,
                            Phase::WaitingAdmission | Phase::Connecting | Phase::WaitingCompletion
                        )
                    };
                    if upgradable {
                        if self.0 == Bug::UpgradeRestartsTx {
                            next.requester.restart();
                            if let Start::Sent { .. } = next.requester.start(a) {
                                next.requester.claim_audio();
                            }
                            if next.requester.tx != before_tx {
                                next.upgrade_broke_or_restarted_tx = true;
                            }
                        } else {
                            if claim_seat {
                                next.requester.want_seat = true;
                            }
                            next.requester.claim_audio();
                            if next.requester.tx != before_tx
                                || next.requester.intent != Intent::Claim
                            {
                                next.upgrade_broke_or_restarted_tx = true;
                            }
                        }
                    }
                }
                Act::HelperReceivesRequest => {
                    let tx = next.requester.tx;
                    // Mirror production admission_retain() when A & B are seated and C requests:
                    let keep_remote = match next.audio_owner {
                        Some(Host::B) => {
                            next.audio_playing || self.0 != Bug::EvictIdleRemoteAudioOwner
                        }
                        _ => false,
                    };
                    let retain = if keep_remote { b } else { a };
                    if next.audio_owner == Some(Host::B) && retain != b {
                        next.evicted_remote_owner = true;
                    }
                    assert!(next.helper.accept_request(c, tx));
                    assert!(next.helper.grant(tx, Some(retain)));
                    next.pending = Some(if retain != a {
                        Prereq::LinkRelease {
                            until: next.now.saturating_add(LINK_RELEASE_TIMEOUT_MS),
                        }
                    } else {
                        Prereq::PriorityAck {
                            until: next.now.saturating_add(PRIORITY_ACK_TIMEOUT_MS),
                        }
                    });
                }
                Act::PrereqSucceeds => {
                    let _ = next.pending.take()?;
                    let tx = next.helper.tx;
                    let retain = next.helper.retain;
                    let _ = next.requester.admit(tx, retain);
                }
                Act::PrereqLinkLost => {
                    let _ = next.pending.take()?;
                    let tx = next.helper.tx;
                    let _ = next.helper.fail(tx, "control_unavailable", UnixMs(next.now.0));
                    let _ = next.requester.fail(tx, "control_unavailable", UnixMs(next.now.0));
                }
                Act::Tick(ms) => {
                    next.now = next.now.saturating_add(ms);
                    if let Some(prereq) = next.pending {
                        let until = match prereq {
                            Prereq::LinkRelease { until } | Prereq::PriorityAck { until } => until,
                        };
                        if next.now >= until {
                            if self.0 == Bug::StuckPendingAdmission {
                                next.pending_stuck_after_timeout = true;
                            } else {
                                next.pending = None;
                                let tx = next.helper.tx;
                                let _ = next.helper.fail(tx, "timed_out", UnixMs(next.now.0));
                                let _ = next.requester.fail(tx, "timed_out", UnixMs(next.now.0));
                            }
                        }
                    }
                }
            }
            Some(next)
        }

        fn properties(&self) -> Vec<Property<Self>> {
            vec![
                prop!("full-seat admission retains seated remote audio owner (idle or playing)", |s| {
                    !s.evicted_remote_owner
                }),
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
            (
                Bug::StuckPendingAdmission,
                "PendingAdmission always retires on timeout or link loss",
            ),
            (
                Bug::UpgradeRestartsTx,
                "upgrading an in-flight route claims audio without restarting tx",
            ),
        ]
    );
}
