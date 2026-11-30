use crate::types::{Generation, MonoMs};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RequestId {
    pub generation: Generation,
    pub serial: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Requests(u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Limit {
    Attempts(u32),
    UntilCancelled,
    FailureWindow(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Delay {
    Fixed(u64),
    Staged(&'static [u64]),
}

impl Delay {
    fn after(self, attempts: u32) -> u64 {
        match self {
            Self::Fixed(ms) => ms,
            Self::Staged(delays) => delays
                .get(attempts.saturating_sub(1) as usize)
                .or_else(|| delays.last())
                .copied()
                .unwrap_or(0),
        }
    }
}

pub enum Failure {
    Retry,
    Defer(u64),
    Stop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Policy {
    pub delay: Delay,
    pub limit: Limit,
    pub request_timeout_ms: Option<u64>,
    pub confirmation_timeout_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum State {
    Idle,
    Running { id: RequestId, until: Option<MonoMs> },
    Confirming { id: RequestId, until: MonoMs },
    Backoff { until: MonoMs },
    Deferred { until: MonoMs },
    Succeeded { id: Option<RequestId> },
    Exhausted,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Task {
    policy: Policy,
    state: State,
    attempts: u32,
    first_failure: Option<MonoMs>,
}

impl Task {
    pub fn new(policy: Policy) -> Self {
        Self { policy, state: State::Idle, attempts: 0, first_failure: None }
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn budget(&self) -> (u32, Limit) {
        (self.attempts, self.policy.limit)
    }

    pub fn reset(&mut self) {
        self.state = State::Idle;
        self.attempts = 0;
        self.first_failure = None;
    }

    pub fn tick(&mut self, now: MonoMs) {
        let until = match self.state {
            State::Running { until, .. } => until,
            State::Confirming { until, .. } => Some(until),
            _ => None,
        };
        if until.is_some_and(|until| now >= until) {
            self.failed(now);
        }
    }

    pub fn launch(
        &mut self,
        requests: &mut Requests,
        generation: Generation,
        now: MonoMs,
    ) -> Option<RequestId> {
        self.try_launch(requests, generation, now, |_| true)
    }

    pub fn try_launch(
        &mut self,
        requests: &mut Requests,
        generation: Generation,
        now: MonoMs,
        admit: impl FnOnce(RequestId) -> bool,
    ) -> Option<RequestId> {
        self.tick(now);
        let repeat = match self.state {
            State::Idle => false,
            State::Backoff { until } if now >= until => false,
            State::Deferred { until } if now >= until => true,
            _ => return None,
        };
        if !repeat && matches!(self.policy.limit, Limit::Attempts(limit) if self.attempts >= limit)
        {
            self.state = State::Exhausted;
            return None;
        }
        requests.0 += 1;
        let id = RequestId { generation, serial: requests.0 };
        if !admit(id) {
            return None;
        }
        if !repeat {
            self.attempts = self.attempts.saturating_add(1);
        }
        self.state = State::Running {
            id,
            until: self.policy.request_timeout_ms.map(|ms| now.saturating_add(ms)),
        };
        Some(id)
    }

    pub fn reply(&mut self, id: RequestId, ok: bool, now: MonoMs) -> bool {
        if !ok {
            return self.fail(id, Failure::Retry, now);
        }
        self.tick(now);
        if !matches!(self.state, State::Running { id: current, .. } if current == id) {
            return false;
        }
        self.state = match self.policy.confirmation_timeout_ms {
            Some(ms) => State::Confirming { id, until: now.saturating_add(ms) },
            None => State::Succeeded { id: Some(id) },
        };
        true
    }

    pub fn fail(&mut self, id: RequestId, failure: Failure, now: MonoMs) -> bool {
        self.tick(now);
        if !matches!(self.state, State::Running { id: current, .. } if current == id) {
            return false;
        }
        match failure {
            Failure::Retry => self.failed(now),
            Failure::Defer(ms) => self.state = State::Deferred { until: now.saturating_add(ms) },
            Failure::Stop => self.state = State::Exhausted,
        };
        true
    }

    pub fn observed_success(&mut self) {
        let id = match self.state {
            State::Running { id, .. } | State::Confirming { id, .. } => Some(id),
            State::Succeeded { id } => id,
            _ => None,
        };
        self.state = State::Succeeded { id };
    }

    fn failed(&mut self, now: MonoMs) {
        let first = *self.first_failure.get_or_insert(now);
        let exhausted = match self.policy.limit {
            Limit::UntilCancelled => false,
            Limit::Attempts(limit) => self.attempts >= limit,
            Limit::FailureWindow(ms) => now.saturating_since(first) >= ms,
        };
        self.state = if exhausted {
            State::Exhausted
        } else {
            State::Backoff { until: now.saturating_add(self.policy.delay.after(self.attempts)) }
        };
    }
}
