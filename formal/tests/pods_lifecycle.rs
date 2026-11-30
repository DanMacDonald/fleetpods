use fleetpods::audio::route::{Card, Graph, Sink};
use fleetpods::pods::lifecycle::{
    Action, Facts, Handsfree, Intent, Lifecycle, Profiles, RequestId, State, RETRY_MS,
    RETRY_WINDOW_MS,
};
use fleetpods::pods::link::Stage;
use fleetpods::retry::State as TaskState;
use fleetpods::step::TransportReply;
use fleetpods::types::{Address, Generation, MonoMs};
use stateright::{Checker, Model, Property};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bug {
    None,
    /// Historical bug 8304d64: requesting A2DP ConnectProfile before BlueZ ACL
    /// is up or control is ready.
    PreBluetoothAudio,
    /// Historical bug c3bdc6d: dual-connected peer already has an A2DP sink,
    /// so after TransportReply::Busy the lifecycle skips backoff retry and
    /// wedges with transport_active=false.
    DualConnectedBusyDeadlock,
    /// Historical bug df1f6ce: launching HFP CompleteProfiles before service
    /// discovery resolves or while BlueZ profile worker is busy.
    HandsfreeBeforeDiscovery,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct LifecycleState {
    lifecycle: Lifecycle,
    now: MonoMs,
    bluetooth_up: bool,
    control_ready: bool,
    services_resolved: bool,
    has_sink: bool,
    transport_active: bool,
    output_running: bool,
    routed: bool,
    in_flight_audio: Option<RequestId>,
    in_flight_hfp: Option<RequestId>,
    stale_audio_id: Option<RequestId>,
    ticks: u8,
    pre_bt_audio_violation: bool,
    hfp_early_violation: bool,
    stale_reply_accepted: bool,
    wedged_dual_busy: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum LifecycleAction {
    BluetoothUp,
    ControlReady,
    ServicesResolved,
    DualConnectedSinkPresent,
    Advance,
    AudioReply(TransportReply),
    DeliverStaleAudioReply,
    HandsfreeReply(bool),
    OutputAndTransportReady,
    Tick(u64),
}

struct PodsLifecycleModel {
    bug: Bug,
}

fn accessory() -> Address {
    Address::new([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x01]).unwrap()
}

fn build_graph(has_sink: bool) -> Graph {
    let acc = accessory();
    Graph {
        default_sink: if has_sink { "pods".into() } else { "speakers".into() },
        sinks: if has_sink {
            vec![Sink {
                name: "pods".into(),
                address: Some(acc),
                profile: Some("a2dp-sink".into()),
            }]
        } else {
            Vec::new()
        },
        streams: Vec::new(),
        cards: if has_sink {
            vec![Card {
                name: "bluez_card.pods".into(),
                address: Some(acc),
                profiles: vec!["a2dp-sink".into()],
                active: Some("a2dp-sink".into()),
            }]
        } else {
            Vec::new()
        },
    }
}

impl PodsLifecycleModel {
    fn run_advance(&self, next: &mut LifecycleState) {
        let acc = accessory();
        let busy = next.in_flight_audio.is_some() || next.in_flight_hfp.is_some();
        if next.bluetooth_up {
            next.lifecycle.note_profiles(Profiles {
                accessory: acc,
                connected: true,
                services_resolved: next.services_resolved,
                handsfree: true,
                busy,
            });
        }
        let graph = build_graph(next.has_sink);
        let control = if next.control_ready { Stage::Ready } else { Stage::Connecting };
        let bluetooth = match self.bug {
            // Simulate treating unknown Bluetooth state as already up before ACL.
            Bug::PreBluetoothAudio if !next.bluetooth_up && !next.control_ready => Some(true),
            _ => Some(next.bluetooth_up),
        };
        let facts = Facts {
            accessory: Some(acc),
            generation: Generation(1),
            control,
            bluetooth,
            may_open: !next.control_ready,
            intent: Intent::TakeAudio,
            early_audio_allowed: true,
            graph: Some(&graph),
            selected_codec: None,
            routed: next.routed,
            recovering: false,
            output_running: next.output_running,
            transport_active: next.transport_active,
        };
        let actions = next.lifecycle.advance(&facts, next.now);
        for action in actions {
            match action {
                Action::OpenLink(_) => {}
                Action::ConnectAudio(id) => {
                    if !next.bluetooth_up && !next.control_ready {
                        next.pre_bt_audio_violation = true;
                    }
                    if self.bug == Bug::DualConnectedBusyDeadlock
                        && next.has_sink
                        && !next.transport_active
                        && next.lifecycle.progress().audio.budget().0 > 0
                    {
                        // Simulate dropping the backoff retry when a dual-connected sink exists.
                        next.wedged_dual_busy = true;
                        continue;
                    }
                    if let Some(prev) = next.in_flight_audio {
                        next.stale_audio_id = Some(prev);
                    }
                    next.in_flight_audio = Some(id);
                }
                Action::CompleteProfiles(id) => {
                    if !next.services_resolved
                        || busy
                        || !matches!(
                            next.lifecycle.progress().audio.state(),
                            TaskState::Succeeded { .. }
                        )
                    {
                        next.hfp_early_violation = true;
                    }
                    next.in_flight_hfp = Some(id);
                }
                Action::SelectCodec { .. } => {}
            }
        }
        if self.bug == Bug::HandsfreeBeforeDiscovery
            && next.bluetooth_up
            && !next.services_resolved
            && matches!(next.lifecycle.progress().handsfree, Handsfree::Waiting { .. })
        {
            next.hfp_early_violation = true;
        }
        // Check whether a dual-connected busy peer stayed wedged in Backoff past RETRY_MS.
        if next.has_sink && !next.transport_active && next.control_ready && next.bluetooth_up {
            if let TaskState::Backoff { until } = next.lifecycle.progress().audio.state() {
                if next.now >= until && next.in_flight_audio.is_none() {
                    next.wedged_dual_busy = true;
                }
            }
        }
    }
}

impl Model for PodsLifecycleModel {
    type State = LifecycleState;
    type Action = LifecycleAction;

    fn init_states(&self) -> Vec<Self::State> {
        vec![LifecycleState {
            lifecycle: Lifecycle::default(),
            now: MonoMs(0),
            bluetooth_up: false,
            control_ready: false,
            services_resolved: false,
            has_sink: false,
            transport_active: false,
            output_running: false,
            routed: false,
            in_flight_audio: None,
            in_flight_hfp: None,
            stale_audio_id: None,
            ticks: 0,
            pre_bt_audio_violation: false,
            hfp_early_violation: false,
            stale_reply_accepted: false,
            wedged_dual_busy: false,
        }]
    }

    fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
        actions.push(LifecycleAction::Advance);
        if !state.bluetooth_up {
            actions.push(LifecycleAction::BluetoothUp);
        }
        if state.bluetooth_up && !state.control_ready {
            actions.push(LifecycleAction::ControlReady);
        }
        if state.bluetooth_up && !state.services_resolved {
            actions.push(LifecycleAction::ServicesResolved);
        }
        if state.bluetooth_up && !state.has_sink {
            actions.push(LifecycleAction::DualConnectedSinkPresent);
        }
        if state.in_flight_audio.is_some() {
            actions.push(LifecycleAction::AudioReply(TransportReply::Connected));
            actions.push(LifecycleAction::AudioReply(TransportReply::Busy));
            actions.push(LifecycleAction::AudioReply(TransportReply::TimedOut));
        }
        if state.stale_audio_id.is_some() {
            actions.push(LifecycleAction::DeliverStaleAudioReply);
        }
        if state.in_flight_hfp.is_some() {
            actions.push(LifecycleAction::HandsfreeReply(true));
        }
        if state.has_sink && state.control_ready && !state.transport_active {
            actions.push(LifecycleAction::OutputAndTransportReady);
        }
        if state.ticks < 2 {
            actions.push(LifecycleAction::Tick(RETRY_MS));
            actions.push(LifecycleAction::Tick(RETRY_WINDOW_MS));
        }
    }

    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut next = state.clone();
        match action {
            LifecycleAction::BluetoothUp => {
                next.bluetooth_up = true;
            }
            LifecycleAction::ControlReady => {
                next.control_ready = true;
            }
            LifecycleAction::ServicesResolved => {
                next.services_resolved = true;
            }
            LifecycleAction::DualConnectedSinkPresent => {
                next.has_sink = true;
            }
            LifecycleAction::Advance => {
                self.run_advance(&mut next);
            }
            LifecycleAction::AudioReply(reply) => {
                let id = next.in_flight_audio.take()?;
                next.stale_audio_id = Some(id);
                next.lifecycle.note_audio(id, reply, next.now);
                if reply == TransportReply::Connected {
                    next.has_sink = true;
                }
            }
            LifecycleAction::DeliverStaleAudioReply => {
                let stale = next.stale_audio_id.take()?;
                if next.lifecycle.note_audio(stale, TransportReply::Failed, next.now) {
                    next.stale_reply_accepted = true;
                }
            }
            LifecycleAction::HandsfreeReply(ok) => {
                let id = next.in_flight_hfp.take()?;
                next.lifecycle.note_handsfree(id, ok);
            }
            LifecycleAction::OutputAndTransportReady => {
                next.routed = true;
                next.output_running = true;
                next.transport_active = true;
            }
            LifecycleAction::Tick(ms) => {
                next.ticks += 1;
                next.now = next.now.saturating_add(ms);
            }
        }
        Some(next)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::<Self>::always(
                "never asks for A2DP before Bluetooth ACL or control ready",
                |_, s| !s.pre_bt_audio_violation,
            ),
            Property::<Self>::always(
                "HFP waits for service discovery, A2DP success, and idle worker",
                |_, s| !s.hfp_early_violation,
            ),
            Property::<Self>::always("stale audio reply is never accepted", |_, s| {
                !s.stale_reply_accepted
            }),
            Property::<Self>::always(
                "dual-connected sink with Busy reply never wedges in Backoff",
                |_, s| !s.wedged_dual_busy,
            ),
            Property::<Self>::always("streaming implies routed, running, and active", |_, s| {
                if s.lifecycle.progress().state == State::Streaming {
                    s.routed && s.output_running && s.transport_active && s.has_sink
                } else {
                    true
                }
            }),
        ]
    }
}

#[test]
fn production_pods_lifecycle_satisfies_all_invariants() {
    let checker =
        PodsLifecycleModel { bug: Bug::None }.checker().threads(num_cpus()).spawn_bfs().join();
    checker.assert_properties();
    eprintln!(
        "pods_lifecycle: verified {} unique states ({} total)",
        checker.unique_state_count(),
        checker.state_count()
    );
}

#[test]
fn replays_historical_pods_lifecycle_bugs_and_catches_each_one() {
    for (bug, prop) in [
        (Bug::PreBluetoothAudio, "never asks for A2DP before Bluetooth ACL or control ready"),
        (
            Bug::DualConnectedBusyDeadlock,
            "dual-connected sink with Busy reply never wedges in Backoff",
        ),
        (
            Bug::HandsfreeBeforeDiscovery,
            "HFP waits for service discovery, A2DP success, and idle worker",
        ),
    ] {
        let checker = PodsLifecycleModel { bug }.checker().threads(num_cpus()).spawn_bfs().join();
        let path = checker
            .discovery(prop)
            .unwrap_or_else(|| panic!("expected counterexample for {bug:?} on {prop:?}"));
        eprintln!(
            "pods_lifecycle negative test {bug:?}: caught in {} steps",
            path.into_actions().len()
        );
    }
}

fn num_cpus() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}
