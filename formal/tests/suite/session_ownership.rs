use fleetpods::audio::seat::{Holder, Inputs};
use fleetpods::daemon::formal_reopen::{ReopenHold, OUTSIDE_PLAYING_HOLD_MS, REOPEN_HOLD_MS};
use fleetpods::daemon::Displacement;
use fleetpods::fleet::roster::{Ingest, Peers, RosterFlag, RosterReport};
use fleetpods::pods::reports::{Accessory, SourceKind};
use fleetpods::types::{Clock, Evidence, MonoMs, UnixMs};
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
struct SessionOwnershipModel(Bug);
fn peer_addr() -> fleetpods::types::Address {
    super::addr([0x22, 0x22, 0x22, 0x22, 0x22, 0x02])
}
impl Model for SessionOwnershipModel {
    type State = OwnershipState;
    type Action = Act;
    fn init_states(&self) -> Vec<Self::State> {
        vec![OwnershipState { now: MonoMs(1_000), unix: UnixMs(10_000), ..Default::default() }]
    }
    fn actions(&self, s: &Self::State, out: &mut Vec<Self::Action>) {
        if s.steps >= 5 {
            return;
        }
        if !s.hold.is_displaced() {
            out.extend([Act::MarkDisplaced(true), Act::MarkDisplaced(false)]);
        } else {
            out.extend([Act::ClearDisplacement, Act::ClearSlotLoss]);
        }
        out.extend([
            if s.owner_waiting { Act::OwnerLanded } else { Act::WaitForOwner },
            Act::TryPassiveReopen,
            Act::TryInputClaim,
            Act::DeliverAirIntent { session: 1, seq: s.last_seq + 1, sent_delta: 500 },
        ]);
        if s.last_seq > 0 {
            out.extend([
                Act::DeliverAirIntent { session: 1, seq: s.last_seq, sent_delta: 0 },
                Act::DeliverAirIntent { session: 2, seq: 1, sent_delta: 0 },
            ]);
        }
        out.extend([Act::Tick(REOPEN_HOLD_MS / 2), Act::Tick(OUTSIDE_PLAYING_HOLD_MS)]);
    }
    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut s = state.clone();
        s.steps += 1;
        match action {
            Act::MarkDisplaced(outside) => {
                let until = outside.then(|| s.now.saturating_add(OUTSIDE_PLAYING_HOLD_MS));
                s.hold.mark_displaced(
                    until.map_or(Displacement::PassiveOnly, Displacement::BlockInputUntil),
                );
                s.hold.hold_slot(s.now.saturating_add(5_000));
                s.displaced_until = until;
            }
            Act::ClearDisplacement => {
                s.hold.clear_displacement();
                s.displaced_until = None;
            }
            Act::ClearSlotLoss => {
                s.hold.clear_slot_loss();
                s.displaced_until = None;
                s.slot_not_cleared |= s.hold.is_displaced() || s.hold.slot_until().is_some();
            }
            Act::WaitForOwner => {
                s.hold.wait_for_owner();
                (s.owner_waiting, s.owner_grace_started_at) = (true, None);
            }
            Act::OwnerLanded => {
                s.hold.owner_landed();
                (s.owner_waiting, s.owner_grace_started_at) = (false, None);
            }
            Act::TryPassiveReopen => {
                let displaced = s.hold.is_displaced();
                let grace = s.owner_waiting && {
                    let start = *s.owner_grace_started_at.get_or_insert(s.now);
                    s.now.0 < start.saturating_add(REOPEN_HOLD_MS).0
                };
                let blocked = match self.0 {
                    Bug::DisplacementAllowsPassiveReopen => {
                        let _ = s.hold.passive_blocked(s.now);
                        false
                    }
                    Bug::OwnerFirstNoGrace => displaced,
                    _ => s.hold.passive_blocked(s.now),
                };
                if !blocked {
                    s.passive_while_displaced |= displaced;
                    s.passive_during_grace |= grace;
                    if s.owner_waiting && !grace {
                        (s.owner_waiting, s.owner_grace_started_at) = (false, None);
                    }
                }
            }
            Act::TryInputClaim => {
                let active = s.displaced_until.is_some_and(|u| s.now.0 < u.0);
                let blocked = self.0 != Bug::InputClaimStealsFromPlayingAppleDevice
                    && s.hold.outside_playing_blocks_input(s.now);
                s.stole_outside_player |= !blocked && active;
            }
            Act::DeliverAirIntent { session, seq, sent_delta } => {
                let sent = UnixMs((s.unix.0 as i64 + sent_delta).max(1) as u64);
                let replay = s.last_sent.0 > 0
                    && (sent <= s.last_sent || (session == s.last_session && seq <= s.last_seq));
                let mut air_session = [0u8; 16];
                air_session[0] = session;
                let report = RosterReport {
                    reporter_address: peer_addr(),
                    accessory: super::accessory(),
                    seq,
                    at: s.now,
                    sent,
                    peers: vec![peer_addr()],
                    audio_source: Some(peer_addr()),
                    flag: RosterFlag::Intent,
                    air_session,
                };
                let ingest = if self.0 == Bug::ReplayIntentDoubleStepBack {
                    Ingest::Stored
                } else {
                    s.peers.ingest_air(report, Some(super::accessory()))
                };
                if ingest == Ingest::Stored {
                    if replay {
                        s.replayed_step_back = true;
                    } else {
                        (s.last_sent, s.last_session, s.last_seq) = (sent, session, seq);
                        s.unix = s.unix.max(sent);
                    }
                }
            }
            Act::Tick(ms) => {
                s.now = s.now.saturating_add(ms);
                s.unix = UnixMs(s.unix.0.saturating_add(ms));
                let _ = s.peers.fresh(Clock { mono: s.now, unix: s.unix }, super::accessory());
            }
        }
        Some(s)
    }
    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            prop!("displacement always blocks passive reopen", |s| !s.passive_while_displaced),
            prop!(
                "outside playing Apple device blocks automatic input claims during hold window",
                |s| !s.stole_outside_player
            ),
            prop!("owner-first hold blocks passive reopen for REOPEN_HOLD_MS", |s| {
                !s.passive_during_grace
            }),
            prop!("BLE roster watermark rejects replayed fleet intents", |s| !s.replayed_step_back),
            prop!("clear_slot_loss clears both displacement and slot hold", |s| !s
                .slot_not_cleared),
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
struct PodOwnershipModel(Bug);
impl Model for PodOwnershipModel {
    type State = PodOwnershipState;
    type Action = PodAct;
    fn init_states(&self) -> Vec<Self::State> {
        vec![PodOwnershipState { now: 1, ..Default::default() }]
    }
    fn actions(&self, s: &Self::State, out: &mut Vec<Self::Action>) {
        if s.steps < 5 {
            out.extend([
                PodAct::RemoteMediaStart,
                PodAct::RemoteStopped,
                PodAct::ReportOwnership(false),
                PodAct::ReportOwnership(true),
            ]);
        }
    }
    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut s = state.clone();
        s.steps += 1;
        s.now += 10;
        let mut acc = Accessory::default();
        if let Some((local, at)) = s.ownership_local {
            acc.note_ownership(local, MonoMs(at));
        }
        if let Some((local, playing, at)) = s.source {
            let kind = if playing { SourceKind::Media } else { SourceKind::Inactive };
            acc.note_source(local, kind.wire(), MonoMs(at));
        }
        acc.remote_address = Evidence::fresh(peer_addr(), MonoMs(s.now));
        match action {
            PodAct::RemoteMediaStart | PodAct::RemoteStopped => {
                let playing = matches!(action, PodAct::RemoteMediaStart);
                let kind = if playing { SourceKind::Media } else { SourceKind::Inactive };
                acc.note_source(false, kind.wire(), MonoMs(s.now));
                (s.source, s.expected_remote_playing) = (Some((false, playing, s.now)), playing);
            }
            PodAct::ReportOwnership(local) => {
                if self.0 == Bug::OwnerFlipResurrectsStalePlayback {
                    acc.ownership = Evidence::Fresh { value: local, at: MonoMs(s.now) };
                } else {
                    acc.note_ownership(local, MonoMs(s.now));
                }
                s.ownership_local = Some((local, s.now));
                if local {
                    s.expected_remote_playing = false;
                    if self.0 != Bug::OwnerFlipResurrectsStalePlayback {
                        s.source = None;
                    }
                }
            }
        }
        let resolved = if self.0 == Bug::ConfirmingOwnershipWipesRemotePlayback {
            matches!((acc.source.as_fresh(), acc.source.at(), acc.ownership.at()), (Some(r), Some(sa), Some(oa)) if !r.local && r.kind.is_playing() && sa > oa)
                || matches!((acc.source.as_fresh(), acc.ownership.as_fresh()), (Some(r), None) if !r.local && r.kind.is_playing())
        } else {
            matches!(
                fleetpods::audio::seat::resolve(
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
        s.wiped_confirmed_remote_playing |= s.expected_remote_playing && !resolved;
        s.resurrected_stale_remote_playing |= !s.expected_remote_playing && resolved;
        Some(s)
    }
    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            prop!("confirming same owner never wipes active remote playback", |s| {
                !s.wiped_confirmed_remote_playing
            }),
            prop!(
                "owner flip retires prior playback so returning without fresh 0x0E stays idle",
                |s| !s.resurrected_stale_remote_playing
            ),
        ]
    }
}
suite_tests!(
    "session_ownership",
    SessionOwnershipModel,
    [
        (Bug::DisplacementAllowsPassiveReopen, "displacement always blocks passive reopen"),
        (
            Bug::InputClaimStealsFromPlayingAppleDevice,
            "outside playing Apple device blocks automatic input claims during hold window",
        ),
        (Bug::OwnerFirstNoGrace, "owner-first hold blocks passive reopen for REOPEN_HOLD_MS"),
        (Bug::ReplayIntentDoubleStepBack, "BLE roster watermark rejects replayed fleet intents"),
    ]
);
mod pod_ownership {
    use super::{Bug, PodOwnershipModel};
    suite_tests!(
        "pod_ownership",
        PodOwnershipModel,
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
    );
}
