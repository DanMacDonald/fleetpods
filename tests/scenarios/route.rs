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
    w.command("gram", "connect");
    w.run_for(12_000);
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
    w.command("gram", "connect");
    w.run_for(12_000);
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
fn iphone_takeover_from_playing_laptop_sticks() {
    let mut w = World::single();
    w.set_case(true);
    w.play("gram");
    w.settle();
    assert_eq!(w.holder("gram"), "local");
    w.remote_playing("iphone");
    w.settle();
    let st = w.status("gram");
    assert_eq!(w.holder("gram"), "remote");
    assert_eq!(st["reported_ownership"], 0);
    assert_eq!(st["remote_playing"], true);
    assert_eq!(st["want_omarchy_seat"], false);
}

#[test]
fn background_activity_and_mic_clients_never_interrupt_iphone_playback() {
    let mut w = World::joined_pair();
    w.set_case(true);
    w.settle();

    // Background connect on xps alongside an iPhone that owns the pods and streams with
    // `playingApp: "NA"` + `hostStreamingState: "YES"` (and no 0x0e Source report).
    w.command("xps", "activity");
    w.step_ms(2_000);
    assert_eq!(w.stage("xps"), "ready");
    w.iphone_owns_with_relay("xps", "NA", "YES");
    w.settle();
    assert_eq!(w.holder("xps"), "remote");
    assert_eq!(w.status("xps")["remote_playing"], true);
    assert_eq!(w.status("xps")["reported_ownership"], 0);
    assert!(!w.mic_shown("xps"));
    assert_eq!(w.mic_starts("xps"), 0);

    // Even if the iPhone reports idle for >10s while desktop apps hold open capture streams,
    // repeated desktop activity must neither claim ownership nor start 0x58 mic capture.
    w.iphone_owns_with_relay("xps", "NA", "NO");
    w.settle();
    w.mic("xps", 2, false);
    w.tone("xps", 500);
    w.step_ms(15_000);
    assert_eq!(w.command("xps", "activity").trim(), "ignored");
    w.settle();
    assert_eq!(w.holder("xps"), "remote");
    assert_eq!(w.status("xps")["reported_ownership"], 0);
    assert!(!w.mic_shown("xps"));
    assert_eq!(w.mic_starts("xps"), 0);
    assert_eq!(w.mic_samples("xps"), 0);
    assert_ne!(w.status("xps")["microphone"]["phase"], "capturing");

    // Playing media on xps legitimately claims ownership and enables the hires mic.
    w.play("xps");
    w.settle();
    assert_eq!(w.holder("xps"), "local");
    assert_eq!(w.status("xps")["reported_ownership"], 1);
    assert!(w.mic_shown("xps"));
    w.mic("xps", 1, false);
    w.tone("xps", 500);
    w.settle();
    assert_eq!(w.mic_starts("xps"), 1);
    assert!(w.mic_samples("xps") > 0);

    // When the iPhone presses Play to reclaim ownership, xps yields ownership, sends the
    // 0x58 mic stop command, and hides the hires mic so the iPhone plays cleanly.
    w.remote_playing("iphone");
    w.settle();
    let st = w.status("xps");
    assert_eq!(w.holder("xps"), "remote");
    assert_eq!(st["reported_ownership"], 0);
    assert_eq!(st["remote_playing"], true);
    assert_eq!(st["want_omarchy_seat"], false);
    assert!(!w.mic_shown("xps"));
    assert_eq!(w.mic_stops("xps"), 1);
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
    w.command("gram", "connect");
    w.settle();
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
    let ble_frame = |conn_state: u8| {
        // AirPods Pro 3 proximity frame: primary_left=true, left_in_ear=true (status 0x22).
        let mut f = vec![0x07, 0x19, 0x01, 0x27, 0x20, 0x22, 0x80, 0x08, 0x00, 0x00, conn_state];
        f.extend_from_slice(&[0u8; 16]);
        f
    };

    // Path 1: stays off across idle, disconnected / non-Apple BLE (0x00, 0x04, 0x08), and activity,
    // then reconnects immediately on local play.
    w.command("gram", "connect");
    w.settle();
    assert_eq!(w.stage("gram"), "ready");
    assert_eq!(w.command("gram", "reconnect-peer").trim(), "accepted");
    w.run_for(10_000);
    assert_ne!(w.stage("gram"), "ready");
    let attempts = w.connect_attempts("gram");
    w.defer_input("gram", Input::Proximity { address: pods, payload: ble_frame(0x04) });
    w.run_for(6_000);
    w.defer_input("gram", Input::Proximity { address: pods, payload: ble_frame(0x08) });
    w.command("gram", "activity");
    w.run_for(6_000);
    assert_eq!(w.connect_attempts("gram"), attempts);
    assert_eq!(w.status("gram")["control_connection"]["peer_reconnect"], false);
    assert_eq!(w.status("gram")["control_connection"]["peer_reconnect_error"], "");
    assert_eq!(w.status("gram")["waiting_for_playback"], true);
    w.play("gram");
    w.settle();
    assert_eq!(w.stage("gram"), "ready");

    // Path 2: stays quiet across disconnected (0) and idle (4) BLE states, then once Apple starts
    // playback (state 5), shows "connecting" during the settle window and rejoins silently without claiming audio.
    assert_eq!(w.command("gram", "reconnect-peer").trim(), "accepted");
    w.run_for(10_000);
    assert_ne!(w.stage("gram"), "ready");
    let after_drop = w.connect_attempts("gram");
    w.defer_input("gram", Input::Proximity { address: pods, payload: ble_frame(0x00) });
    w.run_for(3_000);
    w.defer_input("gram", Input::Proximity { address: pods, payload: ble_frame(0x04) });
    w.run_for(4_000);
    assert_eq!(w.connect_attempts("gram"), after_drop);
    w.defer_input("gram", Input::Proximity { address: pods, payload: ble_frame(0x05) });
    w.run_for(1_000);
    assert_eq!(w.connect_attempts("gram"), after_drop);
    assert_eq!(w.status("gram")["control_connection"]["stage"], "connecting");
    w.run_for(3_500);
    assert_eq!(w.stage("gram"), "ready");
    assert_ne!(w.status("gram")["ownership_intent"], "claim");
}

#[test]
fn a19_c_apple_reconnect_keeps_preferred_peer_off_after_slot_hold() {
    use fleetpods::pods::setup::Observation;

    let mut w = World::joined_pair();
    w.set_case(true);
    let gram = w.host_address("gram");
    let xps = w.host_address("xps");
    w.command("gram", "connect");
    w.run_for(5_000);
    w.command("xps", "connect");
    w.run_for(5_000);
    assert_eq!(w.stage("gram"), "ready");
    assert_eq!(w.stage("xps"), "ready");
    w.defer_input("gram", Input::Observation(Observation::PodPeers { peers: vec![gram, xps], owner: None }));
    w.settle();
    // Give xps fleet preference, then run Apple-seat Reconnect from gram.
    w.command("xps", "activity");
    w.run_for(2_000);
    assert_eq!(w.command("gram", "reconnect-peer").trim(), "accepted");
    w.run_for(1_000);
    // xps received omarchyReconnect and dropped; reflect peer departure on gram's pod list.
    assert_ne!(w.stage("xps"), "ready");
    w.defer_input("gram", Input::Observation(Observation::PodPeers { peers: vec![gram], owner: None }));
    w.run_for(5_000);
    assert_ne!(w.stage("gram"), "ready");
    let xps_attempts = w.connect_attempts("xps");
    // Wait well past SLOT_HOLD_MS (30 s): xps must not silently jump back in even on activity.
    w.run_for(45_000);
    w.command("xps", "activity");
    w.run_for(5_000);
    assert_eq!(w.connect_attempts("xps"), xps_attempts);
    assert_ne!(w.stage("xps"), "ready");
    // Explicit connect on xps still works immediately.
    w.command("xps", "connect");
    w.run_for(5_000);
    assert_eq!(w.stage("xps"), "ready");
}

#[test]
fn activity_on_admitting_helper_does_not_supersede_incoming_peer_connect() {
    use fleetpods::pods::setup::Observation;

    let mut w = World::joined_pair();
    w.set_case(true);
    let xps = w.host_address("xps");
    let iphone = fleetpods::types::Address::parse("02:00:00:00:00:99").unwrap();
    w.command("xps", "connect");
    w.run_for(5_000);
    assert_eq!(w.stage("xps"), "ready");
    // Fill both pod slots with [iphone, xps] so gram routes admission through xps.
    w.defer_input(
        "xps",
        Input::Observation(Observation::PodPeers { peers: vec![iphone, xps], owner: None }),
    );
    w.run_for(1_000);
    assert_eq!(w.command("gram", "connect").trim(), "accepted");
    // Advance slightly so xps has received gram's admission request and is waiting for gram.
    w.run_for(500);
    // Desktop activity on the admitting helper (xps) must not overwrite fleet_preference
    // and supersede gram's in-flight connection.
    assert_eq!(w.command("xps", "activity").trim(), "ignored");
    w.run_for(6_000);
    assert_eq!(w.stage("gram"), "ready");
    assert_ne!(w.status("gram")["fleet"]["routing"]["error"], "interrupted");
}

#[test]
fn a20_stale_and_malformed_fleet_traffic_does_not_stick() {
    let mut w = World::joined_pair();
    w.open_case_on("xps");
    w.command("xps", "connect");
    w.run_for(12_000);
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
    w.command("gram", "connect");
    w.run_for(12_000);
    assert!(w.seat_up("gram") && !w.seat_up("xps"));
    w.drop_route_frames("gram", 1);
    w.command("xps", "activity");
    w.settle();
    assert_eq!(w.status("xps")["fleet"]["routing"]["phase"], "waiting_admission");
    w.command("gram", "disconnect");
    w.play("xps");
    w.run_for(5_000);
    assert_eq!(w.status("xps")["fleet_outcome"]["result"], "control_unavailable");
    assert!(w.seat_up("xps"));
    assert_eq!(w.holder("xps"), "local");
}

#[test]
fn three_node_fleet_roster_keeps_connected_peers_stable_beside_disconnected_third_member() {
    let mut w = World::joined_trio();
    w.open_case_on("mbp");
    w.command("mbp", "connect");
    w.run_for(6_000);
    assert!(w.seat_up("mbp") && !w.seat_up("xps") && !w.seat_up("gram"));

    let mbp_addr = w.host_address("mbp");
    let iphone_addr = w.iphone_address();
    w.defer_input(
        "mbp",
        fleetpods::step::Input::Observation(fleetpods::pods::setup::Observation::PodPeers {
            peers: vec![iphone_addr, mbp_addr],
            owner: Some(mbp_addr),
        }),
    );
    w.run_for(6_000);

    let mbp = mbp_addr.display();
    let iphone = iphone_addr.display();
    // Both mbp (connected) and gram (disconnected) broadcast rosters; xps's fleet roster must never flicker empty.
    for _ in 0..5 {
        w.run_for(2_000);
        let peers: Vec<String> = w.status("xps")["fleet"]["roster"]["peers"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        assert!(peers.contains(&mbp), "xps lost mbp from fleet.roster.peers: {peers:?}");
        assert!(peers.contains(&iphone), "xps lost iphone from fleet.roster.peers: {peers:?}");
    }

    // Once mbp disconnects, xps clears fleet.roster.peers cleanly.
    w.command("mbp", "disconnect");
    w.run_for(12_000);
    assert!(w.status("xps")["fleet"]["roster"]["peers"].as_array().unwrap().is_empty());
}

#[test]
fn three_node_play_routes_through_idle_seated_peer_when_both_slots_are_full() {
    let mut w = World::joined_trio();
    w.open_case_on("mbp");
    w.command("mbp", "connect");
    w.run_for(6_000);
    w.command("xps", "connect");
    w.run_for(6_000);
    assert!(w.seat_up("mbp") && w.seat_up("xps") && !w.seat_up("gram"));

    w.play("mbp");
    w.run_for(6_000);
    assert_eq!(w.holder("mbp"), "local");

    // Both Bluetooth slots are occupied by mbp (playing) and xps (idle).
    // Pressing Play on gram must route through xps to free its slot, then connect and take audio.
    w.play("gram");
    w.run_for(15_000);
    assert!(w.seat_up("gram"), "gram failed to connect: {}", w.status("gram"));
    assert!(w.seat_up("mbp"), "mbp should remain seated alongside gram");
    assert!(!w.seat_up("xps"), "xps should have released its slot for gram");
    assert_eq!(w.holder("gram"), "local");

    // Now gram (owner) and mbp (idle) share the seat. Even if mbp sees gram as briefly idle
    // (Source kind = 0, playing = false), desktop activity on xps asking mbp must retain gram
    // (the audio owner) and drop mbp instead of evicting gram.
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
    assert!(w.seat_up("xps"), "xps failed to join via activity: {}", w.status("xps"));
    assert!(w.seat_up("gram"), "gram (audio owner) must not be evicted by idle mbp");
    assert!(!w.seat_up("mbp"), "idle non-owner mbp should release its own slot for xps");
}

#[test]
fn active_accessory_syncs_across_two_laptops_without_ping_pong() {
    let mut w = World::joined_pair();
    let max = fleetpods::types::Address::new([0xA0, 0, 0, 0, 0, 0x05]).unwrap();
    w.add_tracked_accessory(max, "AirPods Max");

    // xps explicitly selects and plays on AirPods Max.
    w.command("xps", &format!("select:{}", max.display()));
    w.open_case_on("xps");
    w.command("xps", "connect");
    w.run_for(6_000);
    let xps_addr = w.host_address("xps");
    w.defer_input(
        "xps",
        fleetpods::step::Input::Observation(fleetpods::pods::setup::Observation::PodPeers {
            peers: vec![xps_addr],
            owner: Some(xps_addr),
        }),
    );
    w.play("xps");
    w.run_for(12_000);

    // Idle gram adopts xps's active accessory from the authenticated roster without ping-ponging.
    let gram_selected = w.status("gram")["accessories"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["selected"] == true)
        .and_then(|a| a["address"].as_str())
        .map(str::to_string);
    assert_eq!(gram_selected.as_deref(), Some(max.display().as_str()));
    assert_eq!(w.holder("gram"), "remote");

    // Additional roster cycles remain converged on AirPods Max on both laptops.
    w.run_for(10_000);
    let xps_selected = w.status("xps")["accessories"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["selected"] == true)
        .and_then(|a| a["address"].as_str())
        .map(str::to_string);
    assert_eq!(xps_selected.as_deref(), Some(max.display().as_str()));
    assert_eq!(w.holder("xps"), "local");
}
