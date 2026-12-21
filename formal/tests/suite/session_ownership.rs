use super::{accessory, addr, Spec};
use fleetpods::audio::seat::{resolve, Holder, Inputs};
use fleetpods::daemon::formal_reopen::{ReopenHold, OUTSIDE_PLAYING_HOLD_MS, REOPEN_HOLD_MS};
use fleetpods::daemon::Displacement;
use fleetpods::fleet::roster::{Ingest, Peers, RosterFlag, RosterReport};
use fleetpods::pods::reports::{Accessory, SourceKind};
use fleetpods::types::{Address, Clock, Evidence, MonoMs, UnixMs};
const P: &[&str] = &[
    "displacement always blocks passive reopen",
    "outside playing Apple device blocks automatic input claims during hold window",
    "owner-first hold blocks passive reopen for REOPEN_HOLD_MS",
    "BLE roster watermark rejects replayed fleet intents",
    "clear_slot_loss clears both displacement and slot hold",
];
const POD_P: &[&str] = &[
    "confirming same owner never wipes active remote playback",
    "owner flip retires prior playback so returning without fresh 0x0E stays idle",
];
bugs! {
    DisplacementAllowsPassiveReopen, InputClaimStealsFromPlayingAppleDevice, OwnerFirstNoGrace,
    ReplayIntentDoubleStepBack, ConfirmingOwnershipWipesRemotePlayback,
    OwnerFlipResurrectsStalePlayback
}
state!(viol OwnershipState {
    hold: ReopenHold, peers: Peers, now: MonoMs, unix: UnixMs,
    displaced_until: Option<MonoMs>, owner_grace_started_at: Option<MonoMs>, owner_waiting: bool,
    last_sent: UnixMs, last_session: u8, last_seq: u64, steps: u8,
});
acts!(Act {
    MarkDisplaced(bool), Clear(bool), SetOwnerWaiting(bool), TryPassiveReopen, TryInputClaim,
    DeliverAirIntent { session: u8, seq: u64, sent_delta: i64 }, Tick(u64),
});
fn peer_addr() -> Address {
    addr([0x22, 0x22, 0x22, 0x22, 0x22, 0x02])
}
impl Spec for Bug {
    type State = OwnershipState;
    type Action = Act;
    const PROPS: &'static [&'static str] = P;
    fn init(self) -> Vec<OwnershipState> {
        vec![OwnershipState { now: MonoMs(1_000), unix: UnixMs(10_000), ..Default::default() }]
    }
    fn actions(self, s: &OwnershipState, out: &mut Vec<Act>) {
        use Act::*;
        if s.steps >= 5 {
            return;
        }
        push_if!(out,
            !s.hold.is_displaced() => [MarkDisplaced(true), MarkDisplaced(false)],
            s.hold.is_displaced() => [Clear(false), Clear(true)],
            s.last_seq > 0 => [
                DeliverAirIntent { session: 1, seq: s.last_seq, sent_delta: 0 },
                DeliverAirIntent { session: 2, seq: 1, sent_delta: 0 },
            ],
        );
        out.extend([SetOwnerWaiting(!s.owner_waiting), TryPassiveReopen, TryInputClaim]);
        out.extend([
            DeliverAirIntent { session: 1, seq: s.last_seq + 1, sent_delta: 500 },
            Tick(REOPEN_HOLD_MS / 2),
            Tick(OUTSIDE_PLAYING_HOLD_MS),
        ]);
    }
    fn step(self, s: &mut OwnershipState, action: Act) -> Option<()> {
        use Act::*;
        s.steps += 1;
        match action {
            MarkDisplaced(outside) => {
                let until = outside.then(|| s.now.saturating_add(OUTSIDE_PLAYING_HOLD_MS));
                s.hold.mark_displaced(
                    until.map_or(Displacement::PassiveOnly, Displacement::BlockInputUntil),
                );
                s.hold.hold_slot(s.now.saturating_add(5_000));
                s.displaced_until = until;
            }
            Clear(slot_loss) => {
                if slot_loss {
                    s.hold.clear_slot_loss();
                    s.viol |= u8::from(s.hold.is_displaced() || s.hold.slot_until().is_some()) << 4;
                } else {
                    s.hold.clear_displacement();
                }
                s.displaced_until = None;
            }
            SetOwnerWaiting(waiting) => {
                if waiting {
                    s.hold.wait_for_owner();
                } else {
                    s.hold.owner_landed();
                }
                (s.owner_waiting, s.owner_grace_started_at) = (waiting, None);
            }
            TryPassiveReopen => {
                let displaced = s.hold.is_displaced();
                let grace = s.owner_waiting && {
                    let start = *s.owner_grace_started_at.get_or_insert(s.now);
                    s.now.0 < start.saturating_add(REOPEN_HOLD_MS).0
                };
                let blocked = match self {
                    Bug::DisplacementAllowsPassiveReopen => {
                        let _ = s.hold.passive_blocked(s.now);
                        false
                    }
                    Bug::OwnerFirstNoGrace => displaced,
                    _ => s.hold.passive_blocked(s.now),
                };
                if !blocked {
                    s.viol |= u8::from(displaced) | (u8::from(grace) << 2);
                    if s.owner_waiting && !grace {
                        (s.owner_waiting, s.owner_grace_started_at) = (false, None);
                    }
                }
            }
            TryInputClaim => {
                let active = s.displaced_until.is_some_and(|u| s.now.0 < u.0);
                let blocked = self != Bug::InputClaimStealsFromPlayingAppleDevice
                    && s.hold.outside_playing_blocks_input(s.now);
                s.viol |= u8::from(!blocked && active) << 1;
            }
            DeliverAirIntent { session, seq, sent_delta } => {
                let sent = UnixMs((s.unix.0 as i64 + sent_delta).max(1) as u64);
                let replay = s.last_sent.0 > 0
                    && (sent <= s.last_sent || (session == s.last_session && seq <= s.last_seq));
                let mut air_session = [0u8; 16];
                air_session[0] = session;
                let (peer, acc) = (peer_addr(), accessory());
                let report = RosterReport {
                    reporter_address: peer,
                    accessory: acc,
                    seq,
                    at: s.now,
                    sent,
                    peers: vec![peer],
                    audio_source: Some(peer),
                    flag: RosterFlag::Intent,
                    air_session,
                };
                if self == Bug::ReplayIntentDoubleStepBack
                    || s.peers.ingest_air(report, Some(acc)) == Ingest::Stored
                {
                    if replay {
                        s.viol |= 8;
                    } else {
                        (s.last_sent, s.last_session, s.last_seq, s.unix) =
                            (sent, session, seq, s.unix.max(sent));
                    }
                }
            }
            Tick(ms) => {
                (s.now, s.unix) = (s.now.saturating_add(ms), UnixMs(s.unix.0.saturating_add(ms)));
                let _ = s.peers.fresh(Clock { mono: s.now, unix: s.unix }, accessory());
            }
        }
        Some(())
    }
}
state!(viol PodOwnershipState {
    ownership_local: Option<(bool, u64)>, source: Option<(bool, bool, u64)>,
    now: u64, expected_remote_playing: bool, steps: u8,
});
acts!(PodAct { RemoteSource(bool), ReportOwnership(bool) });
#[derive(Clone, Copy, Debug)]
struct PodOwnership(Bug);
fn resolve_remote(acc: &Accessory) -> bool {
    let inputs = Inputs {
        ownership: &acc.ownership,
        source_report: &acc.source,
        remote: &acc.remote_address,
        fleet: None,
        local_address: None,
        local_playing: false,
        routed_here: false,
        observed_local: None,
        playback_blocked: false,
    };
    matches!(resolve(inputs, &|_| None).holder, Holder::Remote { playing: true, .. })
}
impl Spec for PodOwnership {
    type State = PodOwnershipState;
    type Action = PodAct;
    const PROPS: &'static [&'static str] = POD_P;
    fn init(self) -> Vec<PodOwnershipState> {
        vec![PodOwnershipState { now: 1, ..Default::default() }]
    }
    fn actions(self, s: &PodOwnershipState, out: &mut Vec<PodAct>) {
        use PodAct::*;
        push_if!(out, s.steps < 5 => [
            RemoteSource(true), RemoteSource(false), ReportOwnership(false), ReportOwnership(true),
        ]);
    }
    fn step(self, s: &mut PodOwnershipState, action: PodAct) -> Option<()> {
        let wire = |p| if p { SourceKind::Media } else { SourceKind::Inactive }.wire();
        (s.steps, s.now) = (s.steps + 1, s.now + 10);
        let mut acc = Accessory::default();
        if let Some((local, at)) = s.ownership_local {
            acc.note_ownership(local, MonoMs(at));
        }
        if let Some((local, playing, at)) = s.source {
            acc.note_source(local, wire(playing), MonoMs(at));
        }
        acc.remote_address = Evidence::fresh(peer_addr(), MonoMs(s.now));
        match action {
            PodAct::RemoteSource(playing) => {
                acc.note_source(false, wire(playing), MonoMs(s.now));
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
            resolve_remote(&acc)
        };
        s.viol |= u8::from(s.expected_remote_playing && !resolved)
            | (u8::from(!s.expected_remote_playing && resolved) << 1);
        Some(())
    }
}
suite_tests!("session_ownership", [
    DisplacementAllowsPassiveReopen => 0, InputClaimStealsFromPlayingAppleDevice => 1,
    OwnerFirstNoGrace => 2, ReplayIntentDoubleStepBack => 3
]);
mod pod_ownership {
    use super::{Bug, PodOwnership, POD_P};
    suite_tests!("pod_ownership", PodOwnership, POD_P, [
        ConfirmingOwnershipWipesRemotePlayback => 0, OwnerFlipResurrectsStalePlayback => 1
    ]);
}
