use fleetpods::audio::route::{playback_started, Graph, LiveStream, Router, StreamTarget, Work};
use fleetpods::linux::pipewire::TemporaryMutes;
use fleetpods::types::MonoMs;
use stateright::{Model, Property};
use std::collections::HashMap;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bug {
    None,
    PrematureResumeDuringRecovery,
    UnmuteRecycledObjectId,
    PauseBeforeQuietOnHandoff,
    SoftMuteReleaseTriggersPlayback,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
enum Loc {
    Speakers,
    #[default]
    Pods,
    Gone,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
enum Gen {
    #[default]
    Gen1,
    Gen2RecycledObj,
}
impl Gen {
    fn pair(self) -> (u32, u64) {
        if self == Self::Gen1 {
            (1, 100)
        } else {
            (2, 200)
        }
    }
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct AudioState {
    router: Router,
    mutes: TemporaryMutes,
    now: MonoMs,
    default_on_pods: bool,
    loc: Loc,
    gen: Gen,
    soft_muted: bool,
    muted_by_us: [bool; 2],
    recovery_id: u64,
    restart_in_flight: Option<u64>,
    start_in_flight: Option<u64>,
    paused_for_recovery: bool,
    resumed_while_recovering: bool,
    unmuted_wrong_gen: bool,
    quiet_order_broken: bool,
    false_play_started: bool,
    steps: u8,
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Act {
    ClaimAndBeginRecovery,
    PumpGraphAndWork,
    FinishRestart(bool),
    FinishStart(bool),
    StartHandoff,
    RecycleStreamSameObjectId,
    CleanUpMutes,
    ReleaseSoftMuteOnSameStream,
    ForgetServer,
    Tick(u64),
}
struct AudioRecoveryModel(Bug);
const SPEAKERS: &str = "alsa_output.speakers";
const PODS: &str = "bluez_output.AA_BB_CC_DD_EE_01.1";
fn build_graph(s: &AudioState) -> Graph {
    let (id, generation) = s.gen.pair();
    let sink = match s.loc {
        Loc::Speakers => Some(SPEAKERS),
        Loc::Pods => Some(PODS),
        Loc::Gone => None,
    };
    let stream = sink.map(|sink| LiveStream {
        id,
        generation,
        sink: sink.into(),
        role: "Music".into(),
        node: "firefox".into(),
        binary: String::new(),
        mute: false,
        temporarily_muted: s.soft_muted,
        volume: 1.0,
        corked: false,
        pinned: false,
    });
    super::pods_graph(PODS, SPEAKERS, "a2dp-sink-sbc_xq", s.default_on_pods, true, true, stream)
}
fn live_mutes(s: &AudioState) -> HashMap<u32, (u64, Option<u32>)> {
    (s.loc != Loc::Gone)
        .then(|| {
            let (id, g) = s.gen.pair();
            (id, (g, Some(42)))
        })
        .into_iter()
        .collect()
}
impl AudioRecoveryModel {
    fn apply_work(&self, s: &mut AudioState, work: Vec<Work>) {
        let mut non_quiet = false;
        for item in &work {
            if matches!(item, Work::Quiet(_)) {
                s.quiet_order_broken |= non_quiet;
            } else {
                non_quiet = true;
            }
        }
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
                                s.soft_muted = true;
                                s.muted_by_us[usize::from(gen == 200)] = true;
                            }
                        }
                    }
                }
                Work::Restart(r) => s.restart_in_flight = Some(r.id),
                Work::Start(st) => s.start_in_flight = Some(st.id),
                Work::SetDefault(name) => s.default_on_pods = name.contains("bluez_output"),
                Work::Move(mv) => {
                    let on_pods = mv.sink.contains("bluez_output");
                    if s.loc != Loc::Gone {
                        s.loc = if on_pods { Loc::Pods } else { Loc::Speakers };
                    }
                    if self.0 == Bug::PrematureResumeDuringRecovery
                        && s.paused_for_recovery
                        && on_pods
                        && s.router.recovering()
                    {
                        (s.paused_for_recovery, s.resumed_while_recovering) = (false, true);
                    }
                }
                Work::Restore(snaps) => {
                    for snap in snaps {
                        s.mutes.release(StreamTarget { id: snap.id, generation: snap.generation });
                    }
                }
            }
        }
        s.mutes.observe(&live_mutes(s));
    }
}
impl Model for AudioRecoveryModel {
    type State = AudioState;
    type Action = Act;
    fn init_states(&self) -> Vec<Self::State> {
        vec![AudioState::default()]
    }
    fn actions(&self, s: &Self::State, out: &mut Vec<Self::Action>) {
        if s.steps >= 9 {
            return;
        }
        if !s.router.wants_output() && !s.router.recovering() && s.recovery_id == 0 {
            out.push(Act::ClaimAndBeginRecovery);
        }
        out.push(Act::PumpGraphAndWork);
        if s.restart_in_flight.is_some() {
            out.extend([Act::FinishRestart(true), Act::FinishRestart(false)]);
        }
        if s.start_in_flight.is_some() {
            out.extend([Act::FinishStart(true), Act::FinishStart(false)]);
        }
        if s.router.wants_output() && s.steps <= 4 {
            out.push(Act::StartHandoff);
        }
        if !s.mutes.is_empty() {
            if s.gen == Gen::Gen1 {
                out.push(Act::RecycleStreamSameObjectId);
            }
            out.push(Act::CleanUpMutes);
        }
        if s.soft_muted && s.loc != Loc::Gone {
            out.push(Act::ReleaseSoftMuteOnSameStream);
        }
        if (s.router.recovering() || s.router.wants_output()) && s.steps <= 3 {
            out.push(Act::ForgetServer);
        }
        if s.now.0 < 1_800 {
            out.push(Act::Tick(600));
        }
    }
    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut s = state.clone();
        s.steps += 1;
        match action {
            Act::ClaimAndBeginRecovery => {
                s.router.claim();
                s.recovery_id += 1;
                let g = build_graph(&s);
                if s.router.begin_recovery(s.recovery_id, super::accessory(), &g, s.now) {
                    s.paused_for_recovery = true;
                }
            }
            Act::PumpGraphAndWork => {
                let g = build_graph(&s);
                if s.router.on_graph(Some(super::accessory()), &g, false, s.now).failure.is_some() {
                    s.paused_for_recovery = false;
                }
                let work = s.router.take_work(s.now, false);
                self.apply_work(&mut s, work);
            }
            Act::FinishRestart(ok) => {
                let id = s.restart_in_flight.take()?;
                let _ = s.router.finish_recovery(id, ok);
                if !ok {
                    s.paused_for_recovery = false;
                }
            }
            Act::FinishStart(ok) => {
                let id = s.start_in_flight.take()?;
                if s.router.finish_start(id, ok) && s.paused_for_recovery {
                    s.resumed_while_recovering |= s.router.recovering();
                    s.paused_for_recovery = false;
                }
            }
            Act::StartHandoff => {
                let g = build_graph(&s);
                s.router.handoff(Some(super::accessory()), Some(&g), s.now);
                s.paused_for_recovery = false;
                let mut work = s.router.take_work(s.now, true);
                if self.0 == Bug::PauseBeforeQuietOnHandoff && !work.is_empty() {
                    work.insert(0, Work::SetDefault(SPEAKERS.into()));
                }
                self.apply_work(&mut s, work);
            }
            Act::RecycleStreamSameObjectId => {
                s.mutes.release(StreamTarget { id: 1, generation: 100 });
                (s.gen, s.loc, s.soft_muted) = (Gen::Gen2RecycledObj, Loc::Speakers, false);
            }
            Act::CleanUpMutes => {
                let live = live_mutes(&s);
                let idx = usize::from(s.gen == Gen::Gen2RecycledObj);
                if self.0 == Bug::UnmuteRecycledObjectId && idx == 1 && !s.muted_by_us[1] {
                    s.unmuted_wrong_gen = true;
                } else {
                    s.mutes.clean_up(&live, s.now, |obj, mute| {
                        if !mute && obj == 42 {
                            if !s.muted_by_us[idx] {
                                s.unmuted_wrong_gen = true;
                            } else {
                                (s.soft_muted, s.muted_by_us[idx]) = (false, false);
                            }
                        }
                        true
                    });
                }
            }
            Act::ReleaseSoftMuteOnSameStream => {
                let prev = build_graph(&s);
                s.soft_muted = false;
                let curr = build_graph(&s);
                s.false_play_started |= if self.0 == Bug::SoftMuteReleaseTriggersPlayback {
                    curr.streams.iter().any(|st| {
                        !st.mute
                            && !st.temporarily_muted
                            && !prev.streams.iter().any(|o| {
                                o.generation == st.generation && !o.mute && !o.temporarily_muted
                            })
                    })
                } else {
                    playback_started(Some(&prev), &curr, super::accessory(), s.router.source_sink())
                };
            }
            Act::ForgetServer => {
                s.router.forget_server();
                s.mutes.release_all();
                (s.restart_in_flight, s.start_in_flight, s.paused_for_recovery) =
                    (None, None, false);
            }
            Act::Tick(ms) => s.now = s.now.saturating_add(ms),
        }
        Some(s)
    }
    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            prop!("players are never resumed while Router::recovering() is true", |s| {
                !s.resumed_while_recovering
            }),
            prop!("TemporaryMutes never unmutes a recycled PipeWire object_id", |s| {
                !s.unmuted_wrong_gen
            }),
            prop!("Work::Quiet always precedes non-quiet work", |s| !s.quiet_order_broken),
            prop!("releasing FleetPods softMute never triggers playback_started", |s| {
                !s.false_play_started
            }),
            prop!("Router::forget_server clears recovery and held streams", |s| {
                s.router.wants_output()
                    || s.restart_in_flight.is_some()
                    || s.start_in_flight.is_some()
                    || s.router.recovering()
                    || !s.paused_for_recovery
            }),
        ]
    }
}
suite_tests!(
    "audio_recovery",
    AudioRecoveryModel,
    [
        (
            Bug::PrematureResumeDuringRecovery,
            "players are never resumed while Router::recovering() is true",
        ),
        (Bug::UnmuteRecycledObjectId, "TemporaryMutes never unmutes a recycled PipeWire object_id"),
        (Bug::PauseBeforeQuietOnHandoff, "Work::Quiet always precedes non-quiet work"),
        (
            Bug::SoftMuteReleaseTriggersPlayback,
            "releasing FleetPods softMute never triggers playback_started",
        ),
    ]
);
