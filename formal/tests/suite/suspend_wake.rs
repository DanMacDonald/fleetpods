use super::{ready_conn, Props, Spec};
use fleetpods::pods::link::{Connection, InterruptReason, Stage, RESUME_GRACE_MS};
use fleetpods::types::{Generation, MonoMs};
const P: &[&str] = &[
    "explicit disconnect never auto-resumes",
    "wake reconnect respects RESUME_GRACE_MS",
    "resumed link with ACL past wake grace opens unless disconnected",
];
bugs!(UnfencedSocketClose, SocketCloseBeforeSuspend, SkipWakeGrace);
state!(WakeState {
    conn: Connection, now: MonoMs, sleeping: bool, explicit_disconnect: bool,
    pending_close_gen: Option<Generation>, acl_up_before_grace_end: bool,
    resume_at: Option<MonoMs>, opened_early: bool, ticks: u8,
});
acts!(Act {
    Suspend, BluezLost, Resume(bool), BluezReturnedWithAcl,
    DeliverDelayedSocketClose, UserDisconnect, Tick(u64),
});
impl Spec for Bug {
    type State = WakeState;
    type Action = Act;
    fn init(self) -> Vec<WakeState> {
        let conn = ready_conn(MonoMs(0));
        let gen = conn.generation;
        vec![WakeState {
            conn,
            now: MonoMs(1_000),
            pending_close_gen: Some(gen),
            ..Default::default()
        }]
    }
    fn actions(self, s: &WakeState, out: &mut Vec<Act>) {
        use Act::*;
        push_if!(out,
            !s.sleeping && s.conn.stage() == Stage::Ready => Suspend,
            s.sleeping => [BluezLost, Resume(false), Resume(true)],
            !s.sleeping && s.conn.stage() == Stage::Interrupted && s.conn.bluez != Some(true) => BluezReturnedWithAcl,
            s.pending_close_gen.is_some() => DeliverDelayedSocketClose,
            !s.explicit_disconnect && s.ticks < 2 => UserDisconnect,
            s.ticks < 3 => [Tick(500), Tick(RESUME_GRACE_MS)],
        );
    }
    fn step(self, s: &mut WakeState, action: Act) -> Option<()> {
        use Act::*;
        let grace = if self == Bug::SkipWakeGrace { 0 } else { RESUME_GRACE_MS };
        match action {
            Suspend => {
                (s.sleeping, s.conn.bluez) = (true, Some(false));
                if self == Bug::SocketCloseBeforeSuspend {
                    if let Some(gen) = s.pending_close_gen.take() {
                        s.conn.note_socket(false, gen);
                    }
                }
                s.conn.interrupt(InterruptReason::Suspend);
            }
            BluezLost => {
                s.conn.bluez = Some(false);
                s.conn.interrupt(InterruptReason::Bluez);
            }
            Resume(acl_up) => {
                (s.sleeping, s.resume_at) = (false, Some(s.now));
                if acl_up {
                    (s.conn.bluez, s.acl_up_before_grace_end) = (Some(true), true);
                }
                s.conn.arm_resume(s.now.saturating_add(grace));
            }
            BluezReturnedWithAcl => {
                (s.conn.bluez, s.acl_up_before_grace_end) = (Some(true), true);
                if !s.resume_at.is_some_and(|at| s.now.saturating_since(at) < RESUME_GRACE_MS) {
                    s.resume_at = Some(s.now);
                    s.conn.arm_resume(s.now.saturating_add(grace));
                }
            }
            DeliverDelayedSocketClose => {
                let old_gen = s.pending_close_gen.take()?;
                let unfenced = self == Bug::UnfencedSocketClose;
                s.conn.note_socket(false, if unfenced { s.conn.generation } else { old_gen });
                if unfenced && s.conn.stage() == Stage::Interrupted {
                    s.conn.interrupt(InterruptReason::LinkLost);
                }
            }
            UserDisconnect => {
                s.explicit_disconnect = true;
                s.conn.interrupt(InterruptReason::Disconnect);
            }
            Tick(ms) => (s.ticks, s.now) = (s.ticks + 1, s.now.saturating_add(ms)),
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
        Some(())
    }
    fn extra_props(self) -> Props<Self> {
        vec![
            prop!(P[0], |s| !s.explicit_disconnect || !s.conn.stage().is_opening()),
            prop!(P[1], |s| !s.opened_early),
            prop!(P[2], |s| {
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
suite_tests!("suspend_wake", [
    UnfencedSocketClose => 2, SocketCloseBeforeSuspend => 2, SkipWakeGrace => 1
]);
