use fleetpods::daemon::formal_reopen::{ReopenHold, OUTSIDE_PLAYING_HOLD_MS, REOPEN_HOLD_MS};
use fleetpods::fleet::roster::{Ingest, Peers, ReportOrigin, RosterReport};
use fleetpods::fleet::roster_air::RosterFlag;
use fleetpods::types::{Address, Clock, HostId, MonoMs, SessionId, UnixMs};
use stateright::{Checker, Model, Property};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bug {
    None,
    /// Historical bug a182617: failing to block passive reopens while displaced
    /// by an outside Apple device causes eviction churn.
    DisplacementAllowsPassiveReopen,
    /// Historical bug 228e69c: failing to block automatic input claims while an
    /// outside Apple device is actively playing steals the pods mid-playback.
    InputClaimStealsFromPlayingAppleDevice,
    /// Historical bug a182617: letting a non-owner reopen passively before the
    /// `REOPEN_HOLD_MS` owner-first grace expires.
    OwnerFirstNoGrace,
    /// Historical bug 3d7bbd1: accepting a replayed BLE `RosterFlag::Intent`
    /// report without enforcing the monotonic `(sent, session, seq)` watermark
    /// causes a second step-back / oscillation.
    ReplayIntentDoubleStepBack,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct OwnershipState {
    hold: ReopenHold,
    peers: Peers,
    now: MonoMs,
    unix: UnixMs,
    // Ground-truth trackers for invariants:
    displaced_until: Option<MonoMs>,
    owner_grace_started_at: Option<MonoMs>,
    owner_waiting: bool,
    last_sent: UnixMs,
    last_session: u8,
    last_seq: u64,
    // Violation flags:
    passive_opened_while_displaced: bool,
    input_stole_from_outside_player: bool,
    passive_opened_during_owner_grace: bool,
    replayed_intent_triggered_step_back: bool,
    slot_loss_not_cleared: bool,
    steps: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum OwnershipAction {
    MarkDisplaced { outside_playing: bool },
    ClearDisplacement,
    ClearSlotLoss,
    WaitForOwner,
    OwnerLanded,
    TryPassiveReopen,
    TryInputClaim,
    DeliverAirIntent { session: u8, seq: u64, sent_delta: i64 },
    Tick(u64),
}

struct SessionOwnershipModel {
    bug: Bug,
}

fn accessory() -> Address {
    Address::new([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x01]).unwrap()
}

fn peer_addr() -> Address {
    Address::new([0x22, 0x22, 0x22, 0x22, 0x22, 0x02]).unwrap()
}

fn make_report(session: u8, seq: u64, sent: UnixMs, now: MonoMs) -> RosterReport {
    let mut air_session = [0u8; 16];
    air_session[0] = session;
    RosterReport {
        reporter: HostId::new([0x22; 16]),
        reporter_address: peer_addr(),
        accessory: accessory(),
        session: SessionId(u64::from(session)),
        seq,
        at: now,
        sent,
        peers: vec![peer_addr()],
        audio_source: Some(peer_addr()),
        flag: RosterFlag::Intent,
        origin: ReportOrigin::Air(air_session),
        last_use: sent,
    }
}

impl Model for SessionOwnershipModel {
    type State = OwnershipState;
    type Action = OwnershipAction;

    fn init_states(&self) -> Vec<Self::State> {
        vec![OwnershipState {
            hold: ReopenHold::default(),
            peers: Peers::new(),
            now: MonoMs(1_000),
            unix: UnixMs(10_000),
            displaced_until: None,
            owner_grace_started_at: None,
            owner_waiting: false,
            last_sent: UnixMs(0),
            last_session: 0,
            last_seq: 0,
            passive_opened_while_displaced: false,
            input_stole_from_outside_player: false,
            passive_opened_during_owner_grace: false,
            replayed_intent_triggered_step_back: false,
            slot_loss_not_cleared: false,
            steps: 0,
        }]
    }

    fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
        if state.steps >= 5 {
            return;
        }
        if !state.hold.formal_is_displaced() {
            actions.push(OwnershipAction::MarkDisplaced { outside_playing: true });
            actions.push(OwnershipAction::MarkDisplaced { outside_playing: false });
        } else {
            actions.push(OwnershipAction::ClearDisplacement);
            actions.push(OwnershipAction::ClearSlotLoss);
        }
        if !state.owner_waiting {
            actions.push(OwnershipAction::WaitForOwner);
        } else {
            actions.push(OwnershipAction::OwnerLanded);
        }
        actions.push(OwnershipAction::TryPassiveReopen);
        actions.push(OwnershipAction::TryInputClaim);
        // Fresh BLE intent (advances sent & seq)
        actions.push(OwnershipAction::DeliverAirIntent {
            session: 1,
            seq: state.last_seq + 1,
            sent_delta: 500,
        });
        // Stale / replayed BLE intent (same or older sent/seq)
        if state.last_seq > 0 {
            actions.push(OwnershipAction::DeliverAirIntent {
                session: 1,
                seq: state.last_seq,
                sent_delta: 0,
            });
            actions.push(OwnershipAction::DeliverAirIntent { session: 2, seq: 1, sent_delta: 0 });
        }
        actions.push(OwnershipAction::Tick(REOPEN_HOLD_MS / 2));
        actions.push(OwnershipAction::Tick(OUTSIDE_PLAYING_HOLD_MS));
    }

    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut next = state.clone();
        next.steps += 1;
        match action {
            OwnershipAction::MarkDisplaced { outside_playing } => {
                let until =
                    outside_playing.then(|| next.now.saturating_add(OUTSIDE_PLAYING_HOLD_MS));
                next.hold.formal_mark_displaced(until);
                next.hold.formal_hold_slot(next.now.saturating_add(5_000));
                next.displaced_until = until;
            }
            OwnershipAction::ClearDisplacement => {
                next.hold.formal_clear_displacement();
                next.displaced_until = None;
            }
            OwnershipAction::ClearSlotLoss => {
                next.hold.formal_clear_slot_loss();
                next.displaced_until = None;
                if next.hold.formal_is_displaced() || next.hold.formal_slot_until().is_some() {
                    next.slot_loss_not_cleared = true;
                }
            }
            OwnershipAction::WaitForOwner => {
                next.hold.formal_wait_for_owner();
                next.owner_waiting = true;
                next.owner_grace_started_at = None;
            }
            OwnershipAction::OwnerLanded => {
                next.hold.formal_owner_landed();
                next.owner_waiting = false;
                next.owner_grace_started_at = None;
            }
            OwnershipAction::TryPassiveReopen => {
                let was_displaced = next.hold.formal_is_displaced();
                let grace_active = if next.owner_waiting {
                    let start = *next.owner_grace_started_at.get_or_insert(next.now);
                    next.now.0 < start.saturating_add(REOPEN_HOLD_MS).0
                } else {
                    false
                };
                let blocked = match self.bug {
                    Bug::DisplacementAllowsPassiveReopen => {
                        let _ = next.hold.formal_passive_blocked(next.now);
                        false
                    }
                    Bug::OwnerFirstNoGrace => was_displaced,
                    _ => next.hold.formal_passive_blocked(next.now),
                };
                if !blocked {
                    if was_displaced {
                        next.passive_opened_while_displaced = true;
                    }
                    if grace_active {
                        next.passive_opened_during_owner_grace = true;
                    }
                    if next.owner_waiting && !grace_active {
                        next.owner_waiting = false;
                        next.owner_grace_started_at = None;
                    }
                }
            }
            OwnershipAction::TryInputClaim => {
                let outside_playing_active =
                    next.displaced_until.is_some_and(|until| next.now.0 < until.0);
                let blocked = if self.bug == Bug::InputClaimStealsFromPlayingAppleDevice {
                    false
                } else {
                    next.hold.formal_outside_playing_blocks_input(next.now)
                };
                if !blocked && outside_playing_active {
                    next.input_stole_from_outside_player = true;
                }
            }
            OwnershipAction::DeliverAirIntent { session, seq, sent_delta } => {
                let sent = UnixMs((next.unix.0 as i64 + sent_delta).max(1) as u64);
                let is_replay = next.last_sent.0 > 0
                    && (sent <= next.last_sent
                        || (session == next.last_session && seq <= next.last_seq));
                let report = make_report(session, seq, sent, next.now);
                let ingest = if self.bug == Bug::ReplayIntentDoubleStepBack {
                    Ingest::Stored
                } else {
                    next.peers.ingest_air(report, Some(accessory()))
                };
                if ingest == Ingest::Stored {
                    if is_replay {
                        next.replayed_intent_triggered_step_back = true;
                    } else {
                        next.last_sent = sent;
                        next.last_session = session;
                        next.last_seq = seq;
                        if sent > next.unix {
                            next.unix = sent;
                        }
                    }
                }
            }
            OwnershipAction::Tick(ms) => {
                next.now = next.now.saturating_add(ms);
                next.unix = UnixMs(next.unix.0.saturating_add(ms));
                let _ = next.peers.fresh(Clock { mono: next.now, unix: next.unix }, accessory());
            }
        }
        Some(next)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::<Self>::always("displacement always blocks passive reopen", |_, s| {
                !s.passive_opened_while_displaced
            }),
            Property::<Self>::always(
                "outside playing Apple device blocks automatic input claims during hold window",
                |_, s| !s.input_stole_from_outside_player,
            ),
            Property::<Self>::always(
                "owner-first hold blocks passive reopen for REOPEN_HOLD_MS",
                |_, s| !s.passive_opened_during_owner_grace,
            ),
            Property::<Self>::always(
                "BLE roster watermark rejects replayed fleet intents",
                |_, s| !s.replayed_intent_triggered_step_back,
            ),
            Property::<Self>::always(
                "clear_slot_loss clears both displacement and slot hold",
                |_, s| !s.slot_loss_not_cleared,
            ),
        ]
    }
}

#[test]
fn production_session_ownership_satisfies_all_invariants() {
    let checker =
        SessionOwnershipModel { bug: Bug::None }.checker().threads(num_cpus()).spawn_bfs().join();
    checker.assert_properties();
    eprintln!(
        "session_ownership: verified {} unique states ({} total)",
        checker.unique_state_count(),
        checker.state_count()
    );
}

#[test]
fn replays_historical_session_ownership_bugs_and_catches_each_one() {
    for (bug, prop) in [
        (Bug::DisplacementAllowsPassiveReopen, "displacement always blocks passive reopen"),
        (
            Bug::InputClaimStealsFromPlayingAppleDevice,
            "outside playing Apple device blocks automatic input claims during hold window",
        ),
        (Bug::OwnerFirstNoGrace, "owner-first hold blocks passive reopen for REOPEN_HOLD_MS"),
        (Bug::ReplayIntentDoubleStepBack, "BLE roster watermark rejects replayed fleet intents"),
    ] {
        let checker =
            SessionOwnershipModel { bug }.checker().threads(num_cpus()).spawn_bfs().join();
        let path = checker
            .discovery(prop)
            .unwrap_or_else(|| panic!("expected counterexample for {bug:?} on {prop:?}"));
        eprintln!(
            "session_ownership negative test {bug:?}: caught in {} steps",
            path.into_actions().len()
        );
    }
}

fn num_cpus() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}
