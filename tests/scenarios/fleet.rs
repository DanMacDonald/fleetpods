use fleetpods::step::Input;

use crate::support::World;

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

#[test]
fn a01_closed_case_shows_hosts_and_invites_without_a_seat() {
    let mut w = closed_pair();
    w.run_until(12_000, |w| w.has_device("gram", "xps", true) && w.has_device("xps", "gram", true));
    assert!(!w.seat_up("gram") && !w.seat_up("xps"));
    assert!(w.has_device("gram", "xps", true) && w.has_device("xps", "gram", true));
    w.invite("gram", "xps");
    w.run_until(12_000, |w| w.phase("xps") == "incoming");
    assert_eq!(w.phase("xps"), "incoming");
    assert!(matches!(w.phase("gram").as_str(), "inviting" | "connecting"));
    assert!(!w.seat_up("gram"));
}

#[test]
fn a02_enrollment_without_pods_lists_both_members() {
    let mut w = closed_pair();
    w.enroll("gram", "xps");
    assert!(both_hold_each_other(&w));
    assert_eq!((w.phase("gram").as_str(), w.phase("xps").as_str()), ("success", "success"));

    // Inviter Done closes both success dialogs while preserving membership.
    let old = w.fleet_str("gram", "id").unwrap();
    w.dismiss("gram");
    assert_eq!(w.phase("gram"), "idle");
    w.run_until(3_000, |w| w.phase("xps") == "idle");
    assert_eq!(w.phase("xps"), "idle");
    assert!(both_hold_each_other(&w));

    // A stale dismiss from the previous pairing cannot close a new pairing between the same hosts.
    w.command("xps", "panel:open");
    w.enroll("gram", "xps");
    assert_ne!(w.fleet_str("gram", "id").unwrap(), old);
    w.command("gram", &format!(r#"fleet:{{"action":"dismiss","id":"{old}"}}"#));
    w.replay_letter("gram", "dismiss");
    w.run_for(1_000);
    assert_eq!((w.phase("gram").as_str(), w.phase("xps").as_str()), ("success", "success"));

    // Joiner Done also closes both success dialogs.
    w.dismiss("xps");
    assert_eq!(w.phase("xps"), "idle");
    w.run_until(3_000, |w| w.phase("gram") == "idle");
    assert_eq!(w.phase("gram"), "idle");
    assert!(both_hold_each_other(&w));
}

#[test]
fn a03_cancel_then_invite_again_can_finish() {
    let mut w = closed_pair();
    w.invite("gram", "xps");
    w.run_until(12_000, |w| w.phase("xps") == "incoming");
    w.cancel("xps");
    w.run_until(12_000, |w| w.phase("gram") == "cancelled");
    w.enroll("gram", "xps");
    assert_eq!(w.phase("gram"), "success");
    assert!(both_hold_each_other(&w));
}

#[test]
fn a04_reverse_invite_after_cancel_has_no_abandoned_key() {
    let mut w = closed_pair();
    w.invite("gram", "xps");
    w.run_until(12_000, |w| w.phase("xps") == "incoming");
    w.cancel("gram");
    w.advance(1_000);
    w.run_until(12_000, |w| w.phase("xps") == "cancelled");
    w.enroll("xps", "gram");
    assert!(both_hold_each_other(&w));
    assert_eq!(w.status("gram")["fleet"]["error"], "");
}

#[test]
fn a05_restart_does_not_keep_an_empty_fleet() {
    let mut w = closed_pair();
    w.invite("gram", "xps");
    w.run_until(12_000, |w| w.phase("xps") == "incoming");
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
    w.invite("gram", "xps");
    w.run_until(12_000, |w| w.fleet_str("gram", "code").is_some() && w.phase("xps") == "incoming");
    let code = w.fleet_str("gram", "code").expect("invitation code");
    w.submit("xps", "gram", if code == "999999" { "999998" } else { "999999" });
    w.run_until(12_000, |w| w.status("xps")["fleet"]["code_attempt"].as_u64().unwrap_or(0) >= 1);
    assert!(w.status("xps")["fleet"]["code_attempt"].as_u64().unwrap_or(0) >= 1);
    assert_ne!(w.phase("xps"), "success");
    w.submit("xps", "gram", &code);
    w.run_until(12_000, both_hold_each_other);
    assert!(both_hold_each_other(&w));
}

#[test]
fn a07_five_wrong_codes_and_a_replay_do_not_enroll() {
    let mut w = closed_pair();
    w.invite("gram", "xps");
    w.run_until(12_000, |w| w.fleet_str("gram", "code").is_some() && w.phase("xps") == "incoming");
    let code = w.fleet_str("gram", "code").expect("invitation code");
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
    assert_ne!(w.phase("gram"), "success");
    assert_ne!(w.phase("xps"), "success");
    w.enroll("gram", "xps");
    assert!(both_hold_each_other(&w));
}

#[test]
fn a09_a_lost_final_ack_survives_restart() {
    let mut w = closed_pair();
    w.drop_letter("xps", "done");
    w.enroll("gram", "xps");
    assert!(w.dropped_fragments() > 0 && both_hold_each_other(&w));
    assert_eq!(w.phase("gram"), "waiting_done");
    assert_eq!(w.phase("xps"), "success");
    let saved = w.saved_fleet("gram").expect("verified membership was saved");
    w.restart("gram");
    w.restart("xps");
    w.run_until(12_000, both_hold_each_other);
    assert!(both_hold_each_other(&w));

    // Re-pairing with the initial Done copy still lost preserves fleet identity while rotating
    // epoch/key, and clicking Done on the joiner after delivery recovers closes both dialogs.
    w.command("xps", "panel:open");
    w.enroll("gram", "xps");
    assert!(both_hold_each_other(&w));
    assert_eq!(w.phase("gram"), "waiting_done");
    assert_eq!(w.phase("xps"), "success");
    let gram_after = w.saved_fleet("gram").expect("gram membership survives retry");
    let xps_after = w.saved_fleet("xps").expect("xps membership survives retry");
    assert_eq!(gram_after.id, saved.id);
    assert_eq!(xps_after.id, saved.id);
    assert_eq!(gram_after.admin_pk, saved.admin_pk);
    assert_eq!(xps_after.admin_pk, saved.admin_pk);
    assert!(gram_after.epoch > saved.epoch && gram_after.key != saved.key);
    assert_eq!(gram_after.key, xps_after.key);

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
    pop.lock_keyring("gram");
    pop.restart("gram");
    pop.run_for(4_000);
    assert!(pop.invite("gram", "xps").starts_with("error:"));
    assert!(pop.has_device("gram", "xps", false));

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
    assert_eq!(w.status("gram")["fleet"]["admin_unlocked"], true);
    assert_eq!(w.status("xps")["fleet"]["admin_unlocked"], false);

    // Put gram's keyring to sleep while xps (locked member, panel open) receives a join request
    // from mbp: xps challenges for admin unlock, then sends Offer once unlocked.
    w.defer_input("gram", Input::KeyringLocked(true));
    w.command("xps", "panel:open");
    let xps_addr = w.host_address("xps").display();
    w.command("mbp", &format!(r#"fleet:{{"action":"join","address":"{xps_addr}","name":"xps"}}"#));
    w.run_until(4_000, |w| w.phase("xps") == "awaiting_admin");
    assert_eq!(w.phase("xps"), "awaiting_admin");
    assert_eq!(w.phase("mbp"), "waiting_offer");

    assert!(w.unlock_admin("xps", "secret"));
    w.run_until(4_000, |w| w.fleet_str("xps", "code").is_some() && w.phase("mbp") == "incoming");
    let code = w.fleet_str("xps", "code").expect("code shown after admin unlock");
    w.submit("mbp", "xps", &code);
    w.run_until(12_000, |w| w.phase("xps") == "success" && w.phase("mbp") == "success");
    assert_eq!((w.phase("xps").as_str(), w.phase("mbp").as_str()), ("success", "success"));
    assert_eq!(w.saved_fleet("mbp").unwrap().members.len(), 3);

    // Dismissing on mbp closes xps & mbp immediately without waiting for or interrupting gram.
    w.dismiss("mbp");
    w.run_until(3_000, |w| w.phase("xps") == "idle");
    assert_eq!(w.phase("mbp"), "idle");
    assert_eq!(w.phase("xps"), "idle");
    assert_eq!(w.phase("gram"), "success");
    assert_eq!(w.saved_fleet("gram").unwrap().members.len(), 2);

    // Once gram unlocks, it auto-adopts mbp and keeps all 3 members across restart.
    w.defer_input("gram", Input::KeyringLocked(false));
    w.run_until(12_000, |w| {
        w.saved_fleet("gram").is_some_and(|f| f.members.len() == 3)
            && w.has_device("gram", "mbp", false)
    });
    assert!(both_hold_each_other(&w));
    assert!(
        w.has_device("gram", "mbp", false)
            && w.has_device("mbp", "gram", false)
            && w.has_device("xps", "mbp", false)
    );
    assert_eq!(w.saved_fleet("gram").expect("gram fleet saved").members.len(), 3);
    w.restart("gram");
    w.run_for(2_000);
    assert!(w.has_device("gram", "mbp", false));
}

#[test]
fn removed_member_revoked_after_admin_restart_and_sleeping_peer_catches_up() {
    let mut w = World::joined_trio();
    let old_admin_pk = w.saved_fleet("gram").unwrap().admin_pk;
    let old_key = w.saved_fleet("gram").unwrap().key.clone();

    // Put gram's keyring to sleep AND simulate mbp missing the initial revocation burst while
    // xps removes mbp (rotating K_epoch + admin_pk with a new passphrase).
    w.defer_input("gram", Input::KeyringLocked(true));
    w.drop_letter("xps", "revoked");
    assert!(w.remove_member_revoking("xps", "mbp", "secret", Some("newpass")));
    w.run_for(6_000);
    let xps_after = w.saved_fleet("xps").unwrap();
    assert_eq!(xps_after.members.len(), 2);
    assert_ne!(xps_after.admin_pk, old_admin_pk);
    assert_ne!(xps_after.key, old_key);
    assert!(!w.has_device("xps", "mbp", false));
    assert!(w.enrolled("mbp"), "mbp missed initial revocation");
    assert_eq!(w.saved_fleet("mbp").unwrap().key, old_key);

    // When gram unlocks and advertises stale-epoch presence, xps pushes the signed RosterSync.
    w.defer_input("gram", Input::KeyringLocked(false));
    w.run_until(12_000, |w| w.saved_fleet("gram").is_some_and(|f| f.epoch == xps_after.epoch));
    let gram_after = w.saved_fleet("gram").unwrap();
    assert_eq!(gram_after.epoch, xps_after.epoch);
    assert_eq!(gram_after.admin_pk, xps_after.admin_pk);
    assert_eq!(gram_after.key, xps_after.key);
    assert_eq!(gram_after.members.len(), 2);
    assert!(!w.has_device("gram", "mbp", false));
    assert!(!w.unlock_admin("gram", "secret"));
    assert!(w.unlock_admin("gram", "newpass"));
    assert_eq!(w.saved_fleet("mbp").unwrap().key, old_key);

    // Admin restarts! Persisted revoked_proofs must survive restart so once mbp's stale-epoch
    // presence is heard again, restarted xps re-sends Letter::Revoked and mbp clears its fleet.
    w.restart("xps");
    w.allow_letter("xps", "revoked");
    w.run_until(30_000, |w| !w.enrolled("mbp"));
    assert!(!w.enrolled("mbp"), "restarted admin must still revoke offline removed member");
}

#[test]
fn revocation_failure_modes_expose_zero_authority_and_never_reactivate() {
    let mut w = World::joined_trio();
    let old_epoch = w.saved_fleet("xps").unwrap().epoch;
    assert!(w.unlock_admin("mbp", "secret"));
    assert_eq!(w.status("mbp")["fleet"]["admin_unlocked"], true);
    assert_eq!(w.status("mbp")["fleet"]["admin_persisted"], true);
    assert!(w.status("mbp")["fleet"]["epoch"].as_u64().unwrap_or(0) >= 2);

    // Keep surviving peer gram on the pre-rotation roster and fail BOTH every revocation
    // persistence attempt and every keyring deletion on mbp.
    w.drop_letter("xps", "roster_sync");
    w.fail_keyring_clear("mbp");
    w.fail_revocation_persist("mbp", 20);
    assert!(w.remove_member_revoking("xps", "mbp", "secret", None));
    w.run_for(5_000);
    assert_eq!(w.saved_fleet("xps").unwrap().epoch, old_epoch + 1);
    assert_eq!(w.saved_fleet("gram").unwrap().epoch, old_epoch);
    assert!(w.saved_fleet("mbp").is_some(), "keyring still holds pre-revocation roster");
    assert!(w.revocations("mbp").is_empty(), "no durable revocation marker persisted yet");

    // revocation_pending exposes zero authority in status and leaks zero peers even when locked.
    let st = w.status("mbp");
    assert_eq!(st["fleet"]["enrolled"], false);
    assert_eq!(st["fleet"]["admin_unlocked"], false);
    assert_eq!(st["fleet"]["admin_persisted"], false);
    assert_eq!(st["fleet"]["epoch"], 0);
    assert!(st["fleet_preference"].is_null());
    w.lock_keyring("mbp");
    w.run_for(500);
    assert!(!w.has_device("mbp", "xps", false));
    assert!(!w.has_device("mbp", "gram", false));
    w.unlock_keyring("mbp");
    w.run_for(500);

    // Restart mbp BEFORE any persistence or keyring deletion has succeeded while suppressing
    // redelivery of Letter::Revoked: even with lagging gram answering on old_epoch, mbp stays
    // suspended and cannot reactivate.
    w.drop_letter("xps", "revoked");
    w.restart("mbp");
    w.run_until(12_000, |w| w.sent_letter_count("gram", "mbp", "roster_confirmation") > 0);
    w.run_for(2_000);
    assert!(
        w.sent_letter_count("gram", "mbp", "roster_confirmation") > 0,
        "lagging peer gram should have answered mbp's challenge on the pre-rotation roster"
    );
    assert!(
        !w.enrolled("mbp"),
        "revoked member must stay suspended when only a lagging surviving peer confirms old_epoch"
    );
    assert_eq!(w.status("mbp")["fleet"]["revalidating"], true);
    assert!(!w.has_device("mbp", "gram", false));
    assert!(!w.has_device("mbp", "xps", false));

    // Once revocation persistence succeeds after transient backoff failures (while keyring delete
    // still fails), a subsequent restart rejects the retained roster using persisted revocations.bin.
    w.fail_revocation_persist("mbp", 2);
    w.allow_letter("xps", "revoked");
    w.run_until(15_000, |w| !w.revocations("mbp").is_empty());
    assert!(!w.revocations("mbp").is_empty(), "revocations.bin should commit on 3rd attempt");
    assert!(w.saved_fleet("mbp").is_some(), "simulated keyring kept pre-revocation roster");
    w.drop_letter("xps", "revoked");
    w.restart("mbp");
    w.run_for(4_000);
    assert!(!w.enrolled("mbp"), "restarted host must reject retained pre-revocation roster");

    // Restart lagging surviving peer gram, restore xps delivery and mbp keyring deletion:
    // gram recovers via xps's higher-epoch RosterSync and mbp clears its keyring.
    w.restart("gram");
    w.clear_keyring_clear_failure("mbp");
    w.clear_revocation_persist_failure("mbp");
    w.allow_letter("xps", "roster_sync");
    w.allow_letter("xps", "revoked");
    w.run_until(20_000, |w| w.enrolled("gram") && w.saved_fleet("mbp").is_none());
    assert!(w.enrolled("gram"), "surviving lagging peer must activate via higher-epoch RosterSync");
    assert_eq!(w.saved_fleet("gram").unwrap().epoch, old_epoch + 1);
    assert!(!w.enrolled("mbp"));
    assert!(w.saved_fleet("mbp").is_none());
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
    assert!(w.dropped_fragments() > 0);
    assert!(!w.enrolled("xps"));
    w.replay_letter("gram", "roster_confirmation");
    w.run_for(1_000);
    assert!(!w.enrolled("xps"));
    assert_eq!(w.status("xps")["fleet"]["revalidating"], true);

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
    assert!(w.saved_fleet("gram").unwrap().epoch < latest.epoch);
    assert!(w.saved_fleet("mbp").is_none());
    let sent = w.sent_letter_count("xps", "gram", "roster_sync");
    w.restart("xps");
    w.restart("gram");
    w.run_for(6_000);
    assert!(!w.enrolled("gram") && !w.enrolled("xps"));

    // Losing the first catch-up must not activate either member or preclude a retry.
    let receipts = w.sent_letter_count("gram", "xps", "roster_ack");
    w.drop_letter("gram", "roster_confirmation");
    w.allow_letter("xps", "roster_sync");
    w.run_until(30_000, |w| {
        w.enrolled("gram") && w.sent_letter_count("gram", "xps", "roster_ack") > receipts
    });
    assert!(w.sent_letter_count("xps", "gram", "roster_sync") > sent);
    assert_eq!(w.saved_fleet("gram").unwrap().envelope_hash(), latest.envelope_hash());
    assert!(w.enrolled("gram"));
    assert!(w.sent_letter_count("gram", "xps", "roster_ack") > receipts);
    assert!(!w.enrolled("xps"), "a sync receipt cannot confirm the sender's membership");

    w.allow_letter("gram", "roster_confirmation");
    w.run_until(15_000, both_hold_each_other);
    assert!(both_hold_each_other(&w));
    assert!(!w.enrolled("mbp") && w.saved_fleet("mbp").is_none());
}

#[test]
fn last_remaining_member_can_invite_into_the_same_fleet_after_restart() {
    let mut w = World::trio();
    w.set_case(false);
    w.enroll("gram", "xps");
    assert!(w.remove_member_revoking("gram", "xps", "secret", None));
    w.run_until(15_000, |w| w.saved_fleet("xps").is_none());
    let solo = w.saved_fleet("gram").unwrap();
    assert_eq!(solo.members.len(), 1);
    assert!(w.saved_fleet("xps").is_none());
    w.restart("gram");
    w.run_for(2_000);
    assert!(w.enrolled("gram"));
    assert_eq!(w.status("gram")["fleet"]["revalidating"], false);
    w.enroll("gram", "mbp");
    assert!(w.enrolled("mbp"));
    assert_eq!(w.saved_fleet("mbp").unwrap().id, solo.id);
    assert!(!w.enrolled("xps"));
}

#[test]
fn removal_between_confirmations_cannot_keep_the_old_roster_active() {
    let mut w = World::joined_trio();
    let before = w.sent_letter_count("xps", "mbp", "roster_confirmation");
    w.drop_letter("gram", "roster_confirmation");
    w.restart("mbp");
    w.run_until(7_000, |w| w.sent_letter_count("xps", "mbp", "roster_confirmation") > before);
    assert!(w.sent_letter_count("xps", "mbp", "roster_confirmation") > before);
    assert!(!w.enrolled("mbp"));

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
    assert!(w.saved_fleet("mbp").is_none() && !w.enrolled("mbp"));
    assert!(both_hold_each_other(&w));
}

#[test]
fn continuous_confirmation_survives_lost_renewal_and_recovers_after_absence() {
    let mut w = World::joined_trio();
    let saved = w.saved_fleet("mbp").unwrap().envelope_hash();
    let before = w.sent_letter_count("gram", "mbp", "roster_confirmation");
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
    for _ in 0..130 {
        w.run_for(500);
        for host in ["xps", "gram", "mbp"] {
            assert!(w.enrolled(host), "{host} lost a healthy lease");
        }
    }
    w.drop_letter("gram", "roster_confirmation");
    w.run_until(32_000, |w| !w.enrolled("mbp"));
    assert!(!w.enrolled("mbp"));
    assert_eq!(w.status("mbp")["fleet"]["revalidating"], true);
    assert_eq!(w.saved_fleet("mbp").unwrap().envelope_hash(), saved);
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

    // While xps and gram are active on epoch 2, deliver a winning same-epoch roster (same epoch,
    // same fleet.key, higher issued_at, different envelope hash) to both while mbp is offline.
    // Both must immediately rebuild confirmations and stay suspended until mbp confirms too.
    let winning = w.build_same_epoch_roster("xps", &["xps", "gram", "mbp"]);
    assert_eq!(winning.epoch, initial.epoch);
    assert_eq!(winning.key, initial.key);
    assert_ne!(winning.envelope_hash(), initial.envelope_hash());
    w.deliver_roster_sync("gram", "xps", &winning, [0xf1; 8]);
    w.deliver_roster_sync("xps", "gram", &winning, [0xf2; 8]);
    w.run_for(6_000);

    for host in ["xps", "gram"] {
        assert_eq!(
            w.saved_fleet(host).unwrap().envelope_hash(),
            winning.envelope_hash(),
            "{host} should commit the winning same-epoch signed roster"
        );
        assert!(
            !w.enrolled(host),
            "same-epoch swap on {host} must rebuild confirmations and stay suspended while mbp is offline"
        );
        assert_eq!(w.status(host)["fleet"]["revalidating"], true);
    }

    // Once mbp returns and commits the winning same-epoch roster, all three confirm on the new
    // signed roster hash and activate.
    w.set_offline("mbp", false);
    w.deliver_roster_sync("xps", "mbp", &winning, [0xf3; 8]);
    w.run_until(15_000, |w| w.enrolled("xps") && w.enrolled("gram") && w.enrolled("mbp"));
    for host in ["xps", "gram", "mbp"] {
        assert!(w.enrolled(host), "{host} should activate once every member confirms new roster");
        assert_eq!(w.saved_fleet(host).unwrap().envelope_hash(), winning.envelope_hash());
    }
}

#[test]
fn session_admin_fails_closed_on_suspend_keyring_lock_and_ttl_even_with_live_leases() {
    let mut w = World::joined_pair();
    assert!(w.unlock_session_admin("xps", "secret"));
    assert_eq!(w.status("xps")["fleet"]["admin_unlocked"], true);
    assert_eq!(w.status("xps")["fleet"]["admin_persisted"], false);

    // Suspend/resume clears session-only admin even after pairwise confirmation recovers.
    w.suspend("xps");
    w.run_for(500);
    w.resume("xps");
    w.run_until(12_000, |w| w.enrolled("xps"));
    assert!(w.enrolled("xps"));
    assert_eq!(w.status("xps")["fleet"]["admin_unlocked"], false);

    // Keyring lock/unlock clears session-only admin even after pairwise confirmation recovers.
    assert!(w.unlock_session_admin("xps", "secret"));
    assert_eq!(w.status("xps")["fleet"]["admin_unlocked"], true);
    w.lock_keyring("xps");
    w.run_for(500);
    w.unlock_keyring("xps");
    w.run_until(12_000, |w| w.enrolled("xps"));
    assert!(w.enrolled("xps"));
    assert_eq!(w.status("xps")["fleet"]["admin_unlocked"], false);

    // Monotonic TTL expires session-only admin even while pairwise fleet leases renew continuously.
    assert!(w.unlock_session_admin("xps", "secret"));
    assert_eq!(w.status("xps")["fleet"]["admin_unlocked"], true);
    w.run_for(fleetpods::fleet::members::ADMIN_SESSION_TTL_MS + 1_000);
    assert!(w.enrolled("xps"), "healthy fleet leases must stay continuously renewed");
    assert_eq!(
        w.status("xps")["fleet"]["admin_unlocked"],
        false,
        "session-only admin must expire monotonically at ADMIN_SESSION_TTL_MS"
    );
}

#[test]
fn trio_beacon_efficiency_handover_fallback_and_lossy_takeovers_never_pause() {
    let mut w = World::joined_trio();
    w.open_case_on("mbp");
    w.connect("mbp", 6_000);
    w.connect("xps", 6_000);
    w.play("mbp");
    w.run_for(4_000);
    assert!(w.seat_up("mbp") && w.seat_up("xps") && !w.seat_up("gram"));

    // 1. Clean 30-second steady-state window: O(N) broadcast beacons stay within budget and use
    //    zero Control channel traffic while keeping all 3 nodes active.
    w.reset_tx_counts();
    for step in 0..60 {
        w.run_for(500);
        for host in ["xps", "gram", "mbp"] {
            assert_eq!(
                w.status(host)["fleet"]["revalidating"],
                false,
                "{host} paused during idle efficiency measurement at t={}ms",
                (step + 1) * 500
            );
        }
    }
    for host in ["xps", "gram", "mbp"] {
        let beacon_tx = w.beacon_tx_count(host);
        let control_tx = w.control_tx_count(host);
        assert_eq!(
            control_tx, 0,
            "{host} emitted {control_tx} Control channel updates at idle (expected 0)"
        );
        assert!(
            beacon_tx <= 10,
            "{host} emitted {beacon_tx} Beacon updates in 30s at idle (budget <= 10)"
        );
    }

    // 2. Background activity on gram while [xps, mbp] are seated: stayer (mbp) immediately
    //    observes handover { outgoing: xps, incoming: gram } and clears it once gram joins.
    w.command("gram", "activity");
    let mut saw_handover = false;
    for _ in 0..20 {
        w.run_for(500);
        for host in ["mbp", "xps", "gram"] {
            assert_eq!(
                w.status(host)["fleet"]["revalidating"],
                false,
                "{host} paused during gram activity takeover"
            );
        }
        let h = &w.status("mbp")["fleet"]["routing"]["handover"];
        if h.is_object() {
            assert_eq!(h["outgoing"], w.host_address("xps").display());
            assert_eq!(h["incoming"], w.host_address("gram").display());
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
    assert!(saw_handover, "mbp never observed peer handover before gram joined");
    assert!(w.seat_up("gram") && w.seat_up("mbp") && !w.seat_up("xps"));
    assert!(w.status("mbp")["fleet"]["routing"]["handover"].is_null());

    // 3. Single-channel BLE adapter fallback: repeated takeovers across >1 full 30s lease window
    //    complete cleanly without pausing any host.
    for host in ["gram", "xps", "mbp"] {
        w.set_air_channels(host, 1);
    }
    let mut next = "xps";
    for _ in 0..4 {
        w.command(next, "activity");
        for _ in 0..20 {
            w.run_for(500);
            for host in ["xps", "gram", "mbp"] {
                assert_eq!(
                    w.status(host)["fleet"]["revalidating"],
                    false,
                    "{host} paused on 1-channel adapter fallback toward {next}"
                );
                assert_eq!(w.status(host)["fleet"]["enrolled"], true);
            }
        }
        assert!(w.seat_up(next), "{next} did not complete 1-channel takeover");
        next = if next == "xps" { "gram" } else { "xps" };
    }

    // 4. Lossy BLE (every initial slot dropped + 50% loss on streaming mbp = ~75% RX loss) across
    //    >2 full 30s lease windows with periodic background takeovers: zero pauses.
    for host in ["gram", "xps", "mbp"] {
        w.set_air_channels(host, 3);
        w.drop_initial_letter_slots(host, 1);
    }
    w.keep_one_of_n_letter_slots("mbp", 2);
    for step in 0..140 {
        if step > 0 && step % 40 == 0 {
            w.command(next, "activity");
            next = if next == "gram" { "xps" } else { "gram" };
        }
        w.run_for(500);
        for host in ["xps", "gram", "mbp"] {
            assert_eq!(
                w.status(host)["fleet"]["revalidating"],
                false,
                "{host} paused at t={}ms during lossy BLE soak",
                (step + 1) * 500
            );
            assert_eq!(
                w.status(host)["fleet"]["enrolled"],
                true,
                "{host} lost enrolled state at t={}ms",
                (step + 1) * 500
            );
        }
    }
}

#[test]
fn six_node_active_fleet_scales_without_pauses() {
    let mut w = World::joined_trio();
    w.unlock_admin("xps", "secret");
    for (idx, (name, mark)) in [("h4", 0x50u8), ("h5", 0x60), ("h6", 0x70)].into_iter().enumerate()
    {
        let expected_members = 4 + idx;
        w.add_host(name, mark);
        w.enroll("xps", name);
        w.run_until(15_000, |w| {
            w.enrolled(name)
                && w.saved_fleet("gram").is_some_and(|f| f.members.len() == expected_members)
        });
    }
    let hosts = ["gram", "xps", "mbp", "h4", "h5", "h6"];
    w.run_until(15_000, |w| {
        hosts.iter().all(|h| {
            w.enrolled(h) && w.saved_fleet(h).is_some_and(|f| f.members.len() == hosts.len())
        })
    });
    for host in hosts {
        assert!(w.enrolled(host), "{host} not active after 6-node enrollment");
    }

    w.open_case_on("mbp");
    w.connect("mbp", 6_000);
    w.play("mbp");
    // Let any post-enrollment RosterSync/RosterAck retries settle before measuring idle Control TX.
    for _ in 0..8 {
        w.reset_tx_counts();
        w.run_for(2_000);
        if hosts.iter().all(|h| w.control_tx_count(h) == 0) {
            break;
        }
    }
    w.reset_tx_counts();

    // Run 65 seconds (>2 full 30-second lease windows) across all 6 active nodes with lossy BLE
    // on the playing host: O(N) broadcast beacons keep every node active with zero Control TX.
    w.keep_one_of_n_letter_slots("mbp", 2);
    for step in 0..130 {
        w.run_for(500);
        for host in hosts {
            assert_eq!(
                w.status(host)["fleet"]["revalidating"],
                false,
                "{host} paused at t={}ms in 6-node fleet soak",
                (step + 1) * 500
            );
        }
    }
    for host in hosts {
        assert_eq!(
            w.control_tx_count(host),
            0,
            "{host} used Control channel at idle in 6-node fleet"
        );
    }
}
