use fleetpods::daemon::formal_reopen::{ReopenHold, OUTSIDE_PLAYING_HOLD_MS, REOPEN_HOLD_MS};
use fleetpods::fleet::roster::{Ingest, Peers, RosterReport};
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
    /// Historical bug 02890d4 (AirPods Max 2 live session): a confirming
    /// `0x09` / `PodPeers` ownership report (`local=false`) arriving after an
    /// active remote `0x0E` source report wiped `playing: true` because
    /// `source_at > owner_at` rejected same-owner confirmations.
    ConfirmingOwnershipWipesRemotePlayback,
    /// Historical bug 02890d4 companion invariant: flipping ownership to local
    /// and back to remote without retiring the stale `0x0E` source resurrects
    /// phantom remote playback.
    OwnerFlipResurrectsStalePlayback,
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
        air_session,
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
    for (bug, prop) in [
        (
            Bug::ConfirmingOwnershipWipesRemotePlayback,
            "confirming same owner never wipes active remote playback",
        ),
        (
            Bug::OwnerFlipResurrectsStalePlayback,
            "owner flip retires prior playback so returning without fresh 0x0E stays idle",
        ),
    ] {
        let checker = PodOwnershipModel { bug }.checker().threads(num_cpus()).spawn_bfs().join();
        let path = checker
            .discovery(prop)
            .unwrap_or_else(|| panic!("expected counterexample for {bug:?} on {prop:?}"));
        eprintln!(
            "pod_ownership negative test {bug:?}: caught in {} steps",
            path.into_actions().len()
        );
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct PodOwnershipState {
    ownership_local: Option<(bool, u64)>,
    source: Option<(bool, bool, u64)>,
    now: u64,
    expected_remote_playing: bool,
    wiped_confirmed_remote_playing: bool,
    resurrected_stale_remote_playing: bool,
    steps: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum PodOwnershipAction {
    RemoteMediaStart,
    RemoteStopped,
    ReportOwnership { local: bool },
}

struct PodOwnershipModel {
    bug: Bug,
}

impl Model for PodOwnershipModel {
    type State = PodOwnershipState;
    type Action = PodOwnershipAction;

    fn init_states(&self) -> Vec<Self::State> {
        vec![PodOwnershipState {
            ownership_local: None,
            source: None,
            now: 1,
            expected_remote_playing: false,
            wiped_confirmed_remote_playing: false,
            resurrected_stale_remote_playing: false,
            steps: 0,
        }]
    }

    fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
        if state.steps >= 5 {
            return;
        }
        actions.push(PodOwnershipAction::RemoteMediaStart);
        actions.push(PodOwnershipAction::RemoteStopped);
        actions.push(PodOwnershipAction::ReportOwnership { local: false });
        actions.push(PodOwnershipAction::ReportOwnership { local: true });
    }

    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        use fleetpods::audio::seat::{resolve, Holder};
        use fleetpods::pods::reports::{Accessory, SourceKind};
        let mut next = state.clone();
        next.steps += 1;
        next.now += 10;
        let mut acc = Accessory::new();
        if let Some((local, at)) = next.ownership_local {
            acc.note_ownership(local, MonoMs(at));
        }
        if let Some((local, playing, at)) = next.source {
            acc.note_source(
                local,
                if playing { SourceKind::Media.wire() } else { SourceKind::Inactive.wire() },
                MonoMs(at),
            );
        }
        acc.note_remote_address(peer_addr(), MonoMs(next.now));
        match action {
            PodOwnershipAction::RemoteMediaStart => {
                acc.note_source(false, SourceKind::Media.wire(), MonoMs(next.now));
                next.source = Some((false, true, next.now));
                next.expected_remote_playing = true;
            }
            PodOwnershipAction::RemoteStopped => {
                acc.note_source(false, SourceKind::Inactive.wire(), MonoMs(next.now));
                next.source = Some((false, false, next.now));
                next.expected_remote_playing = false;
            }
            PodOwnershipAction::ReportOwnership { local } => {
                if self.bug == Bug::OwnerFlipResurrectsStalePlayback {
                    acc.ownership =
                        fleetpods::types::Evidence::Fresh { value: local, at: MonoMs(next.now) };
                } else {
                    acc.note_ownership(local, MonoMs(next.now));
                }
                next.ownership_local = Some((local, next.now));
                if local {
                    next.expected_remote_playing = false;
                    if self.bug != Bug::OwnerFlipResurrectsStalePlayback {
                        next.source = None;
                    }
                }
            }
        }
        let resolved_playing = if self.bug == Bug::ConfirmingOwnershipWipesRemotePlayback {
            matches!(
                (acc.source.as_fresh(), acc.source.at(), acc.ownership.at()),
                (Some(s), Some(sa), Some(oa)) if !s.local && s.kind.is_playing() && sa > oa
            ) || matches!(
                (acc.source.as_fresh(), acc.ownership.as_fresh()),
                (Some(s), None) if !s.local && s.kind.is_playing()
            )
        } else {
            matches!(
                resolve(&acc.ownership, &acc.source, &acc.remote_address, None, None, false, false)
                    .holder,
                Holder::Remote { playing: true, .. }
            )
        };
        if next.expected_remote_playing && !resolved_playing {
            next.wiped_confirmed_remote_playing = true;
        }
        if !next.expected_remote_playing && resolved_playing {
            next.resurrected_stale_remote_playing = true;
        }
        Some(next)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::<Self>::always(
                "confirming same owner never wipes active remote playback",
                |_, s| !s.wiped_confirmed_remote_playing,
            ),
            Property::<Self>::always(
                "owner flip retires prior playback so returning without fresh 0x0E stays idle",
                |_, s| !s.resurrected_stale_remote_playing,
            ),
        ]
    }
}

#[test]
fn production_pod_ownership_preserves_confirmed_playback_and_retires_on_flip() {
    let checker =
        PodOwnershipModel { bug: Bug::None }.checker().threads(num_cpus()).spawn_bfs().join();
    checker.assert_properties();
    eprintln!(
        "pod_ownership: verified {} unique states ({} total)",
        checker.unique_state_count(),
        checker.state_count()
    );
}

fn num_cpus() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}
