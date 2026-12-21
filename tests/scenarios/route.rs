use crate::support::World;
use fleetpods::pods::setup::Observation;
use fleetpods::step::Input;
#[test]
fn a11_both_laptops_fill_seats_without_cancelling() {
    let mut w = World::pair().case(true).settled();
    w.cmd("gram", "activity");
    w.cmd("xps", "activity");
    w.settle();
    assert_eq!((w["gram"].connect_attempts, w["xps"].connect_attempts), (0, 0));
    w.step_ms(1_999);
    assert_eq!((w["gram"].connect_attempts, w["xps"].connect_attempts), (0, 0));
    w.step_ms(1);
    assert!(w.seat_up("gram") && w.seat_up("xps"));
    assert!(w.phase("gram") != "cancelled" && w.phase("xps") != "cancelled");
    assert_eq!((w["gram"].connect_attempts, w["xps"].connect_attempts), (1, 1));
}
#[test]
fn a12_a_transient_connect_retries_in_the_open() {
    let mut w = World::single().case(true).settled();
    w.cmd("gram", "activity");
    w.settle();
    assert_eq!(w["gram"].connect_attempts, 0);
    w.advance(2_000).fail_connect("gram").settle();
    assert!(w["gram"].connect_attempts == 1 && w.stage("gram") == "retrying");
    assert!(w.val("gram", "control_connection.next_retry_ms").as_u64().is_some());
    w.step_ms(999);
    assert_eq!(w["gram"].connect_attempts, 1);
    w.step_ms(1);
    assert!(w["gram"].connect_attempts == 2 && w.stage("gram") == "ready");
    assert!(w.str_at("gram", "control_connection.reason").is_empty());
}
#[test]
fn a13_admission_keeps_a_helper_when_a_slot_is_free() {
    let mut w = World::joined_pair().case(false).settled().case(true).settled();
    w.cmd("gram", "activity");
    w.run_for(12_000);
    assert!(w.seat_up("gram") && !w.seat_up("xps") && w["xps"].connect_attempts == 0);
    w.cmd("xps", "activity");
    w.wait(5_000, |w| w.seat_up("xps") && !w.status("xps")["fleet_outcome"].is_null());
    assert!(w.seat_up("gram") && w.val("xps", "fleet_outcome.result") == "joined_alongside");
}
#[test]
fn a14_busy_or_dropped_ack_stays_visible_and_does_not_repeat() {
    let mut w = World::joined_pair();
    w.open_case_on("gram").connect("gram", 6_000);
    assert!(w.seat_up("gram") && !w.seat_up("xps"));
    w.net.dropped_routes.insert("gram".into(), 2);
    w.cmd("xps", "activity");
    w.cmd("xps", "activity");
    w.settle();
    assert_eq!(w.str_at("xps", "fleet.routing.phase"), "waiting_admission");
    assert_eq!(w["xps"].connect_attempts, 0);
    w.wait(5_000, |w| w.seat_up("xps"));
    assert!(w.net.dropped_fragments >= 2 && w["xps"].connect_attempts == 1);
    w.cmd("xps", "disconnect");
    w.run_for(1_000);
    assert!(w.seat_up("gram") && !w.seat_up("xps"));
    w.net.dropped_routes.insert("gram".into(), 1);
    w.cmd("xps", "activity");
    w.settle();
    assert_eq!(w.str_at("xps", "fleet.routing.phase"), "waiting_admission");
    w.cmd("gram", "disconnect");
    w.play("xps").wait(5_000, |w| w.seat_up("xps") && w.holder("xps") == "local");
    assert_eq!(w.val("xps", "fleet_outcome.result"), "control_unavailable");
}
#[test]
fn a15_mouse_activity_does_not_take_the_iphone() {
    let mut w = World::joined_pair().case(true).settled();
    w.remote_playing("iphone").settle();
    w.cmd("gram", "activity");
    w.settle();
    let g = w.status("gram");
    assert!(w.holder("gram") == "remote" && g["remote_playing"] == true);
    assert_eq!(g["ownership_intent"], "none");
    w.connect("xps", 2_000);
    assert_eq!(w.stage("xps"), "ready");
    w.iphone_owns_with_relay("xps", true).settle();
    let s = w.status("xps");
    assert!(w.holder("xps") == "remote" && s["remote_playing"] == true);
    assert!(s["reported_ownership"] == 0 && !w["xps"].mic_shown && w["xps"].mic_starts == 0);
    w.iphone_owns_with_relay("xps", false).settle().mic("xps", 2, false, 500).step_ms(15_000);
    assert_eq!(w.cmd("xps", "activity").trim(), "ignored");
    w.settle();
    let s = w.status("xps");
    assert!(w.holder("xps") == "remote" && s["reported_ownership"] == 0);
    assert!(s["microphone"]["phase"] != "capturing" && !w["xps"].mic_shown);
    assert!(w["xps"].mic_starts == 0 && w["xps"].samples == 0);
    w.play("xps").settle();
    assert!(w.holder("xps") == "local" && w["xps"].mic_shown);
    assert_eq!(w.status("xps")["reported_ownership"], 1);
    w.mic("xps", 1, false, 500).settle();
    assert!(w["xps"].mic_starts == 1 && w["xps"].samples > 0);
    w.remote_playing("iphone").settle();
    let st = w.status("xps");
    assert!(w.holder("xps") == "remote" && st["reported_ownership"] == 0);
    assert!(st["remote_playing"] == true && st["want_omarchy_seat"] == false);
    assert!(
        !w["xps"].mic_shown && w["xps"].mic_stops == 1 && st["microphone"]["phase"] != "capturing"
    );
}
#[test]
fn a16_local_play_takes_audio_on_both_panels() {
    let mut w = World::pair().case(true);
    w.remote_playing("iphone").settle().step_ms(2_000).play("xps").settle();
    assert!(w.holder("xps") == "local" && w.holder("gram") == "remote" && w.seat_up("xps"));
    assert_eq!(w["xps"].selected_profile.as_deref(), Some("a2dp-sink-aac"));
}
#[test]
fn a17_repeated_switches_do_not_loop() {
    let mut w = World::pair().case(true).settled();
    w.step_ms(2_000);
    for _ in 0..3 {
        for h in ["gram", "xps"] {
            w.step_ms(100).cmd(h, "activity");
            w.play(h).settle();
        }
        w.step_ms(100).remote_playing("iphone").settle();
    }
    w.step_ms(100).cmd("gram", "activity");
    w.play("gram").settle();
    assert!(w.holder("gram") == "local" && w.holder("xps") == "remote");
    assert!((1..=4).contains(&w["gram"].connect_attempts));
}
#[test]
fn a18_profile_in_progress_is_not_a_control_failure() {
    let mut w = World::single().case(true);
    w.connect("gram", 0);
    assert!(w.stage("gram") == "ready" && w.str_at("gram", "control_connection.reason").is_empty());
}
#[test]
fn a19_apple_reconnect_drop_is_not_an_unexpected_failure() {
    let mut w = World::single().case(true);
    let ble_step = |w: &mut World, state: u8, ms: u64| {
        let mut p = vec![0x07, 0x19, 0x01, 0x27, 0x20, 0x22, 0x80, 0x08, 0, 0, state];
        p.resize(27, 0);
        w.defer_input("gram", Input::Proximity { address: w.pods(), payload: p });
        if ms > 0 {
            w.run_for(ms);
        }
    };
    w.connect("gram", 0);
    assert!(w.stage("gram") == "ready" && w.cmd("gram", "reconnect-peer").trim() == "accepted");
    w.fail_connect("gram").settle();
    assert_ne!(w.stage("gram"), "failed");
    assert_eq!(w.val("gram", "control_connection.peer_reconnect"), true);
    assert!(w.str_at("gram", "control_connection.reason").is_empty());
    w.run_for(10_000);
    assert_ne!(w.stage("gram"), "ready");
    let attempts = w["gram"].connect_attempts;
    ble_step(&mut w, 0x04, 6_000);
    ble_step(&mut w, 0x08, 0);
    w.cmd("gram", "activity");
    w.run_for(6_000);
    let st = w.status("gram");
    assert!(w["gram"].connect_attempts == attempts && st["waiting_for_playback"] == true);
    let cc = &st["control_connection"];
    assert!(cc["peer_reconnect"] == false && cc["peer_reconnect_error"] == "");
    w.play("gram").settle();
    assert!(w.stage("gram") == "ready" && w.cmd("gram", "reconnect-peer").trim() == "accepted");
    w.run_for(10_000);
    assert_ne!(w.stage("gram"), "ready");
    let after_drop = w["gram"].connect_attempts;
    ble_step(&mut w, 0x00, 3_000);
    ble_step(&mut w, 0x04, 4_000);
    assert_eq!(w["gram"].connect_attempts, after_drop);
    ble_step(&mut w, 0x05, 1_000);
    assert!(w["gram"].connect_attempts == after_drop && w.stage("gram") == "connecting");
    w.run_for(3_500);
    assert!(w.stage("gram") == "ready" && w.status("gram")["ownership_intent"] != "claim");
}
#[test]
fn a19_c_apple_reconnect_keeps_preferred_peer_off_after_slot_hold() {
    let mut w = World::joined_pair().case(true);
    let (gram, xps, iphone) = (w["gram"].addr(), w["xps"].addr(), w.iphone());
    w.connect("gram", 5_000).connect("xps", 5_000);
    assert!(w.stage("gram") == "ready" && w.stage("xps") == "ready");
    w.pod_peers("gram", vec![gram, xps], None).settle().cmd("xps", "activity");
    w.run_for(2_000);
    assert_eq!(w.cmd("gram", "reconnect-peer").trim(), "accepted");
    w.run_for(1_000);
    assert_ne!(w.stage("xps"), "ready");
    w.pod_peers("gram", vec![gram], None).run_for(5_000);
    assert_ne!(w.stage("gram"), "ready");
    let xps_attempts = w["xps"].connect_attempts;
    w.run_for(45_000).cmd("xps", "activity");
    w.run_for(5_000);
    assert!(w["xps"].connect_attempts == xps_attempts && w.stage("xps") != "ready");
    w.connect("xps", 5_000);
    assert_eq!(w.stage("xps"), "ready");
    w.pod_peers("xps", vec![iphone, xps], None).run_for(1_000);
    assert_eq!(w.cmd("gram", "connect").trim(), "accepted");
    w.run_for(500);
    assert_eq!(w.cmd("xps", "activity").trim(), "ignored");
    w.defer_input("xps", Input::Observation(Observation::PriorityAcknowledged));
    w.wait(6_000, |w| w.stage("gram") == "ready");
    assert_ne!(w.str_at("gram", "fleet.routing.error"), "interrupted");
}
#[test]
fn a20_stale_and_malformed_fleet_traffic_does_not_stick() {
    let mut w = World::joined_pair();
    w.open_case_on("xps").connect("xps", 6_000).play("xps").run_for(6_000);
    let captured: Vec<_> =
        w.net.ads.iter().filter(|(n, _)| n == "xps").map(|(_, b)| b.clone()).collect();
    assert!(!captured.is_empty());
    w.advance(60_000).set_offline("xps", true).restart("gram").settle();
    for frame in captured {
        w.inject(&frame);
    }
    w.inject(&[5, 0, 1]).inject(&[0xff, 0, 1]).settle();
    assert!(w.holder("gram") != "remote" && !w.seat_up("gram"));
    w.set_offline("xps", false).wait(12_000, |w| w.holder("gram") == "remote");
    assert!(!w.seat_up("gram") && w["gram"].connect_attempts == 0);
    let line = w.cmd("gram", "status");
    assert!(!line.contains("GroupKey") && !line.to_lowercase().contains("irk"));
}
#[test]
fn active_accessory_syncs_across_two_laptops_without_ping_pong() {
    let mut w = World::joined_pair();
    let max = fleetpods::types::Address::new([0xA0, 0, 0, 0, 0, 0x05]).unwrap();
    let max_s = max.display();
    w.add_tracked_accessory(max, "AirPods Max");
    w.cmd("xps", &format!("select:{max_s}"));
    let xps = w["xps"].addr();
    w.open_case_on("xps").connect("xps", 6_000).pod_peers("xps", vec![xps], Some(xps)).play("xps");
    w.wait(12_000, |w| w.selected_accessory("gram").as_deref() == Some(max_s.as_str()));
    assert_eq!(w.holder("gram"), "remote");
    w.run_for(10_000);
    assert_eq!(w.selected_accessory("xps").as_deref(), Some(max_s.as_str()));
    assert_eq!(w.holder("xps"), "local");
}
#[test]
fn three_node_roster_and_play_routing() {
    let mut w = World::joined_trio();
    let (gram_a, xps_a, mbp_a, iphone_a) =
        (w["gram"].addr(), w["xps"].addr(), w["mbp"].addr(), w.iphone());
    w.open_case_on("mbp").connect("mbp", 6_000).connect("xps", 6_000);
    assert!(w.seat_up("mbp") && w.seat_up("xps") && !w.seat_up("gram"));
    w.play("mbp").run_for(6_000);
    assert_eq!(w.holder("mbp"), "local");
    w.play("gram").run_for(15_000);
    assert!(
        w.seat_up("gram") && w.seat_up("mbp") && !w.seat_up("xps") && w.holder("gram") == "local"
    );
    w.defer_input(
        "mbp",
        Input::Observation(Observation::Source { local: false, kind: 0, remote: None }),
    )
    .run_for(4_000);
    w.cmd("xps", "activity");
    w.wait(15_000, |w| w.seat_up("xps") && !w.seat_up("mbp"));
    assert!(w.seat_up("gram"));
    w.pod_peers("gram", vec![gram_a, xps_a], Some(gram_a)).run_for(4_000);
    w.net.dropped_routes.insert("xps".into(), 1);
    w.cmd("mbp", "activity");
    w.settle();
    assert_eq!(w.str_at("mbp", "fleet.routing.phase"), "waiting_admission");
    w.play("mbp")
        .wait(12_000, |w| w.seat_up("mbp") && !w.seat_up("xps") && w.holder("mbp") == "local");
    assert!(w.seat_up("gram"));
    w.pod_peers("mbp", vec![mbp_a, gram_a], Some(mbp_a))
        .pod_peers("gram", vec![mbp_a, gram_a], Some(mbp_a))
        .run_for(4_000);
    w.net.dropped_routes.insert("gram".into(), 100);
    w.defer_input("xps", Input::Players(vec![]));
    let xps_player = |w: &mut World, p| {
        w.defer_input(
            "xps",
            Input::Player { service: "org.mpris.MediaPlayer2.player".into(), playing: Some(p) },
        );
    };
    xps_player(&mut w, true);
    w.run_for(1_000);
    assert_eq!(w.str_at("xps", "fleet.routing.phase"), "waiting_admission");
    w.run_for(11_500);
    assert_eq!(w.str_at("xps", "fleet.routing.phase"), "failed");
    assert_eq!(w.str_at("xps", "fleet.routing.error"), "interrupted");
    xps_player(&mut w, false);
    w.cmd("gram", "disconnect");
    w.run_for(1_000);
    assert!(w.seat_up("mbp") && !w.seat_up("xps") && !w.seat_up("gram"));
    w.pod_peers("mbp", vec![iphone_a, mbp_a], Some(mbp_a))
        .wait(6_000, |w| w.roster_peers("xps").len() >= 2);
    let (mbp, iphone) = (mbp_a.display(), iphone_a.display());
    for _ in 0..5 {
        w.run_for(2_000);
        let peers = w.roster_peers("xps");
        assert!(peers.contains(&mbp) && peers.contains(&iphone), "lost peer: {peers:?}");
    }
    w.cmd("mbp", "disconnect");
    w.wait(12_000, |w| w.roster_peers("xps").is_empty());
}
#[test]
fn a19_d_activity_claims_empty_omarchy_seat_while_iphone_plays() {
    let mut w = World::single().case(true);
    let ble_step = |w: &mut World, state: u8, ms: u64| {
        let mut p = vec![0x07, 0x19, 0x01, 0x27, 0x20, 0x22, 0x80, 0x08, 0, 0, state];
        p.resize(27, 0);
        w.defer_input("gram", Input::Proximity { address: w.pods(), payload: p });
        if ms > 0 {
            w.run_for(ms);
        }
    };
    w.connect("gram", 0);
    assert!(w.stage("gram") == "ready" && w.cmd("gram", "reconnect-peer").trim() == "accepted");
    w.run_for(10_000);
    assert_ne!(w.stage("gram"), "ready");
    // Expire the 5-minute AppleReconnect auto-rejoin window; BlockInputForever remains set.
    w.run_for(310_000);
    let before = w["gram"].connect_attempts;
    // Idle Apple BLE (0x04) must still not trigger reconnect on activity.
    ble_step(&mut w, 0x04, 1_000);
    assert_eq!(w.cmd("gram", "activity").trim(), "ignored");
    w.run_for(2_000);
    assert_eq!(w["gram"].connect_attempts, before);
    // Active iPhone streaming (0x05) with an empty Omarchy seat lets activity connect silently.
    ble_step(&mut w, 0x05, 500);
    assert_eq!(w.cmd("gram", "activity").trim(), "accepted");
    w.wait(6_000, |w| w.stage("gram") == "ready");
    let st = w.status("gram");
    assert!(st["waiting_for_playback"] == false && st["ownership_intent"] != "claim");
    // Immediately after a Reconnect drop (within drop-guard), stale 0x05 must not bounce back.
    assert_eq!(w.cmd("gram", "reconnect-peer").trim(), "accepted");
    w.wait(10_000, |w| w.stage("gram") != "ready" && w.val("gram", "waiting_for_playback") == true);
    let right_after_drop = w["gram"].connect_attempts;
    ble_step(&mut w, 0x05, 500);
    assert_eq!(w.cmd("gram", "activity").trim(), "ignored");
    assert_eq!(w["gram"].connect_attempts, right_after_drop);
}
#[test]
fn overlapping_background_activity_takeovers_converge_on_latest_host() {
    let mut w = World::joined_trio().case(true);
    let (mbp, iphone) = (w["mbp"].addr(), w.iphone());
    w.connect("mbp", 5_000).iphone_owns_with_relay("mbp", true).run_for(1_500);
    assert_eq!(w.stage("mbp"), "ready");
    assert!(w.roster_peers("xps").contains(&mbp.display()));
    assert!(w.roster_peers("gram").contains(&mbp.display()));
    // Fault xps's first connect so mbp stays in WaitingConnection(xps) while gram overlaps.
    w.fail_connect("xps");
    assert_eq!(w.cmd("xps", "activity").trim(), "accepted");
    w.run_for(300);
    assert_eq!(w.str_at("mbp", "fleet.routing.phase"), "waiting_connection");
    assert_ne!(w.stage("mbp"), "ready");
    // While xps's background takeover is still in flight, user triggers activity on gram.
    assert_eq!(w.cmd("gram", "activity").trim(), "accepted");
    w.wait(6_000, |w| w.stage("gram") == "ready");
    w.run_for(1_500);
    assert!(w.stage("gram") == "ready" && w.stage("xps") != "ready" && w.stage("mbp") != "ready");
    assert_eq!(w.str_at("mbp", "fleet.routing.phase"), "success");
    assert_eq!(w.str_at("mbp", "fleet.routing.retain"), iphone.display());
    assert_ne!(w.str_at("gram", "fleet.routing.phase"), "failed");
}
