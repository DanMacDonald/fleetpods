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
    let mut w = World::trio();
    w.set_case(false);
    w.enroll("gram", "xps");
    assert!(both_hold_each_other(&w));

    // xps invites mbp; mbp's authenticated sealed presence propagates membership to gram.
    w.enroll("xps", "mbp");
    w.run_for(12_000);
    assert!(w.enrolled("mbp"));
    assert!(w.has_device("gram", "mbp", false));
    assert!(w.has_device("mbp", "gram", false));
    assert!(w.has_device("xps", "mbp", false));
    let gram_saved = w.saved_fleet("gram").expect("gram fleet saved");
    assert_eq!(gram_saved.members.len(), 3);

    // Adopted third member survives restart on gram.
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
    for host in ["gram", "xps"] {
        let after = w.saved_fleet(host).expect("membership survives retry");
        assert!(after.id == saved.id && after.key == saved.key);
    }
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
