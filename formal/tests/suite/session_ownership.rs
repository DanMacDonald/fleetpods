use fleetpods::audio::seat::{resolve, Holder};
use fleetpods::daemon::formal_reopen::{ReopenHold, OUTSIDE_PLAYING_HOLD_MS, REOPEN_HOLD_MS};
use fleetpods::fleet::roster::{Ingest, Peers, RosterReport};
use fleetpods::fleet::roster_air::RosterFlag;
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

fn peer_addr() -> fleetpods::types::Address {
    super::addr([0x22, 0x22, 0x22, 0x22, 0x22, 0x02])
}

impl Model for SessionOwnershipModel {
    type State = OwnershipState;
    type Action = OwnershipAction;

    fn init_states(&self) -> Vec<Self::State> {
        vec![OwnershipState { now: MonoMs(1_000), unix: UnixMs(10_000), ..Default::default() }]
    }

    fn actions(&self, s: &Self::State, actions: &mut Vec<Self::Action>) {
        if s.steps >= 5 {
            return;
        }
        if !s.hold.is_displaced() {
            actions.extend([
                OwnershipAction::MarkDisplaced { outside_playing: true },
                OwnershipAction::MarkDisplaced { outside_playing: false },
            ]);
        } else {
            actions.extend([OwnershipAction::ClearDisplacement, OwnershipAction::ClearSlotLoss]);
        }
        actions.push(if s.owner_waiting {
            OwnershipAction::OwnerLanded
        } else {
            OwnershipAction::WaitForOwner
        });
        actions.extend([
            OwnershipAction::TryPassiveReopen,
            OwnershipAction::TryInputClaim,
            OwnershipAction::DeliverAirIntent { session: 1, seq: s.last_seq + 1, sent_delta: 500 },
        ]);
        if s.last_seq > 0 {
            actions.extend([
                OwnershipAction::DeliverAirIntent { session: 1, seq: s.last_seq, sent_delta: 0 },
                OwnershipAction::DeliverAirIntent { session: 2, seq: 1, sent_delta: 0 },
            ]);
        }
        actions.extend([
            OwnershipAction::Tick(REOPEN_HOLD_MS / 2),
            OwnershipAction::Tick(OUTSIDE_PLAYING_HOLD_MS),
        ]);
    }

    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut next = state.clone();
        next.steps += 1;
        match action {
            OwnershipAction::MarkDisplaced { outside_playing } => {
                let until =
                    outside_playing.then(|| next.now.saturating_add(OUTSIDE_PLAYING_HOLD_MS));
                next.hold.mark_displaced(until);
                next.hold.hold_slot(next.now.saturating_add(5_000));
                next.displaced_until = until;
            }
            OwnershipAction::ClearDisplacement => {
                next.hold.clear_displacement();
                next.displaced_until = None;
            }
            OwnershipAction::ClearSlotLoss => {
                next.hold.clear_slot_loss();
                next.displaced_until = None;
                next.slot_loss_not_cleared |=
                    next.hold.is_displaced() || next.hold.slot_until().is_some();
            }
            OwnershipAction::WaitForOwner => {
                next.hold.wait_for_owner();
                (next.owner_waiting, next.owner_grace_started_at) = (true, None);
            }
            OwnershipAction::OwnerLanded => {
                next.hold.owner_landed();
                (next.owner_waiting, next.owner_grace_started_at) = (false, None);
            }
            OwnershipAction::TryPassiveReopen => {
                let was_displaced = next.hold.is_displaced();
                let grace_active = next.owner_waiting && {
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
                    next.passive_opened_while_displaced |= was_displaced;
                    next.passive_opened_during_owner_grace |= grace_active;
                    if next.owner_waiting && !grace_active {
                        (next.owner_waiting, next.owner_grace_started_at) = (false, None);
                    }
                }
            }
            OwnershipAction::TryInputClaim => {
                let active = next.displaced_until.is_some_and(|u| next.now.0 < u.0);
                let blocked = self.bug != Bug::InputClaimStealsFromPlayingAppleDevice
                    && next.hold.outside_playing_blocks_input(next.now);
                next.input_stole_from_outside_player |= !blocked && active;
            }
            OwnershipAction::DeliverAirIntent { session, seq, sent_delta } => {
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
                        next.replayed_intent_triggered_step_back = true;
                    } else {
                        (next.last_sent, next.last_session, next.last_seq) = (sent, session, seq);
                        next.unix = next.unix.max(sent);
                    }
                }
            }
            OwnershipAction::Tick(ms) => {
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
        vec![PodOwnershipState { now: 1, ..Default::default() }]
    }

    fn actions(&self, s: &Self::State, actions: &mut Vec<Self::Action>) {
        if s.steps < 5 {
            actions.extend([
                PodOwnershipAction::RemoteMediaStart,
                PodOwnershipAction::RemoteStopped,
                PodOwnershipAction::ReportOwnership { local: false },
                PodOwnershipAction::ReportOwnership { local: true },
            ]);
        }
    }

    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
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
                (next.source, next.expected_remote_playing) = (Some((false, true, next.now)), true);
            }
            PodOwnershipAction::RemoteStopped => {
                acc.note_source(false, SourceKind::Inactive.wire(), MonoMs(next.now));
                (next.source, next.expected_remote_playing) =
                    (Some((false, false, next.now)), false);
            }
            PodOwnershipAction::ReportOwnership { local } => {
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
                resolve(&acc.ownership, &acc.source, &acc.remote_address, None, None, false, false)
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
