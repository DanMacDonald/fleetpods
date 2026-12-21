use super::{accessory, drop_link, host, ready_conn, Spec};
use fleetpods::daemon::formal_reopen::{ReopenHold, SLOT_HOLD_MS};
use fleetpods::daemon::Displacement;
use fleetpods::fleet::activity::Preference;
use fleetpods::pods::air::BleLinkState;
use fleetpods::pods::link::{Advance, Connection, Stage};
use fleetpods::types::{MonoMs, UnixMs};
const FLEET: [u8; 16] = [7; 16];
const P: &[&str] = &[
    "peer kicked by free_slot never passively reconnects after slot hold",
    "silent rejoin only opens on active Apple streaming past drop-guard and settle",
    "activity while routing/reconnect busy never supersedes preference",
    "cancelling Apple reconnect never strands releasing state",
];
bugs!(FreeSlotDropsDisplacement, ActivityMutatesPrefWhileBusy, RejoinOnIdleAppleBle);
state!(viol ReconnectState {
    a_conn: Connection, a_hold: ReopenHold, a_pref: Preference,
    a_pending_rejoin: Option<(MonoMs, Option<MonoMs>)>, a_admitting: bool,
    b_conn: Connection, b_hold: ReopenHold, b_pref: Preference,
    peer_reconnect_sent: bool, ble: Option<(BleLinkState, MonoMs)>,
    now: MonoMs, unix: UnixMs, steps: u8,
});
acts!(Act {
    BeginReconnectA, DeliverPeerReconnectToB, DropLinkA, BleAd(u8),
    ActivityOnAWhileBusy, TryPassiveReconnectB, CancelByUserPlayA, Tick(u64),
});
impl Spec for Bug {
    type State = ReconnectState;
    type Action = Act;
    const PROPS: &'static [&'static str] = P;
    fn init(self) -> Vec<ReconnectState> {
        let (now, unix) = (MonoMs(1_000), UnixMs(10_000));
        let mut p = Preference::default();
        p.note_local(FLEET, accessory(), host(2), unix);
        let c = ready_conn(now);
        vec![ReconnectState {
            a_conn: c.clone(),
            a_pref: p.clone(),
            b_conn: c,
            b_pref: p,
            now,
            unix,
            ..Default::default()
        }]
    }
    fn actions(self, s: &ReconnectState, out: &mut Vec<Act>) {
        use Act::*;
        if s.steps >= 7 {
            return;
        }
        let a_idle = s.a_conn.stage() == Stage::Ready && !s.a_conn.apple_reconnect();
        let b_ready = s.b_conn.stage() == Stage::Ready;
        push_if!(out,
            a_idle => BeginReconnectA,
            a_idle && !s.a_admitting => ActivityOnAWhileBusy,
            s.peer_reconnect_sent && b_ready => DeliverPeerReconnectToB,
            s.a_conn.apple_reconnect() && !b_ready => DropLinkA,
            s.a_conn.apple_reconnect() || s.a_pending_rejoin.is_some() => CancelByUserPlayA,
            s.a_pending_rejoin.is_some() => [BleAd(0), BleAd(4), BleAd(5)],
            !b_ready => TryPassiveReconnectB,
        );
        out.extend([Tick(2_500), Tick(SLOT_HOLD_MS + 1_000)]);
    }
    fn step(self, s: &mut ReconnectState, action: Act) -> Option<()> {
        use Act::*;
        let (acc, host_a, host_b) = (accessory(), host(1), host(2));
        let peers_left = s.b_conn.stage() != Stage::Ready;
        s.steps += 1;
        match action {
            BeginReconnectA => {
                s.unix = UnixMs(s.unix.0 + 100);
                if s.a_conn.begin_apple_reconnect(s.now).is_ok() {
                    s.a_pref.note_local(FLEET, acc, host_a, s.unix);
                    if let Some(rec) = s.a_pref.record(FLEET, acc) {
                        s.b_pref.merge_record(rec);
                    }
                    s.peer_reconnect_sent |= s.a_conn.advance_reconnect(s.now, true, peers_left)
                        == Advance::SendRequests;
                }
            }
            DeliverPeerReconnectToB => {
                s.peer_reconnect_sent = false;
                drop_link(&mut s.b_conn);
                s.b_conn.wait_for_request();
                s.b_hold.hold_slot(s.now.saturating_add(SLOT_HOLD_MS));
                if self != Bug::FreeSlotDropsDisplacement {
                    s.b_hold.mark_displaced(Displacement::BlockInputForever);
                }
                s.unix = UnixMs(s.unix.0 + 50);
                s.b_pref.note_local(FLEET, acc, host_b, s.unix);
            }
            DropLinkA => {
                if s.a_conn.advance_reconnect(s.now, true, peers_left) == Advance::DropLink {
                    drop_link(&mut s.a_conn);
                    if s.a_conn.advance_reconnect(s.now, true, peers_left) == Advance::Done {
                        s.a_hold.mark_displaced(Displacement::BlockInputForever);
                        s.a_pending_rejoin = Some((s.now, None));
                    }
                }
            }
            BleAd(raw) => s.ble = Some((BleLinkState::from_raw(raw), s.now)),
            ActivityOnAWhileBusy => {
                s.a_admitting = true;
                let before = s.a_pref.record(FLEET, acc).map(|r| r.owner);
                s.unix = UnixMs(s.unix.0 + 100);
                if self == Bug::ActivityMutatesPrefWhileBusy {
                    s.a_pref.note_local(FLEET, acc, host_a, s.unix);
                }
                let after = s.a_pref.record(FLEET, acc).map(|r| r.owner);
                s.viol |= u8::from(before == Some(host_b) && after == Some(host_a)) << 2;
            }
            TryPassiveReconnectB => {
                s.b_pref.observe_availability(true, s.now);
                let rec = s.b_pref.record(FLEET, acc);
                let wake = rec.is_some_and(|r| s.b_pref.take_wake(r, host_b, s.now));
                let ok = rec.is_none_or(|r| r.owner == host_b) && wake;
                s.viol |= u8::from(ok && !s.b_hold.passive_blocked(s.now));
            }
            CancelByUserPlayA => {
                s.a_pending_rejoin = None;
                s.a_conn.cancel_apple_reconnect();
                s.a_hold.clear_displacement();
                s.viol |=
                    u8::from(s.a_conn.stage() == Stage::Interrupted || s.a_conn.apple_reconnect())
                        << 3;
            }
            Tick(ms) => {
                (s.now, s.unix) = (s.now.saturating_add(ms), UnixMs(s.unix.0 + ms));
                s.b_pref.observe_availability(true, s.now);
            }
        }
        if let Some((dropped_at, seen_at)) = s.a_pending_rejoin {
            let fresh = s.ble.is_some_and(|(_, at)| {
                at.0 > dropped_at.saturating_add(2_000).0 && s.now.saturating_since(at) < 20_000
            });
            let ble_ok = s.ble.is_some_and(|(st, _)| {
                if self == Bug::RejoinOnIdleAppleBle {
                    st.indicates_connection()
                } else {
                    st.streaming()
                }
            });
            if !fresh || !ble_ok {
                s.a_pending_rejoin = Some((dropped_at, None));
            } else {
                let first = seen_at.unwrap_or(s.now);
                s.a_pending_rejoin = Some((dropped_at, Some(first)));
                if s.now.saturating_since(first) >= 2_500 {
                    s.viol |= u8::from(!s.ble.is_some_and(|(st, _)| st.streaming())) << 1;
                    s.a_pending_rejoin = None;
                    let _ = s.a_conn.claim(s.now);
                }
            }
        }
        Some(())
    }
}
suite_tests!("apple_reconnect", [
    FreeSlotDropsDisplacement => 0, ActivityMutatesPrefWhileBusy => 2, RejoinOnIdleAppleBle => 1
]);
