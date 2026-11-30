use serde_json::{json, Map, Value};

use crate::audio::mic::Microphone;
use crate::audio::queue::MicPath;
use crate::audio::seat::{Holder, Resolved};
use crate::fleet::enroll::Enrollment;
use crate::fleet::members::{Membership, Store};
use crate::fleet::nearby::Discovery;
use crate::fleet::roster::Peers;
use crate::fleet::route::Routing;
use crate::pods::link::{Connection, Stage};
use crate::pods::prefs::Config;
use crate::pods::reports::{Accessory, Placement, Pod};
use crate::types::{Address, Battery, Clock, Evidence, LidState, MonoMs, UnixMs};

pub struct Snapshot<'a> {
    pub clock: Clock,
    pub local_name: &'a str,
    pub local_address: Option<Address>,
    pub config: &'a Config,
    pub bluetooth_bonded: Option<bool>,
    pub connection: &'a Connection,
    pub accessory: &'a Accessory,
    pub discovery: &'a Discovery,
    pub peers: &'a Peers,
    pub membership: &'a Membership,
    pub enrollment: &'a Enrollment,
    pub routing: &'a Routing,
    pub microphone: &'a Microphone,
    pub mic_path: &'a MicPath,
    pub handoff_yielded: bool,
    pub handoff_failure: &'static str,
    pub handoff_updated: Option<UnixMs>,
    pub audio_seen: bool,
    pub playing: bool,
    pub routed: bool,
    pub resolved: &'a Resolved,
    pub seated: &'a [Address],
    pub held_peers: &'a [Address],
    pub held_reporter: Option<Address>,
    pub pod_peers: &'a [Address],
    pub pod_peers_known: bool,
    pub pod_peers_at: Option<UnixMs>,
    pub displaced: bool,
    pub apple_labels: &'a std::collections::HashMap<Address, String>,
}

pub fn project(s: &Snapshot<'_>) -> Value {
    use std::sync::atomic::Ordering;
    let connected = s.connection.socket_up() == Some(true);
    let model = s.accessory.model;
    let (retry, limit) = s.connection.retry();
    let mut control = json!({
        "stage": published_stage(s),
        "reason": s.connection.reason(),
        "failed_stage": s.connection.failed_stage(),
        "recovering": s.connection.recovering(),
        "retry": retry,
        "retry_limit": limit,
        "peer_reconnect": s.connection.apple_reconnect(),
        "peer_reconnect_error": s.connection.peer_reconnect_error(),
    });
    if let Some(deadline) = s.connection.deadline() {
        control["next_retry_ms"] = json!(s.clock.unix_at(deadline).0);
    }
    let lid = &s.accessory.lid;
    let live_lid = match &lid.latest {
        Evidence::Fresh { value, .. } => value.wire(),
        _ => 2,
    };
    let (holder, playing) = match &s.resolved.holder {
        Holder::Local { playing } => ("local", *playing),
        Holder::Remote { playing, .. } => ("remote", *playing),
        Holder::Unknown => ("", false),
    };
    let roster = s.config.accessory.and_then(|a| s.peers.fresh(s.clock, a));
    let owner_address = match s.resolved.holder {
        Holder::Local { .. } => s.local_address,
        Holder::Remote { address: Some(a), .. } => Some(a),
        _ => roster.and_then(|r| r.audio_source),
    };
    let pod_list = connected.then(|| pod_broadcast(s)).flatten();
    let peer_list_at = match &pod_list {
        Some(_) => s.pod_peers_at.map_or(0, |at| at.0),
        None if connected => 0,
        None => roster.map_or(0, |r| r.sent.0),
    };
    let peer_count = if let Some(listed) = &pod_list {
        listed.len() as i64
    } else if connected {
        roster.map_or(-1, |r| r.peers.len() as i64)
    } else {
        -1
    };
    let mut status = match json!({
        "schema_version": 1,
        "device_name": s.accessory.name,
        "model_name": model.display_name(),
        "model_int": model.wire(),
        "model_number": s.accessory.sku,
        "is_pro_series": model.is_pro_series(),
        "is_headset": model.is_headset(),
        "local_name": s.local_name,
        "local_address": s.local_address.map(|a| a.display()).unwrap_or_default(),
        "supports_noise_off": model.supports_noise_off(),
        "supports_noise_control": model.supports_noise_control(),
        "supports_adaptive": model.supports_adaptive(),
        "supports_conversational_awareness": model.supports_conversation_awareness(),
        "supports_one_bud_anc": model.supports_one_bud_anc(),
        "connected": connected,
        "bluez_connected": s.connection.bluez() == Some(true),
        "ear_reported": s.accessory.ear_reported,
        "pairing_keys_ready": s.membership.any_accessory_keys(),
        "bluetooth_paired": s.config.accessory.is_some(),
        "bluetooth_bonded": s.bluetooth_bonded,
        "handoff_ready": connected && s.connection.stage() == Stage::Ready,
        "control_connection": control,
        "noise_mode": s.accessory.noise.known().map_or(-1, |m| m.wire()),
        "conversational_awareness": s.accessory.conversation.known() == Some(&true),
        "one_bud_anc_mode": s.accessory.one_bud.known() == Some(&true),
        "ear_detection_behavior": s.accessory.ear.known().copied().unwrap_or(s.config.ear).wire(),
    }) {
        Value::Object(map) => map,
        _ => unreachable!(),
    };
    if let Value::Object(rest) = json!({
        "pairing_mode": s.config.accessory.is_none()
            && s.connection.bluez() != Some(true)
            && s.accessory.pairing_at.is_some_and(|at| s.clock.mono.saturating_since(at) < 3000),
        "lid_state": live_lid,
        "last_known_lid_state": lid.last_known.map_or(2, LidState::wire),
        "lid_updated_ms": unix_at(s.clock, lid.latest.at()),
        "last_advertisement_ms": advertised_unix(s.clock, s.accessory.advertised_at),
        "ble_connection_state": s.accessory.ble_connection.unwrap_or(255),
        "case_confirmed_docked": s.accessory.both_docked(),
        "waiting_for_playback": s.displaced,
        "reported_ownership": bit(s.accessory.ownership.known().copied()),
        "audio_source_local": bit(s.accessory.source.known().map(|src| src.local)),
        "audio_source_type": s.accessory.source.known().map_or(-1, |src| i64::from(src.kind.wire())),
        "audio_owner": { "holder": holder, "playing": playing },
        "remote_playing": matches!(s.resolved.holder, Holder::Remote { playing: true, .. }),
        "roster_audio_owner": owner_address.map(|a| a.display()).unwrap_or_default(),
        "ownership_updated_ms": unix_at(s.clock, s.accessory.ownership.at()),
        "source_updated_ms": unix_at(s.clock, s.accessory.source.at()),
        "peer_list_updated_ms": peer_list_at,
        "ownership_intent": s.routing.intent().wire(),
        "handoff_result": s.routing.handoff_result(),
        "remote_peer_count": peer_count,
        "connected_peers": connected_peers(s, connected, pod_list, roster),
        "want_omarchy_seat": s.routing.want_seat(),
        "holding_omarchy_seat": s.routing.want_seat() && !connected,
        "fleet": fleet_value(s),
        "microphone": {
            "phase": s.microphone.phase_wire(),
            "frames": s.microphone.frames(),
            "malformed": s.microphone.malformed(),
            "max_gap_ms": s.microphone.max_gap_ms(),
            "decode_errors": s.mic_path.decode_errors.load(Ordering::Relaxed),
            "dropped": s.mic_path.dropped.load(Ordering::Relaxed),
            "missing": s.mic_path.missing.load(Ordering::Relaxed),
        },
    }) {
        status.extend(rest);
    }
    if let Some(level) = s.accessory.adaptive.known() {
        status.insert("adaptive_noise_level".into(), json!(level));
    }
    insert_batteries(&mut status, s.accessory);
    if let Some(address) = s.accessory.remote_address.known() {
        status.insert("remote_source_address".into(), json!(address.display()));
    }
    let devs = devices(s);
    if !devs.is_empty() {
        status.insert("devices".into(), Value::Array(devs));
    }
    if let Some(outcome) = s.routing.outcome().filter(|o| o.at.0 > 0) {
        status.insert(
            "fleet_outcome".into(),
            json!({
                "at_ms": outcome.at.0,
                "result": outcome.result,
                "peer": outcome.peer.display(),
                "retain": outcome.retain.map(|a| a.display()).unwrap_or_default(),
            }),
        );
    }
    let reconnecting = s.connection.apple_reconnect();
    if s.audio_seen || s.handoff_yielded || reconnecting || !s.handoff_failure.is_empty() {
        let active_play = s.playing && !s.handoff_yielded;
        status.insert(
            "native_handoff".into(),
            json!({
                "enabled": true,
                "yielded": s.handoff_yielded,
                "playing": active_play,
                "connecting": reconnecting,
                "failure": s.handoff_failure,
                "updated_ms": s.handoff_updated.map_or(0, |at| at.0),
                "audio_output": if !s.handoff_yielded && s.routed { "airpods" } else { "" },
                "audio_active": active_play && s.routed,
                "audio_state": if active_play { "playing" } else { "unavailable" },
            }),
        );
    }
    Value::Object(status)
}

fn connected_peers(
    s: &Snapshot<'_>,
    connected: bool,
    pod_list: Option<Vec<Address>>,
    roster: Option<&crate::fleet::roster::RosterReport>,
) -> Vec<Value> {
    let direct_peers = pod_list.is_some();
    let fresh = connected.then(|| roster.map(|r| r.peers.as_slice())).flatten().unwrap_or(&[]);
    let mut peers: Vec<Value> = if let Some(listed) = pod_list {
        listed.iter().map(|a| json!(a.display())).collect()
    } else if !fresh.is_empty() {
        fresh.iter().map(|a| json!(a.display())).collect()
    } else if connected
        && s.held_reporter
            .is_some_and(|r| s.discovery.hosts().iter().any(|h| h.address == r && h.authenticated))
    {
        s.held_peers.iter().map(|a| json!(a.display())).collect()
    } else {
        Vec::new()
    };
    if connected && !s.pod_peers_known {
        for address in s.seated {
            if peers.len() >= 2 {
                break;
            }
            let text = address.display();
            if s.membership.contains(*address)
                && !peers.iter().any(|v| v.as_str() == Some(text.as_str()))
            {
                peers.push(json!(text));
            }
        }
    }
    if !direct_peers
        && matches!(
            s.routing.phase(),
            crate::fleet::route::Phase::Connecting | crate::fleet::route::Phase::WaitingCompletion
        )
    {
        if let (Some(helper), Some(retained)) = (s.routing.peer(), s.routing.retain()) {
            if helper != retained {
                let helper = helper.display();
                peers.retain(|p| p.as_str() != Some(helper.as_str()));
            }
        }
    }
    peers
}

pub fn accessory_entry(
    address: Address,
    accessory: &Accessory,
    selected: bool,
    keys_ready: bool,
    now: Clock,
) -> Value {
    let live = match &accessory.lid.latest {
        Evidence::Fresh { value, .. } => value.wire(),
        _ => 2,
    };
    let mut object = match json!({
        "address": address.display(),
        "device_name": accessory.name,
        "model_name": accessory.model.display_name(),
        "model_int": accessory.model.wire(),
        "model_number": accessory.sku,
        "selected": selected,
        "keys_ready": keys_ready,
        "is_headset": accessory.model.is_headset(),
        "last_advertisement_ms": advertised_unix(now, accessory.advertised_at),
        "ble_connection_state": accessory.ble_connection.unwrap_or(255),
        "lid_state": live,
        "last_known_lid_state": accessory.lid.last_known.map_or(2, LidState::wire),
    }) {
        Value::Object(map) => map,
        _ => unreachable!(),
    };
    insert_batteries(&mut object, accessory);
    Value::Object(object)
}

fn insert_batteries(status: &mut Map<String, Value>, accessory: &Accessory) {
    if let Some(pod) = pod_value(&accessory.left, &accessory.left_placement) {
        status.insert("left".into(), pod);
    }
    if let Some(pod) = pod_value(&accessory.right, &accessory.right_placement) {
        status.insert("right".into(), pod);
    }
    if let Some(battery) = accessory.case_battery.known() {
        status.insert("case".into(), Value::Object(battery_map(battery)));
    }
    let mut headset = accessory.headset.known().map(|b| Value::Object(battery_map(b)));
    if let Some(worn) = accessory.head_worn() {
        headset.get_or_insert_with(|| json!({"available": true}))["worn"] = json!(worn);
    }
    if let Some(headset) = headset {
        status.insert("headset".into(), headset);
    }
}

fn pod_value(pod: &Evidence<Pod>, placement: &Evidence<Placement>) -> Option<Value> {
    let battery = pod.known();
    let placement = placement
        .as_fresh()
        .copied()
        .or_else(|| pod.as_fresh().map(|p| Placement { in_ear: p.in_ear, in_case: p.in_case }));
    if battery.is_none() && placement.is_none() {
        return None;
    }
    let mut object = battery
        .map(|p| battery_map(&p.battery))
        .unwrap_or_else(|| Map::from_iter([("available".into(), json!(true))]));
    if let Some(in_ear) = placement.and_then(|p| p.in_ear) {
        object.insert("in_ear".into(), json!(in_ear));
    }
    if let Some(in_case) = placement.and_then(|p| p.in_case) {
        object.insert("in_case".into(), json!(in_case));
    }
    Some(Value::Object(object))
}

fn battery_map(battery: &Battery) -> Map<String, Value> {
    Map::from_iter([
        ("available".into(), json!(true)),
        ("charging".into(), json!(battery.charging)),
        ("level".into(), json!(battery.level())),
    ])
}

fn published_stage(s: &Snapshot<'_>) -> &'static str {
    let stage = s.connection.stage();
    if stage == Stage::Waiting && s.accessory.connection_available(s.clock.mono) {
        "idle"
    } else {
        stage.wire()
    }
}

fn fleet_value(s: &Snapshot<'_>) -> Value {
    let enrollment = s.enrollment;
    let (peer_address, peer_name) = match enrollment.peer() {
        Some((a, name)) => (a.display(), name.to_string()),
        None => (String::new(), String::new()),
    };
    let mut fleet = json!({
        "phase": enrollment.phase().wire(),
        "id": enrollment.id().map(|id| id.hex()).unwrap_or_default(),
        "peer_address": peer_address,
        "peer_name": peer_name,
        "initiator": enrollment.initiator(),
        "expires_ms": enrollment.expiry().map_or(0, |at| s.clock.unix_at(at).0),
        "error": enrollment.error(),
        "code_attempt": enrollment.code_attempt(),
        "enrolled": matches!(s.membership.store(), Store::Open(_)),
        "waiting_for_keyring": matches!(s.membership.store(), Store::Unavailable),
        "available": false,
        "routing": {
            "phase": s.routing.phase().wire(),
            "busy": s.routing.phase().busy(),
            "admission": s.routing.admission(),
            "error": s.routing.error(),
            "peer": s.routing.peer().map(|a| a.display()).unwrap_or_default(),
            "retain": s.routing.retain().map(|a| a.display()).unwrap_or_default(),
        },
        "roster": roster_value(s),
    });
    if let Some(code) = enrollment.displayed_code() {
        fleet["code"] = json!(code);
    }
    fleet
}

fn pod_broadcast(s: &Snapshot<'_>) -> Option<Vec<Address>> {
    if !s.pod_peers_known || s.connection.stage() != Stage::Ready {
        return None;
    }
    let Some(local) = s.local_address else { return Some(Vec::new()) };
    if s.pod_peers.contains(&local) && s.pod_peers.len() <= 2 {
        let report =
            s.config.accessory.zip(s.held_reporter).and_then(|(a, r)| {
                s.peers.fresh_from(s.clock, a, r).map(|rep| rep.peers.as_slice())
            });
        Some(crate::fleet::roster::complete_solo_list(
            s.pod_peers,
            local,
            s.held_reporter,
            report.unwrap_or(&[]),
        ))
    } else {
        Some(Vec::new())
    }
}

fn roster_value(s: &Snapshot<'_>) -> Value {
    let Some(report) = s.config.accessory.and_then(|a| s.peers.fresh(s.clock, a)) else {
        return json!({});
    };
    json!({
        "reporter": report.reporter_address.display(),
        "accessory": report.accessory.display(),
        "peers": report.peers.iter().map(|a| a.display()).collect::<Vec<_>>(),
        "audio_source": report.audio_source.map(|a| a.display()).unwrap_or_default(),
        "sent_ms": report.sent.0,
        "pending": report.flag.is_pending(),
        "audio_idle": report.flag.is_audio_idle(),
    })
}

fn devices(s: &Snapshot<'_>) -> Vec<Value> {
    let mut rows: Vec<Value> = Vec::new();
    let seen = |rows: &[Value], text: &str| {
        rows.iter().any(|r| r.get("address").and_then(Value::as_str) == Some(text))
    };
    if let Store::Open(fleet) = s.membership.store() {
        for member in &fleet.members {
            let presence = s.discovery.hosts().iter().find(|h| h.address == member.address);
            let unjoined = presence.is_some_and(|h| !h.authenticated && h.enrolled == Some(false));
            let mut row = json!({
                "address": member.address.display(),
                "label": member.label,
                "kind": "omarchy",
                "discovered": unjoined,
                "nearby": unjoined || presence.is_some_and(|h| h.authenticated),
            });
            if unjoined {
                row["fleet_enrolled"] = json!(false);
            }
            rows.push(row);
        }
    }
    for nearby in s.discovery.hosts() {
        let address = nearby.address.display();
        if !seen(&rows, &address) {
            rows.push(json!({
                "address": address,
                "label": nearby.name,
                "fleet_enrolled": nearby.enrolled,
                "kind": "omarchy",
                "discovered": true,
            }));
        }
    }
    for (address, label) in s.apple_labels {
        let text = address.display();
        if Some(*address) != s.local_address
            && Some(*address) != s.config.accessory
            && !seen(&rows, &text)
        {
            rows.push(json!({
                "address": text,
                "label": label,
                "kind": "apple",
                "discovered": false,
                "nearby": false,
            }));
        }
    }
    rows.sort_by(|l, r| {
        l["address"].as_str().unwrap_or("").cmp(r["address"].as_str().unwrap_or(""))
    });
    rows
}

fn bit(value: Option<bool>) -> i64 {
    match value {
        Some(true) => 1,
        Some(false) => 0,
        None => -1,
    }
}

fn unix_at(clock: Clock, at: Option<MonoMs>) -> u64 {
    at.map_or(0, |at| clock.unix_at(at).0)
}

fn advertised_unix(clock: Clock, at: Option<MonoMs>) -> u64 {
    let ms = unix_at(clock, at);
    ms - ms % 2_000
}

pub fn lifecycle(p: &crate::pods::lifecycle::Progress<'_>) -> Value {
    use crate::pods::lifecycle::Handsfree;
    use crate::retry::State;
    json!({
        "state": p.state.wire(), "waiting_for": p.waiting_for,
        "audio_profile": match p.audio.state() {
            State::Idle => "idle", State::Running { .. } | State::Confirming { .. } => "connecting",
            State::Backoff { .. } | State::Deferred { .. } => "retry_wait", State::Succeeded { .. } => "connected",
            State::Exhausted => "exhausted",
        },
        "handsfree": match p.handsfree {
            Handsfree::Idle => "idle", Handsfree::Waiting { .. } => "waiting",
            Handsfree::Connecting { .. } => "connecting", Handsfree::Finished { ok: true } => "complete",
            Handsfree::Finished { ok: false } => "failed", Handsfree::Unsupported => "unsupported",
        },
        "codec": match p.codec.state() {
            State::Idle => "idle", State::Running { .. } => "selecting",
            State::Confirming { .. } => "awaiting_graph", State::Succeeded { .. } => "selected",
            State::Backoff { .. } | State::Deferred { .. } => "retry_wait", State::Exhausted => "exhausted",
        },
    })
}
