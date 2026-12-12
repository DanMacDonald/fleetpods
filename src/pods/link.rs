use crate::retry::{Delay, Failure, Limit, Policy, Requests, State as TaskState, Task};
use crate::types::{Address, Generation, MonoMs};

use super::setup::{FollowUp, Observation, Setup};
pub use super::setup::{HANDSHAKE_WAIT_MS, NOTIFY_WAIT_MS, SETUP_BUDGET_MS};

pub const RETRY_LIMIT: u8 = 5;
pub const RESUME_GRACE_MS: u64 = 2_000;
pub const CASE_WAKE_GRACE_MS: u64 = 2_000;
const BACKOFF_MS: [u64; 5] = [1_000, 2_000, 4_000, 8_000, 16_000];
const BUSY_WAIT_MS: u64 = 5_000;
pub(crate) const BACKGROUND_REOPEN_DELAY_MS: u64 = 3_000;
const BACKGROUND_REOPEN_LIMIT: u8 = 3;
const PAUSE_WAIT_MS: u64 = 3_000;
const PEER_LEAVE_MS: u64 = 5_000;
const DROP_WAIT_MS: u64 = 5_000;
const PEER_STAYED: &str =
    "Omarchy peer did not disconnect; update that peer or disconnect it manually";

fn opening_task(limit: u8) -> Task {
    Task::new(Policy {
        delay: Delay::Staged(&BACKOFF_MS),
        limit: Limit::Attempts(u32::from(limit)),
        request_timeout_ms: None,
        confirmation_timeout_ms: None,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Idle,
    Connecting,
    Handshake,
    Features,
    Notifications,
    Ready,
    Retrying,
    Failed,
    Interrupted,
}

impl Stage {
    pub fn wire(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Connecting => "connecting",
            Self::Handshake => "handshake",
            Self::Features => "features",
            Self::Notifications => "notifications",
            Self::Ready => "ready",
            Self::Retrying => "retrying",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
        }
    }
    pub fn is_opening(self) -> bool {
        matches!(self, Self::Connecting | Self::Handshake | Self::Features | Self::Notifications)
    }
    pub fn is_attempting(self) -> bool {
        self.is_opening() || self == Self::Retrying
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FailReason {
    Busy,
    Transport,
    Setup,
}

impl FailReason {
    pub fn label(self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::Transport => "transport",
            Self::Setup => "setup",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Claim {
    Started(Generation),
    AlreadyUnderway,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Advance {
    None,
    SendRequests,
    DropLink,
    /// The link is down and the Apple device can take the AirPods; this computer does not rejoin.
    Done,
    Fail(&'static str),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
enum Reconnect {
    #[default]
    Idle,
    Pausing(MonoMs),
    Awaiting(MonoMs),
    Dropping(MonoMs),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InterruptReason {
    Disconnect,
    Suspend,
    Bluez,
    Adapter,
    LinkLost,
    Switch,
}

impl InterruptReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disconnect => "disconnect",
            Self::Suspend => "suspend",
            Self::Bluez => "bluez",
            Self::Adapter => "adapter",
            Self::LinkLost => "link_lost",
            Self::Switch => "switch",
        }
    }
    pub const fn is_service_outage(self) -> bool {
        matches!(self, Self::Suspend | Self::Bluez | Self::Adapter)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum InterruptResume {
    None,
    Armed,
    Scheduled(MonoMs),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
enum Live {
    #[default]
    Idle,
    Setup {
        failure: Option<FailReason>,
        open_at: MonoMs,
        reopen_at: Option<MonoMs>,
    },
    Ready,
    Releasing,
    Interrupted {
        reason: InterruptReason,
        resume: InterruptResume,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct LinkTask(Task);
impl Default for LinkTask {
    fn default() -> Self {
        Self(opening_task(RETRY_LIMIT))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Connection {
    pub generation: Generation,
    pub bluez: Option<bool>,
    pub socket: Option<bool>,
    live: Live,
    setup: Setup,
    task: LinkTask,
    requests: Requests,
    reconnect: Reconnect,
    pub peer_reconnect_error: &'static str,
}

impl Connection {
    pub fn apple_reconnect(&self) -> bool {
        self.reconnect != Reconnect::Idle
    }
    pub fn cancel_apple_reconnect(&mut self) {
        if !self.apple_reconnect() {
            return;
        }
        self.reconnect = Reconnect::Idle;
        if matches!(self.live, Live::Releasing) {
            self.live = Live::Idle;
        }
    }
    pub fn stage(&self) -> Stage {
        match self.live {
            Live::Idle => Stage::Idle,
            Live::Setup { .. } => match self.task.0.state() {
                TaskState::Running { .. } => self.setup.stage(),
                TaskState::Backoff { .. } | TaskState::Deferred { .. } => Stage::Retrying,
                TaskState::Exhausted => Stage::Failed,
                _ => unreachable!("setup must have a live or exhausted attempt"),
            },
            Live::Ready => Stage::Ready,
            Live::Releasing => Stage::Connecting,
            Live::Interrupted { .. } => Stage::Interrupted,
        }
    }
    pub fn failed_stage(&self) -> &'static str {
        match self.live {
            Live::Setup { failure: Some(_), .. } => self.setup.stage().wire(),
            _ => "idle",
        }
    }
    pub fn interrupt_reason(&self) -> Option<InterruptReason> {
        match self.live {
            Live::Interrupted { reason, .. } => Some(reason),
            _ => None,
        }
    }
    pub fn reason(&self) -> &'static str {
        match self.live {
            Live::Setup { failure: Some(r), .. } => r.label(),
            Live::Interrupted { reason, .. } => reason.as_str(),
            _ => "",
        }
    }
    pub fn retry(&self) -> (u8, u8) {
        let (attempts, Limit::Attempts(limit)) = self.task.0.budget() else {
            unreachable!("link attempts always have a count budget");
        };
        let s = self.stage();
        (if s.is_attempting() { attempts as u8 } else { 0 }, limit as u8)
    }
    pub fn recovering(&self) -> bool {
        let s = self.stage();
        matches!(s, Stage::Retrying | Stage::Interrupted) || (s.is_opening() && self.retry().0 > 1)
    }
    pub fn deadline(&self) -> Option<MonoMs> {
        if let Live::Setup { .. } = self.live {
            match self.task.0.state() {
                TaskState::Running { .. } => self.setup.deadline(),
                TaskState::Backoff { until } | TaskState::Deferred { until } => Some(until),
                _ => None,
            }
        } else {
            None
        }
    }
    pub fn prepare(&mut self) {
        let s = self.stage();
        if !s.is_attempting() && !matches!(s, Stage::Ready | Stage::Idle) {
            self.task.0.reset();
            self.live = Live::Idle;
        }
    }
    pub fn may_open(&self, now: MonoMs) -> bool {
        matches!(self.live, Live::Setup { open_at, .. } if now >= open_at)
            && matches!(self.task.0.state(), TaskState::Running { .. })
    }
    pub fn claim(&mut self, now: MonoMs) -> Claim {
        self.claim_with_budget(now, now, RETRY_LIMIT)
    }
    pub(crate) fn reopen_background(&mut self, now: MonoMs) -> Claim {
        if self.interrupt_reason() == Some(InterruptReason::Disconnect) {
            return Claim::AlreadyUnderway;
        }
        self.claim_with_budget(
            now,
            now.saturating_add(BACKGROUND_REOPEN_DELAY_MS),
            BACKGROUND_REOPEN_LIMIT,
        )
    }
    pub(crate) fn claim_with_budget(
        &mut self,
        now: MonoMs,
        not_before: MonoMs,
        limit: u8,
    ) -> Claim {
        let s = self.stage();
        if self.apple_reconnect() || s.is_attempting() || s == Stage::Ready {
            return Claim::AlreadyUnderway;
        }
        self.launch_fresh(limit, Generation(self.generation.0 + 1), now, not_before);
        Claim::Started(self.generation)
    }
    fn launch_fresh(&mut self, limit: u8, generation: Generation, now: MonoMs, not_before: MonoMs) {
        self.task.0 = opening_task(limit);
        self.launch(generation, now, not_before);
    }
    fn launch(&mut self, generation: Generation, now: MonoMs, not_before: MonoMs) {
        if self.task.0.launch(&mut self.requests, generation, now).is_none() {
            return;
        }
        self.generation = generation;
        let open_at = now.max(not_before);
        self.setup.connect(open_at);
        self.live = Live::Setup { failure: None, open_at, reopen_at: None };
    }
    fn reset_live(&mut self, live: Live) {
        self.generation = Generation(self.generation.0 + 1);
        (self.socket, self.reconnect, self.live) = (Some(false), Reconnect::Idle, live);
        self.task.0.reset();
    }
    pub fn wait_for_request(&mut self) -> bool {
        if matches!(self.live, Live::Idle | Live::Ready) {
            return false;
        }
        let cancel = self.stage().is_attempting();
        self.reset_live(Live::Idle);
        cancel
    }
    pub(crate) fn begin_setup(
        &mut self,
        generation: Generation,
        now: MonoMs,
    ) -> Option<&'static [u8]> {
        if generation != self.generation
            || self.socket != Some(true)
            || matches!(self.live, Live::Ready | Live::Releasing)
            || self.interrupt_reason() == Some(InterruptReason::Disconnect)
        {
            return None;
        }
        if !matches!(self.live, Live::Setup { .. }) {
            self.launch_fresh(RETRY_LIMIT, generation, now, now);
        }
        if !matches!(self.task.0.state(), TaskState::Running { .. })
            || self.setup.stage() != Stage::Connecting
        {
            return None;
        }
        Some(self.setup.start(now))
    }
    pub(crate) fn observe(
        &mut self,
        packet: &[u8],
        generation: Generation,
        local: Option<Address>,
        now: MonoMs,
    ) -> (Option<FollowUp>, Vec<Observation>) {
        if generation != self.generation {
            return (None, Vec::new());
        }
        let setup_time = (matches!(self.live, Live::Setup { .. })
            && matches!(self.task.0.state(), TaskState::Running { .. }))
        .then_some(now);
        self.setup.observe(packet, local, setup_time)
    }
    pub fn mark_ready(&mut self, generation: Generation) -> bool {
        if generation != self.generation
            || self.socket != Some(true)
            || !matches!(self.live, Live::Setup { .. })
            || !matches!(self.task.0.state(), TaskState::Running { .. })
        {
            return false;
        }
        self.task.0.observed_success();
        self.live = Live::Ready;
        self.peer_reconnect_error = "";
        true
    }
    pub fn note_socket(&mut self, up: bool, generation: Generation) -> bool {
        if generation != self.generation {
            return false;
        }
        self.socket = Some(up);
        if up {
            return false;
        }
        if self.apple_reconnect() {
            if matches!(self.live, Live::Ready | Live::Setup { .. }) {
                self.task.0.reset();
                self.live = Live::Releasing;
            }
            return false;
        }
        if matches!(self.live, Live::Ready) {
            self.interrupt(InterruptReason::LinkLost);
            return true;
        }
        false
    }
    pub fn setup_failed(
        &mut self,
        generation: Generation,
        reason: FailReason,
        now: MonoMs,
        intent_valid: bool,
    ) {
        if generation != self.generation {
            return;
        }
        let TaskState::Running { id, .. } = self.task.0.state() else { return };
        let Live::Setup { failure, reopen_at, .. } = &mut self.live else { return };
        *failure = Some(reason);
        let action = if reason == FailReason::Busy {
            Failure::Defer(BUSY_WAIT_MS)
        } else if !intent_valid {
            Failure::Stop
        } else {
            Failure::Retry
        };
        self.task.0.fail(id, action, now);
        if self.task.0.state() == TaskState::Exhausted {
            *reopen_at = Some(now.saturating_add(BACKOFF_MS[4]));
        }
    }
    pub fn arm_resume(&mut self, at: MonoMs) -> bool {
        if let Live::Interrupted { resume, .. } = &mut self.live {
            if matches!(resume, InterruptResume::Armed | InterruptResume::Scheduled(_)) {
                *resume = InterruptResume::Scheduled(at);
                return true;
            }
        }
        false
    }
    pub fn on_tick(&mut self, now: MonoMs, intent_valid: bool) {
        if let Live::Interrupted { resume, .. } = &mut self.live {
            if matches!(*resume, InterruptResume::Scheduled(at) if now >= at) {
                if intent_valid {
                    self.launch_fresh(RETRY_LIMIT, Generation(self.generation.0 + 1), now, now);
                    return;
                }
                *resume = InterruptResume::Armed;
            }
        }
        if let Live::Setup { reopen_at, .. } = self.live {
            if self.task.0.state() == TaskState::Exhausted
                && intent_valid
                && reopen_at.is_none_or(|at| now >= at)
            {
                if let Claim::Started(_) = self.claim(now) {
                    return;
                }
            }
        }
        if self.stage().is_opening() && self.deadline().is_some_and(|at| now >= at) {
            self.setup_failed(self.generation, FailReason::Setup, now, intent_valid);
        }
        if self.stage() == Stage::Retrying {
            self.launch(Generation(self.generation.0 + 1), now, now);
        }
    }
    pub fn interrupt(&mut self, reason: InterruptReason) {
        if let Live::Interrupted { reason: current, resume } = &mut self.live {
            if reason == InterruptReason::Disconnect {
                (*resume, *current) = (InterruptResume::None, reason);
            } else if *resume != InterruptResume::None {
                *current = reason;
            }
            return;
        }
        let s = self.stage();
        let active = s.is_attempting() || s == Stage::Ready;
        if !active && reason != InterruptReason::Disconnect {
            return;
        }
        let resume = if active && reason.is_service_outage() {
            InterruptResume::Armed
        } else {
            InterruptResume::None
        };
        self.reset_live(Live::Interrupted { reason, resume });
    }
    pub fn begin_apple_reconnect(&mut self, now: MonoMs) -> Result<(), &'static str> {
        if self.apple_reconnect() {
            return Err("error: reconnect already in progress\n");
        }
        if !matches!(self.live, Live::Ready)
            || self.socket != Some(true)
            || self.bluez != Some(true)
        {
            return Err("error: wait for the AirPods connection\n");
        }
        self.reconnect = Reconnect::Pausing(now.saturating_add(PAUSE_WAIT_MS));
        self.peer_reconnect_error = "";
        Ok(())
    }
    /// Advances the Apple reconnect: pause local audio, ask fleet peers to leave, then drop this
    /// computer's link so the Apple device can take the AirPods. This computer does not rejoin.
    pub fn advance_reconnect(&mut self, now: MonoMs, quiet: bool, peers_left: bool) -> Advance {
        let link_down = self.socket != Some(true) || self.bluez == Some(false);
        let action = match self.reconnect {
            Reconnect::Idle => Advance::None,
            Reconnect::Pausing(until) if !quiet && now.0 < until.0 => Advance::None,
            Reconnect::Pausing(_) if !quiet => Advance::Fail("local audio did not pause"),
            Reconnect::Pausing(_) => {
                self.reconnect = Reconnect::Awaiting(now.saturating_add(PEER_LEAVE_MS));
                Advance::SendRequests
            }
            Reconnect::Awaiting(_) if peers_left => {
                self.reconnect = Reconnect::Dropping(now.saturating_add(DROP_WAIT_MS));
                Advance::DropLink
            }
            Reconnect::Awaiting(until) if now.0 >= until.0 => Advance::Fail(PEER_STAYED),
            Reconnect::Awaiting(_) => Advance::None,
            Reconnect::Dropping(_) if link_down => Advance::Done,
            Reconnect::Dropping(until) if now.0 >= until.0 => Advance::Fail("link did not drop"),
            Reconnect::Dropping(_) => Advance::None,
        };
        match action {
            Advance::Done => self.reset_live(Live::Idle),
            Advance::Fail(reason) => {
                self.reconnect = Reconnect::Idle;
                if self.socket != Some(true) {
                    self.interrupt(InterruptReason::LinkLost);
                }
                self.peer_reconnect_error = reason;
            }
            _ => {}
        }
        action
    }
}
