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
struct PodsLifecycleModel(Bug);
impl Model for PodsLifecycleModel {
    type State = LifecycleState;
    type Action = Act;
    fn init_states(&self) -> Vec<Self::State> {
        vec![LifecycleState::default()]
    }
    fn actions(&self, s: &Self::State, out: &mut Vec<Self::Action>) {
        out.push(Act::Advance);
        if !s.bluetooth_up {
            out.push(Act::BluetoothUp);
        } else {
            if !s.control_ready {
                out.push(Act::ControlReady);
            }
            if !s.services_resolved {
                out.push(Act::ServicesResolved);
            }
            if !s.has_sink {
                out.push(Act::DualConnectedSinkPresent);
            }
        }
        if s.in_flight_audio.is_some() {
            out.extend([
                Act::AudioReply(TransportReply::Connected),
                Act::AudioReply(TransportReply::Busy),
                Act::AudioReply(TransportReply::TimedOut),
            ]);
        }
        if s.stale_audio_id.is_some() {
            out.push(Act::DeliverStaleAudioReply);
        }
        if s.in_flight_hfp.is_some() {
            out.push(Act::HandsfreeReply(true));
        }
        if s.has_sink && s.control_ready && !s.transport_active {
            out.push(Act::OutputAndTransportReady);
        }
        if s.ticks < 2 {
            out.extend([Act::Tick(RETRY_MS), Act::Tick(RETRY_WINDOW_MS)]);
        }
    }
    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut s = state.clone();
        match action {
            Act::BluetoothUp => s.bluetooth_up = true,
            Act::ControlReady => s.control_ready = true,
            Act::ServicesResolved => s.services_resolved = true,
            Act::DualConnectedSinkPresent => s.has_sink = true,
            Act::Advance => {
                let acc = super::accessory();
                let busy = s.in_flight_audio.is_some() || s.in_flight_hfp.is_some();
                if s.bluetooth_up {
                    s.lifecycle.note_profiles(Profiles {
                        accessory: acc,
                        connected: true,
                        services_resolved: s.services_resolved,
                        handsfree: true,
                        busy,
                    });
                }
                let graph = super::pods_graph(
                    "pods",
                    "speakers",
                    "a2dp-sink",
                    s.has_sink,
                    s.has_sink,
                    false,
                    None,
                );
                let facts = Facts {
                    accessory: Some(acc),
                    generation: Generation(1),
                    control: if s.control_ready { Stage::Ready } else { Stage::Connecting },
                    bluetooth: Some(
                        (self.0 == Bug::PreBluetoothAudio && !s.bluetooth_up && !s.control_ready)
                            || s.bluetooth_up,
                    ),
                    may_open: !s.control_ready,
                    intent: Intent::TakeAudio,
                    early_audio_allowed: true,
                    graph: Some(&graph),
                    routed: s.routed,
                    recovering: false,
                    output_running: s.output_running,
                    transport_active: s.transport_active,
                    awaiting_transport: false,
                };
                for act in s.lifecycle.advance(&facts, s.now) {
                    match act {
                        Action::ConnectAudio(id) => {
                            s.pre_bt_audio_violation |= !s.bluetooth_up && !s.control_ready;
                            if self.0 == Bug::DualConnectedBusyDeadlock
                                && s.has_sink
                                && !s.transport_active
                                && s.lifecycle.progress().audio.budget().0 > 0
                            {
                                s.wedged_dual_busy = true;
                                continue;
                            }
                            if let Some(prev) = s.in_flight_audio {
                                s.stale_audio_id = Some(prev);
                            }
                            s.in_flight_audio = Some(id);
                        }
                        Action::CompleteProfiles(id) => {
                            s.hfp_early_violation |= !s.services_resolved
                                || busy
                                || !matches!(
                                    s.lifecycle.progress().audio.state(),
                                    TaskState::Succeeded { .. }
                                );
                            s.in_flight_hfp = Some(id);
                        }
                        Action::OpenLink(_) | Action::SelectCodec { .. } => {}
                    }
                }
                let p = s.lifecycle.progress();
                s.hfp_early_violation |= self.0 == Bug::HandsfreeBeforeDiscovery
                    && s.bluetooth_up
                    && !s.services_resolved
                    && matches!(
                        p.audio.state(),
                        TaskState::Running { .. } | TaskState::Succeeded { .. }
                    )
                    && matches!(p.handsfree, Handsfree::Idle);
                if s.has_sink && !s.transport_active && s.control_ready && s.bluetooth_up {
                    if let TaskState::Backoff { until } = p.audio.state() {
                        s.wedged_dual_busy |= s.now >= until && s.in_flight_audio.is_none();
                    }
                }
            }
            Act::AudioReply(reply) => {
                let id = s.in_flight_audio.take()?;
                s.stale_audio_id = Some(id);
                s.lifecycle.note_audio(id, reply, s.now);
                s.has_sink |= reply == TransportReply::Connected;
            }
            Act::DeliverStaleAudioReply => {
                let stale = s.stale_audio_id.take()?;
                s.stale_reply_accepted |=
                    s.lifecycle.note_audio(stale, TransportReply::Failed, s.now);
            }
            Act::HandsfreeReply(ok) => {
                let id = s.in_flight_hfp.take()?;
                s.lifecycle.note_handsfree(id, ok);
            }
            Act::OutputAndTransportReady => {
                (s.routed, s.output_running, s.transport_active) = (true, true, true)
            }
            Act::Tick(ms) => {
                s.ticks += 1;
                s.now = s.now.saturating_add(ms);
            }
        }
        Some(s)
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
suite_tests!(
    "pods_lifecycle",
    PodsLifecycleModel,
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
);
