use crate::audio::{route::Health, seat::Holder};
use crate::daemon::{session::PendingJoin, Daemon};
use crate::fleet::{
    roster::{RosterFlag, RosterReport},
    route::Phase as RoutePhase,
};
use crate::pods::{air::BleLinkState, lifecycle::Handsfree, link::Stage, reports::Accessory};
use crate::retry::State as TaskState;
use crate::types::{Address, Battery, Clock, LidState, MonoMs};
use serde_json::{json, Map, Value};
use std::sync::atomic::Ordering;
fn as_map(v: Value) -> Map<String, Value> {
    let Value::Object(m) = v else { unreachable!() };
    m
}
fn opt_addr(a: Option<Address>) -> String {
    a.map(Address::display).unwrap_or_default()
}
fn unix_at(c: Clock, at: Option<MonoMs>) -> u64 {
    at.map_or(0, |at| c.unix_at(at).0)
}
fn addrs(list: &[Address]) -> Vec<String> {
    list.iter().map(|a| a.display()).collect()
}
fn bat(b: Option<&Battery>, p: bool, kv: &[(&str, Option<bool>)]) -> Option<Value> {
    ret!(b.is_none() && !p && kv.iter().all(|(_, v)| v.is_none()), None);
    let mut m = b.map_or_else(
        || as_map(json!({ "available": true })),
        |b| as_map(json!({ "available": true, "charging": b.charging, "level": b.level() })),
    );
    for &(k, v) in kv {
        if let Some(v) = v {
            m.insert(k.into(), json!(v));
        }
    }
    Some(Value::Object(m))
}
pub fn project(d: &Daemon, now: Clock) -> Value {
    let (res, tel) = (d.resolved(now), d.fleet_pod_state(now));
    let proj = tel.map(|p| p.state.project(&d.accessory, d.ready(), now));
    let acc = proj.as_ref().map_or(&d.accessory, |(a, _)| a);
    let (conn, m, (retry, limit)) =
        (d.connection.socket == Some(true), acc.model, d.connection.retry());
    let stage = if matches!(d.session.pending_join, PendingJoin::AppleReconnect(_, Some(_))) {
        "connecting"
    } else if d.connection.stage() == Stage::Idle
        && d.config.accessory.is_some()
        && !acc.connection_available(now.mono)
    {
        "waiting"
    } else {
        d.connection.stage().wire()
    };
    let mut ctrl = json!({
        "stage": stage, "reason": d.connection.reason(), "failed_stage": d.connection.failed_stage(),
        "recovering": d.connection.recovering(), "retry": retry, "retry_limit": limit,
        "peer_reconnect": d.connection.apple_reconnect(), "peer_reconnect_error": d.connection.peer_reconnect_error,
    });
    if let Some(dl) = d.connection.deadline() {
        ctrl["next_retry_ms"] = json!(now.unix_at(dl).0);
    }
    let (holder, playing) = match &res.holder {
        Holder::Local { playing } => ("local", *playing),
        Holder::Remote { playing, .. } => ("remote", *playing),
        Holder::Unknown => ("", false),
    };
    let roster = d.config.accessory.and_then(|a| d.peers.fresh(now, a));
    let owner_addr = match res.holder {
        Holder::Local { .. } => d.local_address,
        Holder::Remote { address: Some(a), .. } => Some(a),
        _ => roster.and_then(|r| r.audio_source),
    };
    let (pod_list, pod_list_at) = (d.link_up() && d.pod_peers_known())
        .then(|| (d.pod_broadcast(now), d.selected.pod_peers.at.map_or(0, |at| at.0)))
        .filter(|(l, _)| !l.is_empty())
        .or_else(|| d.direct_audio_peers().map(|(l, at)| (l, now.unix_at(at).0)))
        .map_or((None, None), |(l, at)| (Some(l), Some(at)));
    let peer_list_at = match pod_list_at {
        Some(at) => at,
        None if conn => 0,
        None => roster.map_or(0, |r| r.sent.0),
    };
    let lp = d.lifecycle.progress();
    let tw = |s, run, conf, done| match s {
        TaskState::Idle => "idle",
        TaskState::Running { .. } => run,
        TaskState::Confirming { .. } => conf,
        TaskState::Backoff { .. } | TaskState::Deferred { .. } => "retry_wait",
        TaskState::Succeeded { .. } => done,
        TaskState::Exhausted => "exhausted",
    };
    let mut status = as_map(json!({
        "schema_version": 1, "is_pro_series": m.is_pro_series(),
        "local_name": d.local_name, "local_address": opt_addr(d.local_address),
        "supports_noise_off": m.supports_noise_off(), "supports_noise_control": m.supports_noise_control(),
        "supports_adaptive": m.supports_adaptive(), "connected": conn, "bluez_connected": d.connection.bluez == Some(true),
        "ear_reported": acc.ear_reported(), "pairing_keys_ready": !d.membership.accessory_keys.is_empty(),
        "bluetooth_paired": d.config.accessory.is_some(), "bluetooth_bonded": d.bluetooth_bonded,
        "bluetooth_config": { "ble_advertising_blocked": d.bluetooth_config.privacy_mode.is_some(), "privacy_mode": d.bluetooth_config.privacy_mode, "apple_vendor_id": d.bluetooth_config.apple_vendor_id },
        "control_connection": ctrl, "noise_mode": acc.noise.known().map_or(-1, |x| x.wire()),
        "ear_detection_behavior": d.config.prefs.ear.wire(),
    }));
    status.extend(as_map(json!({
        "pairing_mode": d.config.accessory.is_none() && d.connection.bluez != Some(true) && acc.pairing(now.mono),
        "lid_updated_ms": unix_at(now, acc.lid.at()), "case_confirmed_docked": acc.both_docked(),
        "waiting_for_playback": d.hold.is_block_input_forever()
            || (d.hold.outside_playing_blocks_input(now.mono)
                && !(d.accessory.ble_streaming()
                    && d.fresh_active_roster(now)
                        .is_none_or(|r| !r.peers.iter().any(|p| d.is_fleet_peer(*p))))),
        "reported_ownership": acc.ownership.known().copied().map_or(-1, i64::from),
        "audio_source_local": acc.source.known().map(|s| s.local).map_or(-1, i64::from),
        "audio_source_type": acc.source.known().map_or(-1, |s| i64::from(s.kind.wire())),
        "audio_owner": { "holder": holder, "playing": playing },
        "remote_playing": matches!(res.holder, Holder::Remote { playing: true, .. }),
        "roster_audio_owner": opt_addr(owner_addr),
        "ownership_updated_ms": unix_at(now, acc.ownership.at()), "source_updated_ms": unix_at(now, acc.source.at()),
        "peer_list_updated_ms": peer_list_at, "ownership_intent": d.session.intent.wire(),
        "connected_peers": connected_peers(d, conn, pod_list, roster),
        "want_omarchy_seat": d.session.want_seat(), "holding_omarchy_seat": d.session.want_seat() && !conn,
        "fleet": fleet_value(d, roster, now),
        "microphone": { "phase": d.microphone.phase_wire(), "frames": d.microphone.frames, "malformed": d.microphone.malformed, "max_gap_ms": d.microphone.max_gap_ms, "decode_errors": d.mic_path.decode_errors.load(Ordering::Relaxed), "dropped": d.mic_path.dropped.load(Ordering::Relaxed), "missing": d.mic_path.missing.load(Ordering::Relaxed) },
        "fleet_pod_state": tel.map(|p| json!({ "reporter": p.reporter.display(), "sequence": p.seq, "sent_ms": p.sent.0, "age_ms": now.unix.0.saturating_sub(p.sent.0), "used_fields": proj.as_ref().map(|(_, u)| u) })),
        "fleet_preference": d.preferred_connector().map(|r| json!({ "device": r.owner.display(), "activity_ms": r.at.0, "local": Some(r.owner) == d.local_address })),
        "connection_lifecycle": {
            "state": lp.state.wire(), "waiting_for": lp.waiting_for,
            "audio_profile": tw(lp.audio.state(), "connecting", "connecting", "connected"),
            "handsfree": match lp.handsfree { Handsfree::Idle => "idle", Handsfree::Connecting { .. } => "connecting", Handsfree::Finished { ok: true } => "complete", Handsfree::Finished { ok: false } => "failed", Handsfree::Unsupported => "unsupported" },
            "codec": tw(lp.codec.map_or(TaskState::Idle, crate::retry::Task::state), "selecting", "awaiting_graph", "selected"),
        },
        "audio_transport_active": d.transport_active(),
        "pods_volume": d.selected.pods_volume.map(|(raw, adj)| json!({ "percent": (u32::from(raw) * 100 + 63) / 127, "adjusted_ms": adj.map_or(0, |at| at.0) })),
        "nearby_airpods": d.nearby_pods.status(now.mono),
        "audio_output_health": { "state": d.config.accessory.and_then(|a| Health::output(d.graph_sinks(), a)).map(|o| o.state.raw()), "resets": d.session.output_recovery.resets, "last_reset_ok": d.session.output_recovery.last_ok },
        "pairing_candidates": if d.config.accessory.is_none() { d.nearby_pods.candidates.iter().filter(|c| c.pairing(now.mono)).count() } else { 0 },
        "accessories": accessories(d, now),
    })));
    insert_accessory_fields(&mut status, acc, now);
    if let Some(a) = match res.holder {
        Holder::Remote { address: Some(a), .. } => Some(a),
        _ => acc.remote_address.known().copied(),
    } {
        status.insert("remote_source_address".into(), json!(a.display()));
    }
    let devs = devices(d);
    if !devs.is_empty() {
        status.insert("devices".into(), Value::Array(devs));
    }
    if let Some(o) = d.routing.outcome.as_ref().filter(|o| o.at.0 > 0) {
        status.insert("fleet_outcome".into(), json!({ "at_ms": o.at.0, "result": o.result, "peer": o.peer.display(), "retain": opt_addr(o.retain) }));
    }
    let (yielded, failure) = (d.seat.yielded(), d.seat.failure);
    if d.last_graph.is_some() || yielded || !failure.is_empty() {
        let (play, routed) = (d.audio.local_playing && !yielded, d.output.routed);
        status.insert("native_handoff".into(), json!({
            "enabled": true, "yielded": yielded, "failure": failure,
            "audio_output": if !yielded && routed { "airpods" } else { "" },
            "audio_active": play && routed, "audio_state": if play { "playing" } else { "unavailable" },
        }));
    }
    Value::Object(status)
}
fn insert_accessory_fields(obj: &mut Map<String, Value>, acc: &Accessory, now: Clock) {
    let adv_ms = unix_at(now, acc.ble.at());
    obj.extend(as_map(json!({
        "device_name": acc.name, "model_name": acc.model.display_name(), "model_int": acc.model.wire(),
        "model_number": acc.sku, "is_headset": acc.model.is_headset(),
        "last_advertisement_ms": adv_ms - adv_ms % 2_000,
        "ble_connection_state": acc.ble.known().copied().map_or(255, BleLinkState::raw),
        "ble_elsewhere_connected": acc.ble_connected_elsewhere(), "ble_elsewhere_playing": acc.ble_streaming(),
        "lid_state": acc.lid.as_fresh().copied().map_or(2, LidState::wire),
        "last_known_lid_state": acc.lid.known().copied().map_or(2, LidState::wire),
    })));
    let mut put = |k: &str, v: Option<Value>| {
        if let Some(v) = v {
            obj.insert(k.into(), v);
        }
    };
    for (k, b, place) in
        [("left", &acc.left, &acc.left_placement), ("right", &acc.right, &acc.right_placement)]
    {
        let p = place.as_fresh().copied();
        let kv = [("in_ear", p.and_then(|x| x.in_ear)), ("in_case", p.and_then(|x| x.in_case))];
        put(k, bat(b.known(), p.is_some(), &kv));
    }
    put("case", bat(acc.case_battery.known(), false, &[]));
    put("headset", bat(acc.headset.known(), false, &[("worn", acc.head_worn())]));
}
fn accessories(d: &Daemon, now: Clock) -> Vec<Value> {
    let mut list = Vec::new();
    let mut push = |addr: Address, acc: &Accessory, selected: bool| {
        let mut obj = as_map(json!({
            "address": addr.display(), "selected": selected,
            "keys_ready": d.membership.accessory_keys.contains_key(&addr),
        }));
        insert_accessory_fields(&mut obj, acc, now);
        list.push(Value::Object(obj));
    };
    if let Some(a) = d.config.accessory {
        push(a, &d.accessory, true);
    }
    d.tracked.iter().for_each(|(&a, r)| push(a, r, false));
    let empty = Accessory::default();
    for &a in d.membership.accessory_keys.keys() {
        if d.config.accessory != Some(a) && !d.tracked.contains_key(&a) {
            push(a, &empty, false);
        }
    }
    list
}
fn connected_peers(
    d: &Daemon,
    conn: bool,
    pod_list: Option<Vec<Address>>,
    roster: Option<&RosterReport>,
) -> Vec<String> {
    let direct = pod_list.is_some();
    let mut peers = if let Some(l) = pod_list {
        l
    } else if let Some(r) = roster.filter(|r| conn && !r.peers.is_empty()) {
        r.peers.clone()
    } else if let Some((_, p)) = d.selected.held_roster.as_ref().filter(|(r, _)| {
        conn && d.discovery.hosts().iter().any(|h| h.address == *r && h.authenticated)
    }) {
        p.clone()
    } else {
        Vec::new()
    };
    if !direct && matches!(d.routing.phase, RoutePhase::Connecting | RoutePhase::WaitingCompletion)
    {
        if let Some(h) = d.routing.peer.filter(|h| d.routing.retain.is_some_and(|r| *h != r)) {
            peers.retain(|p| *p != h);
        }
    }
    addrs(&peers)
}
fn fleet_value(d: &Daemon, roster: Option<&RosterReport>, now: Clock) -> Value {
    let (e, cur) = (&d.enrollment, d.enrollment.current.as_ref());
    let (peer_addr, peer_name) =
        e.peer().map_or_else(Default::default, |(a, n)| (a.display(), n.to_string()));
    let roster_json = roster.map_or_else(|| json!({}), |r| json!({
        "reporter": r.reporter_address.display(), "accessory": r.accessory.display(),
        "peers": addrs(&r.peers), "audio_source": opt_addr(r.audio_source), "sent_ms": r.sent.0,
        "pending": r.flag == RosterFlag::Pending, "audio_idle": r.flag == RosterFlag::AudioIdle,
    }));
    let mut fleet = json!({
        "phase": e.phase().wire(), "id": cur.map(|x| x.id.hex()).unwrap_or_default(),
        "peer_address": peer_addr, "peer_name": peer_name,
        "initiator": cur.is_some_and(|x| x.initiator), "upgrading": cur.is_some_and(|x| x.upgrading),
        "peer_saved": cur.is_some_and(|x| x.peer_saved()), "saving_grant": cur.is_some_and(|x| x.saving_grant()),
        "expires_ms": cur.filter(|x| x.phase().active()).map_or(0, |x| now.unix_at(x.expiry).0),
        "error": cur.map_or("", |x| x.error()), "code_attempt": cur.map_or(0, |x| x.code_attempt()),
        "enrolled": d.fleet_active(), "revalidating": !d.revocation_pending() && d.membership.needs_revalidation(),
        "admin_unlocked": d.admin_unlocked(), "admin_persisted": d.admin_persisted(),
        "epoch": d.active_fleet().map_or(0, |f| f.epoch),
        "legacy_upgrade": d.membership.legacy_v1().is_some(),
        "legacy_members": addrs(d.membership.legacy_v1_members()),
        "waiting_for_keyring": d.membership.waiting_for_keyring(),
        "routing": {
            "phase": d.routing.phase.wire(), "busy": d.routing.phase.busy(), "error": d.routing.error,
            "peer": opt_addr(d.routing.peer), "retain": opt_addr(d.routing.retain),
            "handover": d.route_air.observed_handover.filter(|_| !d.routing.phase.busy()).map(|h| json!({
                "outgoing": h.outgoing.display(), "incoming": h.incoming.display(),
            })),
        },
        "roster": roster_json,
    });
    if let Some(code) = e.displayed_code() {
        fleet["code"] = json!(code);
    }
    if let Some((rec, tot)) =
        cur.filter(|x| x.awaiting_grant()).and_then(|x| d.radio_inbox.progress_from(x.peer))
    {
        (fleet["transfer_received"], fleet["transfer_total"]) = (json!(rec), json!(tot));
    } else if let Some((sent, tot)) = cur
        .filter(|x| {
            x.initiator && x.phase() == crate::fleet::enroll::Phase::WaitingDone && !x.peer_saved()
        })
        .and_then(|_| d.outbound.outbound_progress())
    {
        (fleet["transfer_sent"], fleet["transfer_total"]) = (json!(sent), json!(tot));
    }
    fleet
}
fn devices(d: &Daemon) -> Vec<Value> {
    let mut rows = std::collections::BTreeMap::new();
    let show = d.fleet_active()
        || (!d.revocation_pending() && d.membership.is_unavailable() && !d.membership.is_invalid());
    if let Some(fleet) = show.then(|| d.membership.fleet()).flatten() {
        for m in &fleet.members {
            let p = d.discovery.hosts().iter().find(|h| h.address == m.address);
            let unjoined = p.is_some_and(|h| !h.authenticated && h.enrolled == Some(false));
            let label = if Some(m.address) == d.local_address {
                d.local_name.as_str()
            } else if let Some(h) = p.filter(|h| h.authenticated) {
                h.name.as_str()
            } else {
                m.label.as_str()
            };
            let mut row = json!({
                "address": m.address.display(), "label": label, "kind": "omarchy",
                "discovered": unjoined, "nearby": unjoined || p.is_some_and(|h| h.authenticated),
            });
            if unjoined {
                row["fleet_enrolled"] = json!(false);
            }
            rows.insert(m.address, row);
        }
    }
    for h in d.discovery.hosts() {
        rows.entry(h.address).or_insert_with(|| json!({
            "address": h.address.display(), "label": h.name, "fleet_enrolled": h.enrolled, "kind": "omarchy", "discovered": true,
        }));
    }
    for (&addr, label) in &d.apple_labels {
        if Some(addr) != d.local_address && Some(addr) != d.config.accessory {
            rows.entry(addr).or_insert_with(|| json!({
                "address": addr.display(), "label": label, "kind": "apple", "discovered": false, "nearby": false,
            }));
        }
    }
    rows.into_values().collect()
}
