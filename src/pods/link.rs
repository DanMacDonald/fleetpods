use super::setup::{FollowUp, Observation, Setup};
pub use super::setup::{HANDSHAKE_WAIT_MS, NOTIFY_WAIT_MS, SETUP_BUDGET_MS};
use crate::retry::{Delay, Failure, Limit, Policy, Requests, State as TaskState, Task};
use crate::types::{Address, Generation, MonoMs};
pub const RETRY_LIMIT: u8 = 5;
pub const RESUME_GRACE_MS: u64 = 2_000;
pub const CASE_WAKE_GRACE_MS: u64 = 2_000;
const BACKOFF_MS: [u64; 5] = [1_000, 2_000, 4_000, 8_000, 16_000];
pub(crate) const BACKGROUND_REOPEN_DELAY_MS: u64 = 3_000;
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
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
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
        const W: [&str; 9] = [
            "idle",
            "connecting",
            "handshake",
            "features",
            "notifications",
            "ready",
            "retrying",
            "failed",
            "interrupted",
        ];
        W[self as usize]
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
        ["busy", "transport", "setup"][self as usize]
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
    Done,
    Fail(&'static str),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ReconnectPhase {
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
}
impl InterruptReason {
    pub const fn as_str(self) -> &'static str {
        ["disconnect", "suspend", "bluez", "adapter", "link_lost"][self as usize]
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
    Reconnecting {
        phase: ReconnectPhase,
        link_dropped: bool,
    },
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
    pub peer_reconnect_error: &'static str,
}
impl Connection {
    pub fn apple_reconnect(&self) -> bool {
        matches!(self.live, Live::Reconnecting { .. })
    }
    pub fn cancel_apple_reconnect(&mut self) {
        if let Live::Reconnecting { link_dropped, .. } = self.live {
            self.live = if link_dropped { Live::Idle } else { Live::Ready };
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
            Live::Ready | Live::Reconnecting { link_dropped: false, .. } => Stage::Ready,
            Live::Reconnecting { link_dropped: true, .. } => Stage::Connecting,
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
        let (attempts, Limit::Attempts(limit)) = self.task.0.budget() else { unreachable!() };
        (if self.stage().is_attempting() { attempts as u8 } else { 0 }, limit as u8)
    }
    pub fn recovering(&self) -> bool {
        let s = self.stage();
        matches!(s, Stage::Retrying | Stage::Interrupted) || (s.is_opening() && self.retry().0 > 1)
    }
    pub fn deadline(&self) -> Option<MonoMs> {
        matches!(self.live, Live::Setup { .. })
            .then(|| match self.task.0.state() {
                TaskState::Running { .. } => self.setup.deadline(),
                TaskState::Backoff { until } | TaskState::Deferred { until } => Some(until),
                _ => None,
            })
            .flatten()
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
        ret!(self.interrupt_reason() == Some(InterruptReason::Disconnect), Claim::AlreadyUnderway);
        self.claim_with_budget(now, now + BACKGROUND_REOPEN_DELAY_MS, 3)
    }
    pub(crate) fn claim_with_budget(
        &mut self,
        now: MonoMs,
        not_before: MonoMs,
        limit: u8,
    ) -> Claim {
        let s = self.stage();
        ret!(
            self.apple_reconnect() || s.is_attempting() || s == Stage::Ready,
            Claim::AlreadyUnderway
        );
        self.launch(Some(limit), Generation(self.generation.0 + 1), now, not_before);
        Claim::Started(self.generation)
    }
    fn launch(&mut self, limit: Option<u8>, gen: Generation, now: MonoMs, not_before: MonoMs) {
        if let Some(l) = limit {
            self.task.0 = opening_task(l);
        }
        ret!(self.task.0.launch(&mut Requests::default(), gen, now).is_none());
        self.generation = gen;
        let open_at = now.max(not_before);
        self.setup.connect(open_at);
        self.live = Live::Setup { failure: None, open_at, reopen_at: None };
    }
    fn reset_live(&mut self, live: Live) {
        self.generation = Generation(self.generation.0 + 1);
        (self.socket, self.live) = (Some(false), live);
        self.task.0.reset();
    }
    pub fn reset_idle(&mut self) {
        self.reset_live(Live::Idle);
    }
    pub fn wait_for_request(&mut self) -> bool {
        ret!(matches!(self.live, Live::Idle | Live::Ready), false);
        let cancel = self.stage().is_attempting();
        self.reset_live(Live::Idle);
        cancel
    }
    pub(crate) fn begin_setup(&mut self, gen: Generation, now: MonoMs) -> Option<&'static [u8]> {
        ret!(
            gen != self.generation
                || self.socket != Some(true)
                || matches!(self.live, Live::Ready | Live::Reconnecting { .. })
                || self.interrupt_reason() == Some(InterruptReason::Disconnect),
            None
        );
        if !matches!(self.live, Live::Setup { .. }) {
            self.launch(Some(RETRY_LIMIT), gen, now, now);
        }
        (matches!(self.task.0.state(), TaskState::Running { .. })
            && self.setup.stage() == Stage::Connecting)
            .then(|| self.setup.start(now))
    }
    pub(crate) fn observe(
        &mut self,
        pkt: &[u8],
        g: Generation,
        l: Option<Address>,
        now: MonoMs,
    ) -> (Option<FollowUp>, Vec<Observation>) {
        ret!(g != self.generation, (None, Vec::new()));
        let t = (matches!(self.live, Live::Setup { .. })
            && matches!(self.task.0.state(), TaskState::Running { .. }))
        .then_some(now);
        self.setup.observe(pkt, l, t)
    }
    pub fn mark_ready(&mut self, gen: Generation) -> bool {
        ret!(
            gen != self.generation
                || self.socket != Some(true)
                || !matches!(self.live, Live::Setup { .. })
                || !matches!(self.task.0.state(), TaskState::Running { .. }),
            false
        );
        self.task.0.observed_success();
        (self.live, self.peer_reconnect_error) = (Live::Ready, "");
        true
    }
    pub fn note_socket(&mut self, up: bool, gen: Generation) -> bool {
        ret!(gen != self.generation, false);
        self.socket = Some(up);
        ret!(up, false);
        if let Live::Reconnecting { link_dropped, .. } = &mut self.live {
            self.task.0.reset();
            *link_dropped = true;
            return false;
        }
        if matches!(self.live, Live::Ready) {
            self.interrupt(InterruptReason::LinkLost);
            return true;
        }
        false
    }
    pub fn setup_failed(&mut self, g: Generation, reason: FailReason, now: MonoMs, valid: bool) {
        ret!(g != self.generation);
        let TaskState::Running { id, .. } = self.task.0.state() else { return };
        let Live::Setup { failure, reopen_at, .. } = &mut self.live else { return };
        *failure = Some(reason);
        let action = if reason == FailReason::Busy {
            Failure::Defer(5_000)
        } else if !valid {
            Failure::Stop
        } else {
            Failure::Retry
        };
        self.task.0.fail(id, action, now);
        if self.task.0.state() == TaskState::Exhausted {
            *reopen_at = Some(now + BACKOFF_MS[4]);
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
                    self.launch(Some(RETRY_LIMIT), Generation(self.generation.0 + 1), now, now);
                    return;
                }
                *resume = InterruptResume::Armed;
            }
        }
        if let Live::Setup { reopen_at, .. } = self.live {
            ret!(
                self.task.0.state() == TaskState::Exhausted
                    && intent_valid
                    && reopen_at.is_none_or(|at| now >= at)
                    && matches!(self.claim(now), Claim::Started(_))
            );
        }
        if self.stage().is_opening() && self.deadline().is_some_and(|at| now >= at) {
            self.setup_failed(self.generation, FailReason::Setup, now, intent_valid);
        }
        if self.stage() == Stage::Retrying {
            self.launch(None, Generation(self.generation.0 + 1), now, now);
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
        ret!(!active && reason != InterruptReason::Disconnect);
        let resume = if active && reason.is_service_outage() {
            InterruptResume::Armed
        } else {
            InterruptResume::None
        };
        self.reset_live(Live::Interrupted { reason, resume });
    }
    pub fn begin_apple_reconnect(&mut self, now: MonoMs) -> Result<(), &'static str> {
        ret!(self.apple_reconnect(), Err("error: reconnect already in progress\n"));
        ret!(
            !matches!(self.live, Live::Ready)
                || self.socket != Some(true)
                || self.bluez != Some(true),
            Err("error: wait for the AirPods connection\n")
        );
        self.live =
            Live::Reconnecting { phase: ReconnectPhase::Pausing(now + 3_000), link_dropped: false };
        self.peer_reconnect_error = "";
        Ok(())
    }
    pub fn advance_reconnect(&mut self, now: MonoMs, quiet: bool, peers_left: bool) -> Advance {
        let link_down = self.socket != Some(true) || self.bluez == Some(false);
        let Live::Reconnecting { phase, .. } = &mut self.live else { return Advance::None };
        let action = match *phase {
            ReconnectPhase::Pausing(u) if !quiet && now < u => Advance::None,
            ReconnectPhase::Pausing(_) if !quiet => Advance::Fail("local audio did not pause"),
            ReconnectPhase::Pausing(_) => {
                *phase = ReconnectPhase::Awaiting(now + 5_000);
                Advance::SendRequests
            }
            ReconnectPhase::Awaiting(_) if peers_left => {
                *phase = ReconnectPhase::Dropping(now + 5_000);
                Advance::DropLink
            }
            ReconnectPhase::Awaiting(u) if now >= u => Advance::Fail(PEER_STAYED),
            ReconnectPhase::Dropping(_) if link_down => Advance::Done,
            ReconnectPhase::Dropping(u) if now >= u => Advance::Fail("link did not drop"),
            _ => Advance::None,
        };
        match action {
            Advance::Done => self.reset_live(Live::Idle),
            Advance::Fail(reason) => {
                if self.socket != Some(true) {
                    self.interrupt(InterruptReason::LinkLost);
                } else {
                    self.live = Live::Ready;
                }
                self.peer_reconnect_error = reason;
            }
            _ => {}
        }
        action
    }
}
