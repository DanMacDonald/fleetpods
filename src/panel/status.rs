use serde_json::{json, Map, Value};
use std::sync::atomic::Ordering;

use crate::audio::seat::Holder;
use crate::daemon::Daemon;
use crate::fleet::members::Store;
use crate::pods::link::Stage;
use crate::pods::reports::{Accessory, Placement, Pod};
use crate::types::{Address, Battery, Clock, Evidence, LidState, MonoMs};

pub fn project(d: &Daemon, now: Clock) -> Value {
    let resolved = d.resolved(now);
    let telemetry = d.fleet_pod_state(now);
    let projected = telemetry
        .map(|p| crate::fleet::pod_state::Sharing::project(p, &d.accessory, d.ready(), now));
    let acc = projected.as_ref().map(|(a, _)| a).unwrap_or(&d.accessory);
    let connected = d.connection.socket == Some(true);
    let model = acc.model;
    let (retry, limit) = d.connection.retry();
    let mut control = json!({
        "stage": if d.connection.stage() == Stage::Waiting && acc.connection_available(now.mono) {
            "idle"
        } else {
            d.connection.stage().wire()
        },
        "reason": d.connection.reason(), "failed_stage": d.connection.failed_stage(),
        "recovering": d.connection.recovering(), "retry": retry, "retry_limit": limit,
        "peer_reconnect": d.connection.apple_reconnect(),
        "peer_reconnect_error": d.connection.peer_reconnect_error,
    });
    if let Some(deadline) = d.connection.deadline() {
        control["next_retry_ms"] = json!(now.unix_at(deadline).0);
    }
    let (holder, playing) = match &resolved.holder {
        Holder::Local { playing } => ("local", *playing),
        Holder::Remote { playing, .. } => ("remote", *playing),
        Holder::Unknown => ("", false),
    };
    let roster = d.config.accessory.and_then(|a| d.peers.fresh(now, a));
    let owner_address = match resolved.holder {
        Holder::Local { .. } => d.local_address,
        Holder::Remote { address: Some(a), .. } => Some(a),
        _ => roster.and_then(|r| r.audio_source),
    };
    let pod_list = (d.link_up() && d.pod_peers_known).then(|| d.pod_broadcast(now));
    let peer_list_at = match &pod_list {
        Some(_) => d.pod_peers_at.map_or(0, |at| at.0),
        None if connected => 0,
        None => roster.map_or(0, |r| r.sent.0),
    };
    let peer_count = match &pod_list {
        Some(listed) => listed.len() as i64,
        None if connected => roster.map_or(-1, |r| r.peers.len() as i64),
        None => -1,
    };
    let mut status = as_map(json!({
        "schema_version": 1, "device_name": acc.name, "model_name": model.display_name(),
        "model_int": model.wire(), "model_number": acc.sku,
        "is_pro_series": model.is_pro_series(), "is_headset": model.is_headset(),
        "local_name": d.local_name,
        "local_address": d.local_address.map(Address::display).unwrap_or_default(),
        "supports_noise_off": model.supports_noise_off(),
        "supports_noise_control": model.supports_noise_control(),
        "supports_adaptive": model.supports_adaptive(),
        "supports_conversational_awareness": model.supports_conversation_awareness(),
        "supports_one_bud_anc": model.supports_one_bud_anc(),
        "connected": connected, "bluez_connected": d.connection.bluez == Some(true),
        "ear_reported": acc.ear_reported,
        "pairing_keys_ready": !d.membership.accessory_keys.is_empty(),
        "bluetooth_paired": d.config.accessory.is_some(), "bluetooth_bonded": d.bluetooth_bonded,
        "handoff_ready": d.link_up(), "control_connection": control,
        "noise_mode": acc.noise.known().map_or(-1, |m| m.wire()),
        "conversational_awareness": acc.conversation.known() == Some(&true),
        "one_bud_anc_mode": acc.one_bud.known() == Some(&true),
        "ear_detection_behavior": acc.ear.known().copied().unwrap_or(d.config.prefs.ear).wire(),
    }));
    status.extend(as_map(json!({
        "pairing_mode": d.config.accessory.is_none()
            && d.connection.bluez != Some(true)
            && acc.pairing_at.is_some_and(|at| now.mono.saturating_since(at) < 3000),
        "lid_state": acc.lid.latest.as_fresh().copied().map_or(2, LidState::wire),
        "last_known_lid_state": acc.lid.last_known.map_or(2, LidState::wire),
        "lid_updated_ms": unix_at(now, acc.lid.latest.at()),
        "last_advertisement_ms": advertised_unix(now, acc.advertised_at),
        "ble_connection_state": acc.ble_connection.unwrap_or(255),
        "case_confirmed_docked": acc.both_docked(),
        "waiting_for_playback": d.hold.is_displaced(),
        "reported_ownership": acc.ownership.known().copied().map_or(-1, i64::from),
        "audio_source_local": acc.source.known().map(|s| s.local).map_or(-1, i64::from),
        "audio_source_type": acc.source.known().map_or(-1, |src| i64::from(src.kind.wire())),
        "audio_owner": { "holder": holder, "playing": playing },
        "remote_playing": matches!(resolved.holder, Holder::Remote { playing: true, .. }),
        "roster_audio_owner": owner_address.map(Address::display).unwrap_or_default(),
        "ownership_updated_ms": unix_at(now, acc.ownership.at()),
        "source_updated_ms": unix_at(now, acc.source.at()),
        "peer_list_updated_ms": peer_list_at,
        "ownership_intent": d.routing.intent.wire(),
        "handoff_result": "none",
        "remote_peer_count": peer_count,
        "connected_peers": connected_peers(d, connected, pod_list, roster),
        "want_omarchy_seat": d.routing.want_seat,
        "holding_omarchy_seat": d.routing.want_seat && !connected,
        "fleet": fleet_value(d, roster, now),
        "microphone": {
            "phase": d.microphone.phase_wire(), "frames": d.microphone.frames,
            "malformed": d.microphone.malformed, "max_gap_ms": d.microphone.max_gap_ms,
            "decode_errors": d.mic_path.decode_errors.load(Ordering::Relaxed),
            "dropped": d.mic_path.dropped.load(Ordering::Relaxed),
            "missing": d.mic_path.missing.load(Ordering::Relaxed),
        },
        "fleet_pod_state": telemetry.map(|p| json!({
            "reporter": p.identity.reporter.display(), "sequence": p.sequence,
            "sent_ms": p.sent.0, "age_ms": now.unix.0.saturating_sub(p.sent.0),
            "used_fields": projected.as_ref().map(|(_, used)| used),
        })),
        "fleet_preference": d.preferred_connector().map(|r| json!({
            "device": r.owner.display(), "activity_ms": r.at.0,
            "local": Some(r.owner) == d.local_address,
        })),
        "connection_lifecycle": lifecycle(&d.lifecycle.progress()),
        "audio_transport_active": d.selected.transport_active,
        "pods_volume": d.selected.pods_volume.map(|(raw, adjusted)| json!({
            "percent": (u32::from(raw) * 100 + 63) / 127, "adjusted_ms": adjusted.map_or(0, |at| at.0),
        })),
        "nearby_airpods": d.nearby_pods.status(now.mono),
        "audio_output_health": {
            "state": d.config.accessory.and_then(|a| d.output_health.output(a)).map(|o| o.state.raw()),
            "resets": d.session.output_recovery.resets,
            "last_reset_ok": d.session.output_recovery.last_ok,
        },
        "pairing_candidates": if d.config.accessory.is_none() {
            d.nearby_pods.pairing_count(now.mono)
        } else {
            0
        },
        "accessories": accessories(d, now),
    })));
    if let Some(level) = acc.adaptive.known() {
        status.insert("adaptive_noise_level".into(), json!(level));
    }
    insert_batteries(&mut status, acc);
    if let Some(address) = acc.remote_address.known() {
        status.insert("remote_source_address".into(), json!(address.display()));
    }
    let devs = devices(d);
    if !devs.is_empty() {
        status.insert("devices".into(), Value::Array(devs));
    }
    if let Some(o) = d.routing.outcome.as_ref().filter(|o| o.at.0 > 0) {
        status.insert(
            "fleet_outcome".into(),
            json!({
                "at_ms": o.at.0, "result": o.result, "peer": o.peer.display(),
                "retain": o.retain.map(Address::display).unwrap_or_default(),
            }),
        );
    }
    let (yielded, failure, reconnecting) =
        (d.seat.yielded(), d.seat.failure, d.connection.apple_reconnect());
    if d.last_graph.is_some() || yielded || reconnecting || !failure.is_empty() {
        let (active_play, routed) = (d.audio.local_playing && !yielded, d.audio.routed);
        status.insert(
            "native_handoff".into(),
            json!({
                "enabled": true, "yielded": yielded, "playing": active_play,
                "connecting": reconnecting, "failure": failure,
                "updated_ms": d.seat.updated.map_or(0, |at| at.0),
                "audio_output": if !yielded && routed { "airpods" } else { "" },
                "audio_active": active_play && routed,
                "audio_state": if active_play { "playing" } else { "unavailable" },
            }),
        );
    }
    Value::Object(status)
}

fn as_map(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => unreachable!(),
    }
}

fn accessories(d: &Daemon, now: Clock) -> Vec<Value> {
    let mut list = Vec::new();
    let mut push = |addr: Address, acc: &Accessory, selected: bool, keys_ready: bool| {
        let mut obj = as_map(json!({
            "address": addr.display(), "device_name": acc.name,
            "model_name": acc.model.display_name(), "model_int": acc.model.wire(),
            "model_number": acc.sku, "selected": selected, "keys_ready": keys_ready,
            "is_headset": acc.model.is_headset(),
            "last_advertisement_ms": advertised_unix(now, acc.advertised_at),
            "ble_connection_state": acc.ble_connection.unwrap_or(255),
            "lid_state": acc.lid.latest.as_fresh().copied().map_or(2, LidState::wire),
            "last_known_lid_state": acc.lid.last_known.map_or(2, LidState::wire),
        }));
        insert_batteries(&mut obj, acc);
        list.push(Value::Object(obj));
    };
    if let Some(a) = d.config.accessory {
        push(a, &d.accessory, true, d.membership.accessory_keys.contains_key(&a));
    }
    for (&a, report) in &d.tracked {
        push(a, report, false, d.membership.accessory_keys.contains_key(&a));
    }
    let empty = Accessory::default();
    for &a in d.membership.accessory_keys.keys() {
        if d.config.accessory != Some(a) && !d.tracked.contains_key(&a) {
            push(a, &empty, false, true);
        }
    }
    list
}

fn connected_peers(
    d: &Daemon,
    connected: bool,
    pod_list: Option<Vec<Address>>,
    roster: Option<&crate::fleet::roster::RosterReport>,
) -> Vec<Value> {
    let direct = pod_list.is_some();
    let fresh = connected.then(|| roster.map(|r| r.peers.as_slice())).flatten().unwrap_or(&[]);
    let source: &[Address] = if let Some(ref listed) = pod_list {
        listed
    } else if !fresh.is_empty() {
        fresh
    } else if connected
        && d.selected
            .held_reporter
            .is_some_and(|r| d.discovery.hosts().iter().any(|h| h.address == r && h.authenticated))
    {
        &d.selected.held_peers
    } else {
        &[]
    };
    let mut peers: Vec<String> = source.iter().copied().map(Address::display).collect();
    if connected && !d.pod_peers_known {
        for &address in &d.selected.peers_seated {
            if peers.len() >= 2 {
                break;
            }
            let text = address.display();
            if d.membership.contains(address) && !peers.contains(&text) {
                peers.push(text);
            }
        }
    }
    if !direct
        && matches!(
            d.routing.phase,
            crate::fleet::route::Phase::Connecting | crate::fleet::route::Phase::WaitingCompletion
        )
    {
        if let (Some(helper), Some(retained)) = (d.routing.peer, d.routing.retain) {
            if helper != retained {
                let helper = helper.display();
                peers.retain(|p| p != &helper);
            }
        }
    }
    peers.into_iter().map(Value::String).collect()
}

fn insert_batteries(status: &mut Map<String, Value>, accessory: &Accessory) {
    for (k, pod, place) in [
        ("left", &accessory.left, &accessory.left_placement),
        ("right", &accessory.right, &accessory.right_placement),
    ] {
        if let Some(v) = pod_value(pod, place) {
            status.insert(k.into(), v);
        }
    }
    if let Some(b) = accessory.case_battery.known() {
        status.insert("case".into(), Value::Object(battery_map(b)));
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
    let mut obj = battery
        .map(|p| battery_map(&p.battery))
        .unwrap_or_else(|| Map::from_iter([("available".into(), json!(true))]));
    if let Some(v) = placement.and_then(|p| p.in_ear) {
        obj.insert("in_ear".into(), json!(v));
    }
    if let Some(v) = placement.and_then(|p| p.in_case) {
        obj.insert("in_case".into(), json!(v));
    }
    Some(Value::Object(obj))
}

fn battery_map(b: &Battery) -> Map<String, Value> {
    Map::from_iter([
        ("available".into(), json!(true)),
        ("charging".into(), json!(b.charging)),
        ("level".into(), json!(b.level())),
    ])
}

fn fleet_value(
    d: &Daemon,
    roster: Option<&crate::fleet::roster::RosterReport>,
    now: Clock,
) -> Value {
    let e = &d.enrollment;
    let cur = e.current.as_ref();
    let (peer_address, peer_name) =
        e.peer().map_or_else(Default::default, |(a, n)| (a.display(), n.to_string()));
    let roster_json = roster.map_or_else(
        || json!({}),
        |r| {
            json!({
                "reporter": r.reporter_address.display(), "accessory": r.accessory.display(),
                "peers": r.peers.iter().map(|a| a.display()).collect::<Vec<_>>(),
                "audio_source": r.audio_source.map(Address::display).unwrap_or_default(),
                "sent_ms": r.sent.0, "pending": r.flag.is_pending(),
                "audio_idle": r.flag.is_audio_idle(),
            })
        },
    );
    let mut fleet = json!({
        "phase": e.phase().wire(),
        "id": cur.map(|x| x.id.hex()).unwrap_or_default(),
        "peer_address": peer_address, "peer_name": peer_name,
        "initiator": cur.is_some_and(|x| x.initiator),
        "expires_ms": cur.filter(|x| x.phase.active()).map_or(0, |x| now.unix_at(x.expiry).0),
        "error": cur.map_or("", |x| x.error.as_str()),
        "code_attempt": cur.map_or(0, |x| x.code_attempt),
        "enrolled": matches!(d.membership.store, Store::Open(_)),
        "waiting_for_keyring": matches!(d.membership.store, Store::Unavailable),
        "available": false,
        "routing": {
            "phase": d.routing.phase.wire(), "busy": d.routing.phase.busy(),
            "admission": d.routing.admission, "error": d.routing.error,
            "peer": d.routing.peer.map(Address::display).unwrap_or_default(),
            "retain": d.routing.retain.map(Address::display).unwrap_or_default(),
        },
        "roster": roster_json,
    });
    if let Some(code) = e.displayed_code() {
        fleet["code"] = json!(code);
    }
    fleet
}

fn devices(d: &Daemon) -> Vec<Value> {
    let mut rows: Vec<Value> = Vec::new();
    let seen = |rows: &[Value], text: &str| {
        rows.iter().any(|r| r.get("address").and_then(Value::as_str) == Some(text))
    };
    if let Store::Open(fleet) = &d.membership.store {
        for member in &fleet.members {
            let presence = d.discovery.hosts().iter().find(|h| h.address == member.address);
            let unjoined = presence.is_some_and(|h| !h.authenticated && h.enrolled == Some(false));
            let mut row = json!({
                "address": member.address.display(), "label": member.label, "kind": "omarchy",
                "discovered": unjoined,
                "nearby": unjoined || presence.is_some_and(|h| h.authenticated),
            });
            if unjoined {
                row["fleet_enrolled"] = json!(false);
            }
            rows.push(row);
        }
    }
    for nearby in d.discovery.hosts() {
        let address = nearby.address.display();
        if !seen(&rows, &address) {
            rows.push(json!({
                "address": address, "label": nearby.name, "fleet_enrolled": nearby.enrolled,
                "kind": "omarchy", "discovered": true,
            }));
        }
    }
    for (address, label) in &d.apple_labels {
        let text = address.display();
        if Some(*address) != d.local_address
            && Some(*address) != d.config.accessory
            && !seen(&rows, &text)
        {
            rows.push(json!({
                "address": text, "label": label, "kind": "apple",
                "discovered": false, "nearby": false,
            }));
        }
    }
    rows.sort_by(|l, r| {
        l["address"].as_str().unwrap_or("").cmp(r["address"].as_str().unwrap_or(""))
    });
    rows
}

fn unix_at(clock: Clock, at: Option<MonoMs>) -> u64 {
    at.map_or(0, |at| clock.unix_at(at).0)
}

fn advertised_unix(clock: Clock, at: Option<MonoMs>) -> u64 {
    let ms = unix_at(clock, at);
    ms - ms % 2_000
}

fn lifecycle(p: &crate::pods::lifecycle::Progress<'_>) -> Value {
    use crate::pods::lifecycle::Handsfree;
    use crate::retry::State;
    json!({
        "state": p.state.wire(), "waiting_for": p.waiting_for,
        "audio_profile": match p.audio.state() {
            State::Idle => "idle",
            State::Running { .. } | State::Confirming { .. } => "connecting",
            State::Backoff { .. } | State::Deferred { .. } => "retry_wait",
            State::Succeeded { .. } => "connected",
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
            State::Backoff { .. } | State::Deferred { .. } => "retry_wait",
            State::Exhausted => "exhausted",
        },
    })
}
