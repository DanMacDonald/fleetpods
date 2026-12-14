use fleetpods::step::Input;

use crate::support::World;

#[test]
fn a11_both_laptops_fill_seats_without_cancelling() {
    let mut w = World::pair();
    w.set_case(true);
    w.settle();
    w.command("gram", "activity");
    w.command("xps", "activity");
    w.settle();
    assert_eq!((w.connect_attempts("gram"), w.connect_attempts("xps")), (0, 0));
    w.step_ms(1_999);
    assert_eq!((w.connect_attempts("gram"), w.connect_attempts("xps")), (0, 0));
    w.step_ms(1);
    assert!(w.seat_up("gram") && w.seat_up("xps"));
    assert_ne!(w.phase("gram"), "cancelled");
    assert_ne!(w.phase("xps"), "cancelled");
    assert_eq!((w.connect_attempts("gram"), w.connect_attempts("xps")), (1, 1));
}

#[test]
fn a12_a_transient_connect_retries_in_the_open() {
    let mut w = World::single();
    w.set_case(true);
    w.settle();
    w.command("gram", "activity");
    w.settle();
    assert_eq!(w.connect_attempts("gram"), 0);
    w.advance(2_000);
    w.fail_connect("gram");
    w.settle();
    assert_eq!((w.connect_attempts("gram"), w.stage("gram").as_str()), (1, "retrying"));
    assert!(w.status("gram")["control_connection"]["next_retry_ms"].as_u64().is_some());
    w.step_ms(999);
    assert_eq!(w.connect_attempts("gram"), 1);
    w.step_ms(1);
    assert_eq!((w.connect_attempts("gram"), w.stage("gram").as_str()), (2, "ready"));
    assert_eq!(w.status("gram")["control_connection"]["reason"], "");
}

#[test]
fn an_idle_laptop_observes_an_open_case_without_joining_the_active_peer() {
    let mut w = World::joined_pair();
    w.set_case(false);
    w.settle();
    w.set_case(true);
    w.settle();
    w.command("xps", "activity");
    w.run_for(60_000);
    assert!(w.seat_up("xps") && !w.seat_up("gram") && w.connect_attempts("gram") == 0);
    w.command("gram", "activity");
    w.run_for(5_000);
    assert!(w.seat_up("gram"));
}

#[test]
fn a13_admission_keeps_a_helper_when_a_slot_is_free() {
    let mut w = World::joined_pair();
    w.open_case_on("gram");
    w.connect("gram", 12_000);
    assert!(w.seat_up("gram") && !w.seat_up("xps"));
    w.command("xps", "activity");
    w.run_for(5_000);
    assert!(w.seat_up("gram") && w.seat_up("xps"));
    assert_eq!(w.status("xps")["fleet_outcome"]["result"], "joined_alongside");
}

#[test]
fn a14_busy_or_dropped_ack_stays_visible_and_does_not_repeat() {
    let mut w = World::joined_pair();
    w.open_case_on("gram");
    w.connect("gram", 12_000);
    assert!(w.seat_up("gram") && !w.seat_up("xps"));
    w.drop_route_frames("gram", 2);
    w.command("xps", "activity");
    w.command("xps", "activity");
    w.settle();
    assert_eq!(w.status("xps")["fleet"]["routing"]["phase"], "waiting_admission");
    assert_eq!(w.connect_attempts("xps"), 0);
    w.run_for(5_000);
    assert!(w.dropped_fragments() >= 2 && w.seat_up("xps") && w.connect_attempts("xps") == 1);
}

#[test]
fn a15_mouse_activity_does_not_take_the_iphone() {
    let mut w = World::single();
    w.remote_playing("iphone");
    w.settle();
    w.command("gram", "activity");
    w.settle();
    assert_eq!(w.holder("gram"), "remote");
    assert_eq!(w.status("gram")["remote_playing"], true);
    assert_eq!(w.status("gram")["ownership_intent"], "none");
}

#[test]
fn background_activity_and_mic_clients_never_interrupt_iphone_playback() {
    let mut w = World::joined_pair();
    w.set_case(true);
    w.settle();

    w.command("xps", "activity");
    w.step_ms(2_000);
    assert_eq!(w.stage("xps"), "ready");
    w.iphone_owns_with_relay("xps", "NA", "YES");
    w.settle();
    assert_eq!(w.holder("xps"), "remote");
    assert_eq!(
        (&w.status("xps")["remote_playing"], &w.status("xps")["reported_ownership"]),
        (&true.into(), &0.into())
    );
    assert!(!w.mic_shown("xps") && w.mic_starts("xps") == 0);

    w.iphone_owns_with_relay("xps", "NA", "NO");
    w.settle();
    w.mic("xps", 2, false);
    w.tone("xps", 500);
    w.step_ms(15_000);
    assert_eq!(w.command("xps", "activity").trim(), "ignored");
    w.settle();
    assert_eq!(w.holder("xps"), "remote");
    assert_eq!(w.status("xps")["reported_ownership"], 0);
    assert!(!w.mic_shown("xps") && w.mic_starts("xps") == 0 && w.mic_samples("xps") == 0);
    assert_ne!(w.status("xps")["microphone"]["phase"], "capturing");

    w.play("xps");
    w.settle();
    assert_eq!(w.holder("xps"), "local");
    assert_eq!(w.status("xps")["reported_ownership"], 1);
    assert!(w.mic_shown("xps"));
    w.start_mic("xps", 500);
    w.settle();
    assert!(w.mic_starts("xps") == 1 && w.mic_samples("xps") > 0);

    w.remote_playing("iphone");
    w.settle();
    let st = w.status("xps");
    assert_eq!(w.holder("xps"), "remote");
    assert_eq!(
        (&st["reported_ownership"], &st["remote_playing"], &st["want_omarchy_seat"]),
        (&0.into(), &true.into(), &false.into())
    );
    assert!(!w.mic_shown("xps") && w.mic_stops("xps") == 1);
    assert_ne!(st["microphone"]["phase"], "capturing");
}

#[test]
fn a16_local_play_takes_audio_on_both_panels() {
    let mut w = World::pair();
    w.set_case(true);
    w.remote_playing("iphone");
    w.settle();
    w.step_ms(2_000);
    w.play("xps");
    w.settle();
    assert_eq!((w.holder("xps").as_str(), w.holder("gram").as_str()), ("local", "remote"));
    assert!(w.seat_up("xps"));
    assert_eq!(w.selected_profile("xps").as_deref(), Some("a2dp-sink-aac"));
}

#[test]
fn a17_repeated_switches_do_not_loop() {
    let mut w = World::pair();
    w.set_case(true);
    w.settle();
    w.step_ms(2_000);
    for _ in 0..3 {
        w.play("gram");
        w.settle();
        w.play("xps");
        w.settle();
        w.remote_playing("iphone");
        w.settle();
    }
    w.play("gram");
    w.settle();
    assert_eq!((w.holder("gram").as_str(), w.holder("xps").as_str()), ("local", "remote"));
    assert!((1..=4).contains(&w.connect_attempts("gram")));
}

#[test]
fn a18_profile_in_progress_is_not_a_control_failure() {
    let mut w = World::single();
    w.set_case(true);
    w.command("gram", "connect");
    w.defer_input("gram", Input::ActivateAudio);
    w.settle();
    assert_eq!(w.stage("gram"), "ready");
    assert_eq!(w.status("gram")["control_connection"]["reason"], "");
}

#[test]
fn a19_apple_reconnect_drop_is_not_an_unexpected_failure() {
    let mut w = World::single();
    w.set_case(true);
    w.connect("gram", 0);
    assert_eq!(w.command("gram", "reconnect-peer").trim(), "accepted");
    w.fail_connect("gram");
    w.settle();
    assert_ne!(w.stage("gram"), "failed");
    assert_eq!(w.status("gram")["control_connection"]["peer_reconnect"], true);
    assert_eq!(w.status("gram")["control_connection"]["reason"], "");
}

#[test]
fn a19_b_apple_reconnect_waits_for_apple_ble_or_local_play() {
    let mut w = World::single();
    w.set_case(true);
    let pods = w.pods_address();
    let ble = |w: &mut World, state: u8| {
        let mut payload = vec![0x07, 0x19, 0x01, 0x27, 0x20, 0x22, 0x80, 0x08, 0x00, 0x00, state];
        payload.resize(27, 0);
        w.defer_input("gram", Input::Proximity { address: pods, payload });
    };

    w.connect("gram", 0);
    assert_eq!(w.stage("gram"), "ready");
    assert_eq!(w.command("gram", "reconnect-peer").trim(), "accepted");
    w.run_for(10_000);
    assert_ne!(w.stage("gram"), "ready");
    let attempts = w.connect_attempts("gram");
    ble(&mut w, 0x04);
    w.run_for(6_000);
    ble(&mut w, 0x08);
    w.command("gram", "activity");
    w.run_for(6_000);
    assert_eq!(w.connect_attempts("gram"), attempts);
    let st = w.status("gram");
    assert_eq!(
        (
            &st["control_connection"]["peer_reconnect"],
            &st["control_connection"]["peer_reconnect_error"],
            &st["waiting_for_playback"]
        ),
        (&false.into(), &"".into(), &true.into())
    );
    w.play("gram");
    w.settle();
    assert_eq!(w.stage("gram"), "ready");

    assert_eq!(w.command("gram", "reconnect-peer").trim(), "accepted");
    w.run_for(10_000);
    assert_ne!(w.stage("gram"), "ready");
    let after_drop = w.connect_attempts("gram");
    ble(&mut w, 0x00);
    w.run_for(3_000);
    ble(&mut w, 0x04);
    w.run_for(4_000);
    assert_eq!(w.connect_attempts("gram"), after_drop);
    ble(&mut w, 0x05);
    w.run_for(1_000);
    assert_eq!((w.connect_attempts("gram"), w.stage("gram").as_str()), (after_drop, "connecting"));
    w.run_for(3_500);
    assert_eq!(w.stage("gram"), "ready");
    assert_ne!(w.status("gram")["ownership_intent"], "claim");
}

#[test]
fn a19_c_apple_reconnect_keeps_preferred_peer_off_after_slot_hold() {
    let mut w = World::joined_pair();
    w.set_case(true);
    let (gram, xps) = (w.host_address("gram"), w.host_address("xps"));
    w.connect("gram", 5_000);
    w.connect("xps", 5_000);
    assert_eq!((w.stage("gram").as_str(), w.stage("xps").as_str()), ("ready", "ready"));
    w.pod_peers("gram", vec![gram, xps], None);
    w.settle();
    w.command("xps", "activity");
    w.run_for(2_000);
    assert_eq!(w.command("gram", "reconnect-peer").trim(), "accepted");
    w.run_for(1_000);
    assert_ne!(w.stage("xps"), "ready");
    w.pod_peers("gram", vec![gram], None);
    w.run_for(5_000);
    assert_ne!(w.stage("gram"), "ready");
    let xps_attempts = w.connect_attempts("xps");
    w.run_for(45_000);
    w.command("xps", "activity");
    w.run_for(5_000);
    assert_eq!(w.connect_attempts("xps"), xps_attempts);
    assert_ne!(w.stage("xps"), "ready");
    w.connect("xps", 5_000);
    assert_eq!(w.stage("xps"), "ready");
}

#[test]
fn activity_on_admitting_helper_does_not_supersede_incoming_peer_connect() {
    let mut w = World::joined_pair();
    w.set_case(true);
    let (xps, iphone) = (w.host_address("xps"), w.iphone_address());
    w.connect("xps", 5_000);
    assert_eq!(w.stage("xps"), "ready");
    w.pod_peers("xps", vec![iphone, xps], None);
    w.run_for(1_000);
    assert_eq!(w.command("gram", "connect").trim(), "accepted");
    w.run_for(500);
    assert_eq!(w.command("xps", "activity").trim(), "ignored");
    w.run_for(6_000);
    assert_eq!(w.stage("gram"), "ready");
    assert_ne!(w.status("gram")["fleet"]["routing"]["error"], "interrupted");
}

#[test]
fn a20_stale_and_malformed_fleet_traffic_does_not_stick() {
    let mut w = World::joined_pair();
    w.open_case_on("xps");
    w.connect("xps", 12_000);
    w.play("xps");
    w.run_for(12_000);
    let captured = w.advertisements("xps");
    assert!(!captured.is_empty());
    w.advance(60_000);
    w.restart("gram");
    w.settle();
    for frame in captured {
        w.inject(&frame);
    }
    w.inject(&[5, 0x00, 0x01]);
    w.inject(&[0xff, 0x00, 0x01]);
    w.settle();
    assert_ne!(w.holder("gram"), "remote");
    assert!(!w.seat_up("gram"));
    w.run_for(12_000);
    assert_eq!(w.holder("gram"), "remote");
    assert!(!w.seat_up("gram") && w.connect_attempts("gram") == 0);
    let line = w.command("gram", "status");
    assert!(!line.contains("GroupKey") && !line.to_lowercase().contains("irk"));
}

#[test]
fn playback_falls_back_directly_after_control_unavailable_route() {
    let mut w = World::joined_pair();
    w.open_case_on("gram");
    w.connect("gram", 12_000);
    assert!(w.seat_up("gram") && !w.seat_up("xps"));
    w.drop_route_frames("gram", 1);
    w.command("xps", "activity");
    w.settle();
    assert_eq!(w.status("xps")["fleet"]["routing"]["phase"], "waiting_admission");
    w.command("gram", "disconnect");
    w.play("xps");
    w.run_for(5_000);
    assert_eq!(w.status("xps")["fleet_outcome"]["result"], "control_unavailable");
    assert!(w.seat_up("xps") && w.holder("xps") == "local");
}

#[test]
fn three_node_fleet_roster_keeps_connected_peers_stable_beside_disconnected_third_member() {
    let mut w = World::joined_trio();
    w.open_case_on("mbp");
    w.connect("mbp", 6_000);
    assert!(w.seat_up("mbp") && !w.seat_up("xps") && !w.seat_up("gram"));

    let (mbp_addr, iphone_addr) = (w.host_address("mbp"), w.iphone_address());
    w.pod_peers("mbp", vec![iphone_addr, mbp_addr], Some(mbp_addr));
    w.run_for(6_000);

    let (mbp, iphone) = (mbp_addr.display(), iphone_addr.display());
    for _ in 0..5 {
        w.run_for(2_000);
        let peers: Vec<String> = w.status("xps")["fleet"]["roster"]["peers"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        assert!(peers.contains(&mbp) && peers.contains(&iphone), "lost peer: {peers:?}");
    }

    w.command("mbp", "disconnect");
    w.run_for(12_000);
    assert!(w.status("xps")["fleet"]["roster"]["peers"].as_array().unwrap().is_empty());
}

#[test]
fn three_node_play_routes_through_idle_seated_peer_when_both_slots_are_full() {
    let mut w = World::joined_trio();
    w.open_case_on("mbp");
    w.connect("mbp", 6_000);
    w.connect("xps", 6_000);
    assert!(w.seat_up("mbp") && w.seat_up("xps") && !w.seat_up("gram"));

    w.play("mbp");
    w.run_for(6_000);
    assert_eq!(w.holder("mbp"), "local");

    w.play("gram");
    w.run_for(15_000);
    assert!(w.seat_up("gram") && w.seat_up("mbp") && !w.seat_up("xps"));
    assert_eq!(w.holder("gram"), "local");

    w.defer_input(
        "mbp",
        Input::Observation(fleetpods::pods::setup::Observation::Source {
            local: false,
            kind: 0,
            remote: None,
        }),
    );
    w.run_for(4_000);
    w.command("xps", "activity");
    w.run_for(15_000);
    assert!(w.seat_up("xps") && w.seat_up("gram") && !w.seat_up("mbp"));
}

#[test]
fn active_accessory_syncs_across_two_laptops_without_ping_pong() {
    let mut w = World::joined_pair();
    let max = fleetpods::types::Address::new([0xA0, 0, 0, 0, 0, 0x05]).unwrap();
    w.add_tracked_accessory(max, "AirPods Max");

    w.command("xps", &format!("select:{}", max.display()));
    w.open_case_on("xps");
    w.connect("xps", 6_000);
    let xps_addr = w.host_address("xps");
    w.pod_peers("xps", vec![xps_addr], Some(xps_addr));
    w.play("xps");
    w.run_for(12_000);

    assert_eq!(w.selected_accessory("gram").as_deref(), Some(max.display().as_str()));
    assert_eq!(w.holder("gram"), "remote");

    w.run_for(10_000);
    assert_eq!(w.selected_accessory("xps").as_deref(), Some(max.display().as_str()));
    assert_eq!(w.holder("xps"), "local");
}

#[test]
fn three_node_play_upgrades_background_route_and_aborts_unanswered_play_on_pause_timeout() {
    // 1. Upgrading an in-flight background route to Play completes and takes audio.
    let mut w = World::joined_trio();
    w.open_case_on("mbp");
    w.connect("mbp", 6_000);
    w.connect("gram", 6_000);
    w.play("mbp");
    w.run_for(6_000);
    assert!(w.seat_up("mbp") && w.seat_up("gram") && !w.seat_up("xps"));
    assert_eq!(w.holder("mbp"), "local");

    w.drop_route_frames("gram", 1);
    w.command("xps", "activity");
    w.settle();
    assert_eq!(w.status("xps")["fleet"]["routing"]["phase"], "waiting_admission");
    w.play("xps");
    w.run_for(12_000);
    assert!(w.seat_up("xps") && w.seat_up("mbp") && !w.seat_up("gram"));
    assert_eq!(w.holder("xps"), "local");

    // 2. If Play starts a route and the peer never answers before connect_pause expires,
    //    the abandoned WaitingAdmission route is aborted so the peer is not evicted later.
    let mut w2 = World::joined_trio();
    w2.open_case_on("mbp");
    w2.connect("mbp", 6_000);
    w2.connect("gram", 6_000);
    w2.play("mbp");
    w2.run_for(6_000);
    w2.drop_route_frames("gram", 100);
    w2.defer_input("xps", Input::Players(vec![]));
    w2.defer_input(
        "xps",
        Input::Player { service: "org.mpris.MediaPlayer2.player".into(), playing: Some(true) },
    );
    w2.run_for(1_000);
    assert_eq!(w2.status("xps")["fleet"]["routing"]["phase"], "waiting_admission");
    w2.run_for(11_500);
    assert_eq!(w2.status("xps")["fleet"]["routing"]["phase"], "failed");
    assert_eq!(w2.status("xps")["fleet"]["routing"]["error"], "interrupted");
}

#[test]
fn repeated_three_node_bt_takeovers_never_pause_fleet_and_notify_stayer_immediately() {
    let mut w = World::joined_trio();
    w.open_case_on("mbp");
    w.connect("mbp", 6_000);
    w.connect("xps", 6_000);
    w.play("mbp");
    w.run_for(6_000);
    assert!(w.seat_up("mbp") && w.seat_up("xps") && !w.seat_up("gram"));

    // Initiate background activity on gram while [xps, mbp] are seated: stayer (mbp) must
    // immediately observe handover { outgoing: xps, incoming: gram } on the very first Route packet.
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

    // Run repeated back-to-back BT connection takeovers across 60s (>2 full 30s lease windows):
    // no host may ever pause (fleet.revalidating must remain false across every tick).
    let mut next = "xps";
    for _ in 0..6 {
        w.command(next, "activity");
        for _ in 0..20 {
            w.run_for(500);
            for host in ["mbp", "xps", "gram"] {
                assert_eq!(
                    w.status(host)["fleet"]["revalidating"],
                    false,
                    "{host} paused during repeated takeover toward {next}"
                );
                assert_eq!(
                    w.status(host)["fleet"]["enrolled"],
                    true,
                    "{host} lost enrolled state during repeated takeover toward {next}"
                );
            }
        }
        assert!(w.seat_up(next), "{next} did not complete background takeover");
        next = if next == "xps" { "gram" } else { "xps" };
    }
}
