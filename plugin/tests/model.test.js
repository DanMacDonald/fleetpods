const source = Deno.readTextFileSync(new URL("../Model.js", import.meta.url))
const Model = new Function(
  source + "; return { nearbyAccessory, pairingWarning, deviceNameMarkup, logDeviceNames, appleTrayAvailable, fleetOutcome, fleetRouteFailed, statusLog, statusLogState, connectionAttempt, caseQuietConnection, connectingLine, seatPresentation, seatAudioSubtitle, localAudio, backgroundJoin, acquiringPlayback, seatAudioOwner, localSeatConnected, localConnectionLabel, fleetSeatView, remoteOmarchyAudio, omarchyRosterOwner, appleRosterOwner, appleOwnsAudio, confirmedLocalPlayback, idleAudioReady, controlConnectionLabel, audioRouteState, defaultStatus, connectionPresentation, connectionElsewhere, confirmedInCase, telemetryUnavailable, displayedBatteryLevel, parseStatus, podFrom, defaultPod, noiseModeVerb, elideError, availableModes, seatOccupants, availableDevices, linuxHeld, statusText, podsNearby, devicesMap, rememberPodPlacement, casePlacementKnown, caseIconState, budsOut, emptyGuidance, statusLogSuppressed, iconVariant, openingControlLink, statusCaptionChanged, isPhone, appleSeat, omarchySeat, seatPairHold, seatedDevices, trayDevices, seatDeviceLit, NOISE_OFF, NOISE_ANC, NOISE_TRANSPARENCY, NOISE_ADAPTIVE, LEVEL_UNKNOWN, NOISE_UNKNOWN, EAR_PAUSE_ONE_OUT, EAR_PAUSE_BOTH_OUT, LID_OPEN, LID_CLOSED, LID_UNKNOWN, MAX_ERROR_CHARS }"
)()

let failures = 0
function check(name, actual, expected) {
  const a = JSON.stringify(actual), e = JSON.stringify(expected)
  if (a !== e) { console.error(`FAIL ${name}\n  got:      ${a}\n  expected: ${e}`); failures++ }
}

const wire = (o = {}) => JSON.stringify({ schema_version: 1, ...o })

// 1. Schema parsing, malformed/empty/future-schema handling, accessories
check("empty status fails gracefully", Model.parseStatus("").ok, false)
check("malformed json fails gracefully", Model.parseStatus("{").ok, false)
check("missing schema_version fails", Model.parseStatus("{}").ok, false)
const newer = Model.parseStatus('{"schema_version":99}')
check("newer schema sets schemaTooNew", newer.schemaTooNew, true)
check("newer schema not ok", newer.ok, false)

const parsed = Model.parseStatus(wire({
  connected: true, is_pro_series: true, model_int: 11, model_name: "AirPods Pro 3",
  supports_noise_off: false, supports_adaptive: true, noise_mode: 1, ear_detection_behavior: 1,
  left: { available: true, level: 80, charging: false, in_ear: true, in_case: false },
  right: { available: false, level: 50, in_ear: true },
  case: { available: true, level: 95, charging: true },
  audio_owner: { holder: "remote", playing: true },
  devices: [{ address: "aa-bb-cc-dd-ee-01", label: "iPhone", kind: "apple", model: "iPhone16,1" }],
  accessories: [
    { address: "11:22:33:44:55:66", model_name: "AirPods Pro 3", selected: true, lid_state: 2 },
    { address: "11:22:33:44:55:77", model_name: "AirPods Max", is_headset: true, last_advertisement_ms: 9000, headset: { available: true, worn: false } },
    { address: "not-a-mac", model_name: "Bad" }
  ]
}))
check("valid status parses ok", parsed.ok, true)
check("unavailable pod resets to LEVEL_UNKNOWN", parsed.right.level, Model.LEVEL_UNKNOWN)
check("unavailable pod clears stale inEar", parsed.right.inEar, false)
check("available pod parses level and placement", [parsed.left.level, parsed.left.inEar, parsed.left.outOfCase], [80, true, true])
check("ear_detection_behavior parses", parsed.earDetectionBehavior, Model.EAR_PAUSE_BOTH_OUT)
check("devices normalize hyphenated MACs", parsed.devices["AA:BB:CC:DD:EE:01"].label, "iPhone")
check("invalid accessory MACs rejected", parsed.accessories.length, 2)
check("nearbyAccessory selects fresh unselected headset", Model.nearbyAccessory(parsed.accessories, 10000).label, "AirPods Max")
check("nearbyAccessory expires stale headset", Model.nearbyAccessory(parsed.accessories, 200000), null)

// 2. Modes, variants, guidance, warnings, markup escaping
check("Pro 3 available modes omit Off", Model.availableModes(true, false, true), [Model.NOISE_TRANSPARENCY, Model.NOISE_ADAPTIVE, Model.NOISE_ANC])
check("non-ANC models have no modes", Model.availableModes(false, true, false), [])
check("noiseModeVerb maps valid modes", [Model.noiseModeVerb(1), Model.noiseModeVerb(99)], ["noise:anc", ""])
check("iconVariant maps device families", [Model.iconVariant(true, false, 7), Model.iconVariant(false, true, 11), Model.iconVariant(false, false, 0), Model.iconVariant(false, false, 3)], ["max", "pro", "unknown", "buds"])
check("pairingWarning flags unbonded paired device", Model.pairingWarning({ daemonReachable: true, bluetoothPaired: true, bluetoothBonded: false }) !== "", true)
check("pairingWarning silent when bonded", Model.pairingWarning({ daemonReachable: true, bluetoothPaired: true, bluetoothBonded: true }), "")
check("emptyGuidance covers offline and pairing", [
  Model.emptyGuidance(false, true, 11, false, false, 0, false).includes("Start the FleetPods"),
  Model.emptyGuidance(true, false, 11, true, false, 0, true).includes("Double-tap"),
  Model.emptyGuidance(true, false, 11, true, true, 2, true).includes("More than one")
], [true, true, true])
check("deviceNameMarkup escapes HTML and highlights names and bolds accessory",
  Model.deviceNameMarkup("<script>iPhone</script> on AirPods Pro 3", ["<script>iPhone</script>", "iPhone"], "#7aa2f7", "AirPods Pro 3"),
  '<font color="#7aa2f7">&lt;script&gt;iPhone&lt;/script&gt;</font> on <b>AirPods Pro 3</b>')
check("elideError collapses whitespace and caps length", Model.elideError("a\n  " + "x".repeat(200)).length, Model.MAX_ERROR_CHARS - 2)

// 3. Physical placement and telemetry expiry
const inEar = { level: 80, charging: false, inEar: true, inCase: false, outOfCase: true }
const docked = { level: 90, charging: true, inEar: false, inCase: true, outOfCase: false }
check("both buds out -> standalone empty caseState", Model.caseIconState(false, Model.LID_OPEN, inEar, inEar, "open", false, 5000, 6000, 20000, true, true, false), "")
check("left bud out -> open-right", Model.caseIconState(false, Model.LID_OPEN, inEar, docked, "open", false, 5000, 6000, 20000, true, true, false), "open-right")
check("closed lid docked -> closed", Model.caseIconState(false, Model.LID_CLOSED, docked, docked, "open", false, 5000, 6000, 20000, false, true, false), "closed")
check("headset never shows case", Model.caseIconState(true, Model.LID_CLOSED, docked, docked, "closed", false, 0, 1000, 20000, false, true, false), "")
check("displayedBatteryLevel hides expired telemetry", Model.displayedBatteryLevel(80, true, false, 1000, 200000), Model.LEVEL_UNKNOWN)
check("displayedBatteryLevel keeps connected reading", Model.displayedBatteryLevel(80, true, true, 1000, 200000), 80)

// 4. Seat presentation, fleet roster view, audio owner, and statusLog lifecycle
const localAddr = "02:00:00:00:00:01", peerAddr = "02:00:00:00:00:02", iphoneAddr = "02:00:00:00:00:03"
const devices = [
  { address: peerAddr, label: "lg-gram", kind: "omarchy", fleet_enrolled: true, nearby: true },
  { address: iphoneAddr, label: "iPhone", kind: "apple", model: "iPhone16,1" }
]
let log = Model.statusLog(null, {
  t: 1000, ev: "status", status: Model.parseStatus(wire({
    connected: true, control_connection: { stage: "ready" }, local_address: localAddr, local_name: "omarchy-xps",
    connected_peers: [localAddr, iphoneAddr], peer_list_updated_ms: 1000, devices,
    audio_owner: { holder: "remote", playing: true }, remote_source_address: iphoneAddr,
    left: { available: true, level: 90, in_ear: true }, right: { available: true, level: 90, in_ear: true }
  }))
})
check("remote iPhone playing lights Apple seat", [log.seat.appleOwnsAudio, log.seat.omarchyOwnsAudio, log.seat.audioPlaying], [true, false, true])
check("subtitle names playing Apple device", log.subtitle, "Apple fleet · iPhone · Playing")

// Optimistic claim click -> local playback confirmed
log = Model.statusLog(log, { t: 1100, ev: "click" })
log = Model.statusLog(log, { t: 1100, ev: "send", verb: "connect" })
check("optimistic click claims Omarchy seat", [log.taking, log.view.ownershipIntent, log.view.wantOmarchySeat], [true, "claim", true])

log = Model.statusLog(log, {
  t: 1500, ev: "status", status: Model.parseStatus(wire({
    connected: true, bluez_connected: true, audio_transport_active: true, control_connection: { stage: "ready" },
    local_address: localAddr, local_name: "omarchy-xps", connected_peers: [localAddr, iphoneAddr], peer_list_updated_ms: 1500,
    devices, ownership_intent: "claim", audio_owner: { holder: "local", playing: true },
    native_handoff: { enabled: true, audio_active: true, audio_output: "airpods", audio_state: "playing" },
    left: { available: true, level: 90, in_ear: true }, right: { available: true, level: 90, in_ear: true }
  }))
})
check("local playback lights Omarchy seat", [log.seat.omarchyOwnsAudio, log.seat.appleOwnsAudio, log.seat.audioPlaying], [true, false, true])
check("subtitle names playing Omarchy laptop", log.subtitle, "Omarchy fleet · omarchy-xps · Playing")

// Off-pods fleet broadcast observation
const offPods = Model.statusLog(null, {
  t: 2000, ev: "status", status: Model.parseStatus(wire({
    connected: false, local_address: localAddr, local_name: "omarchy-xps", devices,
    fleet: { phase: "idle", roster: { reporter: peerAddr, peers: [peerAddr, iphoneAddr], audio_source: peerAddr, audio_idle: false, pending: false } }
  }))
})
check("fleet broadcast populates remote Omarchy seat and subtitle", [offPods.seat.omarchyOwnsAudio, offPods.subtitle], [true, "Omarchy fleet · lg-gram · Playing"])

// Daemon gone clears state cleanly
const gone = Model.statusLog(log, { t: 3000, ev: "gone" })
check("gone marks daemon offline", [gone.daemonReachable, gone.subtitle], [false, "Daemon offline"])

// Pairing mode suppresses diagram
const unpaired = Model.statusLog(null, {
  t: 4000, ev: "status", status: Model.parseStatus(wire({ connected: false, bluetooth_paired: false, pairing_keys_ready: false, devices }))
})
check("unpaired suppresses populated seats and sets guidance", [unpaired.pairingRequired, unpaired.guidanceVisible, unpaired.seat.seats.apple.length], [true, true, 0])

// Seat pair hold preserves positions during reconnect
const pair = [{ address: localAddr, label: "xps", onAcl: true }, { address: peerAddr, label: "gram", onAcl: true }]
let hold = Model.seatPairHold({ pair: [], emptied: false }, pair, true)
hold = Model.seatPairHold(hold, [pair[1]], true)
const stood = Model.seatedDevices([pair[1]], hold, true)
check("seatPairHold inserts standIn for departed member during reconnect", [stood.length, stood[0].standIn, stood[1].address], [2, true, peerAddr])

if (failures > 0) Deno.exit(1)
console.log("model.test.js: all checks passed")
