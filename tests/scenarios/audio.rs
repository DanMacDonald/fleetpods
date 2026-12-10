use fleetpods::audio::play::StreamSnap;
use fleetpods::step::Input;

use crate::support::{default_profiles, Slot, World};

#[test]
fn a21_activation_reselects_the_highest_ranked_stereo_profile() {
    let mut w = World::single();
    for restart in [false, true] {
        if restart {
            w.restart("gram");
        }
        w.defer_input("gram", Input::Profiles(default_profiles()));
        w.defer_input("gram", Input::ActivateAudio);
        w.settle();
        assert_eq!(w.selected_profile("gram").as_deref(), Some("a2dp-sink-sbc_xq"));
    }
}

#[test]
fn a22_a_reused_stream_id_does_not_restore_the_wrong_stream() {
    let mut w = World::single();
    w.set_case(true);
    w.play("gram");
    w.defer_input(
        "gram",
        Input::Streams(vec![StreamSnap { id: 4, generation: 1, mute: false, volume: 1.4 }]),
    );
    w.fail_connect("gram");
    w.settle();
    w.defer_input(
        "gram",
        Input::Streams(vec![StreamSnap { id: 4, generation: 2, mute: true, volume: 0.2 }]),
    );
    w.settle();
    let r = w.restorations("gram");
    assert!(r.iter().any(|s| s.id == 4 && s.generation == 1 && s.volume == 1.4));
    assert!(!r.iter().any(|s| s.generation == 2));
}

#[test]
fn a23_ear_removal_and_conversation_awareness_restore_volume() {
    let mut w = World::single();
    w.set_case(true);
    w.play("gram");
    w.command("gram", "ca:on");
    w.settle();
    w.ears("gram", Some(false), Some(true));
    w.step_ms(500);
    assert_eq!(w.status("gram")["ownership_intent"], "claim");
    assert_ne!(w.holder("gram"), "remote");
    w.ears("gram", Some(true), Some(true));
    w.step_ms(500);
    assert_eq!(w.holder("gram"), "local");
    w.remote_playing("iphone");
    w.ears("gram", Some(false), Some(false));
    w.advance(500);
    w.ears("gram", Some(true), Some(true));
    w.step_ms(500);
    assert_eq!(w.holder("gram"), "remote");
}

#[test]
fn a24_recording_uses_the_airpods_input_and_keeps_stereo() {
    let mut w = World::single();
    w.set_case(true);
    w.defer_input("gram", Input::Profiles(default_profiles()));
    w.play("gram");
    w.mic("gram", 1, false);
    w.tone("gram", 1_000);
    w.settle();
    assert!(w.mic_samples("gram") > 0);
    assert_eq!(w.selected_profile("gram").as_deref(), Some("a2dp-sink-sbc_xq"));
    assert_eq!(w.status("gram")["model_number"], "A3064");
}

#[test]
fn a25_sustained_capture_counts_gaps_without_sleeping() {
    let mut w = World::pair();
    w.set_case(true);
    w.defer_input("gram", Input::Profiles(default_profiles()));
    w.play("gram");
    w.mic("gram", 1, false);
    w.tone("gram", 120_000);
    w.step_ms(120_000);
    assert!(w.mic_samples("gram") > 0);
    assert_eq!(w.selected_profile("gram").as_deref(), Some("a2dp-sink-sbc_xq"));
    assert!(w.has_device("gram", "xps", true));
}

#[test]
fn a26_mute_stop_and_reconnect_follow_the_control_link() {
    let mut w = World::single();
    w.set_case(true);
    w.defer_input("gram", Input::Profiles(default_profiles()));
    w.play("gram");
    w.mic("gram", 1, false);
    w.tone("gram", 200);
    w.settle();
    assert!(w.mic_samples("gram") > 0);
    w.mic("gram", 1, true);
    w.settle();
    assert_eq!(w.mic_samples("gram"), 0);
    w.mic("gram", 0, false);
    w.fail_connect("gram");
    w.settle();
    w.command("gram", "connect");
    w.settle();
    assert_eq!(w.stage("gram"), "ready");
    assert_eq!(w.selected_profile("gram").as_deref(), Some("a2dp-sink-sbc_xq"));
}

#[test]
fn a27_missing_battery_is_not_zero_and_a_stale_lid_is_not_live() {
    let mut w = World::single();
    w.set_case(false);
    w.settle();
    assert!(w.status("gram").get("left").is_none());
    w.battery("gram", Slot::Left, 0, false);
    w.battery("gram", Slot::Right, 9, true);
    w.battery("gram", Slot::Case, 40, true);
    w.settle();
    let s = w.status("gram");
    assert_eq!(
        (&s["left"]["level"], &s["left"]["available"], &s["right"]["level"], &s["case"]["level"]),
        (&0.into(), &true.into(), &9.into(), &40.into())
    );
    w.step_ms(130_000);
    assert_eq!(w.status("gram")["lid_state"], 2);
    assert_ne!(w.status("gram")["last_known_lid_state"], 2);
}

#[test]
fn a28_a_restart_discards_old_callbacks() {
    let mut w = World::single();
    w.set_case(true);
    w.command("gram", "connect");
    w.defer_input("gram", Input::Suspend);
    w.settle();
    w.restart("gram");
    w.fail_connect("gram");
    w.settle();
    w.command("gram", "connect");
    w.settle();
    assert_eq!(w.stage("gram"), "ready");
    assert_eq!(w.status("gram")["control_connection"]["reason"], "");
    assert!(w.seat_up("gram"));
}

#[test]
fn a29_a_video_waits_paused_for_the_airpods_and_resumes_when_they_connect() {
    let mut w = World::single();
    w.set_case(true);
    w.defer_input("gram", Input::Profiles(default_profiles()));
    w.defer_input("gram", Input::Players(Vec::new()));
    w.settle();
    w.player("gram", "video", true);
    w.settle();
    assert_eq!(w.players_paused("gram"), ["video"]);
    // The claim survives the pause: the link comes up and the video plays again.
    w.step_ms(13_000);
    assert_eq!(w.stage("gram"), "ready");
    assert_eq!(w.players_resumed("gram"), ["video"]);
    // A second video while the AirPods are already this computer's is not paused.
    w.player("gram", "second", true);
    w.settle();
    assert_eq!(w.players_paused("gram"), ["video"]);
}
