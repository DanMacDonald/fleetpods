use crate::support::World;
#[test]
fn a29_the_panel_and_observer_drive_the_daemon_unchanged() {
    let mut w = World::pair();
    w.set_case(false);
    assert!(w.command("gram", "status").contains("\"schema_version\":1"));
    assert_eq!(w.command("gram", "activity").trim(), "accepted");
    w.play("gram");
    w.command("gram", "noise:anc");
    w.command("gram", "ear:both");
    w.run_for(12_000);
    w.invite("gram", "xps");
    w.run_for(12_000);
    w.submit("xps", "gram", "111111");
    w.run_for(12_000);
    assert!(
        w.status("xps")["fleet"]["code_attempt"].as_u64().unwrap_or(0) >= 1
            && w.phase("xps") == "incoming"
            && w.status("gram")["schema_version"] == 1
    );
}
#[test]
fn a30_roster_and_route_run_both_directions() {
    for (req, help) in [("gram", "xps"), ("xps", "gram")] {
        let mut w = World::joined_pair();
        w.open_case_on(help);
        w.connect(help, 6_000);
        let h_addr = w.host_address(help);
        w.pod_peers(help, vec![h_addr], Some(h_addr));
        w.run_for(6_000);
        assert_eq!(w.status(req)["fleet"]["roster"]["peers"].as_array().unwrap().len(), 1);
        assert_eq!(w.command(req, "activity").trim(), "accepted");
        w.run_for(6_000);
        assert!(
            w.status(req)["fleet"]["routing"]["phase"] != "waiting_admission" && w.seat_up(req)
        );
    }
}
#[test]
fn a31_disagreement_keeps_provenance_and_one_snapshot() {
    let mut w = World::pair();
    w.set_case(true);
    w.play("gram");
    w.settle();
    w.remote_playing("iphone");
    w.settle();
    let s = w.status("gram");
    assert_eq!(
        (&s["reported_ownership"], &s["audio_source_local"], &s["audio_owner"]["holder"]),
        (&0.into(), &0.into(), &"remote".into())
    );
    assert!(
        s["ownership_updated_ms"].as_u64().unwrap_or(0) > 0
            && s["source_updated_ms"].as_u64().unwrap_or(0) > 0
    );
    assert_eq!(w.holder("xps"), "remote");
    let again = w.status("gram");
    assert_eq!(
        (&again["audio_owner"], &again["reported_ownership"]),
        (&s["audio_owner"], &s["reported_ownership"])
    );
}
#[test]
fn a32_only_the_current_operation_moves() {
    let mut w = World::single();
    w.set_case(true);
    w.command("gram", "connect");
    w.fail_connect("gram");
    w.settle();
    assert_eq!(w.stage("gram"), "retrying");
    w.command("gram", "handoff:release");
    w.settle();
    w.command("gram", "connect");
    w.fail_connect("gram");
    w.settle();
    assert_eq!(
        (
            w.stage("gram").as_str(),
            w.connect_attempts("gram"),
            &w.status("gram")["control_connection"]["recovering"]
        ),
        ("retrying", 1, &true.into())
    );
}
