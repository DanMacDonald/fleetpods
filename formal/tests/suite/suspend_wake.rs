use fleetpods::pods::link::{Connection, InterruptReason, Stage, RESUME_GRACE_MS};
use fleetpods::types::{Generation, MonoMs};
use stateright::{Model, Property};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bug {
    None,
    UnfencedSocketClose,
    SocketCloseBeforeSuspend,
    SkipWakeGrace,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct WakeState {
    conn: Connection,
    now: MonoMs,
    sleeping: bool,
    explicit_disconnect: bool,
    pending_close_gen: Option<Generation>,
    acl_up_before_grace_end: bool,
    resume_at: Option<MonoMs>,
    opened_early: bool,
    ticks: u8,
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Act {
    Suspend,
    BluezLost,
    Resume(bool),
    BluezReturnedWithAcl,
    DeliverDelayedSocketClose,
    UserDisconnect,
    Tick(u64),
}
struct SuspendWakeModel(Bug);
impl Model for SuspendWakeModel {
    type State = WakeState;
    type Action = Act;
    fn init_states(&self) -> Vec<Self::State> {
        let conn = super::ready_conn(MonoMs(0));
        let gen = conn.generation;
        vec![WakeState {
            conn,
            now: MonoMs(1_000),
            pending_close_gen: Some(gen),
            ..Default::default()
        }]
    }
    fn actions(&self, s: &Self::State, out: &mut Vec<Self::Action>) {
        if !s.sleeping && s.conn.stage() == Stage::Ready {
            out.push(Act::Suspend);
        }
        if s.sleeping {
            out.extend([Act::BluezLost, Act::Resume(false), Act::Resume(true)]);
        } else if s.conn.stage() == Stage::Interrupted && s.conn.bluez != Some(true) {
            out.push(Act::BluezReturnedWithAcl);
        }
        if s.pending_close_gen.is_some() {
            out.push(Act::DeliverDelayedSocketClose);
        }
        if !s.explicit_disconnect && s.ticks < 2 {
            out.push(Act::UserDisconnect);
        }
        if s.ticks < 3 {
            out.extend([Act::Tick(500), Act::Tick(RESUME_GRACE_MS)]);
        }
    }
    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut s = state.clone();
        let grace = if self.0 == Bug::SkipWakeGrace { 0 } else { RESUME_GRACE_MS };
        match action {
            Act::Suspend => {
                (s.sleeping, s.conn.bluez) = (true, Some(false));
                if self.0 == Bug::SocketCloseBeforeSuspend {
                    if let Some(gen) = s.pending_close_gen.take() {
                        s.conn.note_socket(false, gen);
                    }
                }
                s.conn.interrupt(InterruptReason::Suspend);
            }
            Act::BluezLost => {
                s.conn.bluez = Some(false);
                s.conn.interrupt(InterruptReason::Bluez);
            }
            Act::Resume(acl_up) => {
                (s.sleeping, s.resume_at) = (false, Some(s.now));
                if acl_up {
                    (s.conn.bluez, s.acl_up_before_grace_end) = (Some(true), true);
                }
                s.conn.arm_resume(s.now.saturating_add(grace));
            }
            Act::BluezReturnedWithAcl => {
                (s.conn.bluez, s.acl_up_before_grace_end) = (Some(true), true);
                if !s.resume_at.is_some_and(|at| s.now.saturating_since(at) < RESUME_GRACE_MS) {
                    s.resume_at = Some(s.now);
                    s.conn.arm_resume(s.now.saturating_add(grace));
                }
            }
            Act::DeliverDelayedSocketClose => {
                let old_gen = s.pending_close_gen.take()?;
                if self.0 == Bug::UnfencedSocketClose {
                    s.conn.note_socket(false, s.conn.generation);
                    if s.conn.stage() == Stage::Interrupted {
                        s.conn.interrupt(InterruptReason::LinkLost);
                    }
                } else {
                    s.conn.note_socket(false, old_gen);
                }
            }
            Act::UserDisconnect => {
                s.explicit_disconnect = true;
                s.conn.interrupt(InterruptReason::Disconnect);
            }
            Act::Tick(ms) => {
                s.ticks += 1;
                s.now = s.now.saturating_add(ms);
            }
        }
        if !s.sleeping {
            let resume = s.conn.bluez == Some(true)
                && s.conn.interrupt_reason().is_some_and(InterruptReason::is_service_outage);
            let before = s.conn.stage();
            s.conn.on_tick(s.now, resume);
            s.opened_early |= before == Stage::Interrupted
                && s.conn.stage().is_opening()
                && s.resume_at.is_some_and(|at| s.now.saturating_since(at) < RESUME_GRACE_MS);
        }
        Some(s)
    }
    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            prop!("explicit disconnect never auto-resumes", |s| {
                !s.explicit_disconnect || !s.conn.stage().is_opening()
            }),
            prop!("wake reconnect respects RESUME_GRACE_MS", |s| !s.opened_early),
            prop!("resumed link with ACL past wake grace opens unless disconnected", |s| {
                s.explicit_disconnect
                    || s.sleeping
                    || !s.acl_up_before_grace_end
                    || !s.resume_at.is_some_and(|at| s.now.saturating_since(at) >= RESUME_GRACE_MS)
                    || s.conn.stage().is_opening()
                    || s.conn.stage() == Stage::Ready
            }),
        ]
    }
}
suite_tests!(
    "suspend_wake",
    SuspendWakeModel,
    [
        (
            Bug::UnfencedSocketClose,
            "resumed link with ACL past wake grace opens unless disconnected",
        ),
        (
            Bug::SocketCloseBeforeSuspend,
            "resumed link with ACL past wake grace opens unless disconnected",
        ),
        (Bug::SkipWakeGrace, "wake reconnect respects RESUME_GRACE_MS"),
    ]
);
