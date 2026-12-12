use crate::audio::route::{Card, Graph};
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
        match self {
            Self::Availability => "availability",
            Self::Linking => "linking",
            Self::PreparingPaths => "preparing_paths",
            Self::CompletingProfiles => "completing_profiles",
            Self::Routing => "routing",
            Self::Streaming => "streaming",
            Self::ControlReady => "control_ready",
            Self::Retrying => "retrying",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Handsfree {
    #[default]
    Idle,
    Waiting {
        audio: RequestId,
    },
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
    pub selected_codec: Option<&'a str>,
    pub routed: bool,
    pub recovering: bool,
    pub output_running: bool,
    pub transport_active: bool,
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
    pub fn link_requested(&self, generation: Generation) -> bool {
        self.scope.is_some_and(|s| s.generation == generation && s.link_requested)
    }
    pub fn reset_audio(&mut self) {
        (self.audio, self.audio_early, self.handsfree) = Default::default();
        self.audio_lost();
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
        let same_scope = match (self.scope, f.accessory) {
            (Some(s), Some(a)) => s.accessory == a && s.generation == f.generation,
            (None, None) => true,
            _ => false,
        };
        if !same_scope {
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
        match f.control {
            Stage::Idle | Stage::Retrying | Stage::Failed | Stage::Interrupted => {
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
            _ => {}
        }
        if f.accessory.is_none() {
            self.state = State::Availability;
            return actions;
        }
        let ready = f.control == Stage::Ready;
        let output = f.graph.is_some_and(|g| g.sinks.iter().any(|s| s.address == f.accessory));
        let card = f
            .graph
            .and_then(|g| g.cards.iter().find(|c| c.address.is_some() && c.address == f.accessory));
        let audio_present =
            card.and_then(|c| c.active.as_deref()).is_some_and(|p| p.contains("a2dp-sink"))
                || f.graph.is_some_and(|g| {
                    g.sinks.iter().any(|s| {
                        s.address == f.accessory
                            && s.profile.as_deref().is_some_and(|p| p.contains("a2dp-sink"))
                    })
                });

        self.state = State::Linking;
        if f.may_open && !self.link_requested(f.generation) {
            if let Some(scope) = self.scope.as_mut() {
                scope.link_requested = true;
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
            self.state = State::Linking;
            self.waiting_for = "link_admission";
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
                self.audio_early = !ready;
                self.handsfree = Handsfree::Idle;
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
        if matches!(self.handsfree, Handsfree::Idle) {
            if let TaskState::Running { id, .. } | TaskState::Succeeded { id: Some(id) } =
                self.audio.0.state()
            {
                self.handsfree = Handsfree::Waiting { audio: id };
            }
        }
        if let Handsfree::Waiting { audio } = self.handsfree {
            if matches!(self.audio.0.state(), TaskState::Succeeded { id: Some(id) } if id == audio)
            {
                if let Some(p) = self.profiles.filter(|p| {
                    Some(p.accessory) == f.accessory
                        && p.connected
                        && p.services_resolved
                        && !p.busy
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
        } else if !f.output_running {
            "output_running"
        } else if !f.transport_active {
            "transport_active"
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
        actions: &mut Vec<Action>,
    ) {
        if let Some(c) = self.codec.as_mut() {
            c.task.tick(now);
        }
        // BlueZ may already have connected the transport while the sound server's
        // card remains off. In that case choose an advertised playback profile;
        // never replace an active profile merely to pick a default codec.
        let fallback = card.filter(|c| c.active.as_deref() == Some("off")).and_then(|c| {
            c.profiles
                .iter()
                .filter(|p| p.starts_with("a2dp-sink"))
                .max_by_key(|p| crate::audio::play::codec_rank(p, ""))
                .map(String::as_str)
        });
        let Some(profile) = f.selected_codec.or(fallback) else {
            self.audio_lost();
            return;
        };
        if self.codec.as_ref().is_some_and(|c| c.profile != profile) {
            self.audio_lost();
        }
        if f.control != Stage::Ready || f.recovering {
            return;
        }
        let Some(card) = card else { return };
        if self.codec.as_ref().is_none_or(|c| c.card != card.name || c.profile != profile) {
            self.codec = Some(CodecSelection {
                card: card.name.clone(),
                profile: profile.to_string(),
                task: Task::new(CODEC_POLICY),
            });
        }
        let task = &mut self.codec.as_mut().unwrap().task;
        if card.active.as_deref() == Some(profile) {
            task.observed_success();
            return;
        }
        if !card.profiles.iter().any(|p| p == profile) {
            return;
        }
        if matches!(task.state(), TaskState::Succeeded { .. }) {
            task.reset();
        }
        if let Some(id) = task.launch(&mut self.requests, f.generation, now) {
            eprintln!("fleetpodsd: selecting audio profile {profile} on {}", card.name);
            actions.push(Action::SelectCodec {
                id,
                card: card.name.clone(),
                profile: profile.into(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::route::{Router, Sink, Work};

    fn graph(active: Option<&str>, profiles: &[&str], output: bool) -> Graph {
        let address = Address::parse("AA:BB:CC:DD:EE:FF").unwrap();
        Graph {
            default_sink: "speakers".into(),
            sinks: if output {
                vec![Sink {
                    name: "pods".into(),
                    address: Some(address),
                    profile: Some("a2dp-sink".into()),
                }]
            } else {
                vec![]
            },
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
            selected_codec: None,
            routed: false,
            recovering: false,
            output_running: false,
            transport_active: false,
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
        let mut lifecycle = Lifecycle::default();
        let off = graph(Some("off"), &["headset-head-unit", "a2dp-sink-aac"], false);
        let actions = lifecycle.advance(&facts(&off), MonoMs(0));
        let (id, profile) = selected_codec(&actions).unwrap();
        assert_eq!(profile, "a2dp-sink-aac");
        let audio = actions
            .iter()
            .find_map(|a| match a {
                Action::ConnectAudio(id) => Some(*id),
                _ => None,
            })
            .unwrap();
        assert!(lifecycle.note_audio(audio, TransportReply::Connected, MonoMs(1)));
        assert!(lifecycle.note_codec(id, true, MonoMs(1)));
        assert!(selected_codec(&lifecycle.advance(&facts(&off), MonoMs(2))).is_none());
        let ready = graph(Some("a2dp-sink-aac"), &["a2dp-sink-aac"], true);
        assert!(selected_codec(&lifecycle.advance(&facts(&ready), MonoMs(3))).is_none());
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

        let g = graph(Some("off"), &["a2dp-sink", "a2dp-sink-aac"], false);
        let mut f = facts(&g);
        f.selected_codec = Some("a2dp-sink-aac");
        assert_eq!(
            selected_codec(&Lifecycle::default().advance(&f, MonoMs(0))).map(|(_, p)| p),
            Some("a2dp-sink-aac")
        );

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
        let mut lifecycle = Lifecycle::default();
        let (id, _) = selected_codec(&lifecycle.advance(&facts(&g), MonoMs(0))).unwrap();
        assert!(lifecycle.note_codec(id, false, MonoMs(0)));
        assert!(selected_codec(&lifecycle.advance(&facts(&g), MonoMs(999))).is_none());
        assert!(selected_codec(&lifecycle.advance(&facts(&g), MonoMs(1000))).is_some());
    }

    #[test]
    fn card_left_off_after_failed_refresh_is_reselected() {
        let mut lifecycle = Lifecycle::default();
        let ready = graph(Some("a2dp-sink-sbc_xq"), &["off", "a2dp-sink-sbc_xq"], true);
        assert!(selected_codec(&lifecycle.advance(&facts(&ready), MonoMs(0))).is_none());
        let off = graph(Some("off"), &["off", "a2dp-sink-sbc_xq"], false);
        assert_eq!(
            selected_codec(&lifecycle.advance(&facts(&off), MonoMs(10))).map(|(_, p)| p),
            Some("a2dp-sink-sbc_xq")
        );
    }
}
