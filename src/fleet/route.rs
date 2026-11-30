use crate::retry::{Delay, Failure, Limit, Policy, RequestId, Requests, State as TaskState, Task};
use crate::types::{Address, Generation, MonoMs, SessionId, UnixMs};

const PEER_BUSY_POLICY: Policy = Policy {
    delay: Delay::Fixed(1_500),
    limit: Limit::FailureWindow(super::route_air::LIFETIME_MS),
    request_timeout_ms: None,
    confirmation_timeout_ms: None,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Phase {
    Idle,
    WaitingAdmission,
    Admitting,
    Connecting,
    WaitingConnection,
    WaitingCompletion,
    Success,
    Failed,
}

impl Phase {
    pub fn wire(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::WaitingAdmission => "waiting_admission",
            Self::Admitting => "admitting",
            Self::Connecting => "connecting",
            Self::WaitingConnection => "waiting_connection",
            Self::WaitingCompletion => "waiting_completion",
            Self::Success => "success",
            Self::Failed => "failed",
        }
    }

    pub fn busy(self) -> bool {
        matches!(
            self,
            Self::WaitingAdmission
                | Self::Admitting
                | Self::Connecting
                | Self::WaitingConnection
                | Self::WaitingCompletion
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Intent {
    None,
    Claim,
    Release,
}

impl Intent {
    pub fn wire(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Claim => "claim",
            Self::Release => "release",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Start {
    Sent { tx: u64 },
    Duplicate,
    Busy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admit {
    Beside,
    NeedsHandoff,
    Stale,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Outcome {
    pub at: UnixMs,
    pub result: &'static str,
    pub peer: Address,
    pub retain: Option<Address>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Routing {
    phase: Phase,
    tx: u64,
    next_tx: u64,
    peer: Option<Address>,
    retain: Option<Address>,
    error: &'static str,
    admission: &'static str,
    intent: Intent,
    want_seat: bool,
    handoff_result: &'static str,
    outcome: Option<Outcome>,
    retry: Task,
    retry_requests: Requests,
    retry_id: Option<RequestId>,
    session: SessionId,
    claim_queued: bool,
    helper: bool,
}

impl Routing {
    pub fn new() -> Self {
        Self {
            phase: Phase::Idle,
            tx: 0,
            next_tx: 0,
            peer: None,
            retain: None,
            error: "",
            admission: "none",
            intent: Intent::None,
            want_seat: false,
            handoff_result: "none",
            outcome: None,
            retry: Task::new(PEER_BUSY_POLICY),
            retry_requests: Requests::default(),
            retry_id: None,
            session: SessionId(1),
            claim_queued: false,
            helper: false,
        }
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn tx(&self) -> u64 {
        self.tx
    }

    pub fn peer(&self) -> Option<Address> {
        self.peer
    }

    pub fn retain(&self) -> Option<Address> {
        self.retain
    }

    pub fn error(&self) -> &'static str {
        self.error
    }

    pub fn admission(&self) -> &'static str {
        self.admission
    }

    pub fn intent(&self) -> Intent {
        self.intent
    }

    pub fn want_seat(&self) -> bool {
        self.want_seat
    }

    pub fn handoff_result(&self) -> &'static str {
        self.handoff_result
    }

    pub fn outcome(&self) -> Option<&Outcome> {
        self.outcome.as_ref()
    }

    fn reset_retry(&mut self) {
        self.retry.reset();
        self.retry_id = None;
    }

    fn launch_retry(&mut self) {
        self.reset_retry();
        self.retry_id = self.retry.launch(&mut self.retry_requests, Generation(self.tx), MonoMs(0));
    }

    pub fn session(&self) -> SessionId {
        self.session
    }

    pub fn claim_queued(&self) -> bool {
        self.claim_queued
    }

    pub fn restart(&mut self) {
        self.session = SessionId(self.session.0 + 1);
        self.tx = self.tx.wrapping_add(1);
        if self.phase.busy() {
            self.phase = Phase::Failed;
            self.error = "interrupted";
        }
        self.reset_retry();
        self.claim_queued = false;
    }

    pub fn clear_failure(&mut self) {
        if self.phase != Phase::Failed {
            return;
        }
        self.phase = Phase::Idle;
        self.error = "";
        self.peer = None;
        self.retain = None;
        self.admission = "none";
    }

    pub fn start(&mut self, peer: Address) -> Start {
        if self.phase.busy() {
            return if self.peer == Some(peer) { Start::Duplicate } else { Start::Busy };
        }
        self.next_tx += 1;
        self.tx = self.next_tx;
        self.peer = Some(peer);
        self.retain = None;
        self.phase = Phase::WaitingAdmission;
        self.error = "";
        self.admission = "none";
        self.launch_retry();
        self.helper = false;
        Start::Sent { tx: self.tx }
    }

    pub fn accept_request(&mut self, peer: Address, tx: u64) -> bool {
        if self.phase.busy() {
            return false;
        }
        self.tx = tx;
        self.next_tx = self.next_tx.max(tx);
        self.peer = Some(peer);
        self.retain = None;
        self.phase = Phase::Admitting;
        self.error = "";
        self.admission = "none";
        self.launch_retry();
        self.helper = true;
        true
    }

    pub fn grant(&mut self, tx: u64, retain: Option<Address>) -> bool {
        if tx != self.tx || self.phase != Phase::Admitting {
            return false;
        }
        self.retain = retain;
        self.phase = Phase::WaitingConnection;
        self.admission = "ok";
        true
    }

    pub fn peer_busy(&mut self, tx: u64, now: MonoMs) -> bool {
        if tx != self.tx || self.phase != Phase::WaitingAdmission {
            return false;
        }
        match self.retry.state() {
            TaskState::Running { .. } => {
                if let Some(id) = self.retry_id {
                    self.retry.fail(id, Failure::Retry, now);
                }
            }
            TaskState::Backoff { until } if now >= until => {
                if let Some(id) = self.retry.launch(&mut self.retry_requests, Generation(tx), now) {
                    self.retry_id = Some(id);
                    self.retry.fail(id, Failure::Retry, now);
                }
            }
            _ => {}
        }
        self.error = "peer_busy";
        true
    }

    pub fn admit(&mut self, tx: u64, free_slot: bool, retain: Option<Address>) -> Admit {
        if tx != self.tx || self.phase != Phase::WaitingAdmission {
            return Admit::Stale;
        }
        self.retain = retain;
        if free_slot {
            self.phase = Phase::Connecting;
            self.admission = "ok";
            Admit::Beside
        } else {
            self.phase = Phase::Admitting;
            self.admission = "ok";
            Admit::NeedsHandoff
        }
    }

    pub fn note_connecting(&mut self, tx: u64) -> bool {
        if tx != self.tx || !self.phase.busy() {
            return false;
        }
        self.phase = Phase::WaitingCompletion;
        true
    }

    pub fn complete(&mut self, tx: u64, alongside: bool, at: UnixMs) -> bool {
        if tx != self.tx || !self.phase.busy() {
            return false;
        }
        let Some(peer) = self.peer else {
            return false;
        };
        self.phase = Phase::Success;
        self.error = "";
        self.reset_retry();
        let result = if self.helper {
            if alongside {
                "admitted_alongside"
            } else {
                "admitted"
            }
        } else if alongside {
            "joined_alongside"
        } else {
            "joined"
        };
        self.outcome = Some(Outcome { at, result, peer, retain: self.retain });
        true
    }

    pub fn fail(&mut self, tx: u64, reason: &'static str, at: UnixMs) -> bool {
        if tx != self.tx || !self.phase.busy() {
            return false;
        }
        if !self.helper && self.admission == "ok" {
            return false;
        }
        let Some(peer) = self.peer else {
            return false;
        };
        self.phase = Phase::Failed;
        self.error = reason;
        self.reset_retry();
        self.outcome = Some(Outcome { at, result: reason, peer, retain: self.retain });
        true
    }

    pub fn claim_audio(&mut self) {
        self.want_seat = true;
        self.intent = Intent::Claim;
        self.handoff_result = "none";
    }

    pub fn release_audio(&mut self) {
        self.want_seat = false;
        self.intent = Intent::Release;
        self.handoff_result = "none";
    }

    pub fn note_alongside(&mut self, peer: Address, at: UnixMs) {
        self.outcome = Some(Outcome { at, result: "joined_alongside", peer, retain: Some(peer) });
        self.phase = Phase::Success;
        self.error = "";
        self.reset_retry();
    }

    pub fn queue_claim_until_route_lands(&mut self) -> bool {
        if self.phase != Phase::WaitingCompletion {
            return false;
        }
        self.claim_queued = true;
        self.want_seat = true;
        true
    }
}

impl Default for Routing {
    fn default() -> Self {
        Self::new()
    }
}
