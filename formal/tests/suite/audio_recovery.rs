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
enum StreamLocation {
    Speakers,
    #[default]
    Pods,
    Gone,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
enum StreamGen {
    #[default]
    Gen1,
    Gen2RecycledObj,
}

impl StreamGen {
    fn pair(self) -> (u32, u64) {
        match self {
            Self::Gen1 => (1, 100),
            Self::Gen2RecycledObj => (2, 200),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct AudioState {
    router: Router,
    mutes: MutesMachine,
    now: MonoMs,
    default_on_pods: bool,
    stream_loc: StreamLocation,
    stream_gen: StreamGen,
    soft_muted: bool,
    muted_by_us_gen1: bool,
    muted_by_us_gen2: bool,
    recovery_id: u64,
    restart_in_flight: Option<u64>,
    start_in_flight: Option<u64>,
    players_paused_for_recovery: bool,
    resumed_while_recovering: bool,
    unmuted_wrong_generation: bool,
    quiet_ordering_violated: bool,
    false_playback_started: bool,
    steps: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum AudioAction {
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
    let (id, generation) = s.stream_gen.pair();
    let sink = match s.stream_loc {
        StreamLocation::Speakers => Some("alsa_output.speakers"),
        StreamLocation::Pods => Some("bluez_output.AA_BB_CC_DD_EE_01.1"),
        StreamLocation::Gone => None,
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
    if s.stream_loc == StreamLocation::Gone {
        Vec::new()
    } else {
        let (id, generation) = s.stream_gen.pair();
        vec![(id, generation, Some(42))]
    }
}

impl AudioRecoveryModel {
    fn apply_work(&self, next: &mut AudioState, work: Vec<Work>) {
        let mut seen_non_quiet = false;
        for item in &work {
            if matches!(item, Work::Quiet(_)) {
                next.quiet_ordering_violated |= seen_non_quiet;
            } else {
                seen_non_quiet = true;
            }
        }
        for item in work {
            match item {
                Work::Quiet(targets) => {
                    for target in targets {
                        if let Some(&(_, gen, Some(obj))) = live_mutes(next)
                            .iter()
                            .find(|&&(id, g, _)| id == target.id && g == target.generation)
                        {
                            let mut muted = false;
                            next.mutes.hold(target, obj, |_, m| {
                                muted = m;
                                true
                            });
                            if muted {
                                next.soft_muted = true;
                                if gen == 100 {
                                    next.muted_by_us_gen1 = true;
                                } else if gen == 200 {
                                    next.muted_by_us_gen2 = true;
                                }
                            }
                        }
                    }
                }
                Work::Restart(r) => next.restart_in_flight = Some(r.id),
                Work::Start(s) => next.start_in_flight = Some(s.id),
                Work::SetDefault(name) => next.default_on_pods = name.contains("bluez_output"),
                Work::Move(mv) => {
                    if next.stream_loc != StreamLocation::Gone {
                        next.stream_loc = if mv.sink.contains("bluez_output") {
                            StreamLocation::Pods
                        } else {
                            StreamLocation::Speakers
                        };
                    }
                    if self.bug == Bug::PrematureResumeDuringRecovery
                        && next.players_paused_for_recovery
                        && mv.sink.contains("bluez_output")
                        && next.router.recovering()
                    {
                        next.players_paused_for_recovery = false;
                        next.resumed_while_recovering = true;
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
    type Action = AudioAction;

    fn init_states(&self) -> Vec<Self::State> {
        vec![AudioState::default()]
    }

    fn actions(&self, s: &Self::State, actions: &mut Vec<Self::Action>) {
        if s.steps >= 9 {
            return;
        }
        if !s.router.wants_output() && !s.router.recovering() && s.recovery_id == 0 {
            actions.push(AudioAction::ClaimAndBeginRecovery);
        }
        actions.push(AudioAction::PumpGraphAndWork);
        if s.restart_in_flight.is_some() {
            actions.extend([AudioAction::FinishRestart(true), AudioAction::FinishRestart(false)]);
        }
        if s.start_in_flight.is_some() {
            actions.extend([AudioAction::FinishStart(true), AudioAction::FinishStart(false)]);
        }
        if s.router.wants_output() && s.steps <= 4 {
            actions.push(AudioAction::StartHandoff);
        }
        if s.stream_gen == StreamGen::Gen1 && !s.mutes.is_empty() {
            actions.push(AudioAction::RecycleStreamSameObjectId);
        }
        if !s.mutes.is_empty() {
            actions.push(AudioAction::CleanUpMutes);
        }
        if s.soft_muted && s.stream_loc != StreamLocation::Gone {
            actions.push(AudioAction::ReleaseSoftMuteOnSameStream);
        }
        if (s.router.recovering() || s.router.wants_output()) && s.steps <= 3 {
            actions.push(AudioAction::ForgetServer);
        }
        if s.now.0 < 1_800 {
            actions.push(AudioAction::Tick(600));
        }
    }

    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut next = state.clone();
        next.steps += 1;
        match action {
            AudioAction::ClaimAndBeginRecovery => {
                next.router.claim();
                next.recovery_id += 1;
                let graph = build_graph(&next);
                if next.router.begin_recovery(
                    next.recovery_id,
                    super::accessory(),
                    &graph,
                    next.now,
                ) {
                    next.players_paused_for_recovery = true;
                }
            }
            AudioAction::PumpGraphAndWork => {
                let graph = build_graph(&next);
                if next
                    .router
                    .on_graph(Some(super::accessory()), &graph, false, next.now)
                    .failure
                    .is_some()
                {
                    next.players_paused_for_recovery = false;
                }
                let work = next.router.take_work(next.now, false);
                self.apply_work(&mut next, work);
            }
            AudioAction::FinishRestart(ok) => {
                let id = next.restart_in_flight.take()?;
                let _ = next.router.finish_recovery(id, ok);
                if !ok {
                    next.players_paused_for_recovery = false;
                }
            }
            AudioAction::FinishStart(ok) => {
                let id = next.start_in_flight.take()?;
                if next.router.finish_start(id, ok) && next.players_paused_for_recovery {
                    next.resumed_while_recovering |= next.router.recovering();
                    next.players_paused_for_recovery = false;
                }
            }
            AudioAction::StartHandoff => {
                let graph = build_graph(&next);
                next.router.handoff(Some(super::accessory()), Some(&graph), next.now);
                next.players_paused_for_recovery = false;
                let mut work = next.router.take_work(next.now, true);
                if self.bug == Bug::PauseBeforeQuietOnHandoff && !work.is_empty() {
                    work.insert(0, Work::SetDefault("alsa_output.speakers".into()));
                }
                self.apply_work(&mut next, work);
            }
            AudioAction::RecycleStreamSameObjectId => {
                next.mutes.release(StreamTarget { id: 1, generation: 100 });
                (next.stream_gen, next.stream_loc, next.soft_muted) =
                    (StreamGen::Gen2RecycledObj, StreamLocation::Speakers, false);
            }
            AudioAction::CleanUpMutes => {
                let live = live_mutes(&next);
                let (_, gen) = next.stream_gen.pair();
                let ours = if gen == 100 { next.muted_by_us_gen1 } else { next.muted_by_us_gen2 };
                if self.bug == Bug::UnmuteRecycledObjectId
                    && next.stream_gen == StreamGen::Gen2RecycledObj
                    && !next.muted_by_us_gen2
                {
                    next.unmuted_wrong_generation = true;
                } else {
                    next.mutes.clean_up(&live, next.now, |obj_id, mute| {
                        if !mute && obj_id == 42 {
                            if !ours {
                                next.unmuted_wrong_generation = true;
                            } else {
                                next.soft_muted = false;
                                if gen == 100 {
                                    next.muted_by_us_gen1 = false;
                                } else {
                                    next.muted_by_us_gen2 = false;
                                }
                            }
                        }
                        true
                    });
                }
            }
            AudioAction::ReleaseSoftMuteOnSameStream => {
                let prev = build_graph(&next);
                next.soft_muted = false;
                let curr = build_graph(&next);
                next.false_playback_started |= if self.bug == Bug::SoftMuteReleaseTriggersPlayback {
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
            AudioAction::ForgetServer => {
                next.router.forget_server();
                next.mutes.release_all();
                (next.restart_in_flight, next.start_in_flight, next.players_paused_for_recovery) =
                    (None, None, false);
            }
            AudioAction::Tick(ms) => next.now = next.now.saturating_add(ms),
        }
        Some(next)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::<Self>::always(
                "players are never resumed while Router::recovering() is true",
                |_, s| !s.resumed_while_recovering,
            ),
            Property::<Self>::always(
                "TemporaryMutes never unmutes a recycled PipeWire object_id",
                |_, s| !s.unmuted_wrong_generation,
            ),
            Property::<Self>::always("Work::Quiet always precedes non-quiet work", |_, s| {
                !s.quiet_ordering_violated
            }),
            Property::<Self>::always(
                "releasing FleetPods softMute never triggers playback_started",
                |_, s| !s.false_playback_started,
            ),
            Property::<Self>::always(
                "Router::forget_server clears recovery and held streams",
                |_, s| {
                    s.router.wants_output()
                        || s.restart_in_flight.is_some()
                        || s.start_in_flight.is_some()
                        || s.router.recovering()
                        || !s.players_paused_for_recovery
                },
            ),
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
