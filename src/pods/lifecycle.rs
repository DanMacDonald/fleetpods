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
    pub codec: &'a Task,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Lifecycle {
    scope: Option<(Address, Generation)>,
    requests: Requests,
    link_requested: Option<Generation>,
    state: State,
    waiting_for: &'static str,
    audio: Task,
    audio_early: bool,
    handsfree: Handsfree,
    codec: Task,
    codec_target: Option<(String, String)>,
    profiles: Option<Profiles>,
}

impl Default for Lifecycle {
    fn default() -> Self {
        Self {
            scope: None,
            requests: Requests::default(),
            link_requested: None,
            state: State::Availability,
            waiting_for: "",
            audio: Task::new(AUDIO_POLICY),
            audio_early: false,
            handsfree: Handsfree::Idle,
            codec: Task::new(CODEC_POLICY),
            codec_target: None,
            profiles: None,
        }
    }
}

impl Lifecycle {
    pub fn progress(&self) -> Progress<'_> {
        Progress {
            state: self.state,
            waiting_for: self.waiting_for,
            audio: &self.audio,
            handsfree: &self.handsfree,
            codec: &self.codec,
        }
    }
    pub fn link_requested(&self, generation: Generation) -> bool {
        self.link_requested == Some(generation)
    }
    pub fn reset_audio(&mut self) {
        self.audio = Task::new(AUDIO_POLICY);
        self.audio_early = false;
        self.handsfree = Handsfree::Idle;
        self.audio_lost();
    }
    pub fn audio_lost(&mut self) {
        self.codec = Task::new(CODEC_POLICY);
        self.codec_target = None;
    }
    pub fn note_profiles(&mut self, profiles: Profiles) {
        self.profiles = Some(profiles);
    }
    pub fn note_audio(&mut self, id: RequestId, reply: TransportReply, now: MonoMs) -> bool {
        self.audio.reply(id, reply == TransportReply::Connected, now)
    }
    pub fn note_handsfree(&mut self, id: RequestId, ok: bool) {
        if matches!(self.handsfree, Handsfree::Connecting { id: cur } if cur == id) {
            self.handsfree = Handsfree::Finished { ok };
        }
    }
    pub fn note_codec(&mut self, id: RequestId, ok: bool, now: MonoMs) -> bool {
        self.codec.reply(id, ok, now)
    }

    pub fn advance(&mut self, f: &Facts<'_>, now: MonoMs) -> Vec<Action> {
        let scope = f.accessory.map(|a| (a, f.generation));
        if self.scope != scope {
            self.reset_audio();
            self.link_requested = None;
            self.state = State::Availability;
            self.scope = scope;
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
            Stage::Idle | Stage::Waiting | Stage::Retrying | Stage::Failed | Stage::Interrupted => {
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
            self.link_requested = Some(f.generation);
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
            matches!(self.audio.state(), TaskState::Backoff { .. }) && !f.transport_active;
        if (!output || self.audio.state() == TaskState::Idle || retry_failed)
            && (!audio_present
                || (!f.transport_active && matches!(self.audio.state(), TaskState::Backoff { .. })))
        {
            if self.audio.state() == TaskState::Exhausted && self.audio_early && ready {
                self.audio.reset();
            }
            if let Some(id) = self.audio.launch(&mut self.requests, f.generation, now) {
                self.audio_early = !ready;
                self.handsfree = Handsfree::Idle;
                actions.push(Action::ConnectAudio(id));
            }
        }
        self.select_codec(f, card, now, &mut actions);
        if !output && !audio_present && !matches!(self.audio.state(), TaskState::Succeeded { .. }) {
            self.waiting_for = "audio_profile";
            return actions;
        }

        self.state = State::CompletingProfiles;
        if matches!(self.handsfree, Handsfree::Idle) {
            if let TaskState::Running { id, .. } | TaskState::Succeeded { id: Some(id) } =
                self.audio.state()
            {
                self.handsfree = Handsfree::Waiting { audio: id };
            }
        }
        if let Handsfree::Waiting { audio } = self.handsfree {
            if matches!(self.audio.state(), TaskState::Succeeded { id: Some(id) } if id == audio) {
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
        self.codec.tick(now);
        let Some(profile) = f.selected_codec else {
            self.audio_lost();
            return;
        };
        if self.codec_target.as_ref().is_some_and(|(_, p)| p != profile) {
            self.audio_lost();
        }
        if f.control != Stage::Ready || f.intent != Intent::TakeAudio || f.recovering {
            return;
        }
        let Some(card) = card else { return };
        let target = (card.name.clone(), profile.to_string());
        if self.codec_target.as_ref() != Some(&target) {
            self.codec_target = Some(target);
            self.codec.reset();
        }
        if card.active.as_deref() == Some(profile) {
            self.codec.observed_success();
            return;
        }
        if !card.profiles.iter().any(|p| p == profile) {
            return;
        }
        if matches!(self.codec.state(), TaskState::Succeeded { .. }) {
            self.codec.reset();
        }
        if let Some(id) = self.codec.launch(&mut self.requests, f.generation, now) {
            actions.push(Action::SelectCodec {
                id,
                card: card.name.clone(),
                profile: profile.into(),
            });
        }
    }
}
