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
    w.run_for(12_000);
    assert!(!w.seat_up("gram") && !w.seat_up("xps"));
    assert!(w.has_device("gram", "xps", true) && w.has_device("xps", "gram", true));
    w.invite("gram", "xps");
    w.run_for(12_000);
    assert_eq!(w.phase("xps"), "incoming");
    assert!(matches!(w.phase("gram").as_str(), "inviting" | "connecting"));
    assert!(!w.seat_up("gram"));
}

#[test]
fn a02_enrollment_without_pods_lists_both_members() {
    let mut w = closed_pair();
    w.enroll("gram", "xps");
    assert!(both_hold_each_other(&w));
}

#[test]
fn either_done_button_closes_both_success_dialogs() {
    for (sender, peer) in [("gram", "xps"), ("xps", "gram")] {
        let mut w = closed_pair();
        w.enroll("gram", "xps");
        assert_eq!(w.phase(sender), "success");
        assert_eq!(w.phase(peer), "success");
        w.dismiss(sender);
        assert_eq!(w.phase(sender), "idle");
        w.run_for(3_000);
        assert_eq!(w.phase(peer), "idle");
        assert!(both_hold_each_other(&w));
    }
}

#[test]
fn joiner_done_preserves_the_final_confirmation_if_the_first_copy_was_lost() {
    let mut w = closed_pair();
    w.drop_letter("xps", "done");
    w.enroll("gram", "xps");
    assert_eq!(w.phase("gram"), "waiting_done");
    assert_eq!(w.phase("xps"), "success");
    w.allow_letter("xps", "done");
    w.dismiss("xps");
    w.run_for(3_000);
    assert_eq!(w.phase("gram"), "idle");
    assert_eq!(w.phase("xps"), "idle");
    assert!(both_hold_each_other(&w));
}

#[test]
fn stale_done_cannot_close_a_new_pairing_between_the_same_hosts() {
    let mut w = closed_pair();
    w.enroll("gram", "xps");
    let old = w.fleet_str("gram", "id").unwrap();
    w.dismiss("gram");
    w.run_for(3_000);
    w.command("xps", "panel:open");
    w.enroll("gram", "xps");
    assert_ne!(w.fleet_str("gram", "id").unwrap(), old);
    w.command("gram", &format!(r#"fleet:{{"action":"dismiss","id":"{old}"}}"#));
    w.replay_letter("gram", "dismiss");
    w.run_for(1_000);
    assert_eq!(w.phase("gram"), "success");
    assert_eq!(w.phase("xps"), "success");
}

#[test]
fn done_does_not_wait_for_or_interrupt_another_members_update() {
    use fleetpods::step::Input;

    let mut w = World::trio();
    w.set_case(false);
    w.enroll("gram", "xps");
    w.unlock_admin("xps", "secret");
    w.defer_input("gram", Input::KeyringLocked(true));
    w.enroll("xps", "mbp");
    assert_eq!(w.phase("mbp"), "success");
    assert_eq!(w.saved_fleet("mbp").unwrap().members.len(), 3);
    w.dismiss("mbp");
    w.run_for(3_000);
    assert_eq!(w.phase("mbp"), "idle");
    assert_eq!(w.phase("xps"), "idle");
    assert_eq!(w.phase("gram"), "success");
    assert_eq!(w.saved_fleet("gram").unwrap().members.len(), 2);
    w.defer_input("gram", Input::KeyringLocked(false));
    w.run_for(12_000);
    assert!(w.has_device("gram", "mbp", false));
    assert_eq!(w.saved_fleet("gram").unwrap().members.len(), 3);
}

#[test]
fn a03_cancel_then_invite_again_can_finish() {
    let mut w = closed_pair();
    w.invite("gram", "xps");
    w.run_for(12_000);
    w.cancel("xps");
    w.run_for(12_000);
    w.enroll("gram", "xps");
    assert_eq!(w.phase("gram"), "success");
    assert!(both_hold_each_other(&w));
}

#[test]
fn a04_reverse_invite_after_cancel_has_no_abandoned_key() {
    let mut w = closed_pair();
    w.invite("gram", "xps");
    w.run_for(12_000);
    w.cancel("gram");
    w.advance(1_000);
    w.run_for(12_000);
    w.enroll("xps", "gram");
    assert!(both_hold_each_other(&w));
    assert_eq!(w.status("gram")["fleet"]["error"], "");
}

#[test]
fn a05_restart_does_not_keep_an_empty_fleet() {
    let mut w = closed_pair();
    w.invite("gram", "xps");
    w.run_for(12_000);
    w.cancel("gram");
    w.restart("gram");
    w.restart("xps");
    w.run_for(12_000);
    w.enroll("xps", "gram");
    assert!(both_hold_each_other(&w));
}

#[test]
fn a06_wrong_code_then_right_code_on_the_same_invitation() {
    let mut w = closed_pair();
    w.invite("gram", "xps");
    w.run_for(12_000);
    let code = w.fleet_str("gram", "code").expect("invitation code");
    w.submit("xps", "gram", if code == "999999" { "999998" } else { "999999" });
    w.run_for(12_000);
    assert!(w.status("xps")["fleet"]["code_attempt"].as_u64().unwrap_or(0) >= 1);
    assert_ne!(w.phase("xps"), "success");
    w.submit("xps", "gram", &code);
    w.run_for(12_000);
    assert!(both_hold_each_other(&w));
}

#[test]
fn a07_five_wrong_codes_and_a_replay_do_not_enroll() {
    let mut w = closed_pair();
    w.invite("gram", "xps");
    w.run_for(12_000);
    let code = w.fleet_str("gram", "code").expect("invitation code");
    let wrong = if code == "000000" { "000001" } else { "000000" };
    for _ in 0..5 {
        w.submit("xps", "gram", wrong);
        w.run_for(12_000);
    }
    assert_eq!(w.phase("gram"), "error");
    assert!(!w.enrolled("gram") && !w.enrolled("xps"));
    w.replay_letter("gram", "offer");
    w.run_for(12_000);
    assert!(!w.enrolled("gram") && !w.enrolled("xps"));
}

#[test]
fn a08_opposing_invites_and_a_late_cancel_stay_isolated() {
    let mut w = closed_pair();
    w.invite("gram", "xps");
    w.invite("xps", "gram");
    w.run_for(12_000);
    let stale = w.fleet_str("gram", "id").unwrap_or_default();
    w.command("xps", &format!(r#"fleet:{{"action":"cancel","id":"{stale}"}}"#));
    w.run_for(12_000);
    assert_ne!(w.phase("gram"), "success");
    assert_ne!(w.phase("xps"), "success");
    w.enroll("gram", "xps");
    assert!(both_hold_each_other(&w));
}

#[test]
fn third_host_invited_by_one_member_auto_adopts_on_the_third_peer() {
    let mut w = World::joined_trio();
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
fn a09_a_lost_final_ack_survives_restart() {
    let mut w = closed_pair();
    w.drop_letter("xps", "done");
    w.enroll("gram", "xps");
    assert!(w.dropped_fragments() > 0 && both_hold_each_other(&w));
    assert_ne!(w.phase("gram"), "success");
    let saved = w.saved_fleet("gram").expect("verified membership was saved");
    w.restart("gram");
    w.restart("xps");
    w.run_for(12_000);
    assert!(both_hold_each_other(&w));
    w.command("xps", "panel:open");
    w.enroll("gram", "xps");
    assert!(both_hold_each_other(&w));
    let gram_after = w.saved_fleet("gram").expect("gram membership survives retry");
    let xps_after = w.saved_fleet("xps").expect("xps membership survives retry");
    assert_eq!(gram_after.id, saved.id);
    assert_eq!(xps_after.id, saved.id);
    assert_eq!(gram_after.admin_pk, saved.admin_pk);
    assert_eq!(xps_after.admin_pk, saved.admin_pk);
    assert!(gram_after.epoch > saved.epoch && gram_after.key != saved.key);
    assert_eq!(gram_after.key, xps_after.key);
}

#[test]
fn removed_member_is_revoked_and_sleeping_peer_catches_up_via_old_keys() {
    use fleetpods::step::Input;

    let mut w = World::joined_trio();
    let old_admin_pk = w.saved_fleet("gram").unwrap().admin_pk;
    let old_key = w.saved_fleet("gram").unwrap().key.clone();

    // Put gram's keyring to sleep while xps removes mbp (rotating K_epoch + admin_pk).
    w.defer_input("gram", Input::KeyringLocked(true));
    assert!(w.remove_member("xps", "mbp", "secret", Some("newpass")));
    w.run_for(6_000);
    let xps_after = w.saved_fleet("xps").unwrap();
    assert_eq!(xps_after.members.len(), 2);
    assert_ne!(xps_after.admin_pk, old_admin_pk);
    assert_ne!(xps_after.key, old_key);
    assert!(!w.has_device("xps", "mbp", false));

    // When gram unlocks and advertises stale-epoch presence, xps pushes the signed RosterSync.
    w.defer_input("gram", Input::KeyringLocked(false));
    w.run_for(12_000);
    let gram_after = w.saved_fleet("gram").unwrap();
    assert_eq!(gram_after.epoch, xps_after.epoch);
    assert_eq!(gram_after.admin_pk, xps_after.admin_pk);
    assert_eq!(gram_after.key, xps_after.key);
    assert_eq!(gram_after.members.len(), 2);
    assert!(!w.has_device("gram", "mbp", false));
    // Old passphrase no longer works; new passphrase unlocks admin on gram.
    assert!(!w.unlock_admin("gram", "secret"));
    assert!(w.unlock_admin("gram", "newpass"));
    // Removed mbp never learned the new epoch key.
    assert_eq!(w.saved_fleet("mbp").unwrap().key, old_key);
}

#[test]
fn locked_member_challenges_for_admin_on_join_request_when_panel_open() {
    let mut w = World::trio();
    w.set_case(false);
    w.enroll("gram", "xps");
    assert_eq!(w.status("gram")["fleet"]["admin_unlocked"], true);
    assert_eq!(w.status("xps")["fleet"]["admin_unlocked"], false);

    // xps opens its panel (still a locked member) and mbp clicks Join fleet on xps.
    w.command("xps", "panel:open");
    let xps_addr = w.host_address("xps").display();
    w.command("mbp", &format!(r#"fleet:{{"action":"join","address":"{xps_addr}","name":"xps"}}"#));
    w.run_for(4_000);
    assert_eq!(w.phase("xps"), "awaiting_admin");
    assert_eq!(w.phase("mbp"), "waiting_offer");

    // Unlocking admin on xps immediately sends Offer and lets mbp enter the 6-digit code.
    assert!(w.unlock_admin("xps", "secret"));
    w.run_for(4_000);
    let code = w.fleet_str("xps", "code").expect("code shown after admin unlock");
    w.submit("mbp", "xps", &code);
    w.run_for(12_000);
    assert_eq!(w.phase("xps"), "success");
    assert_eq!(w.phase("mbp"), "success");
    assert_eq!(w.saved_fleet("gram").unwrap().members.len(), 3);
}

#[test]
fn a10_populated_inaccessible_and_empty_keyrings_differ() {
    let mut pop = closed_pair();
    pop.enroll("gram", "xps");
    pop.lock_keyring("gram");
    pop.restart("gram");
    pop.run_for(12_000);
    assert!(pop.invite("gram", "xps").starts_with("error:"));
    assert!(pop.has_device("gram", "xps", false));

    let mut empty = closed_pair();
    empty.restart("gram");
    empty.run_for(12_000);
    empty.enroll("gram", "xps");
    assert!(both_hold_each_other(&empty));
}

#[test]
fn revocation_persists_across_restart_even_when_keyring_delete_fails() {
    let mut w = World::joined_trio();
    w.fail_keyring_clear("mbp");
    w.fail_revocation_persist("mbp", 2);
    assert!(w.remove_member_revoking("xps", "mbp", "secret", None));
    // First two disk persistence attempts fail (0s and +1s backoff); third commits revocations.bin
    // after +5s backoff while keyring deletion keeps failing (keeping mbp suspended and retrying).
    w.run_for(12_000);
    assert!(w.saved_fleet("mbp").is_some(), "simulated keyring kept pre-revocation roster");

    // Restarting while the keyring still holds the pre-revocation roster must reject it using the
    // durably persisted revocation record.
    w.restart("mbp");
    w.run_for(4_000);
    assert!(!w.enrolled("mbp"), "restarted host must reject retained pre-revocation roster");
}

#[test]
fn admin_restart_delivers_undelivered_revocation_to_offline_member() {
    let mut w = World::joined_trio();
    // Simulate mbp missing the initial revocation burst when xps removes it.
    w.drop_letter("xps", "revoked");
    assert!(w.remove_member_revoking("xps", "mbp", "secret", None));
    w.run_for(6_000);
    assert!(w.enrolled("mbp"), "mbp missed initial revocation");

    // Admin restarts! Persisted revoked_proofs must survive restart so once mbp's stale-epoch
    // presence is heard again, restarted xps re-sends Letter::Revoked and mbp clears its fleet.
    w.restart("xps");
    w.allow_letter("xps", "revoked");
    w.run_for(30_000);
    assert!(!w.enrolled("mbp"), "restarted admin must still revoke offline removed member");
}

#[test]
fn revocation_before_any_write_or_delete_does_not_reactivate_on_restart() {
    let mut w = World::joined_trio();
    // Fail BOTH every revocation persistence attempt and every keyring deletion on mbp.
    w.fail_keyring_clear("mbp");
    w.fail_revocation_persist("mbp", 20);
    assert!(w.remove_member_revoking("xps", "mbp", "secret", None));
    // Let xps and gram converge to the rotated epoch while every revocation write and keyring
    // deletion on mbp fails (so ZERO durable marker or keyring deletion has succeeded).
    w.run_for(8_000);
    assert_eq!(w.saved_fleet("gram").unwrap().epoch, w.saved_fleet("xps").unwrap().epoch);
    assert!(!w.enrolled("mbp"), "suspended member must not appear enrolled");
    assert!(w.saved_fleet("mbp").is_some(), "keyring still holds pre-revocation roster");
    assert!(w.revocations("mbp").is_empty(), "no durable revocation marker persisted yet");

    // Restart mbp BEFORE any persistence or keyring deletion has succeeded, and suppress
    // redelivery of Letter::Revoked so mbp cannot rely on receiving a fresh revocation yet.
    w.drop_letter("xps", "revoked");
    w.restart("mbp");
    w.run_for(10_000);
    assert!(
        !w.enrolled("mbp"),
        "restarted host must not reactivate retained pre-revocation fleet without fresh confirmation"
    );
    assert!(!w.has_device("mbp", "xps", false));

    // Once redelivery and storage recover, the restarted host commits revocation and clears keyring.
    w.clear_keyring_clear_failure("mbp");
    w.clear_revocation_persist_failure("mbp");
    w.allow_letter("xps", "revoked");
    w.run_for(15_000);
    assert!(!w.enrolled("mbp"));
    assert!(w.saved_fleet("mbp").is_none());
}

#[test]
fn startup_retries_a_lost_confirmation_and_ignores_an_earlier_reply() {
    let mut w = World::joined_pair();
    w.restart("xps");
    w.run_for(10_000);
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
    w.run_for(12_000);
    assert!(both_hold_each_other(&w));
}

#[test]
fn revocation_with_lagging_surviving_peer_does_not_reactivate_on_restart() {
    let mut w = World::joined_trio();
    let old_epoch = w.saved_fleet("xps").unwrap().epoch;
    // Keep surviving peer gram on the pre-rotation roster (modeling an offline member during
    // removal) and fail every revocation marker write and keyring deletion on mbp.
    w.drop_letter("xps", "roster_sync");
    w.fail_keyring_clear("mbp");
    w.fail_revocation_persist("mbp", 20);
    assert!(w.remove_member_revoking("xps", "mbp", "secret", None));
    w.run_for(4_000);
    assert_eq!(w.saved_fleet("xps").unwrap().epoch, old_epoch + 1);
    assert_eq!(w.saved_fleet("gram").unwrap().epoch, old_epoch);
    assert!(w.saved_fleet("mbp").is_some());
    assert!(w.revocations("mbp").is_empty());

    // Suppress revocation redelivery and restart mbp while lagging gram is online on old_epoch.
    w.drop_letter("xps", "revoked");
    w.restart("mbp");
    w.run_for(12_000);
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

    // Also restart lagging surviving peer gram while mbp is revoked, then restore xps delivery
    // and mbp storage: gram must recover via xps's higher-epoch RosterSync and mbp must clear.
    w.restart("gram");
    w.clear_keyring_clear_failure("mbp");
    w.clear_revocation_persist_failure("mbp");
    w.allow_letter("xps", "roster_sync");
    w.allow_letter("xps", "revoked");
    w.run_for(20_000);
    assert!(w.enrolled("gram"), "surviving lagging peer must activate via higher-epoch RosterSync");
    assert_eq!(w.saved_fleet("gram").unwrap().epoch, old_epoch + 1);
    assert!(!w.enrolled("mbp"));
    assert!(w.saved_fleet("mbp").is_none());
}

#[test]
fn surviving_members_recover_after_both_restart_with_different_rosters() {
    let mut w = World::joined_trio();
    w.drop_letter("xps", "roster_sync");
    assert!(w.remove_member_revoking("xps", "mbp", "secret", None));
    w.run_for(15_000);
    let latest = w.saved_fleet("xps").unwrap();
    assert!(w.saved_fleet("gram").unwrap().epoch < latest.epoch);
    assert!(w.saved_fleet("mbp").is_none());
    let sent = w.sent_letter_count("xps", "gram", "roster_sync");
    w.restart("xps");
    w.restart("gram");
    w.run_for(10_000);
    assert!(!w.enrolled("gram") && !w.enrolled("xps"));

    // Losing the first catch-up must not activate either member or preclude a retry.
    let receipts = w.sent_letter_count("gram", "xps", "roster_ack");
    w.drop_letter("gram", "roster_confirmation");
    w.allow_letter("xps", "roster_sync");
    w.run_for(30_000);
    assert!(w.sent_letter_count("xps", "gram", "roster_sync") > sent);
    assert_eq!(w.saved_fleet("gram").unwrap().envelope_hash(), latest.envelope_hash());
    assert!(w.enrolled("gram"));
    assert!(w.sent_letter_count("gram", "xps", "roster_ack") > receipts);
    assert!(!w.enrolled("xps"), "a sync receipt cannot confirm the sender's membership");

    w.allow_letter("gram", "roster_confirmation");
    w.run_for(15_000);
    assert!(both_hold_each_other(&w));
    assert!(!w.enrolled("mbp") && w.saved_fleet("mbp").is_none());
}

#[test]
fn last_remaining_member_can_invite_into_the_same_fleet_after_restart() {
    let mut w = World::trio();
    w.set_case(false);
    w.enroll("gram", "xps");
    assert!(w.remove_member_revoking("gram", "xps", "secret", None));
    w.run_for(15_000);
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
    w.run_for(7_000);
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
    for _ in 0..300 {
        assert!(!w.enrolled("mbp") && !w.has_device("mbp", "gram", false));
        w.step_ms(100);
    }

    w.allow_letter("xps", "revoked");
    w.allow_letter("xps", "roster_sync");
    w.run_for(90_000);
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
    for _ in 0..900 {
        w.step_ms(100);
        for host in ["xps", "gram", "mbp"] {
            assert!(w.enrolled(host), "{host} lost a healthy lease");
        }
    }
    w.drop_letter("gram", "roster_confirmation");
    w.run_for(30_000);
    assert!(!w.enrolled("mbp"));
    assert_eq!(w.status("mbp")["fleet"]["revalidating"], true);
    assert_eq!(w.saved_fleet("mbp").unwrap().envelope_hash(), saved);
    w.allow_letter("gram", "roster_confirmation");
    w.run_for(15_000);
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
    w.run_for(12_000);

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
    w.run_for(15_000);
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
    w.run_for(12_000);
    assert!(w.enrolled("xps"));
    assert_eq!(w.status("xps")["fleet"]["admin_unlocked"], false);

    // Keyring lock/unlock clears session-only admin even after pairwise confirmation recovers.
    assert!(w.unlock_session_admin("xps", "secret"));
    assert_eq!(w.status("xps")["fleet"]["admin_unlocked"], true);
    w.lock_keyring("xps");
    w.run_for(500);
    w.unlock_keyring("xps");
    w.run_for(12_000);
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
fn revocation_pending_and_locked_keyring_expose_zero_authority_in_status() {
    let mut w = World::joined_trio();
    assert!(w.unlock_admin("mbp", "secret"));
    assert_eq!(w.status("mbp")["fleet"]["admin_unlocked"], true);
    assert_eq!(w.status("mbp")["fleet"]["admin_persisted"], true);
    assert!(w.status("mbp")["fleet"]["epoch"].as_u64().unwrap_or(0) >= 2);

    // Keep mbp stuck in revocation_pending by failing revocation persistence & keyring clear.
    w.fail_keyring_clear("mbp");
    w.fail_revocation_persist("mbp", 20);
    assert!(w.remove_member_revoking("xps", "mbp", "secret", None));
    w.run_for(5_000);

    let st = w.status("mbp");
    assert_eq!(st["fleet"]["enrolled"], false);
    assert_eq!(st["fleet"]["admin_unlocked"], false);
    assert_eq!(st["fleet"]["admin_persisted"], false);
    assert_eq!(st["fleet"]["epoch"], 0);
    assert!(st["fleet_preference"].is_null());

    // Even if keyring locks while revocation_pending, revoked peers must not appear in devices.
    w.lock_keyring("mbp");
    w.run_for(500);
    assert!(!w.has_device("mbp", "xps", false));
    assert!(!w.has_device("mbp", "gram", false));
}

#[test]
fn active_trio_never_pauses_under_lossy_ble_and_continuous_check_traffic() {
    let mut w = World::joined_trio();
    w.open_case_on("mbp");
    w.connect("mbp", 6_000);
    w.connect("xps", 6_000);
    w.play("mbp");
    w.run_for(4_000);

    // Model real A2DP BR/EDR BLE scan time-slicing observed across the 3-node fleet during
    // active BT takeovers: every v1 challenge/reply misses its initial TX slot on every host,
    // AND 50% of all remaining v1 slots on mbp (A2DP streaming) are lost (~75% total RX loss).
    for host in ["mbp", "xps", "gram"] {
        w.drop_initial_letter_slots(host, 1);
    }
    w.keep_one_of_n_letter_slots("mbp", 2);

    // Run 120 seconds (4 full 30-second lease cycles) of active 3-node fleet operation with
    // periodic background BT takeovers between gram and xps while mbp streams audio:
    // no host may ever enter revalidating ("fleet paused").
    let mut next_taker = "gram";
    for step in 0..240 {
        if step > 0 && step % 40 == 0 {
            w.command(next_taker, "activity");
            next_taker = if next_taker == "gram" { "xps" } else { "gram" };
        }
        w.run_for(500);
        for host in ["xps", "gram", "mbp"] {
            assert_eq!(
                w.status(host)["fleet"]["revalidating"],
                false,
                "{host} paused at t={}ms during 3-node active soak with lossy BLE",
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
