use fleetpods::audio::seat::{Holder, Inputs, Seat};
use fleetpods::daemon::formal_reopen::{ReopenHold, OUTSIDE_PLAYING_HOLD_MS, REOPEN_HOLD_MS};
use fleetpods::fleet::roster::{Ingest, Peers, RosterFlag, RosterReport};
use fleetpods::pods::reports::{Accessory, SourceKind};
use fleetpods::types::{Clock, Evidence, HostId, MonoMs, SessionId, UnixMs};
use stateright::{Model, Property};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bug {
    None,
    DisplacementAllowsPassiveReopen,
    InputClaimStealsFromPlayingAppleDevice,
    OwnerFirstNoGrace,
    ReplayIntentDoubleStepBack,
    ConfirmingOwnershipWipesRemotePlayback,
    OwnerFlipResurrectsStalePlayback,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct OwnershipState {
    hold: ReopenHold,
    peers: Peers,
    now: MonoMs,
    unix: UnixMs,
    displaced_until: Option<MonoMs>,
    owner_grace_started_at: Option<MonoMs>,
    owner_waiting: bool,
    last_sent: UnixMs,
    last_session: u8,
    last_seq: u64,
    passive_while_displaced: bool,
    stole_outside_player: bool,
    passive_during_grace: bool,
    replayed_step_back: bool,
    slot_not_cleared: bool,
    steps: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Act {
    MarkDisplaced(bool),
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

fn peer_addr() -> fleetpods::types::Address {
    super::addr([0x22, 0x22, 0x22, 0x22, 0x22, 0x02])
}

impl Model for SessionOwnershipModel {
    type State = OwnershipState;
    type Action = Act;

    fn init_states(&self) -> Vec<Self::State> {
        vec![OwnershipState { now: MonoMs(1_000), unix: UnixMs(10_000), ..Default::default() }]
    }

    fn actions(&self, s: &Self::State, actions: &mut Vec<Self::Action>) {
        if s.steps >= 5 {
            return;
        }
        if !s.hold.is_displaced() {
            actions.extend([Act::MarkDisplaced(true), Act::MarkDisplaced(false)]);
        } else {
            actions.extend([Act::ClearDisplacement, Act::ClearSlotLoss]);
        }
        actions.push(if s.owner_waiting { Act::OwnerLanded } else { Act::WaitForOwner });
        actions.extend([
            Act::TryPassiveReopen,
            Act::TryInputClaim,
            Act::DeliverAirIntent { session: 1, seq: s.last_seq + 1, sent_delta: 500 },
        ]);
        if s.last_seq > 0 {
            actions.extend([
                Act::DeliverAirIntent { session: 1, seq: s.last_seq, sent_delta: 0 },
                Act::DeliverAirIntent { session: 2, seq: 1, sent_delta: 0 },
            ]);
        }
        actions.extend([Act::Tick(REOPEN_HOLD_MS / 2), Act::Tick(OUTSIDE_PLAYING_HOLD_MS)]);
    }

    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut next = state.clone();
        next.steps += 1;
        match action {
            Act::MarkDisplaced(outside_playing) => {
                let until =
                    outside_playing.then(|| next.now.saturating_add(OUTSIDE_PLAYING_HOLD_MS));
                next.hold.mark_displaced(until);
                next.hold.hold_slot(next.now.saturating_add(5_000));
                next.displaced_until = until;
            }
            Act::ClearDisplacement => {
                next.hold.clear_displacement();
                next.displaced_until = None;
            }
            Act::ClearSlotLoss => {
                next.hold.clear_slot_loss();
                next.displaced_until = None;
                next.slot_not_cleared |=
                    next.hold.is_displaced() || next.hold.slot_until().is_some();
            }
            Act::WaitForOwner => {
                next.hold.wait_for_owner();
                (next.owner_waiting, next.owner_grace_started_at) = (true, None);
            }
            Act::OwnerLanded => {
                next.hold.owner_landed();
                (next.owner_waiting, next.owner_grace_started_at) = (false, None);
            }
            Act::TryPassiveReopen => {
                let was_displaced = next.hold.is_displaced();
                let grace = next.owner_waiting && {
                    let start = *next.owner_grace_started_at.get_or_insert(next.now);
                    next.now.0 < start.saturating_add(REOPEN_HOLD_MS).0
                };
                let blocked = match self.bug {
                    Bug::DisplacementAllowsPassiveReopen => {
                        let _ = next.hold.passive_blocked(next.now);
                        false
                    }
                    Bug::OwnerFirstNoGrace => was_displaced,
                    _ => next.hold.passive_blocked(next.now),
                };
                if !blocked {
                    next.passive_while_displaced |= was_displaced;
                    next.passive_during_grace |= grace;
                    if next.owner_waiting && !grace {
                        (next.owner_waiting, next.owner_grace_started_at) = (false, None);
                    }
                }
            }
            Act::TryInputClaim => {
                let active = next.displaced_until.is_some_and(|u| next.now.0 < u.0);
                let blocked = self.bug != Bug::InputClaimStealsFromPlayingAppleDevice
                    && next.hold.outside_playing_blocks_input(next.now);
                next.stole_outside_player |= !blocked && active;
            }
            Act::DeliverAirIntent { session, seq, sent_delta } => {
                let sent = UnixMs((next.unix.0 as i64 + sent_delta).max(1) as u64);
                let is_replay = next.last_sent.0 > 0
                    && (sent <= next.last_sent
                        || (session == next.last_session && seq <= next.last_seq));
                let mut air_session = [0u8; 16];
                air_session[0] = session;
                let report = RosterReport {
                    reporter: HostId::new([0x22; 16]),
                    reporter_address: peer_addr(),
                    accessory: super::accessory(),
                    session: SessionId(u64::from(session)),
                    seq,
                    at: next.now,
                    sent,
                    peers: vec![peer_addr()],
                    audio_source: Some(peer_addr()),
                    flag: RosterFlag::Intent,
                    air_session,
                    last_use: sent,
                };
                let ingest = if self.bug == Bug::ReplayIntentDoubleStepBack {
                    Ingest::Stored
                } else {
                    next.peers.ingest_air(report, Some(super::accessory()))
                };
                if ingest == Ingest::Stored {
                    if is_replay {
                        next.replayed_step_back = true;
                    } else {
                        (next.last_sent, next.last_session, next.last_seq) = (sent, session, seq);
                        next.unix = next.unix.max(sent);
                    }
                }
            }
            Act::Tick(ms) => {
                next.now = next.now.saturating_add(ms);
                next.unix = UnixMs(next.unix.0.saturating_add(ms));
                let _ =
                    next.peers.fresh(Clock { mono: next.now, unix: next.unix }, super::accessory());
            }
        }
        Some(next)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            prop!("displacement always blocks passive reopen", |s| !s.passive_while_displaced),
            prop!(
                "outside playing Apple device blocks automatic input claims during hold window",
                |s| !s.stole_outside_player,
            ),
            prop!("owner-first hold blocks passive reopen for REOPEN_HOLD_MS", |s| {
                !s.passive_during_grace
            }),
            prop!("BLE roster watermark rejects replayed fleet intents", |s| {
                !s.replayed_step_back
            }),
            prop!("clear_slot_loss clears both displacement and slot hold", |s| {
                !s.slot_not_cleared
            }),
        ]
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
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
enum PodAct {
    RemoteMediaStart,
    RemoteStopped,
    ReportOwnership(bool),
}

struct PodOwnershipModel {
    bug: Bug,
}

impl Model for PodOwnershipModel {
    type State = PodOwnershipState;
    type Action = PodAct;

    fn init_states(&self) -> Vec<Self::State> {
        vec![PodOwnershipState { now: 1, ..Default::default() }]
    }

    fn actions(&self, s: &Self::State, actions: &mut Vec<Self::Action>) {
        if s.steps < 5 {
            actions.extend([
                PodAct::RemoteMediaStart,
                PodAct::RemoteStopped,
                PodAct::ReportOwnership(false),
                PodAct::ReportOwnership(true),
            ]);
        }
    }

    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut next = state.clone();
        next.steps += 1;
        next.now += 10;
        let mut acc = Accessory::default();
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
        acc.remote_address = Evidence::fresh(peer_addr(), MonoMs(next.now));
        match action {
            PodAct::RemoteMediaStart => {
                acc.note_source(false, SourceKind::Media.wire(), MonoMs(next.now));
                (next.source, next.expected_remote_playing) = (Some((false, true, next.now)), true);
            }
            PodAct::RemoteStopped => {
                acc.note_source(false, SourceKind::Inactive.wire(), MonoMs(next.now));
                (next.source, next.expected_remote_playing) =
                    (Some((false, false, next.now)), false);
            }
            PodAct::ReportOwnership(local) => {
                if self.bug == Bug::OwnerFlipResurrectsStalePlayback {
                    acc.ownership = Evidence::Fresh { value: local, at: MonoMs(next.now) };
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
            matches!((acc.source.as_fresh(), acc.source.at(), acc.ownership.at()), (Some(s), Some(sa), Some(oa)) if !s.local && s.kind.is_playing() && sa > oa)
                || matches!((acc.source.as_fresh(), acc.ownership.as_fresh()), (Some(s), None) if !s.local && s.kind.is_playing())
        } else {
            matches!(
                Seat::default()
                    .resolve(
                        Inputs {
                            ownership: &acc.ownership,
                            source_report: &acc.source,
                            remote: &acc.remote_address,
                            fleet: None,
                            local_address: None,
                            local_playing: false,
                            routed_here: false,
                            observed_local: None,
                            playback_blocked: false,
                        },
                        &|_| None,
                    )
                    .holder,
                Holder::Remote { playing: true, .. }
            )
        };
        next.wiped_confirmed_remote_playing |= next.expected_remote_playing && !resolved_playing;
        next.resurrected_stale_remote_playing |= !next.expected_remote_playing && resolved_playing;
        Some(next)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            prop!("confirming same owner never wipes active remote playback", |s| {
                !s.wiped_confirmed_remote_playing
            }),
            prop!(
                "owner flip retires prior playback so returning without fresh 0x0E stays idle",
                |s| !s.resurrected_stale_remote_playing,
            ),
        ]
    }
}

#[test]
fn production_session_ownership_satisfies_all_invariants() {
    super::verify("session_ownership", SessionOwnershipModel { bug: Bug::None });
}

#[test]
fn production_pod_ownership_preserves_confirmed_playback_and_retires_on_flip() {
    super::verify("pod_ownership", PodOwnershipModel { bug: Bug::None });
}

#[test]
fn replays_historical_session_ownership_bugs_and_catches_each_one() {
    super::replay(
        "session_ownership",
        [
            (Bug::DisplacementAllowsPassiveReopen, "displacement always blocks passive reopen"),
            (
                Bug::InputClaimStealsFromPlayingAppleDevice,
                "outside playing Apple device blocks automatic input claims during hold window",
            ),
            (Bug::OwnerFirstNoGrace, "owner-first hold blocks passive reopen for REOPEN_HOLD_MS"),
            (
                Bug::ReplayIntentDoubleStepBack,
                "BLE roster watermark rejects replayed fleet intents",
            ),
        ]
        .map(|(b, p)| (b, p, SessionOwnershipModel { bug: b })),
    );
    super::replay(
        "pod_ownership",
        [
            (
                Bug::ConfirmingOwnershipWipesRemotePlayback,
                "confirming same owner never wipes active remote playback",
            ),
            (
                Bug::OwnerFlipResurrectsStalePlayback,
                "owner flip retires prior playback so returning without fresh 0x0E stays idle",
            ),
        ]
        .map(|(b, p)| (b, p, PodOwnershipModel { bug: b })),
    );
}
