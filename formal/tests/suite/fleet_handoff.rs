use super::{host, make_ready, Props, Spec};
use fleetpods::fleet::route::{Phase, Routing, Start};
use fleetpods::pods::link::{Claim, Connection, FailReason, Stage};
use fleetpods::types::{MonoMs, UnixMs};
const P: &[&str] = &[
    "stale admission failure never rewinds Connecting phase",
    "helper never retains the requester itself",
    "unreachable pods bound link opens to retry budget (<= 5)",
    "failed link retires Connecting/WaitingCompletion route",
];
bugs!(InfiniteRedialOnFailedLink, StaleAdmissionRewindsConnecting, SelfRetainOnStaleSeatedCache);
state!(viol HandoffState {
    routing: Routing, conn: Connection, now: MonoMs, open_count: u8,
    admitted_tx: Option<u64>, stale_tx: Option<u64>, ticks: u8,
});
acts!(Act {
    StartRoute, AdmitSuccess, DeliverStaleAdmissionFailure, LinkConnectFails,
    LinkBecomesReady, HelperAdmitsRequester(bool), Tick(u64),
});
impl Spec for Bug {
    type State = HandoffState;
    type Action = Act;
    const PROPS: &'static [&'static str] = P.split_at(2).0;
    fn actions(self, s: &HandoffState, out: &mut Vec<Act>) {
        use Act::*;
        let p = s.routing.phase;
        push_if!(out,
            p == Phase::Idle => StartRoute,
            p == Phase::Idle && (s.viol & 2) == 0 && s.ticks == 0 => [HelperAdmitsRequester(true), HelperAdmitsRequester(false)],
            p == Phase::WaitingAdmission => AdmitSuccess,
            s.stale_tx.is_some() && p == Phase::Connecting => DeliverStaleAdmissionFailure,
            s.conn.stage().is_opening() => [LinkConnectFails, LinkBecomesReady],
            s.ticks < 6 => [Tick(1_000), Tick(16_000)],
        );
    }
    fn step(self, s: &mut HandoffState, action: Act) -> Option<()> {
        use Act::*;
        let (local, peer) = (host(1), host(2));
        match action {
            StartRoute => {
                if let Start::Sent { tx } = s.routing.start(peer) {
                    s.stale_tx = Some(tx.saturating_sub(1));
                }
            }
            AdmitSuccess => {
                let tx = s.routing.tx;
                let _ = s.routing.admit(tx, None);
                s.admitted_tx = Some(tx);
                if matches!(s.conn.claim(s.now), Claim::Started(_)) {
                    s.open_count = s.open_count.saturating_add(1);
                }
            }
            DeliverStaleAdmissionFailure => {
                let stale = s.stale_tx.take()?;
                let (cur, before) = (s.routing.tx, s.routing.phase);
                if self == Bug::StaleAdmissionRewindsConnecting {
                    s.routing.restart();
                } else {
                    let _ = s.routing.fail(stale, "busy", UnixMs(s.now.0));
                    let _ = s.routing.fail(cur, "busy", UnixMs(s.now.0));
                }
                s.viol |=
                    u8::from(before == Phase::Connecting && s.routing.phase != Phase::Connecting);
            }
            LinkConnectFails => {
                let gen = s.conn.generation;
                s.conn.setup_failed(gen, FailReason::Transport, s.now, true);
            }
            LinkBecomesReady => {
                let _ = make_ready(&mut s.conn);
                if let Some(tx) = s.admitted_tx {
                    let _ = s.routing.note_connecting(tx);
                    let _ = s.routing.complete(tx, true, UnixMs(s.now.0));
                }
            }
            HelperAdmitsRequester(stale) => {
                let mut helper = Routing::default();
                assert!(helper.accept_request(local, 1));
                let retain = (stale && self == Bug::SelfRetainOnStaleSeatedCache).then_some(local);
                assert!(helper.grant(1, retain));
                s.viol |= u8::from(helper.retain == Some(local)) << 1;
            }
            Tick(ms) => (s.ticks, s.now) = (s.ticks + 1, s.now.saturating_add(ms)),
        }
        let intended = matches!(s.routing.phase, Phase::Connecting | Phase::WaitingCompletion);
        let (prev_gen, prev_stage) = (s.conn.generation, s.conn.stage());
        s.conn.on_tick(s.now, intended);
        if s.conn.generation != prev_gen
            || (!prev_stage.is_opening() && s.conn.stage().is_opening())
        {
            s.open_count = s.open_count.saturating_add(1);
        }
        if self != Bug::InfiniteRedialOnFailedLink && s.conn.stage() == Stage::Failed && intended {
            s.routing.restart();
        }
        Some(())
    }
    fn extra_props(self) -> Props<Self> {
        vec![
            prop!(P[2], |s| s.open_count <= 5),
            prop!(P[3], |s| {
                s.conn.stage() != Stage::Failed
                    || !matches!(s.routing.phase, Phase::Connecting | Phase::WaitingCompletion)
            }),
        ]
    }
}
suite_tests!("fleet_handoff", [
    InfiniteRedialOnFailedLink => 2, StaleAdmissionRewindsConnecting => 0,
    SelfRetainOnStaleSeatedCache => 1
]);
mod three_host {
    use super::super::{host, Spec};
    use fleetpods::fleet::route::{Intent, Phase, Routing, Start};
    use fleetpods::types::{MonoMs, UnixMs};
    const P: &[&str] = &[
        "full-seat admission retains seated remote audio owner (idle or playing)",
        "PendingAdmission always retires on timeout or link loss",
        "upgrading an in-flight route claims audio without restarting tx",
    ];
    bugs!(EvictIdleRemoteAudioOwner, StuckPendingAdmission, UpgradeRestartsTx);
    acts!(
        #[derive(Copy)]
        Host { A, B }
    );
    state!(viol ThreeHostState {
        audio_owner: Option<Host>, audio_playing: bool, helper: Routing, requester: Routing,
        requester_intent: Intent, pending: Option<MonoMs>, now: MonoMs, steps: u8,
    });
    acts!(Act {
        RequesterStartsBackground, RequesterUpgradesToClaim(bool), HelperReceivesRequest,
        PrereqSucceeds, PrereqLinkLost, Tick(u64),
    });
    fn fail_both(s: &mut ThreeHostState, reason: &'static str) {
        let tx = s.helper.tx;
        let _ = s.helper.fail(tx, reason, UnixMs(s.now.0));
        let _ = s.requester.fail(tx, reason, UnixMs(s.now.0));
    }
    impl Spec for Bug {
        type State = ThreeHostState;
        type Action = Act;
        const PROPS: &'static [&'static str] = P;
        fn init(self) -> Vec<ThreeHostState> {
            use Host::*;
            [(Some(B), true), (Some(B), false), (Some(A), true), (Some(A), false), (None, false)]
                .map(|(a, p)| ThreeHostState {
                    audio_owner: a,
                    audio_playing: p,
                    now: MonoMs(1_000),
                    ..Default::default()
                })
                .into()
        }
        fn actions(self, s: &ThreeHostState, out: &mut Vec<Act>) {
            use Act::*;
            if s.steps >= 5 {
                return;
            }
            let p = s.requester.phase;
            push_if!(out,
                p == Phase::Idle => RequesterStartsBackground,
                matches!(p, Phase::WaitingAdmission | Phase::Connecting | Phase::WaitingCompletion) => [
                    RequesterUpgradesToClaim(false), RequesterUpgradesToClaim(true)
                ],
                p == Phase::WaitingAdmission && s.helper.phase == Phase::Idle => HelperReceivesRequest,
                s.pending.is_some() => [PrereqSucceeds, PrereqLinkLost],
            );
            out.extend([Tick(5_000), Tick(8_000)]);
        }
        fn step(self, s: &mut ThreeHostState, action: Act) -> Option<()> {
            use Act::*;
            let (a, b, c) = (host(1), host(2), host(3));
            s.steps += 1;
            match action {
                RequesterStartsBackground => {
                    let _ = s.requester.start(a);
                }
                RequesterUpgradesToClaim(claim_seat) => {
                    let (before_tx, p) = (s.requester.tx, s.requester.phase);
                    if matches!(p, Phase::WaitingAdmission | Phase::Connecting)
                        || (!claim_seat && p == Phase::WaitingCompletion)
                    {
                        if self == Bug::UpgradeRestartsTx {
                            s.requester.restart();
                            if matches!(s.requester.start(a), Start::Sent { .. }) {
                                s.requester_intent = Intent::Claim;
                            }
                        } else {
                            s.requester_intent = Intent::Claim;
                        }
                        let bad = s.requester.tx != before_tx
                            || (self != Bug::UpgradeRestartsTx
                                && s.requester_intent != Intent::Claim);
                        s.viol |= u8::from(bad) << 2;
                    }
                }
                HelperReceivesRequest => {
                    let tx = s.requester.tx;
                    let keep_remote = s.audio_owner == Some(Host::B)
                        && (s.audio_playing || self != Bug::EvictIdleRemoteAudioOwner);
                    let retain = if keep_remote { b } else { a };
                    s.viol |= u8::from(s.audio_owner == Some(Host::B) && retain != b);
                    assert!(s.helper.accept_request(c, tx));
                    assert!(s.helper.grant(tx, Some(retain)));
                    s.pending = Some(s.now.saturating_add(if retain != a { 8_000 } else { 5_000 }));
                }
                PrereqSucceeds => {
                    s.pending.take()?;
                    let _ = s.requester.admit(s.helper.tx, s.helper.retain);
                }
                PrereqLinkLost => {
                    s.pending.take()?;
                    fail_both(s, "control_unavailable");
                }
                Tick(ms) => {
                    s.now = s.now.saturating_add(ms);
                    if s.pending.is_some_and(|u| s.now >= u) {
                        if self == Bug::StuckPendingAdmission {
                            s.viol |= 2;
                        } else {
                            s.pending = None;
                            fail_both(s, "timed_out");
                        }
                    }
                }
            }
            Some(())
        }
    }
    suite_tests!("fleet_handoff_three_host", [
        EvictIdleRemoteAudioOwner => 0, StuckPendingAdmission => 1, UpgradeRestartsTx => 2
    ]);
}
mod three_host_overlap {
    use super::super::{accessory, host, Spec};
    use fleetpods::daemon::formal_reopen::{
        can_supersede_waiting, select_activity_fallback, ActivityTarget,
    };
    use fleetpods::fleet::activity::Preference;
    use fleetpods::fleet::route::{Answer, Phase, Routing, Start};
    use fleetpods::types::{MonoMs, UnixMs};
    const FLEET: [u8; 16] = [7; 16];
    const P: &[&str] = &[
        "Answer::Busy never poisons route watermark or blocks retry with same sequence",
        "latest preferred requester supersedes WaitingConnection once helper vacates",
        "disconnected 3-host fleet never returns ActivityTarget::Several for empty peers",
        "hear_roster from superseding preferred host retires helper WaitingConnection",
    ];
    bugs!(
        BusyPoisonsWatermark,
        NoSupersedeWaiting,
        TwoUnknownPeersReturnSeveral,
        NoHearRosterSupersede
    );
    state!(viol OverlapState {
        pref: Preference,
        a_routing: Routing,
        a_ready: bool,
        a_pending_drop: bool,
        a_water: [u64; 2],
        a_busy_sent: [Option<u64>; 2],
        a_reply: Option<(u8, u64, Answer)>,
        req_routing: [Routing; 2],
        req_seq: [u64; 2],
        req_connected: [bool; 2],
        now: MonoMs,
        steps: u8,
    });
    acts!(Act {
        Activity(u8),
        DeliverRequest(u8),
        DropLinkDone,
        DeliverOk(u8),
        ConnectAndPublishRoster(u8),
        DirectConnectAndPublishRoster(u8),
        CheckEmptySeatFallback(Option<bool>, Option<bool>),
    });
    impl Spec for Bug {
        type State = OverlapState;
        type Action = Act;
        const PROPS: &'static [&'static str] = P;
        fn init(self) -> Vec<OverlapState> {
            vec![OverlapState { a_ready: true, now: MonoMs(1_000), ..Default::default() }]
        }
        fn actions(self, s: &OverlapState, out: &mut Vec<Act>) {
            use Act::*;
            if s.steps >= 7 {
                return;
            }
            let pref_owner = s.pref.record(FLEET, accessory()).map(|r| r.owner);
            for i in [0u8, 1] {
                let r = &s.req_routing[usize::from(i)];
                let addr = if i == 0 { host(2) } else { host(3) };
                push_if!(out,
                    !r.phase.busy() && !s.req_connected[usize::from(i)] => Activity(i),
                    r.phase == Phase::WaitingAdmission => DeliverRequest(i),
                    r.phase == Phase::WaitingAdmission
                        && s.a_reply == Some((i, s.req_seq[usize::from(i)], Answer::Ok))
                        => DeliverOk(i),
                    r.phase == Phase::Connecting => ConnectAndPublishRoster(i),
                    !s.a_ready
                        && !s.a_pending_drop
                        && !s.req_connected[usize::from(i)]
                        && pref_owner == Some(addr)
                        && s.a_routing.phase == Phase::WaitingConnection
                        && s.a_routing.peer != Some(addr)
                        => DirectConnectAndPublishRoster(i),
                );
            }
            push_if!(out,
                s.a_pending_drop => DropLinkDone,
                s.steps == 0 => [
                    CheckEmptySeatFallback(None, None),
                    CheckEmptySeatFallback(None, Some(false)),
                    CheckEmptySeatFallback(Some(false), Some(false)),
                    CheckEmptySeatFallback(Some(true), None),
                ],
            );
        }
        fn step(self, s: &mut OverlapState, action: Act) -> Option<()> {
            use Act::*;
            let (a, b, c, iphone) = (host(1), host(2), host(3), host(4));
            let peer_of = |i: u8| if i == 0 { b } else { c };
            let acc = accessory();
            s.steps += 1;
            match action {
                Activity(i) => {
                    let idx = usize::from(i);
                    s.now = s.now.saturating_add(100);
                    s.pref.note_local(FLEET, acc, peer_of(i), UnixMs(s.now.0));
                    s.req_routing[idx].clear_failed();
                    if matches!(s.req_routing[idx].start(a), Start::Sent { .. }) {
                        s.req_seq[idx] += 1;
                    }
                }
                DeliverRequest(i) => {
                    let idx = usize::from(i);
                    let src = peer_of(i);
                    let seq = s.req_seq[idx];
                    let tx = s.req_routing[idx].tx;
                    let pref_owner = s.pref.record(FLEET, acc).map(|r| r.owner);
                    if seq <= s.a_water[idx] {
                        if s.a_busy_sent[idx] == Some(seq)
                            && s.a_reply.is_none_or(|(ri, rq, _)| ri != i || rq != seq)
                        {
                            s.viol |= 1;
                        }
                        return Some(());
                    }
                    let real_supersede = can_supersede_waiting(
                        s.a_routing.phase,
                        s.a_pending_drop,
                        s.a_ready,
                        s.a_routing.peer,
                        src,
                        pref_owner,
                    );
                    let supersede = real_supersede && self != Bug::NoSupersedeWaiting;
                    if supersede {
                        s.a_routing.restart();
                        s.a_routing.clear_failed();
                        assert!(s.a_routing.accept_request(src, tx));
                        assert!(s.a_routing.grant(tx, Some(iphone)));
                        s.a_water[idx] = seq;
                        s.a_reply = Some((i, seq, Answer::Ok));
                    } else if s.a_routing.phase.busy() {
                        if real_supersede {
                            s.viol |= 1 << 1;
                        }
                        let _ = s.req_routing[idx].peer_busy(tx);
                        s.a_busy_sent[idx] = Some(seq);
                        if self == Bug::BusyPoisonsWatermark {
                            s.a_water[idx] = seq;
                        }
                    } else if s.a_ready {
                        assert!(s.a_routing.accept_request(src, tx));
                        assert!(s.a_routing.grant(tx, Some(iphone)));
                        s.a_pending_drop = true;
                        s.a_water[idx] = seq;
                    } else {
                        s.a_water[idx] = seq;
                        s.a_reply = Some((i, seq, Answer::Unavailable));
                        let _ = s.req_routing[idx].fail(tx, "control_unavailable", UnixMs(s.now.0));
                    }
                }
                DropLinkDone => {
                    s.a_pending_drop = false;
                    s.a_ready = false;
                    let admitted = if s.a_routing.peer == Some(b) { 0u8 } else { 1u8 };
                    let seq = s.req_seq[usize::from(admitted)];
                    s.a_reply = Some((admitted, seq, Answer::Ok));
                }
                DeliverOk(i) => {
                    let idx = usize::from(i);
                    let tx = s.req_routing[idx].tx;
                    let _ = s.req_routing[idx].admit(tx, Some(iphone));
                }
                ConnectAndPublishRoster(i) | DirectConnectAndPublishRoster(i) => {
                    let idx = usize::from(i);
                    let src = peer_of(i);
                    if matches!(action, ConnectAndPublishRoster(_)) {
                        let tx = s.req_routing[idx].tx;
                        let _ = s.req_routing[idx].note_connecting(tx);
                        let _ = s.req_routing[idx].complete(tx, false, UnixMs(s.now.0));
                    } else {
                        s.req_routing[idx].restart();
                        s.req_routing[idx].clear_failed();
                    }
                    s.req_connected[idx] = true;
                    let pref_owner = s.pref.record(FLEET, acc).map(|r| r.owner);
                    if can_supersede_waiting(
                        s.a_routing.phase,
                        s.a_pending_drop,
                        s.a_ready,
                        s.a_routing.peer,
                        src,
                        pref_owner,
                    ) {
                        if self == Bug::NoHearRosterSupersede {
                            s.viol |= 1 << 3;
                        } else {
                            s.a_routing.peer = Some(src);
                            let atx = s.a_routing.tx;
                            assert!(s.a_routing.complete(atx, false, UnixMs(s.now.0)));
                        }
                    } else if s.a_routing.phase == Phase::WaitingConnection
                        && s.a_routing.peer == Some(src)
                    {
                        let atx = s.a_routing.tx;
                        let _ = s.a_routing.complete(atx, false, UnixMs(s.now.0));
                    }
                }
                CheckEmptySeatFallback(p0, p1) => {
                    let got = if self == Bug::TwoUnknownPeersReturnSeveral
                        && p0.is_none()
                        && p1.is_none()
                    {
                        ActivityTarget::Several
                    } else {
                        select_activity_fallback([(b, p0), (c, p1)], true)
                    };
                    let any_seated = p0 == Some(true) || p1 == Some(true);
                    let unknown = usize::from(p0.is_none()) + usize::from(p1.is_none());
                    let bad = if any_seated {
                        got != ActivityTarget::One(if p0 == Some(true) { b } else { c })
                    } else if unknown == 1 {
                        got != ActivityTarget::One(if p0.is_none() { b } else { c })
                    } else {
                        got != ActivityTarget::None
                    };
                    s.viol |= u8::from(bad) << 2;
                }
            }
            Some(())
        }
    }
    suite_tests!("fleet_handoff_three_host_overlap", [
        BusyPoisonsWatermark => 0,
        NoSupersedeWaiting => 1,
        TwoUnknownPeersReturnSeveral => 2,
        NoHearRosterSupersede => 3,
    ]);
}
