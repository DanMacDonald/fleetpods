var NOISE_OFF = 0, NOISE_ANC = 1, NOISE_TRANSPARENCY = 2, NOISE_ADAPTIVE = 3
var LID_OPEN = 0, LID_CLOSED = 1, LID_UNKNOWN = 2
var TELEMETRY_EXPIRY_MS = 120000, AUDIO_CARRY_MS = 15000
var EAR_PAUSE_ONE_OUT = 0, EAR_PAUSE_BOTH_OUT = 1
var SUPPORTED_SCHEMA = 1, LEVEL_UNKNOWN = -1, NOISE_UNKNOWN = -1
var CONTROL_OPENING_STAGES = ["connecting", "handshake", "features", "notifications", "retrying"]
var ROUTE_REQUESTING_PHASES = ["waiting_admission", "connecting", "waiting_completion"]
var LIFECYCLE_ACQUIRING_STATES = ["linking", "preparing_paths", "completing_profiles", "routing", "retrying"]
var ROUTE_ADMITTED_PHASES = ["connecting", "waiting_completion", "success"]
var ROUTE_FAILURES = ["peer_busy", "peer_unavailable", "join_failed", "admit_failed"]
var MAX_ERROR_CHARS = 140, ELIDED_ERROR_CHARS = 137, LOG_CAPACITY = 200

function defaultPod() { return { level: LEVEL_UNKNOWN, charging: false, inEar: false, inCase: false, outOfCase: false } }
function defaultStatus() {
  return {
    ok: false, lastError: "", schemaVersion: 0, schemaTooNew: false, connected: false, earReported: false,
    nativeHandoff: null, controlConnection: null, connectionLifecycle: null, reportedOwnership: -1,
    audioSourceLocal: -1, audioSourceType: -1, audioOwner: { holder: "", playing: false }, remotePlaying: false,
    audioTransportActive: false, volume: { percent: -1, adjustedMs: 0 }, ownershipIntent: "none",
    sourceUpdated: 0, peerListUpdated: 0, deviceName: "", modelName: "", modelInt: -1,
    isProSeries: false, isHeadset: false, supportsNoiseOff: true, supportsNoiseControl: true, supportsAdaptive: false,
    noiseMode: NOISE_UNKNOWN, earDetectionBehavior: EAR_PAUSE_ONE_OUT, lidState: LID_UNKNOWN, bleConnectionState: 255, bleElsewhereConnected: null, bleElsewherePlaying: null,
    caseConfirmedDocked: false, waitingForPlayback: false, caseLidState: LID_UNKNOWN, lidUpdatedMs: 0,
    devices: {}, accessories: [], fleetOutcome: null, fleetWaitingForKeyring: false, fleetRevalidating: false, fleetLegacyUpgrade: false, fleetLegacyMembers: [],
    left: defaultPod(), right: defaultPod(), caseBattery: { level: LEVEL_UNKNOWN, charging: false },
    headset: { level: LEVEL_UNKNOWN, charging: false, worn: null }, pairingKeysReady: true, bluetoothPaired: true,
    bluetoothBonded: null, bluetoothConfig: { bleAdvertisingBlocked: false, privacyMode: "", appleVendorId: null },
    pairingMode: false, pairingCandidates: 0, bluezConnected: false, wantOmarchySeat: false, holdingOmarchySeat: false,
    connectedPeers: [], localAddress: "", localName: "", lastAdvertisementMs: 0, remoteSourceAddress: "", rosterAudioOwner: ""
  }
}

function iconVariant(isHeadset, isProSeries, modelInt) { return isHeadset ? "max" : isProSeries ? "pro" : modelInt === 0 ? "unknown" : "buds" }
function pairingWarning(s) {
  return s.daemonReachable && s.bluetoothPaired && s.bluetoothBonded === false
    ? "Pairing hasn’t been saved. Put your AirPods in pairing mode and pair them again in the Bluetooth plugin before using Reconnect." : ""
}
function bluetoothConfigWarning(s) {
  if (!s || !s.daemonReachable) return ""
  var cfg = s.bluetoothConfig || {}
  if (cfg.bleAdvertisingBlocked === true) {
    var mode = cfg.privacyMode ? "Privacy = " + cfg.privacyMode : "Privacy"
    return "BLE advertising disabled: /etc/bluetooth/main.conf sets " + mode + ". Comment it out or set Privacy = off and restart bluetooth.service."
  }
  if (cfg.appleVendorId === false) {
    return "Multi-host sharing needs DeviceID = bluetooth:004C:0000:0000 under [General] in /etc/bluetooth/main.conf, then restart bluetooth.service."
  }
  return ""
}
function emptyGuidance(reachable, keysReady, modelInt, nearby, pairingMode, candidates, caseReady) {
  if (!reachable) return "Start the FleetPods service to see the Apple and Omarchy seats."
  if (keysReady) return "Open the lid on the AirPods case to allow Bluetooth connections to the pods."
  if (candidates > 1) return "More than one pair of AirPods is ready to pair. Select your AirPods in the Bluetooth plugin."
  if (pairingMode) return "Your AirPods are ready to pair. Select them in the Bluetooth plugin."
  if ([7, 8, 12].indexOf(modelInt) >= 0) return "Pair your AirPods in the Bluetooth plugin."
  if (!nearby || caseReady !== true) return "Open the case lid with both AirPods inside."
  if ([9, 10, 11].indexOf(modelInt) >= 0) return "Double-tap the front of the case until the light flashes white, then select your AirPods in the Bluetooth plugin."
  if ([1, 2, 3, 4, 5, 6].indexOf(modelInt) >= 0) return "Hold the button on the back of the case until the light flashes white, then select your AirPods in the Bluetooth plugin."
  return "Put your AirPods in pairing mode, then select them in the Bluetooth plugin."
}

function controlOpening(c) { return !!c && CONTROL_OPENING_STAGES.indexOf(c.stage) >= 0 }
function routeRequesting(r) { return !!(r && r.busy && ROUTE_REQUESTING_PHASES.indexOf(r.phase) >= 0) }
function routeAdmitted(r) { return !!r && ROUTE_ADMITTED_PHASES.indexOf(r.phase) >= 0 }
function openingControlLink(connected, c, r) { return !connected && (controlOpening(c) || routeRequesting(r)) }
function fleetRouteFailed(outcome) { return !!outcome && ROUTE_FAILURES.indexOf(outcome.result) >= 0 }
function fleetLabel(fleet, member) { return fleet + " fleet" + (member ? " · " + member : "") }
function playingLabel(member, fleet) { return fleetLabel(fleet, member) + " · Playing" }
function seatAudioSubtitle(omarchyOwns, appleOwns, memberLabel, memberKind, playing) {
  var fleet = omarchyOwns && appleOwns ? (memberKind === "apple" ? "Apple" : "Omarchy") : omarchyOwns ? "Omarchy" : appleOwns ? "Apple" : ""
  if (!fleet) return ""
  var member = memberKind === fleet.toLowerCase() ? memberLabel : ""
  return playing ? playingLabel(member, fleet) : fleetLabel(fleet, member)
}

function connectedFleetPeer(s) {
  if (!s.connected || !s.controlConnection || s.controlConnection.stage !== "ready" || !(s.peerListUpdated > 0)) return ""
  var local = normalizeAddress(s.localAddress), peers = addressList(s.connectedPeers)
  if (peers.length !== 2 || peers.indexOf(local) < 0) return ""
  var other = peers[0] === local ? peers[1] : peers[0], info = peerInfo(other, local, s.localName, s.devices)
  return info.kind === "omarchy" && !info.discovered ? other : ""
}
function observedFleetJoin(prev, s) {
  var peer = connectedFleetPeer(s)
  if (!prev.ok || !peer || connectedFleetPeer(prev) === peer) return null
  var localName = hostLabel(s.localName), peerName = peerInfo(peer, s.localAddress, s.localName, s.devices).label
  var already = prev.connected && prev.controlConnection && prev.controlConnection.stage === "ready"
  return { kind: "pairedAlongside", device: already ? peerName : localName, peer: already ? localName : peerName }
}
function fleetOutcome(prev, s) {
  if (s.fleetOutcome) return prev.ok && !(prev.fleetOutcome && prev.fleetOutcome.atMs === s.fleetOutcome.atMs) ? s.fleetOutcome : null
  var asked = prev.fleet && prev.fleet.routing, r = s.fleet && s.fleet.routing
  if (!asked || !r || asked.busy !== true || (r.phase !== "success" && r.phase !== "failed")) return null
  var ok = r.phase === "success", peer = normalizeAddress(ok ? r.peer : asked.peer), retain = normalizeAddress(r.retain)
  var result = ROUTE_REQUESTING_PHASES.indexOf(asked.phase) >= 0
    ? (ok ? (peer && retain === peer ? "joined_alongside" : "joined") : r.error === "peer_busy" ? "peer_busy" : r.error === "control_unavailable" ? "peer_unavailable" : "join_failed")
    : (ok ? (s.localAddress && retain === normalizeAddress(s.localAddress) ? "admitted_alongside" : "admitted") : "admit_failed")
  return { atMs: 0, result: result, peer: peer, retain: retain }
}
function backgroundJoin(s) {
  if (s.ownershipIntent === "claim") return false
  var c = s.controlConnection || {}
  return routeRequesting(s.fleet && s.fleet.routing) || (!c.recovering && controlOpening(c))
}
function acquiringPlayback(s) {
  var claiming = s.ownershipIntent === "claim"
  if (routeRequesting(s.fleet && s.fleet.routing) && (claiming || s.wantOmarchySeat === true)) return true
  return claiming && (LIFECYCLE_ACQUIRING_STATES.indexOf((s.connectionLifecycle || {}).state) >= 0 || (s.nativeHandoff || {}).connecting === true)
}

function intOr(v, fb) { var n = parseInt(v, 10); return isFinite(n) ? n : fb }
function boolOr(v, fb) { return v === undefined ? fb : v === true }
function cleanText(v, maxLen) { return String(v || "").replace(/[\x00-\x1f\x7f]/g, " ").slice(0, maxLen || 128) }
function stateRoot(xdgState, home) {
  var x = String(xdgState || "").trim()
  if (x && x.charAt(0) === "/") return x.replace(/\/+$/, "")
  var h = String(home || "").trim()
  return h && h.charAt(0) === "/" ? h.replace(/\/+$/, "") + "/.local/state" : ""
}
function podFrom(raw) {
  var p = defaultPod()
  if (!raw || typeof raw !== "object" || raw.available !== true) return p
  return { level: intOr(raw.level, LEVEL_UNKNOWN), charging: raw.charging === true, inEar: raw.in_ear === true, inCase: raw.in_case === true, outOfCase: raw.in_case === false }
}
function accessoriesList(raw) {
  if (!Array.isArray(raw)) return []
  var out = []
  for (var i = 0; i < raw.length; i++) {
    var e = raw[i], addr = e && typeof e === "object" ? normalizeAddress(e.address) : ""
    if (!/^([0-9A-F]{2}:){5}[0-9A-F]{2}$/.test(addr)) continue
    var c = podFrom(e["case"])
    out.push({
      address: addr, deviceName: cleanText(e.device_name, 128), modelName: cleanText(e.model_name, 128),
      isHeadset: e.is_headset === true || [7, 8, 12].indexOf(e.model_int) >= 0,
      lastAdvertisementMs: Number(e.last_advertisement_ms || 0),
      headsetWorn: e.headset && e.headset.available === true && typeof e.headset.worn === "boolean" ? e.headset.worn : null,
      selected: e.selected === true, keysReady: e.keys_ready === true, lidState: intOr(e.lid_state, LID_UNKNOWN),
      left: podFrom(e.left), right: podFrom(e.right), caseBattery: { level: c.level, charging: c.charging }
    })
  }
  return out
}
function selectedAccessoryAddress(accessories) {
  var sel = (accessories || []).find(function (e) { return e.selected })
  return sel ? sel.address : ""
}
function nearbyAccessory(accessories, nowMs) {
  var pri = function (e) { return e.isHeadset ? 1 : e.lidState === LID_OPEN ? 0 : 2 }
  var list = (accessories || []).filter(function (e) {
    if (e.selected) return false
    return e.isHeadset ? e.lastAdvertisementMs > 0 && Math.max(0, Number(nowMs) - e.lastAdvertisementMs) < TELEMETRY_EXPIRY_MS
      : e.lidState === LID_OPEN || e.lidState === LID_CLOSED
  }).sort(function (a, b) { return pri(a) - pri(b) || a.address.localeCompare(b.address) })
  if (!list.length) return null
  var e = list[0], lOut = e.left.inEar || e.left.outOfCase, rOut = e.right.inEar || e.right.outOfCase
  return {
    address: e.address, label: e.modelName || e.deviceName || "AirPods", isHeadset: e.isHeadset, headsetWorn: e.headsetWorn,
    caseState: e.isHeadset ? "" : e.lidState === LID_CLOSED ? "closed" : lOut && rOut ? "open-empty" : lOut ? "open-right" : rOut ? "open-left" : "open"
  }
}

function parseStatus(raw) {
  var s = defaultStatus(), text = String(raw || "").trim(), p
  if (!text) { s.lastError = "The FleetPods status file is empty"; return s }
  try { p = JSON.parse(text) } catch (e) { s.lastError = "Could not read the FleetPods status file"; return s }
  if (!p || typeof p !== "object" || p.schema_version === undefined) { s.lastError = "The FleetPods status file carried no schema_version"; return s }
  s.schemaVersion = intOr(p.schema_version, 0)
  if (s.schemaVersion > SUPPORTED_SCHEMA) {
    s.schemaTooNew = true; s.lastError = "FleetPods speaks status schema " + s.schemaVersion + ", this panel reads " + SUPPORTED_SCHEMA; return s
  }
  var owner = p.audio_owner || {}, vol = p.pods_volume || {}, outcome = p.fleet_outcome
  var caseRaw = podFrom(p["case"]), headsetRaw = podFrom(p.headset)
  var fleet = p.fleet && typeof p.fleet === "object" ? Object.assign({}, p.fleet, {
    peer_name: cleanText(p.fleet.peer_name, 128),
    error: cleanText(p.fleet.error, 256)
  }) : { phase: "idle" }
  Object.assign(s, {
    ok: true, connected: p.connected === true, earReported: p.ear_reported !== false,
    controlConnection: p.control_connection || null, connectionLifecycle: p.connection_lifecycle || null,
    reportedOwnership: [0, 1].indexOf(p.reported_ownership) >= 0 ? p.reported_ownership : -1,
    audioSourceLocal: [0, 1].indexOf(p.audio_source_local) >= 0 ? p.audio_source_local : -1,
    audioSourceType: [0, 1, 2].indexOf(p.audio_source_type) >= 0 ? p.audio_source_type : -1,
    audioOwner: { holder: ["local", "remote"].indexOf(owner.holder) >= 0 ? owner.holder : "", playing: owner.playing === true },
    audioTransportActive: p.audio_transport_active === true, volume: { percent: intOr(vol.percent, -1), adjustedMs: Number(vol.adjusted_ms) || 0 },
    remotePlaying: p.remote_playing === true, nativeHandoff: p.native_handoff && p.native_handoff.enabled === true ? p.native_handoff : null,
    ownershipIntent: String(p.ownership_intent || "none"), sourceUpdated: Number(p.source_updated_ms || 0),
    peerListUpdated: Number(p.peer_list_updated_ms || 0), deviceName: cleanText(p.device_name, 128),
    modelName: cleanText(p.model_name, 128), modelInt: intOr(p.model_int, -1), isProSeries: p.is_pro_series === true,
    isHeadset: p.is_headset === true, supportsNoiseOff: p.supports_noise_off !== false,
    supportsNoiseControl: boolOr(p.supports_noise_control, true), supportsAdaptive: boolOr(p.supports_adaptive, p.is_pro_series === true),
    noiseMode: intOr(p.noise_mode, NOISE_UNKNOWN), earDetectionBehavior: intOr(p.ear_detection_behavior, EAR_PAUSE_ONE_OUT),
    lidState: intOr(p.lid_state, LID_UNKNOWN), bleConnectionState: intOr(p.ble_connection_state, 255),
    bleElsewhereConnected: typeof p.ble_elsewhere_connected === "boolean" ? p.ble_elsewhere_connected : null,
    bleElsewherePlaying: typeof p.ble_elsewhere_playing === "boolean" ? p.ble_elsewhere_playing : null,
    caseConfirmedDocked: p.case_confirmed_docked === true,
    waitingForPlayback: p.waiting_for_playback === true, lastAdvertisementMs: Number(p.last_advertisement_ms || 0),
    connectedPeers: addressList(p.connected_peers), localAddress: normalizeAddress(p.local_address),
    localName: cleanText(p.local_name, 128), remoteSourceAddress: normalizeAddress(p.remote_source_address),
    rosterAudioOwner: normalizeAddress(p.roster_audio_owner), pairingKeysReady: boolOr(p.pairing_keys_ready, true),
    bluetoothPaired: boolOr(p.bluetooth_paired, true), bluetoothBonded: typeof p.bluetooth_bonded === "boolean" ? p.bluetooth_bonded : null,
    bluetoothConfig: {
      bleAdvertisingBlocked: !!(p.bluetooth_config && p.bluetooth_config.ble_advertising_blocked === true),
      privacyMode: p.bluetooth_config && typeof p.bluetooth_config.privacy_mode === "string" ? cleanText(p.bluetooth_config.privacy_mode, 32) : "",
      appleVendorId: p.bluetooth_config && typeof p.bluetooth_config.apple_vendor_id === "boolean" ? p.bluetooth_config.apple_vendor_id : null
    },
    pairingMode: p.pairing_mode === true, pairingCandidates: intOr(p.pairing_candidates, 0),
    bluezConnected: p.bluez_connected === true, wantOmarchySeat: p.want_omarchy_seat === true, holdingOmarchySeat: p.holding_omarchy_seat === true,
    fleet: fleet, fleetWaitingForKeyring: fleet.waiting_for_keyring === true,
    fleetRevalidating: fleet.revalidating === true,
    fleetLegacyUpgrade: fleet.legacy_upgrade === true,
    fleetLegacyMembers: addressList(fleet.legacy_members),
    fleetOutcome: outcome && typeof outcome === "object" && outcome.at_ms > 0 && outcome.result
      ? { atMs: outcome.at_ms, result: String(outcome.result), peer: normalizeAddress(outcome.peer), retain: normalizeAddress(outcome.retain) } : null,
    devices: devicesMap(p.devices), accessories: accessoriesList(p.accessories),
    left: podFrom(p.left), right: podFrom(p.right), caseBattery: { level: caseRaw.level, charging: caseRaw.charging },
    headset: { level: headsetRaw.level, charging: headsetRaw.charging, worn: p.headset && typeof p.headset.worn === "boolean" ? p.headset.worn : null }
  })
  s.caseLidState = intOr(p.last_known_lid_state, s.lidState)
  s.lidUpdatedMs = Number(p.lid_updated_ms === undefined ? s.lastAdvertisementMs : p.lid_updated_ms)
  return s
}

function availableModes(has, hasOff, hasAdapt) { return has ? (hasOff ? [NOISE_OFF] : []).concat([NOISE_TRANSPARENCY], hasAdapt ? [NOISE_ADAPTIVE] : [], [NOISE_ANC]) : [] }
function noiseModeName(m) { return ["Off", "Noise Cancellation", "Transparency", "Adaptive"][m] || "Unknown" }
function noiseModeVerb(m) { return ["noise:off", "noise:anc", "noise:transparency", "noise:adaptive"][m] || "" }

function telemetryUnavailable(connected, lastMs, nowMs) {
  var last = Number(lastMs || 0), now = Number(nowMs || 0)
  return last > 0 && !connected && now > 0 && now - last >= TELEMETRY_EXPIRY_MS
}
function displayedBatteryLevel(level, reachable, connected, lastMs, nowMs) {
  return !reachable || telemetryUnavailable(connected, lastMs, nowMs) ? LEVEL_UNKNOWN : level
}
function confirmedInCase(lid, left, right) {
  return lid === LID_CLOSED && !!left && !!right && !left.inEar && !right.inEar && !!((left.charging || left.inCase) && (right.charging || right.inCase))
}
function caseDocked(s, lid) { return s.caseConfirmedDocked === true || confirmedInCase(lid, s.left, s.right) }
function podsInClosedCase(s) {
  var l = s.left || {}, r = s.right || {}
  var lid = s.iconLidState !== undefined ? s.iconLidState : s.caseLidState !== undefined && s.caseLidState !== LID_UNKNOWN ? s.caseLidState : s.lidState
  return !s.isHeadset && lid === LID_CLOSED && !l.inEar && !r.inEar && caseDocked(s, lid)
}
function elsewhereDevice(pods) {
  var addr = normalizeAddress(pods.remoteSourceAddress), peer = addr && pods.devices && pods.devices[addr]
  return peer && peer.kind === "apple" ? peer.label || "" : ""
}
function connectionElsewhere(connected, bleState, lastMs, nowMs, discMs, bluez, projected) {
  var last = Number(lastMs || 0), age = Number(nowMs || 0) - last
  var linked = typeof projected === "boolean" ? projected : [4, 5, 6, 7, 9, 13].indexOf(bleState) !== -1
  return !connected && !bluez && last > 0 && last > Number(discMs || 0) && age >= 0 && age < 20000 && linked
}
function budsOut(lid, left, right, lastMs, nowMs, connected, nearbyMs, caseBat) {
  left = left || defaultPod(); right = right || defaultPod()
  if (left.inEar || right.inEar) return true
  if (lid === LID_CLOSED || (caseBat && caseBat.level !== LEVEL_UNKNOWN && left.charging && right.charging)) return false
  var last = Number(lastMs || 0), now = Number(nowMs || 0)
  return !!connected || (last > 0 && now > 0 && now - last < (nearbyMs || 20000) && lid === LID_OPEN)
}
function rememberPodPlacement(pod, prev) {
  if (pod && (pod.inEar || pod.outOfCase === true)) return false
  if (pod && pod.inCase === true) return true
  return prev === true || prev === false ? prev : null
}
function casePlacementKnown(s) {
  var lid = s.iconLidState === undefined ? s.caseLidState : s.iconLidState
  return s.isHeadset || lid === LID_OPEN || lid === LID_CLOSED || [s.left, s.right].some(function (p) { return p && (p.inEar || p.inCase || p.outOfCase) })
}
function caseIconState(isHeadset, lid, left, right, prev, hadInEar, lastMs, nowMs, nearbyMs, connected, earReported, unpaired, remembered) {
  left = left || defaultPod(); right = right || defaultPod()
  if (isHeadset) return ""
  if ((unpaired === true && lid === LID_UNKNOWN) || (connected === false && Number(lastMs) === 0) || telemetryUnavailable(connected, lastMs, nowMs)) return "closed"
  var lOut = rememberPodPlacement(left, remembered && remembered.left) === false
  var rOut = rememberPodPlacement(right, remembered && remembered.right) === false
  if (!remembered && earReported === false && !left.outOfCase && !right.outOfCase && !left.inCase && !right.inCase) return prev
  var last = Number(lastMs || 0), now = Number(nowMs || 0), stale = now > 0 && last > 0 && now - last >= (nearbyMs || 20000)
  if (stale && ((!lOut && !rOut) || (!connected && (left.charging || right.charging)))) return "closed"
  if (lOut && rOut) return ""
  if (lOut) return "open-right"
  if (rOut) return "open-left"
  if (lid === LID_CLOSED) return "closed"
  return lid === LID_OPEN || ["open", "open-left", "open-right", "open-empty"].indexOf(prev) >= 0 || hadInEar ? "open" : "closed"
}

function normalizeAddress(v) { return String(v || "").replace(/-/g, ":").toUpperCase() }
function addressList(v) { return v && v.length ? Array.prototype.map.call(v, normalizeAddress) : [] }
function devicesMap(list) {
  var map = {}
  if (!list) return map
  var entries = Array.isArray(list) ? list.map(function (it) { return [it && it.address, it] })
    : Object.keys(list).map(function (k) { return [list[k] && list[k].address || k, list[k]] })
  for (var i = 0; i < entries.length; i++) {
    var row = entries[i][1] || {}, id = normalizeAddress(entries[i][0])
    if (!id) continue
    var out = { label: cleanText(row.label, 128) || id, kind: row.kind || "unknown" }
    if (row.model) out.model = row.model
    if (row.discovered === true) out.discovered = true
    if (typeof row.fleet_enrolled === "boolean") out.fleetEnrolled = row.fleet_enrolled
    if (typeof row.nearby === "boolean") out.nearby = row.nearby
    map[id] = out
  }
  return map
}
function hostLabel(name) { return String(name || "").trim() || "Omarchy" }
function peerInfo(address, localAddress, localName, extraNames) {
  var id = normalizeAddress(address), names = extraNames || {}
  if (id && id === normalizeAddress(localAddress)) return { address: id, label: hostLabel(localName), kind: "omarchy" }
  if (!names[id]) return { address: id, label: "Unknown", kind: "unknown" }
  var d = names[id], peer = { address: id, label: d.label || id, kind: d.kind || "unknown" }
  if (d.discovered === true) peer.discovered = true
  if (typeof d.fleetEnrolled === "boolean") peer.fleetEnrolled = d.fleetEnrolled
  if (typeof d.nearby === "boolean") peer.nearby = d.nearby
  return peer
}
function isKnownApplePeer(address, names) {
  var id = normalizeAddress(address), d = id && names && names[id]
  if (!d || d.kind !== "apple") return false
  var label = String(d.label || "").trim()
  return !!d.model || (!!label && label !== "Unknown" && label !== "Apple device" && normalizeAddress(label) !== id)
}
function applePadDevices(peers, names, remoteAddr) {
  peers = peers || []
  var src = normalizeAddress(remoteAddr)
  var addr = isKnownApplePeer(src, names) && peers.indexOf(src) !== -1 ? src
    : normalizeAddress(peers.find(function (p) { return isKnownApplePeer(p, names) })) || (src && isKnownApplePeer(src, names) ? src : "")
  if (!addr) return []
  var d = peerInfo(addr, "", "", names); d.onAcl = peers.indexOf(addr) !== -1
  return [d]
}
function availableDevices(kind, peers, names, localAddr, remoteAddr, localOnAcl, legacyMembers) {
  var seated = {}, local = normalizeAddress(localAddr), seen = {}, roster = []
  var legacy = legacyMembers || []
  peers = peers || []
  if (local && (kind !== "omarchy" || localOnAcl !== false)) seated[local] = true
  if (kind === "omarchy") peers.forEach(function (a) { var p = peerInfo(a, local, "", names); if (p.kind === "omarchy" && !p.discovered) seated[p.address] = true })
  else applePadDevices(peers, names, remoteAddr).forEach(function (d) { seated[d.address] = true })
  for (var k in names || {}) { var id = normalizeAddress(k); if (id && !seen[id]) { seen[id] = true; roster.push(peerInfo(id, "", "", names)) } }
  return roster.filter(function (d) {
    if (d.kind !== kind || seated[d.address]) return false
    if (kind === "omarchy" && d.discovered && d.nearby === false && peers.indexOf(d.address) === -1) return false
    var label = String(d.label || "").trim()
    return kind !== "apple" || (!!label && label !== "Apple device" && label !== "Unknown" && normalizeAddress(label) !== d.address)
  }).sort(function (a, b) {
    if (kind === "omarchy" && legacy.length) {
      var la = legacy.indexOf(a.address) >= 0 ? 1 : 0, lb = legacy.indexOf(b.address) >= 0 ? 1 : 0
      if (lb !== la) return lb - la
    }
    return (Number(!!b.discovered) - Number(!!a.discovered)) || (kind === "apple" ? Number(!!names[b.address].model) - Number(!!names[a.address].model) : 0)
  })
}
function seatOccupants(peers, localAddr, localName, extraNames, linuxOnAcl, remoteAddr) {
  peers = peers || []
  var local = normalizeAddress(localAddr), names = Object.assign({}, extraNames || {}), omarchy = []
  if (local) names[local] = { label: hostLabel(localName), kind: "omarchy" }
  peers.forEach(function (a) { var p = peerInfo(a, local, localName, extraNames); p.onAcl = true; if (p.kind === "omarchy" && !p.discovered) omarchy.push(p) })
  if (local && linuxOnAcl !== false) {
    var existing = omarchy.find(function (d) { return d.address === local })
    if (existing) existing.onAcl = linuxOnAcl === true
    else { var self = peerInfo(local, local, localName, extraNames); self.onAcl = linuxOnAcl === true; omarchy.push(self) }
  }
  return { apple: applePadDevices(peers, names, remoteAddr), omarchy: omarchy }
}
function podsNearby(lastMs, lid, nowMs, nearbyMs) {
  var last = Number(lastMs || 0)
  return lid !== LID_CLOSED && last > 0 && (nowMs || Date.now()) - last < (nearbyMs || 20000)
}

function controlConnectionLabel(c, acc) {
  acc = acc || "AirPods"
  if (!c) return ""
  if (c.peer_reconnect) return "Trying to reconnect the Apple device..."
  var st = c.stage
  if (!st || st === "idle" || st === "ready") return ""
  if (st === "waiting") return "Waiting for the case to open or a bud to be removed."
  if (st === "interrupted") return "Disconnected. Waiting for activity or Play."
  if (st === "failed") return acc + " connection unavailable" + (c.reason ? " (" + c.reason + ")" : "") + ". Waiting for desktop activity."
  if (c.recovering || st === "retrying") return "Retrying connection" + (c.retry > 0 ? " (" + c.retry + " of " + c.retry_limit + ")" : "") + "..."
  return "Connecting to " + acc + "."
}
function connectionAttempt(c) {
  if (!c || c.peer_reconnect || !c.stage || ["idle", "ready", "waiting", "failed", "interrupted"].indexOf(c.stage) >= 0) return null
  var retrying = c.recovering || c.stage === "retrying"
  return { detail: retrying ? "(Retrying" + (c.retry > 0 ? " " + c.retry + " of " + c.retry_limit : "") + ")" : "" }
}
function connectingLine(detail, dots, connected, device, acc) {
  acc = acc || "AirPods"
  if (connected) return "Connecting to " + acc + "... Connected!"
  var marks = ".".repeat(dots)
  return "Connecting " + (device ? device + " " : "") + "to " + acc + (detail ? (marks + "   ").slice(0, 3) + " " + detail : marks)
}
function connectionLog(c, refreshing, caption, acc) {
  var progress = controlConnectionLabel(c), ready = c && c.stage === "ready" && !c.peer_reconnect
  var hidden = c && !c.peer_reconnect && ["waiting", "failed", "interrupted"].indexOf(c.stage) >= 0
  var connEv = accessoryEvent(ready ? { kind: "connected" } : progress && !hidden ? { kind: "connection", connection: c } : null, acc)
  var statEv = accessoryEvent(progress || refreshing || (ready && caption && caption.kind === "inCase") ? null : caption, acc)
  return { connection: statusText(connEv), connectionEvent: connEv, status: statusText(statEv), statusEvent: statEv }
}

function audioOwner(s) {
  var o = s.connected && s.audioOwner
  return o && o.holder ? o : transportPlaybackConfirmed(s) ? { holder: "local", playing: true } : o || { holder: "", playing: false }
}
function transportPlaybackConfirmed(s) {
  if (s.transportPlaybackConfirmed === true) return true
  var o = s.connected && s.audioOwner, a = s.nativeHandoff
  if (o && o.holder && !(o.holder === "local" && o.playing)) return false
  return !!(s.bluezConnected === true && s.audioTransportActive === true && a && a.audio_active === true && a.audio_output === "airpods" && a.yielded !== true && !podsDocked(s))
}
function podsDocked(s) {
  var l = s.left || {}, r = s.right || {}
  return !s.isHeadset && !l.inEar && !r.inEar && (s.caseConfirmedDocked === true || (l.inCase === true && r.inCase === true))
}
function playingOn(s, holder) { var o = audioOwner(s); return o.playing && o.holder === holder }
function confirmedLocalPlayback(s) { var a = s.nativeHandoff; return !!(a && a.audio_active && a.audio_output === "airpods" && playingOn(s, "local")) }
function audioRouteState(prev, s) {
  prev = prev || { initialized: false, output: "", audible: "", message: "", event: null }
  var shared = s.connected ? null : fleetRosterView(s), fleetSrc = shared && !shared.pending && shared.sourcePlaying ? shared.sourceAddress : ""
  if (fleetSrc && String(prev.audible || "").indexOf("remote:") !== 0)
    prev = Object.assign({}, prev, { initialized: true, audible: "remote:" + fleetSrc, guessed: false })
  var nat = s.nativeHandoff || {}, output = nat.audio_output || prev.output
  var remote = !!fleetSrc || playingOn(s, "remote"), addr = fleetSrc || normalizeAddress(s.remoteSourceAddress)
  if (remote && !addr && String(prev.audible || "").indexOf("remote:") === 0) addr = prev.audible.slice(7)
  var audible = remote ? "remote:" + addr
    : nat.audio_active === true && nat.audio_output === "airpods" && (nat.audio_state === "playing" || confirmedLocalPlayback(s)) ? "local:airpods" : ""
  if (!prev.initialized) return { initialized: !!(output || audible), output: output, audible: audible || (output ? "local:" + output : ""), guessed: !audible, message: "", event: null }
  var ev = prev.event || null
  if (audible && prev.guessed && remote) return { initialized: true, output: output, audible: audible, guessed: false, message: statusText(ev), event: ev }
  if (audible && audible !== prev.audible) {
    ev = null
    var local = normalizeAddress(s.localAddress), dev = local ? peerInfo(local, local, s.localName, s.devices).label : hostLabel(s.localName)
    if (remote) { var peer = s.devices && s.devices[addr]; ev = { kind: "audioTaken", device: peer && peer.label ? peer.label : "Apple device" } }
    else if (output === "airpods") ev = { kind: "audioTaken", device: dev }
  }
  return { initialized: true, output: output, audible: audible || prev.audible, guessed: prev.guessed && !audible, message: statusText(ev), event: ev }
}

function audioFailure(reason) { var m = String(reason || "").trim(); return ["ownership_changed", "playback_stopped", "playback_paused"].indexOf(m) >= 0 ? "" : m }
function audioFailureMessage(reason, connected, device) {
  var m = audioFailure(reason)
  var d = m === "profile_error:org.bluez.Error.InProgress" ? "audio connection is still busy"
    : m.indexOf("profile_error:") === 0 ? "audio connection failed" : m === "audio_profile_timeout" ? "audio connection timed out"
    : m === "audio_route_timeout" ? "audio output selection timed out" : m.indexOf("audio_operation_timeout:") === 0 ? "audio routing timed out"
    : m.indexOf("audio_operation_failed:") === 0 ? "audio routing failed" : m === "audio_timeout" ? "audio playback did not start" : ""
  return !d ? m : (connected ? (device || "AirPods") + " connected; " + d : d.charAt(0).toUpperCase() + d.slice(1)) + "."
}
function idleAudioReady(s) {
  var a = s.nativeHandoff
  return !!(s.connected === true && s.controlConnection && s.controlConnection.stage === "ready" && a && a.audio_output === "airpods"
    && !a.connecting && !audioFailure(a.failure) && (s.reportedOwnership === -1 || s.reportedOwnership === 1)
    && s.sourceUpdated > 0 && s.audioSourceLocal === 1 && s.audioSourceType === 0 && (s.left.inEar || s.right.inEar))
}
function localAudio(state, failure, worn, confirmed, device, idleReady) {
  if (confirmed && !audioFailure(failure)) return { text: playingLabel(device, "Omarchy"), fleet: true }
  if (!state || state === "ready") return { text: fleetLabel("Omarchy", device), fleet: true }
  if (state === "playing") return { text: playingLabel(device, "Omarchy"), fleet: true }
  if (audioFailure(failure)) return { text: "Audio needs attention", fleet: false }
  if (state === "unavailable" && idleReady) return { text: fleetLabel("Omarchy", device), fleet: true }
  if (state === "unavailable" && worn === false) return { text: "Connected", fleet: false }
  return state === "remote" ? { text: fleetLabel("Omarchy", device), fleet: true }
    : { text: ({ routing: "Routing audio", starting: "Starting audio", profile_missing: "Preparing audio", output_elsewhere: "Another output selected" })[state] || "Audio unavailable", fleet: false }
}

function remoteOmarchyAudio(s) {
  if (!playingOn(s, "remote")) return false
  var addr = normalizeAddress(s.remoteSourceAddress) || normalizeAddress(s.rosterAudioOwner)
  var peer = addr && s.devices && s.devices[addr]
  return !!peer && peer.kind === "omarchy"
}
function rosterOwnerOfKind(s, kind) {
  if (!s.connected || audioOwner(s).playing) return ""
  var owner = normalizeAddress(s.rosterAudioOwner)
  if (!owner) return ""
  if (owner === normalizeAddress(s.localAddress)) return kind === "omarchy" ? owner : ""
  var peer = s.devices && s.devices[owner]
  return peer && peer.kind === kind ? owner : ""
}
function appleOwnsAudio(s) {
  if (!s.connected || remoteOmarchyAudio(s)) return false
  var o = audioOwner(s)
  return o.playing ? o.holder !== "local" : o.holder === "remote" && !rosterOwnerOfKind(s, "omarchy")
}
function elideError(text) { var v = String(text || "").replace(/\s+/g, " ").trim(); return v.length > MAX_ERROR_CHARS ? v.substring(0, ELIDED_ERROR_CHARS) + "…" : v }
function localSeatConnected(s) { var c = s.controlConnection || {}; return transportPlaybackConfirmed(s) || (s.connected === true && (!c.stage || c.stage === "ready")) }
function bluetoothSetupPending(s) { var c = s.controlConnection; return s.bluezConnected === true && (!c || !c.stage || controlOpening(c)) }
function joinReleased(s) {
  var r = s.fleet && s.fleet.routing
  if (!r) return false
  if (r.phase === "connecting" || r.phase === "waiting_completion") return true
  if (r.phase !== "waiting_admission" || !r.peer) return false
  var roster = s.fleet.roster, src = roster ? normalizeAddress(roster.audio_source) : ""
  var peers = roster && roster.peers ? addressList(roster.peers) : []
  if (!peers.length) return true
  return peers.length >= 2 && !!src && src !== normalizeAddress(r.peer)
}

function connectionPresentation(s, prev, nowMs) {
  prev = prev || {}
  var rem = prev.lastKnown && nowMs - prev.lastKnown.seenMs < 120000 ? prev.lastKnown : null
  var docked = caseDocked(s, s.caseLidState)
  if (docked) rem = null
  var directRoster = s.connected && s.peerListUpdated > 0
  var rosterUnknown = !directRoster && (prev.rosterUnknown === true || (!s.connected && !!prev.lastKnown))
  var shared = !docked && !directRoster ? fleetRosterView(s) : null
  var observingFleet = shared && !s.connected && !bluetoothSetupPending(s) && !joinReleased(s)
  if (shared) rem = { fromFleet: true, unconfirmed: true, seenMs: nowMs, seats: shared.seats, linuxHeld: false, label: shared.sourceLabel || shared.reporterLabel }
  if (rem && rem.fromFleet && directRoster) rem = null
  var lastAudio = prev.lastAudio || null
  if (shared && !shared.pending) lastAudio = { appleOwnsAudio: shared.appleOwnsAudio, sourceAddress: shared.sourceAddress, playing: shared.sourcePlaying, seenMs: nowMs }
  var holder = audioOwner(s).holder, owner = holder === "local" ? 1 : holder === "remote" ? 0 : -1
  var rosterLaptop = owner === 0 && !appleOwnsAudio(s) && !remoteOmarchyAudio(s) ? rosterOwnerOfKind(s, "omarchy") : ""
  var ownerAddr = owner === 1 ? normalizeAddress(s.localAddress) : rosterLaptop || normalizeAddress(s.remoteSourceAddress)
  if (owner === 0 || owner === 1) lastAudio = { appleOwnsAudio: owner === 0 && appleOwnsAudio(s), seenMs: nowMs, sourceAddress: ownerAddr, playing: audioOwner(s).playing }
  if (owner === -1 && directRoster && lastAudio && !(s.connectedPeers || []).some(function (a) { return normalizeAddress(a) === lastAudio.sourceAddress })) lastAudio = null
  var audio = owner === -1 && lastAudio && nowMs - lastAudio.seenMs < AUDIO_CARRY_MS ? lastAudio : null
  if ((owner === 0 || owner === 1) && !docked && !(rem && rem.fromFleet)) {
    var seats = seatOccupants(s.connectedPeers, s.localAddress, s.localName, s.devices, s.connected, s.remoteSourceAddress)
    var remOm = remoteOmarchyAudio(s), om = owner === 1 || remOm || !!rosterLaptop, active = om ? seats.omarchy : seats.apple
    rem = {
      linuxHeld: om, seenMs: nowMs, seats: seats, appleOwnsAudio: owner === 0 && !om, sourceAddress: ownerAddr, playing: audioOwner(s).playing,
      label: remOm || rosterLaptop ? peerInfo(rosterLaptop || s.remoteSourceAddress, s.localAddress, s.localName, s.devices).label
        : active.length ? active[0].label : om ? "Omarchy" : "Apple device"
    }
  }
  var r = s.fleet && s.fleet.routing
  if (rem && rem.fromFleet) {
    var joining = s.connected || bluetoothSetupPending(s) || controlOpening(s.controlConnection || {}) || (r && r.busy)
    var leftMs = Math.max(0, 30000 - (nowMs - rem.seenMs))
    var prov = !observingFleet && joining && leftMs > 0 ? Object.assign({}, rem) : null
    if (prov && (s.connected || bluetoothSetupPending(s) || joinReleased(s) || (r && r.phase === "success"))) {
      var helper = r && r.peer ? normalizeAddress(r.peer) : "", kept = r && r.retain ? normalizeAddress(r.retain) : ""
      var stays = function (d) { var a = normalizeAddress(d.address); return kept ? a === kept : a !== helper }
      prov.seats = { apple: kept ? rem.seats.apple.filter(stays) : rem.seats.apple,
        omarchy: helper || kept ? rem.seats.omarchy.filter(stays) : (!!r && !r.busy && r.phase === "idle") ? rem.seats.omarchy : [] }
      prov.localWaiting = true
    }
    return { waiting: !!prov, startedMs: rem.seenMs, remainingMs: prov ? leftMs : 0, refreshing: !!prov,
      lastKnown: leftMs > 0 ? rem : null, snapshot: prov, lastAudio: lastAudio, audio: audio, rosterUnknown: rosterUnknown }
  }
  var handing = (r && (r.busy || (r.phase === "success" && prev.snapshot && prev.snapshot.handover))) || (s.controlConnection && s.controlConnection.peer_reconnect)
  if (rem && !rem.fromFleet && handing && !s.connected && nowMs - rem.seenMs < 30000) {
    var ho = Object.assign({}, rem, {
      handover: true, linuxHeld: false, peerAddress: r && r.peer ? normalizeAddress(r.peer) : "",
      peerLabel: r && r.peer ? peerInfo(r.peer, s.localAddress, s.localName, s.devices).label : "",
      seats: { apple: rem.seats.apple, omarchy: rem.seats.omarchy.filter(function (d) { return normalizeAddress(d.address) !== normalizeAddress(s.localAddress) }) }
    })
    return { waiting: false, startedMs: rem.seenMs, remainingMs: 30000 - (nowMs - rem.seenMs), refreshing: true, lastKnown: rem, snapshot: ho, lastAudio: lastAudio, audio: audio, rosterUnknown: rosterUnknown }
  }
  var waiting = s.connected && owner !== 0 && owner !== 1 && !s.wantOmarchySeat && !s.holdingOmarchySeat && !docked
  var startedMs = waiting && prev.waiting ? prev.startedMs : nowMs, remainingMs = waiting ? Math.max(0, 5000 - (nowMs - startedMs)) : 0
  var snap = remainingMs > 0 ? rem : null
  if (snap && (s.connected || s.bluezConnected))
    snap = Object.assign({}, snap, { seats: seatOccupants(s.connectedPeers, s.localAddress, s.localName, s.devices, true, s.remoteSourceAddress) })
  return { waiting: waiting, startedMs: startedMs, remainingMs: remainingMs, refreshing: remainingMs > 0, lastKnown: rem, snapshot: snap, lastAudio: lastAudio, audio: audio, rosterUnknown: rosterUnknown }
}

function fleetRosterView(s) {
  var roster = s.fleet && s.fleet.roster
  if (!roster || !roster.reporter || !roster.peers || !roster.peers.length) return null
  var peers = addressList(roster.peers), local = normalizeAddress(s.localAddress)
  if (peers.length > 2 || peers.indexOf(normalizeAddress(roster.reporter)) < 0 || peers.indexOf(local) >= 0) return null
  var names = Object.assign({}, s.devices || {})
  if (local) names[local] = { label: hostLabel(s.localName), kind: "omarchy", nearby: true }
  var src = !roster.pending && peers.indexOf(normalizeAddress(roster.audio_source)) >= 0 ? normalizeAddress(roster.audio_source) : ""
  var sp = src ? peerInfo(src, local, s.localName, names) : null
  return {
    seats: seatOccupants(peers, "", "", names, false, src), availableApple: availableDevices("apple", peers, names, "", src),
    availableOmarchy: availableDevices("omarchy", peers, names, "", src), appleOwnsAudio: !!sp && sp.kind === "apple",
    omarchyOwnsAudio: !!sp && sp.kind === "omarchy", sourceAddress: src, sourceLabel: sp ? sp.label : "",
    sourcePlaying: !!sp && roster.audio_idle !== true && !podsDocked(s),
    reporterLabel: peerInfo(roster.reporter, local, s.localName, names).label, pending: roster.pending === true
  }
}

function seatAudioOwner(s, fleet, prev, carried) {
  var docked = podsDocked(s)
  var mk = function (src, apple, addr, playing) { return { from: src, apple: !!apple, omarchy: !apple && !!addr, address: addr || "", playing: playing === true && !docked } }
  if (fleet && !fleet.pending) return mk("fleet", fleet.appleOwnsAudio, fleet.sourceAddress, fleet.sourcePlaying)
  if (prev && prev.handover) return mk("handover", prev.appleOwnsAudio, prev.sourceAddress, prev.playing)
  if (carried) return mk("carried", carried.appleOwnsAudio, carried.sourceAddress, carried.playing)
  var omO = rosterOwnerOfKind(s, "omarchy"), apO = rosterOwnerOfKind(s, "apple"), apA = appleOwnsAudio(s)
  var omA = !!(s.audioHere || s.remoteOmarchyAudio || omO || (s.idleAudioReady && !apA))
  var addr = s.localPlaybackConfirmed ? s.localAddress : apO || (s.remoteOmarchyAudio ? (normalizeAddress(s.remoteSourceAddress) || normalizeAddress(s.rosterAudioOwner)) : apA ? s.remoteSourceAddress : omO || (omA ? s.localAddress : ""))
  var remPlay = s.remotePlaying === true && (!!apO || (!!omO && omO !== normalizeAddress(s.localAddress)))
  return { from: "live", apple: !!apO || apA, omarchy: omA, address: addr || "", playing: !docked && (audioOwner(s).playing === true || remPlay) }
}

function seatPresentation(s, taking, held, holdForRoster, handedOverAddress) {
  var conn = s.connectionPresentation || {}, caseClosed = podsInClosedCase(s), docked = podsDocked(s) || caseClosed
  var local = normalizeAddress(s.localAddress), localConn = s.daemonReachable && localSeatConnected(s) && !holdForRoster
  var r = s.fleet && s.fleet.routing, handedOver = normalizeAddress(handedOverAddress)
  var giving = !!(r && r.peer && normalizeAddress(r.retain) !== local && (
    (r.busy && (r.phase === "admitting" || r.phase === "waiting_connection"))
    || (!localConn && handedOver && handedOver === normalizeAddress(r.peer))
  ))
  var localYielding = !!(giving && r.phase === "waiting_connection" && normalizeAddress(r.retain) && normalizeAddress(r.retain) !== local)
  var localSeated = localConn && !localYielding
  var fleet = s.daemonReachable && !s.connected && !bluetoothSetupPending(s) && !joinReleased(s) ? fleetRosterView(s) : null
  var refreshing = !!(s.daemonReachable && !transportPlaybackConfirmed(s) && conn.refreshing
    && ((!taking && !s.connecting) || (conn.snapshot && conn.snapshot.unconfirmed) || (s.controlConnection && s.controlConnection.peer_reconnect)))
  var prev = refreshing ? conn.snapshot : null
  var seatMap = seatOccupants(s.connectedPeers, s.localAddress, s.localName, s.devices, localConn, s.remoteSourceAddress)
  if (!localSeated) seatMap.omarchy = seatMap.omarchy.filter(function (d) { return d.address !== local })
  var seats = fleet ? fleet.seats : prev ? prev.seats : seatMap
  if (!localSeated) seats = { apple: seats.apple, omarchy: seats.omarchy.filter(function (d) { return d.address !== local }) }
  var rawHandover = !giving && (localSeated || !!fleet) && r && !r.busy && r.handover && r.handover.outgoing && r.handover.incoming
    ? { outgoing: normalizeAddress(r.handover.outgoing), incoming: normalizeAddress(r.handover.incoming) } : null
  var peerHandover = rawHandover && !seats.omarchy.some(function (d) { return d.address === rawHandover.incoming }) ? rawHandover : null
  if (peerHandover) seats = { apple: seats.apple, omarchy: seats.omarchy.filter(function (d) { return d.address !== peerHandover.outgoing }) }
  var localWaiting = !!prev && !!prev.localWaiting
  var omO = s.daemonReachable ? rosterOwnerOfKind(s, "omarchy") : "", apO = s.daemonReachable ? rosterOwnerOfKind(s, "apple") : ""
  var ownerUnknown = audioOwner(s).holder !== "local" && !omO && !apO && !s.remoteOmarchyAudio && !appleOwnsAudio(s) && !taking
  var emptyOwner = { from: "", apple: false, omarchy: false, address: "", playing: false }
  var owner = s.daemonReachable ? seatAudioOwner(s, fleet, prev, conn.audio) : emptyOwner
  if (!localSeated && owner.address === local) owner = emptyOwner
  var directRoster = s.connected && s.peerListUpdated > 0
  var carriedApple = !fleet && !prev && owner.from === "carried" && owner.apple && !directRoster && conn.lastKnown
    ? conn.lastKnown.seats.apple.find(function (d) { return normalizeAddress(d.address) === owner.address }) : null
  if (carriedApple && !seats.apple.length) seats = { apple: [Object.assign({}, carriedApple)], omarchy: seats.omarchy }
  var remApple = conn.lastKnown && conn.lastKnown.seats.apple || []
  var appleSeatUnknown = !!s.daemonReachable && !transportPlaybackConfirmed(s) && !directRoster && (!localConn || conn.rosterUnknown) && !fleet
    && !(prev && (prev.handover || prev.fromFleet)) && !docked
    && (seats.apple.length > 0 || remApple.length > 0 || Object.keys(s.devices || {}).some(function (a) { return s.devices[a].kind === "apple" }))
  if (appleSeatUnknown) { seats = { apple: [], omarchy: seats.omarchy }; if (!owner.omarchy) owner = emptyOwner; carriedApple = null }
  var peer = carriedApple || (owner.address ? peerInfo(owner.address, s.localAddress, s.localName, s.devices) : { label: "", kind: "" })
  var seated = seats.apple.concat(seats.omarchy).map(function (d) { return d.address })
  var givingWaiting = giving && (!fleet || !fleet.seats.omarchy.some(function (d) { return d.address === normalizeAddress(r.peer) }))
  var switching = !!s.daemonReachable && (givingWaiting || !!peerHandover || (!(fleet && !fleet.pending) && (!!(fleet && fleet.pending)
    || !!(prev && (prev.handover || prev.unconfirmed)) || (!taking && backgroundJoin(s)))))
  var replacingOm = givingWaiting || !!peerHandover || !!(prev && prev.handover) || !!(fleet && fleet.pending && fleet.seats.omarchy.length)
    || !!(prev && prev.unconfirmed && conn.lastKnown && conn.lastKnown.seats
      && conn.lastKnown.seats.omarchy.filter(function (d) { return normalizeAddress(d.address) !== local }).length >= (!!r && !r.busy && r.phase === "idle" ? 2 : 1))
  var takingOver = (switching && replacingOm) || routeRequesting(r)
  var names = Object.assign({}, s.devices || {})
  if (appleSeatUnknown) remApple.forEach(function (d) { if (!names[d.address]) names[d.address] = { label: d.label, kind: "apple" } })
  if (local) names[local] = { label: hostLabel(s.localName), kind: "omarchy", nearby: true }
  var waiting = fleet && !peerHandover ? fleet.availableOmarchy.slice() : availableDevices("omarchy", seated, names, local, s.remoteSourceAddress, localSeated && !localWaiting, s.fleetLegacyMembers)
  if (!localSeated && local && !waiting.some(function (d) { return d.address === local })) waiting.push(peerInfo(local, local, s.localName, names))
  var c = s.controlConnection || {}, localAttempt = taking || controlOpening(c) || routeRequesting(r) || !!holdForRoster
  var incomingOmarchyAddress = giving ? normalizeAddress(r.peer)
    : peerHandover ? peerHandover.incoming
    : (prev && prev.handover && prev.peerAddress) ? prev.peerAddress
    : (routeRequesting(r) || localWaiting || backgroundJoin(s) || taking || controlOpening(c) || !!holdForRoster || (s.connected && !localSeated)) ? local
    : ""
  var attemptKind = caseClosed ? "none" : c.peer_reconnect ? "waiting"
    : !localSeated && !seats.omarchy.length ? (takingOver ? "switching" : localAttempt ? (c.recovering ? "reconnecting" : "connecting") : "none")
    : switching ? (replacingOm ? "switching" : "connecting")
    : (!localSeated && localAttempt) ? (c.recovering ? "reconnecting" : "connecting") : "none"
  var attemptLabel = { none: "", waiting: "Waiting…", switching: "Switching…", connecting: "Connecting…", reconnecting: "Reconnecting…" }[attemptKind]
  var availApple = fleet ? fleet.availableApple : availableDevices("apple", seated, names, s.localAddress, s.remoteSourceAddress)
  var appleOnAcl = seats.apple.some(function (d) { return d.onAcl === true })
  var omarchyHolding = localConn === true || !!fleet || !!(prev && (prev.handover || prev.fromFleet))
  var trayAvail = (appleOnAcl && (owner.apple || (!(owner.apple && owner.playing) && availApple.length > 0)))
    || (omarchyHolding && !appleOnAcl && seats.omarchy.some(function (d) { return d.onAcl === true }) && availApple.length > 0)
  var fSub = fleet && !fleet.pending ? (!fleet.omarchyOwnsAudio && !fleet.appleOwnsAudio ? "Connected nearby"
    : (fleet.sourcePlaying ? playingLabel : function (m, fl) { return fleetLabel(fl, m) })(fleet.sourceLabel, fleet.omarchyOwnsAudio ? "Omarchy" : "Apple")) : ""
  return {
    fleetView: fleet, previousConnection: prev, refreshingConnection: refreshing, seats: seats,
    ownershipUnknown: appleSeatUnknown || ownerUnknown, omarchyRosterOwner: omO,
    appleOwnsAudio: owner.apple, omarchyOwnsAudio: owner.omarchy, audioDeviceAddress: owner.address,
    audioPeer: peer, audioSubtitle: fleet && !fleet.pending ? fSub : seatAudioSubtitle(owner.omarchy, owner.apple, peer.label, peer.kind, owner.playing),
    switching: switching, incomingOmarchyAddress: incomingOmarchyAddress, attempt: { kind: attemptKind }, omarchyTransitionLabel: attemptLabel,
    appleSeatUnknown: appleSeatUnknown, appleTrayRemembered: appleSeatUnknown || (!localConn && !fleet && docked),
    availableApple: availApple, appleTrayAvailable: trayAvail, availableOmarchy: waiting,
    linuxHeld: !!(fleet ? fleet.omarchyOwnsAudio : prev ? prev.linuxHeld && seats.omarchy.length > 0 : (localConn && held) || s.remoteOmarchyAudio),
    viewOwnershipUnknown: appleSeatUnknown || (fleet ? !fleet.omarchyOwnsAudio && !fleet.appleOwnsAudio : prev ? !!prev.unconfirmed : ownerUnknown),
    connectedToOmarchy: !!localSeated && !localWaiting, audioPlaying: owner.playing
  }
}

function localConnectionLabel(s) {
  if (transportPlaybackConfirmed(s)) return ""
  var c = s.controlConnection || {}
  if (c.stage === "interrupted") return "Disconnected · waiting for activity or Play"
  if (s.connected || bluetoothSetupPending(s)) return c.stage && c.stage !== "ready" ? "This laptop is waiting for the AirPods to confirm" : ""
  if (caseDocked(s, s.caseLidState)) return "AirPods in case"
  if (c.recovering || c.stage === "retrying") return "This laptop is reconnecting"
  return controlOpening(c) ? "This laptop is connecting" : c.stage === "failed" ? "This laptop could not connect" : ""
}

function isPhone(label) { return String(label || "").toLowerCase().indexOf("phone") >= 0 }
function appleSeat(appleDevices, availableApple, activeAddress, reconnect, trayAvailable, remembered) {
  var devices = appleDevices.filter(function (d) { return d.onAcl === true })
  var waiting = trayAvailable === false && !remembered ? [] : appleDevices.filter(function (d) { return d.onAcl !== true }).concat(availableApple)
  var addr = normalizeAddress(activeAddress)
  return {
    devices: devices, waiting: waiting, showWaiting: waiting.length > 0, linkConnected: devices.length > 0,
    audioDeviceAddress: devices.some(function (d) { return normalizeAddress(d.address) === addr }) ? addr : devices.length === 1 ? normalizeAddress(devices[0].address) : "",
    actionLabel: remembered ? "" : reconnect.busy ? (!devices.length ? "Reconnecting…" : "") : !devices.length && reconnect.connected ? "Reconnect" : "",
    actionEnabled: !remembered && reconnect.connected && reconnect.enabled && !reconnect.busy
  }
}
function omarchySeat(omarchyDevices, availableOmarchy, activeAddress, connected, linuxHeld, ownershipUnknown) {
  return {
    devices: omarchyDevices.slice(), waiting: availableOmarchy, showWaiting: availableOmarchy.length > 0 || (!ownershipUnknown && linuxHeld),
    linkConnected: connected || omarchyDevices.some(function (d) { return d.onAcl === true }),
    audioDeviceAddress: normalizeAddress(activeAddress), actionLabel: "", actionEnabled: true
  }
}
function seatPairHold(hold, devices, busy) {
  var pair = devices.length === 2 ? devices.slice() : (!busy || hold.emptied) ? [] : hold.pair
  return { pair: pair, emptied: pair.length === 2 && !devices.length }
}
function seatedDevices(devices, hold, busy) {
  var pair = hold.pair
  var inPair = function (d) { return pair.some(function (p) { return normalizeAddress(p.address) === normalizeAddress(d.address) }) }
  if (!(busy && pair.length === 2 && (!devices.length || (!hold.emptied && devices.length === 1 && inPair(devices[0]))))) return devices
  return pair.map(function (d) {
    return devices.length === 1 && normalizeAddress(devices[0].address) === normalizeAddress(d.address) ? devices[0] : Object.assign({}, d, { onAcl: false, standIn: true })
  })
}
function orderSeatedPair(list, activeAddress, soloKey, prevPairOrder) {
  if (!list || list.length !== 2) return list || []
  var a = normalizeAddress(list[0].address), b = normalizeAddress(list[1].address)
  if (!a || !b || a === b) return list
  var byKey = {}; byKey[a] = list[0]; byKey[b] = list[1]
  // Keep the audio-owning/playing Omarchy device on the right across the fleet.
  var active = normalizeAddress(activeAddress)
  if (active === a) return [byKey[b], byKey[a]]
  if (active === b) return [byKey[a], byKey[b]]
  // When neither device owns audio (e.g. Apple owns audio), keep the current pair stable.
  if (prevPairOrder && prevPairOrder.length === 2) {
    var k0 = normalizeAddress(prevPairOrder[0]), k1 = normalizeAddress(prevPairOrder[1])
    if (byKey[k0] && byKey[k1]) return [byKey[k0], byKey[k1]]
  }
  // Keep a solo incumbent on the right so an incoming tray device lands on the left.
  var solo = normalizeAddress(soloKey)
  if (solo === a) return [byKey[b], byKey[a]]
  if (solo === b) return [byKey[a], byKey[b]]
  // Fleet-wide deterministic order on cold start when no Omarchy device owns audio.
  return a < b ? [byKey[a], byKey[b]] : [byKey[b], byKey[a]]
}
function trayDevices(waiting, departedAt) {
  var dep = function (d) { return departedAt[normalizeAddress(d.address || "")] || 0 }
  var ordered = waiting.slice().sort(function (a, b) { return dep(a) - dep(b) })
  return ordered.length > 2 ? [ordered[0], ordered[ordered.length - 1]] : ordered
}
function seatDeviceLit(device, seat, ownsAudio) {
  if (!device || device.onAcl === false || !ownsAudio) return false
  return seat.audioDeviceAddress !== "" ? normalizeAddress(device.address) === seat.audioDeviceAddress : seat.devices.length === 1
}

function statusLogDaemonState() {
  return {
    status: defaultStatus(), fleet: { phase: "idle" }, presentation: { refreshing: false, snapshot: null }, presentationUntil: 0,
    seat: seatPresentation(Object.assign(defaultStatus(), { connectionPresentation: { refreshing: false, snapshot: null } }), false, false),
    audioRoute: {}, joined: null, joinSuccess: null, joinedUntil: 0, pendingIntent: null, pendingUntil: 0, ownershipIntent: "none",
    wantOmarchySeat: false, nativeHandoff: false, connecting: false, connectionUpdatedMs: 0, connected: false,
    disconnectedMs: 0, connectedAtMs: 0, rosterHoldUntil: 0,
    seatHold: false, seatHoldUntil: 0, lastInEarMs: -1, iconLidState: LID_UNKNOWN,
    claimHold: false, claimSeen: false, linuxHeld: false, leaveAt: 0, seen: {}, switchFailed: null,
    connectionFailed: false, caseRecoveryQuiet: false, audioRecoveryPending: false, busyPeer: "", waitingForPeer: null,
    routeEnded: null, seatHandoff: false, handedOver: null, handedOverAddress: "", handedOverUntil: 0
  }
}
function statusLogState() {
  var s = Object.assign({
    rows: [], nextId: 1, previous: {}, errors: [], started: false, caption: null, description: "", subtitle: "",
    showSeats: false, guidanceVisible: true, taking: false,
    daemonReachable: false, statusLoaded: false, lastError: "", action: "", actionUntil: 0
  }, statusLogDaemonState())
  s.view = statusLogPods(s); return s
}
function clearPendingIntent(s) {
  s.pendingIntent = null; s.pendingUntil = 0
  s.ownershipIntent = s.status.ownershipIntent; s.wantOmarchySeat = s.status.wantOmarchySeat === true
}
function clearHandedOver(s) { s.handedOver = null; s.handedOverAddress = ""; s.handedOverUntil = 0 }

function statusLog(previous, event) {
  var s = Object.assign({}, previous || statusLogState()), now = event.t
  s.rows = s.rows.map(function (r) { return Object.assign({}, r) }); s.now = now; s.routeEnded = null
  if (s.handedOverUntil && now >= s.handedOverUntil) clearHandedOver(s)
  if (s.joinedUntil && now >= s.joinedUntil) { s.joined = null; s.joinedUntil = 0 }
  if (s.actionUntil && now >= s.actionUntil) { s.action = ""; s.actionUntil = 0 }
  if (s.pendingUntil && now >= s.pendingUntil) clearPendingIntent(s)
  if (s.seatHoldUntil && now >= s.seatHoldUntil) { if (!s.connected) s.seatHold = false; s.seatHoldUntil = 0 }
  if (s.presentationUntil && now >= s.presentationUntil) { s.presentation = Object.assign({}, s.presentation, { refreshing: false, snapshot: null, remainingMs: 0 }); s.presentationUntil = 0 }
  if (s.presentation.audio && now >= s.presentation.audio.seenMs + AUDIO_CARRY_MS) s.presentation = Object.assign({}, s.presentation, { audio: null })
  if (s.connecting && now - s.connectionUpdatedMs >= 60000) s.connecting = false

  if (event.ev === "status") statusLogApply(s, event.status, now)
  else if (event.ev === "gone") { Object.assign(s, statusLogDaemonState(), { statusLoaded: true, daemonReachable: false, lastError: "", started: true }) }
  else if (event.ev === "click") { s.claimHold = true; s.claimSeen = false }
  else if (event.ev === "send") {
    var opt = event.verb === "connect" ? "claim" : event.verb === "handoff:release" ? "release" : null
    if (opt) { s.pendingIntent = opt; s.ownershipIntent = opt }
    if (event.verb === "connect") s.wantOmarchySeat = true
    s.pendingUntil = now + 4000
  } else if (event.ev === "reply") { clearPendingIntent(s); s.action = event.error; s.actionUntil = now + 2200 }
  var pods = statusLogPods(s)
  if (s.started) { statusLogPanel(s, pods, now); statusLogRecord(s, statusLogInputs(s, pods, now)) }
  s.view = pods
  var wake = [s.joinedUntil, s.actionUntil, s.pendingUntil, s.seatHoldUntil, s.presentationUntil, s.leaveAt, s.handedOverUntil, s.rosterHoldUntil,
    s.connecting && s.connectionUpdatedMs ? s.connectionUpdatedMs + 60000 : 0,
    s.presentation.audio ? s.presentation.audio.seenMs + AUDIO_CARRY_MS : 0].filter(function (at) { return at > 0 })
  s.wakeAt = wake.length ? Math.min.apply(null, wake) : 0
  return s
}

function statusLogApply(s, status, now) {
  var idOf = function (v) { return selectedAccessoryAddress(v.accessories) || v.deviceName || v.modelName || "" }
  if (status.ok && idOf(s.status) && idOf(status) && idOf(s.status) !== idOf(status)) {
    s.rows.forEach(function (r) { r.live = false }); Object.assign(s, statusLogDaemonState(), { previous: {}, errors: [] })
  }
  var pairJoined = observedFleetJoin(s.status, status), ended = fleetOutcome(s.status, status)
  s.statusLoaded = true; s.daemonReachable = true
  if (!status.ok) { Object.assign(s, statusLogDaemonState(), { lastError: status.lastError, started: true }); return }
  s.lastError = ""; s.started = true
  var pres = connectionPresentation(status, s.presentation, now), nextFleet = status.fleet || { phase: "idle" }, r = nextFleet.routing
  var giving = r && r.busy && (r.phase === "admitting" || r.phase === "waiting_connection")
  if (routeRequesting(r) || (ended && ended.result === "admit_failed") || (giving && s.handedOverAddress && normalizeAddress(r.peer) !== s.handedOverAddress)) clearHandedOver(s)
  if (giving || (ended && (ended.result === "admitted" || ended.result === "admitted_alongside"))) s.seatHandoff = true
  else if (localSeatConnected(status) || connectionAttempt(status.controlConnection) || routeRequesting(r) || (ended && ended.result === "admit_failed")) s.seatHandoff = false
  var retainedPeer = r && r.peer && normalizeAddress(r.retain) === normalizeAddress(r.peer)
  var localPair = pairJoined && (!(s.status.connected && s.status.controlConnection && s.status.controlConnection.stage === "ready") || (retainedPeer && routeAdmitted(r)))
  var label = function (a) { return peerInfo(a, status.localAddress, status.localName, status.devices).label }
  var joined = !!ended && (ended.result === "joined" || ended.result === "joined_alongside")
  if ((joined && ended.result === "joined_alongside") || localPair) s.joinSuccess = { kind: "joinedAlongside", peer: label(localPair ? connectedFleetPeer(status) : ended.peer) }
  if (joined) { s.joined = s.joinSuccess || { kind: "fleetSwitched", device: hostLabel(status.localName) }; s.joinedUntil = now + 3000 }
  if (status.connected || routeAdmitted(r)) s.busyPeer = ""
  if (ended && ended.result === "peer_busy") { if (s.busyPeer !== ended.peer) s.waitingForPeer = { kind: "peerBusy", peer: label(ended.peer) }; s.busyPeer = ended.peer }
  else if (ended && ended.result === "join_failed") { s.busyPeer = ""; s.switchFailed = { kind: "switchFailed", device: hostLabel(status.localName) } }
  if (ended && ended.peer && (ended.result === "admitted" || ended.result === "admitted_alongside")) {
    s.handedOver = ended.result === "admitted_alongside" ? { kind: "pairedAlongside", device: label(ended.peer), peer: hostLabel(status.localName) } : { kind: "fleetSwitched", device: label(ended.peer) }
    s.handedOverAddress = normalizeAddress(ended.peer); s.handedOverUntil = now + 30000
  }
  s.routeEnded = ended
  if (pairJoined) { clearHandedOver(s); s.handedOver = localPair ? null : pairJoined; s.joined = s.joinSuccess || pairJoined; s.joinedUntil = now + 3000 }
  s.fleet = nextFleet; s.audioRoute = audioRouteState(s.audioRoute, status)
  if (status.left.inEar || status.right.inEar) s.lastInEarMs = Number(status.lastAdvertisementMs || 0)
  s.iconLidState = status.lidUpdatedMs <= s.lastInEarMs ? LID_UNKNOWN : status.caseLidState
  if (s.nativeHandoff && !status.nativeHandoff) { s.connecting = false; s.connectionUpdatedMs = 0 }
  s.nativeHandoff = !!status.nativeHandoff
  if (s.nativeHandoff) { s.connectionUpdatedMs = Number(status.nativeHandoff.updated_ms || 0); s.connecting = status.nativeHandoff.connecting === true }
  if (status.connected !== s.connected) { if (status.connected) { s.seatHold = true; s.seatHoldUntil = 0; s.connectedAtMs = now } else { s.disconnectedMs = now; s.connectedAtMs = 0; s.seatHoldUntil = now + 3000 } }
  if (s.status && s.status.bluezConnected && !status.bluezConnected) s.disconnectedMs = now
  s.connected = status.connected; s.wantOmarchySeat = status.wantOmarchySeat === true
  if (s.pendingIntent === null) s.ownershipIntent = status.ownershipIntent
  else if (status.ownershipIntent === s.pendingIntent) { s.ownershipIntent = status.ownershipIntent; s.pendingIntent = null; s.pendingUntil = 0 }
  else s.ownershipIntent = s.pendingIntent
  s.status = status; s.presentation = pres; s.presentationUntil = pres.refreshing ? now + pres.remainingMs : 0
}

function statusLogPods(s) {
  var st = s.status, nat = st.nativeHandoff, transport = transportPlaybackConfirmed(st)
  var pods = Object.assign({}, st, {
    daemonReachable: s.daemonReachable, statusLoaded: s.statusLoaded, lastError: s.lastError,
    connectionPresentation: s.presentation, fleet: s.fleet, audioRoute: s.audioRoute,
    idleAudioReady: idleAudioReady(st), localPlaybackConfirmed: confirmedLocalPlayback(st), transportPlaybackConfirmed: transport,
    localAudioState: nat ? nat.audio_state || "" : "", localAudioFailure: nat ? nat.failure || "" : "", nativeHandoff: s.nativeHandoff,
    connecting: !transport && (s.connecting || openingControlLink(s.connected === true, st.controlConnection, s.fleet && s.fleet.routing)),
    connected: s.connected, ownershipIntent: s.ownershipIntent, wantOmarchySeat: s.wantOmarchySeat,
    holdingOmarchySeat: !transport && st.holdingOmarchySeat === true,
    iconLidState: s.iconLidState, seatHold: s.seatHold, disconnectedMs: s.disconnectedMs
  })
  pods.audioHere = pods.localPlaybackConfirmed || (pods.ownershipIntent !== "release" && audioOwner(pods).holder === "local")
  pods.remoteOmarchyAudio = remoteOmarchyAudio(pods); pods.hasAirPods = pods.daemonReachable && pods.connected
  pods.hasBattery = pods.daemonReachable && (pods.isHeadset ? pods.headset.level !== LEVEL_UNKNOWN : pods.left.level !== LEVEL_UNKNOWN || pods.right.level !== LEVEL_UNKNOWN || pods.caseBattery.level !== LEVEL_UNKNOWN)
  return pods
}

function statusLogPanel(s, pods, now) {
  var live = audioOwner(pods).holder === "local", seen = Object.assign({}, s.seen)
  s.seen = seen
  var ch = function (k, v) { var w = seen[k]; seen[k] = v; return w !== undefined && w !== v }
  var settle = function () { if (live || !pods.wantOmarchySeat || (s.claimSeen && !pods.connecting && !pods.holdingOmarchySeat && appleOwnsAudio(pods))) { s.claimHold = false; s.claimSeen = false } }
  if (ch("connecting", pods.connecting) | ch("holding", pods.holdingOmarchySeat)) { if (pods.connecting || pods.holdingOmarchySeat) s.claimSeen = true; settle() }
  if ((ch("want", pods.wantOmarchySeat) && !pods.wantOmarchySeat) || ch("live", live)) settle()
  var taking = !live && (s.claimHold || (!pods.connected && pods.wantOmarchySeat && pods.ownershipIntent === "claim" && !appleOwnsAudio(pods)))
  var heldNow = taking || (pods.connected && live)
  if (seen.heldNow === undefined) s.linuxHeld = heldNow
  else if (heldNow) { s.linuxHeld = true; s.leaveAt = 0 }
  else if (s.linuxHeld && !s.leaveAt) s.leaveAt = now + 3000
  if (s.leaveAt && now >= s.leaveAt) { if (!heldNow) s.linuxHeld = false; s.leaveAt = 0 }
  seen.heldNow = heldNow; s.taking = taking
}

function fleetOverlayAllowed(mode, fleet) {
  if (!mode || mode === "result") return true
  var st = fleet || {}
  if (st.revalidating === true || st.waiting_for_keyring === true) return false
  if (mode === "create") return st.enrolled !== true
  return st.enrolled === true
}

function fleetMembersList(devices, localAddress, localName) {
  var local = normalizeAddress(localAddress), out = [], map = devices || {}
  for (var k in map) {
    var d = map[k], addr = normalizeAddress((d && d.address) || k)
    if (!d || !addr || d.kind !== "omarchy" || d.discovered === true) continue
    var isLocal = !!local && addr === local
    out.push({ address: addr, label: isLocal && localName ? hostLabel(localName) : hostLabel(d.label), isLocal: isLocal, nearby: d.nearby === true })
  }
  out.sort(function (a, b) { return (a.isLocal ? 0 : 1) - (b.isLocal ? 0 : 1) || a.label.localeCompare(b.label) })
  return out
}

function logDeviceNames(devices, localName) {
  var names = [hostLabel(localName)]
  for (var k in devices || {}) { var l = String((devices[k] || {}).label || "").trim(); if (l && names.indexOf(l) < 0) names.push(l) }
  return names
}
function escapeMarkup(t) { return String(t).replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;") }
function deviceNameMarkup(text, names, color, boldName) {
  var raw = String(text || ""), bold = String(boldName || "").trim()
  var safeColor = escapeMarkup(String(color || ""))
  var pat = (names || []).concat(bold ? [bold] : []).map(function (n) { return String(n || "").trim() })
    .filter(function (n, i, all) { return n && all.indexOf(n) === i }).sort(function (a, b) { return b.length - a.length })
    .map(function (n) { return n.replace(/[.*+?^${}()|[\]\\]/g, "\\$&") })
  if (!pat.length) return escapeMarkup(raw)
  var re = new RegExp("(^|[^A-Za-z0-9_-])(" + pat.join("|") + ")(?![A-Za-z0-9_-])", "g")
  var out = "", last = 0, m
  while ((m = re.exec(raw)) !== null) {
    out += escapeMarkup(raw.slice(last, m.index + m[1].length))
    var matched = m[2], escaped = escapeMarkup(matched)
    out += matched === bold ? "<b>" + escaped + "</b>" : '<font color="' + safeColor + '">' + escaped + "</font>"
    last = re.lastIndex
  }
  return out + escapeMarkup(raw.slice(last))
}
function accessoryLabel(s) { s = s || {}; return String(s.modelName || "").trim() || String(s.deviceName || "").trim() || (s.isHeadset ? "AirPods Max" : "AirPods") }
function accessoryEvent(ev, acc) { return ev && acc && acc !== "AirPods" ? Object.assign({}, ev, { accessory: ev.accessory || acc }) : ev }

function statusText(e) {
  if (!e) return ""
  var acc = e.accessory || "AirPods"
  switch (e.kind) {
    case "offline": return "FleetPods is not running"
    case "waitingForPlayback": return e.device + " disconnected. Play audio or click to reconnect."
    case "joinedAlongside": return "Connected to " + acc + " alongside " + e.peer + "."
    case "pairedAlongside": return e.device + " connected alongside " + e.peer + "."
    case "fleetSwitching": return "Switching Omarchy Fleet connection to " + e.device + "…"
    case "fleetSwitched": return "Omarchy Fleet connection switched to " + e.device + "."
    case "reporterConnected": return acc + " connected to " + e.device + "."
    case "fleetUnconfirmed": return "Omarchy fleet switching. Last reported: " + e.device + "."
    case "connection": return controlConnectionLabel(e.connection, acc)
    case "inCase": return "Available, in case"
    case "caseClosed": return "Case closed"
    case "elsewhere": return (e.device ? e.device + " is connected. " : "Connected elsewhere. ") + (e.accessory || "The AirPods") + " are available."
    case "unavailable": return e.headset ? "Unavailable" : "Unavailable · possibly in case"
    case "audioTaken": return acc + " audio moved to " + e.device + "."
    case "audioOn": return acc + " audio is on " + e.device + "."
    case "claiming": return e.device + " claims ownership."
    case "reclaiming": return "Reclaiming Omarchy seat. Apple keeps audio."
    case "controlPending": return "Bluetooth connected. Waiting for " + e.device + " to finish " + acc + " setup."
    case "notConnected": return e.device + " is not connected to " + (e.accessory || "the AirPods") + "."
    case "appleHasAudio": return "Apple fleet has the audio. " + (!e.device ? "No Omarchy seat connection is confirmed." : e.device + (e.seated ? " keeps the Omarchy seat." : " is not confirmed in the Omarchy seat."))
    case "waitingDisconnect": return "Waiting for " + e.peer + " to disconnect..."
    case "connecting": return connectingLine(e.detail, 3, false, e.device, acc)
    case "connected": return e.fromAttempt ? connectingLine("", 3, true, "", acc) : acc + " connected."
    case "connectingAgain": return "Trying to connect again..."
    case "peerBusy": return "Waiting for " + e.peer + "..."
    case "switchFailed": return e.device + " couldn't connect to " + (e.accessory || "the AirPods") + "."
    case "audioRestored": return e.device + " audio connection restored."
  }
  throw new Error("statusText: unknown status event kind " + e.kind)
}
function subtitleText(e) {
  if (e.kind === "audio") return e.text
  if (e.kind === "unavailable") return e.headset ? "Unavailable" : "Unavailable · possibly in case"
  var map = { pairingRequired: "Pair AirPods to get started", offline: "Daemon offline", waiting: "Waiting for AirPods",
    connectionUnavailable: "Connection unavailable", retrying: "Retrying connection", connecting: "Connecting", reconnecting: "Reconnecting",
    refreshing: "Refreshing connection", inCase: "Available, in case", caseClosed: "Case closed", elsewhere: "Connected elsewhere", notConnected: "Not connected", connected: "Connected" }
  if (e.kind in map) return map[e.kind]
  throw new Error("subtitleText: unknown subtitle kind " + e.kind)
}

function statusLogInputs(s, pods, now) {
  var taking = s.taking
  var hasApplePeer = (pods.connectedPeers || []).some(function (a) {
    var p = peerInfo(a, pods.localAddress, pods.localName, pods.devices)
    return p && p.kind === "apple"
  })
  var awaitingDirectRoster = !!(s.seat && s.seat.appleElsewhere) && pods.connected
    && (!(pods.peerListUpdated > 0) || (pods.bleElsewherePlaying === true && !hasApplePeer))
    && !pods.transportPlaybackConfirmed && (now - Number(s.connectedAtMs || 0) < 4000)
  s.rosterHoldUntil = awaitingDirectRoster ? Number(s.connectedAtMs || now) + 4000 : 0
  var seat = seatPresentation(pods, taking, s.linuxHeld, awaitingDirectRoster, s.handedOverAddress)
  var fleetView = seat.fleetView, prev = seat.previousConnection
  var inCase = caseDocked(pods, pods.iconLidState), caseClosed = podsInClosedCase(pods)
  var c = pods.controlConnection
  if (inCase && pods.iconLidState !== LID_OPEN && c && !c.peer_reconnect && (c.recovering || c.stage === "retrying" || c.stage === "interrupted"))
    c = Object.assign({}, c, { stage: "idle", recovering: false })
  if (pods.transportPlaybackConfirmed && c && (c.stage !== "ready" || c.peer_reconnect)) c = null
  if (s.seatHandoff && c && c.stage === "interrupted") c = null
  var cDesc = controlConnectionLabel(c), telem = telemetryUnavailable(pods.connected, pods.lastAdvertisementMs, now)
  var elsewhere = pods.daemonReachable && connectionElsewhere(pods.connected, pods.bleConnectionState, pods.lastAdvertisementMs, now, pods.disconnectedMs, pods.bluezConnected, pods.bleElsewhereConnected)
  var opening = openingControlLink(pods.connected, c, pods.fleet && pods.fleet.routing), nearby = podsNearby(pods.lastAdvertisementMs, pods.lidState, now)
  var connVis = !!prev || !!fleetView || !!(c && c.peer_reconnect) || pods.connecting || pods.holdingOmarchySeat || taking
    || (!telem && (pods.hasAirPods || nearby || pods.seatHold || pods.left.inEar || pods.right.inEar || pods.connectedPeers.length > 0))
  var pairReq = pods.daemonReachable && (pods.bluetoothPaired === false || (!pods.pairingKeysReady && !pods.connected && !pods.bluezConnected && !opening && !pods.connecting && !taking))
  var guidVis = pairReq || (caseClosed ? !pods.connected && !pods.bluezConnected : !connVis), idle = !taking && !pods.connecting && !pods.holdingOmarchySeat
  var localAud = localAudio(pods.localAudioState, pods.localAudioFailure, pods.isHeadset ? pods.headset.worn : pods.left.inEar || pods.right.inEar,
    pods.localPlaybackConfirmed, hostLabel(pods.localName), audioOwner(pods).holder === "local" && !audioOwner(pods).playing)
  var unavailHandoff = pods.localAudioState === "unavailable" && !audioFailure(pods.localAudioFailure) && !!seat.audioSubtitle
  var waitPlay = !s.seatHandoff && pods.waitingForPlayback && !pods.connected && !pods.bluezConnected && !connectionAttempt(c)
    && !(c && c.peer_reconnect) && !(pods.fleet && pods.fleet.routing && pods.fleet.routing.busy)
  var connHold = c && !c.peer_reconnect && c.stage === "interrupted" ? { kind: "connection", connection: c } : waitPlay ? { kind: "waitingForPlayback", device: hostLabel(pods.localName) } : null
  var omName = hostLabel(pods.localName), omSeated = pods.connected || pods.bluezConnected
  var domainEv = taking ? { kind: "claiming", device: omName } : pods.holdingOmarchySeat ? { kind: "reclaiming" }
    : !pods.connected ? { kind: pods.bluezConnected ? "controlPending" : "notConnected", device: omName }
    : seat.ownershipUnknown ? null : s.linuxHeld ? { kind: "audioOn", device: omName } : { kind: "appleHasAudio", device: omName, seated: omSeated }
  var caption = !pods.daemonReachable ? { kind: "offline" } : pairReq ? null : caseClosed ? { kind: "caseClosed" }
    : connHold || s.joined
    || (fleetView && fleetView.pending ? { kind: "fleetSwitching", device: fleetView.reporterLabel }
    : fleetView ? (fleetView.sourceLabel ? null : { kind: "reporterConnected", device: fleetView.reporterLabel })
    : prev && prev.handover ? { kind: "fleetSwitching", device: prev.peerLabel || "another laptop" }
    : prev && prev.unconfirmed ? { kind: "fleetUnconfirmed", device: prev.label }
    : cDesc ? { kind: "connection", connection: c } : seat.refreshingConnection ? null
    : !pods.isHeadset && idle && inCase ? { kind: "inCase" } : opening ? null
    : elsewhere && idle ? { kind: "elsewhere", device: seat.appleSeatUnknown ? "" : elsewhereDevice(pods) }
    : telem && idle ? { kind: "unavailable", headset: pods.isHeadset } : !connVis ? null
    : pods.remoteOmarchyAudio ? { kind: "audioOn", device: peerInfo(pods.remoteSourceAddress, pods.localAddress, pods.localName, pods.devices).label }
    : s.linuxHeld && pods.localAudioState && pods.localAudioState !== "playing" && pods.localAudioState !== "ready" ? null
    : !s.linuxHeld && seat.omarchyRosterOwner !== "" ? null : domainEv)
  var live = !pods.daemonReachable ? { kind: "offline" } : pairReq ? { kind: "pairingRequired" } : caseClosed ? { kind: "caseClosed" }
    : pods.transportPlaybackConfirmed ? { kind: "audio", text: playingLabel(omName, "Omarchy") }
    : fleetView && !fleetView.pending ? { kind: "audio", text: seat.audioSubtitle }
    : seat.appleSeatUnknown && elsewhere ? { kind: "elsewhere" }
    : cDesc ? { kind: c.stage === "waiting" ? "waiting" : c.stage === "interrupted" ? "notConnected" : c.stage === "failed" ? "connectionUnavailable" : c.recovering || c.stage === "retrying" ? "retrying" : "connecting" }
    : taking || pods.connecting ? { kind: "connecting" } : pods.holdingOmarchySeat ? { kind: "reconnecting" }
    : seat.refreshingConnection ? { kind: "refreshing" } : !pods.isHeadset && inCase ? { kind: "inCase" }
    : opening ? { kind: "connecting" } : elsewhere ? { kind: "elsewhere" }
    : telem ? { kind: "unavailable", headset: pods.isHeadset } : !pods.connected ? { kind: "notConnected" }
    : s.linuxHeld && !localAud.fleet && !unavailHandoff ? { kind: "audio", text: localAud.text }
    : seat.audioSubtitle ? { kind: "audio", text: seat.audioSubtitle } : { kind: "connected" }
  var recovApple = !!s.presentation.audio && seat.appleOwnsAudio && !!c && c.stage !== "interrupted" && (c.recovering || controlOpening(c))
  var sub = pairReq || caseClosed ? live : (seat.switching || recovApple) && seat.audioSubtitle ? { kind: "audio", text: seat.audioSubtitle } : live
  caption = accessoryEvent(caption, accessoryLabel(pods))
  s.caption = caption; s.description = statusText(caption); s.subtitle = subtitleText(sub)
  s.showSeats = pods.daemonReachable || connVis; s.guidanceVisible = guidVis; s.pairingRequired = pairReq
  var rejoiningWithUnknownApple = !!(s.seat && s.seat.appleElsewhere) && !seat.seats.apple.length
    && ((!pods.connected && (opening || pods.connecting || pods.bluezConnected)) || awaitingDirectRoster)
  var appleElsewhere = !pairReq && !caseClosed && !seat.seats.apple.length && ((seat.appleSeatUnknown && elsewhere) || rejoiningWithUnknownApple)
  var blePlaying = typeof pods.bleElsewherePlaying === "boolean" ? pods.bleElsewherePlaying : [5, 7, 9, 13].indexOf(pods.bleConnectionState) >= 0
  var appleElsewherePlaying = appleElsewhere && (blePlaying || (rejoiningWithUnknownApple && !!(s.seat && s.seat.appleElsewherePlaying)))
  s.seat = pairReq ? Object.assign({}, seat, {
    seats: { apple: [], omarchy: [] }, availableApple: [], availableOmarchy: [],
    appleTrayAvailable: false, appleTrayRemembered: false, appleSeatUnknown: false, appleElsewhere: false, appleElsewherePlaying: false, appleOwnsAudio: false, omarchyOwnsAudio: false,
    linuxHeld: false, connectedToOmarchy: false, viewOwnershipUnknown: true, audioPlaying: false, audioDeviceAddress: "",
    audioSubtitle: "", audioPeer: { label: "", address: "", kind: "" }, switching: false,
    omarchyTransitionLabel: "", attempt: { kind: "none" }
  }) : Object.assign({}, seat, { appleElsewhere: appleElsewhere, appleElsewherePlaying: appleElsewherePlaying })
  var alongside = connectedFleetPeer(s.status), r = pods.fleet && pods.fleet.routing, roster = pods.fleet && pods.fleet.roster
  var pLabel = function (a) { return peerInfo(a, pods.localAddress, pods.localName, pods.devices).label }
  var admission = pods.daemonReachable && !pods.connected && r && r.busy && (r.phase === "waiting_admission" || r.phase === "connecting") && r.peer
    ? { phase: r.phase, peer: pLabel(r.peer), disconnect: joinReleased(pods) && ((roster && roster.audio_source && roster.audio_idle !== true) || (seat.appleOwnsAudio && seat.audioPlaying)) } : null
  return {
    admission: admission, controlConnection: pods.daemonReachable ? c : null, connectedAlongside: alongside ? pLabel(alongside) : "",
    connectionHold: pods.daemonReachable ? connHold : null, localDevice: omName,
    audioFailure: audioFailure(pods.localAudioFailure), audioReady: pods.daemonReachable && (pods.localPlaybackConfirmed || pods.idleAudioReady),
    refreshing: seat.refreshingConnection, inCaseOnly: !pods.nativeHandoff && !cDesc && (sub.kind === "inCase" || (caption !== null && caption.kind === "inCase")),
    suppress: guidVis === true && ["inCase", "caseClosed", "waiting", "pairingRequired"].indexOf(sub.kind) >= 0,
    caption: pods.statusLoaded && !(pods.nativeHandoff && caption && ["appleHasAudio", "audioTaken", "audioOn"].indexOf(caption.kind) >= 0) ? caption : null,
    audio: pods.daemonReachable ? pods.audioRoute.message || "" : "", audioEvent: pods.daemonReachable ? pods.audioRoute.event || null : null,
    error: s.action || (pods.daemonReachable && c ? c.peer_reconnect_error || "" : "") || pods.localAudioFailure || (pods.daemonReachable ? pods.lastError : "")
  }
}

function statusLogAppend(s, message, kind, live, detail, event) {
  var acc = accessoryLabel(s.status); event = accessoryEvent(event, acc)
  s.rows.push({ id: s.nextId++, at: s.now, kind: kind, message: event ? statusText(event) : message,
    accessory: acc, event: event || null, live: live === true, detail: detail || "" })
  if (s.rows.length > LOG_CAPACITY) s.rows.splice(0, s.rows.length - LOG_CAPACITY)
}
function statusLogReword(row, ev, fields) { ev = accessoryEvent(ev, fields && fields.accessory || row.accessory); Object.assign(row, fields, { message: statusText(ev), event: ev }) }

function statusLogConnection(s, c, current, hold, alongside, adm, localDev) {
  var attempt = connectionAttempt(c)
  if (c && c.stage === "failed" && !c.peer_reconnect && !s.caseRecoveryQuiet) s.connectionFailed = true
  var open = -1
  for (var i = s.rows.length - 1; i >= 0; --i) if (s.rows[i].live) { open = i; break }
  if (open >= 0) s.rows[open].accessory = accessoryLabel(s.status)
  var openEv = open >= 0 ? s.rows[open].event : null
  if (!attempt && adm && adm.phase === "connecting" && openEv && (openEv.kind === "waitingDisconnect" || openEv.kind === "connecting")) attempt = { detail: "" }
  if (!attempt && adm && adm.phase === "waiting_admission" && (adm.disconnect || (openEv && openEv.kind === "waitingDisconnect" && openEv.peer === adm.peer))) {
    var wait = { kind: "waitingDisconnect", peer: adm.peer }
    if (open < 0) statusLogAppend(s, "", "connection", true, "", wait)
    else statusLogReword(s.rows[open], wait, { detail: "" })
    return "open"
  }
  if (attempt) {
    s.caseRecoveryQuiet = false
    var conn = { kind: "connecting", detail: attempt.detail, device: localDev || "" }
    if (open < 0) { if (s.connectionFailed) statusLogAppend(s, "", "connection", false, "", { kind: "connectingAgain" }); s.connectionFailed = false; statusLogAppend(s, "", "connection", true, attempt.detail, conn) }
    else statusLogReword(s.rows[open], conn, { detail: attempt.detail })
    return "open"
  }
  var connected = !!current.connectionEvent && current.connectionEvent.kind === "connected"
  if (connected) { s.connectionFailed = false; s.caseRecoveryQuiet = false }
  var joined = connected && alongside ? { kind: "joinedAlongside", peer: alongside } : null
  if (open >= 0) {
    s.rows[open].live = false
    if (hold) statusLogReword(s.rows[open], hold, { kind: "status" })
    if (connected) { statusLogReword(s.rows[open], joined || { kind: "connected", fromAttempt: true }, joined ? { kind: "success" } : {}); return "connected" }
  }
  if (current.connection && current.connection !== s.previous.connection) statusLogAppend(s, current.connection, joined ? "success" : "connection", false, "", joined || current.connectionEvent)
  return open >= 0 ? "ended" : connected ? "connected" : ""
}

function statusLogRecord(s, input) {
  var acc = accessoryLabel(s.status), cur = connectionLog(input.controlConnection, input.refreshing, input.caption, acc)
  var setStatus = function (ev) { cur.statusEvent = accessoryEvent(ev, acc); cur.status = statusText(cur.statusEvent) }
  var lastStatus = function () { for (var i = s.rows.length - 1; i >= 0; --i) if (s.rows[i].kind === "status") return s.rows[i].message; return "" }
  var isAlongside = function (ev, peer) { return !!ev && ev.kind === "joinedAlongside" && ev.peer === peer }
  if (input.connectionHold) setStatus(input.connectionHold)
  var c = input.controlConnection
  cur.error = c && c.stage === "failed" ? (s.caseRecoveryQuiet ? "" : c.reason || "AirPods connection unavailable")
    : audioFailureMessage(input.error, c && c.stage === "ready", input.localDevice)
  if (c && c.peer_reconnect && cur.error === "priority_connection_lost") cur.error = ""
  cur.audio = input.audio
  for (var k of ["connection", "status", "audio", "error"]) cur[k] = String(cur[k] || "").trim()
  if (input.suppress) { s.rows = []; s.connectionFailed = false; s.caseRecoveryQuiet = true; s.audioRecoveryPending = false; s.previous = cur; return }
  if (input.inCaseOnly && !cur.connection) {
    var ic = { kind: "inCase" }
    s.connectionFailed = false; s.caseRecoveryQuiet = true; s.audioRecoveryPending = false
    if (!(s.rows.length === 1 && s.rows[0].kind === "status" && s.rows[0].event && s.rows[0].event.kind === "inCase")) { s.rows = []; statusLogAppend(s, "", "status", false, "", ic) }
    s.previous = { connection: cur.connection, status: statusText(ic), error: "" }; return
  }
  s.previous = Object.assign({}, s.previous)
  var outcome = statusLogConnection(s, c, cur, input.connectionHold, input.connectedAlongside, input.admission, input.localDevice)
  if (s.joinSuccess) {
    for (var i = s.rows.length - 1; i >= 0; --i) {
      var shown = s.rows[i].event
      if (shown && (shown.kind === "connected" || shown.kind === "joinedAlongside")) { statusLogReword(s.rows[i], s.joinSuccess, { kind: "success", accessory: acc }); break }
    }
    if (i < 0) statusLogAppend(s, "", "success", false, "", s.joinSuccess)
    if (isAlongside(cur.statusEvent, s.joinSuccess.peer)) setStatus(null)
    s.joinSuccess = null
  }
  if (cur.statusEvent && cur.statusEvent.kind === "joinedAlongside" && s.rows.some(function (r) { return r.kind === "success" && isAlongside(r.event, cur.statusEvent.peer) })) setStatus(null)
  if (s.waitingForPeer) { if (lastStatus() !== statusText(s.waitingForPeer)) statusLogAppend(s, "", "status", false, "", s.waitingForPeer); s.waitingForPeer = null }
  var arrived = !s.handedOverAddress || (!(s.seat.fleetView && s.seat.fleetView.pending) && s.seat.seats.omarchy.some(function (d) { return d.onAcl === true && normalizeAddress(d.address) === s.handedOverAddress }))
  if (s.handedOver && arrived) { if (lastStatus() !== statusText(s.handedOver)) statusLogAppend(s, "", "status", false, "", s.handedOver); clearHandedOver(s) }
  if (s.switchFailed && outcome === "connected") s.switchFailed = null
  else if (s.switchFailed && outcome !== "open") {
    statusLogAppend(s, "", "error", false, "", s.switchFailed)
    if (cur.error && s.errors.indexOf(cur.error) < 0) s.errors = s.errors.concat([cur.error])
    s.switchFailed = null
  }
  s.previous.connection = cur.connection
  for (var k of ["status", "audio", "error"]) {
    var msg = cur[k], shownErr = k === "error" && s.errors.indexOf(msg) >= 0
    if (msg && msg !== s.previous[k] && !shownErr && (k !== "status" || msg !== String(lastStatus() || "").trim()))
      statusLogAppend(s, msg, k, false, k === "error" ? input.error : "", k === "status" ? cur.statusEvent : k === "audio" ? input.audioEvent : null)
    s.previous[k] = cur[k]
  }
  if (input.audioFailure) s.audioRecoveryPending = true
  if (s.audioRecoveryPending && input.audioReady && !cur.error) { statusLogAppend(s, "", "success", false, "", { kind: "audioRestored", device: input.localDevice || "AirPods" }); s.audioRecoveryPending = false }
  s.errors = cur.error ? (s.errors.indexOf(cur.error) >= 0 ? s.errors : s.errors.concat([cur.error])) : []
}
