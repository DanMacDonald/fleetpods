use fleetpods::daemon::formal_reopen::{ReopenHold, SLOT_HOLD_MS};
use fleetpods::fleet::activity::Preference;
use fleetpods::pods::air::BleLinkState;
use fleetpods::pods::link::{Advance, Connection, Stage};
use fleetpods::types::{Address, MonoMs, UnixMs};
use stateright::{Model, Property};

const FLEET: [u8; 16] = [7; 16];
const DROP_GUARD_MS: u64 = 2_000;
const SETTLE_MS: u64 = 2_500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bug {
    None,
    FreeSlotDropsDisplacement,
    ActivityMutatesPrefWhileBusy,
    RejoinOnIdleAppleBle,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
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

fn host_a() -> Address {
    super::addr([0x10, 0, 0, 0, 0, 1])
}

fn host_b() -> Address {
    super::addr([0x20, 0, 0, 0, 0, 2])
}

fn ready_conn(now: MonoMs) -> Connection {
    let mut c = Connection::default();
    let _ = c.claim(now);
    let gen = c.generation;
    c.bluez = Some(true);
    c.note_socket(true, gen);
    assert!(c.mark_ready(gen));
    c
}

impl Model for AppleReconnectModel {
    type State = ReconnectState;
    type Action = Act;

    fn init_states(&self) -> Vec<Self::State> {
        let now = MonoMs(1_000);
        let unix = UnixMs(10_000);
        let acc = super::accessory();
        // Start with both A and B connected, and B holding fleet_preference.
        let mut pref = Preference::default();
        pref.note_local(FLEET, acc, host_b(), unix);
        vec![ReconnectState {
            a_conn: ready_conn(now),
            a_hold: ReopenHold::default(),
            a_pref: pref.clone(),
            a_pending_rejoin: None,
            a_admitting: false,
            b_conn: ready_conn(now),
            b_hold: ReopenHold::default(),
            b_pref: pref,
            peer_reconnect_sent: false,
            ble: None,
            now,
            unix,
            steps: 0,
            peer_rejoined_passively: false,
            rejoined_on_non_streaming: false,
            activity_superseded_busy: false,
            stranded_releasing: false,
        }]
    }

    fn actions(&self, s: &Self::State, actions: &mut Vec<Self::Action>) {
        if s.steps >= 7 {
            return;
        }
        if s.a_conn.stage() == Stage::Ready && !s.a_conn.apple_reconnect() {
            actions.push(Act::BeginReconnectA);
            if !s.a_admitting {
                actions.push(Act::ActivityOnAWhileBusy);
            }
        }
        if s.peer_reconnect_sent && s.b_conn.stage() == Stage::Ready {
            actions.push(Act::DeliverPeerReconnectToB);
        }
        if s.a_conn.apple_reconnect() && s.b_conn.stage() != Stage::Ready {
            actions.push(Act::DropLinkA);
        }
        if s.a_conn.apple_reconnect() || s.a_pending_rejoin.is_some() {
            actions.push(Act::CancelByUserPlayA);
        }
        if s.a_pending_rejoin.is_some() {
            actions.extend([Act::BleAd(0), Act::BleAd(4), Act::BleAd(5)]);
        }
        if s.b_conn.stage() != Stage::Ready {
            actions.push(Act::TryPassiveReconnectB);
        }
        actions.extend([Act::Tick(2_500), Act::Tick(SLOT_HOLD_MS + 1_000)]);
    }

    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut next = state.clone();
        let acc = super::accessory();
        next.steps += 1;
        match action {
            Act::BeginReconnectA => {
                next.unix = UnixMs(next.unix.0 + 100);
                if next.a_conn.begin_apple_reconnect(next.now).is_ok() {
                    next.a_pref.note_local(FLEET, acc, host_a(), next.unix);
                    // Propagate A's updated preference to B unless B is already preferred later.
                    if let Some(rec) = next.a_pref.record(FLEET, acc) {
                        next.b_pref.merge_record(rec);
                    }
                    let peers_left = next.b_conn.stage() != Stage::Ready;
                    if next.a_conn.advance_reconnect(next.now, true, peers_left)
                        == Advance::SendRequests
                    {
                        next.peer_reconnect_sent = true;
                    }
                }
            }
            Act::DeliverPeerReconnectToB => {
                next.peer_reconnect_sent = false;
                let gen = next.b_conn.generation;
                next.b_conn.note_socket(false, gen);
                next.b_conn.bluez = Some(false);
                next.b_conn.wait_for_request();
                next.b_hold.hold_slot(next.now.saturating_add(SLOT_HOLD_MS));
                if self.0 != Bug::FreeSlotDropsDisplacement {
                    next.b_hold.mark_displaced(Some(MonoMs(u64::MAX)));
                }
                // Even if B later regains preference (e.g. from older gossip or peer activity
                // before A's reconnect), B was displaced by free_slot and must stay off.
                next.unix = UnixMs(next.unix.0 + 50);
                next.b_pref.note_local(FLEET, acc, host_b(), next.unix);
            }
            Act::DropLinkA => {
                let peers_left = next.b_conn.stage() != Stage::Ready;
                if next.a_conn.advance_reconnect(next.now, true, peers_left) == Advance::DropLink {
                    let gen = next.a_conn.generation;
                    next.a_conn.note_socket(false, gen);
                    next.a_conn.bluez = Some(false);
                    if next.a_conn.advance_reconnect(next.now, true, peers_left) == Advance::Done {
                        next.a_hold.mark_displaced(Some(MonoMs(u64::MAX)));
                        next.a_pending_rejoin = Some((next.now, None));
                    }
                }
            }
            Act::BleAd(raw) => {
                next.ble = Some((BleLinkState::from_raw(raw), next.now));
            }
            Act::ActivityOnAWhileBusy => {
                // Model helper A actively admitting B (`routing_busy() == true`).
                next.a_admitting = true;
                let before = next.a_pref.record(FLEET, acc).map(|r| r.owner);
                next.unix = UnixMs(next.unix.0 + 100);
                if self.0 == Bug::ActivityMutatesPrefWhileBusy {
                    next.a_pref.note_local(FLEET, acc, host_a(), next.unix);
                }
                let after = next.a_pref.record(FLEET, acc).map(|r| r.owner);
                next.activity_superseded_busy |= before == Some(host_b()) && after == Some(host_a());
            }
            Act::TryPassiveReconnectB => {
                next.b_pref.observe_availability(true, next.now);
                let pref_ok = next.b_pref.record(FLEET, acc).is_none_or(|r| r.owner == host_b());
                let wake = next
                    .b_pref
                    .record(FLEET, acc)
                    .is_some_and(|r| next.b_pref.take_wake(r, host_b(), next.now));
                let blocked = next.b_hold.passive_blocked(next.now);
                if pref_ok && wake && !blocked {
                    next.peer_rejoined_passively = true;
                }
            }
            Act::CancelByUserPlayA => {
                next.a_pending_rejoin = None;
                next.a_conn.cancel_apple_reconnect();
                next.a_hold.clear_displacement();
                next.stranded_releasing |= next.a_conn.stage() == Stage::Interrupted
                    || next.a_conn.apple_reconnect();
            }
            Act::Tick(ms) => {
                next.now = next.now.saturating_add(ms);
                next.unix = UnixMs(next.unix.0 + ms);
                next.b_pref.observe_availability(true, next.now);
            }
        }

        // Advance A's passive post-Reconnect rejoin state machine.
        if let Some((dropped_at, mut seen_at)) = next.a_pending_rejoin {
            let fresh_after_drop = next.ble.is_some_and(|(_, at)| {
                at.0 > dropped_at.saturating_add(DROP_GUARD_MS).0
                    && next.now.saturating_since(at) < 20_000
            });
            let ble_ok = next.ble.is_some_and(|(st, _)| {
                if self.0 == Bug::RejoinOnIdleAppleBle {
                    st.indicates_connection()
                } else {
                    st.streaming()
                }
            });
            if !fresh_after_drop || !ble_ok {
                next.a_pending_rejoin = Some((dropped_at, None));
            } else {
                let first = *seen_at.get_or_insert(next.now);
                next.a_pending_rejoin = Some((dropped_at, Some(first)));
                if next.now.saturating_since(first) >= SETTLE_MS {
                    let actually_streaming = next.ble.is_some_and(|(st, _)| st.streaming());
                    if !actually_streaming {
                        next.rejoined_on_non_streaming = true;
                    }
                    next.a_pending_rejoin = None;
                    let _ = next.a_conn.claim(next.now);
                }
            }
        }

        Some(next)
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
