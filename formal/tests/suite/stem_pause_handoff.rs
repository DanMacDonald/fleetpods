use fleetpods::daemon::formal_reopen::{StemPhase, PAUSE_OWNERSHIP_HOLD_MS};
use fleetpods::types::MonoMs;
use stateright::{Model, Property};
const STEM_REASSERT_DELAY_MS: u64 = 800;
const IDLE_REMOTE_PLAY_GRACE_MS: u64 = 120;
const STEM_RESUME_DELAY_MS: u64 = 600;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bug {
    None,
    StemPauseRequiresWantsOutput,
    NoQuietOnIdleRemotePlay,
    NoPauseOwnershipHold,
    ZombieStemPauseNeverExpires,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct StemState {
    a_playing: bool,
    a_owns: bool,
    a_wants_output: bool,
    a_stem: Option<StemPhase>,
    a_last_played_at: Option<MonoMs>,
    a_reasserted: bool,
    b_desk_idle: bool,
    b_playing: bool,
    b_idle_remote_at: Option<MonoMs>,
    b_quieted: bool,
    now: MonoMs,
    steps: u8,
    idle_peer_claimed_or_leaked: bool,
    activity_stole_during_pause_hold: bool,
    late_zombie_resume: bool,
    missed_restart_stem_reassert: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Act {
    MidPlaybackRestartA,
    StemPauseA,
    CrownBouncePlayOnB,
    DeskWakeB,
    ActivityOnB,
    RemotePeerPlaysLater,
    Tick(u64),
}
struct StemPauseHandoffModel(Bug);
impl StemPauseHandoffModel {
    fn arm_resume(&self, s: &mut StemState) {
        if let Some(phase) = &mut s.a_stem {
            let active = match *phase {
                StemPhase::Reassert { until, .. } | StemPhase::Armed { until } => {
                    self.0 == Bug::ZombieStemPauseNeverExpires || s.now.0 < until.0
                }
                StemPhase::Resume { .. } => false,
            };
            if active {
                *phase = StemPhase::Resume { at: s.now.saturating_add(STEM_RESUME_DELAY_MS) };
            }
        }
    }
}
impl Model for StemPauseHandoffModel {
    type State = StemState;
    type Action = Act;
    fn init_states(&self) -> Vec<Self::State> {
        vec![StemState {
            a_playing: true,
            a_owns: true,
            a_wants_output: true,
            a_last_played_at: Some(MonoMs(1_000)),
            b_desk_idle: true,
            now: MonoMs(1_000),
            ..Default::default()
        }]
    }
    fn actions(&self, s: &Self::State, out: &mut Vec<Self::Action>) {
        if s.steps >= 6 {
            return;
        }
        if s.a_playing {
            if s.a_wants_output {
                out.push(Act::MidPlaybackRestartA);
            }
            out.push(Act::StemPauseA);
        } else if s.a_owns {
            if s.b_desk_idle && !s.b_playing {
                out.push(Act::CrownBouncePlayOnB);
            }
            out.extend([Act::ActivityOnB, Act::RemotePeerPlaysLater]);
        }
        if s.b_desk_idle {
            out.push(Act::DeskWakeB);
        }
        out.extend([
            Act::Tick(IDLE_REMOTE_PLAY_GRACE_MS),
            Act::Tick(STEM_REASSERT_DELAY_MS),
            Act::Tick(PAUSE_OWNERSHIP_HOLD_MS + 500),
        ]);
    }
    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut s = state.clone();
        s.steps += 1;
        match action {
            Act::MidPlaybackRestartA => s.a_wants_output = false,
            Act::StemPauseA => {
                let restarted = !s.a_wants_output;
                (s.a_playing, s.a_last_played_at) = (false, Some(s.now));
                if s.a_owns && (self.0 != Bug::StemPauseRequiresWantsOutput || s.a_wants_output) {
                    s.a_stem = Some(StemPhase::Reassert {
                        at: s.now.saturating_add(STEM_REASSERT_DELAY_MS),
                        until: s.now.saturating_add(PAUSE_OWNERSHIP_HOLD_MS),
                    });
                } else if restarted {
                    s.missed_restart_stem_reassert = true;
                }
            }
            Act::CrownBouncePlayOnB => {
                s.b_playing = true;
                if self.0 == Bug::NoQuietOnIdleRemotePlay {
                    (s.b_quieted, s.idle_peer_claimed_or_leaked) = (false, true);
                } else {
                    (s.b_quieted, s.b_idle_remote_at) = (true, Some(s.now));
                }
                self.arm_resume(&mut s);
            }
            Act::DeskWakeB => {
                s.b_desk_idle = false;
                if s.b_idle_remote_at.take().is_some() {
                    (s.b_quieted, s.a_owns, s.a_stem) = (false, false, None);
                }
            }
            Act::ActivityOnB => {
                let held = s
                    .a_last_played_at
                    .is_some_and(|at| s.now.saturating_since(at) < PAUSE_OWNERSHIP_HOLD_MS);
                if self.0 == Bug::NoPauseOwnershipHold || !held {
                    s.activity_stole_during_pause_hold |= held;
                    (s.a_owns, s.a_stem) = (false, None);
                }
            }
            Act::RemotePeerPlaysLater => {
                if s.a_last_played_at
                    .is_some_and(|at| s.now.saturating_since(at) >= PAUSE_OWNERSHIP_HOLD_MS)
                {
                    self.arm_resume(&mut s);
                }
            }
            Act::Tick(ms) => s.now = s.now.saturating_add(ms),
        }
        if s.b_idle_remote_at
            .is_some_and(|at| s.now.saturating_since(at) >= IDLE_REMOTE_PLAY_GRACE_MS)
        {
            (s.b_idle_remote_at, s.b_playing, s.b_quieted) = (None, false, false);
        }
        if let Some(phase) = s.a_stem {
            match phase {
                StemPhase::Reassert { until, .. } | StemPhase::Armed { until }
                    if self.0 != Bug::ZombieStemPauseNeverExpires && s.now.0 >= until.0 =>
                {
                    s.a_stem = None;
                }
                StemPhase::Reassert { at, until } if s.now.0 >= at.0 => {
                    (s.a_reasserted, s.a_stem) = (true, Some(StemPhase::Armed { until }));
                }
                StemPhase::Resume { at } if s.now.0 >= at.0 => {
                    s.a_stem = None;
                    if s.a_owns && !s.a_playing && !s.b_playing {
                        s.late_zombie_resume |= s.a_last_played_at.is_some_and(|p| {
                            at.saturating_since(p) > PAUSE_OWNERSHIP_HOLD_MS + STEM_RESUME_DELAY_MS
                        });
                        s.a_playing = true;
                    }
                }
                _ => {}
            }
        }
        Some(s)
    }
    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            prop!("idle non-owner crown play quiets speakers and never claims ownership", |s| {
                !s.idle_peer_claimed_or_leaked
            }),
            prop!("activity on peer within PAUSE_OWNERSHIP_HOLD_MS never steals ownership", |s| {
                !s.activity_stole_during_pause_hold
            }),
            prop!("expired StemPause never spuriously resumes a long-paused player", |s| {
                !s.late_zombie_resume
            }),
            prop!("mid-playback restart still arms StemPause and reasserts ownership", |s| {
                !s.missed_restart_stem_reassert
            }),
        ]
    }
}
suite_tests!(
    "stem_pause_handoff",
    StemPauseHandoffModel,
    [
        (
            Bug::StemPauseRequiresWantsOutput,
            "mid-playback restart still arms StemPause and reasserts ownership",
        ),
        (
            Bug::NoQuietOnIdleRemotePlay,
            "idle non-owner crown play quiets speakers and never claims ownership",
        ),
        (
            Bug::NoPauseOwnershipHold,
            "activity on peer within PAUSE_OWNERSHIP_HOLD_MS never steals ownership",
        ),
        (
            Bug::ZombieStemPauseNeverExpires,
            "expired StemPause never spuriously resumes a long-paused player",
        ),
    ]
);
