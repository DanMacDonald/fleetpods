use super::{accessory, pods_graph, Props, Spec};
use fleetpods::pods::lifecycle::{
    Action, Facts, Handsfree, Intent, Lifecycle, Profiles, RequestId, State, RETRY_MS,
    RETRY_WINDOW_MS,
};
use fleetpods::pods::link::Stage;
use fleetpods::retry::State as TaskState;
use fleetpods::step::TransportReply;
use fleetpods::types::{Generation, MonoMs};
const P: &[&str] = &[
    "never asks for A2DP before Bluetooth ACL or control ready",
    "HFP waits for service discovery, A2DP success, and idle worker",
    "stale audio reply is never accepted",
    "dual-connected sink with Busy reply never wedges in Backoff",
    "streaming implies routed, running, and active",
];
bugs!(PreBluetoothAudio, DualConnectedBusyDeadlock, HandsfreeBeforeDiscovery);
state!(viol LifecycleState {
    lifecycle: Lifecycle, now: MonoMs, bluetooth_up: bool, control_ready: bool,
    services_resolved: bool, has_sink: bool, transport_active: bool, output_running: bool,
    routed: bool, in_flight_audio: Option<RequestId>, in_flight_hfp: Option<RequestId>,
    stale_audio_id: Option<RequestId>, ticks: u8,
});
acts!(Act {
    BluetoothUp, ControlReady, ServicesResolved, DualConnectedSinkPresent, Advance,
    AudioReply(TransportReply), DeliverStaleAudioReply, HandsfreeReply(bool),
    OutputAndTransportReady, Tick(u64),
});
impl Bug {
    fn advance(self, s: &mut LifecycleState) {
        let (acc, busy) = (accessory(), s.in_flight_audio.is_some() || s.in_flight_hfp.is_some());
        if s.bluetooth_up {
            s.lifecycle.note_profiles(Profiles {
                accessory: acc,
                connected: true,
                services_resolved: s.services_resolved,
                handsfree: true,
                busy,
            });
        }
        let g =
            pods_graph(["pods", "speakers", "a2dp-sink"], [s.has_sink, s.has_sink, false], None);
        let bt = s.bluetooth_up || (self == Bug::PreBluetoothAudio && !s.control_ready);
        let facts = Facts {
            accessory: Some(acc),
            generation: Generation(1),
            control: if s.control_ready { Stage::Ready } else { Stage::Connecting },
            bluetooth: Some(bt),
            may_open: !s.control_ready,
            intent: Intent::TakeAudio,
            early_audio_allowed: true,
            graph: Some(&g),
            routed: s.routed,
            recovering: false,
            output_running: s.output_running,
            transport_active: s.transport_active,
            awaiting_transport: false,
        };
        for act in s.lifecycle.advance(&facts, s.now) {
            match act {
                Action::ConnectAudio(id) => {
                    s.viol |= u8::from(!s.bluetooth_up && !s.control_ready);
                    if self == Bug::DualConnectedBusyDeadlock
                        && s.has_sink
                        && !s.transport_active
                        && s.lifecycle.progress().audio.budget().0 > 0
                    {
                        s.viol |= 8;
                        continue;
                    }
                    s.stale_audio_id = s.in_flight_audio.or(s.stale_audio_id);
                    s.in_flight_audio = Some(id);
                }
                Action::CompleteProfiles(id) => {
                    let a2dp_ok =
                        matches!(s.lifecycle.progress().audio.state(), TaskState::Succeeded { .. });
                    s.viol |= u8::from(!s.services_resolved || busy || !a2dp_ok) << 1;
                    s.in_flight_hfp = Some(id);
                }
                Action::OpenLink(_) | Action::SelectCodec { .. } => {}
            }
        }
        let p = s.lifecycle.progress();
        let a2dp_busy_or_ok =
            matches!(p.audio.state(), TaskState::Running { .. } | TaskState::Succeeded { .. });
        s.viol |= u8::from(
            self == Bug::HandsfreeBeforeDiscovery
                && s.bluetooth_up
                && !s.services_resolved
                && a2dp_busy_or_ok
                && matches!(p.handsfree, Handsfree::Idle),
        ) << 1;
        if s.has_sink && !s.transport_active && s.control_ready && s.bluetooth_up {
            if let TaskState::Backoff { until } = p.audio.state() {
                s.viol |= u8::from(s.now >= until && s.in_flight_audio.is_none()) << 3;
            }
        }
    }
}
impl Spec for Bug {
    type State = LifecycleState;
    type Action = Act;
    const PROPS: &'static [&'static str] = P.split_at(4).0;
    fn actions(self, s: &LifecycleState, out: &mut Vec<Act>) {
        use Act::*;
        use TransportReply::*;
        out.push(Advance);
        push_if!(out,
            !s.bluetooth_up => BluetoothUp,
            s.bluetooth_up && !s.control_ready => ControlReady,
            s.bluetooth_up && !s.services_resolved => ServicesResolved,
            s.bluetooth_up && !s.has_sink => DualConnectedSinkPresent,
            s.in_flight_audio.is_some() => [AudioReply(Connected), AudioReply(Busy), AudioReply(TimedOut)],
            s.stale_audio_id.is_some() => DeliverStaleAudioReply,
            s.in_flight_hfp.is_some() => HandsfreeReply(true),
            s.has_sink && s.control_ready && !s.transport_active => OutputAndTransportReady,
            s.ticks < 2 => [Tick(RETRY_MS), Tick(RETRY_WINDOW_MS)],
        );
    }
    fn step(self, s: &mut LifecycleState, action: Act) -> Option<()> {
        use Act::*;
        match action {
            BluetoothUp => s.bluetooth_up = true,
            ControlReady => s.control_ready = true,
            ServicesResolved => s.services_resolved = true,
            DualConnectedSinkPresent => s.has_sink = true,
            Advance => self.advance(s),
            AudioReply(reply) => {
                let id = s.in_flight_audio.take()?;
                s.stale_audio_id = Some(id);
                s.lifecycle.note_audio(id, reply, s.now);
                s.has_sink |= reply == TransportReply::Connected;
            }
            DeliverStaleAudioReply => {
                let stale = s.stale_audio_id.take()?;
                s.viol |=
                    u8::from(s.lifecycle.note_audio(stale, TransportReply::Failed, s.now)) << 2;
            }
            HandsfreeReply(ok) => {
                let id = s.in_flight_hfp.take()?;
                s.lifecycle.note_handsfree(id, ok);
            }
            OutputAndTransportReady => {
                (s.routed, s.output_running, s.transport_active) = (true, true, true)
            }
            Tick(ms) => (s.ticks, s.now) = (s.ticks + 1, s.now.saturating_add(ms)),
        }
        Some(())
    }
    fn extra_props(self) -> Props<Self> {
        vec![prop!(P[4], |s| {
            s.lifecycle.progress().state != State::Streaming
                || (s.routed && s.output_running && s.transport_active && s.has_sink)
        })]
    }
}
suite_tests!("pods_lifecycle", [
    PreBluetoothAudio => 0, DualConnectedBusyDeadlock => 3, HandsfreeBeforeDiscovery => 1
]);
