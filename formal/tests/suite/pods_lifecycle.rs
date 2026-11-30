use fleetpods::audio::route::{Card, Graph, Sink};
use fleetpods::pods::lifecycle::{
    Action, Facts, Handsfree, Intent, Lifecycle, Profiles, RequestId, State, RETRY_MS,
    RETRY_WINDOW_MS,
};
use fleetpods::pods::link::Stage;
use fleetpods::retry::State as TaskState;
use fleetpods::step::TransportReply;
use fleetpods::types::{Generation, MonoMs};
use stateright::{Model, Property};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bug {
    None,
    PreBluetoothAudio,
    DualConnectedBusyDeadlock,
    HandsfreeBeforeDiscovery,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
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
enum Act {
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

fn build_graph(has_sink: bool) -> Graph {
    let acc = super::accessory();
    Graph {
        default_sink: if has_sink { "pods" } else { "speakers" }.into(),
        sinks: has_sink
            .then(|| Sink {
                name: "pods".into(),
                address: Some(acc),
                profile: Some("a2dp-sink".into()),
            })
            .into_iter()
            .collect(),
        streams: Vec::new(),
        cards: has_sink
            .then(|| Card {
                name: "bluez_card.pods".into(),
                address: Some(acc),
                profiles: vec!["a2dp-sink".into()],
                active: Some("a2dp-sink".into()),
            })
            .into_iter()
            .collect(),
    }
}

impl Model for PodsLifecycleModel {
    type State = LifecycleState;
    type Action = Act;

    fn init_states(&self) -> Vec<Self::State> {
        vec![LifecycleState::default()]
    }

    fn actions(&self, s: &Self::State, actions: &mut Vec<Self::Action>) {
        actions.push(Act::Advance);
        if !s.bluetooth_up {
            actions.push(Act::BluetoothUp);
        }
        if s.bluetooth_up && !s.control_ready {
            actions.push(Act::ControlReady);
        }
        if s.bluetooth_up && !s.services_resolved {
            actions.push(Act::ServicesResolved);
        }
        if s.bluetooth_up && !s.has_sink {
            actions.push(Act::DualConnectedSinkPresent);
        }
        if s.in_flight_audio.is_some() {
            actions.extend([
                Act::AudioReply(TransportReply::Connected),
                Act::AudioReply(TransportReply::Busy),
                Act::AudioReply(TransportReply::TimedOut),
            ]);
        }
        if s.stale_audio_id.is_some() {
            actions.push(Act::DeliverStaleAudioReply);
        }
        if s.in_flight_hfp.is_some() {
            actions.push(Act::HandsfreeReply(true));
        }
        if s.has_sink && s.control_ready && !s.transport_active {
            actions.push(Act::OutputAndTransportReady);
        }
        if s.ticks < 2 {
            actions.extend([Act::Tick(RETRY_MS), Act::Tick(RETRY_WINDOW_MS)]);
        }
    }

    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut next = state.clone();
        match action {
            Act::BluetoothUp => next.bluetooth_up = true,
            Act::ControlReady => next.control_ready = true,
            Act::ServicesResolved => next.services_resolved = true,
            Act::DualConnectedSinkPresent => next.has_sink = true,
            Act::Advance => {
                let acc = super::accessory();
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
                let facts = Facts {
                    accessory: Some(acc),
                    generation: Generation(1),
                    control: if next.control_ready { Stage::Ready } else { Stage::Connecting },
                    bluetooth: Some(
                        (self.bug == Bug::PreBluetoothAudio
                            && !next.bluetooth_up
                            && !next.control_ready)
                            || next.bluetooth_up,
                    ),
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
                for act in next.lifecycle.advance(&facts, next.now) {
                    match act {
                        Action::ConnectAudio(id) => {
                            next.pre_bt_audio_violation |=
                                !next.bluetooth_up && !next.control_ready;
                            if self.bug == Bug::DualConnectedBusyDeadlock
                                && next.has_sink
                                && !next.transport_active
                                && next.lifecycle.progress().audio.budget().0 > 0
                            {
                                next.wedged_dual_busy = true;
                                continue;
                            }
                            if let Some(prev) = next.in_flight_audio {
                                next.stale_audio_id = Some(prev);
                            }
                            next.in_flight_audio = Some(id);
                        }
                        Action::CompleteProfiles(id) => {
                            next.hfp_early_violation |= !next.services_resolved
                                || busy
                                || !matches!(
                                    next.lifecycle.progress().audio.state(),
                                    TaskState::Succeeded { .. }
                                );
                            next.in_flight_hfp = Some(id);
                        }
                        Action::OpenLink(_) | Action::SelectCodec { .. } => {}
                    }
                }
                next.hfp_early_violation |= self.bug == Bug::HandsfreeBeforeDiscovery
                    && next.bluetooth_up
                    && !next.services_resolved
                    && matches!(next.lifecycle.progress().handsfree, Handsfree::Waiting { .. });
                if next.has_sink
                    && !next.transport_active
                    && next.control_ready
                    && next.bluetooth_up
                {
                    if let TaskState::Backoff { until } = next.lifecycle.progress().audio.state() {
                        next.wedged_dual_busy |=
                            next.now >= until && next.in_flight_audio.is_none();
                    }
                }
            }
            Act::AudioReply(reply) => {
                let id = next.in_flight_audio.take()?;
                next.stale_audio_id = Some(id);
                next.lifecycle.note_audio(id, reply, next.now);
                next.has_sink |= reply == TransportReply::Connected;
            }
            Act::DeliverStaleAudioReply => {
                let stale = next.stale_audio_id.take()?;
                next.stale_reply_accepted |=
                    next.lifecycle.note_audio(stale, TransportReply::Failed, next.now);
            }
            Act::HandsfreeReply(ok) => {
                let id = next.in_flight_hfp.take()?;
                next.lifecycle.note_handsfree(id, ok);
            }
            Act::OutputAndTransportReady => {
                (next.routed, next.output_running, next.transport_active) = (true, true, true)
            }
            Act::Tick(ms) => {
                next.ticks += 1;
                next.now = next.now.saturating_add(ms);
            }
        }
        Some(next)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            prop!("never asks for A2DP before Bluetooth ACL or control ready", |s| {
                !s.pre_bt_audio_violation
            }),
            prop!("HFP waits for service discovery, A2DP success, and idle worker", |s| {
                !s.hfp_early_violation
            }),
            prop!("stale audio reply is never accepted", |s| !s.stale_reply_accepted),
            prop!("dual-connected sink with Busy reply never wedges in Backoff", |s| {
                !s.wedged_dual_busy
            }),
            prop!("streaming implies routed, running, and active", |s| {
                s.lifecycle.progress().state != State::Streaming
                    || (s.routed && s.output_running && s.transport_active && s.has_sink)
            }),
        ]
    }
}

#[test]
fn production_pods_lifecycle_satisfies_all_invariants() {
    super::verify("pods_lifecycle", PodsLifecycleModel { bug: Bug::None });
}

#[test]
fn replays_historical_pods_lifecycle_bugs_and_catches_each_one() {
    super::replay(
        "pods_lifecycle",
        [
            (Bug::PreBluetoothAudio, "never asks for A2DP before Bluetooth ACL or control ready"),
            (
                Bug::DualConnectedBusyDeadlock,
                "dual-connected sink with Busy reply never wedges in Backoff",
            ),
            (
                Bug::HandsfreeBeforeDiscovery,
                "HFP waits for service discovery, A2DP success, and idle worker",
            ),
        ]
        .map(|(b, p)| (b, p, PodsLifecycleModel { bug: b })),
    );
}
