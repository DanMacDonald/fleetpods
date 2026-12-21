use crate::support::World;
use fleetpods::step::Input;
fn both_hold_each_other(w: &World) -> bool {
    w.enrolled("gram")
        && w.enrolled("xps")
        && w.has_device("gram", "xps", false)
        && w.has_device("xps", "gram", false)
        && !w.seat_up("gram")
        && !w.seat_up("xps")
}
fn invite_incoming(w: &mut World, from: &str, to: &str) {
    w.invite(from, to);
    w.run_until(12_000, |w| w.fleet_str(from, "code").is_some() && w.phase(to) == "incoming");
}
fn cancelled_pair(canceller: &str) -> World {
    let mut w = World::pair().case(false);
    invite_incoming(&mut w, "gram", "xps");
    w.fleet_id(canceller, "cancel");
    w
}
fn wrong_code_setup() -> (World, String, &'static str) {
    let mut w = World::pair().case(false);
    invite_incoming(&mut w, "gram", "xps");
    let code = w.fleet_str("gram", "code").expect("code");
    let wrong = if code == "999999" { "999998" } else { "999999" };
    (w, code, wrong)
}
fn assert_never_paused(w: &mut World, hosts: &[&str], steps: usize, enrolled: bool, ctx: &str) {
    for step in 0..steps {
        w.run_for(500);
        for &h in hosts {
            assert!(!w.reval(h), "{h} paused at t={}ms ({ctx})", (step + 1) * 500);
            if enrolled {
                assert!(w.enrolled(h), "{h} lost enrolled at t={}ms ({ctx})", (step + 1) * 500);
            }
        }
    }
}
#[test]
fn a01_closed_case_shows_hosts_and_invites_without_a_seat() {
    let mut w = World::pair().case(false);
    w.wait(12_000, |w| w.has_device("gram", "xps", true) && w.has_device("xps", "gram", true));
    assert!(!w.seat_up("gram") && !w.seat_up("xps"));
    w.invite("gram", "xps");
    w.wait(12_000, |w| w.phase("xps") == "incoming");
    assert!(matches!(w.phase("gram").as_str(), "inviting" | "connecting") && !w.seat_up("gram"));
}
#[test]
fn a02_enrollment_without_pods_lists_both_members() {
    let mut w = World::pair().case(false);
    w.enroll("gram", "xps");
    assert!(both_hold_each_other(&w) && w.phases(&["gram", "xps"]) == ["success", "success"]);
    let old = w.fleet_str("gram", "id").unwrap();
    w.fleet_id("gram", "dismiss");
    w.wait(3_000, |w| w.phase("xps") == "idle");
    assert!(both_hold_each_other(&w) && w.phases(&["gram", "xps"]) == ["idle", "idle"]);
    w.cmd("xps", "panel:open");
    w.enroll("gram", "xps");
    assert_ne!(w.fleet_str("gram", "id").unwrap(), old);
    w.fleet_cmd("gram", "dismiss", &format!(r#","id":"{old}""#));
    w.replay_letter("gram", "dismiss").run_for(1_000);
    assert_eq!(w.phases(&["gram", "xps"]), ["success", "success"]);
    w.fleet_id("xps", "dismiss");
    w.wait(3_000, |w| w.phase("gram") == "idle");
    assert!(both_hold_each_other(&w) && w.phases(&["gram", "xps"]) == ["idle", "idle"]);
}
#[test]
fn a03_cancel_then_invite_again_can_finish() {
    let mut w = cancelled_pair("xps");
    w.run_until(12_000, |w| w.phase("gram") == "cancelled");
    w.enroll("gram", "xps");
    assert!(w.phase("gram") == "success" && both_hold_each_other(&w));
}
#[test]
fn a04_reverse_invite_after_cancel_has_no_abandoned_key() {
    let mut w = cancelled_pair("gram");
    w.advance(1_000).run_until(12_000, |w| w.phase("xps") == "cancelled");
    w.enroll("xps", "gram");
    assert!(both_hold_each_other(&w) && w.str_at("gram", "fleet.error").is_empty());
}
#[test]
fn a05_restart_does_not_keep_an_empty_fleet() {
    let mut w = cancelled_pair("gram");
    w.restart("gram").restart("xps").run_until(12_000, |w| w.has_device("xps", "gram", true));
    w.enroll("xps", "gram");
    assert!(both_hold_each_other(&w));
}
#[test]
fn a06_wrong_code_then_right_code_on_the_same_invitation() {
    let (mut w, code, wrong) = wrong_code_setup();
    w.submit("xps", "gram", wrong);
    w.wait(12_000, |w| w.val("xps", "fleet.code_attempt").as_u64().unwrap_or(0) >= 1);
    assert_ne!(w.phase("xps"), "success");
    w.submit("xps", "gram", &code);
    w.wait(12_000, both_hold_each_other);
}
#[test]
fn a07_five_wrong_codes_and_a_replay_do_not_enroll() {
    let (mut w, _, wrong) = wrong_code_setup();
    for attempt in 1..=5 {
        w.submit("xps", "gram", wrong);
        w.run_until(12_000, |w| {
            w.phase("gram") == "error"
                || w.val("xps", "fleet.code_attempt").as_u64().unwrap_or(0) >= attempt
        });
    }
    assert!(w.phase("gram") == "error" && !w.enrolled("gram") && !w.enrolled("xps"));
    w.replay_letter("gram", "offer").run_for(2_000);
    assert!(!w.enrolled("gram") && !w.enrolled("xps"));
}
#[test]
fn a08_opposing_invites_and_a_late_cancel_stay_isolated() {
    let mut w = World::pair().case(false);
    w.invite("gram", "xps");
    w.invite("xps", "gram");
    w.run_for(4_000);
    let stale = w.fleet_str("gram", "id").unwrap_or_default();
    w.fleet_cmd("xps", "cancel", &format!(r#","id":"{stale}""#));
    w.run_for(4_000);
    assert!(w.phase("gram") != "success" && w.phase("xps") != "success");
    w.enroll("gram", "xps");
    assert!(both_hold_each_other(&w));
}
#[test]
fn a09_a_lost_final_ack_survives_restart() {
    let mut w = World::pair().case(false);
    w.drop_letter("xps", "done", true).enroll("gram", "xps");
    assert!(w.net.dropped_fragments > 0 && both_hold_each_other(&w));
    assert_eq!(w.phases(&["gram", "xps"]), ["waiting_done", "success"]);
    let saved = w.saved["gram"].clone();
    w.restart("gram").restart("xps").wait(12_000, both_hold_each_other);
    w.cmd("xps", "panel:open");
    w.enroll("gram", "xps");
    assert!(both_hold_each_other(&w) && w.phases(&["gram", "xps"]) == ["waiting_done", "success"]);
    let (ga, xa) = (&w.saved["gram"], &w.saved["xps"]);
    assert!(ga.id == saved.id && xa.id == saved.id && ga.admin_pk == saved.admin_pk);
    assert!(xa.admin_pk == saved.admin_pk && ga.key == xa.key && ga.epoch > saved.epoch);
    assert_ne!(ga.key, saved.key);
    w.drop_letter("xps", "done", false).fleet_id("xps", "dismiss");
    w.wait(3_000, |w| w.phases(&["gram", "xps"]) == ["idle", "idle"]);
    assert!(both_hold_each_other(&w));
}
#[test]
fn a10_populated_inaccessible_and_empty_keyrings_differ() {
    let mut pop = World::pair().case(false);
    pop.enroll("gram", "xps").set_keyring_locked("gram", true).restart("gram").run_for(4_000);
    assert!(pop.invite("gram", "xps").starts_with("error:"));
    assert!(pop.has_device("gram", "xps", false));
    let mut empty = World::pair().case(false);
    empty.restart("gram").run_until(12_000, |w| w.has_device("gram", "xps", true));
    empty.enroll("gram", "xps");
    assert!(both_hold_each_other(&empty));
}
#[test]
fn third_host_join_challenge_done_isolation_and_auto_adoption() {
    let mut w = World::trio().case(false);
    w.enroll("gram", "xps");
    assert_eq!(w.val("gram", "fleet.admin_unlocked"), true);
    assert_eq!(w.val("xps", "fleet.admin_unlocked"), false);
    w.defer_input("gram", Input::KeyringLocked(true));
    w.cmd("xps", "panel:open");
    let xps_addr = w["xps"].addr().display();
    w.fleet_cmd("mbp", "join", &format!(r#","address":"{xps_addr}","name":"xps""#));
    w.wait(4_000, |w| w.phase("xps") == "awaiting_admin");
    assert_eq!(w.phases(&["xps", "mbp"]), ["awaiting_admin", "waiting_offer"]);
    assert!(w.unlock_admin("xps", "secret", true));
    w.wait(4_000, |w| w.fleet_str("xps", "code").is_some() && w.phase("mbp") == "incoming");
    let code = w.fleet_str("xps", "code").expect("code");
    w.submit("mbp", "xps", &code);
    w.wait(12_000, |w| w.phases(&["xps", "mbp"]) == ["success", "success"]);
    assert_eq!(w.members("mbp"), 3);
    w.fleet_id("mbp", "dismiss");
    w.wait(3_000, |w| w.phase("xps") == "idle");
    assert_eq!(w.phases(&["mbp", "xps", "gram"]), ["idle", "idle", "success"]);
    assert_eq!(w.members("gram"), 2);
    w.defer_input("gram", Input::KeyringLocked(false));
    w.wait(12_000, |w| w.members("gram") == 3 && w.has_device("gram", "mbp", false));
    assert!(both_hold_each_other(&w));
    assert!(w.has_device("mbp", "gram", false) && w.has_device("xps", "mbp", false));
    w.restart("gram").run_for(2_000);
    assert!(w.has_device("gram", "mbp", false));
}
#[test]
fn removed_member_revoked_after_admin_restart_and_sleeping_peer_catches_up() {
    let mut w = World::joined_trio();
    let old = w.saved["gram"].clone();
    w.defer_input("gram", Input::KeyringLocked(true)).drop_letter("xps", "revoked", true);
    assert!(w.remove_member_revoking("xps", "mbp", "secret", Some("newpass")));
    w.run_for(6_000);
    let xa = w.saved["xps"].clone();
    assert!(xa.members.len() == 2 && xa.admin_pk != old.admin_pk && xa.key != old.key);
    assert!(!w.has_device("xps", "mbp", false) && w.enrolled("mbp"));
    assert_eq!(w.saved["mbp"].key, old.key);
    w.defer_input("gram", Input::KeyringLocked(false));
    w.wait(12_000, |w| w.epoch("gram") == xa.epoch);
    let ga = &w.saved["gram"];
    assert!(ga.epoch == xa.epoch && ga.admin_pk == xa.admin_pk && ga.key == xa.key);
    assert!(ga.members.len() == 2 && !w.has_device("gram", "mbp", false));
    assert_eq!(w.saved["mbp"].key, old.key);
    assert!(!w.unlock_admin("gram", "secret", true) && w.unlock_admin("gram", "newpass", true));
    w.restart("xps").drop_letter("xps", "revoked", false).wait(30_000, |w| !w.enrolled("mbp"));
}
#[test]
fn revocation_failure_modes_expose_zero_authority_and_never_reactivate() {
    let mut w = World::joined_trio();
    let old_epoch = w.epoch("xps");
    assert!(w.unlock_admin("mbp", "secret", true));
    let f = w.val("mbp", "fleet");
    assert!(f["admin_unlocked"] == true && f["admin_persisted"] == true);
    assert!(f["epoch"].as_u64().unwrap_or(0) >= 2);
    w.drop_letter("xps", "roster_sync", true);
    w.net.fail_keyring_clear.insert("mbp".into());
    w.net.fail_revocation_persist.insert("mbp".into(), 20);
    assert!(w.remove_member_revoking("xps", "mbp", "secret", None));
    w.run_for(5_000);
    assert_eq!((w.epoch("xps"), w.epoch("gram")), (old_epoch + 1, old_epoch));
    assert!(w.saved.contains_key("mbp") && w.revocations.get("mbp").is_none_or(Vec::is_empty));
    let st = w.status("mbp");
    assert!(st["fleet"]["enrolled"] == false && st["fleet"]["epoch"] == 0);
    assert!(st["fleet"]["admin_unlocked"] == false && st["fleet"]["admin_persisted"] == false);
    assert!(st["fleet_preference"].is_null());
    w.set_keyring_locked("mbp", true).run_for(500);
    assert!(!w.has_device("mbp", "xps", false) && !w.has_device("mbp", "gram", false));
    w.set_keyring_locked("mbp", false).run_for(500);
    w.drop_letter("xps", "revoked", true).restart("mbp");
    w.wait(12_000, |w| w.sent("gram", "mbp", "roster_confirmation") > 0).run_for(2_000);
    assert!(!w.enrolled("mbp") && w.reval("mbp"));
    assert!(!w.has_device("mbp", "gram", false) && !w.has_device("mbp", "xps", false));
    w.net.fail_revocation_persist.insert("mbp".into(), 2);
    w.drop_letter("xps", "revoked", false);
    w.wait(15_000, |w| w.revocations.get("mbp").is_some_and(|r| !r.is_empty()));
    assert!(w.saved.contains_key("mbp"));
    w.drop_letter("xps", "revoked", true).restart("mbp").run_for(4_000);
    assert!(!w.enrolled("mbp"));
    w.restart("gram");
    w.net.fail_keyring_clear.remove("mbp");
    w.net.fail_revocation_persist.insert("mbp".into(), 0);
    w.drop_letter("xps", "roster_sync", false).drop_letter("xps", "revoked", false);
    w.wait(20_000, |w| w.enrolled("gram") && !w.saved.contains_key("mbp"));
    assert!(w.epoch("gram") == old_epoch + 1 && !w.enrolled("mbp"));
}
#[test]
fn startup_retries_a_lost_confirmation_and_ignores_an_earlier_reply() {
    let mut w = World::joined_pair();
    w.restart("xps").wait(10_000, |w| w.enrolled("xps"));
    w.drop_letter("gram", "roster_confirmation", true).restart("xps").run_for(5_000);
    assert!(w.net.dropped_fragments > 0 && !w.enrolled("xps"));
    w.replay_letter("gram", "roster_confirmation").run_for(1_000);
    assert!(!w.enrolled("xps") && w.reval("xps"));
    w.drop_letter("gram", "roster_confirmation", false).wait(12_000, both_hold_each_other);
}
#[test]
fn surviving_members_recover_after_both_restart_with_different_rosters() {
    let mut w = World::joined_trio();
    w.drop_letter("xps", "roster_sync", true);
    assert!(w.remove_member_revoking("xps", "mbp", "secret", None));
    w.wait(15_000, |w| !w.saved.contains_key("mbp"));
    let latest = w.saved["xps"].clone();
    assert!(w.epoch("gram") < latest.epoch);
    let sent = w.sent("xps", "gram", "roster_sync");
    w.restart("xps").restart("gram").run_for(6_000);
    assert!(!w.enrolled("gram") && !w.enrolled("xps"));
    let receipts = w.sent("gram", "xps", "roster_ack");
    w.drop_letter("gram", "roster_confirmation", true).drop_letter("xps", "roster_sync", false);
    w.wait(30_000, |w| w.enrolled("gram") && w.sent("gram", "xps", "roster_ack") > receipts);
    assert!(w.sent("xps", "gram", "roster_sync") > sent && !w.enrolled("xps"));
    assert_eq!(w.hash("gram"), Some(latest.envelope_hash()));
    w.drop_letter("gram", "roster_confirmation", false).wait(15_000, both_hold_each_other);
    assert!(!w.enrolled("mbp") && !w.saved.contains_key("mbp"));
}
#[test]
fn last_remaining_member_can_invite_into_the_same_fleet_after_restart() {
    let mut w = World::trio().case(false);
    w.enroll("gram", "xps");
    assert!(w.remove_member_revoking("gram", "xps", "secret", None));
    w.wait(15_000, |w| !w.saved.contains_key("xps"));
    let solo = w.saved["gram"].clone();
    assert_eq!(solo.members.len(), 1);
    w.restart("gram").run_for(2_000);
    assert!(w.enrolled("gram") && !w.reval("gram"));
    w.enroll("gram", "mbp");
    assert!(w.enrolled("mbp") && w.saved["mbp"].id == solo.id && !w.enrolled("xps"));
}
#[test]
fn removal_between_confirmations_cannot_keep_the_old_roster_active() {
    let mut w = World::joined_trio();
    let before = w.sent("xps", "mbp", "roster_confirmation");
    w.drop_letter("gram", "roster_confirmation", true).restart("mbp");
    w.wait(7_000, |w| w.sent("xps", "mbp", "roster_confirmation") > before);
    assert!(!w.enrolled("mbp"));
    w.drop_letter("xps", "revoked", true).drop_letter("xps", "roster_sync", true);
    assert!(w.remove_member_revoking("xps", "mbp", "secret", None));
    let after = w.sent("gram", "mbp", "roster_confirmation");
    w.restart("gram").drop_letter("gram", "roster_confirmation", false).run_for(30_000);
    assert!(w.sent("gram", "mbp", "roster_confirmation") > after && w.saved.contains_key("mbp"));
    assert!(w.revocations.get("mbp").is_none_or(Vec::is_empty) && w.hash("mbp") == w.hash("gram"));
    for _ in 0..60 {
        assert!(!w.enrolled("mbp") && !w.has_device("mbp", "gram", false));
        w.run_for(500);
    }
    w.drop_letter("xps", "revoked", false).drop_letter("xps", "roster_sync", false);
    w.wait(90_000, |w| !w.saved.contains_key("mbp") && both_hold_each_other(w));
    assert!(!w.enrolled("mbp"));
}
#[test]
fn continuous_confirmation_survives_lost_renewal_and_recovers_after_absence() {
    let mut w = World::joined_trio();
    let (saved, before) = (w.hash("mbp"), w.sent("gram", "mbp", "roster_confirmation"));
    w.drop_letter("gram", "roster_confirmation", true);
    for _ in 0..100 {
        w.step_ms(100);
        assert!(w.enrolled("mbp"));
        if w.sent("gram", "mbp", "roster_confirmation") > before {
            break;
        }
    }
    assert!(w.sent("gram", "mbp", "roster_confirmation") > before);
    w.drop_letter("gram", "roster_confirmation", false);
    assert_never_paused(&mut w, &["xps", "gram", "mbp"], 130, true, "healthy lease");
    w.drop_letter("gram", "roster_confirmation", true).wait(32_000, |w| !w.enrolled("mbp"));
    assert!(w.reval("mbp") && w.hash("mbp") == saved);
    w.drop_letter("gram", "roster_confirmation", false);
    w.wait(15_000, |w| w.enrolled("mbp") && both_hold_each_other(w));
}
#[test]
fn same_epoch_roster_convergence_rebuilds_confirmations_and_recovers() {
    let mut w = World::joined_trio();
    let initial = w.saved["xps"].clone();
    assert!(w.enrolled("xps") && w.enrolled("gram") && w.enrolled("mbp"));
    w.set_offline("mbp", true);
    let win = w.build_same_epoch_roster("xps", &["xps", "gram", "mbp"]);
    assert!(win.epoch == initial.epoch && win.key == initial.key);
    assert_ne!(win.envelope_hash(), initial.envelope_hash());
    w.deliver_roster_sync("gram", "xps", &win, [0xf1; 8]);
    w.deliver_roster_sync("xps", "gram", &win, [0xf2; 8]);
    w.run_for(6_000);
    for h in ["xps", "gram"] {
        assert!(w.hash(h) == Some(win.envelope_hash()) && !w.enrolled(h) && w.reval(h));
    }
    w.set_offline("mbp", false).deliver_roster_sync("xps", "mbp", &win, [0xf3; 8]);
    w.wait(15_000, |w| ["xps", "gram", "mbp"].into_iter().all(|h| w.enrolled(h)));
    for h in ["xps", "gram", "mbp"] {
        assert_eq!(w.hash(h), Some(win.envelope_hash()));
    }
}
#[test]
fn session_admin_fails_closed_on_suspend_keyring_lock_and_ttl_even_with_live_leases() {
    let mut w = World::joined_pair();
    let triggers: [fn(&mut World); 3] = [
        |w| {
            w.defer_input("xps", Input::Suspend).run_for(500).resume("xps");
        },
        |w| {
            w.set_keyring_locked("xps", true).run_for(500).set_keyring_locked("xps", false);
        },
        |w| {
            w.run_for(fleetpods::fleet::members::ADMIN_SESSION_TTL_MS + 1_000);
        },
    ];
    for trigger in triggers {
        assert!(w.unlock_admin("xps", "secret", false));
        let f = w.val("xps", "fleet");
        assert!(f["admin_unlocked"] == true && f["admin_persisted"] == false);
        trigger(&mut w);
        w.wait(12_000, |w| w.enrolled("xps"));
        assert!(w.val("xps", "fleet.admin_unlocked") == false);
    }
}
#[test]
fn trio_beacon_efficiency_handover_fallback_and_lossy_takeovers_never_pause() {
    let mut w = World::joined_trio();
    let hosts = ["xps", "gram", "mbp"];
    w.open_case_on("mbp").connect("mbp", 6_000).connect("xps", 6_000).play("mbp").run_for(4_000);
    assert!(w.seat_up("mbp") && w.seat_up("xps") && !w.seat_up("gram"));
    w.net.reset_tx();
    assert_never_paused(&mut w, &hosts, 60, false, "idle efficiency");
    for h in hosts {
        assert_eq!(w.net.control_tx.get(h).copied().unwrap_or(0), 0, "{h} control TX at idle");
        assert!(w.net.beacon_tx.get(h).copied().unwrap_or(0) <= 10, "{h} beacon TX budget");
    }
    w.cmd("gram", "activity");
    let mut saw_handover = false;
    for _ in 0..20 {
        assert_never_paused(&mut w, &hosts, 1, false, "gram takeover");
        let h = w.val("mbp", "fleet.routing.handover");
        if h.is_object() {
            assert_eq!(h["outgoing"], w["xps"].addr().display());
            assert_eq!(h["incoming"], w["gram"].addr().display());
            saw_handover = true;
        }
        if w.status("gram")["connected"] == true
            && w.status("mbp")["connected"] == true
            && !w.seat_up("xps")
        {
            break;
        }
    }
    w.run_for(1_000);
    assert!(saw_handover && w.seat_up("gram") && w.seat_up("mbp") && !w.seat_up("xps"));
    assert!(w.val("mbp", "fleet.routing.handover").is_null());
    for h in hosts {
        w[h].daemon.set_air_channels(1);
    }
    let mut next = "xps";
    for _ in 0..4 {
        w.cmd(next, "activity");
        assert_never_paused(&mut w, &hosts, 20, true, "1-ch fallback");
        assert!(w.seat_up(next), "{next} did not complete 1-ch takeover");
        next = if next == "xps" { "gram" } else { "xps" };
    }
    for h in hosts {
        w[h].daemon.set_air_channels(3);
        w.net.drop_initial_slots.insert(h.into(), 1);
    }
    w.net.rx_keep_mod.insert("mbp".into(), 2);
    for step in 0..140 {
        if step > 0 && step % 40 == 0 {
            w.cmd(next, "activity");
            next = if next == "gram" { "xps" } else { "gram" };
        }
        assert_never_paused(&mut w, &hosts, 1, true, "lossy soak");
    }
}
#[test]
fn six_node_active_fleet_scales_without_pauses() {
    let mut w = World::joined_trio();
    w.unlock_admin("xps", "secret", true);
    for (idx, (name, mark)) in [("h4", 0x50u8), ("h5", 0x60), ("h6", 0x70)].into_iter().enumerate()
    {
        w.add_host(name, mark);
        w.enroll("xps", name)
            .run_until(15_000, |w| w.enrolled(name) && w.members("gram") == 4 + idx);
    }
    let hosts = ["gram", "xps", "mbp", "h4", "h5", "h6"];
    w.wait(15_000, |w| hosts.iter().all(|h| w.enrolled(h) && w.members(h) == hosts.len()));
    w.open_case_on("mbp").connect("mbp", 6_000).play("mbp");
    for _ in 0..8 {
        w.net.reset_tx();
        w.run_for(2_000);
        if hosts.iter().all(|&h| w.net.control_tx.get(h).copied().unwrap_or(0) == 0) {
            break;
        }
    }
    w.net.reset_tx();
    w.net.rx_keep_mod.insert("mbp".into(), 2);
    assert_never_paused(&mut w, &hosts, 130, false, "6-node soak");
    for h in hosts {
        assert_eq!(w.net.control_tx.get(h).copied().unwrap_or(0), 0, "{h} used Control at idle");
    }
}
