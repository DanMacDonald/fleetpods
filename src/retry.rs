use crate::types::{Generation, MonoMs};
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RequestId {
    pub generation: Generation,
    pub serial: u64,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Requests(u64);
impl Requests {
    pub fn next_serial(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(1).max(1);
        self.0
    }
}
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
        (self.state, self.attempts, self.first_failure) = (State::Idle, 0, None);
    }
    pub fn tick(&mut self, now: MonoMs) {
        let until = match self.state {
            State::Running { until, .. } => until,
            State::Confirming { until, .. } => Some(until),
            _ => None,
        };
        if until.is_some_and(|u| now >= u) {
            self.failed(now);
        }
    }
    pub fn launch(
        &mut self,
        reqs: &mut Requests,
        gen: Generation,
        now: MonoMs,
    ) -> Option<RequestId> {
        self.try_launch(reqs, gen, now, |_| true)
    }
    pub fn try_launch(
        &mut self,
        reqs: &mut Requests,
        gen: Generation,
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
        if !repeat && matches!(self.policy.limit, Limit::Attempts(l) if self.attempts >= l) {
            self.state = State::Exhausted;
            return None;
        }
        reqs.0 += 1;
        let id = RequestId { generation: gen, serial: reqs.0 };
        ret!(!admit(id), None);
        if !repeat {
            self.attempts = self.attempts.saturating_add(1);
        }
        self.state =
            State::Running { id, until: self.policy.request_timeout_ms.map(|ms| now + ms) };
        Some(id)
    }
    fn matches_running(&mut self, id: RequestId, now: MonoMs) -> bool {
        self.tick(now);
        matches!(self.state, State::Running { id: cur, .. } if cur == id)
    }
    pub fn reply(&mut self, id: RequestId, ok: bool, now: MonoMs) -> bool {
        ret!(!ok, self.fail(id, Failure::Retry, now));
        ret!(!self.matches_running(id, now), false);
        self.state = match self.policy.confirmation_timeout_ms {
            Some(ms) => State::Confirming { id, until: now + ms },
            None => State::Succeeded { id: Some(id) },
        };
        true
    }
    pub fn fail(&mut self, id: RequestId, failure: Failure, now: MonoMs) -> bool {
        ret!(!self.matches_running(id, now), false);
        match failure {
            Failure::Retry => self.failed(now),
            Failure::Defer(ms) => self.state = State::Deferred { until: now + ms },
            Failure::Stop => self.state = State::Exhausted,
        }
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
            Limit::Attempts(l) => self.attempts >= l,
            Limit::FailureWindow(ms) => now.saturating_since(first) >= ms,
        };
        let delay = match self.policy.delay {
            Delay::Fixed(ms) => ms,
            Delay::Staged(d) => {
                d.get(self.attempts.saturating_sub(1) as usize).or(d.last()).copied().unwrap_or(0)
            }
        };
        self.state =
            if exhausted { State::Exhausted } else { State::Backoff { until: now + delay } };
    }
}
