use super::Spec;
use fleetpods::daemon::formal_reopen::{StemPhase, PAUSE_OWNERSHIP_HOLD_MS};
use fleetpods::types::MonoMs;
const STEM_REASSERT_DELAY_MS: u64 = 800;
const IDLE_REMOTE_PLAY_GRACE_MS: u64 = 120;
const STEM_RESUME_DELAY_MS: u64 = 600;
const P: &[&str] = &[
    "idle non-owner crown play quiets speakers and never claims ownership",
    "activity on peer within PAUSE_OWNERSHIP_HOLD_MS never steals ownership",
    "expired StemPause never spuriously resumes a long-paused player",
    "mid-playback restart still arms StemPause and reasserts ownership",
];
bugs! {
    StemPauseRequiresWantsOutput, NoQuietOnIdleRemotePlay,
    NoPauseOwnershipHold, ZombieStemPauseNeverExpires
}
state!(viol StemState {
    a_playing: bool, a_owns: bool, a_wants_output: bool, a_stem: Option<StemPhase>,
    a_last_played_at: Option<MonoMs>, a_reasserted: bool, b_desk_idle: bool, b_playing: bool,
    b_idle_remote_at: Option<MonoMs>, b_quieted: bool, now: MonoMs, steps: u8,
});
acts!(Act {
    MidPlaybackRestartA, StemPauseA, CrownBouncePlayOnB, DeskWakeB,
    ActivityOnB, RemotePeerPlaysLater, Tick(u64),
});
impl Bug {
    fn arm_resume(self, s: &mut StemState) {
        if let Some(StemPhase::Reassert { until, .. } | StemPhase::Armed { until }) = s.a_stem {
            if self == Bug::ZombieStemPauseNeverExpires || s.now.0 < until.0 {
                s.a_stem =
                    Some(StemPhase::Resume { at: s.now.saturating_add(STEM_RESUME_DELAY_MS) });
            }
        }
    }
}
impl Spec for Bug {
    type State = StemState;
    type Action = Act;
    const PROPS: &'static [&'static str] = P;
    fn init(self) -> Vec<StemState> {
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
    fn actions(self, s: &StemState, out: &mut Vec<Act>) {
        use Act::*;
        if s.steps >= 6 {
            return;
        }
        let paused_owner = !s.a_playing && s.a_owns;
        push_if!(out,
            s.a_playing && s.a_wants_output => MidPlaybackRestartA,
            s.a_playing => StemPauseA,
            paused_owner && s.b_desk_idle && !s.b_playing => CrownBouncePlayOnB,
            paused_owner => [ActivityOnB, RemotePeerPlaysLater],
            s.b_desk_idle => DeskWakeB,
        );
        out.extend([
            Tick(IDLE_REMOTE_PLAY_GRACE_MS),
            Tick(STEM_REASSERT_DELAY_MS),
            Tick(PAUSE_OWNERSHIP_HOLD_MS + 500),
        ]);
    }
    fn step(self, s: &mut StemState, action: Act) -> Option<()> {
        use Act::*;
        s.steps += 1;
        match action {
            MidPlaybackRestartA => s.a_wants_output = false,
            StemPauseA => {
                let restarted = !s.a_wants_output;
                (s.a_playing, s.a_last_played_at) = (false, Some(s.now));
                if s.a_owns && (self != Bug::StemPauseRequiresWantsOutput || s.a_wants_output) {
                    s.a_stem = Some(StemPhase::Reassert {
                        at: s.now.saturating_add(STEM_REASSERT_DELAY_MS),
                        until: s.now.saturating_add(PAUSE_OWNERSHIP_HOLD_MS),
                    });
                } else if restarted {
                    s.viol |= 8;
                }
            }
            CrownBouncePlayOnB => {
                s.b_playing = true;
                if self == Bug::NoQuietOnIdleRemotePlay {
                    (s.b_quieted, s.viol) = (false, s.viol | 1);
                } else {
                    (s.b_quieted, s.b_idle_remote_at) = (true, Some(s.now));
                }
                self.arm_resume(s);
            }
            DeskWakeB => {
                s.b_desk_idle = false;
                if s.b_idle_remote_at.take().is_some() {
                    (s.b_quieted, s.a_owns, s.a_stem) = (false, false, None);
                }
            }
            ActivityOnB => {
                let held = s
                    .a_last_played_at
                    .is_some_and(|at| s.now.saturating_since(at) < PAUSE_OWNERSHIP_HOLD_MS);
                if self == Bug::NoPauseOwnershipHold || !held {
                    s.viol |= u8::from(held) << 1;
                    (s.a_owns, s.a_stem) = (false, None);
                }
            }
            RemotePeerPlaysLater => {
                if s.a_last_played_at
                    .is_some_and(|at| s.now.saturating_since(at) >= PAUSE_OWNERSHIP_HOLD_MS)
                {
                    self.arm_resume(s);
                }
            }
            Tick(ms) => s.now = s.now.saturating_add(ms),
        }
        if s.b_idle_remote_at
            .is_some_and(|at| s.now.saturating_since(at) >= IDLE_REMOTE_PLAY_GRACE_MS)
        {
            (s.b_idle_remote_at, s.b_playing, s.b_quieted) = (None, false, false);
        }
        if let Some(phase) = s.a_stem {
            match phase {
                StemPhase::Reassert { until, .. } | StemPhase::Armed { until }
                    if self != Bug::ZombieStemPauseNeverExpires && s.now.0 >= until.0 =>
                {
                    s.a_stem = None;
                }
                StemPhase::Reassert { at, until } if s.now.0 >= at.0 => {
                    (s.a_reasserted, s.a_stem) = (true, Some(StemPhase::Armed { until }));
                }
                StemPhase::Resume { at } if s.now.0 >= at.0 => {
                    s.a_stem = None;
                    if s.a_owns && !s.a_playing && !s.b_playing {
                        let late = s.a_last_played_at.is_some_and(|p| {
                            at.saturating_since(p) > PAUSE_OWNERSHIP_HOLD_MS + STEM_RESUME_DELAY_MS
                        });
                        s.viol |= u8::from(late) << 2;
                        s.a_playing = true;
                    }
                }
                _ => {}
            }
        }
        Some(())
    }
}
suite_tests!("stem_pause_handoff", [
    StemPauseRequiresWantsOutput => 3, NoQuietOnIdleRemotePlay => 0,
    NoPauseOwnershipHold => 1, ZombieStemPauseNeverExpires => 2
]);
