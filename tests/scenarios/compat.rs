use crate::support::World;
#[test]
fn a29_the_panel_and_observer_drive_the_daemon_unchanged() {
    let mut w = World::pair().case(false);
    assert!(w.cmd("gram", "status").contains("\"schema_version\":1"));
    assert_eq!(w.cmd("gram", "activity").trim(), "accepted");
    w.play("gram").cmd("gram", "noise:anc");
    w.cmd("gram", "ear:both");
    w.run_for(12_000).invite("gram", "xps");
    w.run_for(12_000).submit("xps", "gram", "111111");
    w.run_for(12_000);
    assert!(w.val("xps", "fleet.code_attempt").as_u64().unwrap_or(0) >= 1);
    assert!(w.phase("xps") == "incoming" && w.status("gram")["schema_version"] == 1);
}
#[test]
fn a30_roster_and_route_run_both_directions() {
    for (req, help) in [("gram", "xps"), ("xps", "gram")] {
        let mut w = World::joined_pair();
        let h_addr = w[help].addr();
        w.open_case_on(help)
            .connect(help, 6_000)
            .pod_peers(help, vec![h_addr], Some(h_addr))
            .run_for(6_000);
        assert_eq!(w.roster_peers(req).len(), 1);
        assert_eq!(w.cmd(req, "activity").trim(), "accepted");
        w.run_for(6_000);
        assert!(w.str_at(req, "fleet.routing.phase") != "waiting_admission" && w.seat_up(req));
    }
}
#[test]
fn a31_disagreement_keeps_provenance_and_one_snapshot() {
    let mut w = World::pair().case(true);
    w.play("gram").settle().remote_playing("iphone").settle();
    let s = w.status("gram");
    assert!(
        s["reported_ownership"] == 0
            && s["audio_source_local"] == 0
            && s["audio_owner"]["holder"] == "remote"
    );
    assert!(
        s["ownership_updated_ms"].as_u64().unwrap_or(0) > 0
            && s["source_updated_ms"].as_u64().unwrap_or(0) > 0
    );
    assert_eq!(w.holder("xps"), "remote");
    let again = w.status("gram");
    assert!(
        again["audio_owner"] == s["audio_owner"]
            && again["reported_ownership"] == s["reported_ownership"]
    );
}
#[test]
fn a32_only_the_current_operation_moves() {
    let mut w = World::single().case(true);
    w.cmd("gram", "connect");
    w.fail_connect("gram").settle();
    assert_eq!(w.stage("gram"), "retrying");
    w.cmd("gram", "handoff:release");
    w.settle().cmd("gram", "connect");
    w.fail_connect("gram").settle();
    assert!(w.stage("gram") == "retrying" && w["gram"].connect_attempts == 1);
    assert_eq!(w.val("gram", "control_connection.recovering"), true);
}
