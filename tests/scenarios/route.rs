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
    assert_eq!(w.selected_profile("xps").as_deref(), Some("a2dp-sink-sbc_xq"));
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
fn a19_b_apple_reconnect_leaves_the_airpods_with_the_apple_device() {
    let mut w = World::single();
    w.set_case(true);
    w.command("gram", "connect");
    w.settle();
    assert_eq!(w.stage("gram"), "ready");
    assert_eq!(w.command("gram", "reconnect-peer").trim(), "accepted");
    w.run_for(10_000);
    assert_ne!(w.stage("gram"), "ready");
    let attempts = w.connect_attempts("gram");
    w.command("gram", "activity");
    w.run_for(60_000);
    assert_eq!(w.connect_attempts("gram"), attempts);
    assert_eq!(w.status("gram")["control_connection"]["peer_reconnect"], false);
    assert_eq!(w.status("gram")["control_connection"]["peer_reconnect_error"], "");
    w.command("gram", "connect");
    w.settle();
    assert_eq!(w.stage("gram"), "ready");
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
