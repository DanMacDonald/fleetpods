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
fn closed_pair() -> World {
    let mut w = World::pair();
    w.set_case(false);
    w
}
fn invite_incoming(w: &mut World, from: &str, to: &str) {
    w.invite(from, to);
    w.run_until(12_000, |w| w.fleet_str(from, "code").is_some() && w.phase(to) == "incoming");
}
fn assert_never_paused(
    w: &mut World,
    hosts: &[&str],
    steps: usize,
    check_enrolled: bool,
    ctx: &str,
) {
    for step in 0..steps {
        w.run_for(500);
        for &h in hosts {
            assert_eq!(
                w.status(h)["fleet"]["revalidating"],
                false,
                "{h} paused at t={}ms ({ctx})",
                (step + 1) * 500
            );
            if check_enrolled {
                assert!(w.enrolled(h), "{h} lost enrolled at t={}ms ({ctx})", (step + 1) * 500);
            }
        }
    }
}
#[test]
fn a01_closed_case_shows_hosts_and_invites_without_a_seat() {
    let mut w = closed_pair();
    w.run_until(12_000, |w| w.has_device("gram", "xps", true) && w.has_device("xps", "gram", true));
    assert!(
        !w.seat_up("gram")
            && !w.seat_up("xps")
            && w.has_device("gram", "xps", true)
            && w.has_device("xps", "gram", true)
    );
    w.invite("gram", "xps");
    w.run_until(12_000, |w| w.phase("xps") == "incoming");
    assert_eq!(w.phase("xps"), "incoming");
    assert!(matches!(w.phase("gram").as_str(), "inviting" | "connecting") && !w.seat_up("gram"));
}
#[test]
fn a02_enrollment_without_pods_lists_both_members() {
    let mut w = closed_pair();
    w.enroll("gram", "xps");
    assert!(both_hold_each_other(&w));
    assert_eq!((w.phase("gram").as_str(), w.phase("xps").as_str()), ("success", "success"));
    let old = w.fleet_str("gram", "id").unwrap();
    w.dismiss("gram");
    w.run_until(3_000, |w| w.phase("xps") == "idle");
    assert_eq!((w.phase("gram").as_str(), w.phase("xps").as_str()), ("idle", "idle"));
    assert!(both_hold_each_other(&w));
    w.command("xps", "panel:open");
    w.enroll("gram", "xps");
    assert_ne!(w.fleet_str("gram", "id").unwrap(), old);
    w.command("gram", &format!(r#"fleet:{{"action":"dismiss","id":"{old}"}}"#));
    w.replay_letter("gram", "dismiss");
    w.run_for(1_000);
    assert_eq!((w.phase("gram").as_str(), w.phase("xps").as_str()), ("success", "success"));
    w.dismiss("xps");
    w.run_until(3_000, |w| w.phase("gram") == "idle");
    assert_eq!((w.phase("gram").as_str(), w.phase("xps").as_str()), ("idle", "idle"));
    assert!(both_hold_each_other(&w));
}
#[test]
fn a03_cancel_then_invite_again_can_finish() {
    let mut w = closed_pair();
    invite_incoming(&mut w, "gram", "xps");
    w.cancel("xps");
    w.run_until(12_000, |w| w.phase("gram") == "cancelled");
    w.enroll("gram", "xps");
    assert_eq!(w.phase("gram"), "success");
    assert!(both_hold_each_other(&w));
}
#[test]
fn a04_reverse_invite_after_cancel_has_no_abandoned_key() {
    let mut w = closed_pair();
    invite_incoming(&mut w, "gram", "xps");
    w.cancel("gram");
    w.advance(1_000);
    w.run_until(12_000, |w| w.phase("xps") == "cancelled");
    w.enroll("xps", "gram");
    assert!(both_hold_each_other(&w) && w.status("gram")["fleet"]["error"] == "");
}
#[test]
fn a05_restart_does_not_keep_an_empty_fleet() {
    let mut w = closed_pair();
    invite_incoming(&mut w, "gram", "xps");
    w.cancel("gram");
    w.restart("gram");
    w.restart("xps");
    w.run_until(12_000, |w| w.has_device("xps", "gram", true));
    w.enroll("xps", "gram");
    assert!(both_hold_each_other(&w));
}
#[test]
fn a06_wrong_code_then_right_code_on_the_same_invitation() {
    let mut w = closed_pair();
    invite_incoming(&mut w, "gram", "xps");
    let code = w.fleet_str("gram", "code").expect("code");
    w.submit("xps", "gram", if code == "999999" { "999998" } else { "999999" });
    w.run_until(12_000, |w| w.status("xps")["fleet"]["code_attempt"].as_u64().unwrap_or(0) >= 1);
    assert!(
        w.status("xps")["fleet"]["code_attempt"].as_u64().unwrap_or(0) >= 1
            && w.phase("xps") != "success"
    );
    w.submit("xps", "gram", &code);
    w.run_until(12_000, both_hold_each_other);
    assert!(both_hold_each_other(&w));
}
#[test]
fn a07_five_wrong_codes_and_a_replay_do_not_enroll() {
    let mut w = closed_pair();
    invite_incoming(&mut w, "gram", "xps");
    let code = w.fleet_str("gram", "code").expect("code");
    let wrong = if code == "000000" { "000001" } else { "000000" };
    for attempt in 1..=5 {
        w.submit("xps", "gram", wrong);
        w.run_until(12_000, |w| {
            w.phase("gram") == "error"
                || w.status("xps")["fleet"]["code_attempt"].as_u64().unwrap_or(0) >= attempt
        });
    }
    assert_eq!(w.phase("gram"), "error");
    assert!(!w.enrolled("gram") && !w.enrolled("xps"));
    w.replay_letter("gram", "offer");
    w.run_for(2_000);
    assert!(!w.enrolled("gram") && !w.enrolled("xps"));
}
#[test]
fn a08_opposing_invites_and_a_late_cancel_stay_isolated() {
    let mut w = closed_pair();
    w.invite("gram", "xps");
    w.invite("xps", "gram");
    w.run_for(4_000);
    let stale = w.fleet_str("gram", "id").unwrap_or_default();
    w.command("xps", &format!(r#"fleet:{{"action":"cancel","id":"{stale}"}}"#));
    w.run_for(4_000);
    assert!(w.phase("gram") != "success" && w.phase("xps") != "success");
    w.enroll("gram", "xps");
    assert!(both_hold_each_other(&w));
}
#[test]
fn a09_a_lost_final_ack_survives_restart() {
    let mut w = closed_pair();
    w.drop_letter("xps", "done");
    w.enroll("gram", "xps");
    assert!(w.dropped_fragments() > 0 && both_hold_each_other(&w));
    assert_eq!((w.phase("gram").as_str(), w.phase("xps").as_str()), ("waiting_done", "success"));
    let saved = w.saved_fleet("gram").expect("saved");
    w.restart("gram");
    w.restart("xps");
    w.run_until(12_000, both_hold_each_other);
    assert!(both_hold_each_other(&w));
    w.command("xps", "panel:open");
    w.enroll("gram", "xps");
    assert!(both_hold_each_other(&w));
    assert_eq!((w.phase("gram").as_str(), w.phase("xps").as_str()), ("waiting_done", "success"));
    let (ga, xa) = (w.saved_fleet("gram").unwrap(), w.saved_fleet("xps").unwrap());
    assert_eq!(
        (ga.id, xa.id, ga.admin_pk, xa.admin_pk, &ga.key),
        (saved.id, saved.id, saved.admin_pk, saved.admin_pk, &xa.key)
    );
    assert!(ga.epoch > saved.epoch && ga.key != saved.key);
    w.allow_letter("xps", "done");
    w.dismiss("xps");
    w.run_until(3_000, |w| w.phase("gram") == "idle" && w.phase("xps") == "idle");
    assert_eq!((w.phase("gram").as_str(), w.phase("xps").as_str()), ("idle", "idle"));
    assert!(both_hold_each_other(&w));
}
#[test]
fn a10_populated_inaccessible_and_empty_keyrings_differ() {
    let mut pop = closed_pair();
    pop.enroll("gram", "xps");
    pop.set_keyring_locked("gram", true);
    pop.restart("gram");
    pop.run_for(4_000);
    assert!(
        pop.invite("gram", "xps").starts_with("error:") && pop.has_device("gram", "xps", false)
    );
    let mut empty = closed_pair();
    empty.restart("gram");
    empty.run_until(12_000, |w| w.has_device("gram", "xps", true));
    empty.enroll("gram", "xps");
    assert!(both_hold_each_other(&empty));
}
#[test]
fn third_host_join_challenge_done_isolation_and_auto_adoption() {
    let mut w = World::trio();
    w.set_case(false);
    w.enroll("gram", "xps");
    assert_eq!(
        (&w.status("gram")["fleet"]["admin_unlocked"], &w.status("xps")["fleet"]["admin_unlocked"]),
        (&true.into(), &false.into())
    );
    w.defer_input("gram", Input::KeyringLocked(true));
    w.command("xps", "panel:open");
    let xps_addr = w.host_address("xps").display();
    w.command("mbp", &format!(r#"fleet:{{"action":"join","address":"{xps_addr}","name":"xps"}}"#));
    w.run_until(4_000, |w| w.phase("xps") == "awaiting_admin");
    assert_eq!(
        (w.phase("xps").as_str(), w.phase("mbp").as_str()),
        ("awaiting_admin", "waiting_offer")
    );
    assert!(w.unlock_admin("xps", "secret", true));
    w.run_until(4_000, |w| w.fleet_str("xps", "code").is_some() && w.phase("mbp") == "incoming");
    let code = w.fleet_str("xps", "code").expect("code");
    w.submit("mbp", "xps", &code);
    w.run_until(12_000, |w| w.phase("xps") == "success" && w.phase("mbp") == "success");
    assert_eq!(
        (
            w.phase("xps").as_str(),
            w.phase("mbp").as_str(),
            w.saved_fleet("mbp").unwrap().members.len()
        ),
        ("success", "success", 3)
    );
    w.dismiss("mbp");
    w.run_until(3_000, |w| w.phase("xps") == "idle");
    assert_eq!(
        (
            w.phase("mbp").as_str(),
            w.phase("xps").as_str(),
            w.phase("gram").as_str(),
            w.saved_fleet("gram").unwrap().members.len()
        ),
        ("idle", "idle", "success", 2)
    );
    w.defer_input("gram", Input::KeyringLocked(false));
    w.run_until(12_000, |w| {
        w.saved_fleet("gram").is_some_and(|f| f.members.len() == 3)
            && w.has_device("gram", "mbp", false)
    });
    assert!(
        both_hold_each_other(&w)
            && w.has_device("gram", "mbp", false)
            && w.has_device("mbp", "gram", false)
            && w.has_device("xps", "mbp", false)
    );
    assert_eq!(w.saved_fleet("gram").unwrap().members.len(), 3);
    w.restart("gram");
    w.run_for(2_000);
    assert!(w.has_device("gram", "mbp", false));
}
#[test]
fn removed_member_revoked_after_admin_restart_and_sleeping_peer_catches_up() {
    let mut w = World::joined_trio();
    let (old_pk, old_key) = {
        let f = w.saved_fleet("gram").unwrap();
        (f.admin_pk, f.key)
    };
    w.defer_input("gram", Input::KeyringLocked(true));
    w.drop_letter("xps", "revoked");
    assert!(w.remove_member_revoking("xps", "mbp", "secret", Some("newpass")));
    w.run_for(6_000);
    let xa = w.saved_fleet("xps").unwrap();
    assert!(
        xa.members.len() == 2
            && xa.admin_pk != old_pk
            && xa.key != old_key
            && !w.has_device("xps", "mbp", false)
    );
    assert!(w.enrolled("mbp") && w.saved_fleet("mbp").unwrap().key == old_key);
    w.defer_input("gram", Input::KeyringLocked(false));
    w.run_until(12_000, |w| w.saved_fleet("gram").is_some_and(|f| f.epoch == xa.epoch));
    let ga = w.saved_fleet("gram").unwrap();
    assert_eq!(
        (ga.epoch, ga.admin_pk, &ga.key, ga.members.len()),
        (xa.epoch, xa.admin_pk, &xa.key, 2)
    );
    assert!(
        !w.has_device("gram", "mbp", false)
            && !w.unlock_admin("gram", "secret", true)
            && w.unlock_admin("gram", "newpass", true)
    );
    assert_eq!(w.saved_fleet("mbp").unwrap().key, old_key);
    w.restart("xps");
    w.allow_letter("xps", "revoked");
    w.run_until(30_000, |w| !w.enrolled("mbp"));
    assert!(!w.enrolled("mbp"));
}
#[test]
fn revocation_failure_modes_expose_zero_authority_and_never_reactivate() {
    let mut w = World::joined_trio();
    let old_epoch = w.saved_fleet("xps").unwrap().epoch;
    assert!(w.unlock_admin("mbp", "secret", true));
    let st = w.status("mbp");
    assert_eq!(
        (&st["fleet"]["admin_unlocked"], &st["fleet"]["admin_persisted"]),
        (&true.into(), &true.into())
    );
    assert!(st["fleet"]["epoch"].as_u64().unwrap_or(0) >= 2);
    w.drop_letter("xps", "roster_sync");
    w.set_fail_keyring_clear("mbp", true);
    w.set_fail_revocation_persist("mbp", 20);
    assert!(w.remove_member_revoking("xps", "mbp", "secret", None));
    w.run_for(5_000);
    assert_eq!(
        (w.saved_fleet("xps").unwrap().epoch, w.saved_fleet("gram").unwrap().epoch),
        (old_epoch + 1, old_epoch)
    );
    assert!(w.saved_fleet("mbp").is_some() && w.revocations("mbp").is_empty());
    let st = w.status("mbp");
    assert_eq!(
        (
            &st["fleet"]["enrolled"],
            &st["fleet"]["admin_unlocked"],
            &st["fleet"]["admin_persisted"],
            &st["fleet"]["epoch"]
        ),
        (&false.into(), &false.into(), &false.into(), &0.into())
    );
    assert!(st["fleet_preference"].is_null());
    w.set_keyring_locked("mbp", true);
    w.run_for(500);
    assert!(!w.has_device("mbp", "xps", false) && !w.has_device("mbp", "gram", false));
    w.set_keyring_locked("mbp", false);
    w.run_for(500);
    w.drop_letter("xps", "revoked");
    w.restart("mbp");
    w.run_until(12_000, |w| w.sent_letter_count("gram", "mbp", "roster_confirmation") > 0);
    w.run_for(2_000);
    assert!(w.sent_letter_count("gram", "mbp", "roster_confirmation") > 0 && !w.enrolled("mbp"));
    assert_eq!(w.status("mbp")["fleet"]["revalidating"], true);
    assert!(!w.has_device("mbp", "gram", false) && !w.has_device("mbp", "xps", false));
    w.set_fail_revocation_persist("mbp", 2);
    w.allow_letter("xps", "revoked");
    w.run_until(15_000, |w| !w.revocations("mbp").is_empty());
    assert!(!w.revocations("mbp").is_empty() && w.saved_fleet("mbp").is_some());
    w.drop_letter("xps", "revoked");
    w.restart("mbp");
    w.run_for(4_000);
    assert!(!w.enrolled("mbp"));
    w.restart("gram");
    w.set_fail_keyring_clear("mbp", false);
    w.set_fail_revocation_persist("mbp", 0);
    w.allow_letter("xps", "roster_sync");
    w.allow_letter("xps", "revoked");
    w.run_until(20_000, |w| w.enrolled("gram") && w.saved_fleet("mbp").is_none());
    assert!(
        w.enrolled("gram")
            && w.saved_fleet("gram").unwrap().epoch == old_epoch + 1
            && !w.enrolled("mbp")
            && w.saved_fleet("mbp").is_none()
    );
}
#[test]
fn startup_retries_a_lost_confirmation_and_ignores_an_earlier_reply() {
    let mut w = World::joined_pair();
    w.restart("xps");
    w.run_until(10_000, |w| w.enrolled("xps"));
    assert!(w.enrolled("xps"));
    w.drop_letter("gram", "roster_confirmation");
    w.restart("xps");
    w.run_for(5_000);
    assert!(w.dropped_fragments() > 0 && !w.enrolled("xps"));
    w.replay_letter("gram", "roster_confirmation");
    w.run_for(1_000);
    assert!(!w.enrolled("xps") && w.status("xps")["fleet"]["revalidating"] == true);
    w.allow_letter("gram", "roster_confirmation");
    w.run_until(12_000, both_hold_each_other);
    assert!(both_hold_each_other(&w));
}
#[test]
fn surviving_members_recover_after_both_restart_with_different_rosters() {
    let mut w = World::joined_trio();
    w.drop_letter("xps", "roster_sync");
    assert!(w.remove_member_revoking("xps", "mbp", "secret", None));
    w.run_until(15_000, |w| w.saved_fleet("mbp").is_none());
    let latest = w.saved_fleet("xps").unwrap();
    assert!(w.saved_fleet("gram").unwrap().epoch < latest.epoch && w.saved_fleet("mbp").is_none());
    let sent = w.sent_letter_count("xps", "gram", "roster_sync");
    w.restart("xps");
    w.restart("gram");
    w.run_for(6_000);
    assert!(!w.enrolled("gram") && !w.enrolled("xps"));
    let receipts = w.sent_letter_count("gram", "xps", "roster_ack");
    w.drop_letter("gram", "roster_confirmation");
    w.allow_letter("xps", "roster_sync");
    w.run_until(30_000, |w| {
        w.enrolled("gram") && w.sent_letter_count("gram", "xps", "roster_ack") > receipts
    });
    assert!(w.sent_letter_count("xps", "gram", "roster_sync") > sent);
    assert_eq!(w.saved_fleet("gram").unwrap().envelope_hash(), latest.envelope_hash());
    assert!(
        w.enrolled("gram")
            && w.sent_letter_count("gram", "xps", "roster_ack") > receipts
            && !w.enrolled("xps")
    );
    w.allow_letter("gram", "roster_confirmation");
    w.run_until(15_000, both_hold_each_other);
    assert!(both_hold_each_other(&w) && !w.enrolled("mbp") && w.saved_fleet("mbp").is_none());
}
#[test]
fn last_remaining_member_can_invite_into_the_same_fleet_after_restart() {
    let mut w = World::trio();
    w.set_case(false);
    w.enroll("gram", "xps");
    assert!(w.remove_member_revoking("gram", "xps", "secret", None));
    w.run_until(15_000, |w| w.saved_fleet("xps").is_none());
    let solo = w.saved_fleet("gram").unwrap();
    assert!(solo.members.len() == 1 && w.saved_fleet("xps").is_none());
    w.restart("gram");
    w.run_for(2_000);
    assert!(w.enrolled("gram") && w.status("gram")["fleet"]["revalidating"] == false);
    w.enroll("gram", "mbp");
    assert!(w.enrolled("mbp") && w.saved_fleet("mbp").unwrap().id == solo.id && !w.enrolled("xps"));
}
#[test]
fn removal_between_confirmations_cannot_keep_the_old_roster_active() {
    let mut w = World::joined_trio();
    let before = w.sent_letter_count("xps", "mbp", "roster_confirmation");
    w.drop_letter("gram", "roster_confirmation");
    w.restart("mbp");
    w.run_until(7_000, |w| w.sent_letter_count("xps", "mbp", "roster_confirmation") > before);
    assert!(
        w.sent_letter_count("xps", "mbp", "roster_confirmation") > before && !w.enrolled("mbp")
    );
    w.drop_letter("xps", "revoked");
    w.drop_letter("xps", "roster_sync");
    assert!(w.remove_member_revoking("xps", "mbp", "secret", None));
    let after = w.sent_letter_count("gram", "mbp", "roster_confirmation");
    w.restart("gram");
    w.allow_letter("gram", "roster_confirmation");
    w.run_for(30_000);
    assert!(w.sent_letter_count("gram", "mbp", "roster_confirmation") > after);
    assert!(w.saved_fleet("mbp").is_some() && w.revocations("mbp").is_empty());
    assert_eq!(
        w.saved_fleet("mbp").unwrap().envelope_hash(),
        w.saved_fleet("gram").unwrap().envelope_hash()
    );
    for _ in 0..60 {
        assert!(!w.enrolled("mbp") && !w.has_device("mbp", "gram", false));
        w.run_for(500);
    }
    w.allow_letter("xps", "revoked");
    w.allow_letter("xps", "roster_sync");
    w.run_until(90_000, |w| w.saved_fleet("mbp").is_none() && both_hold_each_other(w));
    assert!(w.saved_fleet("mbp").is_none() && !w.enrolled("mbp") && both_hold_each_other(&w));
}
#[test]
fn continuous_confirmation_survives_lost_renewal_and_recovers_after_absence() {
    let mut w = World::joined_trio();
    let (saved, before) = (
        w.saved_fleet("mbp").unwrap().envelope_hash(),
        w.sent_letter_count("gram", "mbp", "roster_confirmation"),
    );
    w.drop_letter("gram", "roster_confirmation");
    for _ in 0..100 {
        w.step_ms(100);
        assert!(w.enrolled("mbp"));
        if w.sent_letter_count("gram", "mbp", "roster_confirmation") > before {
            break;
        }
    }
    assert!(w.sent_letter_count("gram", "mbp", "roster_confirmation") > before);
    w.allow_letter("gram", "roster_confirmation");
    assert_never_paused(&mut w, &["xps", "gram", "mbp"], 130, true, "healthy lease");
    w.drop_letter("gram", "roster_confirmation");
    w.run_until(32_000, |w| !w.enrolled("mbp"));
    assert!(
        !w.enrolled("mbp")
            && w.status("mbp")["fleet"]["revalidating"] == true
            && w.saved_fleet("mbp").unwrap().envelope_hash() == saved
    );
    w.allow_letter("gram", "roster_confirmation");
    w.run_until(15_000, |w| w.enrolled("mbp") && both_hold_each_other(w));
    assert!(w.enrolled("mbp") && both_hold_each_other(&w));
}
#[test]
fn same_epoch_roster_convergence_rebuilds_confirmations_and_recovers() {
    let mut w = World::joined_trio();
    let initial = w.saved_fleet("xps").unwrap();
    assert!(w.enrolled("xps") && w.enrolled("gram") && w.enrolled("mbp"));
    w.set_offline("mbp", true);
    let winning = w.build_same_epoch_roster("xps", &["xps", "gram", "mbp"]);
    assert!(
        winning.epoch == initial.epoch
            && winning.key == initial.key
            && winning.envelope_hash() != initial.envelope_hash()
    );
    w.deliver_roster_sync("gram", "xps", &winning, [0xf1; 8]);
    w.deliver_roster_sync("xps", "gram", &winning, [0xf2; 8]);
    w.run_for(6_000);
    for h in ["xps", "gram"] {
        assert_eq!(w.saved_fleet(h).unwrap().envelope_hash(), winning.envelope_hash());
        assert!(!w.enrolled(h) && w.status(h)["fleet"]["revalidating"] == true);
    }
    w.set_offline("mbp", false);
    w.deliver_roster_sync("xps", "mbp", &winning, [0xf3; 8]);
    w.run_until(15_000, |w| w.enrolled("xps") && w.enrolled("gram") && w.enrolled("mbp"));
    for h in ["xps", "gram", "mbp"] {
        assert!(
            w.enrolled(h) && w.saved_fleet(h).unwrap().envelope_hash() == winning.envelope_hash()
        );
    }
}
#[test]
fn session_admin_fails_closed_on_suspend_keyring_lock_and_ttl_even_with_live_leases() {
    let mut w = World::joined_pair();
    assert!(w.unlock_admin("xps", "secret", false));
    assert_eq!(
        (&w.status("xps")["fleet"]["admin_unlocked"], &w.status("xps")["fleet"]["admin_persisted"]),
        (&true.into(), &false.into())
    );
    w.suspend("xps");
    w.run_for(500);
    w.resume("xps");
    w.run_until(12_000, |w| w.enrolled("xps"));
    assert!(w.enrolled("xps") && w.status("xps")["fleet"]["admin_unlocked"] == false);
    assert!(
        w.unlock_admin("xps", "secret", false)
            && w.status("xps")["fleet"]["admin_unlocked"] == true
    );
    w.set_keyring_locked("xps", true);
    w.run_for(500);
    w.set_keyring_locked("xps", false);
    w.run_until(12_000, |w| w.enrolled("xps"));
    assert!(w.enrolled("xps") && w.status("xps")["fleet"]["admin_unlocked"] == false);
    assert!(
        w.unlock_admin("xps", "secret", false)
            && w.status("xps")["fleet"]["admin_unlocked"] == true
    );
    w.run_for(fleetpods::fleet::members::ADMIN_SESSION_TTL_MS + 1_000);
    assert!(w.enrolled("xps") && w.status("xps")["fleet"]["admin_unlocked"] == false);
}
#[test]
fn trio_beacon_efficiency_handover_fallback_and_lossy_takeovers_never_pause() {
    let mut w = World::joined_trio();
    let hosts = ["xps", "gram", "mbp"];
    w.open_case_on("mbp");
    w.connect("mbp", 6_000);
    w.connect("xps", 6_000);
    w.play("mbp");
    w.run_for(4_000);
    assert!(w.seat_up("mbp") && w.seat_up("xps") && !w.seat_up("gram"));
    w.reset_tx_counts();
    assert_never_paused(&mut w, &hosts, 60, false, "idle efficiency");
    for h in hosts {
        assert_eq!(w.control_tx_count(h), 0, "{h} control TX at idle");
        assert!(w.beacon_tx_count(h) <= 10, "{h} beacon TX budget");
    }
    w.command("gram", "activity");
    let mut saw_handover = false;
    for _ in 0..20 {
        assert_never_paused(&mut w, &hosts, 1, false, "gram takeover");
        let h = &w.status("mbp")["fleet"]["routing"]["handover"];
        if h.is_object() {
            assert_eq!(
                (&h["outgoing"], &h["incoming"]),
                (&w.host_address("xps").display().into(), &w.host_address("gram").display().into())
            );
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
    assert!(
        saw_handover
            && w.seat_up("gram")
            && w.seat_up("mbp")
            && !w.seat_up("xps")
            && w.status("mbp")["fleet"]["routing"]["handover"].is_null()
    );
    for h in hosts {
        w.set_air_channels(h, 1);
    }
    let mut next = "xps";
    for _ in 0..4 {
        w.command(next, "activity");
        assert_never_paused(&mut w, &hosts, 20, true, "1-ch fallback");
        assert!(w.seat_up(next), "{next} did not complete 1-ch takeover");
        next = if next == "xps" { "gram" } else { "xps" };
    }
    for h in hosts {
        w.set_air_channels(h, 3);
        w.drop_initial_letter_slots(h, 1);
    }
    w.keep_one_of_n_letter_slots("mbp", 2);
    for step in 0..140 {
        if step > 0 && step % 40 == 0 {
            w.command(next, "activity");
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
        w.enroll("xps", name);
        w.run_until(15_000, |w| {
            w.enrolled(name) && w.saved_fleet("gram").is_some_and(|f| f.members.len() == 4 + idx)
        });
    }
    let hosts = ["gram", "xps", "mbp", "h4", "h5", "h6"];
    w.run_until(15_000, |w| {
        hosts.iter().all(|h| {
            w.enrolled(h) && w.saved_fleet(h).is_some_and(|f| f.members.len() == hosts.len())
        })
    });
    for h in hosts {
        assert!(w.enrolled(h), "{h} not active");
    }
    w.open_case_on("mbp");
    w.connect("mbp", 6_000);
    w.play("mbp");
    for _ in 0..8 {
        w.reset_tx_counts();
        w.run_for(2_000);
        if hosts.iter().all(|h| w.control_tx_count(h) == 0) {
            break;
        }
    }
    w.reset_tx_counts();
    w.keep_one_of_n_letter_slots("mbp", 2);
    assert_never_paused(&mut w, &hosts, 130, false, "6-node soak");
    for h in hosts {
        assert_eq!(w.control_tx_count(h), 0, "{h} used Control channel at idle");
    }
}
