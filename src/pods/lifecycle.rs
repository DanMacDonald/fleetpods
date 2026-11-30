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
    request_timeout_ms: None, // BlueZ reports its existing bounded call timeout.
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

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct AudioProfile {
    task: Task,
    early: bool,
}
impl Default for AudioProfile {
    fn default() -> Self {
        Self { task: Task::new(AUDIO_POLICY), early: false }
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
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CodecTarget {
    card: String,
    profile: String,
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Codec {
    target: Option<CodecTarget>,
    task: Task,
}
impl Default for Codec {
    fn default() -> Self {
        Self { target: None, task: Task::new(CODEC_POLICY) }
    }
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
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Lifecycle {
    scope: Option<(Address, Generation)>,
    requests: Requests,
    link_requested: Option<Generation>,
    state: State,
    waiting_for: &'static str,
    audio: AudioProfile,
    handsfree: Handsfree,
    codec: Codec,
    profiles: Option<Profiles>,
}
impl Lifecycle {
    pub fn progress(&self) -> Progress<'_> {
        Progress {
            state: self.state,
            waiting_for: self.waiting_for,
            audio: &self.audio.task,
            handsfree: &self.handsfree,
            codec: &self.codec.task,
        }
    }
    pub fn link_requested(&self, generation: Generation) -> bool {
        self.link_requested == Some(generation)
    }
    /// End this playback claim, including codec work on the same connection.
    /// In-flight platform work may finish; retired IDs cannot change this owner.
    pub fn reset_audio(&mut self) {
        self.audio = AudioProfile::default();
        self.handsfree = Handsfree::Idle;
        self.codec = Codec::default();
    }
    pub fn audio_lost(&mut self) {
        self.codec = Codec::default();
    }
    pub fn note_profiles(&mut self, profiles: Profiles) {
        self.profiles = Some(profiles);
    }
    pub fn note_audio(&mut self, id: RequestId, reply: TransportReply, now: MonoMs) -> bool {
        self.audio.task.reply(id, reply == TransportReply::Connected, now)
    }
    pub fn note_handsfree(&mut self, id: RequestId, ok: bool) {
        if matches!(self.handsfree, Handsfree::Connecting { id: current } if current == id) {
            self.handsfree = Handsfree::Finished { ok };
        }
    }
    pub fn note_codec(&mut self, id: RequestId, ok: bool, now: MonoMs) -> bool {
        self.codec.task.reply(id, ok, now)
    }

    /// Walk the launch/transition gates in order. The first unmet gate is the
    /// current phase; tasks retain in-flight work as later gates are crossed.
    /// Rechecking resources here also handles loss, without a separate repair path.
    pub fn advance(&mut self, f: &Facts<'_>, now: MonoMs) -> Vec<Action> {
        let scope = f.accessory.map(|address| (address, f.generation));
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
        // Cancellation and retry admission are owned by the link subtask.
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
        let audio_present = audio_present(f);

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
        // An existing sink may still be hands-free: start A2DP when needed.
        // Once acquisition has started, an output satisfies its join even if
        // the method reply failed or has not arrived yet.
        // A failed ask is still retried on its backoff while the transport
        // stays inactive, even when a dual-connected sink already exists:
        // that output satisfies the join, but only a successful profile ask
        // starts the transport.
        let retry_failed =
            matches!(self.audio.task.state(), TaskState::Backoff { .. }) && !f.transport_active;
        if !output || self.audio.task.state() == TaskState::Idle || retry_failed {
            self.open_audio(f, now, audio_present, &mut actions);
        }
        // Codec work starts here and continues once per step in later phases.
        self.select_codec(f, now, &mut actions);
        if !output
            && !audio_present
            && !matches!(self.audio.task.state(), TaskState::Succeeded { .. })
        {
            self.waiting_for = "audio_profile";
            return actions;
        }

        self.state = State::CompletingProfiles;
        if matches!(self.handsfree, Handsfree::Idle) {
            if let TaskState::Running { id, .. } | TaskState::Succeeded { id: Some(id) } =
                self.audio.task.state()
            {
                self.handsfree = Handsfree::Waiting { audio: id };
            }
        }
        // HFP joins discovery and A2DP success, but never holds up routing.
        self.finish_profiles(f, &mut actions);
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

    fn open_audio(&mut self, f: &Facts<'_>, now: MonoMs, present: bool, actions: &mut Vec<Action>) {
        // A present A2DP profile needs no ask, unless a previous ask failed
        // and the transport never started (a busy dual-connected peer): the
        // backoff retry is then the only way to start it.
        if present
            && (f.transport_active || !matches!(self.audio.task.state(), TaskState::Backoff { .. }))
        {
            return;
        }
        if self.audio.task.state() == TaskState::Exhausted
            && self.audio.early
            && f.control == Stage::Ready
        {
            self.audio.task.reset();
        }
        if let Some(id) = self.audio.task.launch(&mut self.requests, f.generation, now) {
            self.audio.early = f.control != Stage::Ready;
            self.handsfree = Handsfree::Idle;
            actions.push(Action::ConnectAudio(id));
        }
    }
    fn finish_profiles(&mut self, f: &Facts<'_>, actions: &mut Vec<Action>) {
        let Handsfree::Waiting { audio } = self.handsfree else { return };
        if !matches!(self.audio.task.state(), TaskState::Succeeded { id: Some(id) } if id == audio)
        {
            return;
        }
        let Some(p) = self.profiles.filter(|p| {
            Some(p.accessory) == f.accessory && p.connected && p.services_resolved && !p.busy
        }) else {
            return;
        };
        if p.handsfree {
            self.handsfree = Handsfree::Connecting { id: audio };
            actions.push(Action::CompleteProfiles(audio));
        } else {
            self.handsfree = Handsfree::Unsupported;
        }
    }
    fn select_codec(&mut self, f: &Facts<'_>, now: MonoMs, actions: &mut Vec<Action>) {
        // A deadline retires the attempt even while recovery or a missing card
        // prevents launching another one. Neither consumes additional attempts.
        self.codec.task.tick(now);
        let Some(profile) = f.selected_codec else {
            self.codec = Codec::default();
            return;
        };
        if self.codec.target.as_ref().is_some_and(|target| target.profile != profile) {
            self.codec = Codec::default();
        }
        if f.control != Stage::Ready || f.intent != Intent::TakeAudio || f.recovering {
            return;
        }
        let Some(card) = card(f) else { return };
        let target = CodecTarget { card: card.name.clone(), profile: profile.into() };
        if self.codec.target.as_ref() != Some(&target) {
            self.codec.target = Some(target);
            self.codec.task.reset();
        }
        if card.active.as_deref() == Some(profile) {
            self.codec.task.observed_success();
            return;
        }
        if !card.profiles.iter().any(|p| p == profile) {
            return;
        }
        // A completed selection changed externally: this is a new operation.
        // Temporary graph gaps alone never replenish a failed target's budget.
        if matches!(self.codec.task.state(), TaskState::Succeeded { .. }) {
            self.codec.task.reset();
        }
        if let Some(id) = self.codec.task.launch(&mut self.requests, f.generation, now) {
            actions.push(Action::SelectCodec {
                id,
                card: card.name.clone(),
                profile: profile.into(),
            });
        }
    }
}
fn card<'a>(f: &Facts<'a>) -> Option<&'a Card> {
    f.graph?.cards.iter().find(|c| c.address.is_some() && c.address == f.accessory)
}
fn audio_present(f: &Facts<'_>) -> bool {
    card(f).and_then(|c| c.active.as_deref()).is_some_and(|p| p.contains("a2dp-sink"))
        || f.graph.is_some_and(|g| {
            g.sinks.iter().any(|s| {
                s.address == f.accessory
                    && s.profile.as_deref().is_some_and(|p| p.contains("a2dp-sink"))
            })
        })
}
