use crate::support::{card_graph, Slot, World};
use fleetpods::audio::route::{Graph, LiveStream, Output};
use fleetpods::step::Input;
#[test]
fn a21_activation_reselects_the_highest_ranked_stereo_profile() {
    let mut w = World::single();
    w.set_case(true);
    let pods = w.pods_address();
    for restart in [false, true] {
        if restart {
            w.restart("gram");
            w.settle();
            w.set_case(true);
        }
        w.play("gram");
        w.defer_input(
            "gram",
            Input::Audio(card_graph(pods, "bluez_card.pods", Some("off"), "speakers")),
        );
        w.settle();
        assert_eq!(w.selected_profile("gram").as_deref(), Some("a2dp-sink-aac"));
    }
}
#[test]
fn a22_a_reused_stream_id_does_not_restore_the_wrong_stream() {
    let mut w = World::single();
    w.set_case(true);
    let graph_with = |generation, mute, volume| Graph {
        default_sink: "speakers".into(),
        sinks: vec![Output::simple("speakers", None, None)],
        streams: vec![LiveStream {
            id: 4,
            generation,
            sink: "speakers".into(),
            mute,
            temporarily_muted: false,
            volume,
            corked: false,
            pinned: false,
            role: String::new(),
            node: "firefox".into(),
            binary: "firefox".into(),
        }],
        cards: Vec::new(),
    };
    w.defer_input("gram", Input::Audio(graph_with(1, false, 1.4)));
    w.fail_connect("gram");
    w.play("gram");
    w.settle();
    w.defer_input("gram", Input::Audio(graph_with(2, true, 0.2)));
    w.settle();
    w.command("gram", "handoff:release");
    w.step_ms(500);
    let r = w.restorations("gram");
    assert!(
        r.iter().any(|s| s.id == 4 && s.generation == 1) && !r.iter().any(|s| s.generation == 2)
    );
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
    assert!(w.status("gram")["ownership_intent"] == "claim" && w.holder("gram") != "remote");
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
    w.play("gram");
    w.start_mic("gram", 1_000);
    w.settle();
    assert!(
        w.mic_samples("gram") > 0
            && w.selected_profile("gram").as_deref() == Some("a2dp-sink-aac")
            && w.status("gram")["model_number"] == "A3064"
    );
}
#[test]
fn a25_sustained_capture_counts_gaps_without_sleeping() {
    let mut w = World::pair();
    w.set_case(true);
    w.play("gram");
    w.settle();
    w.start_mic("gram", 120_000);
    w.step_ms(120_000);
    assert!(
        w.mic_samples("gram") > 0
            && w.selected_profile("gram").as_deref() == Some("a2dp-sink-aac")
            && w.has_device("gram", "xps", true)
    );
}
#[test]
fn a26_mute_stop_and_reconnect_follow_the_control_link() {
    let mut w = World::single();
    w.set_case(true);
    w.play("gram");
    w.start_mic("gram", 200);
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
    assert!(
        w.stage("gram") == "ready"
            && w.selected_profile("gram").as_deref() == Some("a2dp-sink-aac")
    );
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
    assert!(w.status("gram")["lid_state"] == 2 && w.status("gram")["last_known_lid_state"] != 2);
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
    assert!(
        w.stage("gram") == "ready"
            && w.status("gram")["control_connection"]["reason"] == ""
            && w.seat_up("gram")
    );
}
