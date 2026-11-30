use fleetpods::audio::route::{
    playback_started, Card, Graph, LiveStream, Router, Sink, StreamTarget, Work,
};
use fleetpods::linux::pipewire::formal_mutes::MutesMachine;
use fleetpods::types::{Address, MonoMs};
use stateright::{Checker, Model, Property};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bug {
    None,
    /// Historical bug c2a2ccb: resuming paused players as soon as streams move
    /// back to the AirPods sink while `Router::recovering()` is still true
    /// (before `Start` output completes).
    PrematureResumeDuringRecovery,
    /// Historical bug e7b555d: releasing a `softMute` by raw PipeWire
    /// `object_id` after the original stream died and a new stream recycled the
    /// same `object_id`.
    UnmuteRecycledObjectId,
    /// Historical bug 55fceff: emitting/ordering player pause or restore ahead
    /// of `Work::Quiet` during handoff.
    PauseBeforeQuietOnHandoff,
    /// Historical bug e6cb973: treating FleetPods releasing its own `softMute`
    /// (`temporarily_muted: true -> false`) as newly started playback, causing
    /// a 12 s takeover-preparation loop.
    SoftMuteReleaseTriggersPlayback,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum StreamLocation {
    Speakers,
    Pods,
    Gone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum StreamGen {
    Gen1,
    Gen2RecycledObj,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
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

fn accessory() -> Address {
    Address::new([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x01]).unwrap()
}

fn build_graph(state: &AudioState) -> Graph {
    let mut streams = Vec::new();
    let (id, generation) = match state.stream_gen {
        StreamGen::Gen1 => (1, 100),
        StreamGen::Gen2RecycledObj => (2, 200),
    };
    if let Some(sink) = match state.stream_loc {
        StreamLocation::Speakers => Some("alsa_output.speakers"),
        StreamLocation::Pods => Some("bluez_output.AA_BB_CC_DD_EE_01.1"),
        StreamLocation::Gone => None,
    } {
        streams.push(LiveStream {
            id,
            generation,
            sink: sink.to_string(),
            role: "Music".to_string(),
            node: "firefox".to_string(),
            mute: false,
            temporarily_muted: state.soft_muted,
            volume: 1.0,
            corked: false,
            pinned: false,
        });
    }
    Graph {
        default_sink: if state.default_on_pods {
            "bluez_output.AA_BB_CC_DD_EE_01.1".to_string()
        } else {
            "alsa_output.speakers".to_string()
        },
        sinks: vec![
            Sink { name: "alsa_output.speakers".to_string(), address: None, profile: None },
            Sink {
                name: "bluez_output.AA_BB_CC_DD_EE_01.1".to_string(),
                address: Some(accessory()),
                profile: Some("a2dp-sink-sbc_xq".to_string()),
            },
        ],
        streams,
        cards: vec![Card {
            name: "bluez_card.AA_BB_CC_DD_EE_01".to_string(),
            address: Some(accessory()),
            profiles: vec!["a2dp-sink-sbc_xq".to_string()],
            active: Some("a2dp-sink-sbc_xq".to_string()),
        }],
    }
}

fn live_mutes(state: &AudioState) -> Vec<(u32, u64, Option<u32>)> {
    match state.stream_loc {
        StreamLocation::Gone => Vec::new(),
        StreamLocation::Speakers | StreamLocation::Pods => {
            let (id, generation) = match state.stream_gen {
                StreamGen::Gen1 => (1, 100),
                StreamGen::Gen2RecycledObj => (2, 200),
            };
            // Both generations reuse PipeWire object_id = 42.
            vec![(id, generation, Some(42))]
        }
    }
}

impl AudioRecoveryModel {
    fn apply_work(&self, next: &mut AudioState, work: Vec<Work>) {
        let mut seen_non_quiet = false;
        for item in &work {
            match item {
                Work::Quiet(_) => {
                    if seen_non_quiet {
                        next.quiet_ordering_violated = true;
                    }
                }
                _ => seen_non_quiet = true,
            }
        }
        for item in work {
            match item {
                Work::Quiet(targets) => {
                    for target in targets {
                        if let Some(&(_, generation, Some(obj))) = live_mutes(next)
                            .iter()
                            .find(|&&(id, g, _)| id == target.id && g == target.generation)
                        {
                            let mut muted = false;
                            next.mutes.hold(target, obj, |_, mute| {
                                muted = mute;
                                true
                            });
                            if muted {
                                next.soft_muted = true;
                                if generation == 100 {
                                    next.muted_by_us_gen1 = true;
                                } else if generation == 200 {
                                    next.muted_by_us_gen2 = true;
                                }
                            }
                        }
                    }
                }
                Work::Restart(restart) => {
                    next.restart_in_flight = Some(restart.id);
                }
                Work::Start(start) => {
                    next.start_in_flight = Some(start.id);
                }
                Work::SetDefault(name) => {
                    next.default_on_pods = name.contains("bluez_output");
                }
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
                    for snap in snaps {
                        next.mutes
                            .release(StreamTarget { id: snap.id, generation: snap.generation });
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
        vec![AudioState {
            router: Router::new(),
            mutes: MutesMachine::new(),
            now: MonoMs(0),
            default_on_pods: false,
            stream_loc: StreamLocation::Pods,
            stream_gen: StreamGen::Gen1,
            soft_muted: false,
            muted_by_us_gen1: false,
            muted_by_us_gen2: false,
            recovery_id: 0,
            restart_in_flight: None,
            start_in_flight: None,
            players_paused_for_recovery: false,
            resumed_while_recovering: false,
            unmuted_wrong_generation: false,
            quiet_ordering_violated: false,
            false_playback_started: false,
            steps: 0,
        }]
    }

    fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
        if state.steps >= 9 {
            return;
        }
        if !state.router.wants_output() && !state.router.recovering() && state.recovery_id == 0 {
            actions.push(AudioAction::ClaimAndBeginRecovery);
        }
        actions.push(AudioAction::PumpGraphAndWork);
        if state.restart_in_flight.is_some() {
            actions.push(AudioAction::FinishRestart(true));
            actions.push(AudioAction::FinishRestart(false));
        }
        if state.start_in_flight.is_some() {
            actions.push(AudioAction::FinishStart(true));
            actions.push(AudioAction::FinishStart(false));
        }
        if state.router.wants_output() && state.steps <= 4 {
            actions.push(AudioAction::StartHandoff);
        }
        if state.stream_gen == StreamGen::Gen1 && !state.mutes.is_empty() {
            actions.push(AudioAction::RecycleStreamSameObjectId);
        }
        if !state.mutes.is_empty() {
            actions.push(AudioAction::CleanUpMutes);
        }
        if state.soft_muted && state.stream_loc != StreamLocation::Gone {
            actions.push(AudioAction::ReleaseSoftMuteOnSameStream);
        }
        if (state.router.recovering() || state.router.wants_output()) && state.steps <= 3 {
            actions.push(AudioAction::ForgetServer);
        }
        if state.now.0 < 1_800 {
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
                if next.router.begin_recovery(next.recovery_id, accessory(), &graph, next.now) {
                    next.players_paused_for_recovery = true;
                }
            }
            AudioAction::PumpGraphAndWork => {
                let graph = build_graph(&next);
                let outcome = next.router.on_graph(Some(accessory()), &graph, false, next.now);
                if outcome.failure.is_some() {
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
                    if next.router.recovering() {
                        next.resumed_while_recovering = true;
                    }
                    next.players_paused_for_recovery = false;
                }
            }
            AudioAction::StartHandoff => {
                let graph = build_graph(&next);
                next.router.handoff(Some(accessory()), Some(&graph), next.now);
                next.players_paused_for_recovery = false;
                let mut work = next.router.take_work(next.now, true);
                if self.bug == Bug::PauseBeforeQuietOnHandoff && !work.is_empty() {
                    work.insert(0, Work::SetDefault("alsa_output.speakers".to_string()));
                }
                self.apply_work(&mut next, work);
            }
            AudioAction::RecycleStreamSameObjectId => {
                // Original Gen1 stream disappears and Gen2 reuses PipeWire object_id 42
                // before `observe()` has pruned the stale entry.
                next.mutes.release(StreamTarget { id: 1, generation: 100 });
                next.stream_gen = StreamGen::Gen2RecycledObj;
                next.stream_loc = StreamLocation::Speakers;
                next.soft_muted = false;
            }
            AudioAction::CleanUpMutes => {
                let live = live_mutes(&next);
                let current_gen = match next.stream_gen {
                    StreamGen::Gen1 => 100,
                    StreamGen::Gen2RecycledObj => 200,
                };
                let current_muted_by_us = match next.stream_gen {
                    StreamGen::Gen1 => next.muted_by_us_gen1,
                    StreamGen::Gen2RecycledObj => next.muted_by_us_gen2,
                };
                if self.bug == Bug::UnmuteRecycledObjectId
                    && next.stream_gen == StreamGen::Gen2RecycledObj
                    && !next.muted_by_us_gen2
                {
                    // Historical bug: writing softMute=false to object_id 42
                    // without checking that generation 100 still owns object 42.
                    next.unmuted_wrong_generation = true;
                } else {
                    next.mutes.clean_up(&live, next.now, |obj_id, mute| {
                        if !mute && obj_id == 42 && !current_muted_by_us {
                            next.unmuted_wrong_generation = true;
                        }
                        if !mute && obj_id == 42 && current_muted_by_us {
                            next.soft_muted = false;
                            if current_gen == 100 {
                                next.muted_by_us_gen1 = false;
                            } else {
                                next.muted_by_us_gen2 = false;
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
                let started = if self.bug == Bug::SoftMuteReleaseTriggersPlayback {
                    curr.streams.iter().any(|s| {
                        !s.mute
                            && !s.temporarily_muted
                            && !prev.streams.iter().any(|old| {
                                old.generation == s.generation
                                    && !old.mute
                                    && !old.temporarily_muted
                            })
                    })
                } else {
                    playback_started(Some(&prev), &curr, accessory(), next.router.source_sink())
                };
                if started {
                    next.false_playback_started = true;
                }
            }
            AudioAction::ForgetServer => {
                next.router.forget_server();
                next.mutes.release_all();
                next.restart_in_flight = None;
                next.start_in_flight = None;
                next.players_paused_for_recovery = false;
            }
            AudioAction::Tick(ms) => {
                next.now = next.now.saturating_add(ms);
            }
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
                    if !s.router.wants_output()
                        && s.restart_in_flight.is_none()
                        && s.start_in_flight.is_none()
                        && !s.router.recovering()
                    {
                        !s.players_paused_for_recovery
                    } else {
                        true
                    }
                },
            ),
        ]
    }
}

#[test]
fn production_audio_recovery_satisfies_all_invariants() {
    let checker =
        AudioRecoveryModel { bug: Bug::None }.checker().threads(num_cpus()).spawn_bfs().join();
    checker.assert_properties();
    eprintln!(
        "audio_recovery: verified {} unique states ({} total)",
        checker.unique_state_count(),
        checker.state_count()
    );
}

#[test]
fn replays_historical_audio_recovery_bugs_and_catches_each_one() {
    for (bug, prop) in [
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
    ] {
        let checker = AudioRecoveryModel { bug }.checker().threads(num_cpus()).spawn_bfs().join();
        let path = checker
            .discovery(prop)
            .unwrap_or_else(|| panic!("expected counterexample for {bug:?} on {prop:?}"));
        eprintln!(
            "audio_recovery negative test {bug:?}: caught in {} steps",
            path.into_actions().len()
        );
    }
}

fn num_cpus() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}
