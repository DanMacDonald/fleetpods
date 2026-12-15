use fleetpods::daemon::formal_reopen::{ReopenHold, SLOT_HOLD_MS};
use fleetpods::daemon::Displacement;
use fleetpods::fleet::activity::Preference;
use fleetpods::pods::air::BleLinkState;
use fleetpods::pods::link::{Advance, Connection, Stage};
use fleetpods::types::{MonoMs, UnixMs};
use stateright::{Model, Property};
const FLEET: [u8; 16] = [7; 16];
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bug {
    None,
    FreeSlotDropsDisplacement,
    ActivityMutatesPrefWhileBusy,
    RejoinOnIdleAppleBle,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct ReconnectState {
    a_conn: Connection,
    a_hold: ReopenHold,
    a_pref: Preference,
    a_pending_rejoin: Option<(MonoMs, Option<MonoMs>)>,
    a_admitting: bool,
    b_conn: Connection,
    b_hold: ReopenHold,
    b_pref: Preference,
    peer_reconnect_sent: bool,
    ble: Option<(BleLinkState, MonoMs)>,
    now: MonoMs,
    unix: UnixMs,
    steps: u8,
    peer_rejoined_passively: bool,
    rejoined_on_non_streaming: bool,
    activity_superseded_busy: bool,
    stranded_releasing: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Act {
    BeginReconnectA,
    DeliverPeerReconnectToB,
    DropLinkA,
    BleAd(u8),
    ActivityOnAWhileBusy,
    TryPassiveReconnectB,
    CancelByUserPlayA,
    Tick(u64),
}
struct AppleReconnectModel(Bug);
impl Model for AppleReconnectModel {
    type State = ReconnectState;
    type Action = Act;
    fn init_states(&self) -> Vec<Self::State> {
        let (now, unix, acc) = (MonoMs(1_000), UnixMs(10_000), super::accessory());
        let mut pref = Preference::default();
        pref.note_local(FLEET, acc, super::host(2), unix);
        vec![ReconnectState {
            a_conn: super::ready_conn(now),
            a_pref: pref.clone(),
            b_conn: super::ready_conn(now),
            b_pref: pref,
            now,
            unix,
            ..Default::default()
        }]
    }
    fn actions(&self, s: &Self::State, out: &mut Vec<Self::Action>) {
        if s.steps >= 7 {
            return;
        }
        if s.a_conn.stage() == Stage::Ready && !s.a_conn.apple_reconnect() {
            out.push(Act::BeginReconnectA);
            if !s.a_admitting {
                out.push(Act::ActivityOnAWhileBusy);
            }
        }
        if s.peer_reconnect_sent && s.b_conn.stage() == Stage::Ready {
            out.push(Act::DeliverPeerReconnectToB);
        }
        if s.a_conn.apple_reconnect() && s.b_conn.stage() != Stage::Ready {
            out.push(Act::DropLinkA);
        }
        if s.a_conn.apple_reconnect() || s.a_pending_rejoin.is_some() {
            out.push(Act::CancelByUserPlayA);
        }
        if s.a_pending_rejoin.is_some() {
            out.extend([Act::BleAd(0), Act::BleAd(4), Act::BleAd(5)]);
        }
        if s.b_conn.stage() != Stage::Ready {
            out.push(Act::TryPassiveReconnectB);
        }
        out.extend([Act::Tick(2_500), Act::Tick(SLOT_HOLD_MS + 1_000)]);
    }
    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut s = state.clone();
        let (acc, host_a, host_b) = (super::accessory(), super::host(1), super::host(2));
        s.steps += 1;
        match action {
            Act::BeginReconnectA => {
                s.unix = UnixMs(s.unix.0 + 100);
                if s.a_conn.begin_apple_reconnect(s.now).is_ok() {
                    s.a_pref.note_local(FLEET, acc, host_a, s.unix);
                    if let Some(rec) = s.a_pref.record(FLEET, acc) {
                        s.b_pref.merge_record(rec);
                    }
                    let peers_left = s.b_conn.stage() != Stage::Ready;
                    if s.a_conn.advance_reconnect(s.now, true, peers_left) == Advance::SendRequests
                    {
                        s.peer_reconnect_sent = true;
                    }
                }
            }
            Act::DeliverPeerReconnectToB => {
                s.peer_reconnect_sent = false;
                let gen = s.b_conn.generation;
                s.b_conn.note_socket(false, gen);
                s.b_conn.bluez = Some(false);
                s.b_conn.wait_for_request();
                s.b_hold.hold_slot(s.now.saturating_add(SLOT_HOLD_MS));
                if self.0 != Bug::FreeSlotDropsDisplacement {
                    s.b_hold.mark_displaced(Displacement::BlockInputForever);
                }
                s.unix = UnixMs(s.unix.0 + 50);
                s.b_pref.note_local(FLEET, acc, host_b, s.unix);
            }
            Act::DropLinkA => {
                let peers_left = s.b_conn.stage() != Stage::Ready;
                if s.a_conn.advance_reconnect(s.now, true, peers_left) == Advance::DropLink {
                    let gen = s.a_conn.generation;
                    s.a_conn.note_socket(false, gen);
                    s.a_conn.bluez = Some(false);
                    if s.a_conn.advance_reconnect(s.now, true, peers_left) == Advance::Done {
                        s.a_hold.mark_displaced(Displacement::BlockInputForever);
                        s.a_pending_rejoin = Some((s.now, None));
                    }
                }
            }
            Act::BleAd(raw) => s.ble = Some((BleLinkState::from_raw(raw), s.now)),
            Act::ActivityOnAWhileBusy => {
                s.a_admitting = true;
                let before = s.a_pref.record(FLEET, acc).map(|r| r.owner);
                s.unix = UnixMs(s.unix.0 + 100);
                if self.0 == Bug::ActivityMutatesPrefWhileBusy {
                    s.a_pref.note_local(FLEET, acc, host_a, s.unix);
                }
                let after = s.a_pref.record(FLEET, acc).map(|r| r.owner);
                s.activity_superseded_busy |= before == Some(host_b) && after == Some(host_a);
            }
            Act::TryPassiveReconnectB => {
                s.b_pref.observe_availability(true, s.now);
                let pref_ok = s.b_pref.record(FLEET, acc).is_none_or(|r| r.owner == host_b);
                let wake = s
                    .b_pref
                    .record(FLEET, acc)
                    .is_some_and(|r| s.b_pref.take_wake(r, host_b, s.now));
                s.peer_rejoined_passively |= pref_ok && wake && !s.b_hold.passive_blocked(s.now);
            }
            Act::CancelByUserPlayA => {
                s.a_pending_rejoin = None;
                s.a_conn.cancel_apple_reconnect();
                s.a_hold.clear_displacement();
                s.stranded_releasing |=
                    s.a_conn.stage() == Stage::Interrupted || s.a_conn.apple_reconnect();
            }
            Act::Tick(ms) => {
                s.now = s.now.saturating_add(ms);
                s.unix = UnixMs(s.unix.0 + ms);
                s.b_pref.observe_availability(true, s.now);
            }
        }
        if let Some((dropped_at, mut seen_at)) = s.a_pending_rejoin {
            let fresh = s.ble.is_some_and(|(_, at)| {
                at.0 > dropped_at.saturating_add(2_000).0 && s.now.saturating_since(at) < 20_000
            });
            let ble_ok = s.ble.is_some_and(|(st, _)| {
                if self.0 == Bug::RejoinOnIdleAppleBle {
                    st.indicates_connection()
                } else {
                    st.streaming()
                }
            });
            if !fresh || !ble_ok {
                s.a_pending_rejoin = Some((dropped_at, None));
            } else {
                let first = *seen_at.get_or_insert(s.now);
                s.a_pending_rejoin = Some((dropped_at, Some(first)));
                if s.now.saturating_since(first) >= 2_500 {
                    s.rejoined_on_non_streaming |= !s.ble.is_some_and(|(st, _)| st.streaming());
                    s.a_pending_rejoin = None;
                    let _ = s.a_conn.claim(s.now);
                }
            }
        }
        Some(s)
    }
    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            prop!("peer kicked by free_slot never passively reconnects after slot hold", |s| {
                !s.peer_rejoined_passively
            }),
            prop!(
                "silent rejoin only opens on active Apple streaming past drop-guard and settle",
                |s| !s.rejoined_on_non_streaming
            ),
            prop!("activity while routing/reconnect busy never supersedes preference", |s| {
                !s.activity_superseded_busy
            }),
            prop!("cancelling Apple reconnect never strands releasing state", |s| {
                !s.stranded_releasing
            }),
        ]
    }
}
suite_tests!(
    "apple_reconnect",
    AppleReconnectModel,
    [
        (
            Bug::FreeSlotDropsDisplacement,
            "peer kicked by free_slot never passively reconnects after slot hold",
        ),
        (
            Bug::ActivityMutatesPrefWhileBusy,
            "activity while routing/reconnect busy never supersedes preference",
        ),
        (
            Bug::RejoinOnIdleAppleBle,
            "silent rejoin only opens on active Apple streaming past drop-guard and settle",
        ),
    ]
);
