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

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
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

impl Model for StemPauseHandoffModel {
    type State = StemState;
    type Action = Act;

    fn init_states(&self) -> Vec<Self::State> {
        vec![StemState {
            a_playing: true,
            a_owns: true,
            a_wants_output: true,
            a_stem: None,
            a_last_played_at: Some(MonoMs(1_000)),
            a_reasserted: false,
            b_desk_idle: true,
            b_playing: false,
            b_idle_remote_at: None,
            b_quieted: false,
            now: MonoMs(1_000),
            steps: 0,
            idle_peer_claimed_or_leaked: false,
            activity_stole_during_pause_hold: false,
            late_zombie_resume: false,
            missed_restart_stem_reassert: false,
        }]
    }

    fn actions(&self, s: &Self::State, actions: &mut Vec<Self::Action>) {
        if s.steps >= 6 {
            return;
        }
        if s.a_playing && s.a_wants_output {
            actions.push(Act::MidPlaybackRestartA);
        }
        if s.a_playing {
            actions.push(Act::StemPauseA);
        }
        if !s.a_playing && s.a_owns && s.b_desk_idle && !s.b_playing {
            actions.push(Act::CrownBouncePlayOnB);
        }
        if s.b_desk_idle {
            actions.push(Act::DeskWakeB);
        }
        if !s.a_playing && s.a_owns {
            actions.push(Act::ActivityOnB);
            actions.push(Act::RemotePeerPlaysLater);
        }
        actions.extend([
            Act::Tick(IDLE_REMOTE_PLAY_GRACE_MS),
            Act::Tick(STEM_REASSERT_DELAY_MS),
            Act::Tick(PAUSE_OWNERSHIP_HOLD_MS + 500),
        ]);
    }

    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut next = state.clone();
        next.steps += 1;
        match action {
            Act::MidPlaybackRestartA => {
                next.a_wants_output = false;
            }
            Act::StemPauseA => {
                let restarted_mid_play = !next.a_wants_output;
                next.a_playing = false;
                next.a_last_played_at = Some(next.now);
                let can_arm = next.a_owns
                    && (self.0 != Bug::StemPauseRequiresWantsOutput || next.a_wants_output);
                if can_arm {
                    next.a_stem = Some(StemPhase::Reassert {
                        at: next.now.saturating_add(STEM_REASSERT_DELAY_MS),
                        until: next.now.saturating_add(PAUSE_OWNERSHIP_HOLD_MS),
                    });
                } else if restarted_mid_play {
                    next.missed_restart_stem_reassert = true;
                }
            }
            Act::CrownBouncePlayOnB => {
                next.b_playing = true;
                if self.0 == Bug::NoQuietOnIdleRemotePlay {
                    next.b_quieted = false;
                    next.idle_peer_claimed_or_leaked = true;
                } else {
                    // Idle non-owner quiets speaker streams immediately and schedules re-pause.
                    next.b_quieted = true;
                    next.b_idle_remote_at = Some(next.now);
                }
                // A receives PeerPlaying(B, true) relay while still owning.
                if let Some(phase) = &mut next.a_stem {
                    let active = match *phase {
                        StemPhase::Reassert { until, .. } | StemPhase::Armed { until } => {
                            self.0 == Bug::ZombieStemPauseNeverExpires || next.now.0 < until.0
                        }
                        StemPhase::Resume { .. } => false,
                    };
                    if active {
                        *phase = StemPhase::Resume {
                            at: next.now.saturating_add(STEM_RESUME_DELAY_MS),
                        };
                    }
                }
            }
            Act::DeskWakeB => {
                next.b_desk_idle = false;
                if next.b_idle_remote_at.take().is_some() {
                    // Real local wake promotes B to owner and cancels A's StemPause.
                    next.b_quieted = false;
                    next.a_owns = false;
                    next.a_stem = None;
                }
            }
            Act::ActivityOnB => {
                let held = next
                    .a_last_played_at
                    .is_some_and(|at| next.now.saturating_since(at) < PAUSE_OWNERSHIP_HOLD_MS);
                let stole = self.0 == Bug::NoPauseOwnershipHold || !held;
                if stole && held {
                    next.activity_stole_during_pause_hold = true;
                }
                if stole {
                    next.a_owns = false;
                    next.a_stem = None;
                }
            }
            Act::RemotePeerPlaysLater => {
                // Legitimate peer playback starting past PAUSE_OWNERSHIP_HOLD_MS while ownership
                // notification is still in flight.
                if next
                    .a_last_played_at
                    .is_some_and(|at| next.now.saturating_since(at) >= PAUSE_OWNERSHIP_HOLD_MS)
                {
                    if let Some(phase) = &mut next.a_stem {
                        let active = match *phase {
                            StemPhase::Reassert { until, .. } | StemPhase::Armed { until } => {
                                self.0 == Bug::ZombieStemPauseNeverExpires || next.now.0 < until.0
                            }
                            StemPhase::Resume { .. } => false,
                        };
                        if active {
                            *phase = StemPhase::Resume {
                                at: next.now.saturating_add(STEM_RESUME_DELAY_MS),
                            };
                        }
                    }
                }
            }
            Act::Tick(ms) => {
                next.now = next.now.saturating_add(ms);
            }
        }

        // Advance B's RemoteOwned 120ms grace -> re-pause idle peer.
        if let Some(at) = next.b_idle_remote_at {
            if next.now.saturating_since(at) >= IDLE_REMOTE_PLAY_GRACE_MS {
                next.b_idle_remote_at = None;
                next.b_playing = false;
                next.b_quieted = false;
            }
        }

        // Advance A's StemPhase state machine.
        if let Some(phase) = next.a_stem {
            match phase {
                StemPhase::Reassert { until, .. } | StemPhase::Armed { until }
                    if self.0 != Bug::ZombieStemPauseNeverExpires && next.now.0 >= until.0 =>
                {
                    next.a_stem = None;
                }
                StemPhase::Reassert { at, until } if next.now.0 >= at.0 => {
                    next.a_reasserted = true;
                    next.a_stem = Some(StemPhase::Armed { until });
                }
                StemPhase::Resume { at } if next.now.0 >= at.0 => {
                    next.a_stem = None;
                    if next.a_owns && !next.a_playing && !next.b_playing {
                        if next.a_last_played_at.is_some_and(|p| {
                            at.saturating_since(p) > PAUSE_OWNERSHIP_HOLD_MS + STEM_RESUME_DELAY_MS
                        }) {
                            next.late_zombie_resume = true;
                        }
                        next.a_playing = true;
                    }
                }
                _ => {}
            }
        }

        Some(next)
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
