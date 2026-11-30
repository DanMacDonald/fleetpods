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
const REJOIN_DELAY_MS: u64 = 5_000;
const RETURN_WAIT_MS: u64 = 15_000;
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
    Waiting,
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
            Self::Waiting => "waiting",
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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FailReason {
    InProgress,
    Busy,
    Transport,
    Setup,
}

impl FailReason {
    pub fn label(self) -> &'static str {
        match self {
            Self::InProgress => "in_progress",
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
    Rejoin,
    Done,
    Fail(&'static str),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
enum Reconnect {
    #[default]
    Idle,
    Complete,
    Pausing(MonoMs),
    Awaiting(MonoMs),
    Dropping(MonoMs),
    Waiting {
        rejoin_at: MonoMs,
        until: MonoMs,
        sent: bool,
    },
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
    pub const fn is_resumable(self) -> bool {
        !matches!(self, Self::Disconnect | Self::LinkLost | Self::Switch)
    }
    pub const fn is_service_outage(self) -> bool {
        matches!(self, Self::Suspend | Self::Bluez | Self::Adapter)
    }
    pub const fn resets_fleet_routing(self) -> bool {
        matches!(self, Self::Suspend | Self::Bluez | Self::Adapter | Self::Disconnect)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Live {
    Idle,
    Waiting,
    Setup { failure: Option<FailReason> },
    Ready,
    Releasing,
    Interrupted { reason: InterruptReason },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Connection {
    generation: Generation,
    open_at: MonoMs,
    bluez: Option<bool>,
    socket: Option<bool>,
    live: Live,
    setup: Setup,
    task: Task,
    requests: Requests,
    profile_pending: bool,
    reconnect: Reconnect,
    peer_reconnect_error: &'static str,
    resumable: bool,
    resume_at: Option<MonoMs>,
    reopen_at: Option<MonoMs>,
}

impl Default for Connection {
    fn default() -> Self {
        Self::new()
    }
}

impl Connection {
    pub fn new() -> Self {
        Self {
            generation: Generation(0),
            open_at: MonoMs(0),
            bluez: None,
            socket: None,
            live: Live::Idle,
            setup: Setup::new(),
            task: opening_task(RETRY_LIMIT),
            requests: Requests::default(),
            profile_pending: false,
            reconnect: Reconnect::Idle,
            peer_reconnect_error: "",
            resumable: false,
            resume_at: None,
            reopen_at: None,
        }
    }

    pub fn generation(&self) -> Generation {
        self.generation
    }
    pub fn bluez(&self) -> Option<bool> {
        self.bluez
    }
    pub fn socket_up(&self) -> Option<bool> {
        self.socket
    }
    pub fn apple_reconnect(&self) -> bool {
        !matches!(self.reconnect, Reconnect::Idle | Reconnect::Complete)
    }
    pub fn apple_reconnect_releasing(&self) -> bool {
        matches!(
            self.reconnect,
            Reconnect::Pausing(_)
                | Reconnect::Awaiting(_)
                | Reconnect::Dropping(_)
                | Reconnect::Waiting { sent: false, .. }
        )
    }
    pub fn peer_reconnect_error(&self) -> &'static str {
        self.peer_reconnect_error
    }

    pub fn stage(&self) -> Stage {
        match self.live {
            Live::Idle => Stage::Idle,
            Live::Waiting => Stage::Waiting,
            Live::Setup { .. } => match self.task.state() {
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
            Live::Setup { failure: Some(_) } => self.setup.stage().wire(),
            _ => "idle",
        }
    }

    pub fn interrupt_reason(&self) -> Option<InterruptReason> {
        match self.live {
            Live::Interrupted { reason } => Some(reason),
            _ => None,
        }
    }

    pub fn reason(&self) -> &'static str {
        match self.live {
            Live::Setup { failure: Some(r) } => r.label(),
            Live::Interrupted { reason } => reason.as_str(),
            _ => "",
        }
    }

    pub fn retry(&self) -> (u8, u8) {
        let (attempts, Limit::Attempts(limit)) = self.task.budget() else {
            unreachable!("link attempts always have a count budget");
        };
        let s = self.stage();
        (if s.is_opening() || s == Stage::Retrying { attempts as u8 } else { 0 }, limit as u8)
    }

    pub fn recovering(&self) -> bool {
        let s = self.stage();
        matches!(s, Stage::Retrying | Stage::Interrupted) || (s.is_opening() && self.retry().0 > 1)
    }

    pub fn deadline(&self) -> Option<MonoMs> {
        if let Live::Setup { .. } = self.live {
            match self.task.state() {
                TaskState::Running { .. } => self.setup.deadline(),
                TaskState::Backoff { until } | TaskState::Deferred { until } => Some(until),
                _ => None,
            }
        } else {
            None
        }
    }

    pub fn note_bluez(&mut self, up: bool) {
        self.bluez = Some(up);
    }
    pub fn note_profile_pending(&mut self, pending: bool) {
        self.profile_pending = pending;
    }

    pub fn prepare(&mut self) {
        let s = self.stage();
        if !s.is_opening() && !matches!(s, Stage::Retrying | Stage::Ready | Stage::Waiting) {
            self.task.reset();
            self.live = Live::Waiting;
        }
    }

    pub fn may_open(&self, now: MonoMs) -> bool {
        matches!(self.live, Live::Setup { .. })
            && matches!(self.task.state(), TaskState::Running { .. })
            && now >= self.open_at
    }

    pub fn claim(&mut self, now: MonoMs) -> Claim {
        self.claim_with_budget(now, now, RETRY_LIMIT)
    }
    pub fn claim_after(&mut self, now: MonoMs, not_before: MonoMs) -> Claim {
        self.claim_with_budget(now, not_before, RETRY_LIMIT)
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

    fn claim_with_budget(&mut self, now: MonoMs, not_before: MonoMs, limit: u8) -> Claim {
        let s = self.stage();
        if self.apple_reconnect() || s.is_opening() || matches!(s, Stage::Retrying | Stage::Ready) {
            return Claim::AlreadyUnderway;
        }
        self.task = opening_task(limit);
        self.reopen_at = None;
        self.launch(Generation(self.generation.0 + 1), now, not_before);
        Claim::Started(self.generation)
    }

    fn launch(&mut self, generation: Generation, now: MonoMs, not_before: MonoMs) {
        if self.task.launch(&mut self.requests, generation, now).is_none() {
            return;
        }
        self.generation = generation;
        self.open_at = now.max(not_before);
        self.setup.connect(self.open_at);
        self.live = Live::Setup { failure: None };
    }

    pub fn wait_for_request(&mut self) -> bool {
        if matches!(self.live, Live::Waiting | Live::Ready) {
            return false;
        }
        let s = self.stage();
        let cancel = s.is_opening() || s == Stage::Retrying;
        self.generation = Generation(self.generation.0 + 1);
        self.socket = Some(false);
        self.reconnect = Reconnect::Idle;
        (self.resumable, self.resume_at, self.reopen_at) = (false, None, None);
        self.task.reset();
        self.live = Live::Waiting;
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
            self.task = opening_task(RETRY_LIMIT);
            self.launch(generation, now, now);
        }
        if !matches!(self.task.state(), TaskState::Running { .. })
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
            && matches!(self.task.state(), TaskState::Running { .. }))
        .then_some(now);
        self.setup.observe(packet, local, setup_time)
    }

    pub fn mark_ready(&mut self, generation: Generation) -> bool {
        if generation != self.generation
            || self.socket != Some(true)
            || !matches!(self.live, Live::Setup { .. })
            || !matches!(self.task.state(), TaskState::Running { .. })
        {
            return false;
        }
        self.task.observed_success();
        self.live = Live::Ready;
        if self.apple_reconnect() {
            self.reconnect = Reconnect::Complete;
        }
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
        if self.apple_reconnect_releasing() {
            if matches!(self.live, Live::Ready | Live::Setup { .. }) {
                self.task.reset();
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
        if generation != self.generation
            || (reason == FailReason::InProgress && self.profile_pending)
        {
            return;
        }
        let TaskState::Running { id, .. } = self.task.state() else { return };
        let Live::Setup { failure } = &mut self.live else { return };
        *failure = Some(reason);
        let action = if reason == FailReason::Busy {
            Failure::Defer(BUSY_WAIT_MS)
        } else if !intent_valid {
            Failure::Stop
        } else {
            Failure::Retry
        };
        self.task.fail(id, action, now);
        if self.task.state() == TaskState::Exhausted {
            self.reopen_at = Some(now.saturating_add(BACKOFF_MS[4]));
        }
    }

    pub fn arm_resume(&mut self, at: MonoMs) -> bool {
        if self.resumable && matches!(self.live, Live::Interrupted { .. }) {
            self.resume_at = Some(at);
        }
        self.resume_at.is_some()
    }

    pub fn on_tick(&mut self, now: MonoMs, intent_valid: bool) {
        if self.resume_at.is_some_and(|at| now >= at) {
            self.resume_at = None;
            if intent_valid && self.resumable && matches!(self.live, Live::Interrupted { .. }) {
                self.resumable = false;
                self.task = opening_task(RETRY_LIMIT);
                self.launch(Generation(self.generation.0 + 1), now, now);
                return;
            }
        }
        if self.stage() == Stage::Failed
            && intent_valid
            && self.reopen_at.is_none_or(|at| now >= at)
        {
            if let Claim::Started(_) = self.claim(now) {
                return;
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
        if let Live::Interrupted { reason: current } = &mut self.live {
            if reason == InterruptReason::Disconnect {
                (self.resumable, self.resume_at, *current) = (false, None, reason);
            } else if self.resumable {
                *current = reason;
            }
            return;
        }
        let s = self.stage();
        let active = s.is_opening() || matches!(s, Stage::Ready | Stage::Retrying);
        self.resume_at = None;
        if !active && reason != InterruptReason::Disconnect {
            self.resumable = false;
            return;
        }
        self.generation = Generation(self.generation.0 + 1);
        self.socket = Some(false);
        self.reconnect = Reconnect::Idle;
        self.resumable = active && reason.is_resumable();
        self.task.reset();
        self.live = Live::Interrupted { reason };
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

    pub fn advance_reconnect(&mut self, now: MonoMs, quiet: bool, peers_left: bool) -> Advance {
        let s = self.stage();
        let link_down = self.socket != Some(true) || self.bluez == Some(false);
        let link_ready =
            s == Stage::Ready && self.socket == Some(true) && self.bluez != Some(false);
        let attempting = s.is_opening() || s == Stage::Retrying;
        let action = match self.reconnect {
            Reconnect::Idle => Advance::None,
            Reconnect::Complete => {
                self.reconnect = Reconnect::Idle;
                Advance::Done
            }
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
            Reconnect::Dropping(_) if link_down => {
                self.reconnect = Reconnect::Waiting {
                    rejoin_at: now.saturating_add(REJOIN_DELAY_MS),
                    until: now.saturating_add(RETURN_WAIT_MS),
                    sent: false,
                };
                Advance::None
            }
            Reconnect::Dropping(until) if now.0 >= until.0 => Advance::Fail("link did not drop"),
            Reconnect::Dropping(_) => Advance::None,
            Reconnect::Waiting { .. } if link_ready => {
                self.reconnect = Reconnect::Idle;
                Advance::Done
            }
            Reconnect::Waiting { rejoin_at, until, sent: false } if now.0 >= rejoin_at.0 => {
                self.reconnect = Reconnect::Waiting { rejoin_at, until, sent: true };
                Advance::Rejoin
            }
            Reconnect::Waiting { until, .. } if now.0 >= until.0 && !attempting => {
                Advance::Fail("link did not return")
            }
            Reconnect::Waiting { .. } => Advance::None,
        };
        match action {
            Advance::Rejoin => {
                self.task = opening_task(RETRY_LIMIT);
                self.launch(Generation(self.generation.0 + 1), now, now);
            }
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
