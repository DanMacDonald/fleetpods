use fleetpods::pods::link::{Claim, Connection, InterruptReason, Stage, RESUME_GRACE_MS};
use fleetpods::types::{Generation, MonoMs};
use stateright::{Checker, Model, Property};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bug {
    None,
    /// Historical bug 01eaa79: failing to fence `ControlSocket(false)` by
    /// generation allows a delayed socket close from the pre-suspend socket to
    /// drop the wake-recovery generation.
    UnfencedSocketClose,
    /// Historical bug ba7e1c6: closing the socket before sending `Suspend`
    /// transitions an active link into non-resumable `LinkLost`, preventing
    /// recovery after wake.
    SocketCloseBeforeSuspend,
    /// Calling `on_tick` immediately on Resume without the 2 s wake grace.
    SkipWakeGrace,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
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

impl SuspendWakeModel {
    fn ready_connection() -> (Connection, Generation) {
        let mut conn = Connection::new();
        let gen = match conn.claim(MonoMs(0)) {
            Claim::Started(gen) => gen,
            Claim::AlreadyUnderway => unreachable!(),
        };
        conn.note_bluez(true);
        conn.note_socket(true, gen);
        assert!(conn.mark_ready(gen));
        (conn, gen)
    }
}

impl Model for SuspendWakeModel {
    type State = WakeState;
    type Action = WakeAction;

    fn init_states(&self) -> Vec<Self::State> {
        let (conn, gen) = Self::ready_connection();
        vec![WakeState {
            conn,
            now: MonoMs(1_000),
            sleeping: false,
            explicit_disconnect: false,
            pending_close_gen: Some(gen),
            acl_up_before_grace_end: false,
            resume_at: None,
            opened_early: false,
            ticks: 0,
        }]
    }

    fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
        if !state.sleeping && state.conn.stage() == Stage::Ready {
            actions.push(WakeAction::Suspend);
        }
        if state.sleeping {
            actions.push(WakeAction::BluezLost);
            actions.push(WakeAction::Resume { acl_up: false });
            actions.push(WakeAction::Resume { acl_up: true });
        }
        if !state.sleeping
            && state.conn.stage() == Stage::Interrupted
            && state.conn.bluez() != Some(true)
        {
            actions.push(WakeAction::BluezReturnedWithAcl);
        }
        if state.pending_close_gen.is_some() {
            actions.push(WakeAction::DeliverDelayedSocketClose);
        }
        if !state.explicit_disconnect && state.ticks < 2 {
            actions.push(WakeAction::UserDisconnect);
        }
        if state.ticks < 3 {
            actions.push(WakeAction::Tick(500));
            actions.push(WakeAction::Tick(RESUME_GRACE_MS));
        }
    }

    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut next = state.clone();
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
                next.sleeping = false;
                next.resume_at = Some(next.now);
                if acl_up {
                    next.conn.note_bluez(true);
                    next.acl_up_before_grace_end = true;
                }
                let grace = if self.bug == Bug::SkipWakeGrace { 0 } else { RESUME_GRACE_MS };
                next.conn.arm_resume(next.now.saturating_add(grace));
            }
            WakeAction::BluezReturnedWithAcl => {
                next.conn.note_bluez(true);
                // BluezBack / adapter return re-arms the resume grace if still interrupted.
                if next.resume_at.is_some_and(|at| next.now.saturating_since(at) < RESUME_GRACE_MS)
                {
                    next.acl_up_before_grace_end = true;
                } else {
                    next.resume_at = Some(next.now);
                    next.acl_up_before_grace_end = true;
                    let grace = if self.bug == Bug::SkipWakeGrace { 0 } else { RESUME_GRACE_MS };
                    next.conn.arm_resume(next.now.saturating_add(grace));
                }
            }
            WakeAction::DeliverDelayedSocketClose => {
                let old_gen = next.pending_close_gen.take()?;
                if self.bug == Bug::UnfencedSocketClose {
                    // Simulate missing generation fence: deliver against current generation.
                    let current = next.conn.generation();
                    next.conn.note_socket(false, current);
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
                    let past_grace =
                        s.resume_at.is_some_and(|at| s.now.saturating_since(at) >= RESUME_GRACE_MS);
                    if !s.explicit_disconnect
                        && !s.sleeping
                        && s.acl_up_before_grace_end
                        && past_grace
                    {
                        s.conn.stage().is_opening() || s.conn.stage() == Stage::Ready
                    } else {
                        true
                    }
                },
            ),
        ]
    }
}

#[test]
fn production_suspend_wake_recovers_and_honors_disconnect_and_grace() {
    let checker =
        SuspendWakeModel { bug: Bug::None }.checker().threads(num_cpus()).spawn_bfs().join();
    checker.assert_properties();
    eprintln!(
        "suspend_wake: verified {} unique states ({} total)",
        checker.unique_state_count(),
        checker.state_count()
    );
}

#[test]
fn replays_historical_suspend_wake_bugs_and_catches_each_one() {
    for (bug, prop) in [
        (
            Bug::UnfencedSocketClose,
            "resumed link with ACL past wake grace opens unless disconnected",
        ),
        (
            Bug::SocketCloseBeforeSuspend,
            "resumed link with ACL past wake grace opens unless disconnected",
        ),
        (Bug::SkipWakeGrace, "wake reconnect respects RESUME_GRACE_MS"),
    ] {
        let checker = SuspendWakeModel { bug }.checker().threads(num_cpus()).spawn_bfs().join();
        let path = checker
            .discovery(prop)
            .unwrap_or_else(|| panic!("expected counterexample for {bug:?} on {prop:?}"));
        eprintln!(
            "suspend_wake negative test {bug:?}: caught in {} steps",
            path.into_actions().len()
        );
    }
}

fn num_cpus() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}
