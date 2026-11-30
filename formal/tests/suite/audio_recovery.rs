use fleetpods::audio::route::{
    playback_started, Card, Graph, LiveStream, Router, Sink, StreamTarget, Work,
};
use fleetpods::linux::pipewire::formal_mutes::MutesMachine;
use fleetpods::types::MonoMs;
use stateright::{Model, Property};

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
    mutes: MutesMachine,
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

struct AudioRecoveryModel {
    bug: Bug,
}

fn build_graph(s: &AudioState) -> Graph {
    let acc = super::accessory();
    let (id, generation) = s.gen.pair();
    let sink = match s.loc {
        Loc::Speakers => Some("alsa_output.speakers"),
        Loc::Pods => Some("bluez_output.AA_BB_CC_DD_EE_01.1"),
        Loc::Gone => None,
    };
    Graph {
        default_sink: if s.default_on_pods {
            "bluez_output.AA_BB_CC_DD_EE_01.1"
        } else {
            "alsa_output.speakers"
        }
        .into(),
        sinks: vec![
            Sink { name: "alsa_output.speakers".into(), address: None, profile: None },
            Sink {
                name: "bluez_output.AA_BB_CC_DD_EE_01.1".into(),
                address: Some(acc),
                profile: Some("a2dp-sink-sbc_xq".into()),
            },
        ],
        streams: sink
            .map(|sink| LiveStream {
                id,
                generation,
                sink: sink.into(),
                role: "Music".into(),
                node: "firefox".into(),
                mute: false,
                temporarily_muted: s.soft_muted,
                volume: 1.0,
                corked: false,
                pinned: false,
            })
            .into_iter()
            .collect(),
        cards: vec![Card {
            name: "bluez_card.AA_BB_CC_DD_EE_01".into(),
            address: Some(acc),
            profiles: vec!["a2dp-sink-sbc_xq".into()],
            active: Some("a2dp-sink-sbc_xq".into()),
        }],
    }
}

fn live_mutes(s: &AudioState) -> Vec<(u32, u64, Option<u32>)> {
    (s.loc != Loc::Gone)
        .then(|| {
            let (id, g) = s.gen.pair();
            (id, g, Some(42))
        })
        .into_iter()
        .collect()
}

impl AudioRecoveryModel {
    fn apply_work(&self, next: &mut AudioState, work: Vec<Work>) {
        let mut seen_non_quiet = false;
        for item in &work {
            if matches!(item, Work::Quiet(_)) {
                next.quiet_order_broken |= seen_non_quiet;
            } else {
                seen_non_quiet = true;
            }
        }
        for item in work {
            match item {
                Work::Quiet(targets) => {
                    for t in targets {
                        if let Some(&(_, gen, Some(obj))) = live_mutes(next)
                            .iter()
                            .find(|&&(id, g, _)| id == t.id && g == t.generation)
                        {
                            let mut muted = false;
                            next.mutes.hold(t, obj, |_, m| {
                                muted = m;
                                true
                            });
                            if muted {
                                next.soft_muted = true;
                                next.muted_by_us[usize::from(gen == 200)] = true;
                            }
                        }
                    }
                }
                Work::Restart(r) => next.restart_in_flight = Some(r.id),
                Work::Start(s) => next.start_in_flight = Some(s.id),
                Work::SetDefault(name) => next.default_on_pods = name.contains("bluez_output"),
                Work::Move(mv) => {
                    if next.loc != Loc::Gone {
                        next.loc = if mv.sink.contains("bluez_output") {
                            Loc::Pods
                        } else {
                            Loc::Speakers
                        };
                    }
                    if self.bug == Bug::PrematureResumeDuringRecovery
                        && next.paused_for_recovery
                        && mv.sink.contains("bluez_output")
                        && next.router.recovering()
                    {
                        (next.paused_for_recovery, next.resumed_while_recovering) = (false, true);
                    }
                }
                Work::Restore(snaps) => {
                    for s in snaps {
                        next.mutes.release(StreamTarget { id: s.id, generation: s.generation });
                    }
                }
            }
        }
        next.mutes.observe(&live_mutes(next));
    }
}

impl Model for AudioRecoveryModel {
    type State = AudioState;
    type Action = Act;

    fn init_states(&self) -> Vec<Self::State> {
        vec![AudioState::default()]
    }

    fn actions(&self, s: &Self::State, actions: &mut Vec<Self::Action>) {
        if s.steps >= 9 {
            return;
        }
        if !s.router.wants_output() && !s.router.recovering() && s.recovery_id == 0 {
            actions.push(Act::ClaimAndBeginRecovery);
        }
        actions.push(Act::PumpGraphAndWork);
        if s.restart_in_flight.is_some() {
            actions.extend([Act::FinishRestart(true), Act::FinishRestart(false)]);
        }
        if s.start_in_flight.is_some() {
            actions.extend([Act::FinishStart(true), Act::FinishStart(false)]);
        }
        if s.router.wants_output() && s.steps <= 4 {
            actions.push(Act::StartHandoff);
        }
        if s.gen == Gen::Gen1 && !s.mutes.is_empty() {
            actions.push(Act::RecycleStreamSameObjectId);
        }
        if !s.mutes.is_empty() {
            actions.push(Act::CleanUpMutes);
        }
        if s.soft_muted && s.loc != Loc::Gone {
            actions.push(Act::ReleaseSoftMuteOnSameStream);
        }
        if (s.router.recovering() || s.router.wants_output()) && s.steps <= 3 {
            actions.push(Act::ForgetServer);
        }
        if s.now.0 < 1_800 {
            actions.push(Act::Tick(600));
        }
    }

    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut next = state.clone();
        next.steps += 1;
        match action {
            Act::ClaimAndBeginRecovery => {
                next.router.claim();
                next.recovery_id += 1;
                let graph = build_graph(&next);
                if next.router.begin_recovery(
                    next.recovery_id,
                    super::accessory(),
                    &graph,
                    next.now,
                ) {
                    next.paused_for_recovery = true;
                }
            }
            Act::PumpGraphAndWork => {
                let graph = build_graph(&next);
                if next
                    .router
                    .on_graph(Some(super::accessory()), &graph, false, next.now)
                    .failure
                    .is_some()
                {
                    next.paused_for_recovery = false;
                }
                let work = next.router.take_work(next.now, false);
                self.apply_work(&mut next, work);
            }
            Act::FinishRestart(ok) => {
                let id = next.restart_in_flight.take()?;
                let _ = next.router.finish_recovery(id, ok);
                if !ok {
                    next.paused_for_recovery = false;
                }
            }
            Act::FinishStart(ok) => {
                let id = next.start_in_flight.take()?;
                if next.router.finish_start(id, ok) && next.paused_for_recovery {
                    next.resumed_while_recovering |= next.router.recovering();
                    next.paused_for_recovery = false;
                }
            }
            Act::StartHandoff => {
                let graph = build_graph(&next);
                next.router.handoff(Some(super::accessory()), Some(&graph), next.now);
                next.paused_for_recovery = false;
                let mut work = next.router.take_work(next.now, true);
                if self.bug == Bug::PauseBeforeQuietOnHandoff && !work.is_empty() {
                    work.insert(0, Work::SetDefault("alsa_output.speakers".into()));
                }
                self.apply_work(&mut next, work);
            }
            Act::RecycleStreamSameObjectId => {
                next.mutes.release(StreamTarget { id: 1, generation: 100 });
                (next.gen, next.loc, next.soft_muted) =
                    (Gen::Gen2RecycledObj, Loc::Speakers, false);
            }
            Act::CleanUpMutes => {
                let live = live_mutes(&next);
                let idx = usize::from(next.gen == Gen::Gen2RecycledObj);
                if self.bug == Bug::UnmuteRecycledObjectId && idx == 1 && !next.muted_by_us[1] {
                    next.unmuted_wrong_gen = true;
                } else {
                    next.mutes.clean_up(&live, next.now, |obj_id, mute| {
                        if !mute && obj_id == 42 {
                            if !next.muted_by_us[idx] {
                                next.unmuted_wrong_gen = true;
                            } else {
                                (next.soft_muted, next.muted_by_us[idx]) = (false, false);
                            }
                        }
                        true
                    });
                }
            }
            Act::ReleaseSoftMuteOnSameStream => {
                let prev = build_graph(&next);
                next.soft_muted = false;
                let curr = build_graph(&next);
                next.false_play_started |= if self.bug == Bug::SoftMuteReleaseTriggersPlayback {
                    curr.streams.iter().any(|s| {
                        !s.mute
                            && !s.temporarily_muted
                            && !prev.streams.iter().any(|o| {
                                o.generation == s.generation && !o.mute && !o.temporarily_muted
                            })
                    })
                } else {
                    playback_started(
                        Some(&prev),
                        &curr,
                        super::accessory(),
                        next.router.source_sink(),
                    )
                };
            }
            Act::ForgetServer => {
                next.router.forget_server();
                next.mutes.release_all();
                (next.restart_in_flight, next.start_in_flight, next.paused_for_recovery) =
                    (None, None, false);
            }
            Act::Tick(ms) => next.now = next.now.saturating_add(ms),
        }
        Some(next)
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

#[test]
fn production_audio_recovery_satisfies_all_invariants() {
    super::verify("audio_recovery", AudioRecoveryModel { bug: Bug::None });
}

#[test]
fn replays_historical_audio_recovery_bugs_and_catches_each_one() {
    super::replay(
        "audio_recovery",
        [
            (
                Bug::PrematureResumeDuringRecovery,
                "players are never resumed while Router::recovering() is true",
            ),
            (
                Bug::UnmuteRecycledObjectId,
                "TemporaryMutes never unmutes a recycled PipeWire object_id",
            ),
            (Bug::PauseBeforeQuietOnHandoff, "Work::Quiet always precedes non-quiet work"),
            (
                Bug::SoftMuteReleaseTriggersPlayback,
                "releasing FleetPods softMute never triggers playback_started",
            ),
        ]
        .map(|(b, p)| (b, p, AudioRecoveryModel { bug: b })),
    );
}
