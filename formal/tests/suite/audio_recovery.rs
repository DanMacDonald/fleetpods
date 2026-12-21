use super::{accessory, pods_graph, Props, Spec};
use fleetpods::audio::route::{playback_started, Graph, LiveStream, Router, StreamTarget, Work};
use fleetpods::linux::pipewire::TemporaryMutes;
use fleetpods::types::MonoMs;
use std::collections::HashMap;
const SPEAKERS: &str = "alsa_output.speakers";
const PODS: &str = "bluez_output.AA_BB_CC_DD_EE_01.1";
const P: &[&str] = &[
    "players are never resumed while Router::recovering() is true",
    "TemporaryMutes never unmutes a recycled PipeWire object_id",
    "Work::Quiet always precedes non-quiet work",
    "releasing FleetPods softMute never triggers playback_started",
    "Router::forget_server clears recovery and held streams",
];
bugs! {
    PrematureResumeDuringRecovery, UnmuteRecycledObjectId,
    PauseBeforeQuietOnHandoff, SoftMuteReleaseTriggersPlayback
}
state!(viol AudioState {
    router: Router, mutes: TemporaryMutes, now: MonoMs, default_on_pods: bool,
    loc: Option<bool>, recycled: bool, soft_muted: bool, muted_by_us: [bool; 2],
    recovery_id: u64, restart_in_flight: Option<u64>, start_in_flight: Option<u64>,
    paused_for_recovery: bool, steps: u8,
});
acts!(Act {
    ClaimAndBeginRecovery, PumpGraphAndWork, FinishRestart(bool), FinishStart(bool),
    StartHandoff, RecycleStreamSameObjectId, CleanUpMutes, ReleaseSoftMuteOnSameStream,
    ForgetServer, Tick(u64),
});
fn build_graph(s: &AudioState) -> Graph {
    let (id, generation) = if s.recycled { (2, 200) } else { (1, 100) };
    let stream = s.loc.map(|pods| LiveStream {
        id,
        generation,
        sink: if pods { PODS } else { SPEAKERS }.into(),
        role: "Music".into(),
        node: "firefox".into(),
        binary: String::new(),
        mute: false,
        temporarily_muted: s.soft_muted,
        volume: 1.0,
        corked: false,
        pinned: false,
    });
    pods_graph([PODS, SPEAKERS, "a2dp-sink-sbc_xq"], [s.default_on_pods, true, true], stream)
}
fn live_mutes(s: &AudioState) -> HashMap<u32, (u64, Option<u32>)> {
    let (id, g) = if s.recycled { (2, 200) } else { (1, 100) };
    s.loc.map(|_| (id, (g, Some(42)))).into_iter().collect()
}
impl Bug {
    fn apply_work(self, s: &mut AudioState, work: Vec<Work>) {
        let quiet_end = work.iter().take_while(|w| matches!(w, Work::Quiet(_))).count();
        s.viol |= u8::from(work[quiet_end..].iter().any(|w| matches!(w, Work::Quiet(_)))) << 2;
        for item in work {
            match item {
                Work::Quiet(targets) => {
                    for t in targets {
                        if let Some(&(gen, Some(obj))) =
                            live_mutes(s).get(&t.id).filter(|&&(g, _)| g == t.generation)
                        {
                            let mut muted = false;
                            s.mutes.hold(t, obj, |_, m| {
                                muted = m;
                                true
                            });
                            if muted {
                                (s.soft_muted, s.muted_by_us[usize::from(gen == 200)]) =
                                    (true, true);
                            }
                        }
                    }
                }
                Work::Restart(r) => s.restart_in_flight = Some(r.id),
                Work::Start(st) => s.start_in_flight = Some(st.id),
                Work::SetDefault(name) => s.default_on_pods = name.contains("bluez_output"),
                Work::Move(mv) => {
                    let on_pods = mv.sink.contains("bluez_output");
                    if s.loc.is_some() {
                        s.loc = Some(on_pods);
                    }
                    if self == Bug::PrematureResumeDuringRecovery
                        && s.paused_for_recovery
                        && on_pods
                        && s.router.recovering()
                    {
                        s.paused_for_recovery = false;
                        s.viol |= 1;
                    }
                }
                Work::Restore(snaps) => snaps.into_iter().for_each(|n| {
                    s.mutes.release(StreamTarget { id: n.id, generation: n.generation });
                }),
            }
        }
        s.mutes.observe(&live_mutes(s));
    }
}
impl Spec for Bug {
    type State = AudioState;
    type Action = Act;
    const PROPS: &'static [&'static str] = P.split_at(4).0;
    fn init(self) -> Vec<AudioState> {
        vec![AudioState { loc: Some(true), ..Default::default() }]
    }
    fn actions(self, s: &AudioState, out: &mut Vec<Act>) {
        use Act::*;
        if s.steps >= 9 {
            return;
        }
        out.push(PumpGraphAndWork);
        let (want, rec) = (s.router.wants_output(), s.router.recovering());
        push_if!(out,
            !want && !rec && s.recovery_id == 0 => ClaimAndBeginRecovery,
            s.restart_in_flight.is_some() => [FinishRestart(true), FinishRestart(false)],
            s.start_in_flight.is_some() => [FinishStart(true), FinishStart(false)],
            want && s.steps <= 4 => StartHandoff,
            !s.mutes.is_empty() && !s.recycled => RecycleStreamSameObjectId,
            !s.mutes.is_empty() => CleanUpMutes,
            s.soft_muted && s.loc.is_some() => ReleaseSoftMuteOnSameStream,
            (rec || want) && s.steps <= 3 => ForgetServer,
            s.now.0 < 1_800 => Tick(600),
        );
    }
    fn step(self, s: &mut AudioState, action: Act) -> Option<()> {
        use Act::*;
        s.steps += 1;
        match action {
            ClaimAndBeginRecovery => {
                s.router.claim();
                s.recovery_id += 1;
                let g = build_graph(s);
                s.paused_for_recovery |=
                    s.router.begin_recovery(s.recovery_id, accessory(), &g, s.now);
            }
            PumpGraphAndWork => {
                let g = build_graph(s);
                s.paused_for_recovery &=
                    s.router.on_graph(Some(accessory()), &g, false, s.now).failure.is_none();
                let work = s.router.take_work(s.now, false);
                self.apply_work(s, work);
            }
            FinishRestart(ok) => {
                let id = s.restart_in_flight.take()?;
                let _ = s.router.finish_recovery(id, ok);
                s.paused_for_recovery &= ok;
            }
            FinishStart(ok) => {
                let id = s.start_in_flight.take()?;
                if s.router.finish_start(id, ok) && s.paused_for_recovery {
                    s.viol |= u8::from(s.router.recovering());
                    s.paused_for_recovery = false;
                }
            }
            StartHandoff => {
                let g = build_graph(s);
                s.router.handoff(Some(accessory()), Some(&g), s.now);
                s.paused_for_recovery = false;
                let mut work = s.router.take_work(s.now, true);
                if self == Bug::PauseBeforeQuietOnHandoff && !work.is_empty() {
                    work.insert(0, Work::SetDefault(SPEAKERS.into()));
                }
                self.apply_work(s, work);
            }
            RecycleStreamSameObjectId => {
                s.mutes.release(StreamTarget { id: 1, generation: 100 });
                (s.recycled, s.loc, s.soft_muted) = (true, Some(false), false);
            }
            CleanUpMutes => {
                let (live, idx) = (live_mutes(s), usize::from(s.recycled));
                if self == Bug::UnmuteRecycledObjectId && idx == 1 && !s.muted_by_us[1] {
                    s.viol |= 2;
                } else {
                    s.mutes.clean_up(&live, s.now, |obj, mute| {
                        if !mute && obj == 42 {
                            if !s.muted_by_us[idx] {
                                s.viol |= 2;
                            } else {
                                (s.soft_muted, s.muted_by_us[idx]) = (false, false);
                            }
                        }
                        true
                    });
                }
            }
            ReleaseSoftMuteOnSameStream => {
                let prev = build_graph(s);
                s.soft_muted = false;
                let curr = build_graph(s);
                let on = |st: &LiveStream| !st.mute && !st.temporarily_muted;
                let bad = if self == Bug::SoftMuteReleaseTriggersPlayback {
                    curr.streams.iter().any(|st| {
                        on(st)
                            && !prev.streams.iter().any(|o| o.generation == st.generation && on(o))
                    })
                } else {
                    playback_started(Some(&prev), &curr, accessory(), s.router.source_sink())
                };
                s.viol |= u8::from(bad) << 3;
            }
            ForgetServer => {
                s.router.forget_server();
                s.mutes.release_all();
                (s.restart_in_flight, s.start_in_flight, s.paused_for_recovery) =
                    (None, None, false);
            }
            Tick(ms) => s.now = s.now.saturating_add(ms),
        }
        Some(())
    }
    fn extra_props(self) -> Props<Self> {
        vec![prop!(P[4], |s| {
            s.router.wants_output()
                || s.restart_in_flight.is_some()
                || s.start_in_flight.is_some()
                || s.router.recovering()
                || !s.paused_for_recovery
        })]
    }
}
suite_tests!("audio_recovery", [
    PrematureResumeDuringRecovery => 0, UnmuteRecycledObjectId => 1,
    PauseBeforeQuietOnHandoff => 2, SoftMuteReleaseTriggersPlayback => 3
]);
