var NOISE_OFF = 0, NOISE_ANC = 1, NOISE_TRANSPARENCY = 2, NOISE_ADAPTIVE = 3, LID_OPEN = 0, LID_CLOSED = 1, LID_UNKNOWN = 2
var TELEMETRY_EXPIRY_MS = 120000, AUDIO_CARRY_MS = 15000, EAR_PAUSE_ONE_OUT = 0, EAR_PAUSE_BOTH_OUT = 1
var SUPPORTED_SCHEMA = 1, LEVEL_UNKNOWN = -1, NOISE_UNKNOWN = -1, MAX_ERROR_CHARS = 140, LOG_CAPACITY = 200
function defaultPod() { return { level: LEVEL_UNKNOWN, charging: false, inEar: false, inCase: false, outOfCase: false } }
function defaultStatus() { return { ok: false, lastError: "", schemaVersion: 0, schemaTooNew: false, connected: false, earReported: false, nativeHandoff: null, controlConnection: null, connectionLifecycle: null, reportedOwnership: -1, audioSourceLocal: -1, audioSourceType: -1, audioOwner: { holder: "", playing: false }, remotePlaying: false, audioTransportActive: false, volume: { percent: -1, adjustedMs: 0 }, ownershipIntent: "none", sourceUpdated: 0, peerListUpdated: 0, deviceName: "", modelName: "", modelInt: -1, isProSeries: false, isHeadset: false, supportsNoiseOff: true, supportsNoiseControl: true, supportsAdaptive: false, noiseMode: NOISE_UNKNOWN, earDetectionBehavior: EAR_PAUSE_ONE_OUT, lidState: LID_UNKNOWN, bleConnectionState: 255, bleElsewhereConnected: null, bleElsewherePlaying: null, caseConfirmedDocked: false, waitingForPlayback: false, caseLidState: LID_UNKNOWN, lidUpdatedMs: 0, devices: {}, accessories: [], fleetOutcome: null, fleetWaitingForKeyring: false, fleetRevalidating: false, fleetLegacyUpgrade: false, fleetLegacyMembers: [], left: defaultPod(), right: defaultPod(), caseBattery: { level: LEVEL_UNKNOWN, charging: false }, headset: { level: LEVEL_UNKNOWN, charging: false, worn: null }, pairingKeysReady: true, bluetoothPaired: true, bluetoothBonded: null, bluetoothConfig: { bleAdvertisingBlocked: false, privacyMode: "", appleVendorId: null }, pairingMode: false, pairingCandidates: 0, bluezConnected: false, wantOmarchySeat: false, holdingOmarchySeat: false, connectedPeers: [], localAddress: "", localName: "", lastAdvertisementMs: 0, remoteSourceAddress: "", rosterAudioOwner: "" } }
function iconVariant(h, p, m) { return h ? "max" : p ? "pro" : m === 0 ? "unknown" : "buds" }
function pairingWarning(s) { return s.daemonReachable && s.bluetoothPaired && s.bluetoothBonded === false ? "Pairing hasn’t been saved. Put your AirPods in pairing mode and pair them again in the Bluetooth plugin before using Reconnect." : "" }
function bluetoothConfigWarning(s) {
  var cfg = s && s.daemonReachable ? s.bluetoothConfig || {} : null; if (!cfg) return ""
  if (cfg.bleAdvertisingBlocked === true) return "BLE advertising disabled: /etc/bluetooth/main.conf sets " + (cfg.privacyMode ? "Privacy = " + cfg.privacyMode : "Privacy") + ". Comment it out or set Privacy = off and restart bluetooth.service."
  return cfg.appleVendorId === false ? "Multi-host sharing needs DeviceID = bluetooth:004C:0000:0000 under [General] in /etc/bluetooth/main.conf, then restart bluetooth.service." : ""
}
function emptyGuidance(reachable, keysReady, modelInt, nearby, pairingMode, candidates, caseReady) {
  if (!reachable) return "Start the FleetPods service to see the Apple and Omarchy seats."
  if (keysReady) return "Open the lid on the AirPods case to allow Bluetooth connections to the pods."
  if (candidates > 1) return "More than one pair of AirPods is ready to pair. Select your AirPods in the Bluetooth plugin."
  if (pairingMode) return "Your AirPods are ready to pair. Select them in the Bluetooth plugin."
  if ([7, 8, 12].indexOf(modelInt) >= 0) return "Pair your AirPods in the Bluetooth plugin."
  if (!nearby || caseReady !== true) return "Open the case lid with both AirPods inside."
  return ([9, 10, 11].indexOf(modelInt) >= 0 ? "Double-tap the front of the case until the light flashes white" : [1, 2, 3, 4, 5, 6].indexOf(modelInt) >= 0 ? "Hold the button on the back of the case until the light flashes white" : "Put your AirPods in pairing mode") + ", then select your AirPods in the Bluetooth plugin."
}
function controlOpening(c) { return !!c && ["connecting", "handshake", "features", "notifications", "retrying"].indexOf(c.stage) >= 0 }
function routeRequesting(r) { return !!(r && r.busy && ["waiting_admission", "connecting", "waiting_completion"].indexOf(r.phase) >= 0) }
function routeAdmitted(r) { return !!r && ["connecting", "waiting_completion", "success"].indexOf(r.phase) >= 0 }
function openingControlLink(conn, c, r) { return !conn && (controlOpening(c) || routeRequesting(r)) }
function fleetRouteFailed(o) { return !!o && ["peer_busy", "peer_unavailable", "join_failed", "admit_failed"].indexOf(o.result) >= 0 }
function fleetLabel(f, m, play) { return f + " fleet" + (m ? " · " + m : "") + (play ? " · Playing" : "") }
function seatAudioSubtitle(om, ap, label, kind, play) { var f = om && ap ? (kind === "apple" ? "Apple" : "Omarchy") : om ? "Omarchy" : ap ? "Apple" : ""; return f ? fleetLabel(f, kind === f.toLowerCase() ? label : "", play) : "" }
function connectedFleetPeer(s) {
  if (!s.connected || !s.controlConnection || s.controlConnection.stage !== "ready" || !(s.peerListUpdated > 0)) return ""
  var local = normalizeAddress(s.localAddress), peers = addressList(s.connectedPeers), other = peers.length === 2 && peers.indexOf(local) >= 0 ? (peers[0] === local ? peers[1] : peers[0]) : ""
  var info = other ? peerInfo(other, local, s.localName, s.devices) : null; return info && info.kind === "omarchy" && !info.discovered ? other : ""
}
function observedFleetJoin(prev, s) {
  var peer = connectedFleetPeer(s); if (!prev.ok || !peer || connectedFleetPeer(prev) === peer) return null
  var loc = hostLabel(s.localName), pn = peerInfo(peer, s.localAddress, s.localName, s.devices).label, already = prev.connected && prev.controlConnection && prev.controlConnection.stage === "ready"
  return { kind: "pairedAlongside", device: already ? pn : loc, peer: already ? loc : pn }
}
function backgroundJoin(s) { var c = s.controlConnection || {}; return s.ownershipIntent !== "claim" && (routeRequesting(s.fleet && s.fleet.routing) || (!c.recovering && controlOpening(c))) }
function acquiringPlayback(s) { var cl = s.ownershipIntent === "claim"; return (routeRequesting(s.fleet && s.fleet.routing) && (cl || s.wantOmarchySeat === true)) || (cl && ["linking", "preparing_paths", "completing_profiles", "routing", "retrying"].indexOf((s.connectionLifecycle || {}).state) >= 0) }
function intOr(v, fb) { var n = parseInt(v, 10); return isFinite(n) ? n : fb }
function boolOr(v, fb) { return v === undefined ? fb : v === true }
function cleanText(v, max) { return String(v || "").replace(/[\x00-\x1f\x7f]/g, " ").slice(0, max || 128) }
function stateRoot(xdg, home) { var x = String(xdg || "").trim(), h = String(home || "").trim(); return x && x[0] === "/" ? x.replace(/\/+$/, "") : h && h[0] === "/" ? h.replace(/\/+$/, "") + "/.local/state" : "" }
function podFrom(raw) { return !raw || typeof raw !== "object" || raw.available !== true ? defaultPod() : { level: intOr(raw.level, LEVEL_UNKNOWN), charging: raw.charging === true, inEar: raw.in_ear === true, inCase: raw.in_case === true, outOfCase: raw.in_case === false } }
function accessoriesList(raw) {
  return (Array.isArray(raw) ? raw : []).reduce(function (out, e) {
    var addr = e && typeof e === "object" ? normalizeAddress(e.address) : ""; if (!/^([0-9A-F]{2}:){5}[0-9A-F]{2}$/.test(addr)) return out
    var c = podFrom(e["case"])
    out.push({ address: addr, deviceName: cleanText(e.device_name, 128), modelName: cleanText(e.model_name, 128), isHeadset: e.is_headset === true || [7, 8, 12].indexOf(e.model_int) >= 0, lastAdvertisementMs: Number(e.last_advertisement_ms || 0), headsetWorn: e.headset && e.headset.available === true && typeof e.headset.worn === "boolean" ? e.headset.worn : null, selected: e.selected === true, keysReady: e.keys_ready === true, lidState: intOr(e.lid_state, LID_UNKNOWN), left: podFrom(e.left), right: podFrom(e.right), caseBattery: { level: c.level, charging: c.charging } })
    return out
  }, [])
}
function selectedAccessoryAddress(acc) { var sel = (acc || []).find(function (e) { return e.selected }); return sel ? sel.address : "" }
function nearbyAccessory(acc, nowMs) {
  var pri = function (e) { return e.isHeadset ? 1 : e.lidState === LID_OPEN ? 0 : 2 }
  var e = (acc || []).filter(function (x) { return !x.selected && (x.isHeadset ? x.lastAdvertisementMs > 0 && Math.max(0, Number(nowMs) - x.lastAdvertisementMs) < TELEMETRY_EXPIRY_MS : x.lidState === LID_OPEN || x.lidState === LID_CLOSED) }).sort(function (a, b) { return pri(a) - pri(b) || a.address.localeCompare(b.address) })[0]
  if (!e) return null
  var lO = e.left.inEar || e.left.outOfCase, rO = e.right.inEar || e.right.outOfCase
  return { address: e.address, label: e.modelName || e.deviceName || "AirPods", isHeadset: e.isHeadset, headsetWorn: e.headsetWorn, caseState: e.isHeadset ? "" : e.lidState === LID_CLOSED ? "closed" : lO && rO ? "open-empty" : lO ? "open-right" : rO ? "open-left" : "open" }
}
function parseStatus(raw) {
  var s = defaultStatus(), text = String(raw || "").trim(), p
  if (!text) { s.lastError = "The FleetPods status file is empty"; return s }
  try { p = JSON.parse(text) } catch (e) { s.lastError = "Could not read the FleetPods status file"; return s }
  if (!p || typeof p !== "object" || p.schema_version === undefined) { s.lastError = "The FleetPods status file carried no schema_version"; return s }
  s.schemaVersion = intOr(p.schema_version, 0)
  if (s.schemaVersion > SUPPORTED_SCHEMA) { s.schemaTooNew = true; s.lastError = "FleetPods speaks status schema " + s.schemaVersion + ", this panel reads " + SUPPORTED_SCHEMA; return s }
  var owner = p.audio_owner || {}, vol = p.pods_volume || {}, outcome = p.fleet_outcome, cfg = p.bluetooth_config || {}, caseRaw = podFrom(p["case"]), headsetRaw = podFrom(p.headset)
  var fleet = p.fleet && typeof p.fleet === "object" ? Object.assign({}, p.fleet, { peer_name: cleanText(p.fleet.peer_name, 128), error: cleanText(p.fleet.error, 256) }) : { phase: "idle" }
  Object.assign(s, { ok: true, connected: p.connected === true, earReported: p.ear_reported !== false, controlConnection: p.control_connection || null, connectionLifecycle: p.connection_lifecycle || null, reportedOwnership: [0, 1].indexOf(p.reported_ownership) >= 0 ? p.reported_ownership : -1, audioSourceLocal: [0, 1].indexOf(p.audio_source_local) >= 0 ? p.audio_source_local : -1, audioSourceType: [0, 1, 2].indexOf(p.audio_source_type) >= 0 ? p.audio_source_type : -1, audioOwner: { holder: ["local", "remote"].indexOf(owner.holder) >= 0 ? owner.holder : "", playing: owner.playing === true }, audioTransportActive: p.audio_transport_active === true, volume: { percent: intOr(vol.percent, -1), adjustedMs: Number(vol.adjusted_ms) || 0 }, remotePlaying: p.remote_playing === true, nativeHandoff: p.native_handoff && p.native_handoff.enabled === true ? p.native_handoff : null, ownershipIntent: String(p.ownership_intent || "none"), sourceUpdated: Number(p.source_updated_ms || 0), peerListUpdated: Number(p.peer_list_updated_ms || 0), deviceName: cleanText(p.device_name, 128), modelName: cleanText(p.model_name, 128), modelInt: intOr(p.model_int, -1), isProSeries: p.is_pro_series === true, isHeadset: p.is_headset === true, supportsNoiseOff: p.supports_noise_off !== false, supportsNoiseControl: boolOr(p.supports_noise_control, true), supportsAdaptive: boolOr(p.supports_adaptive, p.is_pro_series === true), noiseMode: intOr(p.noise_mode, NOISE_UNKNOWN), earDetectionBehavior: intOr(p.ear_detection_behavior, EAR_PAUSE_ONE_OUT), lidState: intOr(p.lid_state, LID_UNKNOWN), bleConnectionState: intOr(p.ble_connection_state, 255), bleElsewhereConnected: typeof p.ble_elsewhere_connected === "boolean" ? p.ble_elsewhere_connected : null, bleElsewherePlaying: typeof p.ble_elsewhere_playing === "boolean" ? p.ble_elsewhere_playing : null, caseConfirmedDocked: p.case_confirmed_docked === true, waitingForPlayback: p.waiting_for_playback === true, lastAdvertisementMs: Number(p.last_advertisement_ms || 0), connectedPeers: addressList(p.connected_peers), localAddress: normalizeAddress(p.local_address), localName: cleanText(p.local_name, 128), remoteSourceAddress: normalizeAddress(p.remote_source_address), rosterAudioOwner: normalizeAddress(p.roster_audio_owner), pairingKeysReady: boolOr(p.pairing_keys_ready, true), bluetoothPaired: boolOr(p.bluetooth_paired, true), bluetoothBonded: typeof p.bluetooth_bonded === "boolean" ? p.bluetooth_bonded : null, bluetoothConfig: { bleAdvertisingBlocked: cfg.ble_advertising_blocked === true, privacyMode: typeof cfg.privacy_mode === "string" ? cleanText(cfg.privacy_mode, 32) : "", appleVendorId: typeof cfg.apple_vendor_id === "boolean" ? cfg.apple_vendor_id : null }, pairingMode: p.pairing_mode === true, pairingCandidates: intOr(p.pairing_candidates, 0), bluezConnected: p.bluez_connected === true, wantOmarchySeat: p.want_omarchy_seat === true, holdingOmarchySeat: p.holding_omarchy_seat === true, fleet: fleet, fleetWaitingForKeyring: fleet.waiting_for_keyring === true, fleetRevalidating: fleet.revalidating === true, fleetLegacyUpgrade: fleet.legacy_upgrade === true, fleetLegacyMembers: addressList(fleet.legacy_members), fleetOutcome: outcome && typeof outcome === "object" && outcome.at_ms > 0 && outcome.result ? { atMs: outcome.at_ms, result: String(outcome.result), peer: normalizeAddress(outcome.peer), retain: normalizeAddress(outcome.retain) } : null, devices: devicesMap(p.devices), accessories: accessoriesList(p.accessories), left: podFrom(p.left), right: podFrom(p.right), caseBattery: { level: caseRaw.level, charging: caseRaw.charging }, headset: { level: headsetRaw.level, charging: headsetRaw.charging, worn: p.headset && typeof p.headset.worn === "boolean" ? p.headset.worn : null } })
  s.caseLidState = intOr(p.last_known_lid_state, s.lidState); s.lidUpdatedMs = Number(p.lid_updated_ms === undefined ? s.lastAdvertisementMs : p.lid_updated_ms); return s
}
function availableModes(has, hasOff, hasAdapt) { return has ? (hasOff ? [NOISE_OFF] : []).concat([NOISE_TRANSPARENCY], hasAdapt ? [NOISE_ADAPTIVE] : [], [NOISE_ANC]) : [] }
function noiseModeName(m) { return ["Off", "Noise Cancellation", "Transparency", "Adaptive"][m] || "Unknown" }
function noiseModeVerb(m) { return ["noise:off", "noise:anc", "noise:transparency", "noise:adaptive"][m] || "" }
function telemetryUnavailable(conn, lastMs, nowMs) { var last = Number(lastMs || 0), now = Number(nowMs || 0); return last > 0 && !conn && now > 0 && now - last >= TELEMETRY_EXPIRY_MS }
function displayedBatteryLevel(level, reach, conn, lastMs, nowMs) { return !reach || telemetryUnavailable(conn, lastMs, nowMs) ? LEVEL_UNKNOWN : level }
function caseDocked(s, lid) { var l = s.left, r = s.right; return s.caseConfirmedDocked === true || (lid === LID_CLOSED && !!l && !!r && !l.inEar && !r.inEar && !!((l.charging || l.inCase) && (r.charging || r.inCase))) }
function podsInClosedCase(s) { var l = s.left || {}, r = s.right || {}, lid = s.iconLidState !== undefined ? s.iconLidState : s.caseLidState !== undefined && s.caseLidState !== LID_UNKNOWN ? s.caseLidState : s.lidState; return !s.isHeadset && lid === LID_CLOSED && !l.inEar && !r.inEar && caseDocked(s, lid) }
function elsewhereDevice(pods) { var addr = normalizeAddress(pods.remoteSourceAddress), p = addr && pods.devices && pods.devices[addr]; return p && p.kind === "apple" ? p.label || "" : "" }
function connectionElsewhere(conn, ble, lastMs, nowMs, discMs, bluez, proj) { var last = Number(lastMs || 0), age = Number(nowMs || 0) - last; return !conn && !bluez && last > 0 && last > Number(discMs || 0) && age >= 0 && age < 20000 && (typeof proj === "boolean" ? proj : [4, 5, 6, 7, 9, 13].indexOf(ble) !== -1) }
function budsOut(lid, l, r, lastMs, nowMs, conn, nearbyMs, caseBat) {
  l = l || defaultPod(); r = r || defaultPod(); if (l.inEar || r.inEar) return true
  if (lid === LID_CLOSED || (caseBat && caseBat.level !== LEVEL_UNKNOWN && l.charging && r.charging)) return false
  var last = Number(lastMs || 0), now = Number(nowMs || 0); return !!conn || (last > 0 && now > 0 && now - last < (nearbyMs || 20000) && lid === LID_OPEN)
}
function rememberPodPlacement(p, prev) { return p && (p.inEar || p.outOfCase === true) ? false : p && p.inCase === true ? true : prev === true || prev === false ? prev : null }
function casePlacementKnown(s) { var lid = s.iconLidState === undefined ? s.caseLidState : s.iconLidState; return s.isHeadset || lid === LID_OPEN || lid === LID_CLOSED || [s.left, s.right].some(function (p) { return p && (p.inEar || p.inCase || p.outOfCase) }) }
function caseIconState(isHeadset, lid, l, r, prev, hadInEar, lastMs, nowMs, nearbyMs, conn, earRep, unpaired, rem) {
  l = l || defaultPod(); r = r || defaultPod(); if (isHeadset) return ""
  if ((unpaired === true && lid === LID_UNKNOWN) || (conn === false && Number(lastMs) === 0) || telemetryUnavailable(conn, lastMs, nowMs)) return "closed"
  var lO = rememberPodPlacement(l, rem && rem.left) === false, rO = rememberPodPlacement(r, rem && rem.right) === false
  if (!rem && earRep === false && !l.outOfCase && !r.outOfCase && !l.inCase && !r.inCase) return prev
  var last = Number(lastMs || 0), now = Number(nowMs || 0)
  if (now > 0 && last > 0 && now - last >= (nearbyMs || 20000) && ((!lO && !rO) || (!conn && (l.charging || r.charging)))) return "closed"
  if (lO && rO) return ""; if (lO) return "open-right"; if (rO) return "open-left"; if (lid === LID_CLOSED) return "closed"
  return lid === LID_OPEN || ["open", "open-left", "open-right", "open-empty"].indexOf(prev) >= 0 || hadInEar ? "open" : "closed"
}
function normalizeAddress(v) { return String(v || "").replace(/-/g, ":").toUpperCase() }
function addressList(v) { return v && v.length ? Array.prototype.map.call(v, normalizeAddress) : [] }
function devicesMap(list) {
  var map = {}; if (!list) return map
  var entries = Array.isArray(list) ? list.map(function (it) { return [it && it.address, it] }) : Object.keys(list).map(function (k) { return [list[k] && list[k].address || k, list[k]] })
  entries.forEach(function (pair) {
    var row = pair[1] || {}, id = normalizeAddress(pair[0]); if (!id) return
    var out = { label: cleanText(row.label, 128) || id, kind: row.kind || "unknown" }
    if (row.model) out.model = row.model; if (row.discovered === true) out.discovered = true
    if (typeof row.fleet_enrolled === "boolean") out.fleetEnrolled = row.fleet_enrolled; if (typeof row.nearby === "boolean") out.nearby = row.nearby
    map[id] = out
  }); return map
}
function hostLabel(n) { return String(n || "").trim() || "Omarchy" }
function peerInfo(addr, locAddr, locName, names) {
  var id = normalizeAddress(addr), d = (names || {})[id]
  if (id && id === normalizeAddress(locAddr)) return { address: id, label: hostLabel(locName), kind: "omarchy" }
  if (!d) return { address: id, label: "Unknown", kind: "unknown" }
  var p = { address: id, label: d.label || id, kind: d.kind || "unknown" }
  if (d.discovered === true) p.discovered = true; if (typeof d.fleetEnrolled === "boolean") p.fleetEnrolled = d.fleetEnrolled; if (typeof d.nearby === "boolean") p.nearby = d.nearby
  return p
}
function isKnownApplePeer(addr, names) { var id = normalizeAddress(addr), d = id && names && names[id]; if (!d || d.kind !== "apple") return false; var l = String(d.label || "").trim(); return !!d.model || (!!l && l !== "Unknown" && l !== "Apple device" && normalizeAddress(l) !== id) }
function applePadDevices(peers, names, remoteAddr) {
  peers = peers || []; var src = normalizeAddress(remoteAddr)
  var addr = isKnownApplePeer(src, names) && peers.indexOf(src) !== -1 ? src : normalizeAddress(peers.find(function (p) { return isKnownApplePeer(p, names) })) || (src && isKnownApplePeer(src, names) ? src : "")
  if (!addr) return []; var d = peerInfo(addr, "", "", names); d.onAcl = peers.indexOf(addr) !== -1; return [d]
}
function availableDevices(kind, peers, names, localAddr, remoteAddr, localOnAcl, legacyMembers) {
  var seated = {}, local = normalizeAddress(localAddr), seen = {}, roster = [], legacy = legacyMembers || []; peers = peers || []
  if (local && (kind !== "omarchy" || localOnAcl !== false)) seated[local] = true
  if (kind === "omarchy") peers.forEach(function (a) { var p = peerInfo(a, local, "", names); if (p.kind === "omarchy" && !p.discovered) seated[p.address] = true })
  else applePadDevices(peers, names, remoteAddr).forEach(function (d) { seated[d.address] = true })
  for (var k in names || {}) { var id = normalizeAddress(k); if (id && !seen[id]) { seen[id] = true; roster.push(peerInfo(id, "", "", names)) } }
  return roster.filter(function (d) {
    if (d.kind !== kind || seated[d.address]) return false
    if (kind === "omarchy" && d.discovered && d.nearby === false && peers.indexOf(d.address) === -1) return false
    var l = String(d.label || "").trim(); return kind !== "apple" || (!!l && l !== "Apple device" && l !== "Unknown" && normalizeAddress(l) !== d.address)
  }).sort(function (a, b) {
    if (kind === "omarchy" && legacy.length) { var d = (legacy.indexOf(b.address) >= 0 ? 1 : 0) - (legacy.indexOf(a.address) >= 0 ? 1 : 0); if (d) return d }
    return (Number(!!b.discovered) - Number(!!a.discovered)) || (kind === "apple" ? Number(!!names[b.address].model) - Number(!!names[a.address].model) : 0)
  })
}
function seatOccupants(peers, localAddr, localName, extraNames, linuxOnAcl, remoteAddr) {
  peers = peers || []; var local = normalizeAddress(localAddr), names = Object.assign({}, extraNames || {}), om = []
  if (local) names[local] = { label: hostLabel(localName), kind: "omarchy" }
  peers.forEach(function (a) { var p = peerInfo(a, local, localName, extraNames); p.onAcl = true; if (p.kind === "omarchy" && !p.discovered) om.push(p) })
  if (local && linuxOnAcl !== false) { var ex = om.find(function (d) { return d.address === local }) || peerInfo(local, local, localName, extraNames); ex.onAcl = linuxOnAcl === true; if (om.indexOf(ex) < 0) om.push(ex) }
  return { apple: applePadDevices(peers, names, remoteAddr), omarchy: om }
}
function podsNearby(lastMs, lid, nowMs, nearbyMs) { var last = Number(lastMs || 0); return lid !== LID_CLOSED && last > 0 && (nowMs || Date.now()) - last < (nearbyMs || 20000) }
function controlConnectionLabel(c, acc) {
  acc = acc || "AirPods"; if (!c) return ""; if (c.peer_reconnect) return "Trying to reconnect the Apple device..."
  var st = c.stage; if (!st || st === "idle" || st === "ready") return ""
  if (st === "waiting") return "Waiting for the case to open or a bud to be removed."
  if (st === "interrupted") return "Disconnected. Waiting for activity or Play."
  if (st === "failed") return acc + " connection unavailable" + (c.reason ? " (" + c.reason + ")" : "") + ". Waiting for desktop activity."
  return c.recovering || st === "retrying" ? "Retrying connection" + (c.retry > 0 ? " (" + c.retry + " of " + c.retry_limit + ")" : "") + "..." : "Connecting to " + acc + "."
}
function connectionAttempt(c) { return !c || c.peer_reconnect || !c.stage || ["idle", "ready", "waiting", "failed", "interrupted"].indexOf(c.stage) >= 0 ? null : { detail: c.recovering || c.stage === "retrying" ? "(Retrying" + (c.retry > 0 ? " " + c.retry + " of " + c.retry_limit : "") + ")" : "" } }
function connectingLine(detail, dots, connected, device, acc) { acc = acc || "AirPods"; if (connected) return "Connecting to " + acc + "... Connected!"; var m = ".".repeat(dots); return "Connecting " + (device ? device + " " : "") + "to " + acc + (detail ? (m + "   ").slice(0, 3) + " " + detail : m) }
function audioOwner(s) { var o = s.connected && s.audioOwner; return o && o.holder ? o : transportPlaybackConfirmed(s) ? { holder: "local", playing: true } : o || { holder: "", playing: false } }
function transportPlaybackConfirmed(s) {
  if (s.transportPlaybackConfirmed === true) return true
  var o = s.connected && s.audioOwner, a = s.nativeHandoff
  return !(o && o.holder && !(o.holder === "local" && o.playing)) && !!(s.bluezConnected === true && s.audioTransportActive === true && a && a.audio_active === true && a.audio_output === "airpods" && a.yielded !== true && !podsDocked(s))
}
function podsDocked(s) { var l = s.left || {}, r = s.right || {}; return !s.isHeadset && !l.inEar && !r.inEar && (s.caseConfirmedDocked === true || (l.inCase === true && r.inCase === true)) }
function playingOn(s, h) { var o = audioOwner(s); return o.playing && o.holder === h }
function confirmedLocalPlayback(s) { var a = s.nativeHandoff; return !!(a && a.audio_active && a.audio_output === "airpods" && playingOn(s, "local")) }
function audioRouteState(prev, s) {
  prev = prev || { initialized: false, output: "", audible: "", message: "", event: null }
  var shared = s.connected ? null : fleetRosterView(s), fSrc = shared && !shared.pending && shared.sourcePlaying ? shared.sourceAddress : ""
  if (fSrc && String(prev.audible || "").indexOf("remote:") !== 0) prev = Object.assign({}, prev, { initialized: true, audible: "remote:" + fSrc, guessed: false })
  var nat = s.nativeHandoff || {}, output = nat.audio_output || prev.output, remote = !!fSrc || playingOn(s, "remote"), addr = fSrc || normalizeAddress(s.remoteSourceAddress)
  if (remote && !addr && String(prev.audible || "").indexOf("remote:") === 0) addr = prev.audible.slice(7)
  var aud = remote ? "remote:" + addr : nat.audio_active === true && nat.audio_output === "airpods" && (nat.audio_state === "playing" || confirmedLocalPlayback(s)) ? "local:airpods" : ""
  if (!prev.initialized) return { initialized: !!(output || aud), output: output, audible: aud || (output ? "local:" + output : ""), guessed: !aud, message: "", event: null }
  var ev = prev.event || null
  if (aud && prev.guessed && remote) return { initialized: true, output: output, audible: aud, guessed: false, message: statusText(ev), event: ev }
  if (aud && aud !== prev.audible) {
    var local = normalizeAddress(s.localAddress), peer = s.devices && s.devices[addr]
    ev = remote ? { kind: "audioTaken", device: peer && peer.label ? peer.label : "Apple device" } : output === "airpods" ? { kind: "audioTaken", device: local ? peerInfo(local, local, s.localName, s.devices).label : hostLabel(s.localName) } : null
  }
  return { initialized: true, output: output, audible: aud || prev.audible, guessed: prev.guessed && !aud, message: statusText(ev), event: ev }
}
function idleAudioReady(s) { var a = s.nativeHandoff, c = s.controlConnection; return !!(s.connected === true && c && c.stage === "ready" && !c.peer_reconnect && a && a.audio_output === "airpods" && !String(a.failure || "").trim() && (s.reportedOwnership === -1 || s.reportedOwnership === 1) && s.sourceUpdated > 0 && s.audioSourceLocal === 1 && s.audioSourceType === 0 && (s.left.inEar || s.right.inEar)) }
function localAudio(state, failure, worn, confirmed, device, idleReady) {
  var fail = String(failure || "").trim()
  if ((confirmed && !fail) || state === "playing") return { text: fleetLabel("Omarchy", device, true), fleet: true }
  return !state || (!fail && idleReady) ? { text: fleetLabel("Omarchy", device), fleet: true } : { text: fail ? "Audio needs attention" : worn === false ? "Connected" : "Audio unavailable", fleet: false }
}
function remoteOmarchyAudio(s) { var a = playingOn(s, "remote") ? normalizeAddress(s.remoteSourceAddress) || normalizeAddress(s.rosterAudioOwner) : ""; return !!(a && s.devices && s.devices[a] && s.devices[a].kind === "omarchy") }
function rosterOwnerOfKind(s, kind) {
  var o = s.connected && !audioOwner(s).playing ? normalizeAddress(s.rosterAudioOwner) : ""; if (!o) return ""
  if (o === normalizeAddress(s.localAddress)) return kind === "omarchy" ? o : ""
  return s.devices && s.devices[o] && s.devices[o].kind === kind ? o : ""
}
function appleOwnsAudio(s) { if (!s.connected || remoteOmarchyAudio(s)) return false; var o = audioOwner(s); return o.playing ? o.holder !== "local" : o.holder === "remote" && !rosterOwnerOfKind(s, "omarchy") }
function elideError(t) { var v = String(t || "").replace(/\s+/g, " ").trim(); return v.length > MAX_ERROR_CHARS ? v.substring(0, MAX_ERROR_CHARS - 3) + "…" : v }
function localSeatConnected(s) { var c = s.controlConnection || {}; return transportPlaybackConfirmed(s) || (s.connected === true && (!c.stage || c.stage === "ready")) }
function btSetupPending(s) { var c = s.controlConnection; return s.bluezConnected === true && (!c || !c.stage || controlOpening(c)) }
function joinReleased(s) {
  var r = s.fleet && s.fleet.routing; if (!r) return false
  if (r.phase === "connecting" || r.phase === "waiting_completion") return true
  if (r.phase !== "waiting_admission" || !r.peer) return false
  var roster = s.fleet.roster, src = roster ? normalizeAddress(roster.audio_source) : "", peers = roster && roster.peers ? addressList(roster.peers) : []
  return !peers.length || (peers.length >= 2 && !!src && src !== normalizeAddress(r.peer))
}
function connectionPresentation(s, prev, nowMs) {
  prev = prev || {}
  var rem = prev.lastKnown && nowMs - prev.lastKnown.seenMs < 120000 ? prev.lastKnown : null, docked = caseDocked(s, s.caseLidState)
  if (docked) rem = null
  var directRoster = s.connected && s.peerListUpdated > 0, rosterUnknown = !directRoster && (prev.rosterUnknown === true || (!s.connected && !!prev.lastKnown))
  var shared = !docked && !directRoster ? fleetRosterView(s) : null, obs = shared && !s.connected && !btSetupPending(s) && !joinReleased(s)
  if (shared) rem = { fromFleet: true, unconfirmed: true, seenMs: nowMs, seats: shared.seats, linuxHeld: false, label: shared.sourceLabel || shared.reporterLabel }
  if (rem && rem.fromFleet && directRoster) rem = null
  var lastAudio = prev.lastAudio || null
  if (shared && !shared.pending) lastAudio = { appleOwnsAudio: shared.appleOwnsAudio, sourceAddress: shared.sourceAddress, playing: shared.sourcePlaying, seenMs: nowMs }
  var holder = audioOwner(s).holder, owner = holder === "local" ? 1 : holder === "remote" ? 0 : -1
  var rosterLap = owner === 0 && !appleOwnsAudio(s) && !remoteOmarchyAudio(s) ? rosterOwnerOfKind(s, "omarchy") : ""
  var ownerAddr = owner === 1 ? normalizeAddress(s.localAddress) : rosterLap || normalizeAddress(s.remoteSourceAddress)
  if (owner === 0 || owner === 1) lastAudio = { appleOwnsAudio: owner === 0 && appleOwnsAudio(s), seenMs: nowMs, sourceAddress: ownerAddr, playing: audioOwner(s).playing }
  if (owner === -1 && directRoster && lastAudio && !(s.connectedPeers || []).some(function (a) { return normalizeAddress(a) === lastAudio.sourceAddress })) lastAudio = null
  var audio = owner === -1 && lastAudio && nowMs - lastAudio.seenMs < AUDIO_CARRY_MS ? lastAudio : null
  if ((owner === 0 || owner === 1) && !docked && !(rem && rem.fromFleet)) {
    var seats = seatOccupants(s.connectedPeers, s.localAddress, s.localName, s.devices, s.connected, s.remoteSourceAddress)
    var remOm = remoteOmarchyAudio(s), om = owner === 1 || remOm || !!rosterLap, active = om ? seats.omarchy : seats.apple
    rem = { linuxHeld: om, seenMs: nowMs, seats: seats, appleOwnsAudio: owner === 0 && !om, sourceAddress: ownerAddr, playing: audioOwner(s).playing, label: remOm || rosterLap ? peerInfo(rosterLap || s.remoteSourceAddress, s.localAddress, s.localName, s.devices).label : active.length ? active[0].label : om ? "Omarchy" : "Apple device" }
  }
  var r = s.fleet && s.fleet.routing, out = function (w, st, left, ref, lk, snap) { return { waiting: w, startedMs: st, remainingMs: left, refreshing: ref, lastKnown: lk, snapshot: snap, lastAudio: lastAudio, audio: audio, rosterUnknown: rosterUnknown } }
  if (rem && rem.fromFleet) {
    var joining = s.connected || btSetupPending(s) || controlOpening(s.controlConnection || {}) || (r && r.busy), leftMs = Math.max(0, 30000 - (nowMs - rem.seenMs))
    var prov = !obs && joining && leftMs > 0 ? Object.assign({}, rem) : null
    if (prov && (s.connected || btSetupPending(s) || joinReleased(s) || (r && r.phase === "success"))) {
      var helper = r && r.peer ? normalizeAddress(r.peer) : "", kept = r && r.retain ? normalizeAddress(r.retain) : "", stays = function (d) { var a = normalizeAddress(d.address); return kept ? a === kept : a !== helper }
      prov.seats = { apple: kept ? rem.seats.apple.filter(stays) : rem.seats.apple, omarchy: helper || kept ? rem.seats.omarchy.filter(stays) : (!!r && !r.busy && r.phase === "idle") ? rem.seats.omarchy : [] }; prov.localWaiting = true
    }
    return out(!!prov, rem.seenMs, prov ? leftMs : 0, !!prov, leftMs > 0 ? rem : null, prov)
  }
  var handing = (r && (r.busy || (r.phase === "success" && prev.snapshot && prev.snapshot.handover))) || (s.controlConnection && s.controlConnection.peer_reconnect)
  if (rem && !rem.fromFleet && handing && !s.connected && nowMs - rem.seenMs < 30000) {
    var ho = Object.assign({}, rem, { handover: true, linuxHeld: false, peerAddress: r && r.peer ? normalizeAddress(r.peer) : "", peerLabel: r && r.peer ? peerInfo(r.peer, s.localAddress, s.localName, s.devices).label : "", seats: { apple: rem.seats.apple, omarchy: rem.seats.omarchy.filter(function (d) { return normalizeAddress(d.address) !== normalizeAddress(s.localAddress) }) } })
    return out(false, rem.seenMs, 30000 - (nowMs - rem.seenMs), true, rem, ho)
  }
  var waiting = s.connected && owner !== 0 && owner !== 1 && !s.wantOmarchySeat && !s.holdingOmarchySeat && !docked
  var startedMs = waiting && prev.waiting ? prev.startedMs : nowMs, remainingMs = waiting ? Math.max(0, 5000 - (nowMs - startedMs)) : 0, snap = remainingMs > 0 ? rem : null
  if (snap && (s.connected || s.bluezConnected)) snap = Object.assign({}, snap, { seats: seatOccupants(s.connectedPeers, s.localAddress, s.localName, s.devices, true, s.remoteSourceAddress) })
  return out(waiting, startedMs, remainingMs, remainingMs > 0, rem, snap)
}
function fleetRosterView(s) {
  var roster = s.fleet && s.fleet.roster; if (!roster || !roster.reporter || !roster.peers || !roster.peers.length) return null
  var peers = addressList(roster.peers), local = normalizeAddress(s.localAddress)
  if (peers.length > 2 || peers.indexOf(normalizeAddress(roster.reporter)) < 0 || peers.indexOf(local) >= 0) return null
  var names = Object.assign({}, s.devices || {}); if (local) names[local] = { label: hostLabel(s.localName), kind: "omarchy", nearby: true }
  var src = !roster.pending && peers.indexOf(normalizeAddress(roster.audio_source)) >= 0 ? normalizeAddress(roster.audio_source) : "", sp = src ? peerInfo(src, local, s.localName, names) : null
  return { seats: seatOccupants(peers, "", "", names, false, src), availableApple: availableDevices("apple", peers, names, "", src), availableOmarchy: availableDevices("omarchy", peers, names, "", src), appleOwnsAudio: !!sp && sp.kind === "apple", omarchyOwnsAudio: !!sp && sp.kind === "omarchy", sourceAddress: src, sourceLabel: sp ? sp.label : "", sourcePlaying: !!sp && roster.audio_idle !== true && !podsDocked(s), reporterLabel: peerInfo(roster.reporter, local, s.localName, names).label, pending: roster.pending === true }
}
function seatAudioOwner(s, fleet, prev, carried) {
  var docked = podsDocked(s), mk = function (src, ap, addr, play) { return { from: src, apple: !!ap, omarchy: !ap && !!addr, address: addr || "", playing: play === true && !docked } }
  if (fleet && !fleet.pending) return mk("fleet", fleet.appleOwnsAudio, fleet.sourceAddress, fleet.sourcePlaying)
  if (prev && prev.handover) return mk("handover", prev.appleOwnsAudio, prev.sourceAddress, prev.playing)
  if (carried) return mk("carried", carried.appleOwnsAudio, carried.sourceAddress, carried.playing)
  var omO = rosterOwnerOfKind(s, "omarchy"), apO = rosterOwnerOfKind(s, "apple"), apA = appleOwnsAudio(s)
  var omA = !!(s.audioHere || s.remoteOmarchyAudio || omO || (s.idleAudioReady && !apA))
  var addr = s.localPlaybackConfirmed ? s.localAddress : apO || (s.remoteOmarchyAudio ? (normalizeAddress(s.remoteSourceAddress) || normalizeAddress(s.rosterAudioOwner)) : apA ? s.remoteSourceAddress : omO || (omA ? s.localAddress : ""))
  return { from: "live", apple: !!apO || apA, omarchy: omA, address: addr || "", playing: !docked && (audioOwner(s).playing === true || (s.remotePlaying === true && (!!apO || (!!omO && omO !== normalizeAddress(s.localAddress))))) }
}
function seatPresentation(s, taking, held, holdForRoster, handedOverAddress) {
  var conn = s.connectionPresentation || {}, caseClosed = podsInClosedCase(s), docked = podsDocked(s) || caseClosed
  var local = normalizeAddress(s.localAddress), localConn = s.daemonReachable && localSeatConnected(s) && !holdForRoster, r = s.fleet && s.fleet.routing, handedOver = normalizeAddress(handedOverAddress)
  var giving = !!(r && r.peer && normalizeAddress(r.retain) !== local && ((r.busy && (r.phase === "admitting" || r.phase === "waiting_connection")) || (!localConn && handedOver && handedOver === normalizeAddress(r.peer))))
  var localSeated = localConn && !(giving && r.phase === "waiting_connection" && normalizeAddress(r.retain) && normalizeAddress(r.retain) !== local)
  var fleet = s.daemonReachable && !s.connected && !btSetupPending(s) && !joinReleased(s) ? fleetRosterView(s) : null
  var refreshing = !!(s.daemonReachable && !transportPlaybackConfirmed(s) && conn.refreshing && ((!taking && !s.connecting) || (conn.snapshot && conn.snapshot.unconfirmed) || (s.controlConnection && s.controlConnection.peer_reconnect)))
  var prev = refreshing ? conn.snapshot : null, seats = fleet ? fleet.seats : prev ? prev.seats : seatOccupants(s.connectedPeers, s.localAddress, s.localName, s.devices, localConn, s.remoteSourceAddress)
  if (!localSeated) seats = { apple: seats.apple, omarchy: seats.omarchy.filter(function (d) { return d.address !== local }) }
  var rawHo = !giving && (localSeated || !!fleet) && r && !r.busy && r.handover && r.handover.outgoing && r.handover.incoming ? { outgoing: normalizeAddress(r.handover.outgoing), incoming: normalizeAddress(r.handover.incoming) } : null
  var peerHo = rawHo && !seats.omarchy.some(function (d) { return d.address === rawHo.incoming }) ? rawHo : null
  if (peerHo) seats = { apple: seats.apple, omarchy: seats.omarchy.filter(function (d) { return d.address !== peerHo.outgoing }) }
  var localWaiting = !!prev && !!prev.localWaiting, omO = s.daemonReachable ? rosterOwnerOfKind(s, "omarchy") : "", apO = s.daemonReachable ? rosterOwnerOfKind(s, "apple") : ""
  var ownerUnknown = audioOwner(s).holder !== "local" && !omO && !apO && !s.remoteOmarchyAudio && !appleOwnsAudio(s) && !taking
  var emptyOwner = { from: "", apple: false, omarchy: false, address: "", playing: false }, owner = s.daemonReachable ? seatAudioOwner(s, fleet, prev, conn.audio) : emptyOwner
  if (!localSeated && owner.address === local) owner = emptyOwner
  var directRoster = s.connected && s.peerListUpdated > 0, remApple = conn.lastKnown && conn.lastKnown.seats.apple || []
  var carriedApple = !fleet && !prev && owner.from === "carried" && owner.apple && !directRoster && conn.lastKnown ? conn.lastKnown.seats.apple.find(function (d) { return normalizeAddress(d.address) === owner.address }) : null
  if (carriedApple && !seats.apple.length) seats = { apple: [Object.assign({}, carriedApple)], omarchy: seats.omarchy }
  var appleSeatUnknown = !!s.daemonReachable && !transportPlaybackConfirmed(s) && !directRoster && (!localConn || conn.rosterUnknown) && !fleet && !(prev && (prev.handover || prev.fromFleet)) && !docked && (seats.apple.length > 0 || remApple.length > 0 || Object.keys(s.devices || {}).some(function (a) { return s.devices[a].kind === "apple" }))
  if (appleSeatUnknown) { seats = { apple: [], omarchy: seats.omarchy }; if (!owner.omarchy) owner = emptyOwner; carriedApple = null }
  var peer = carriedApple || (owner.address ? peerInfo(owner.address, s.localAddress, s.localName, s.devices) : { label: "", kind: "" }), seated = seats.apple.concat(seats.omarchy).map(function (d) { return d.address })
  var givingWaiting = giving && (!fleet || !fleet.seats.omarchy.some(function (d) { return d.address === normalizeAddress(r.peer) }))
  var switching = !!s.daemonReachable && (givingWaiting || !!peerHo || (!(fleet && !fleet.pending) && (!!(fleet && fleet.pending) || !!(prev && (prev.handover || prev.unconfirmed)) || (!taking && backgroundJoin(s)))))
  var replacingOm = givingWaiting || !!peerHo || !!(prev && prev.handover) || !!(fleet && fleet.pending && fleet.seats.omarchy.length) || !!(prev && prev.unconfirmed && conn.lastKnown && conn.lastKnown.seats && conn.lastKnown.seats.omarchy.filter(function (d) { return normalizeAddress(d.address) !== local }).length >= (!!r && !r.busy && r.phase === "idle" ? 2 : 1))
  var takingOver = (switching && replacingOm) || routeRequesting(r), names = Object.assign({}, s.devices || {})
  if (appleSeatUnknown) remApple.forEach(function (d) { if (!names[d.address]) names[d.address] = { label: d.label, kind: "apple" } })
  if (local) names[local] = { label: hostLabel(s.localName), kind: "omarchy", nearby: true }
  var waiting = fleet && !peerHo ? fleet.availableOmarchy.slice() : availableDevices("omarchy", seated, names, local, s.remoteSourceAddress, localSeated && !localWaiting, s.fleetLegacyMembers)
  if (!localSeated && local && !waiting.some(function (d) { return d.address === local })) waiting.push(peerInfo(local, local, s.localName, names))
  var c = s.controlConnection || {}, localAttempt = taking || controlOpening(c) || routeRequesting(r) || !!holdForRoster
  var incomingOmarchyAddress = giving ? normalizeAddress(r.peer) : peerHo ? peerHo.incoming : (prev && prev.handover && prev.peerAddress) ? prev.peerAddress : (routeRequesting(r) || localWaiting || backgroundJoin(s) || taking || controlOpening(c) || !!holdForRoster || (s.connected && !localSeated)) ? local : ""
  var attemptKind = caseClosed ? "none" : c.peer_reconnect ? "waiting" : !localSeated && !seats.omarchy.length ? (takingOver ? "switching" : localAttempt ? (c.recovering ? "reconnecting" : "connecting") : "none") : switching ? (replacingOm ? "switching" : "connecting") : (!localSeated && localAttempt) ? (c.recovering ? "reconnecting" : "connecting") : "none"
  var availApple = fleet ? fleet.availableApple : availableDevices("apple", seated, names, s.localAddress, s.remoteSourceAddress), appleOnAcl = seats.apple.some(function (d) { return d.onAcl === true }), omHolding = localConn === true || !!fleet || !!(prev && (prev.handover || prev.fromFleet))
  var trayAvail = (appleOnAcl && (owner.apple || (!(owner.apple && owner.playing) && availApple.length > 0))) || (omHolding && !appleOnAcl && seats.omarchy.some(function (d) { return d.onAcl === true }) && availApple.length > 0)
  var fSub = fleet && !fleet.pending ? (!fleet.omarchyOwnsAudio && !fleet.appleOwnsAudio ? "Connected nearby" : fleetLabel(fleet.omarchyOwnsAudio ? "Omarchy" : "Apple", fleet.sourceLabel, fleet.sourcePlaying)) : ""
  return { fleetView: fleet, previousConnection: prev, refreshingConnection: refreshing, seats: seats, ownershipUnknown: appleSeatUnknown || ownerUnknown, omarchyRosterOwner: omO, appleOwnsAudio: owner.apple, omarchyOwnsAudio: owner.omarchy, audioDeviceAddress: owner.address, audioPeer: peer, audioSubtitle: fleet && !fleet.pending ? fSub : seatAudioSubtitle(owner.omarchy, owner.apple, peer.label, peer.kind, owner.playing), switching: switching, incomingOmarchyAddress: incomingOmarchyAddress, attempt: { kind: attemptKind }, omarchyTransitionLabel: ({ none: "", waiting: "Waiting…", switching: "Switching…", connecting: "Connecting…", reconnecting: "Reconnecting…" })[attemptKind], appleSeatUnknown: appleSeatUnknown, appleTrayRemembered: appleSeatUnknown || (!localConn && !fleet && docked), availableApple: availApple, appleTrayAvailable: trayAvail, availableOmarchy: waiting, connectedToOmarchy: !!localSeated && !localWaiting, audioPlaying: owner.playing }
}
function localConnectionLabel(s) {
  if (transportPlaybackConfirmed(s)) return ""
  var c = s.controlConnection || {}
  if (c.stage === "interrupted") return "Disconnected · waiting for activity or Play"
  if (s.connected || btSetupPending(s)) return c.stage && c.stage !== "ready" ? "This laptop is waiting for the AirPods to confirm" : ""
  if (caseDocked(s, s.caseLidState)) return "AirPods in case"
  return c.recovering || c.stage === "retrying" ? "This laptop is reconnecting" : controlOpening(c) ? "This laptop is connecting" : c.stage === "failed" ? "This laptop could not connect" : ""
}
function isPhone(label) { return String(label || "").toLowerCase().indexOf("phone") >= 0 }
function appleSeat(appleDevices, availableApple, activeAddress, reconnect, trayAvailable, remembered) {
  var devices = appleDevices.filter(function (d) { return d.onAcl === true }), waiting = trayAvailable === false && !remembered ? [] : appleDevices.filter(function (d) { return d.onAcl !== true }).concat(availableApple), addr = normalizeAddress(activeAddress)
  return { devices: devices, waiting: waiting, linkConnected: devices.length > 0, audioDeviceAddress: devices.some(function (d) { return normalizeAddress(d.address) === addr }) ? addr : devices.length === 1 ? normalizeAddress(devices[0].address) : "", actionLabel: remembered ? "" : reconnect.busy ? (!devices.length ? "Reconnecting…" : "") : !devices.length && reconnect.connected ? "Reconnect" : "", actionEnabled: !remembered && reconnect.connected && reconnect.enabled && !reconnect.busy }
}
function omarchySeat(om, avail, active, conn) { return { devices: om.slice(), waiting: avail, linkConnected: conn || om.some(function (d) { return d.onAcl === true }), audioDeviceAddress: normalizeAddress(active), actionLabel: "", actionEnabled: true } }
function seatPairHold(hold, devices, busy) { var pair = devices.length === 2 ? devices.slice() : (!busy || hold.emptied) ? [] : hold.pair; return { pair: pair, emptied: pair.length === 2 && !devices.length } }
function seatedDevices(devices, hold, busy) {
  var pair = hold.pair, inPair = function (d) { return pair.some(function (p) { return normalizeAddress(p.address) === normalizeAddress(d.address) }) }
  return busy && pair.length === 2 && (!devices.length || (!hold.emptied && devices.length === 1 && inPair(devices[0]))) ? pair.map(function (d) { return devices.length === 1 && normalizeAddress(devices[0].address) === normalizeAddress(d.address) ? devices[0] : Object.assign({}, d, { onAcl: false, standIn: true }) }) : devices
}
function orderSeatedPair(list, activeAddress, soloKey, prevPairOrder) {
  if (!list || list.length !== 2) return list || []
  var a = normalizeAddress(list[0].address), b = normalizeAddress(list[1].address); if (!a || !b || a === b) return list
  var byKey = {}; byKey[a] = list[0]; byKey[b] = list[1]
  var pick = function (k) { return k === a ? [byKey[b], byKey[a]] : k === b ? [byKey[a], byKey[b]] : null }
  var r = pick(normalizeAddress(activeAddress)); if (r) return r
  if (prevPairOrder && prevPairOrder.length === 2) { var k0 = normalizeAddress(prevPairOrder[0]), k1 = normalizeAddress(prevPairOrder[1]); if (byKey[k0] && byKey[k1]) return [byKey[k0], byKey[k1]] }
  return pick(normalizeAddress(soloKey)) || (a < b ? [byKey[a], byKey[b]] : [byKey[b], byKey[a]])
}
function trayDevices(waiting, departedAt) { var dep = function (d) { return departedAt[normalizeAddress(d.address || "")] || 0 }, o = waiting.slice().sort(function (a, b) { return dep(a) - dep(b) }); return o.length > 2 ? [o[0], o[o.length - 1]] : o }
function seatDeviceLit(d, seat, owns) { return !!d && d.onAcl !== false && !!owns && (seat.audioDeviceAddress !== "" ? normalizeAddress(d.address) === seat.audioDeviceAddress : seat.devices.length === 1) }
function statusLogDaemonState() { return { status: defaultStatus(), fleet: { phase: "idle" }, presentation: { refreshing: false, snapshot: null }, presentationUntil: 0, seat: seatPresentation(Object.assign(defaultStatus(), { connectionPresentation: { refreshing: false, snapshot: null } }), false, false), audioRoute: {}, joined: null, joinSuccess: null, joinedUntil: 0, pendingIntent: null, pendingUntil: 0, ownershipIntent: "none", wantOmarchySeat: false, nativeHandoff: false, connected: false, disconnectedMs: 0, connectedAtMs: 0, rosterHoldUntil: 0, seatHold: false, seatHoldUntil: 0, lastInEarMs: -1, iconLidState: LID_UNKNOWN, caseIconState: "closed", caseIconReady: false, lastAnyInEar: false, rememberedPlacement: { left: null, right: null }, noiseMode: NOISE_UNKNOWN, pendingNoise: NOISE_UNKNOWN, pendingNoiseUntil: 0, claimHold: false, claimSeen: false, linuxHeld: false, leaveAt: 0, seen: {}, switchFailed: null, connectionFailed: false, caseRecoveryQuiet: false, audioRecoveryPending: false, busyPeer: "", waitingForPeer: null, routeEnded: null, seatHandoff: false, handedOver: null, handedOverAddress: "", handedOverUntil: 0 } }
function statusLogState() { var s = Object.assign({ rows: [], nextId: 1, previous: {}, errors: [], started: false, caption: null, description: "", subtitle: "", showSeats: false, guidanceVisible: true, taking: false, daemonReachable: false, statusLoaded: false, lastError: "", action: "", actionUntil: 0 }, statusLogDaemonState()); s.view = statusLogPods(s); return s }
function statusLog(previous, event) {
  var s = Object.assign({}, previous || statusLogState()), now = event.t
  s.rows = s.rows.map(function (r) { return Object.assign({}, r) }); s.now = now; s.routeEnded = null
  if (s.handedOverUntil && now >= s.handedOverUntil) { s.handedOver = null; s.handedOverAddress = ""; s.handedOverUntil = 0 }
  if (s.joinedUntil && now >= s.joinedUntil) { s.joined = null; s.joinedUntil = 0 }
  if (s.actionUntil && now >= s.actionUntil) { s.action = ""; s.actionUntil = 0 }
  if (s.pendingUntil && now >= s.pendingUntil) { s.pendingIntent = null; s.pendingUntil = 0; s.ownershipIntent = s.status.ownershipIntent; s.wantOmarchySeat = s.status.wantOmarchySeat === true }
  if (s.pendingNoiseUntil && now >= s.pendingNoiseUntil) { s.pendingNoise = NOISE_UNKNOWN; s.pendingNoiseUntil = 0; s.noiseMode = s.status.noiseMode }
  if (s.seatHoldUntil && now >= s.seatHoldUntil) { if (!s.connected) s.seatHold = false; s.seatHoldUntil = 0 }
  if (s.presentationUntil && now >= s.presentationUntil) { s.presentation = Object.assign({}, s.presentation, { refreshing: false, snapshot: null, remainingMs: 0 }); s.presentationUntil = 0 }
  if (s.presentation.audio && now >= s.presentation.audio.seenMs + AUDIO_CARRY_MS) s.presentation = Object.assign({}, s.presentation, { audio: null })
  if (event.ev === "status") statusLogApply(s, event.status, now)
  else if (event.ev === "gone") Object.assign(s, statusLogDaemonState(), { statusLoaded: true, daemonReachable: false, lastError: "", started: true })
  else if (event.ev === "click") { s.claimHold = true; s.claimSeen = false }
  else if (event.ev === "send") {
    var opt = event.verb === "connect" ? "claim" : event.verb === "handoff:release" ? "release" : null
    if (opt) { s.pendingIntent = opt; s.ownershipIntent = opt }; if (event.verb === "connect") s.wantOmarchySeat = true
    if (event.noise !== undefined) { s.pendingNoise = event.noise; s.noiseMode = event.noise; s.pendingNoiseUntil = now + 4000 }
    s.pendingUntil = now + 4000
  } else if (event.ev === "reply") { s.pendingIntent = null; s.pendingUntil = s.pendingNoiseUntil = 0; s.ownershipIntent = s.status.ownershipIntent; s.wantOmarchySeat = s.status.wantOmarchySeat === true; s.pendingNoise = NOISE_UNKNOWN; s.noiseMode = s.status.noiseMode; s.action = event.error; s.actionUntil = now + 2200 }
  var pods = statusLogPods(s); if (s.started) { statusLogPanel(s, pods, now); statusLogRecord(s, statusLogInputs(s, pods, now)) }
  var lastAdMs = Number(pods.lastAdvertisementMs || 0), iconNow = lastAdMs > 1000000000000 ? now : 0
  if (pods.pairingMode && (!pods.bluetoothPaired || !pods.pairingKeysReady)) s.caseIconState = "open"
  else if (pods.daemonReachable) s.caseIconState = caseIconState(pods.isHeadset, pods.iconLidState, pods.left, pods.right, s.caseIconState, s.lastAnyInEar, pods.lastAdvertisementMs, iconNow, 20000, pods.connected, pods.earReported, (!pods.bluetoothPaired || !pods.pairingKeysReady), s.rememberedPlacement)
  s.caseIconReady = s.caseIconReady || (pods.daemonReachable && casePlacementKnown(pods)); s.view = pods
  var wake = [s.joinedUntil, s.actionUntil, s.pendingUntil, s.pendingNoiseUntil, s.seatHoldUntil, s.presentationUntil, s.leaveAt, s.handedOverUntil, s.rosterHoldUntil, iconNow > 0 && now < lastAdMs + 20000 ? lastAdMs + 20000 : 0, s.presentation.audio ? s.presentation.audio.seenMs + AUDIO_CARRY_MS : 0].filter(function (at) { return at > 0 })
  s.wakeAt = wake.length ? Math.min.apply(null, wake) : 0; return s
}
function statusLogApply(s, status, now) {
  var idOf = function (v) { return selectedAccessoryAddress(v.accessories) || v.deviceName || v.modelName || "" }
  if (status.ok && idOf(s.status) && idOf(status) && idOf(s.status) !== idOf(status)) { s.rows.forEach(function (r) { r.live = false }); Object.assign(s, statusLogDaemonState(), { previous: {}, errors: [] }) }
  var pairJoined = observedFleetJoin(s.status, status), ended = status.fleetOutcome && s.status.ok && !(s.status.fleetOutcome && s.status.fleetOutcome.atMs === status.fleetOutcome.atMs) ? status.fleetOutcome : null
  s.statusLoaded = s.daemonReachable = true
  if (!status.ok) { Object.assign(s, statusLogDaemonState(), { lastError: status.lastError, started: true }); return }
  s.lastError = ""; s.started = true
  var pres = connectionPresentation(status, s.presentation, now), nextFleet = status.fleet || { phase: "idle" }, r = nextFleet.routing
  var giving = r && r.busy && (r.phase === "admitting" || r.phase === "waiting_connection")
  if (routeRequesting(r) || (ended && ended.result === "admit_failed") || (giving && s.handedOverAddress && normalizeAddress(r.peer) !== s.handedOverAddress)) { s.handedOver = null; s.handedOverAddress = ""; s.handedOverUntil = 0 }
  if (giving || (ended && (ended.result === "admitted" || ended.result === "admitted_alongside"))) s.seatHandoff = true
  else if (localSeatConnected(status) || connectionAttempt(status.controlConnection) || routeRequesting(r) || (ended && ended.result === "admit_failed")) s.seatHandoff = false
  var localPair = pairJoined && (!(s.status.connected && s.status.controlConnection && s.status.controlConnection.stage === "ready") || (r && r.peer && normalizeAddress(r.retain) === normalizeAddress(r.peer) && routeAdmitted(r)))
  var label = function (a) { return peerInfo(a, status.localAddress, status.localName, status.devices).label }, joined = !!ended && (ended.result === "joined" || ended.result === "joined_alongside")
  var retainInfo = ended && ended.retain ? peerInfo(ended.retain, status.localAddress, status.localName, status.devices) : null, retainOm = retainInfo && retainInfo.kind === "omarchy" && !retainInfo.discovered ? ended.retain : ""
  if ((joined && (ended.result === "joined_alongside" || (retainOm && retainOm !== normalizeAddress(status.localAddress)))) || localPair) s.joinSuccess = { kind: "joinedAlongside", peer: label(localPair ? connectedFleetPeer(status) : retainOm || ended.peer) }
  if (joined) { s.joined = s.joinSuccess || { kind: "fleetSwitched", device: hostLabel(status.localName) }; s.joinedUntil = now + 3000 }
  if (status.connected || routeAdmitted(r)) s.busyPeer = ""
  if (ended && ended.result === "peer_busy") { if (s.busyPeer !== ended.peer) s.waitingForPeer = { kind: "peerBusy", peer: label(ended.peer) }; s.busyPeer = ended.peer }
  else if (ended && ended.result === "join_failed") { s.busyPeer = ""; s.switchFailed = { kind: "switchFailed", device: hostLabel(status.localName) } }
  if (ended && ended.peer && (ended.result === "admitted" || ended.result === "admitted_alongside")) {
    s.handedOver = ended.result === "admitted_alongside" || (retainOm && retainOm !== ended.peer) ? { kind: "pairedAlongside", device: label(ended.peer), peer: ended.result === "admitted_alongside" ? hostLabel(status.localName) : retainInfo.label } : { kind: "fleetSwitched", device: label(ended.peer) }
    s.handedOverAddress = normalizeAddress(ended.peer); s.handedOverUntil = now + 30000
  }
  s.routeEnded = ended
  if (pairJoined) { s.handedOver = localPair ? null : pairJoined; s.handedOverAddress = ""; s.handedOverUntil = 0; s.joined = s.joinSuccess || pairJoined; s.joinedUntil = now + 3000 }
  s.fleet = nextFleet; s.audioRoute = audioRouteState(s.audioRoute, status)
  if (status.left.inEar || status.right.inEar) s.lastInEarMs = Number(status.lastAdvertisementMs || 0)
  s.iconLidState = status.lidUpdatedMs <= s.lastInEarMs ? LID_UNKNOWN : status.caseLidState
  s.rememberedPlacement = status.bluetoothPaired === false ? { left: null, right: null } : { left: rememberPodPlacement(status.left, s.rememberedPlacement.left), right: rememberPodPlacement(status.right, s.rememberedPlacement.right) }
  if (status.earReported) s.lastAnyInEar = status.left.inEar || status.right.inEar
  if (s.pendingNoise === NOISE_UNKNOWN || status.noiseMode === s.pendingNoise) { s.pendingNoise = NOISE_UNKNOWN; s.pendingNoiseUntil = 0; s.noiseMode = status.noiseMode } else s.noiseMode = s.pendingNoise
  s.nativeHandoff = !!status.nativeHandoff
  if (status.connected !== s.connected) { if (status.connected) { s.seatHold = true; s.seatHoldUntil = 0; s.connectedAtMs = now } else { s.disconnectedMs = now; s.connectedAtMs = 0; s.seatHoldUntil = now + 3000 } }
  if (s.status && s.status.bluezConnected && !status.bluezConnected) s.disconnectedMs = now
  s.connected = status.connected; s.wantOmarchySeat = status.wantOmarchySeat === true
  if (s.pendingIntent === null || status.ownershipIntent === s.pendingIntent) { s.ownershipIntent = status.ownershipIntent; s.pendingIntent = null; s.pendingUntil = 0 } else s.ownershipIntent = s.pendingIntent
  s.status = status; s.presentation = pres; s.presentationUntil = pres.refreshing ? now + pres.remainingMs : 0
}
function statusLogPods(s) {
  var st = s.status, nat = st.nativeHandoff, tr = transportPlaybackConfirmed(st), rec = !!(st.controlConnection && st.controlConnection.peer_reconnect === true)
  var p = Object.assign({}, st, { daemonReachable: s.daemonReachable, statusLoaded: s.statusLoaded, lastError: s.lastError, connectionPresentation: s.presentation, fleet: s.fleet, audioRoute: s.audioRoute, idleAudioReady: idleAudioReady(st), localPlaybackConfirmed: confirmedLocalPlayback(st), transportPlaybackConfirmed: tr, localAudioState: nat ? nat.audio_state || "" : "", localAudioFailure: nat ? nat.failure || "" : "", nativeHandoff: s.nativeHandoff, connecting: !tr && (rec || openingControlLink(s.connected === true, st.controlConnection, s.fleet && s.fleet.routing)), connected: s.connected, ownershipIntent: s.ownershipIntent, wantOmarchySeat: s.wantOmarchySeat, holdingOmarchySeat: !tr && st.holdingOmarchySeat === true, iconLidState: s.iconLidState, seatHold: s.seatHold, disconnectedMs: s.disconnectedMs })
  p.audioHere = p.localPlaybackConfirmed || (p.ownershipIntent !== "release" && audioOwner(p).holder === "local"); p.remoteOmarchyAudio = remoteOmarchyAudio(p); p.hasAirPods = p.daemonReachable && p.connected
  p.hasBattery = p.daemonReachable && (p.isHeadset ? p.headset.level !== LEVEL_UNKNOWN : p.left.level !== LEVEL_UNKNOWN || p.right.level !== LEVEL_UNKNOWN || p.caseBattery.level !== LEVEL_UNKNOWN); return p
}
function statusLogPanel(s, pods, now) {
  var live = audioOwner(pods).holder === "local", seen = Object.assign({}, s.seen); s.seen = seen
  var ch = function (k, v) { var w = seen[k]; seen[k] = v; return w !== undefined && w !== v }
  var settle = function () { if (live || !pods.wantOmarchySeat || (s.claimSeen && !pods.connecting && !pods.holdingOmarchySeat && appleOwnsAudio(pods))) s.claimHold = s.claimSeen = false }
  if (ch("connecting", pods.connecting) | ch("holding", pods.holdingOmarchySeat)) { if (pods.connecting || pods.holdingOmarchySeat) s.claimSeen = true; settle() }
  if ((ch("want", pods.wantOmarchySeat) && !pods.wantOmarchySeat) || ch("live", live)) settle()
  var taking = !live && (s.claimHold || (!pods.connected && pods.wantOmarchySeat && pods.ownershipIntent === "claim" && !appleOwnsAudio(pods))), heldNow = taking || (pods.connected && live)
  if (seen.heldNow === undefined) s.linuxHeld = heldNow; else if (heldNow) { s.linuxHeld = true; s.leaveAt = 0 } else if (s.linuxHeld && !s.leaveAt) s.leaveAt = now + 3000
  if (s.leaveAt && now >= s.leaveAt) { if (!heldNow) s.linuxHeld = false; s.leaveAt = 0 }
  seen.heldNow = heldNow; s.taking = taking
}
function fleetOverlayAllowed(mode, fleet) { if (!mode || mode === "result") return true; var st = fleet || {}; return st.revalidating !== true && st.waiting_for_keyring !== true && (mode === "create" ? st.enrolled !== true : st.enrolled === true) }
function fleetMembersList(devices, localAddr, localName) {
  var local = normalizeAddress(localAddr), out = [], map = devices || {}
  for (var k in map) { var d = map[k], a = normalizeAddress((d && d.address) || k); if (d && a && d.kind === "omarchy" && d.discovered !== true) out.push({ address: a, label: !!local && a === local && localName ? hostLabel(localName) : hostLabel(d.label), isLocal: !!local && a === local, nearby: d.nearby === true }) }
  return out.sort(function (a, b) { return (a.isLocal ? 0 : 1) - (b.isLocal ? 0 : 1) || a.label.localeCompare(b.label) })
}
function logDeviceNames(devices, localName) { var n = [hostLabel(localName)]; for (var k in devices || {}) { var l = String((devices[k] || {}).label || "").trim(); if (l && n.indexOf(l) < 0) n.push(l) } return n }
function deviceNameMarkup(text, names, color, boldName) {
  var esc = function (t) { return String(t).replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;") }
  var raw = String(text || ""), bold = String(boldName || "").trim(), sc = esc(color || "")
  var pat = (names || []).concat(bold ? [bold] : []).map(function (n) { return String(n || "").trim() }).filter(function (n, i, all) { return n && all.indexOf(n) === i }).sort(function (a, b) { return b.length - a.length }).map(function (n) { return n.replace(/[.*+?^${}()|[\]\\]/g, "\\$&") })
  if (!pat.length) return esc(raw)
  var re = new RegExp("(^|[^A-Za-z0-9_-])(" + pat.join("|") + ")(?![A-Za-z0-9_-])", "g"), out = "", last = 0, m
  while ((m = re.exec(raw)) !== null) { out += esc(raw.slice(last, m.index + m[1].length)) + (m[2] === bold ? "<b>" + esc(m[2]) + "</b>" : '<font color="' + sc + '">' + esc(m[2]) + "</font>"); last = re.lastIndex }
  return out + esc(raw.slice(last))
}
function accessoryLabel(s) { s = s || {}; return String(s.modelName || "").trim() || String(s.deviceName || "").trim() || (s.isHeadset ? "AirPods Max" : "AirPods") }
function accessoryEvent(ev, acc) { return ev && acc && acc !== "AirPods" ? Object.assign({}, ev, { accessory: ev.accessory || acc }) : ev }
function statusText(e) {
  if (!e) return ""
  var acc = e.accessory || "AirPods", map = { offline: "FleetPods is not running", waitingForPlayback: e.device + " disconnected. Play audio or click to reconnect.", joinedAlongside: "Connected to " + acc + " alongside " + e.peer + ".", pairedAlongside: e.device + " connected alongside " + e.peer + ".", fleetSwitching: "Switching Omarchy Fleet connection to " + e.device + "…", fleetSwitched: "Omarchy Fleet connection switched to " + e.device + ".", reporterConnected: acc + " connected to " + e.device + ".", fleetUnconfirmed: "Omarchy fleet switching. Last reported: " + e.device + ".", connection: controlConnectionLabel(e.connection, acc), inCase: "Available, in case", caseClosed: "Case closed", elsewhere: (e.device ? e.device + " is connected. " : "Connected elsewhere. ") + (e.accessory || "The AirPods") + " are available.", unavailable: e.headset ? "Unavailable" : "Unavailable · possibly in case", audioTaken: acc + " audio moved to " + e.device + ".", audioOn: acc + " audio is on " + e.device + ".", claiming: e.device + " claims ownership.", reclaiming: "Reclaiming Omarchy seat. Apple keeps audio.", controlPending: "Bluetooth connected. Waiting for " + e.device + " to finish " + acc + " setup.", notConnected: e.device + " is not connected to " + (e.accessory || "the AirPods") + ".", appleHasAudio: "Apple fleet has the audio. " + (!e.device ? "No Omarchy seat connection is confirmed." : e.device + (e.seated ? " keeps the Omarchy seat." : " is not confirmed in the Omarchy seat.")), waitingDisconnect: "Waiting for " + e.peer + " to disconnect...", connecting: connectingLine(e.detail, 3, false, e.device, acc), connected: e.fromAttempt ? connectingLine("", 3, true, "", acc) : acc + " connected.", connectingAgain: "Trying to connect again...", peerBusy: "Waiting for " + e.peer + "...", switchFailed: e.device + " couldn't connect to " + (e.accessory || "the AirPods") + ".", audioRestored: e.device + " audio connection restored." }
  if (e.kind in map) return map[e.kind]
  throw new Error("statusText: unknown status event kind " + e.kind)
}
function subtitleText(e) {
  if (e.kind === "audio") return e.text
  if (e.kind === "unavailable") return e.headset ? "Unavailable" : "Unavailable · possibly in case"
  var map = { pairingRequired: "Pair AirPods to get started", offline: "Daemon offline", waiting: "Waiting for AirPods", connectionUnavailable: "Connection unavailable", retrying: "Retrying connection", connecting: "Connecting", reconnecting: "Reconnecting", refreshing: "Refreshing connection", inCase: "Available, in case", caseClosed: "Case closed", elsewhere: "Connected elsewhere", notConnected: "Not connected", connected: "Connected" }
  if (e.kind in map) return map[e.kind]
  throw new Error("subtitleText: unknown subtitle kind " + e.kind)
}
function statusLogInputs(s, pods, now) {
  var taking = s.taking, hasAp = (pods.connectedPeers || []).some(function (a) { var p = peerInfo(a, pods.localAddress, pods.localName, pods.devices); return p && p.kind === "apple" })
  var awaitingRoster = !!(s.seat && s.seat.appleElsewhere) && pods.connected && (!(pods.peerListUpdated > 0) || (pods.bleElsewherePlaying === true && !hasAp)) && !pods.transportPlaybackConfirmed && (now - Number(s.connectedAtMs || 0) < 4000)
  s.rosterHoldUntil = awaitingRoster ? Number(s.connectedAtMs || now) + 4000 : 0
  var seat = seatPresentation(pods, taking, s.linuxHeld, awaitingRoster, s.handedOverAddress), fv = seat.fleetView, prev = seat.previousConnection
  var inCase = caseDocked(pods, pods.iconLidState), caseClosed = podsInClosedCase(pods), c = pods.controlConnection
  if (inCase && pods.iconLidState !== LID_OPEN && c && !c.peer_reconnect && (c.recovering || c.stage === "retrying" || c.stage === "interrupted")) c = Object.assign({}, c, { stage: "idle", recovering: false })
  if (pods.transportPlaybackConfirmed && c && (c.stage !== "ready" || c.peer_reconnect)) c = null
  if (s.seatHandoff && c && c.stage === "interrupted") c = null
  var cDesc = controlConnectionLabel(c), telem = telemetryUnavailable(pods.connected, pods.lastAdvertisementMs, now)
  var elsewhere = pods.daemonReachable && connectionElsewhere(pods.connected, pods.bleConnectionState, pods.lastAdvertisementMs, now, pods.disconnectedMs, pods.bluezConnected, pods.bleElsewhereConnected)
  var opening = openingControlLink(pods.connected, c, pods.fleet && pods.fleet.routing), nearby = podsNearby(pods.lastAdvertisementMs, pods.lidState, now)
  var connVis = !!prev || !!fv || !!(c && c.peer_reconnect) || pods.connecting || pods.holdingOmarchySeat || taking || (!telem && (pods.hasAirPods || nearby || pods.seatHold || pods.left.inEar || pods.right.inEar || pods.connectedPeers.length > 0))
  var pairReq = pods.daemonReachable && (pods.bluetoothPaired === false || (!pods.pairingKeysReady && !pods.connected && !pods.bluezConnected && !opening && !pods.connecting && !taking))
  var guidVis = pairReq || (caseClosed ? !pods.connected && !pods.bluezConnected : !connVis), idle = !taking && !pods.connecting && !pods.holdingOmarchySeat
  var omName = hostLabel(pods.localName), localAud = localAudio(pods.localAudioState, pods.localAudioFailure, pods.isHeadset ? pods.headset.worn : pods.left.inEar || pods.right.inEar, pods.localPlaybackConfirmed, omName, audioOwner(pods).holder === "local" && !audioOwner(pods).playing)
  var waitPlay = !s.seatHandoff && pods.waitingForPlayback && !pods.connected && !pods.bluezConnected && !connectionAttempt(c) && !(c && c.peer_reconnect) && !(pods.fleet && pods.fleet.routing && pods.fleet.routing.busy)
  var connHold = c && !c.peer_reconnect && c.stage === "interrupted" ? { kind: "connection", connection: c } : waitPlay ? { kind: "waitingForPlayback", device: omName } : null
  var domainEv = taking ? { kind: "claiming", device: omName } : pods.holdingOmarchySeat ? { kind: "reclaiming" } : !pods.connected ? { kind: pods.bluezConnected ? "controlPending" : "notConnected", device: omName } : seat.ownershipUnknown ? null : s.linuxHeld ? { kind: "audioOn", device: omName } : { kind: "appleHasAudio", device: omName, seated: pods.connected || pods.bluezConnected }
  var caption = !pods.daemonReachable ? { kind: "offline" } : pairReq ? null : caseClosed ? { kind: "caseClosed" } : connHold || s.joined
    || (fv && fv.pending ? { kind: "fleetSwitching", device: fv.reporterLabel } : fv ? (fv.sourceLabel ? null : { kind: "reporterConnected", device: fv.reporterLabel })
    : prev && prev.handover ? { kind: "fleetSwitching", device: prev.peerLabel || "another laptop" } : prev && prev.unconfirmed ? { kind: "fleetUnconfirmed", device: prev.label }
    : cDesc ? { kind: "connection", connection: c } : seat.refreshingConnection ? null : !pods.isHeadset && idle && inCase ? { kind: "inCase" } : opening ? null
    : elsewhere && idle ? { kind: "elsewhere", device: seat.appleSeatUnknown ? "" : elsewhereDevice(pods) } : telem && idle ? { kind: "unavailable", headset: pods.isHeadset } : !connVis ? null
    : pods.remoteOmarchyAudio ? { kind: "audioOn", device: peerInfo(pods.remoteSourceAddress, pods.localAddress, pods.localName, pods.devices).label }
    : s.linuxHeld && pods.localAudioState && pods.localAudioState !== "playing" && pods.localAudioState !== "ready" ? null : !s.linuxHeld && seat.omarchyRosterOwner !== "" ? null : domainEv)
  var live = !pods.daemonReachable ? { kind: "offline" } : pairReq ? { kind: "pairingRequired" } : caseClosed ? { kind: "caseClosed" }
    : pods.transportPlaybackConfirmed ? { kind: "audio", text: fleetLabel("Omarchy", omName, true) } : fv && !fv.pending ? { kind: "audio", text: seat.audioSubtitle }
    : seat.appleSeatUnknown && elsewhere ? { kind: "elsewhere" }
    : cDesc ? { kind: c.stage === "waiting" ? "waiting" : c.stage === "interrupted" ? "notConnected" : c.stage === "failed" ? "connectionUnavailable" : c.recovering || c.stage === "retrying" ? "retrying" : "connecting" }
    : taking || pods.connecting ? { kind: "connecting" } : pods.holdingOmarchySeat ? { kind: "reconnecting" } : seat.refreshingConnection ? { kind: "refreshing" }
    : !pods.isHeadset && inCase ? { kind: "inCase" } : opening ? { kind: "connecting" } : elsewhere ? { kind: "elsewhere" } : telem ? { kind: "unavailable", headset: pods.isHeadset }
    : !pods.connected ? { kind: "notConnected" } : s.linuxHeld && !localAud.fleet && !(pods.localAudioState === "unavailable" && !String(pods.localAudioFailure || "").trim() && !!seat.audioSubtitle) ? { kind: "audio", text: localAud.text }
    : seat.audioSubtitle ? { kind: "audio", text: seat.audioSubtitle } : { kind: "connected" }
  var recovAp = !!s.presentation.audio && seat.appleOwnsAudio && !!c && c.stage !== "interrupted" && (c.recovering || controlOpening(c))
  var sub = pairReq || caseClosed ? live : (seat.switching || recovAp) && seat.audioSubtitle ? { kind: "audio", text: seat.audioSubtitle } : live
  caption = accessoryEvent(caption, accessoryLabel(pods)); s.caption = caption; s.description = statusText(caption); s.subtitle = subtitleText(sub)
  s.showSeats = pods.daemonReachable || connVis; s.guidanceVisible = guidVis; s.pairingRequired = pairReq
  var rejAp = !!(s.seat && s.seat.appleElsewhere) && !seat.seats.apple.length && ((!pods.connected && (opening || pods.connecting || pods.bluezConnected)) || awaitingRoster)
  var apElse = !pairReq && !caseClosed && !seat.seats.apple.length && ((seat.appleSeatUnknown && elsewhere) || rejAp)
  var blePlay = typeof pods.bleElsewherePlaying === "boolean" ? pods.bleElsewherePlaying : [5, 7, 9, 13].indexOf(pods.bleConnectionState) >= 0
  s.seat = pairReq ? Object.assign({}, seat, { seats: { apple: [], omarchy: [] }, availableApple: [], availableOmarchy: [], appleTrayAvailable: false, appleTrayRemembered: false, appleSeatUnknown: false, appleElsewhere: false, appleElsewherePlaying: false, appleOwnsAudio: false, omarchyOwnsAudio: false, connectedToOmarchy: false, audioPlaying: false, audioDeviceAddress: "", audioSubtitle: "", audioPeer: { label: "", address: "", kind: "" }, switching: false, omarchyTransitionLabel: "", attempt: { kind: "none" } }) : Object.assign({}, seat, { appleElsewhere: apElse, appleElsewherePlaying: apElse && (blePlay || (rejAp && !!(s.seat && s.seat.appleElsewherePlaying))) })
  var alongside = connectedFleetPeer(s.status), r = pods.fleet && pods.fleet.routing, roster = pods.fleet && pods.fleet.roster, pLabel = function (a) { return peerInfo(a, pods.localAddress, pods.localName, pods.devices).label }
  var adm = pods.daemonReachable && !pods.connected && r && r.busy && (r.phase === "waiting_admission" || r.phase === "connecting") && r.peer ? { phase: r.phase, peer: pLabel(r.peer), disconnect: joinReleased(pods) && ((roster && roster.audio_source && roster.audio_idle !== true) || (seat.appleOwnsAudio && seat.audioPlaying)) } : null
  return { admission: adm, controlConnection: pods.daemonReachable ? c : null, connectedAlongside: alongside ? pLabel(alongside) : "", connectionHold: pods.daemonReachable ? connHold : null, localDevice: omName, audioFailure: String(pods.localAudioFailure || "").trim(), audioReady: pods.daemonReachable && (pods.localPlaybackConfirmed || pods.idleAudioReady), refreshing: seat.refreshingConnection, inCaseOnly: !pods.nativeHandoff && !cDesc && (sub.kind === "inCase" || (caption !== null && caption.kind === "inCase")), suppress: guidVis === true && ["inCase", "caseClosed", "waiting", "pairingRequired"].indexOf(sub.kind) >= 0, caption: pods.statusLoaded && !(pods.nativeHandoff && caption && ["appleHasAudio", "audioTaken", "audioOn"].indexOf(caption.kind) >= 0) ? caption : null, audio: pods.daemonReachable ? pods.audioRoute.message || "" : "", audioEvent: pods.daemonReachable ? pods.audioRoute.event || null : null, error: s.action || (pods.daemonReachable && c ? c.peer_reconnect_error || "" : "") || pods.localAudioFailure || (pods.daemonReachable ? pods.lastError : "") }
}
function statusLogRecord(s, input) {
  var acc = accessoryLabel(s.status), c = input.controlConnection, progress = controlConnectionLabel(c), ready = c && c.stage === "ready" && !c.peer_reconnect, hidden = c && !c.peer_reconnect && ["waiting", "failed", "interrupted"].indexOf(c.stage) >= 0
  var connEv = accessoryEvent(ready ? { kind: "connected" } : progress && !hidden ? { kind: "connection", connection: c } : null, acc)
  var statEv = accessoryEvent(input.connectionHold || (progress || input.refreshing || (ready && input.caption && input.caption.kind === "inCase") ? null : input.caption), acc)
  var cur = { connection: statusText(connEv), connectionEvent: connEv, status: statusText(statEv), statusEvent: statEv, audio: input.audio, error: c && c.stage === "failed" ? (s.caseRecoveryQuiet ? "" : c.reason || "AirPods connection unavailable") : String(input.error || "").trim() }
  if (c && c.peer_reconnect && cur.error === "priority_connection_lost") cur.error = ""
  for (var k of ["connection", "status", "audio", "error"]) cur[k] = String(cur[k] || "").trim()
  var append = function (msg, kind, live, detail, ev) { ev = accessoryEvent(ev, acc); s.rows.push({ id: s.nextId++, at: s.now, kind: kind, message: ev ? statusText(ev) : msg, accessory: acc, event: ev || null, live: live === true, detail: detail || "" }); if (s.rows.length > LOG_CAPACITY) s.rows.splice(0, s.rows.length - LOG_CAPACITY) }
  var reword = function (row, ev, f) { ev = accessoryEvent(ev, f && f.accessory || row.accessory); Object.assign(row, f, { message: statusText(ev), event: ev }) }
  var lastStatus = function () { for (var i = s.rows.length - 1; i >= 0; --i) if (s.rows[i].kind === "status") return s.rows[i].message; return "" }
  var isAlongside = function (ev, peer) { return !!ev && ev.kind === "joinedAlongside" && ev.peer === peer }
  if (input.suppress) { s.rows = []; s.connectionFailed = s.audioRecoveryPending = false; s.caseRecoveryQuiet = true; s.previous = cur; return }
  if (input.inCaseOnly && !cur.connection) {
    var ic = { kind: "inCase" }; s.connectionFailed = s.audioRecoveryPending = false; s.caseRecoveryQuiet = true
    if (!(s.rows.length === 1 && s.rows[0].kind === "status" && s.rows[0].event && s.rows[0].event.kind === "inCase")) { s.rows = []; append("", "status", false, "", ic) }
    s.previous = { connection: cur.connection, status: statusText(ic), error: "" }; return
  }
  s.previous = Object.assign({}, s.previous)
  var attempt = connectionAttempt(c), adm = input.admission; if (c && c.stage === "failed" && !c.peer_reconnect && !s.caseRecoveryQuiet) s.connectionFailed = true
  var open = -1; for (var i = s.rows.length - 1; i >= 0; --i) if (s.rows[i].live) { open = i; break }
  if (open >= 0) s.rows[open].accessory = acc
  var openEv = open >= 0 ? s.rows[open].event : null, outcome = ""
  if (!attempt && adm && adm.phase === "connecting" && openEv && (openEv.kind === "waitingDisconnect" || openEv.kind === "connecting")) attempt = { detail: "" }
  if (!attempt && adm && adm.phase === "waiting_admission" && (adm.disconnect || (openEv && openEv.kind === "waitingDisconnect" && openEv.peer === adm.peer))) {
    var wait = { kind: "waitingDisconnect", peer: adm.peer }; if (open < 0) append("", "connection", true, "", wait); else reword(s.rows[open], wait, { detail: "" }); outcome = "open"
  } else if (attempt) {
    s.caseRecoveryQuiet = false; var conn = { kind: "connecting", detail: attempt.detail, device: input.localDevice || "" }
    if (open < 0) { if (s.connectionFailed) append("", "connection", false, "", { kind: "connectingAgain" }); s.connectionFailed = false; append("", "connection", true, attempt.detail, conn) }
    else reword(s.rows[open], conn, { detail: attempt.detail })
    outcome = "open"
  } else {
    var connected = !!cur.connectionEvent && cur.connectionEvent.kind === "connected"; if (connected) s.connectionFailed = s.caseRecoveryQuiet = false
    var joined = connected && input.connectedAlongside ? { kind: "joinedAlongside", peer: input.connectedAlongside } : null
    if (open >= 0) {
      s.rows[open].live = false; if (input.connectionHold) reword(s.rows[open], input.connectionHold, { kind: "status" })
      if (connected) { reword(s.rows[open], joined || { kind: "connected", fromAttempt: true }, joined ? { kind: "success" } : {}); outcome = "connected" }
    }
    if (!outcome) { if (cur.connection && cur.connection !== s.previous.connection) append(cur.connection, joined ? "success" : "connection", false, "", joined || cur.connectionEvent); outcome = open >= 0 ? "ended" : connected ? "connected" : "" }
  }
  if (s.joinSuccess) {
    for (var j = s.rows.length - 1; j >= 0; --j) { var sh = s.rows[j].event; if (sh && (sh.kind === "connected" || sh.kind === "joinedAlongside")) { reword(s.rows[j], s.joinSuccess, { kind: "success", accessory: acc }); break } }
    if (j < 0) append("", "success", false, "", s.joinSuccess)
    if (isAlongside(cur.statusEvent, s.joinSuccess.peer)) { cur.statusEvent = null; cur.status = "" }; s.joinSuccess = null
  }
  if (cur.statusEvent && cur.statusEvent.kind === "joinedAlongside" && s.rows.some(function (r) { return r.kind === "success" && isAlongside(r.event, cur.statusEvent.peer) })) { cur.statusEvent = null; cur.status = "" }
  if (s.waitingForPeer) { if (lastStatus() !== statusText(s.waitingForPeer)) append("", "status", false, "", s.waitingForPeer); s.waitingForPeer = null }
  var arrived = !s.handedOverAddress || (!(s.seat.fleetView && s.seat.fleetView.pending) && s.seat.seats.omarchy.some(function (d) { return d.onAcl === true && normalizeAddress(d.address) === s.handedOverAddress }))
  if (s.handedOver && arrived) { if (lastStatus() !== statusText(s.handedOver)) append("", "status", false, "", s.handedOver); s.handedOver = null; s.handedOverAddress = ""; s.handedOverUntil = 0 }
  if (s.switchFailed && outcome === "connected") s.switchFailed = null
  else if (s.switchFailed && outcome !== "open") { append("", "error", false, "", s.switchFailed); if (cur.error && s.errors.indexOf(cur.error) < 0) s.errors = s.errors.concat([cur.error]); s.switchFailed = null }
  s.previous.connection = cur.connection
  for (var k of ["status", "audio", "error"]) {
    var msg = cur[k], shownErr = k === "error" && s.errors.indexOf(msg) >= 0
    if (msg && msg !== s.previous[k] && !shownErr && (k !== "status" || msg !== String(lastStatus() || "").trim())) append(msg, k, false, k === "error" ? input.error : "", k === "status" ? cur.statusEvent : k === "audio" ? input.audioEvent : null)
    s.previous[k] = cur[k]
  }
  if (input.audioFailure) s.audioRecoveryPending = true
  if (s.audioRecoveryPending && input.audioReady && !cur.error) { append("", "success", false, "", { kind: "audioRestored", device: input.localDevice || "AirPods" }); s.audioRecoveryPending = false }
  s.errors = cur.error ? (s.errors.indexOf(cur.error) >= 0 ? s.errors : s.errors.concat([cur.error])) : []
}
