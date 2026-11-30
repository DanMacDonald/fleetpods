var NOISE_OFF = 0, NOISE_ANC = 1, NOISE_TRANSPARENCY = 2, NOISE_ADAPTIVE = 3
var LID_OPEN = 0, LID_CLOSED = 1, LID_UNKNOWN = 2
var TELEMETRY_EXPIRY_MS = 120000, AUDIO_CARRY_MS = 15000
var EAR_PAUSE_ONE_OUT = 0, EAR_PAUSE_BOTH_OUT = 1, EAR_DISABLED = 2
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
    audioTransportActive: false, volume: { percent: -1, adjustedMs: 0 }, ownershipIntent: "none", remotePeerCount: -1,
    handoffResult: "none", ownershipUpdated: 0, sourceUpdated: 0, peerListUpdated: 0, deviceName: "", modelName: "",
    modelInt: -1, isProSeries: false, isHeadset: false, supportsNoiseOff: true, supportsNoiseControl: true,
    supportsAdaptive: false, supportsConversationalAwareness: false, supportsOneBudANC: false,
    noiseMode: NOISE_UNKNOWN, adaptiveNoiseLevel: 0, oneBudANC: false, conversationalAwareness: false,
    earDetectionBehavior: EAR_PAUSE_ONE_OUT, lidState: LID_UNKNOWN, bleConnectionState: 255,
    caseConfirmedDocked: false, waitingForPlayback: false, caseLidState: LID_UNKNOWN, lidUpdatedMs: 0,
    devices: {}, accessories: [], fleetOutcome: null, fleetWaitingForKeyring: false,
    left: defaultPod(), right: defaultPod(), caseBattery: { level: LEVEL_UNKNOWN, charging: false },
    headset: { level: LEVEL_UNKNOWN, charging: false, worn: null }, pairingKeysReady: true, bluetoothPaired: true,
    bluetoothBonded: null, pairingMode: false, pairingCandidates: 0, bluezConnected: false
  }
}

function iconVariant(isHeadset, isProSeries, modelInt) {
  return isHeadset ? "max" : isProSeries ? "pro" : modelInt === 0 ? "unknown" : "buds"
}

function pairingWarning(status) {
  return status.daemonReachable && status.bluetoothPaired && status.bluetoothBonded === false
    ? "Pairing hasn’t been saved. Put your AirPods in pairing mode and pair them again in the Bluetooth plugin before using Reconnect." : ""
}

function emptyGuidance(daemonReachable, pairingKeysReady, modelInt, nearby, pairingMode, pairingCandidates, caseReady) {
  if (!daemonReachable) return "Start the FleetPods service to see the Apple and Omarchy seats."
  if (!pairingKeysReady) {
    if (pairingCandidates > 1) return "More than one pair of AirPods is ready to pair. Select your AirPods in the Bluetooth plugin."
    if (pairingMode) return "Your AirPods are ready to pair. Select them in the Bluetooth plugin."
    if ([7, 8, 12].indexOf(modelInt) >= 0) return "Pair your AirPods in the Bluetooth plugin."
    if (!nearby || caseReady !== true) return "Open the case lid with both AirPods inside."
    if ([9, 10, 11].indexOf(modelInt) >= 0) return "Double-tap the front of the case until the light flashes white, then select your AirPods in the Bluetooth plugin."
    if ([1, 2, 3, 4, 5, 6].indexOf(modelInt) >= 0) return "Hold the button on the back of the case until the light flashes white, then select your AirPods in the Bluetooth plugin."
    return "Put your AirPods in pairing mode, then select them in the Bluetooth plugin."
  }
  return "Open the lid on the AirPods case to allow Bluetooth connections to the pods."
}

function statusLogSuppressed(guidanceVisible, subtitleKind) {
  return guidanceVisible === true && ["inCase", "caseClosed", "waiting", "pairingRequired"].indexOf(subtitleKind) >= 0
}
function controlOpening(control) { return !!control && CONTROL_OPENING_STAGES.indexOf(control.stage) >= 0 }
function routeRequesting(routing) { return !!(routing && routing.busy && ROUTE_REQUESTING_PHASES.indexOf(routing.phase) >= 0) }
function routeAdmitted(routing) { return !!routing && ROUTE_ADMITTED_PHASES.indexOf(routing.phase) >= 0 }
function openingControlLink(connected, control, routing) { return !connected && (controlOpening(control) || routeRequesting(routing)) }
function fleetRouteFailed(outcome) { return !!outcome && ROUTE_FAILURES.indexOf(outcome.result) >= 0 }

function seatAudioSubtitle(omarchyOwns, appleOwns, memberLabel, memberKind, playing) {
  var fleet = omarchyOwns && appleOwns ? (memberKind === "apple" ? "Apple" : "Omarchy")
    : omarchyOwns ? "Omarchy" : appleOwns ? "Apple" : ""
  if (!fleet) return ""
  var member = memberKind === fleet.toLowerCase() ? memberLabel : ""
  return playing ? playingLabel(member, fleet) : fleetLabel(fleet, member)
}
function heldSubtitle(switching, live, lastAudio) { return switching && lastAudio ? lastAudio : live }

function connectedFleetPeer(status) {
  if (!status.connected || !status.controlConnection || status.controlConnection.stage !== "ready" || !(status.peerListUpdated > 0)) return ""
  var local = normalizeAddress(status.localAddress), peers = addressList(status.connectedPeers)
  if (peers.length !== 2 || peers.indexOf(local) < 0) return ""
  var other = peers[0] === local ? peers[1] : peers[0]
  var info = peerInfo(other, local, status.localName, status.devices)
  return info.kind === "omarchy" && !info.discovered ? other : ""
}

function observedFleetJoin(previous, status) {
  var peer = connectedFleetPeer(status)
  if (!previous.ok || !peer || connectedFleetPeer(previous) === peer) return null
  var localName = hostLabel(status.localName)
  var peerName = peerInfo(peer, status.localAddress, status.localName, status.devices).label
  var alreadyHere = previous.connected && previous.controlConnection && previous.controlConnection.stage === "ready"
  return { kind: "pairedAlongside", device: alreadyHere ? peerName : localName, peer: alreadyHere ? localName : peerName }
}

function fleetOutcome(previous, status) {
  if (status.fleetOutcome) {
    var before = previous.fleetOutcome
    return previous.ok && !(before && before.atMs === status.fleetOutcome.atMs) ? status.fleetOutcome : null
  }
  var asked = previous.fleet && previous.fleet.routing, routing = status.fleet && status.fleet.routing
  if (!asked || !routing || asked.busy !== true || (routing.phase !== "success" && routing.phase !== "failed")) return null
  var ok = routing.phase === "success", peer = normalizeAddress(ok ? routing.peer : asked.peer), retain = normalizeAddress(routing.retain)
  var result = ROUTE_REQUESTING_PHASES.indexOf(asked.phase) >= 0
    ? (ok ? (peer && retain === peer ? "joined_alongside" : "joined")
      : routing.error === "peer_busy" ? "peer_busy" : routing.error === "control_unavailable" ? "peer_unavailable" : "join_failed")
    : (ok ? (status.localAddress && retain === normalizeAddress(status.localAddress) ? "admitted_alongside" : "admitted") : "admit_failed")
  return { atMs: 0, result: result, peer: peer, retain: retain }
}

function backgroundJoin(status) {
  if (status.ownershipIntent === "claim") return false
  var control = status.controlConnection || {}
  return routeRequesting(status.fleet && status.fleet.routing) || (!control.recovering && controlOpening(control))
}

function acquiringPlayback(status) {
  var claiming = status.ownershipIntent === "claim"
  if (routeRequesting(status.fleet && status.fleet.routing) && (claiming || status.wantOmarchySeat === true)) return true
  return claiming && (LIFECYCLE_ACQUIRING_STATES.indexOf((status.connectionLifecycle || {}).state) >= 0 || (status.nativeHandoff || {}).connecting === true)
}

function statusCaptionChanged(lastLogged, next) {
  var message = String(next || "").trim()
  return message !== "" && message !== String(lastLogged || "").trim()
}
function intOr(value, fallback) { var n = parseInt(value, 10); return isFinite(n) ? n : fallback }
function boolOr(value, fallback) { return value === undefined ? fallback : value === true }

function accessoriesList(raw) {
  if (!Array.isArray(raw)) return []
  var out = []
  for (var i = 0; i < raw.length; i++) {
    var entry = raw[i]
    if (!entry || typeof entry !== "object") continue
    var address = normalizeAddress(entry.address)
    if (!/^([0-9A-F]{2}:){5}[0-9A-F]{2}$/.test(address)) continue
    var caseRaw = podFrom(entry["case"])
    out.push({
      address: address, deviceName: String(entry.device_name || ""), modelName: String(entry.model_name || ""),
      isHeadset: entry.is_headset === true || [7, 8, 12].indexOf(entry.model_int) >= 0,
      lastAdvertisementMs: Number(entry.last_advertisement_ms || 0),
      headsetWorn: entry.headset && entry.headset.available === true && typeof entry.headset.worn === "boolean" ? entry.headset.worn : null,
      selected: entry.selected === true, keysReady: entry.keys_ready === true, lidState: intOr(entry.lid_state, LID_UNKNOWN),
      left: podFrom(entry.left), right: podFrom(entry.right), caseBattery: { level: caseRaw.level, charging: caseRaw.charging }
    })
  }
  return out
}

function nearbyAccessory(accessories, nowMs) {
  function priority(e) { return e.isHeadset ? 1 : e.lidState === LID_OPEN ? 0 : 2 }
  var candidates = (accessories || []).filter(function (e) {
    if (e.selected) return false
    if (e.isHeadset) return e.lastAdvertisementMs > 0 && Math.max(0, Number(nowMs) - e.lastAdvertisementMs) < TELEMETRY_EXPIRY_MS
    return e.lidState === LID_OPEN || e.lidState === LID_CLOSED
  }).sort(function (a, b) { return priority(a) - priority(b) || a.address.localeCompare(b.address) })
  if (!candidates.length) return null
  var e = candidates[0], leftOut = e.left.inEar || e.left.outOfCase, rightOut = e.right.inEar || e.right.outOfCase
  return {
    address: e.address, label: e.modelName || e.deviceName || "AirPods", isHeadset: e.isHeadset, headsetWorn: e.headsetWorn,
    caseState: e.isHeadset ? "" : e.lidState === LID_CLOSED ? "closed"
      : leftOut && rightOut ? "open-empty" : leftOut ? "open-right" : rightOut ? "open-left" : "open"
  }
}

function podFrom(raw) {
  var pod = defaultPod()
  if (!raw || typeof raw !== "object" || raw.available !== true) return pod
  pod.level = intOr(raw.level, LEVEL_UNKNOWN)
  pod.charging = raw.charging === true
  pod.inEar = raw.in_ear === true
  pod.inCase = raw.in_case === true
  pod.outOfCase = raw.in_case === false
  return pod
}

function parseStatus(raw) {
  var s = defaultStatus(), text = String(raw || "").trim()
  if (text === "") { s.lastError = "The FleetPods status file is empty"; return s }
  var p
  try { p = JSON.parse(text) } catch (e) { s.lastError = "Could not read the FleetPods status file"; return s }
  if (!p || typeof p !== "object" || p.schema_version === undefined) {
    s.lastError = "The FleetPods status file carried no schema_version"; return s
  }
  s.schemaVersion = intOr(p.schema_version, 0)
  if (s.schemaVersion > SUPPORTED_SCHEMA) {
    s.schemaTooNew = true
    s.lastError = "FleetPods speaks status schema " + s.schemaVersion + ", this panel reads " + SUPPORTED_SCHEMA
    return s
  }
  var owner = p.audio_owner || {}, vol = p.pods_volume || {}, outcome = p.fleet_outcome
  var caseRaw = podFrom(p["case"]), headsetRaw = podFrom(p.headset)
  Object.assign(s, {
    ok: true, connected: p.connected === true, earReported: p.ear_reported !== false,
    controlConnection: p.control_connection || null, connectionLifecycle: p.connection_lifecycle || null,
    reportedOwnership: [0, 1].indexOf(p.reported_ownership) >= 0 ? p.reported_ownership : -1,
    audioSourceLocal: [0, 1].indexOf(p.audio_source_local) >= 0 ? p.audio_source_local : -1,
    audioSourceType: [0, 1, 2].indexOf(p.audio_source_type) >= 0 ? p.audio_source_type : -1,
    audioOwner: { holder: ["local", "remote"].indexOf(owner.holder) >= 0 ? owner.holder : "", playing: owner.playing === true },
    audioTransportActive: p.audio_transport_active === true,
    volume: { percent: intOr(vol.percent, -1), adjustedMs: Number(vol.adjusted_ms) || 0 },
    remotePlaying: p.remote_playing === true,
    nativeHandoff: p.native_handoff && p.native_handoff.enabled === true ? p.native_handoff : null,
    ownershipIntent: String(p.ownership_intent || "none"), remotePeerCount: intOr(p.remote_peer_count, -1),
    handoffResult: String(p.handoff_result || "none"), ownershipUpdated: Number(p.ownership_updated_ms || 0),
    sourceUpdated: Number(p.source_updated_ms || 0), peerListUpdated: Number(p.peer_list_updated_ms || 0),
    deviceName: String(p.device_name || ""), modelName: String(p.model_name || ""), modelInt: intOr(p.model_int, -1),
    isProSeries: p.is_pro_series === true, isHeadset: p.is_headset === true, supportsNoiseOff: p.supports_noise_off !== false,
    supportsNoiseControl: boolOr(p.supports_noise_control, true),
    supportsAdaptive: boolOr(p.supports_adaptive, p.is_pro_series === true),
    supportsConversationalAwareness: boolOr(p.supports_conversational_awareness, p.is_pro_series === true),
    supportsOneBudANC: boolOr(p.supports_one_bud_anc, p.is_pro_series === true),
    noiseMode: intOr(p.noise_mode, NOISE_UNKNOWN), adaptiveNoiseLevel: intOr(p.adaptive_noise_level, 0),
    oneBudANC: p.one_bud_anc_mode === true, conversationalAwareness: p.conversational_awareness === true,
    earDetectionBehavior: intOr(p.ear_detection_behavior, EAR_PAUSE_ONE_OUT), lidState: intOr(p.lid_state, LID_UNKNOWN),
    bleConnectionState: intOr(p.ble_connection_state, 255), caseConfirmedDocked: p.case_confirmed_docked === true,
    waitingForPlayback: p.waiting_for_playback === true, lastAdvertisementMs: Number(p.last_advertisement_ms || 0),
    connectedPeers: addressList(p.connected_peers), localAddress: normalizeAddress(p.local_address),
    localName: String(p.local_name || ""), remoteSourceAddress: normalizeAddress(p.remote_source_address),
    rosterAudioOwner: normalizeAddress(p.roster_audio_owner), pairingKeysReady: boolOr(p.pairing_keys_ready, true),
    bluetoothPaired: boolOr(p.bluetooth_paired, true),
    bluetoothBonded: typeof p.bluetooth_bonded === "boolean" ? p.bluetooth_bonded : null,
    pairingMode: p.pairing_mode === true, pairingCandidates: intOr(p.pairing_candidates, 0),
    bluezConnected: p.bluez_connected === true, wantOmarchySeat: p.want_omarchy_seat === true,
    holdingOmarchySeat: p.holding_omarchy_seat === true,
    fleet: p.fleet && typeof p.fleet === "object" ? p.fleet : { phase: "idle" },
    fleetOutcome: outcome && typeof outcome === "object" && outcome.at_ms > 0 && outcome.result
      ? { atMs: outcome.at_ms, result: String(outcome.result), peer: normalizeAddress(outcome.peer), retain: normalizeAddress(outcome.retain) } : null,
    devices: devicesMap(p.devices), accessories: accessoriesList(p.accessories),
    left: podFrom(p.left), right: podFrom(p.right),
    caseBattery: { level: caseRaw.level, charging: caseRaw.charging },
    headset: { level: headsetRaw.level, charging: headsetRaw.charging, worn: p.headset && typeof p.headset.worn === "boolean" ? p.headset.worn : null }
  })
  s.caseLidState = intOr(p.last_known_lid_state, s.lidState)
  s.lidUpdatedMs = Number(p.lid_updated_ms === undefined ? s.lastAdvertisementMs : p.lid_updated_ms)
  s.fleetWaitingForKeyring = s.fleet.waiting_for_keyring === true
  return s
}

function availableModes(hasNoiseControl, hasOff, hasAdaptive) {
  if (!hasNoiseControl) return []
  return (hasOff ? [NOISE_OFF] : []).concat([NOISE_TRANSPARENCY], hasAdaptive ? [NOISE_ADAPTIVE] : [], [NOISE_ANC])
}
function noiseModeName(mode) { return ["Off", "Noise Cancellation", "Transparency", "Adaptive"][mode] || "Unknown" }
function noiseModeVerb(mode) { return ["noise:off", "noise:anc", "noise:transparency", "noise:adaptive"][mode] || "" }

function telemetryUnavailable(connected, lastAdvertisementMs, nowMs) {
  var last = Number(lastAdvertisementMs || 0), now = Number(nowMs || 0)
  return last > 0 && !connected && now > 0 && now - last >= TELEMETRY_EXPIRY_MS
}
function displayedBatteryLevel(level, daemonReachable, connected, lastAdvertisementMs, nowMs) {
  return !daemonReachable || telemetryUnavailable(connected, lastAdvertisementMs, nowMs) ? LEVEL_UNKNOWN : level
}
function confirmedInCase(lidState, left, right) {
  return lidState === LID_CLOSED && !!left && !!right && !left.inEar && !right.inEar
    && !!((left.charging || left.inCase) && (right.charging || right.inCase))
}
function podsInClosedCase(status) {
  var left = status.left || status.leftPod || {}, right = status.right || status.rightPod || {}
  var lid = status.iconLidState !== undefined ? status.iconLidState
    : status.caseLidState !== undefined && status.caseLidState !== LID_UNKNOWN ? status.caseLidState : status.lidState
  return !status.isHeadset && lid === LID_CLOSED && !left.inEar && !right.inEar
    && (status.caseConfirmedDocked === true || confirmedInCase(lid, left, right))
}
function elsewhereDevice(pods) {
  var addr = normalizeAddress(pods.remoteSourceAddress), peer = addr && pods.devices && pods.devices[addr]
  return peer && peer.kind === "apple" ? peer.label || "" : ""
}
function connectionElsewhere(connected, bleState, lastAdvertisementMs, nowMs, disconnectedMs, bluezConnected) {
  var last = Number(lastAdvertisementMs || 0), age = Number(nowMs || 0) - last
  return !connected && !bluezConnected && last > 0 && last > Number(disconnectedMs || 0)
    && age >= 0 && age < 20000 && [4, 5, 6, 7, 9].indexOf(bleState) !== -1
}
function budsOut(lidState, left, right, lastAdvertisementMs, nowMs, connected, nearbyMs, caseBattery) {
  left = left || defaultPod(); right = right || defaultPod()
  if (left.inEar || right.inEar) return true
  if (lidState === LID_CLOSED) return false
  if (caseBattery && caseBattery.level !== LEVEL_UNKNOWN && left.charging && right.charging) return false
  var last = Number(lastAdvertisementMs || 0), now = Number(nowMs || 0)
  return !!connected || (last > 0 && now > 0 && now - last < (nearbyMs || 20000) && lidState === LID_OPEN)
}
function rememberPodPlacement(pod, previous) {
  if (pod && (pod.inEar || pod.outOfCase === true)) return false
  if (pod && pod.inCase === true) return true
  return previous === true || previous === false ? previous : null
}
function casePlacementKnown(status) {
  if (status.isHeadset) return true
  var lid = status.iconLidState === undefined ? status.caseLidState : status.iconLidState
  return lid === LID_OPEN || lid === LID_CLOSED || [status.left, status.right].some(function(p) { return p && (p.inEar || p.inCase || p.outOfCase) })
}
function caseIconState(isHeadset, lidState, left, right, previousState, hadInEar,
                       lastAdvertisementMs, nowMs, nearbyMs, connected, earReported, unpaired, rememberedPlacement) {
  left = left || defaultPod(); right = right || defaultPod()
  if (isHeadset) return ""
  if ((unpaired === true && lidState === LID_UNKNOWN) || (connected === false && Number(lastAdvertisementMs) === 0)
      || telemetryUnavailable(connected, lastAdvertisementMs, nowMs)) return "closed"
  var leftOut = rememberPodPlacement(left, rememberedPlacement && rememberedPlacement.left) === false
  var rightOut = rememberPodPlacement(right, rememberedPlacement && rememberedPlacement.right) === false
  if (!rememberedPlacement && earReported === false && !left.outOfCase && !right.outOfCase && !left.inCase && !right.inCase)
    return previousState
  var last = Number(lastAdvertisementMs || 0), now = Number(nowMs || 0)
  var stale = now > 0 && last > 0 && now - last >= (nearbyMs || 20000)
  if (stale && ((!leftOut && !rightOut) || (!connected && (left.charging || right.charging)))) return "closed"
  if (leftOut && rightOut) return ""
  if (leftOut) return "open-right"
  if (rightOut) return "open-left"
  if (lidState === LID_CLOSED) return "closed"
  if (lidState === LID_OPEN) return "open"
  if (["open", "open-left", "open-right", "open-empty"].indexOf(previousState) >= 0 || hadInEar) return "open"
  return "closed"
}

function normalizeAddress(value) { return String(value || "").replace(/-/g, ":").toUpperCase() }
function addressList(value) { return value && value.length ? Array.prototype.map.call(value, normalizeAddress) : [] }
function devicesMap(list) {
  var map = {}
  if (!list) return map
  var entries = Array.isArray(list) ? list.map(function (item) { return [item && item.address, item] })
    : Object.keys(list).map(function (key) { return [list[key] && list[key].address || key, list[key]] })
  for (var i = 0; i < entries.length; i++) {
    var row = entries[i][1] || {}, id = normalizeAddress(entries[i][0])
    if (!id) continue
    var out = { label: row.label || id, kind: row.kind || "unknown" }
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
  if (names[id]) {
    var d = names[id], peer = { address: id, label: d.label || id, kind: d.kind || "unknown" }
    if (d.discovered === true) peer.discovered = true
    if (typeof d.fleetEnrolled === "boolean") peer.fleetEnrolled = d.fleetEnrolled
    if (typeof d.nearby === "boolean") peer.nearby = d.nearby
    return peer
  }
  return { address: id, label: "Unknown", kind: "unknown" }
}
function knownRoster(extraNames) {
  var names = extraNames || {}, out = [], seen = {}
  for (var extra in names) {
    var id = normalizeAddress(extra)
    if (id && !seen[id]) { seen[id] = true; out.push(peerInfo(id, "", "", extraNames)) }
  }
  return out
}
function isKnownApplePeer(address, extraNames) {
  var id = normalizeAddress(address), device = id && extraNames && extraNames[id]
  if (!device || device.kind !== "apple") return false
  var label = String(device.label || "").trim()
  return !!device.model || (!!label && label !== "Unknown" && label !== "Apple device" && normalizeAddress(label) !== id)
}
function appleOccupantAddress(connectedPeers, extraNames, remoteSourceAddress) {
  var peers = connectedPeers || [], source = normalizeAddress(remoteSourceAddress)
  if (isKnownApplePeer(source, extraNames) && peers.indexOf(source) !== -1) return source
  for (var i = 0; i < peers.length; i++) if (isKnownApplePeer(peers[i], extraNames)) return normalizeAddress(peers[i])
  return source && isKnownApplePeer(source, extraNames) ? source : ""
}
function applePadDevices(connectedPeers, extraNames, remoteSourceAddress) {
  var address = appleOccupantAddress(connectedPeers, extraNames, remoteSourceAddress)
  if (!address) return []
  var device = peerInfo(address, "", "", extraNames)
  device.onAcl = (connectedPeers || []).indexOf(address) !== -1
  return [device]
}
function availableDevices(kind, connectedPeers, extraNames, localAddress, remoteSourceAddress, localOnAcl) {
  var seated = {}, local = normalizeAddress(localAddress), peers = connectedPeers || []
  if (local && (kind !== "omarchy" || localOnAcl !== false)) seated[local] = true
  if (kind === "omarchy") {
    peers.forEach(function (a) { var p = peerInfo(a, local, "", extraNames); if (p.kind === "omarchy" && !p.discovered) seated[p.address] = true })
  } else applePadDevices(peers, extraNames, remoteSourceAddress).forEach(function (d) { seated[d.address] = true })
  return knownRoster(extraNames).filter(function (d) {
    if (d.kind !== kind || seated[d.address]) return false
    if (kind === "omarchy" && d.discovered && d.nearby === false && peers.indexOf(d.address) === -1) return false
    var label = String(d.label || "").trim()
    return kind !== "apple" || (!!label && label !== "Apple device" && label !== "Unknown" && normalizeAddress(label) !== d.address)
  }).sort(function (a, b) {
    return (Number(!!b.discovered) - Number(!!a.discovered))
      || (kind === "apple" ? Number(!!extraNames[b.address].model) - Number(!!extraNames[a.address].model) : 0)
  })
}
function seatOccupants(connectedPeers, localAddress, localName, extraNames, linuxOnAcl, remoteSourceAddress) {
  var peers = connectedPeers || [], local = normalizeAddress(localAddress), names = Object.assign({}, extraNames || {})
  if (local) names[local] = { label: hostLabel(localName), kind: "omarchy" }
  var omarchy = []
  peers.forEach(function (a) {
    var info = peerInfo(a, local, localName, extraNames)
    info.onAcl = true
    if (info.kind === "omarchy" && !info.discovered) omarchy.push(info)
  })
  if (local && linuxOnAcl !== false) {
    var self = peerInfo(local, local, localName, extraNames)
    self.onAcl = linuxOnAcl === true
    var existing = omarchy.find(function (d) { return d.address === local })
    if (existing) existing.onAcl = self.onAcl; else omarchy.push(self)
  }
  return { apple: applePadDevices(peers, names, remoteSourceAddress), omarchy: omarchy }
}
function podsNearby(lastAdvertisementMs, lidState, nowMs, nearbyMs) {
  var last = Number(lastAdvertisementMs || 0)
  return lidState !== LID_CLOSED && last > 0 && (nowMs || Date.now()) - last < (nearbyMs || 20000)
}

function controlConnectionLabel(connection, accessory) {
  accessory = accessory || "AirPods"
  if (!connection) return ""
  if (connection.peer_reconnect) return "Trying to reconnect the Apple device..."
  var stage = connection.stage
  if (!stage || stage === "idle" || stage === "ready") return ""
  if (stage === "waiting") return "Waiting for the case to open or a bud to be removed."
  if (stage === "interrupted") return "Disconnected. Waiting for activity or Play."
  if (stage === "failed") return accessory + " connection unavailable" + (connection.reason ? " (" + connection.reason + ")" : "") + ". Waiting for desktop activity."
  if (connection.recovering || stage === "retrying")
    return "Retrying connection" + (connection.retry > 0 ? " (" + connection.retry + " of " + connection.retry_limit + ")" : "") + "..."
  return "Connecting to " + accessory + "."
}
function caseQuietConnection(connection, inCase) {
  if (!inCase || !connection || connection.peer_reconnect) return connection
  return connection.recovering || connection.stage === "retrying" || connection.stage === "interrupted"
    ? Object.assign({}, connection, { stage: "idle", recovering: false }) : connection
}
function connectionAttempt(connection) {
  if (!connection || connection.peer_reconnect) return null
  var stage = connection.stage
  if (!stage || ["idle", "ready", "waiting", "failed", "interrupted"].indexOf(stage) >= 0) return null
  var retrying = connection.recovering || stage === "retrying"
  var count = connection.retry > 0 ? " " + connection.retry + " of " + connection.retry_limit : ""
  return { detail: retrying ? "(Retrying" + count + ")" : "" }
}
function connectingLine(detail, dots, connected, device, accessory) {
  accessory = accessory || "AirPods"
  if (connected) return "Connecting to " + accessory + "... Connected!"
  var marks = ".".repeat(dots)
  return "Connecting " + (device ? device + " " : "") + "to " + accessory + (detail ? (marks + "   ").slice(0, 3) + " " + detail : marks)
}
function connectionLog(connection, refreshing, caption, phase, accessory) {
  var progress = controlConnectionLabel(connection), ready = connection && connection.stage === "ready" && !connection.peer_reconnect
  var hidden = connection && !connection.peer_reconnect && ["waiting", "failed", "interrupted"].indexOf(connection.stage) >= 0
  var connectionEvent = accessoryEvent(ready ? { kind: "connected" } : progress && !hidden ? { kind: "connection", connection: connection } : null, accessory)
  var statusEvent = accessoryEvent(progress || refreshing || (ready && caption && caption.kind === "inCase") ? null : caption, accessory)
  return { connection: statusText(connectionEvent), connectionEvent: connectionEvent, status: statusText(statusEvent), statusEvent: statusEvent, phase: progress ? "" : phase }
}

function audioOwner(status) {
  var owner = status.connected && status.audioOwner
  if (owner && owner.holder) return owner
  if (transportPlaybackConfirmed(status)) return { holder: "local", playing: true }
  return owner || { holder: "", playing: false }
}
function transportPlaybackConfirmed(status) {
  if (status.transportPlaybackConfirmed === true) return true
  var owner = status.connected && status.audioOwner
  if (owner && owner.holder && !(owner.holder === "local" && owner.playing)) return false
  var audio = status.nativeHandoff
  return !!(status.bluezConnected === true && status.audioTransportActive === true && audio && audio.audio_active === true
    && audio.audio_output === "airpods" && audio.yielded !== true && !podsDocked(status))
}
function podsDocked(status) {
  var left = status.left || {}, right = status.right || {}
  return !status.isHeadset && !left.inEar && !right.inEar && (status.caseConfirmedDocked === true || (left.inCase === true && right.inCase === true))
}
function playingOn(status, holder) { var o = audioOwner(status); return o.playing && o.holder === holder }
function confirmedLocalPlayback(status) {
  var a = status.nativeHandoff
  return !!(a && a.audio_active && a.audio_output === "airpods" && playingOn(status, "local"))
}

function audioRouteState(previous, status) {
  previous = previous || { initialized: false, output: "", audible: "", message: "", event: null }
  var shared = status.connected ? null : fleetRosterView(status)
  var fleetSource = shared && !shared.pending && shared.sourcePlaying ? shared.sourceAddress : ""
  if (fleetSource && String(previous.audible || "").indexOf("remote:") !== 0)
    previous = Object.assign({}, previous, { initialized: true, audible: "remote:" + fleetSource, guessed: false })
  var native = status.nativeHandoff || {}, output = native.audio_output || previous.output
  var remote = !!fleetSource || playingOn(status, "remote"), address = fleetSource || normalizeAddress(status.remoteSourceAddress)
  if (remote && !address && String(previous.audible || "").indexOf("remote:") === 0) address = previous.audible.slice(7)
  var audible = remote ? "remote:" + address
    : native.audio_active === true && native.audio_output === "airpods" && (native.audio_state === "playing" || confirmedLocalPlayback(status)) ? "local:airpods" : ""
  if (!previous.initialized) return { initialized: !!(output || audible), output: output, audible: audible || (output ? "local:" + output : ""), guessed: !audible, message: "", event: null }
  var event = previous.event || null
  if (audible && previous.guessed && remote)
    return { initialized: true, output: output, audible: audible, guessed: false, message: statusText(event), event: event }
  if (audible && audible !== previous.audible) {
    event = null
    var local = normalizeAddress(status.localAddress)
    var device = local ? peerInfo(local, local, status.localName, status.devices).label : hostLabel(status.localName)
    if (remote) {
      var peer = status.devices && status.devices[address]
      event = { kind: "audioTaken", device: peer && peer.label ? peer.label : "Apple device" }
    } else if (output === "airpods") event = { kind: "audioTaken", device: device }
  }
  return { initialized: true, output: output, audible: audible || previous.audible, guessed: previous.guessed && !audible, message: statusText(event), event: event }
}

function audioFailure(reason) {
  var message = String(reason || "").trim()
  return ["ownership_changed", "playback_stopped", "playback_paused"].indexOf(message) >= 0 ? "" : message
}
function audioFailureMessage(reason, connected, device) {
  var message = audioFailure(reason)
  var detail = message === "profile_error:org.bluez.Error.InProgress" ? "audio connection is still busy"
    : message.indexOf("profile_error:") === 0 ? "audio connection failed"
    : message === "audio_profile_timeout" ? "audio connection timed out"
    : message === "audio_route_timeout" ? "audio output selection timed out"
    : message.indexOf("audio_operation_timeout:") === 0 ? "audio routing timed out"
    : message.indexOf("audio_operation_failed:") === 0 ? "audio routing failed"
    : message === "audio_timeout" ? "audio playback did not start" : ""
  if (!detail) return message
  return (connected ? (device || "AirPods") + " connected; " + detail : detail.charAt(0).toUpperCase() + detail.slice(1)) + "."
}
function idleAudioReady(status) {
  var audio = status.nativeHandoff
  return !!(status.connected === true && status.controlConnection && status.controlConnection.stage === "ready"
    && audio && audio.audio_output === "airpods" && !audio.connecting && !audioFailure(audio.failure)
    && (status.reportedOwnership === -1 || status.reportedOwnership === 1)
    && status.sourceUpdated > 0 && status.audioSourceLocal === 1 && status.audioSourceType === 0
    && (status.left.inEar || status.right.inEar))
}
function localAudio(state, failure, worn, playbackConfirmed, device, idleOwnerConfirmed) {
  if (playbackConfirmed && !audioFailure(failure)) return { text: playingLabel(device, "Omarchy"), fleet: true }
  if (!state || state === "ready") return { text: fleetLabel("Omarchy", device), fleet: true }
  if (state === "playing") return { text: playingLabel(device, "Omarchy"), fleet: true }
  if (audioFailure(failure)) return { text: "Audio needs attention", fleet: false }
  if (state === "unavailable" && idleOwnerConfirmed) return { text: fleetLabel("Omarchy", device), fleet: true }
  if (state === "unavailable" && worn === false) return { text: "Connected", fleet: false }
  var states = { routing: "Routing audio", starting: "Starting audio", profile_missing: "Preparing audio", output_elsewhere: "Another output selected" }
  return state === "remote" ? { text: fleetLabel("Omarchy", device), fleet: true }
    : { text: states[state] || "Audio unavailable", fleet: false }
}

function domainEvent(linuxHeld, appleDevices, omarchyDevices, holdingOmarchySeat, disconnected, takingSeat, ownershipUnknown, bluezConnected) {
  var omarchy = (omarchyDevices && omarchyDevices[0] && omarchyDevices[0].label) || "this machine"
  if (takingSeat) return { kind: "claiming", device: omarchy }
  if (holdingOmarchySeat) return { kind: "reclaiming" }
  if (disconnected) return { kind: bluezConnected ? "controlPending" : "notConnected", device: omarchy }
  if (ownershipUnknown) return null
  if (linuxHeld) return { kind: "audioOn", device: omarchy }
  return omarchyDevices && omarchyDevices.length ? { kind: "appleHasAudio", device: omarchy, seated: omarchyDevices[0].onAcl === true } : { kind: "appleHasAudio", device: "" }
}
function linuxHeld(status) { return audioOwner(status).holder === "local" }
function remoteOmarchyAudio(status) {
  if (!playingOn(status, "remote")) return false
  var peer = status.devices && status.devices[normalizeAddress(status.remoteSourceAddress)]
  return !!peer && peer.kind === "omarchy"
}
function sourcePlaying(status) { return audioOwner(status).playing }
function rosterOwnerOfKind(status, kind) {
  if (!status.connected || sourcePlaying(status)) return ""
  var owner = normalizeAddress(status.rosterAudioOwner)
  if (!owner) return ""
  if (owner === normalizeAddress(status.localAddress)) return kind === "omarchy" ? owner : ""
  var peer = status.devices && status.devices[owner]
  return peer && peer.kind === kind ? owner : ""
}
function omarchyRosterOwner(status) { return rosterOwnerOfKind(status, "omarchy") }
function appleRosterOwner(status) { return rosterOwnerOfKind(status, "apple") }
function appleOwnsAudio(status) {
  if (!status.connected || remoteOmarchyAudio(status)) return false
  var owner = audioOwner(status)
  return owner.playing ? owner.holder !== "local" : owner.holder === "remote" && omarchyRosterOwner(status) === ""
}
function fleetLabel(fleet, member) { return fleet + " fleet" + (member ? " · " + member : "") }
function playingLabel(member, fleet) { return fleetLabel(fleet, member) + " · Playing" }

function connectionPresentation(status, previous, nowMs) {
  var refreshWaitMs = 5000, memoryMaxAgeMs = 120000, fleetMemoryMs = 30000
  previous = previous || {}
  var remembered = previous.lastKnown && nowMs - previous.lastKnown.seenMs < memoryMaxAgeMs ? previous.lastKnown : null
  var docked = status.caseConfirmedDocked || confirmedInCase(status.caseLidState, status.left, status.right)
  if (docked) remembered = null
  var directRoster = status.connected && status.peerListUpdated > 0
  var rosterUnknown = !directRoster && (previous.rosterUnknown === true || (!status.connected && !!previous.lastKnown))
  var shared = !docked && !directRoster ? fleetRosterView(status) : null
  var observingFleet = shared && !status.connected && !bluetoothSetupPending(status) && !joinReleased(status)
  if (shared) remembered = { fromFleet: true, unconfirmed: true, seenMs: nowMs, seats: shared.seats, linuxHeld: false, label: shared.sourceLabel || shared.reporterLabel }
  if (remembered && remembered.fromFleet && directRoster) remembered = null
  var lastAudio = previous.lastAudio || null
  if (shared && !shared.pending) lastAudio = { appleOwnsAudio: shared.appleOwnsAudio, sourceAddress: shared.sourceAddress, playing: shared.sourcePlaying, seenMs: nowMs }
  var holder = audioOwner(status).holder, owner = holder === "local" ? 1 : holder === "remote" ? 0 : -1
  var rosterLaptop = owner === 0 && !appleOwnsAudio(status) && !remoteOmarchyAudio(status) ? omarchyRosterOwner(status) : ""
  var ownerAddress = owner === 1 ? normalizeAddress(status.localAddress) : rosterLaptop || normalizeAddress(status.remoteSourceAddress)
  if (owner === 0 || owner === 1) lastAudio = { appleOwnsAudio: owner === 0 && appleOwnsAudio(status), seenMs: nowMs, sourceAddress: ownerAddress, playing: audioOwner(status).playing }
  if (owner === -1 && directRoster && lastAudio && !(status.connectedPeers || []).some(function (a) { return normalizeAddress(a) === lastAudio.sourceAddress })) lastAudio = null
  var audio = owner === -1 && lastAudio && nowMs - lastAudio.seenMs < AUDIO_CARRY_MS ? lastAudio : null
  if ((owner === 0 || owner === 1) && !docked && !(remembered && remembered.fromFleet)) {
    var seats = seatOccupants(status.connectedPeers, status.localAddress, status.localName, status.devices, status.connected, status.remoteSourceAddress)
    var remoteOmarchy = remoteOmarchyAudio(status), omarchy = owner === 1 || remoteOmarchy || rosterLaptop !== ""
    var activeDevices = omarchy ? seats.omarchy : seats.apple
    remembered = {
      linuxHeld: omarchy, seenMs: nowMs, seats: seats, appleOwnsAudio: owner === 0 && !omarchy,
      sourceAddress: ownerAddress, playing: audioOwner(status).playing,
      label: remoteOmarchy || rosterLaptop ? peerInfo(rosterLaptop || status.remoteSourceAddress, status.localAddress, status.localName, status.devices).label
        : activeDevices.length ? activeDevices[0].label : omarchy ? "Omarchy" : "Apple device"
    }
  }
  var routing = status.fleet && status.fleet.routing
  if (remembered && remembered.fromFleet) {
    var joining = status.connected || bluetoothSetupPending(status) || controlOpening(status.controlConnection || {}) || (routing && routing.busy)
    var remaining = Math.max(0, fleetMemoryMs - (nowMs - remembered.seenMs))
    var provisional = !observingFleet && joining && remaining > 0 ? Object.assign({}, remembered) : null
    if (provisional && (status.connected || bluetoothSetupPending(status) || joinReleased(status) || (routing && routing.phase === "success"))) {
      var helper = routing && routing.peer ? normalizeAddress(routing.peer) : "", kept = routing && routing.retain ? normalizeAddress(routing.retain) : ""
      var stays = function (d) { var a = normalizeAddress(d.address); return kept ? a === kept : a !== helper }
      provisional.seats = { apple: kept ? remembered.seats.apple.filter(stays) : remembered.seats.apple,
        omarchy: helper || kept ? remembered.seats.omarchy.filter(stays) : directJoin(status) ? remembered.seats.omarchy : [] }
      provisional.localWaiting = true
    }
    return { waiting: !!provisional, startedMs: remembered.seenMs, remainingMs: provisional ? remaining : 0,
      refreshing: !!provisional, lastKnown: remaining > 0 ? remembered : null, snapshot: provisional, lastAudio: lastAudio, audio: audio, rosterUnknown: rosterUnknown }
  }
  var handingOver = (routing && (routing.busy || (routing.phase === "success" && previous.snapshot && previous.snapshot.handover)))
    || (status.controlConnection && status.controlConnection.peer_reconnect)
  if (remembered && !remembered.fromFleet && handingOver && !status.connected && nowMs - remembered.seenMs < fleetMemoryMs) {
    var handover = Object.assign({}, remembered, {
      handover: true, linuxHeld: false,
      peerLabel: routing && routing.peer ? peerInfo(routing.peer, status.localAddress, status.localName, status.devices).label : "",
      seats: { apple: remembered.seats.apple, omarchy: remembered.seats.omarchy.filter(function (d) { return normalizeAddress(d.address) !== normalizeAddress(status.localAddress) }) }
    })
    return { waiting: false, startedMs: remembered.seenMs, remainingMs: fleetMemoryMs - (nowMs - remembered.seenMs),
      refreshing: true, lastKnown: remembered, snapshot: handover, lastAudio: lastAudio, audio: audio, rosterUnknown: rosterUnknown }
  }
  var waiting = status.connected && owner !== 0 && owner !== 1 && !status.wantOmarchySeat && !status.holdingOmarchySeat && !docked
  var startedMs = waiting && previous.waiting ? previous.startedMs : nowMs
  var remainingMs = waiting ? Math.max(0, refreshWaitMs - (nowMs - startedMs)) : 0
  var snapshot = remainingMs > 0 ? remembered : null
  if (snapshot && (status.connected || status.bluezConnected))
    snapshot = Object.assign({}, snapshot, { seats: seatOccupants(status.connectedPeers, status.localAddress, status.localName, status.devices, true, status.remoteSourceAddress) })
  return { waiting: waiting, startedMs: startedMs, remainingMs: remainingMs, refreshing: remainingMs > 0, lastKnown: remembered, snapshot: snapshot, lastAudio: lastAudio, audio: audio, rosterUnknown: rosterUnknown }
}

function elideError(text) {
  var value = String(text || "").replace(/\s+/g, " ").trim()
  return value.length > MAX_ERROR_CHARS ? value.substring(0, ELIDED_ERROR_CHARS) + "…" : value
}
function localSeatConnected(status) {
  var control = status.controlConnection || {}
  return transportPlaybackConfirmed(status) || (status.connected === true && (!control.stage || control.stage === "ready"))
}
function joinReleased(status) {
  var routing = status.fleet && status.fleet.routing
  if (!routing) return false
  if (routing.phase === "connecting" || routing.phase === "waiting_completion") return true
  var roster = status.fleet.roster, source = roster ? normalizeAddress(roster.audio_source) : ""
  return routing.phase === "waiting_admission" && !!routing.peer && !(roster && roster.audio_idle === true && !!source) && source !== normalizeAddress(routing.peer)
}

function seatAudioOwner(status, fleet, previous, carried) {
  var docked = podsDocked(status)
  var from = function (source, apple, address, playing) {
    return { from: source, apple: !!apple, omarchy: !apple && !!address, address: address || "", playing: playing === true && !docked }
  }
  if (fleet && !fleet.pending) return from("fleet", fleet.appleOwnsAudio, fleet.sourceAddress, fleet.sourcePlaying)
  if (previous && previous.handover) return from("handover", previous.appleOwnsAudio, previous.sourceAddress, previous.playing)
  if (carried) return from("carried", carried.appleOwnsAudio, carried.sourceAddress, carried.playing)
  var omarchyOwner = omarchyRosterOwner(status), appleOwner = appleRosterOwner(status), appleAudio = appleOwnsAudio(status)
  var omarchyAudio = !!(status.audioHere || status.remoteOmarchyAudio || omarchyOwner !== "" || (status.idleAudioReady && !appleAudio))
  var address = status.localPlaybackConfirmed ? status.localAddress : appleOwner !== "" ? appleOwner
    : status.remoteOmarchyAudio || appleAudio ? status.remoteSourceAddress : omarchyOwner !== "" ? omarchyOwner : omarchyAudio ? status.localAddress : ""
  var remoteRosterPlaying = status.remotePlaying === true && (appleOwner !== "" || (omarchyOwner !== "" && omarchyOwner !== normalizeAddress(status.localAddress)))
  return { from: "live", apple: appleOwner !== "" || appleAudio, omarchy: omarchyAudio, address: address || "",
    playing: !docked && (audioOwner(status).playing === true || remoteRosterPlaying) }
}
function fleetViewSubtitle(view) {
  var fleet = view.omarchyOwnsAudio ? "Omarchy" : view.appleOwnsAudio ? "Apple" : ""
  return !fleet ? "Connected nearby" : view.sourcePlaying ? playingLabel(view.sourceLabel, fleet) : fleetLabel(fleet, view.sourceLabel)
}
function bluetoothSetupPending(status) {
  var control = status.controlConnection
  return status.bluezConnected === true && (!control || !control.stage || controlOpening(control))
}
function directJoin(status) { var r = status.fleet && status.fleet.routing; return !!r && !r.busy && r.phase === "idle" }
function fleetSeatView(status) { return status.connected || bluetoothSetupPending(status) || joinReleased(status) ? null : fleetRosterView(status) }

function fleetRosterView(status) {
  var roster = status.fleet && status.fleet.roster
  if (!roster || !roster.reporter || !roster.peers || !roster.peers.length) return null
  var peers = addressList(roster.peers), local = normalizeAddress(status.localAddress)
  if (peers.length > 2 || peers.indexOf(normalizeAddress(roster.reporter)) < 0 || peers.indexOf(local) >= 0) return null
  var names = Object.assign({}, status.devices || {})
  if (local) names[local] = { label: hostLabel(status.localName), kind: "omarchy", nearby: true }
  var source = !roster.pending && peers.indexOf(normalizeAddress(roster.audio_source)) >= 0 ? normalizeAddress(roster.audio_source) : ""
  var sourcePeer = source ? peerInfo(source, local, status.localName, names) : null
  return {
    seats: seatOccupants(peers, "", "", names, false, source),
    availableApple: availableDevices("apple", peers, names, "", source),
    availableOmarchy: availableDevices("omarchy", peers, names, "", source),
    appleOwnsAudio: !!sourcePeer && sourcePeer.kind === "apple",
    omarchyOwnsAudio: !!sourcePeer && sourcePeer.kind === "omarchy",
    sourceAddress: source, sourceLabel: sourcePeer ? sourcePeer.label : "",
    sourcePlaying: !!sourcePeer && roster.audio_idle !== true && !podsDocked(status),
    reporterLabel: peerInfo(roster.reporter, local, status.localName, names).label, pending: roster.pending === true
  }
}

function seatPresentation(status, takingOmarchySeat, heldOmarchySeat) {
  var connection = status.connectionPresentation || {}, caseClosed = podsInClosedCase(status), docked = podsDocked(status) || caseClosed
  var local = normalizeAddress(status.localAddress), localConnected = status.daemonReachable && localSeatConnected(status)
  var fleet = status.daemonReachable ? fleetSeatView(status) : null
  var refreshing = !!(status.daemonReachable && !transportPlaybackConfirmed(status) && connection.refreshing
    && ((!takingOmarchySeat && !status.connecting) || (connection.snapshot && connection.snapshot.unconfirmed) || (status.controlConnection && status.controlConnection.peer_reconnect)))
  var previous = refreshing ? connection.snapshot : null
  var seatMap = seatOccupants(status.connectedPeers, status.localAddress, status.localName, status.devices, localConnected, status.remoteSourceAddress)
  if (!localConnected) seatMap.omarchy = seatMap.omarchy.filter(function (d) { return d.address !== local })
  var seats = fleet ? fleet.seats : previous ? previous.seats : seatMap
  if (!localConnected) seats = { apple: seats.apple, omarchy: seats.omarchy.filter(function (d) { return d.address !== local }) }
  var localWaiting = !!previous && !!previous.localWaiting
  var omarchyOwner = status.daemonReachable ? omarchyRosterOwner(status) : "", appleOwner = status.daemonReachable ? appleRosterOwner(status) : ""
  var ownerUnknown = !linuxHeld(status) && omarchyOwner === "" && appleOwner === "" && !status.remoteOmarchyAudio && !appleOwnsAudio(status) && !takingOmarchySeat
  var owner = status.daemonReachable ? seatAudioOwner(status, fleet, previous, connection.audio) : { from: "", apple: false, omarchy: false, address: "", playing: false }
  if (!localConnected && owner.address === local) owner = { from: "", apple: false, omarchy: false, address: "", playing: false }
  var directRoster = status.connected && status.peerListUpdated > 0
  var carriedApple = !fleet && !previous && owner.from === "carried" && owner.apple && !directRoster && connection.lastKnown
    ? connection.lastKnown.seats.apple.find(function (d) { return normalizeAddress(d.address) === owner.address }) : null
  if (carriedApple && seats.apple.length === 0) seats = { apple: [Object.assign({}, carriedApple)], omarchy: seats.omarchy }
  var rememberedApple = connection.lastKnown && connection.lastKnown.seats.apple || []
  var appleSeatUnknown = !!status.daemonReachable && !transportPlaybackConfirmed(status) && !directRoster
    && (!localConnected || connection.rosterUnknown) && !fleet && !(previous && (previous.handover || previous.fromFleet)) && !docked
    && (seats.apple.length > 0 || rememberedApple.length > 0 || Object.keys(status.devices || {}).some(function (a) { return status.devices[a].kind === "apple" }))
  if (appleSeatUnknown) { seats = { apple: [], omarchy: seats.omarchy }; owner = { from: "", apple: false, omarchy: false, address: "", playing: false }; carriedApple = null }
  var peer = carriedApple || (owner.address ? peerInfo(owner.address, status.localAddress, status.localName, status.devices) : { label: "", kind: "" })
  var seated = seats.apple.concat(seats.omarchy).map(function (d) { return d.address })
  var routing = status.fleet && status.fleet.routing
  var givingSeat = !!(routing && routing.busy && routing.peer && (routing.phase === "admitting" || routing.phase === "waiting_connection") && normalizeAddress(routing.retain) !== local)
  var switching = !!status.daemonReachable && !(fleet && !fleet.pending) && (givingSeat || !!(fleet && fleet.pending)
    || !!(previous && (previous.handover || previous.unconfirmed)) || (!takingOmarchySeat && backgroundJoin(status)))
  var replacingOmarchy = givingSeat || !!(previous && previous.handover) || !!(fleet && fleet.pending && fleet.seats.omarchy.length)
    || !!(previous && previous.unconfirmed && connection.lastKnown && connection.lastKnown.seats
      && connection.lastKnown.seats.omarchy.filter(function (d) { return normalizeAddress(d.address) !== local }).length >= (directJoin(status) ? 2 : 1))
  var takingOver = (switching && replacingOmarchy) || routeRequesting(routing)
  var names = Object.assign({}, status.devices || {})
  if (appleSeatUnknown) rememberedApple.forEach(function (d) { if (!names[d.address]) names[d.address] = { label: d.label, kind: "apple" } })
  if (local) names[local] = { label: hostLabel(status.localName), kind: "omarchy", nearby: true }
  var waiting = fleet ? fleet.availableOmarchy.slice() : availableDevices("omarchy", seated, names, local, status.remoteSourceAddress, localConnected && !localWaiting)
  if (!localConnected && local && !waiting.some(function (d) { return d.address === local })) waiting.push(peerInfo(local, local, status.localName, names))
  var control = status.controlConnection || {}
  var localAttempt = takingOmarchySeat || controlOpening(control) || routeRequesting(routing)
  var attemptKind = caseClosed ? "none" : control.peer_reconnect ? "waiting"
    : !localConnected && seats.omarchy.length === 0 ? (takingOver ? "switching" : localAttempt ? (control.recovering ? "reconnecting" : "connecting") : "none")
    : switching ? (replacingOmarchy ? "switching" : "connecting") : "none"
  var attemptLabel = { none: "", waiting: "Waiting…", switching: "Switching…", connecting: "Connecting…", reconnecting: "Reconnecting…" }[attemptKind]
  var availApple = fleet ? fleet.availableApple : availableDevices("apple", seated, names, status.localAddress, status.remoteSourceAddress)
  return {
    fleetView: fleet, previousConnection: previous, refreshingConnection: refreshing, seatMap: seatMap, seats: seats,
    localWaiting: localWaiting, ownershipUnknown: appleSeatUnknown || ownerUnknown, omarchyRosterOwner: omarchyOwner,
    appleRosterOwner: appleOwner, appleOwnsAudio: owner.apple, omarchyOwnsAudio: owner.omarchy, audioDeviceAddress: owner.address,
    audioPeer: peer, audioSubtitle: fleet && !fleet.pending ? fleetViewSubtitle(fleet) : seatAudioSubtitle(owner.omarchy, owner.apple, peer.label, peer.kind, owner.playing),
    switching: switching, takingOverOmarchy: takingOver, attempt: { kind: attemptKind, label: attemptLabel },
    omarchyTransitionLabel: attemptLabel, appleSeatUnknown: appleSeatUnknown,
    appleTrayRemembered: appleSeatUnknown || (!localConnected && !fleet && docked),
    availableApple: availApple, appleTrayAvailable: appleTrayAvailable(seats.apple, seats.omarchy, owner.apple, availApple, localConnected, owner.apple && owner.playing),
    availableOmarchy: waiting,
    linuxHeld: !!(fleet ? fleet.omarchyOwnsAudio : previous ? previous.linuxHeld && seats.omarchy.length > 0 : (localConnected && heldOmarchySeat) || status.remoteOmarchyAudio),
    viewOwnershipUnknown: appleSeatUnknown || (fleet ? !fleet.omarchyOwnsAudio && !fleet.appleOwnsAudio : previous ? !!previous.unconfirmed : ownerUnknown),
    connectedToOmarchy: !!localConnected && !localWaiting, audioPlaying: owner.playing
  }
}

function localConnectionLabel(status) {
  if (transportPlaybackConfirmed(status)) return ""
  var control = status.controlConnection || {}
  if (control.stage === "interrupted") return "Disconnected · waiting for activity or Play"
  if (status.connected || bluetoothSetupPending(status)) return control.stage && control.stage !== "ready" ? "This laptop is waiting for the AirPods to confirm" : ""
  if (status.caseConfirmedDocked || confirmedInCase(status.caseLidState, status.left, status.right)) return "AirPods in case"
  if (control.recovering || control.stage === "retrying") return "This laptop is reconnecting"
  if (controlOpening(control)) return "This laptop is connecting"
  return control.stage === "failed" ? "This laptop could not connect" : ""
}

function isPhone(label) { return String(label || "").toLowerCase().indexOf("phone") >= 0 }
function seatAudioAddress(devices, activeAddress) {
  var address = normalizeAddress(activeAddress)
  return devices.some(function (d) { return normalizeAddress(d.address) === address }) ? address
    : devices.length === 1 ? normalizeAddress(devices[0].address) : ""
}
function appleTrayAvailable(appleDevices, omarchyDevices, appleOwns, availableApple, localConnected, seatedApplePlaying) {
  var appleOnAcl = (appleDevices || []).some(function (d) { return d.onAcl === true })
  if (appleOnAcl && (appleOwns || (!seatedApplePlaying && (availableApple || []).length > 0))) return true
  return localConnected === true && !appleOnAcl && (omarchyDevices || []).some(function (d) { return d.onAcl === true }) && (availableApple || []).length > 0
}
function appleSeat(appleDevices, availableApple, activeAddress, reconnect, trayAvailable, remembered) {
  var devices = appleDevices.filter(function (d) { return d.onAcl === true })
  var waiting = trayAvailable === false && !remembered ? [] : appleDevices.filter(function (d) { return d.onAcl !== true }).concat(availableApple)
  return {
    devices: devices, waiting: waiting, showWaiting: waiting.length > 0, linkConnected: devices.length > 0,
    audioDeviceAddress: seatAudioAddress(devices, activeAddress),
    actionLabel: remembered ? "" : reconnect.busy ? (!devices.length ? "Reconnecting…" : "") : !devices.length && reconnect.connected ? "Reconnect" : "",
    actionEnabled: !remembered && reconnect.connected && reconnect.enabled && !reconnect.busy
  }
}
function omarchySeat(omarchyDevices, availableOmarchy, activeAddress, connected, linuxHeld, ownershipUnknown) {
  return {
    devices: omarchyDevices.slice(), waiting: availableOmarchy,
    showWaiting: availableOmarchy.length > 0 || (!ownershipUnknown && linuxHeld),
    linkConnected: connected || omarchyDevices.some(function (d) { return d.onAcl === true }),
    audioDeviceAddress: normalizeAddress(activeAddress), actionLabel: "", actionEnabled: true
  }
}
function seatPairHold(hold, devices, reconnectBusy) {
  var pair = devices.length === 2 ? devices.slice() : (!reconnectBusy || hold.emptied) ? [] : hold.pair
  return { pair: pair, emptied: pair.length === 2 && !devices.length }
}
function seatedDevices(devices, hold, reconnectBusy) {
  var pair = hold.pair
  var inPair = function (d) { return pair.some(function (p) { return normalizeAddress(p.address) === normalizeAddress(d.address) }) }
  if (!(reconnectBusy && pair.length === 2 && (!devices.length || (!hold.emptied && devices.length === 1 && inPair(devices[0]))))) return devices
  return pair.map(function (d) {
    return devices.length === 1 && normalizeAddress(devices[0].address) === normalizeAddress(d.address) ? devices[0] : Object.assign({}, d, { onAcl: false, standIn: true })
  })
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

function statusLogState() {
  var s = Object.assign({
    rows: [], nextId: 1, previous: {}, errors: [], started: false, caption: null, description: "", subtitle: "",
    showSeats: false, guidanceVisible: true, taking: false,
    seat: seatPresentation(Object.assign(defaultStatus(), { connectionPresentation: { refreshing: false, snapshot: null } }), false, false),
    daemonReachable: false, statusLoaded: false, lastError: "", action: "", actionUntil: 0, handedOver: null, switchFailed: null,
    disconnectedMs: 0, claimHold: false, claimSeen: false, linuxHeld: false, leaveAt: 0, seen: {}
  }, statusLogDaemonState())
  s.view = statusLogPods(s)
  return s
}
function statusLogDaemonState() {
  return {
    status: defaultStatus(), fleet: { phase: "idle" }, presentation: { refreshing: false, snapshot: null }, presentationUntil: 0,
    audioRoute: {}, joined: null, joinSuccess: null, joinedUntil: 0, pendingIntent: null, pendingUntil: 0, ownershipIntent: "none",
    wantOmarchySeat: false, nativeHandoff: false, connecting: false, connectionUpdatedMs: 0, connected: false,
    seatHold: false, seatHoldUntil: 0, lastInEarMs: -1, iconLidState: LID_UNKNOWN, localSeatHeld: false,
    connectionFailed: false, caseRecoveryQuiet: false, audioRecoveryPending: false, busyPeer: "", waitingForPeer: null,
    routeEnded: null, seatHandoff: false, handedOver: null, handedOverAddress: "", handedOverUntil: 0
  }
}

function statusLog(previous, event) {
  var s = Object.assign({}, previous || statusLogState())
  s.rows = s.rows.map(function (row) { return Object.assign({}, row) })
  var now = event.t
  s.now = now; s.routeEnded = null
  if (s.handedOverUntil && now >= s.handedOverUntil) { s.handedOver = null; s.handedOverAddress = ""; s.handedOverUntil = 0 }
  if (s.joinedUntil && now >= s.joinedUntil) { s.joined = null; s.joinedUntil = 0 }
  if (s.actionUntil && now >= s.actionUntil) { s.action = ""; s.actionUntil = 0 }
  if (s.pendingUntil && now >= s.pendingUntil) { s.pendingIntent = null; s.pendingUntil = 0 }
  if (s.seatHoldUntil && now >= s.seatHoldUntil) { if (!s.connected) s.seatHold = false; s.seatHoldUntil = 0 }
  if (s.presentationUntil && now >= s.presentationUntil) { s.presentation = Object.assign({}, s.presentation, { refreshing: false, snapshot: null, remainingMs: 0 }); s.presentationUntil = 0 }
  if (s.presentation.audio && now >= s.presentation.audio.seenMs + AUDIO_CARRY_MS) s.presentation = Object.assign({}, s.presentation, { audio: null })
  if (s.connecting && now - s.connectionUpdatedMs >= 60000) s.connecting = false

  if (event.ev === "status") statusLogApply(s, event.status, now)
  else if (event.ev === "gone") { Object.assign(s, statusLogDaemonState()); s.statusLoaded = true; s.daemonReachable = false; s.lastError = ""; s.started = true }
  else if (event.ev === "click") { s.claimHold = true; s.claimSeen = false }
  else if (event.ev === "send") {
    var optimistic = event.verb === "connect" ? "claim" : event.verb === "handoff:release" ? "release" : null
    if (optimistic) { s.pendingIntent = optimistic; s.ownershipIntent = optimistic }
    if (event.verb === "connect") s.wantOmarchySeat = true
    s.pendingUntil = now + 4000
  } else if (event.ev === "reply") { s.pendingIntent = null; s.pendingUntil = 0; s.action = event.error; s.actionUntil = now + 2200 }
  if (s.started) { statusLogPanel(s, now); statusLogRecord(s, statusLogInputs(s, now)) }
  s.view = statusLogPods(s)
  var wake = [s.joinedUntil, s.actionUntil, s.pendingUntil, s.seatHoldUntil, s.presentationUntil, s.leaveAt, s.handedOverUntil,
    s.presentation.audio ? s.presentation.audio.seenMs + AUDIO_CARRY_MS : 0].filter(function (at) { return at > 0 })
  s.wakeAt = wake.length ? Math.min.apply(null, wake) : 0
  return s
}

function statusLogApply(s, status, now) {
  var identity = function (v) { var sel = (v.accessories || []).find(function (e) { return e.selected }); return sel ? sel.address : v.deviceName || v.modelName || "" }
  if (status.ok && identity(s.status) && identity(status) && identity(s.status) !== identity(status)) {
    s.rows.forEach(function (r) { r.live = false })
    Object.assign(s, statusLogDaemonState()); s.previous = {}; s.errors = []
  }
  var pairJoined = observedFleetJoin(s.status, status), ended = fleetOutcome(s.status, status)
  s.statusLoaded = true; s.daemonReachable = true
  if (!status.ok) { Object.assign(s, statusLogDaemonState()); s.lastError = status.lastError; s.started = true; return }
  s.lastError = ""; s.started = true
  var presentation = connectionPresentation(status, s.presentation, now)
  s.localSeatHeld = localSeatConnected(status)
  var nextFleet = status.fleet || { phase: "idle" }, route = nextFleet.routing
  var giving = route && route.busy && (route.phase === "admitting" || route.phase === "waiting_connection")
  if (routeRequesting(route) || (ended && ended.result === "admit_failed") || (giving && s.handedOverAddress && normalizeAddress(route.peer) !== s.handedOverAddress)) {
    s.handedOver = null; s.handedOverAddress = ""; s.handedOverUntil = 0
  }
  if (giving || (ended && (ended.result === "admitted" || ended.result === "admitted_alongside"))) s.seatHandoff = true
  else if (localSeatConnected(status) || connectionAttempt(status.controlConnection) || routeRequesting(route) || (ended && ended.result === "admit_failed")) s.seatHandoff = false
  var retainedPeer = route && route.peer && normalizeAddress(route.retain) === normalizeAddress(route.peer)
  var localPair = pairJoined && (!(s.status.connected && s.status.controlConnection && s.status.controlConnection.stage === "ready") || (retainedPeer && routeAdmitted(route)))
  var label = function (a) { return peerInfo(a, status.localAddress, status.localName, status.devices).label }
  var joined = !!ended && (ended.result === "joined" || ended.result === "joined_alongside")
  if ((joined && ended.result === "joined_alongside") || localPair) s.joinSuccess = { kind: "joinedAlongside", peer: label(localPair ? connectedFleetPeer(status) : ended.peer) }
  if (joined) { s.joined = s.joinSuccess || { kind: "fleetSwitched", device: hostLabel(status.localName) }; s.joinedUntil = now + 3000 }
  if (status.connected || routeAdmitted(route)) s.busyPeer = ""
  if (ended && ended.result === "peer_busy") { if (s.busyPeer !== ended.peer) s.waitingForPeer = { kind: "peerBusy", peer: label(ended.peer) }; s.busyPeer = ended.peer }
  else if (ended && ended.result === "join_failed") { s.busyPeer = ""; s.switchFailed = { kind: "switchFailed", device: hostLabel(status.localName) } }
  if (ended && ended.peer && (ended.result === "admitted" || ended.result === "admitted_alongside")) {
    s.handedOver = ended.result === "admitted_alongside" ? { kind: "pairedAlongside", device: label(ended.peer), peer: hostLabel(status.localName) } : { kind: "fleetSwitched", device: label(ended.peer) }
    s.handedOverAddress = normalizeAddress(ended.peer); s.handedOverUntil = now + 30000
  }
  s.routeEnded = ended
  if (pairJoined) { s.handedOver = localPair ? null : pairJoined; s.handedOverAddress = ""; s.handedOverUntil = 0; s.joined = s.joinSuccess || pairJoined; s.joinedUntil = now + 3000 }
  s.fleet = nextFleet; s.audioRoute = audioRouteState(s.audioRoute, status)
  var advMs = Number(status.lastAdvertisementMs || 0)
  if (status.left.inEar || status.right.inEar) s.lastInEarMs = advMs
  s.iconLidState = status.lidUpdatedMs <= s.lastInEarMs ? LID_UNKNOWN : status.caseLidState
  if (s.nativeHandoff && !status.nativeHandoff) { s.connecting = false; s.connectionUpdatedMs = 0 }
  s.nativeHandoff = !!status.nativeHandoff
  if (s.nativeHandoff) s.connectionUpdatedMs = Number(status.nativeHandoff.updated_ms || 0)
  if (status.connected !== s.connected) { if (status.connected) s.seatHold = true; else { s.disconnectedMs = now; s.seatHoldUntil = now + 3000 } }
  s.connected = status.connected; s.wantOmarchySeat = status.wantOmarchySeat === true
  if (s.nativeHandoff) s.connecting = status.nativeHandoff.connecting === true
  if (s.pendingIntent === null) s.ownershipIntent = status.ownershipIntent
  else if (status.ownershipIntent === s.pendingIntent) { s.ownershipIntent = status.ownershipIntent; s.pendingIntent = null; s.pendingUntil = 0 }
  else s.ownershipIntent = s.pendingIntent
  s.status = status; s.presentation = presentation; s.presentationUntil = presentation.refreshing ? now + presentation.remainingMs : 0
}

function statusLogPods(s) {
  var st = s.status, native = st.nativeHandoff, transport = transportPlaybackConfirmed(st)
  var pods = Object.assign({}, st, {
    daemonReachable: s.daemonReachable, statusLoaded: s.statusLoaded, lastError: s.lastError,
    connectionPresentation: s.presentation, localSeatHeld: s.localSeatHeld, fleet: s.fleet, audioRoute: s.audioRoute,
    idleAudioReady: idleAudioReady(st), localPlaybackConfirmed: confirmedLocalPlayback(st), transportPlaybackConfirmed: transport,
    localAudioState: native ? native.audio_state || "" : "", localAudioFailure: native ? native.failure || "" : "",
    nativeHandoff: s.nativeHandoff,
    connecting: !transport && (s.connecting || openingControlLink(s.connected === true, st.controlConnection, s.fleet && s.fleet.routing)),
    connectionCompleted: !!native && native.completed === true, connected: s.connected, ownershipIntent: s.ownershipIntent,
    wantOmarchySeat: s.wantOmarchySeat, bluezConnected: st.bluezConnected === true,
    holdingOmarchySeat: !transport && st.holdingOmarchySeat === true,
    connectedPeers: st.connectedPeers || [], localAddress: st.localAddress || "", localName: st.localName || "",
    lastAdvertisementMs: Number(st.lastAdvertisementMs || 0), remoteSourceAddress: st.remoteSourceAddress || "",
    rosterAudioOwner: st.rosterAudioOwner || "", devices: st.devices || {}, leftPod: st.left, rightPod: st.right,
    headsetBattery: st.headset, iconLidState: s.iconLidState, seatHold: s.seatHold, disconnectedMs: s.disconnectedMs
  })
  pods.audioHere = pods.localPlaybackConfirmed || (pods.ownershipIntent !== "release" && linuxHeld(pods))
  pods.remoteOmarchyAudio = remoteOmarchyAudio(pods)
  pods.hasAirPods = pods.daemonReachable && pods.connected
  pods.hasBattery = pods.daemonReachable && (pods.isHeadset ? pods.headset.level !== LEVEL_UNKNOWN
    : pods.left.level !== LEVEL_UNKNOWN || pods.right.level !== LEVEL_UNKNOWN || pods.caseBattery.level !== LEVEL_UNKNOWN)
  return pods
}

function statusLogPanel(s, now) {
  var pods = statusLogPods(s), live = linuxHeld(pods), seen = Object.assign({}, s.seen)
  s.seen = seen
  var changed = function (name, value) { var was = seen[name]; seen[name] = value; return was !== undefined && was !== value }
  var settle = function () {
    if (live || !pods.wantOmarchySeat || (s.claimSeen && !pods.connecting && !pods.holdingOmarchySeat && appleOwnsAudio(pods))) { s.claimHold = false; s.claimSeen = false }
  }
  if (changed("connecting", pods.connecting) | changed("holding", pods.holdingOmarchySeat)) { if (pods.connecting || pods.holdingOmarchySeat) s.claimSeen = true; settle() }
  if (changed("want", pods.wantOmarchySeat) && !pods.wantOmarchySeat) settle()
  if (changed("live", live)) settle()
  var taking = !live && (s.claimHold || (!pods.connected && pods.wantOmarchySeat && pods.ownershipIntent === "claim" && !appleOwnsAudio(pods)))
  var heldNow = taking || (pods.connected && live)
  if (seen.heldNow === undefined) s.linuxHeld = heldNow
  else if (heldNow) { s.linuxHeld = true; s.leaveAt = 0 }
  else if (s.linuxHeld && !s.leaveAt) s.leaveAt = now + 3000
  if (s.leaveAt && now >= s.leaveAt) { if (!heldNow) s.linuxHeld = false; s.leaveAt = 0 }
  seen.heldNow = heldNow; s.taking = taking
}

function logDeviceNames(devices, localName) {
  var names = [hostLabel(localName)]
  for (var key in devices || {}) {
    var label = String((devices[key] || {}).label || "").trim()
    if (label && names.indexOf(label) < 0) names.push(label)
  }
  return names
}
function escapeMarkup(text) {
  return String(text).replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;")
}
function deviceNameMarkup(text, names, color, boldName) {
  var safe = escapeMarkup(text), bold = escapeMarkup(String(boldName || "").trim())
  var pattern = (names || []).concat(boldName || []).map(function (n) { return escapeMarkup(String(n || "").trim()) })
    .filter(function (n, i, all) { return n && all.indexOf(n) === i }).sort(function (a, b) { return b.length - a.length })
    .map(function (n) { return n.replace(/[.*+?^${}()|[\]\\]/g, "\\$&") })
  if (!pattern.length) return safe
  return safe.replace(new RegExp("(^|[^A-Za-z0-9_-])(" + pattern.join("|") + ")(?![A-Za-z0-9_-])", "g"), function (_, before, name) {
    return before + (name === bold ? "<b>" + name + "</b>" : '<font color="' + color + '">' + name + "</font>")
  })
}
function accessoryLabel(status) {
  status = status || {}
  return String(status.modelName || "").trim() || String(status.deviceName || "").trim() || (status.isHeadset ? "AirPods Max" : "AirPods")
}
function accessoryEvent(event, accessory) {
  return event && accessory && accessory !== "AirPods" ? Object.assign({}, event, { accessory: event.accessory || accessory }) : event
}

function statusText(event) {
  if (!event) return ""
  var acc = event.accessory || "AirPods"
  switch (event.kind) {
    case "offline": return "FleetPods is not running"
    case "waitingForPlayback": return event.device + " disconnected. Play audio or click to reconnect."
    case "joinedAlongside": return "Connected to " + acc + " alongside " + event.peer + "."
    case "pairedAlongside": return event.device + " connected alongside " + event.peer + "."
    case "fleetSwitching": return "Switching Omarchy Fleet connection to " + event.device + "…"
    case "fleetSwitched": return "Omarchy Fleet connection switched to " + event.device + "." + (event.keeper != null ? " " + event.keeper + " keeps the audio." : "")
    case "reporterConnected": return acc + " connected to " + event.device + "."
    case "fleetUnconfirmed": return "Omarchy fleet switching. Last reported: " + event.device + "."
    case "connection": return controlConnectionLabel(event.connection, acc)
    case "inCase": return "Available, in case"
    case "caseClosed": return "Case closed"
    case "elsewhere": return (event.device ? event.device + " is connected. " : "Connected elsewhere. ") + (event.accessory || "The AirPods") + " are available."
    case "unavailable": return event.headset ? "Unavailable" : "Unavailable · possibly in case"
    case "audioTaken": return acc + " audio moved to " + event.device + "."
    case "audioOn": return acc + " audio is on " + event.device + "."
    case "claiming": return event.device + " claims ownership."
    case "reclaiming": return "Reclaiming Omarchy seat. Apple keeps audio."
    case "connectedHere": return "Connected to " + event.device + "."
    case "controlPending": return "Bluetooth connected. Waiting for " + event.device + " to finish " + acc + " setup."
    case "notConnected": return event.device + " is not connected to " + (event.accessory || "the AirPods") + "."
    case "appleHasAudio": return "Apple fleet has the audio. " + (!event.device ? "No Omarchy seat connection is confirmed." : event.device + (event.seated ? " keeps the Omarchy seat." : " is not confirmed in the Omarchy seat."))
    case "waitingDisconnect": return "Waiting for " + event.peer + " to disconnect..."
    case "connecting": return connectingLine(event.detail, 3, false, event.device, acc)
    case "connected": return event.fromAttempt ? connectingLine("", 3, true, "", acc) : acc + " connected."
    case "connectingAgain": return "Trying to connect again..."
    case "peerBusy": return "Waiting for " + event.peer + "..."
    case "retryScheduled": return "Waiting for " + event.peer + "."
    case "retriesExhausted": return "Waiting for " + event.peer + ". Automatic retries stopped."
    case "retryCancelled": return acc + " connection retry cancelled."
    case "retryRequested": return "Requested " + (event.accessory ? "a connection to " + acc : "an AirPods connection") + " via " + event.peer + "."
    case "retryStopped": return "Connection via " + event.peer + " stopped: " + event.reason
    case "switchFailed": return event.device + " couldn't connect to " + (event.accessory || "the AirPods") + "."
    case "audioRestored": return event.device + " audio connection restored."
  }
  throw new Error("statusText: unknown status event kind " + event.kind)
}
function subtitleText(event) {
  if (event.kind === "audio") return event.text
  if (event.kind === "unavailable") return event.headset ? "Unavailable" : "Unavailable · possibly in case"
  var map = {
    pairingRequired: "Pair AirPods to get started", offline: "Daemon offline", waiting: "Waiting for AirPods",
    connectionUnavailable: "Connection unavailable", retrying: "Retrying connection", connecting: "Connecting",
    reconnecting: "Reconnecting", refreshing: "Refreshing connection", inCase: "Available, in case",
    caseClosed: "Case closed", elsewhere: "Connected elsewhere", notConnected: "Not connected", connected: "Connected"
  }
  if (event.kind in map) return map[event.kind]
  throw new Error("subtitleText: unknown subtitle kind " + event.kind)
}

function statusLogInputs(s, now) {
  var pods = statusLogPods(s), taking = s.taking, seat = seatPresentation(pods, taking, s.linuxHeld)
  var fleetView = seat.fleetView, previous = seat.previousConnection
  var inCase = pods.caseConfirmedDocked || confirmedInCase(pods.iconLidState, pods.leftPod, pods.rightPod), caseClosed = podsInClosedCase(pods)
  var control = caseQuietConnection(pods.controlConnection, inCase && pods.iconLidState !== LID_OPEN)
  if (pods.transportPlaybackConfirmed && control && (control.stage !== "ready" || control.peer_reconnect)) control = null
  if (s.seatHandoff && control && control.stage === "interrupted") control = null
  var controlDescription = controlConnectionLabel(control), telemetry = telemetryUnavailable(pods.connected, pods.lastAdvertisementMs, now)
  var elsewhere = pods.daemonReachable && connectionElsewhere(pods.connected, pods.bleConnectionState, pods.lastAdvertisementMs, now, pods.disconnectedMs, pods.bluezConnected)
  var opening = openingControlLink(pods.connected, control, pods.fleet && pods.fleet.routing), nearby = podsNearby(pods.lastAdvertisementMs, pods.lidState, now)
  var connectionVisible = !!previous || !!fleetView || !!(control && control.peer_reconnect) || pods.connecting || pods.holdingOmarchySeat || taking
    || (!telemetry && (pods.hasAirPods || nearby || pods.seatHold || pods.leftPod.inEar || pods.rightPod.inEar || pods.connectedPeers.length > 0))
  var pairingRequired = pods.daemonReachable && (pods.bluetoothPaired === false || (!pods.pairingKeysReady && !pods.connected && !pods.bluezConnected && !opening && !pods.connecting && !taking))
  var guidanceVisible = pairingRequired || (caseClosed ? !pods.connected && !pods.bluezConnected : !connectionVisible)
  var idle = !taking && !pods.connecting && !pods.holdingOmarchySeat
  var localAudioResult = localAudio(pods.localAudioState, pods.localAudioFailure,
    pods.isHeadset ? pods.headset.worn : pods.leftPod.inEar || pods.rightPod.inEar,
    pods.localPlaybackConfirmed, hostLabel(pods.localName), audioOwner(pods).holder === "local" && !audioOwner(pods).playing)
  var outputUnavailableDuringHandoff = pods.localAudioState === "unavailable" && !audioFailure(pods.localAudioFailure) && !!seat.audioSubtitle
  var waitingForPlayback = !s.seatHandoff && pods.waitingForPlayback && !pods.connected && !pods.bluezConnected
    && !connectionAttempt(control) && !(control && (control.peer_reconnect || (control.fleet_retry && control.fleet_retry.peer)))
    && !(pods.fleet && pods.fleet.routing && pods.fleet.routing.busy)
  var connectionHold = control && !control.peer_reconnect && control.stage === "interrupted" ? { kind: "connection", connection: control }
    : waitingForPlayback ? { kind: "waitingForPlayback", device: hostLabel(pods.localName) } : null
  var caption = !pods.daemonReachable ? { kind: "offline" } : pairingRequired ? null : caseClosed ? { kind: "caseClosed" }
    : connectionHold ? connectionHold : s.joined ? s.joined
    : fleetView && fleetView.pending ? { kind: "fleetSwitching", device: fleetView.reporterLabel }
    : fleetView ? (fleetView.sourceLabel ? null : { kind: "reporterConnected", device: fleetView.reporterLabel })
    : previous && previous.handover ? { kind: "fleetSwitching", device: previous.peerLabel || "another laptop", keeper: previous.appleOwnsAudio ? previous.label : null }
    : previous && previous.unconfirmed ? { kind: "fleetUnconfirmed", device: previous.label }
    : controlDescription !== "" ? { kind: "connection", connection: control } : seat.refreshingConnection ? null
    : !pods.isHeadset && idle && inCase ? { kind: "inCase" } : opening ? null
    : elsewhere && idle ? { kind: "elsewhere", device: seat.appleSeatUnknown ? "" : elsewhereDevice(pods) }
    : telemetry && idle ? { kind: "unavailable", headset: pods.isHeadset } : !connectionVisible ? null
    : pods.remoteOmarchyAudio ? { kind: "audioOn", device: peerInfo(pods.remoteSourceAddress, pods.localAddress, pods.localName, pods.devices).label }
    : s.linuxHeld && pods.localAudioState && pods.localAudioState !== "playing" && pods.localAudioState !== "ready" ? null
    : !s.linuxHeld && seat.omarchyRosterOwner !== "" ? null
    : domainEvent(s.linuxHeld, seat.seatMap.apple, [{ label: hostLabel(pods.localName), onAcl: pods.connected || pods.bluezConnected }],
        pods.holdingOmarchySeat, !pods.connected, taking, seat.ownershipUnknown, pods.bluezConnected)
  var live = !pods.daemonReachable ? { kind: "offline" } : pairingRequired ? { kind: "pairingRequired" } : caseClosed ? { kind: "caseClosed" }
    : pods.transportPlaybackConfirmed ? { kind: "audio", text: playingLabel(hostLabel(pods.localName), "Omarchy") }
    : fleetView && !fleetView.pending ? { kind: "audio", text: seat.audioSubtitle }
    : seat.appleSeatUnknown && elsewhere ? { kind: "elsewhere" }
    : controlDescription !== "" ? { kind: control.stage === "waiting" ? "waiting" : control.stage === "interrupted" ? "notConnected"
      : control.stage === "failed" ? "connectionUnavailable" : control.recovering || control.stage === "retrying" ? "retrying" : "connecting" }
    : taking || pods.connecting ? { kind: "connecting" } : pods.holdingOmarchySeat ? { kind: "reconnecting" }
    : seat.refreshingConnection ? { kind: "refreshing" } : !pods.isHeadset && inCase ? { kind: "inCase" }
    : opening ? { kind: "connecting" } : elsewhere ? { kind: "elsewhere" }
    : telemetry ? { kind: "unavailable", headset: pods.isHeadset } : !pods.connected ? { kind: "notConnected" }
    : s.linuxHeld && !localAudioResult.fleet && !outputUnavailableDuringHandoff ? { kind: "audio", text: localAudioResult.text }
    : seat.audioSubtitle ? { kind: "audio", text: seat.audioSubtitle } : { kind: "connected" }
  var carriedAudio = seat.audioSubtitle ? { kind: "audio", text: seat.audioSubtitle } : null
  var recoveringApple = !!s.presentation.audio && seat.appleOwnsAudio && !!control && control.stage !== "interrupted" && (control.recovering || controlOpening(control))
  var subtitle = pairingRequired || caseClosed ? live : heldSubtitle(seat.switching || recoveringApple, live, carriedAudio)
  caption = accessoryEvent(caption, accessoryLabel(pods))
  s.caption = caption; s.description = statusText(caption); s.subtitle = subtitleText(subtitle)
  s.showSeats = pods.daemonReachable || connectionVisible; s.guidanceVisible = guidanceVisible; s.pairingRequired = pairingRequired
  s.seat = pairingRequired ? Object.assign({}, seat, {
    seats: { apple: [], omarchy: [] }, seatMap: { apple: [], omarchy: [] }, availableApple: [], availableOmarchy: [],
    appleTrayAvailable: false, appleTrayRemembered: false, appleSeatUnknown: false, appleOwnsAudio: false, omarchyOwnsAudio: false,
    linuxHeld: false, connectedToOmarchy: false, viewOwnershipUnknown: true, audioPlaying: false, audioDeviceAddress: "",
    audioSubtitle: "", audioPeer: { label: "", address: "", kind: "" }, switching: false, takingOverOmarchy: false,
    omarchyTransitionLabel: "", attempt: { kind: "none", label: "" }
  }) : seat
  var alongside = connectedFleetPeer(s.status), routing = pods.fleet && pods.fleet.routing, roster = pods.fleet && pods.fleet.roster
  var peerLabel = function (a) { return peerInfo(a, pods.localAddress, pods.localName, pods.devices).label }
  var admission = pods.daemonReachable && !pods.connected && routing && routing.busy && (routing.phase === "waiting_admission" || routing.phase === "connecting") && routing.peer
    ? { phase: routing.phase, peer: peerLabel(routing.peer), disconnect: joinReleased(pods) && ((roster && roster.audio_source && roster.audio_idle !== true) || (seat.appleOwnsAudio && seat.audioPlaying)) } : null
  return {
    admission: admission, controlConnection: pods.daemonReachable ? control : null,
    connectedAlongside: alongside ? peerLabel(alongside) : "", connectionHold: pods.daemonReachable ? connectionHold : null,
    fleetRetry: control && control.fleet_retry && control.fleet_retry.peer ? { peer: peerLabel(control.fleet_retry.peer), at_ms: control.fleet_retry.at_ms, exhausted: control.fleet_retry.exhausted } : null,
    fleetRetryStop: control && control.fleet_retry_stop && control.fleet_retry_stop.peer ? { peer: peerLabel(control.fleet_retry_stop.peer), reason: control.fleet_retry_stop.reason } : null,
    localDevice: hostLabel(pods.localName), audioFailure: audioFailure(pods.localAudioFailure),
    audioReady: pods.daemonReachable && (pods.localPlaybackConfirmed || pods.idleAudioReady), refreshing: seat.refreshingConnection,
    inCaseOnly: !pods.nativeHandoff && controlDescription === "" && (subtitle.kind === "inCase" || (caption !== null && caption.kind === "inCase")),
    suppress: statusLogSuppressed(guidanceVisible, subtitle.kind),
    caption: pods.statusLoaded && !(pods.nativeHandoff && caption && ["appleHasAudio", "audioTaken", "audioOn"].indexOf(caption.kind) >= 0) ? caption : null,
    audio: pods.daemonReachable ? pods.audioRoute.message || "" : "", audioEvent: pods.daemonReachable ? pods.audioRoute.event || null : null,
    phase: "", error: s.action !== "" ? s.action : (pods.daemonReachable && control ? control.peer_reconnect_error || "" : "") || pods.localAudioFailure || (pods.daemonReachable ? pods.lastError : "")
  }
}

function statusLogLastStatus(s) {
  for (var i = s.rows.length - 1; i >= 0; --i) if (s.rows[i].kind === "status") return s.rows[i].message
  return ""
}
function statusLogAppend(s, message, kind, live, detail, event) {
  var accessory = accessoryLabel(s.status)
  event = accessoryEvent(event, accessory)
  s.rows.push({ id: s.nextId++, at: s.now, kind: kind, message: event ? statusText(event) : message,
    accessory: accessory, event: event || null, live: live === true, detail: detail || "", retryPeer: "", retryAt: 0 })
  if (s.rows.length > LOG_CAPACITY) s.rows.splice(0, s.rows.length - LOG_CAPACITY)
}
function statusLogNote(s, event, kind, live, detail) { statusLogAppend(s, statusText(event), kind, live, detail, event) }
function statusLogReword(row, event, fields) {
  event = accessoryEvent(event, fields && fields.accessory || row.accessory)
  Object.assign(row, fields, { message: statusText(event), event: event })
}
function joinedAlongside(event, peer) { return !!event && event.kind === "joinedAlongside" && event.peer === peer }

function statusLogConnection(s, control, current, fleetRetry, connectionHold, alongside, admission, localDevice) {
  var attempt = connectionAttempt(control)
  if (control && control.stage === "failed" && !control.peer_reconnect && !s.caseRecoveryQuiet) s.connectionFailed = true
  var open = -1
  for (var i = s.rows.length - 1; i >= 0; --i) if (s.rows[i].live) { open = i; break }
  if (open >= 0) s.rows[open].accessory = accessoryLabel(s.status)
  var openEvent = open >= 0 ? s.rows[open].event : null
  if (!attempt && admission && admission.phase === "connecting" && openEvent && (openEvent.kind === "waitingDisconnect" || openEvent.kind === "connecting"))
    attempt = { detail: "" }
  if (!attempt && admission && admission.phase === "waiting_admission" && (admission.disconnect || (openEvent && openEvent.kind === "waitingDisconnect" && openEvent.peer === admission.peer))) {
    var waiting = { kind: "waitingDisconnect", peer: admission.peer }
    if (open < 0) statusLogNote(s, waiting, "connection", true)
    else statusLogReword(s.rows[open], waiting, { detail: "", retryPeer: "", retryAt: 0 })
    return "open"
  }
  if (fleetRetry && fleetRetry.peer && !attempt) {
    s.waitingForPeer = null
    if (fleetRetry.exhausted) {
      if (open >= 0) statusLogReword(s.rows[open], { kind: "retriesExhausted", peer: fleetRetry.peer }, { live: false, retryPeer: "", retryAt: 0, kind: "status" })
      return "ended"
    }
    if (open < 0) {
      var last = s.rows[s.rows.length - 1], scheduled = { kind: "retryScheduled", peer: fleetRetry.peer }
      if (last && last.event && last.event.kind === "peerBusy" && last.event.peer === fleetRetry.peer) {
        open = s.rows.length - 1; statusLogReword(last, scheduled, { kind: "connection", live: true })
      } else { statusLogNote(s, scheduled, "connection", true); open = s.rows.length - 1 }
    }
    Object.assign(s.rows[open], { retryPeer: fleetRetry.peer, retryAt: Number(fleetRetry.at_ms || 0) })
    return "open"
  }
  if (open >= 0 && s.rows[open].retryPeer) statusLogReword(s.rows[open], { kind: "retryCancelled" }, { retryPeer: "", retryAt: 0 })
  if (attempt) {
    s.caseRecoveryQuiet = false
    var connecting = { kind: "connecting", detail: attempt.detail, device: localDevice || "" }
    if (open < 0) {
      if (s.connectionFailed) statusLogNote(s, { kind: "connectingAgain" }, "connection")
      s.connectionFailed = false; statusLogNote(s, connecting, "connection", true, attempt.detail)
    } else statusLogReword(s.rows[open], connecting, { detail: attempt.detail })
    return "open"
  }
  var connected = !!current.connectionEvent && current.connectionEvent.kind === "connected"
  if (connected) { s.connectionFailed = false; s.caseRecoveryQuiet = false }
  var joined = connected && alongside ? { kind: "joinedAlongside", peer: alongside } : null
  if (open >= 0) {
    s.rows[open].live = false
    if (connectionHold) statusLogReword(s.rows[open], connectionHold, { kind: "status" })
    if (connected) { statusLogReword(s.rows[open], joined || { kind: "connected", fromAttempt: true }, joined ? { kind: "success" } : {}); return "connected" }
  }
  if (current.connection && current.connection !== s.previous.connection) {
    if (joined) statusLogNote(s, joined, "success")
    else statusLogAppend(s, current.connection, "connection", false, "", current.connectionEvent)
  }
  return open >= 0 ? "ended" : connected ? "connected" : ""
}

function statusLogRecord(s, input) {
  var acc = accessoryLabel(s.status)
  var current = connectionLog(input.controlConnection, input.refreshing, input.caption, input.phase, acc)
  var setStatus = function (ev) { current.statusEvent = accessoryEvent(ev, acc); current.status = statusText(current.statusEvent) }
  if (input.connectionHold) setStatus(input.connectionHold)
  if (input.fleetRetryStop && input.fleetRetryStop.reason) {
    setStatus({ kind: "retryStopped", peer: input.fleetRetryStop.peer, reason: input.fleetRetryStop.reason })
    for (var row of s.rows) if (row.live && row.retryPeer) statusLogReword(row, { kind: "retryRequested", peer: row.retryPeer }, { live: false, retryPeer: "", retryAt: 0 })
  }
  var control = input.controlConnection
  current.error = control && control.stage === "failed" ? (s.caseRecoveryQuiet ? "" : control.reason || "AirPods connection unavailable")
    : audioFailureMessage(input.error, control && control.stage === "ready", input.localDevice)
  if ((input.fleetRetry && input.fleetRetry.peer && !input.fleetRetry.exhausted) || (control && control.peer_reconnect && current.error === "priority_connection_lost")) current.error = ""
  current.audio = input.audio
  for (var kind of ["connection", "status", "audio", "phase", "error"]) current[kind] = String(current[kind] || "").trim()
  if (input.suppress) {
    s.rows = []; s.connectionFailed = false; s.caseRecoveryQuiet = true; s.audioRecoveryPending = false; s.previous = current; return
  }
  if (input.inCaseOnly && !current.connection) {
    var inCase = { kind: "inCase" }
    s.connectionFailed = false; s.caseRecoveryQuiet = true; s.audioRecoveryPending = false
    if (!(s.rows.length === 1 && s.rows[0].kind === "status" && s.rows[0].event && s.rows[0].event.kind === "inCase")) { s.rows = []; statusLogNote(s, inCase, "status") }
    s.previous = { connection: current.connection, status: statusText(inCase), phase: "", error: "" }; return
  }
  s.previous = Object.assign({}, s.previous)
  var outcome = statusLogConnection(s, control, current, input.fleetRetry, input.connectionHold, input.connectedAlongside, input.admission, input.localDevice)
  if (s.joinSuccess) {
    for (var i = s.rows.length - 1; i >= 0; --i) {
      var shown = s.rows[i].event
      if (shown && (shown.kind === "connected" || shown.kind === "joinedAlongside")) { statusLogReword(s.rows[i], s.joinSuccess, { kind: "success", accessory: acc }); break }
    }
    if (i < 0) statusLogNote(s, s.joinSuccess, "success")
    if (joinedAlongside(current.statusEvent, s.joinSuccess.peer)) setStatus(null)
    s.joinSuccess = null
  }
  var statusEvent = current.statusEvent
  if (statusEvent && statusEvent.kind === "joinedAlongside" && s.rows.some(function (r) { return r.kind === "success" && joinedAlongside(r.event, statusEvent.peer) })) setStatus(null)
  if (s.waitingForPeer) { if (statusLogLastStatus(s) !== statusText(s.waitingForPeer)) statusLogNote(s, s.waitingForPeer, "status"); s.waitingForPeer = null }
  var arrived = !s.handedOverAddress || (!(s.seat.fleetView && s.seat.fleetView.pending) && s.seat.seats.omarchy.some(function (d) { return d.onAcl === true && normalizeAddress(d.address) === s.handedOverAddress }))
  if (s.handedOver && arrived) {
    if (statusLogLastStatus(s) !== statusText(s.handedOver)) statusLogNote(s, s.handedOver, "status")
    s.handedOver = null; s.handedOverAddress = ""; s.handedOverUntil = 0
  }
  if (s.switchFailed && outcome === "connected") s.switchFailed = null
  else if (s.switchFailed && outcome !== "open") {
    statusLogNote(s, s.switchFailed, "error")
    if (current.error && s.errors.indexOf(current.error) < 0) s.errors = s.errors.concat([current.error])
    s.switchFailed = null
  }
  if (input.fleetRetry && input.fleetRetry.peer) setStatus(null)
  s.previous.connection = current.connection
  for (var k of ["status", "audio", "phase", "error"]) {
    var message = current[k], shownError = k === "error" && s.errors.indexOf(message) >= 0
    if (message && message !== s.previous[k] && !shownError && (k !== "status" || statusCaptionChanged(statusLogLastStatus(s), message)))
      statusLogAppend(s, message, k, false, k === "error" ? input.error : "", k === "status" ? current.statusEvent : k === "audio" ? input.audioEvent : null)
    s.previous[k] = current[k]
  }
  if (input.audioFailure) s.audioRecoveryPending = true
  if (s.audioRecoveryPending && input.audioReady && !current.error) { statusLogNote(s, { kind: "audioRestored", device: input.localDevice || "AirPods" }, "success"); s.audioRecoveryPending = false }
  s.errors = current.error ? (s.errors.indexOf(current.error) >= 0 ? s.errors : s.errors.concat([current.error])) : []
}
