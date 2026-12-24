use super::{accessory, pods_graph, Spec};
use fleetpods::audio::play::{AudibleStream, Audio, EarAction, PlayerSeen};
use fleetpods::audio::route::{LiveStream, Router, StreamTarget};
use fleetpods::types::{EarBehavior, MonoMs};
const PLAYER: &str = "org.mpris.MediaPlayer2.brave";
const SPEAKERS: &str = "omarchy_speaker_tuning";
const PODS: &str = "bluez_output.AA_BB_CC_DD_EE_01.1";
const TAKEOVER_HOLD_MS: u64 = 10_000;
const TRANSPORT_WAIT_MS: u64 = 1_500;
const PAUSE_RETRY_MS: u64 = 5_000;
const P: &[&str] = &[
    "releasing output or timing out connect_pause always resumes held MPRIS player",
    "connect_pause never resumes player before pods output is routed",
    "ear-detection pause always clears on remote step-aside or fresh user play",
    "disallowed or initial-while-aside streams never claim playback",
    "no_pause_until prevents resume-after-timeout from re-pausing the player",
];
bugs!(
    DropConnectPauseWithoutResume,
    ResumeBeforeRouted,
    KeepEarPauseOnStepAside,
    InitialStreamClaimsWhileAside,
    NoPauseGuardMissing
);
state!(viol HoldState {
    audio: Audio,
    router: Router,
    player_playing: Option<bool>,
    connect_pause: Option<MonoMs>,
    resume_pending: bool,
    transport_wait_until: Option<MonoMs>,
    no_pause_until: Option<MonoMs>,
    ready_and_owned: bool,
    transport_active: bool,
    aside: bool,
    now: MonoMs,
    steps: u8,
});
acts!(Act {
    UserPlay,
    PauseEcho,
    RouteReady(bool),
    TransportActive,
    ReleaseToSpeakers,
    RemoteStepAside,
    StreamEvent { initial: bool, allow: bool },
    EarPlace(bool, bool),
    Tick(u64),
});
fn sync_graph(s: &mut HoldState) {
    let stream = (s.player_playing == Some(true)).then(|| LiveStream {
        id: 1,
        generation: 1,
        sink: if s.router.routed { PODS } else { SPEAKERS }.into(),
        role: "Music".into(),
        node: "Brave".into(),
        binary: "brave".into(),
        mute: false,
        temporarily_muted: false,
        volume: 1.0,
        corked: false,
        pinned: false,
    });
    let g = pods_graph([PODS, SPEAKERS, "a2dp-sink-aac"], [s.router.routed, true, true], stream);
    let _ = s.router.on_graph(Some(accessory()), &g, false, s.now);
    let _ = s.router.take_work(s.now, false);
}
fn finish_session(bug: Bug, s: &mut HoldState) {
    let m = s.now;
    if s.connect_pause.is_some_and(|u| m >= u) {
        s.router.handoff(Some(accessory()), None, m);
    }
    if !s.router.wants_output() {
        s.resume_pending = false;
        s.transport_wait_until = None;
        if let Some(_until) = s.connect_pause.take() {
            if bug == Bug::DropConnectPauseWithoutResume {
                if s.player_playing == Some(false) {
                    s.viol |= 1;
                }
            } else {
                if bug != Bug::NoPauseGuardMissing {
                    s.no_pause_until = Some(m + PAUSE_RETRY_MS);
                }
                s.player_playing = Some(true);
                let fresh = s.audio.update_player(PLAYER, Some(true));
                if fresh && !s.no_pause_until.is_some_and(|u| m < u) {
                    // Without no_pause_until, the resumed playback echo immediately re-pauses!
                    s.viol |= 1 << 4;
                }
            }
        }
    } else {
        if bug == Bug::ResumeBeforeRouted && s.connect_pause.is_some() && !s.router.routed {
            s.connect_pause = None;
            s.player_playing = Some(true);
            s.viol |= 1 << 1;
            return;
        }
        if s.ready_and_owned && s.router.routed {
            if s.connect_pause.take().is_some() {
                s.resume_pending = true;
            }
            if s.resume_pending
                && (s.transport_active || s.transport_wait_until.is_some_and(|u| m >= u))
            {
                s.resume_pending = false;
                s.transport_wait_until = None;
                s.player_playing = Some(true);
                let _ = s.audio.update_player(PLAYER, Some(true));
            } else if s.resume_pending {
                s.transport_wait_until.get_or_insert(m + TRANSPORT_WAIT_MS);
            }
        }
    }
}
impl Spec for Bug {
    type State = HoldState;
    type Action = Act;
    const PROPS: &'static [&'static str] = P;
    fn init(self) -> Vec<HoldState> {
        let mut audio = Audio::default();
        audio.startup_players(&[PlayerSeen { service: PLAYER.into(), playing: false }]);
        let _ = audio.ears(
            Some(true),
            Some(true),
            EarBehavior::PauseOne,
            false,
            false,
            false,
            MonoMs(1_000),
        );
        vec![HoldState {
            audio,
            player_playing: Some(false),
            now: MonoMs(1_000),
            ..Default::default()
        }]
    }
    fn actions(self, s: &HoldState, out: &mut Vec<Act>) {
        use Act::*;
        if s.steps >= 7 {
            return;
        }
        push_if!(out,
            !s.audio.player_playing(PLAYER) => UserPlay,
            (s.connect_pause.is_some() || s.audio.ear_paused()) && s.audio.player_playing(PLAYER)
                => PauseEcho,
            s.router.wants_output() && !s.router.routed => [RouteReady(false), RouteReady(true)],
            s.router.routed && !s.transport_active && s.resume_pending => TransportActive,
            s.router.wants_output() => [ReleaseToSpeakers, RemoteStepAside],
            s.steps <= 3 => [
                StreamEvent { initial: true, allow: true },
                StreamEvent { initial: false, allow: false },
            ],
            s.router.routed => [EarPlace(true, false), EarPlace(true, true)],
        );
        out.extend([Tick(400), Tick(1_500), Tick(10_000)]);
    }
    fn step(self, s: &mut HoldState, action: Act) -> Option<()> {
        use Act::*;
        s.steps += 1;
        match action {
            UserPlay => {
                s.aside = false;
                if let Some(until) = s.connect_pause.take() {
                    s.no_pause_until = Some(until);
                }
                s.player_playing = Some(true);
                let _ = s.audio.update_player(PLAYER, Some(true));
                if s.audio.ear_paused() {
                    s.viol |= 1 << 2;
                }
                s.router.claim();
                if !s.ready_and_owned && !s.no_pause_until.is_some_and(|u| s.now < u) {
                    s.connect_pause.get_or_insert(s.now + TAKEOVER_HOLD_MS);
                }
            }
            PauseEcho => {
                if s.connect_pause.is_some() || s.audio.ear_paused() {
                    s.player_playing = Some(false);
                    let _ = s.audio.update_player(PLAYER, Some(false));
                }
            }
            RouteReady(transport_active) => {
                s.ready_and_owned = true;
                s.transport_active = transport_active;
                s.router.routed = true;
                sync_graph(s);
            }
            TransportActive => {
                s.transport_active = true;
            }
            ReleaseToSpeakers => {
                s.ready_and_owned = false;
                s.transport_active = false;
                s.router.handoff(Some(accessory()), None, s.now);
            }
            RemoteStepAside => {
                s.aside = true;
                s.ready_and_owned = false;
                s.transport_active = false;
                if self != Bug::KeepEarPauseOnStepAside {
                    let _ = s.audio.release_ear_pause();
                }
                let _ = s.audio.step_aside();
                s.router.handoff(Some(accessory()), None, s.now);
                s.connect_pause = None;
                s.player_playing = Some(false);
                let _ = s.audio.update_player(PLAYER, Some(false));
                if s.audio.ear_paused() {
                    s.viol |= 1 << 2;
                }
            }
            StreamEvent { initial, allow } => {
                let target = StreamTarget { id: 7, generation: 7 };
                let (claimed, _) = s.audio.update_audible_streams(
                    &[AudibleStream { target, initial }],
                    allow,
                    s.aside,
                );
                let claimed = if self == Bug::InitialStreamClaimsWhileAside && initial && s.aside {
                    true
                } else {
                    claimed
                };
                if claimed && (!allow || (initial && s.aside)) {
                    s.viol |= 1 << 3;
                }
            }
            EarPlace(l, r) => {
                match s.audio.ears(
                    Some(l),
                    Some(r),
                    EarBehavior::PauseOne,
                    false,
                    s.router.routed,
                    s.aside,
                    s.now,
                ) {
                    EarAction::Pause(_) => s.player_playing = Some(false),
                    EarAction::Resume(_) => s.player_playing = Some(true),
                    EarAction::Hold => {}
                }
            }
            Tick(ms) => {
                s.now = s.now.saturating_add(ms);
                match s.audio.ears_tick(EarBehavior::PauseOne, s.router.routed, s.aside, s.now) {
                    EarAction::Pause(_) => s.player_playing = Some(false),
                    EarAction::Resume(_) => s.player_playing = Some(true),
                    EarAction::Hold => {}
                }
            }
        }
        finish_session(self, s);
        Some(())
    }
}
suite_tests!("mpris_ear_hold", [
    DropConnectPauseWithoutResume => 0,
    ResumeBeforeRouted => 1,
    KeepEarPauseOnStepAside => 2,
    InitialStreamClaimsWhileAside => 3,
    NoPauseGuardMissing => 4,
]);
