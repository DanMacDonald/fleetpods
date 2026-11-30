use fleetpods::pods::link::{Claim, Connection, InterruptReason, Stage, RESUME_GRACE_MS};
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
enum WakeAction {
    Suspend,
    BluezLost,
    Resume { acl_up: bool },
    BluezReturnedWithAcl,
    DeliverDelayedSocketClose,
    UserDisconnect,
    Tick(u64),
}

struct SuspendWakeModel {
    bug: Bug,
}

impl Model for SuspendWakeModel {
    type State = WakeState;
    type Action = WakeAction;

    fn init_states(&self) -> Vec<Self::State> {
        let mut conn = Connection::new();
        let Claim::Started(gen) = conn.claim(MonoMs(0)) else { unreachable!() };
        conn.note_bluez(true);
        conn.note_socket(true, gen);
        assert!(conn.mark_ready(gen));
        vec![WakeState {
            conn,
            now: MonoMs(1_000),
            pending_close_gen: Some(gen),
            ..Default::default()
        }]
    }

    fn actions(&self, s: &Self::State, actions: &mut Vec<Self::Action>) {
        if !s.sleeping && s.conn.stage() == Stage::Ready {
            actions.push(WakeAction::Suspend);
        }
        if s.sleeping {
            actions.extend([
                WakeAction::BluezLost,
                WakeAction::Resume { acl_up: false },
                WakeAction::Resume { acl_up: true },
            ]);
        }
        if !s.sleeping && s.conn.stage() == Stage::Interrupted && s.conn.bluez() != Some(true) {
            actions.push(WakeAction::BluezReturnedWithAcl);
        }
        if s.pending_close_gen.is_some() {
            actions.push(WakeAction::DeliverDelayedSocketClose);
        }
        if !s.explicit_disconnect && s.ticks < 2 {
            actions.push(WakeAction::UserDisconnect);
        }
        if s.ticks < 3 {
            actions.extend([WakeAction::Tick(500), WakeAction::Tick(RESUME_GRACE_MS)]);
        }
    }

    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut next = state.clone();
        let grace = if self.bug == Bug::SkipWakeGrace { 0 } else { RESUME_GRACE_MS };
        match action {
            WakeAction::Suspend => {
                next.sleeping = true;
                next.conn.note_bluez(false);
                if self.bug == Bug::SocketCloseBeforeSuspend {
                    if let Some(gen) = next.pending_close_gen.take() {
                        next.conn.note_socket(false, gen);
                    }
                }
                next.conn.interrupt(InterruptReason::Suspend);
            }
            WakeAction::BluezLost => {
                next.conn.note_bluez(false);
                next.conn.interrupt(InterruptReason::Bluez);
            }
            WakeAction::Resume { acl_up } => {
                (next.sleeping, next.resume_at) = (false, Some(next.now));
                if acl_up {
                    next.conn.note_bluez(true);
                    next.acl_up_before_grace_end = true;
                }
                next.conn.arm_resume(next.now.saturating_add(grace));
            }
            WakeAction::BluezReturnedWithAcl => {
                next.conn.note_bluez(true);
                next.acl_up_before_grace_end = true;
                if !next.resume_at.is_some_and(|at| next.now.saturating_since(at) < RESUME_GRACE_MS)
                {
                    next.resume_at = Some(next.now);
                    next.conn.arm_resume(next.now.saturating_add(grace));
                }
            }
            WakeAction::DeliverDelayedSocketClose => {
                let old_gen = next.pending_close_gen.take()?;
                if self.bug == Bug::UnfencedSocketClose {
                    next.conn.note_socket(false, next.conn.generation());
                    if next.conn.stage() == Stage::Interrupted {
                        next.conn.interrupt(InterruptReason::LinkLost);
                    }
                } else {
                    next.conn.note_socket(false, old_gen);
                }
            }
            WakeAction::UserDisconnect => {
                next.explicit_disconnect = true;
                next.conn.interrupt(InterruptReason::Disconnect);
            }
            WakeAction::Tick(ms) => {
                next.ticks += 1;
                next.now = next.now.saturating_add(ms);
            }
        }
        if !next.sleeping {
            let resume_existing = next.conn.bluez() == Some(true)
                && next.conn.interrupt_reason().is_some_and(InterruptReason::is_service_outage);
            let before = next.conn.stage();
            next.conn.on_tick(next.now, resume_existing);
            if before == Stage::Interrupted
                && next.conn.stage().is_opening()
                && next.resume_at.is_some_and(|at| next.now.saturating_since(at) < RESUME_GRACE_MS)
            {
                next.opened_early = true;
            }
        }
        Some(next)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::<Self>::always("explicit disconnect never auto-resumes", |_, s| {
                !s.explicit_disconnect || !s.conn.stage().is_opening()
            }),
            Property::<Self>::always("wake reconnect respects RESUME_GRACE_MS", |_, s| {
                !s.opened_early
            }),
            Property::<Self>::always(
                "resumed link with ACL past wake grace opens unless disconnected",
                |_, s| {
                    let past =
                        s.resume_at.is_some_and(|at| s.now.saturating_since(at) >= RESUME_GRACE_MS);
                    s.explicit_disconnect
                        || s.sleeping
                        || !s.acl_up_before_grace_end
                        || !past
                        || s.conn.stage().is_opening()
                        || s.conn.stage() == Stage::Ready
                },
            ),
        ]
    }
}

#[test]
fn production_suspend_wake_recovers_and_honors_disconnect_and_grace() {
    super::verify("suspend_wake", SuspendWakeModel { bug: Bug::None });
}

#[test]
fn replays_historical_suspend_wake_bugs_and_catches_each_one() {
    super::replay(
        "suspend_wake",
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
        .map(|(b, p)| (b, p, SuspendWakeModel { bug: b })),
    );
}
