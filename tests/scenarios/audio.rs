use crate::support::{card_graph, Slot, World};
use fleetpods::audio::route::{Graph, LiveStream, Output};
use fleetpods::step::Input;
fn playing_mic(mut w: World, ms: u64, step: u64) -> World {
    w.set_case(true).play("gram").settle().mic("gram", 1, false, ms).step_ms(step);
    w
}
fn stream_graph(generation: u64, mute: bool, volume: f64) -> Graph {
    Graph {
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
    }
}
#[test]
fn a21_activation_reselects_the_highest_ranked_stereo_profile() {
    let mut w = World::single().case(true);
    for restart in [false, true] {
        if restart {
            w.restart("gram").settle().set_case(true);
        }
        let g = card_graph(w.pods(), "bluez_card.pods", Some("off"), "speakers");
        w.play("gram").defer_input("gram", Input::Audio(g)).settle();
        assert_eq!(w["gram"].selected_profile.as_deref(), Some("a2dp-sink-aac"));
    }
}
#[test]
fn a22_a_reused_stream_id_does_not_restore_the_wrong_stream() {
    let mut w = World::single().case(true);
    w.defer_input("gram", Input::Audio(stream_graph(1, false, 1.4)))
        .fail_connect("gram")
        .play("gram")
        .settle();
    w.defer_input("gram", Input::Audio(stream_graph(2, true, 0.2)))
        .settle()
        .cmd("gram", "handoff:release");
    w.step_ms(500);
    let r = &w["gram"].restorations;
    assert!(
        r.iter().any(|s| s.id == 4 && s.generation == 1) && !r.iter().any(|s| s.generation == 2)
    );
}
#[test]
fn a23_ear_removal_and_conversation_awareness_restore_volume() {
    let mut w = World::single().case(true);
    w.play("gram").cmd("gram", "ca:on");
    w.settle().ears("gram", Some(false), Some(true)).step_ms(500);
    assert!(w.status("gram")["ownership_intent"] == "claim" && w.holder("gram") != "remote");
    w.ears("gram", Some(true), Some(true)).step_ms(500);
    assert_eq!(w.holder("gram"), "local");
    w.remote_playing("iphone").ears("gram", Some(false), Some(false)).advance(500);
    w.ears("gram", Some(true), Some(true)).step_ms(500);
    assert_eq!(w.holder("gram"), "remote");
}
#[test]
fn a24_recording_uses_the_airpods_input_and_keeps_stereo() {
    let w = playing_mic(World::single(), 1_000, 0);
    assert!(w["gram"].samples > 0 && w.status("gram")["model_number"] == "A3064");
    assert_eq!(w["gram"].selected_profile.as_deref(), Some("a2dp-sink-aac"));
}
#[test]
fn a25_sustained_capture_counts_gaps_without_sleeping() {
    let w = playing_mic(World::pair(), 120_000, 120_000);
    assert!(w["gram"].samples > 0 && w.has_device("gram", "xps", true));
    assert_eq!(w["gram"].selected_profile.as_deref(), Some("a2dp-sink-aac"));
}
#[test]
fn a26_mute_stop_and_reconnect_follow_the_control_link() {
    let mut w = playing_mic(World::single(), 200, 0);
    assert!(w["gram"].samples > 0);
    w.mic("gram", 1, true, 0).settle();
    assert_eq!(w["gram"].samples, 0);
    w.mic("gram", 0, false, 0).fail_connect("gram").settle().connect("gram", 0);
    assert!(
        w.stage("gram") == "ready"
            && w["gram"].selected_profile.as_deref() == Some("a2dp-sink-aac")
    );
}
#[test]
fn a27_missing_battery_is_not_zero_and_a_stale_lid_is_not_live() {
    let mut w = World::single().case(false).settled();
    assert!(w.status("gram").get("left").is_none());
    w.battery("gram", Slot::Left, 0, false).battery("gram", Slot::Right, 9, true);
    w.battery("gram", Slot::Case, 40, true).settle();
    let s = w.status("gram");
    assert!(s["left"]["level"] == 0 && s["left"]["available"] == true);
    assert!(s["right"]["level"] == 9 && s["case"]["level"] == 40);
    w.step_ms(130_000);
    let s = w.status("gram");
    assert!(s["lid_state"] == 2 && s["last_known_lid_state"] != 2);
}
#[test]
fn a28_a_restart_discards_old_callbacks() {
    let mut w = World::single().case(true);
    w.cmd("gram", "connect");
    w.defer_input("gram", Input::Suspend).settle().restart("gram").fail_connect("gram").settle();
    w.connect("gram", 0);
    assert!(w.stage("gram") == "ready" && w.seat_up("gram"));
    assert!(w.str_at("gram", "control_connection.reason").is_empty());
}
