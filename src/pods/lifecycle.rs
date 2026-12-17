use crate::audio::route::{Card, Graph, Health};
use crate::pods::link::Stage;
pub use crate::retry::RequestId;
use crate::retry::{Delay, Limit, Policy, Requests, State as TaskState, Task};
use crate::step::TransportReply;
use crate::types::{Address, Generation, MonoMs};
pub const RETRY_MS: u64 = 2_000;
pub const RETRY_WINDOW_MS: u64 = 30_000;
const AUDIO_POLICY: Policy = Policy {
    delay: Delay::Fixed(RETRY_MS),
    limit: Limit::FailureWindow(RETRY_WINDOW_MS),
    request_timeout_ms: None,
    confirmation_timeout_ms: None,
};
const CODEC_POLICY: Policy = Policy {
    delay: Delay::Fixed(1_000),
    limit: Limit::Attempts(3),
    request_timeout_ms: Some(5_000),
    confirmation_timeout_ms: Some(5_000),
};
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum State {
    #[default]
    Availability,
    Linking,
    PreparingPaths,
    CompletingProfiles,
    Routing,
    Streaming,
    ControlReady,
    Retrying,
    Failed,
    Interrupted,
}
impl State {
    pub fn wire(self) -> &'static str {
        const W: [&str; 10] = [
            "availability",
            "linking",
            "preparing_paths",
            "completing_profiles",
            "routing",
            "streaming",
            "control_ready",
            "retrying",
            "failed",
            "interrupted",
        ];
        W[self as usize]
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Handsfree {
    #[default]
    Idle,
    Connecting {
        id: RequestId,
    },
    Finished {
        ok: bool,
    },
    Unsupported,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Profiles {
    pub accessory: Address,
    pub connected: bool,
    pub services_resolved: bool,
    pub handsfree: bool,
    pub busy: bool,
}
pub struct Facts<'a> {
    pub accessory: Option<Address>,
    pub generation: Generation,
    pub control: Stage,
    pub bluetooth: Option<bool>,
    pub may_open: bool,
    pub intent: Intent,
    pub early_audio_allowed: bool,
    pub graph: Option<&'a Graph>,
    pub routed: bool,
    pub recovering: bool,
    pub output_running: bool,
    pub transport_active: bool,
    pub awaiting_transport: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Intent {
    JoinInBackground,
    TakeAudio,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    OpenLink(Generation),
    ConnectAudio(RequestId),
    CompleteProfiles(RequestId),
    SelectCodec { id: RequestId, card: String, profile: String },
}
pub struct Progress<'a> {
    pub state: State,
    pub waiting_for: &'static str,
    pub audio: &'a Task,
    pub handsfree: &'a Handsfree,
    pub codec: Option<&'a Task>,
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct AudioTask(Task);
impl Default for AudioTask {
    fn default() -> Self {
        Self(Task::new(AUDIO_POLICY))
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Scope {
    accessory: Address,
    generation: Generation,
    link_requested: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CodecSelection {
    card: String,
    profile: String,
    task: Task,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Lifecycle {
    scope: Option<Scope>,
    requests: Requests,
    state: State,
    waiting_for: &'static str,
    audio: AudioTask,
    audio_early: bool,
    handsfree: Handsfree,
    codec: Option<CodecSelection>,
    profiles: Option<Profiles>,
}
impl Lifecycle {
    pub fn progress(&self) -> Progress<'_> {
        Progress {
            state: self.state,
            waiting_for: self.waiting_for,
            audio: &self.audio.0,
            handsfree: &self.handsfree,
            codec: self.codec.as_ref().map(|c| &c.task),
        }
    }
    pub fn link_requested(&self, gen: Generation) -> bool {
        self.scope.is_some_and(|s| s.generation == gen && s.link_requested)
    }
    pub fn reset_audio(&mut self) {
        (self.audio, self.audio_early, self.handsfree, self.codec) = Default::default();
    }
    pub fn audio_lost(&mut self) {
        self.codec = None;
    }
    pub fn note_profiles(&mut self, profiles: Profiles) {
        self.profiles = Some(profiles);
    }
    pub fn note_audio(&mut self, id: RequestId, reply: TransportReply, now: MonoMs) -> bool {
        self.audio.0.reply(id, reply == TransportReply::Connected, now)
    }
    pub fn note_codec(&mut self, id: RequestId, ok: bool, now: MonoMs) -> bool {
        self.codec.as_mut().is_some_and(|c| c.task.reply(id, ok, now))
    }
    pub fn note_handsfree(&mut self, id: RequestId, ok: bool) {
        if matches!(self.handsfree, Handsfree::Connecting { id: cur } if cur == id) {
            self.handsfree = Handsfree::Finished { ok };
        }
    }
    pub fn advance(&mut self, f: &Facts<'_>, now: MonoMs) -> Vec<Action> {
        if self.scope.map(|s| (s.accessory, s.generation)) != f.accessory.map(|a| (a, f.generation))
        {
            self.reset_audio();
            self.state = State::Availability;
            self.scope = f.accessory.map(|accessory| Scope {
                accessory,
                generation: f.generation,
                link_requested: false,
            });
        }
        let mut actions = Vec::new();
        self.waiting_for = "";
        if f.bluetooth == Some(false) {
            self.profiles = None;
        }
        if f.intent != Intent::TakeAudio {
            self.reset_audio();
        }
        if matches!(f.control, Stage::Idle | Stage::Retrying | Stage::Failed | Stage::Interrupted) {
            self.reset_audio();
            self.state = match f.control {
                Stage::Retrying => State::Retrying,
                Stage::Failed => State::Failed,
                Stage::Interrupted => State::Interrupted,
                _ => State::Availability,
            };
            self.waiting_for = "link_admission";
            return actions;
        }
        let Some(accessory) = f.accessory else {
            self.state = State::Availability;
            return actions;
        };
        let (ready, output, card) = (
            f.control == Stage::Ready,
            f.graph.is_some_and(|g| g.has_accessory_sink(accessory)),
            f.graph.and_then(|g| g.card_for(accessory)),
        );
        let audio_present =
            card.and_then(|c| c.active.as_deref()).is_some_and(|p| p.contains("a2dp-sink"))
                || f.graph.is_some_and(|g| Health::output(&g.sinks, accessory).is_some());
        self.state = State::Linking;
        if f.may_open && !self.link_requested(f.generation) {
            if let Some(s) = self.scope.as_mut() {
                s.link_requested = true;
            }
            actions.push(Action::OpenLink(f.generation));
        }
        if !ready && !self.link_requested(f.generation) {
            self.waiting_for = "link_admission";
            return actions;
        }
        if f.bluetooth != Some(true) && !ready {
            self.waiting_for = "bluetooth";
            return actions;
        }
        self.state = State::PreparingPaths;
        if f.intent != Intent::TakeAudio {
            if ready {
                self.state = State::ControlReady;
            } else {
                self.waiting_for = "control_ready";
            }
            return actions;
        }
        if !ready && !f.early_audio_allowed {
            (self.state, self.waiting_for) = (State::Linking, "link_admission");
            return actions;
        }
        let retry_failed =
            matches!(self.audio.0.state(), TaskState::Backoff { .. }) && !f.transport_active;
        if retry_failed || (!audio_present && (!output || self.audio.0.state() == TaskState::Idle))
        {
            if self.audio.0.state() == TaskState::Exhausted && self.audio_early && ready {
                self.audio.0.reset();
            }
            if let Some(id) = self.audio.0.launch(&mut self.requests, f.generation, now) {
                (self.audio_early, self.handsfree) = (!ready, Handsfree::Idle);
                actions.push(Action::ConnectAudio(id));
            }
        }
        self.select_codec(f, card, now, &mut actions);
        if !output && !audio_present && !matches!(self.audio.0.state(), TaskState::Succeeded { .. })
        {
            self.waiting_for = "audio_profile";
            return actions;
        }
        self.state = State::CompletingProfiles;
        if self.handsfree == Handsfree::Idle {
            if let TaskState::Succeeded { id: Some(audio) } = self.audio.0.state() {
                if let Some(p) = self.profiles.filter(|p| {
                    p.accessory == accessory && p.connected && p.services_resolved && !p.busy
                }) {
                    if p.handsfree {
                        self.handsfree = Handsfree::Connecting { id: audio };
                        actions.push(Action::CompleteProfiles(audio));
                    } else {
                        self.handsfree = Handsfree::Unsupported;
                    }
                }
            }
        }
        if !output {
            self.waiting_for = "output";
            return actions;
        }
        self.state = State::Routing;
        self.waiting_for = if !f.routed || f.recovering {
            "stream_route"
        } else if !f.transport_active && f.awaiting_transport {
            "transport_active"
        } else if !f.output_running || !f.transport_active {
            "output_running"
        } else {
            self.state = State::Streaming;
            ""
        };
        actions
    }
    fn select_codec(
        &mut self,
        f: &Facts<'_>,
        card: Option<&Card>,
        now: MonoMs,
        acts: &mut Vec<Action>,
    ) {
        if let Some(c) = self.codec.as_mut() {
            c.task.tick(now);
        }
        let Some(card) = card else {
            self.audio_lost();
            return;
        };
        let active = card.active.as_deref();
        let target = match self.codec.as_ref() {
            Some(cur) if cur.card == card.name => (active == Some(cur.profile.as_str())
                || active == Some("off"))
            .then(|| cur.profile.clone()),
            _ if active == Some("off") => card
                .profiles
                .iter()
                .filter(|p| p.starts_with("a2dp-sink"))
                .max_by_key(|p| crate::audio::play::codec_rank(p, ""))
                .cloned(),
            _ => None,
        };
        let Some(profile) = target else {
            self.audio_lost();
            return;
        };
        if self.codec.as_ref().is_some_and(|c| c.profile != profile) {
            self.audio_lost();
        }
        ret!(f.control != Stage::Ready || f.recovering);
        if self.codec.as_ref().is_none_or(|c| c.card != card.name || c.profile != profile) {
            self.codec = Some(CodecSelection {
                card: card.name.clone(),
                profile: profile.clone(),
                task: Task::new(CODEC_POLICY),
            });
        }
        let task = &mut self.codec.as_mut().unwrap().task;
        if active == Some(profile.as_str()) {
            task.observed_success();
            return;
        }
        ret!(!card.profiles.iter().any(|p| p == &profile));
        if matches!(task.state(), TaskState::Succeeded { .. }) {
            task.reset();
        }
        if let Some(id) = task.launch(&mut self.requests, f.generation, now) {
            eprintln!("fleetpodsd: selecting audio profile {profile} on {}", card.name);
            acts.push(Action::SelectCodec { id, card: card.name.clone(), profile });
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::route::{Output, Router, Work};
    fn graph(active: Option<&str>, profiles: &[&str], output: bool) -> Graph {
        let address = Address::parse("AA:BB:CC:DD:EE:FF").unwrap();
        Graph {
            default_sink: "speakers".into(),
            sinks: output
                .then(|| Output::simple("pods", Some(address), Some("a2dp-sink".into())))
                .into_iter()
                .collect(),
            streams: vec![],
            cards: vec![Card {
                name: "card".into(),
                address: Some(address),
                profiles: profiles.iter().map(|p| p.to_string()).collect(),
                active: active.map(str::to_string),
            }],
        }
    }
    fn facts(graph: &Graph) -> Facts<'_> {
        Facts {
            accessory: graph.cards[0].address,
            generation: Generation(1),
            control: Stage::Ready,
            bluetooth: Some(true),
            may_open: false,
            intent: Intent::TakeAudio,
            early_audio_allowed: false,
            graph: Some(graph),
            routed: false,
            recovering: false,
            output_running: false,
            transport_active: false,
            awaiting_transport: false,
        }
    }
    fn selected_codec(actions: &[Action]) -> Option<(RequestId, &str)> {
        actions.iter().find_map(|a| match a {
            Action::SelectCodec { id, profile, .. } => Some((*id, profile.as_str())),
            _ => None,
        })
    }
    #[test]
    fn off_card_selects_available_profile_then_routes_when_sink_appears() {
        let mut lc = Lifecycle::default();
        let off = graph(Some("off"), &["headset-head-unit", "a2dp-sink-aac"], false);
        let actions = lc.advance(&facts(&off), MonoMs(0));
        let (id, profile) = selected_codec(&actions).unwrap();
        assert_eq!(profile, "a2dp-sink-aac");
        let audio = actions
            .iter()
            .find_map(|a| if let Action::ConnectAudio(id) = a { Some(*id) } else { None })
            .unwrap();
        assert!(lc.note_audio(audio, TransportReply::Connected, MonoMs(1)));
        assert!(lc.note_codec(id, true, MonoMs(1)));
        assert!(selected_codec(&lc.advance(&facts(&off), MonoMs(2))).is_none());
        let ready = graph(Some("a2dp-sink-aac"), &["a2dp-sink-aac"], true);
        assert!(selected_codec(&lc.advance(&facts(&ready), MonoMs(3))).is_none());
        assert!(matches!(lc.progress().codec.map(Task::state), Some(TaskState::Succeeded { .. })));
        let mut router = Router::default();
        router.claim();
        router.on_graph(ready.cards[0].address, &ready, false, MonoMs(3));
        assert!(router.take_work(MonoMs(3), false).contains(&Work::SetDefault("pods".into())));
    }
    #[test]
    fn fallback_only_for_off_picks_best_a2dp_and_respects_requested_codec() {
        for active in [Some("a2dp-sink-aac"), Some("headset-head-unit"), None] {
            let g = graph(active, &["a2dp-sink", "a2dp-sink-aac"], true);
            assert!(selected_codec(&Lifecycle::default().advance(&facts(&g), MonoMs(0))).is_none());
        }
        let g = graph(Some("off"), &["headset-head-unit"], false);
        assert!(selected_codec(&Lifecycle::default().advance(&facts(&g), MonoMs(0))).is_none());
        let best =
            graph(Some("off"), &["off", "a2dp-sink-sbc", "a2dp-sink-sbc_xq", "a2dp-sink"], false);
        assert_eq!(
            selected_codec(&Lifecycle::default().advance(&facts(&best), MonoMs(0))).map(|(_, p)| p),
            Some("a2dp-sink")
        );
    }
    #[test]
    fn failed_profile_selection_retries_with_backoff() {
        let g = graph(Some("off"), &["a2dp-sink"], false);
        let mut lc = Lifecycle::default();
        let (id, _) = selected_codec(&lc.advance(&facts(&g), MonoMs(0))).unwrap();
        assert!(lc.note_codec(id, false, MonoMs(0)));
        assert!(selected_codec(&lc.advance(&facts(&g), MonoMs(999))).is_none());
        assert!(selected_codec(&lc.advance(&facts(&g), MonoMs(1000))).is_some());
    }
    #[test]
    fn card_left_off_after_failed_refresh_is_reselected() {
        let mut lc = Lifecycle::default();
        let ready = graph(Some("a2dp-sink-sbc_xq"), &["off", "a2dp-sink-sbc_xq"], true);
        assert!(selected_codec(&lc.advance(&facts(&ready), MonoMs(0))).is_none());
        let off = graph(Some("off"), &["off", "a2dp-sink-sbc_xq"], false);
        assert_eq!(
            selected_codec(&lc.advance(&facts(&off), MonoMs(10))).map(|(_, p)| p),
            Some("a2dp-sink-sbc_xq")
        );
    }
}
