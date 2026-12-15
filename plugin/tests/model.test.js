import { loadQmlJs } from "../../tools/artwork/load_qml_js.js"
const Model = loadQmlJs(new URL("../Model.js", import.meta.url))

let failures = 0
function check(name, actual, expected) {
  const a = JSON.stringify(actual), e = JSON.stringify(expected)
  if (a !== e) { console.error(`FAIL ${name}\n  got:      ${a}\n  expected: ${e}`); failures++ }
}

const wire = (o = {}) => JSON.stringify({ schema_version: 1, ...o })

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

const inEar = { level: 80, charging: false, inEar: true, inCase: false, outOfCase: true }
const docked = { level: 90, charging: true, inEar: false, inCase: true, outOfCase: false }
check("both buds out -> standalone empty caseState", Model.caseIconState(false, Model.LID_OPEN, inEar, inEar, "open", false, 5000, 6000, 20000, true, true, false), "")
check("left bud out -> open-right", Model.caseIconState(false, Model.LID_OPEN, inEar, docked, "open", false, 5000, 6000, 20000, true, true, false), "open-right")
check("closed lid docked -> closed", Model.caseIconState(false, Model.LID_CLOSED, docked, docked, "open", false, 5000, 6000, 20000, false, true, false), "closed")
check("headset never shows case", Model.caseIconState(true, Model.LID_CLOSED, docked, docked, "closed", false, 0, 1000, 20000, false, true, false), "")
check("displayedBatteryLevel hides expired telemetry", Model.displayedBatteryLevel(80, true, false, 1000, 200000), Model.LEVEL_UNKNOWN)
check("displayedBatteryLevel keeps connected reading", Model.displayedBatteryLevel(80, true, true, 1000, 200000), 80)

const localAddr = "02:00:00:00:00:01", peerAddr = "02:00:00:00:00:02", iphoneAddr = "02:00:00:00:00:03"
const devices = [
  { address: peerAddr, label: "lg-gram", kind: "omarchy", fleet_enrolled: true, nearby: true },
  { address: iphoneAddr, label: "iPhone", kind: "apple", model: "iPhone16,1" }
]
const stepStatus = (prev, t, fields) => Model.statusLog(prev, {
  t, ev: "status", status: Model.parseStatus(wire({ local_address: localAddr, local_name: "omarchy-xps", devices, ...fields }))
})
const bothInEar = { left: { available: true, level: 90, in_ear: true }, right: { available: true, level: 90, in_ear: true } }
let log = stepStatus(null, 1000, {
  connected: true, control_connection: { stage: "ready" }, connected_peers: [localAddr, iphoneAddr], peer_list_updated_ms: 1000,
  audio_owner: { holder: "remote", playing: true }, remote_source_address: iphoneAddr, ...bothInEar
})
check("remote iPhone playing lights Apple seat", [log.seat.appleOwnsAudio, log.seat.omarchyOwnsAudio, log.seat.audioPlaying], [true, false, true])
check("subtitle names playing Apple device", log.subtitle, "Apple fleet · iPhone · Playing")

log = Model.statusLog(log, { t: 1100, ev: "click" })
log = Model.statusLog(log, { t: 1100, ev: "send", verb: "connect" })
check("optimistic click claims Omarchy seat", [log.taking, log.view.ownershipIntent, log.view.wantOmarchySeat], [true, "claim", true])

log = stepStatus(log, 1500, {
  connected: true, bluez_connected: true, audio_transport_active: true, control_connection: { stage: "ready" },
  connected_peers: [localAddr, iphoneAddr], peer_list_updated_ms: 1500, ownership_intent: "claim",
  audio_owner: { holder: "local", playing: true },
  native_handoff: { enabled: true, audio_active: true, audio_output: "airpods", audio_state: "playing" }, ...bothInEar
})
check("local playback lights Omarchy seat", [log.seat.omarchyOwnsAudio, log.seat.appleOwnsAudio, log.seat.audioPlaying], [true, false, true])
check("subtitle names playing Omarchy laptop", log.subtitle, "Omarchy fleet · omarchy-xps · Playing")

const offPods = stepStatus(null, 2000, {
  connected: false,
  fleet: { phase: "idle", roster: { reporter: peerAddr, peers: [peerAddr, iphoneAddr], audio_source: peerAddr, audio_idle: false, pending: false } }
})
check("fleet broadcast populates remote Omarchy seat and subtitle", [offPods.seat.omarchyOwnsAudio, offPods.subtitle], [true, "Omarchy fleet · lg-gram · Playing"])

const gone = Model.statusLog(log, { t: 3000, ev: "gone" })
check("gone marks daemon offline", [gone.daemonReachable, gone.subtitle], [false, "Daemon offline"])

const unpaired = stepStatus(null, 4000, { connected: false, bluetooth_paired: false, pairing_keys_ready: false })
check("unpaired suppresses populated seats and sets guidance", [unpaired.pairingRequired, unpaired.guidanceVisible, unpaired.seat.seats.apple.length], [true, true, 0])

const pair = [{ address: localAddr, label: "xps", onAcl: true }, { address: peerAddr, label: "gram", onAcl: true }]
let hold = Model.seatPairHold({ pair: [], emptied: false }, pair, true)
hold = Model.seatPairHold(hold, [pair[1]], true)
const stood = Model.seatedDevices([pair[1]], hold, true)
check("seatPairHold inserts standIn for departed member during reconnect", [stood.length, stood[0].standIn, stood[1].address], [2, true, peerAddr])

check(
  "deviceNameMarkup does not corrupt HTML entities when device name is lt or amp",
  Model.deviceNameMarkup('Connected to <lt> & "amp"', ["lt", "amp"], '#a"b'),
  'Connected to &lt;<font color="#a&quot;b">lt</font>&gt; &amp; &quot;<font color="#a&quot;b">amp</font>&quot;'
)
check(
  "stateRoot requires absolute paths",
  [Model.stateRoot("/run/state/", "/home/u"), Model.stateRoot("relative", "/home/u"), Model.stateRoot("", "")],
  ["/run/state", "/home/u/.local/state", ""]
)

let rejoinLog = stepStatus(null, 10000, {
  connected: false, bluez_connected: false, ble_connection_state: 4, ble_elsewhere_connected: true, ble_elsewhere_playing: false, last_advertisement_ms: 9900
})
check("unknown Apple placeholder shows while disconnected and BLE linked elsewhere", rejoinLog.seat.appleElsewhere, true)
rejoinLog = stepStatus(rejoinLog, 12000, {
  connected: false, bluez_connected: true, ble_connection_state: 8, ble_elsewhere_connected: false, ble_elsewhere_playing: false, last_advertisement_ms: 11900, control_connection: { stage: "connecting" }
})
check("unknown Apple placeholder stays seated across BLE flicker while Omarchy connects", [rejoinLog.seat.appleElsewhere, rejoinLog.seat.seats.omarchy.length], [true, 0])
rejoinLog = stepStatus(rejoinLog, 12500, {
  connected: true, bluez_connected: true, peer_list_updated_ms: 0, connected_peers: [], ble_connection_state: 9, ble_elsewhere_connected: true, ble_elsewhere_playing: true, last_advertisement_ms: 12400, control_connection: { stage: "ready" }
})
check("both seats wait for direct peer roster so iPhone and Omarchy animate together", [rejoinLog.seat.appleElsewhere, rejoinLog.seat.seats.omarchy.length, rejoinLog.seat.attempt.kind], [true, 0, "connecting"])
rejoinLog = stepStatus(rejoinLog, 12800, {
  connected: true, bluez_connected: true, peer_list_updated_ms: 12800, connected_peers: [iphoneAddr, localAddr], ble_connection_state: 9, ble_elsewhere_connected: true, ble_elsewhere_playing: true, last_advertisement_ms: 12700, control_connection: { stage: "ready" }
})
check("unknown Apple placeholder hands off simultaneously to seated iPhone and Omarchy", [rejoinLog.seat.appleElsewhere, rejoinLog.seat.seats.apple.length, rejoinLog.seat.seats.omarchy.length], [false, 1, 1])

let dropLog = stepStatus(null, 20000, { connected: true, bluez_connected: true, connected_peers: [localAddr], peer_list_updated_ms: 20000, ble_connection_state: 4, ble_elsewhere_connected: true, last_advertisement_ms: 19900 })
dropLog = stepStatus(dropLog, 21000, { connected: false, bluez_connected: true, ble_connection_state: 4, ble_elsewhere_connected: true, last_advertisement_ms: 21500 })
dropLog = stepStatus(dropLog, 22000, { connected: false, bluez_connected: false, ble_connection_state: 4, ble_elsewhere_connected: true, last_advertisement_ms: 21500 })
check("stale BLE ad during BlueZ teardown does not flash connected elsewhere", [dropLog.subtitle, dropLog.seat.appleElsewhere], ["Not connected", false])

const xpsDev = { address: localAddr, label: "omarchy-xps", onAcl: true }
const mbpDev = { address: peerAddr, label: "omarchy-mbp", onAcl: true }
check(
  "audio-owning Omarchy device always takes the right seat regardless of input order",
  [
    Model.orderSeatedPair([xpsDev, mbpDev], peerAddr, "", []).map(d => d.address),
    Model.orderSeatedPair([mbpDev, xpsDev], peerAddr, "", []).map(d => d.address),
    Model.orderSeatedPair([mbpDev, xpsDev], localAddr, "", [localAddr, peerAddr]).map(d => d.address)
  ],
  [
    [localAddr, peerAddr],
    [localAddr, peerAddr],
    [peerAddr, localAddr]
  ]
)
check(
  "when neither Omarchy device owns audio, existing pair order stays stable",
  Model.orderSeatedPair([mbpDev, xpsDev], iphoneAddr, "", [localAddr, peerAddr]).map(d => d.address),
  [localAddr, peerAddr]
)
check(
  "incoming device joining a solo incumbent lands on the left while incumbent stays right",
  [
    Model.orderSeatedPair([xpsDev, mbpDev], "", peerAddr, []).map(d => d.address),
    Model.orderSeatedPair([mbpDev, xpsDev], "", peerAddr, []).map(d => d.address)
  ],
  [
    [localAddr, peerAddr],
    [localAddr, peerAddr]
  ]
)
check(
  "cold-start pair with no Omarchy owner uses deterministic address order across hosts",
  [
    Model.orderSeatedPair([xpsDev, mbpDev], "", "", []).map(d => d.address),
    Model.orderSeatedPair([mbpDev, xpsDev], "", "", []).map(d => d.address)
  ],
  [
    [localAddr, peerAddr],
    [localAddr, peerAddr]
  ]
)

const snap = Model.parseStatus(wire({
  local_address: localAddr,
  local_name: "omarchy-xps",
  devices: [
    { address: localAddr, label: "omarchy-xps", kind: "omarchy", discovered: false, nearby: false },
    { address: peerAddr, label: "omarchy-mbp", kind: "omarchy", discovered: false, nearby: true },
    { address: "AA:BB:CC:DD:EE:99", label: "stranger", kind: "omarchy", discovered: true, nearby: true }
  ]
}))
check(
  "fleetMembersList preserves map-key addresses and puts local first",
  Model.fleetMembersList(snap.devices, snap.localAddress, snap.localName),
  [
    { address: localAddr, label: "omarchy-xps", isLocal: true, nearby: false },
    { address: peerAddr, label: "omarchy-mbp", isLocal: false, nearby: true }
  ]
)
check("fleetRevalidating defaults to false", snap.fleetRevalidating, false)
const revalSnap = Model.parseStatus(wire({
  local_address: localAddr,
  local_name: "omarchy-xps",
  fleet: { enrolled: false, revalidating: true }
}))
check("fleetRevalidating parses true when awaiting peer confirmation", [revalSnap.fleet.enrolled, revalSnap.fleetRevalidating], [false, true])

check(
  "fleetOverlayAllowed closes interactive modes during revalidating, keyring lock, and revocation while preserving result",
  [
    Model.fleetOverlayAllowed("settings", { enrolled: true, revalidating: false, waiting_for_keyring: false }),
    Model.fleetOverlayAllowed("settings", { enrolled: false, revalidating: true, waiting_for_keyring: false }),
    Model.fleetOverlayAllowed("remove", { enrolled: false, revalidating: false, waiting_for_keyring: true }),
    Model.fleetOverlayAllowed("passwd", { enrolled: false, revalidating: false, waiting_for_keyring: false }),
    Model.fleetOverlayAllowed("signin", { enrolled: false, revalidating: true, waiting_for_keyring: false }),
    Model.fleetOverlayAllowed("create", { enrolled: false, revalidating: false, waiting_for_keyring: false }),
    Model.fleetOverlayAllowed("create", { enrolled: false, revalidating: true, waiting_for_keyring: false }),
    Model.fleetOverlayAllowed("create", { enrolled: true, revalidating: false, waiting_for_keyring: false }),
    Model.fleetOverlayAllowed("result", { enrolled: false, revalidating: true, waiting_for_keyring: false }),
    Model.fleetOverlayAllowed("", { enrolled: false, revalidating: true, waiting_for_keyring: true })
  ],
  [true, false, false, false, false, true, false, false, true, true]
)

const mbpAddr = "70:13:84:E6:89:84"
const fleetDevs = [
  { address: localAddr, label: "omarchy-xps", kind: "omarchy", discovered: false, nearby: true },
  { address: peerAddr, label: "lg-gram", kind: "omarchy", discovered: false, nearby: true },
  { address: mbpAddr, label: "omarchy-mbp", kind: "omarchy", discovered: false, nearby: true }
]
// 1. Requester (gram) while MBP owns idle audio and XPS is standby: waiting_admission immediately moves XPS to tray.
const gramReq = stepStatus(null, 5000, {
  local_address: peerAddr, local_name: "lg-gram", connected: false, devices: fleetDevs,
  fleet: {
    enrolled: true, phase: "idle",
    roster: { reporter: localAddr, peers: [mbpAddr, localAddr], audio_source: mbpAddr, audio_idle: true, pending: false },
    routing: { phase: "waiting_admission", busy: true, peer: localAddr, retain: "" }
  }
})
check(
  "requester moves standby peer to tray during idle waiting_admission",
  [
    gramReq.seat.seats.omarchy.map((d) => d.label),
    gramReq.seat.availableOmarchy.map((d) => d.label).sort(),
    gramReq.seat.incomingOmarchyAddress,
    gramReq.seat.switching,
    gramReq.seat.omarchyTransitionLabel
  ],
  [["omarchy-mbp"], ["lg-gram", "omarchy-xps"], peerAddr, true, "Switching…"]
)
// 2. Evictee (xps) while still BlueZ-connected in waiting_connection (retain=mbp): immediately moves itself to tray.
const xpsYield = stepStatus(null, 5100, {
  local_address: localAddr, local_name: "omarchy-xps", connected: true, bluez_connected: true,
  connected_peers: [mbpAddr, localAddr], peer_list_updated_ms: 5000, devices: fleetDevs,
  audio_owner: { holder: "remote", playing: false }, remote_source_address: mbpAddr,
  fleet: {
    enrolled: true, phase: "idle",
    routing: { phase: "waiting_connection", busy: true, peer: peerAddr, retain: mbpAddr }
  }
})
check(
  "evictee moves itself to tray while waiting_connection retains other peer",
  [
    xpsYield.seat.seats.omarchy.map((d) => d.label),
    xpsYield.seat.availableOmarchy.map((d) => d.label).sort(),
    xpsYield.seat.incomingOmarchyAddress,
    xpsYield.seat.switching,
    xpsYield.seat.omarchyTransitionLabel
  ],
  [["omarchy-mbp"], ["lg-gram", "omarchy-xps"], peerAddr, true, "Switching…"]
)
// 3. Stayer (mbp) observing peer handover (xps -> gram): immediately moves xps to tray while holding right for gram.
const mbpStay = stepStatus(null, 5200, {
  local_address: mbpAddr, local_name: "omarchy-mbp", connected: true, bluez_connected: true,
  connected_peers: [mbpAddr, localAddr], peer_list_updated_ms: 5000, devices: fleetDevs,
  audio_owner: { holder: "local", playing: false },
  fleet: {
    enrolled: true, phase: "idle",
    routing: { phase: "idle", busy: false, peer: "", retain: "", handover: { outgoing: localAddr, incoming: peerAddr } }
  }
})
check(
  "stayer moves outgoing peer to tray on observed handover",
  [
    mbpStay.seat.seats.omarchy.map((d) => d.label),
    mbpStay.seat.availableOmarchy.map((d) => d.label).sort(),
    mbpStay.seat.incomingOmarchyAddress,
    mbpStay.seat.switching,
    mbpStay.seat.omarchyTransitionLabel
  ],
  [["omarchy-mbp"], ["lg-gram", "omarchy-xps"], peerAddr, true, "Switching…"]
)
// 4. Evictee (xps) after disconnecting keeps Switching… and incoming=gram even when MBP broadcasts solo [mbp].
const xpsAfterDrop = stepStatus(xpsYield, 5600, {
  local_address: localAddr, local_name: "omarchy-xps", connected: false, bluez_connected: false,
  connected_peers: [], devices: fleetDevs,
  fleet: {
    enrolled: true, phase: "idle",
    roster: { reporter: mbpAddr, peers: [mbpAddr], audio_source: mbpAddr, audio_idle: true, pending: false },
    routing: { phase: "waiting_connection", busy: true, peer: peerAddr, retain: mbpAddr }
  }
})
check(
  "evictee stays switching with incoming peer after disconnect while stayer reports solo roster",
  [
    xpsAfterDrop.seat.seats.omarchy.map((d) => d.label),
    xpsAfterDrop.seat.availableOmarchy.map((d) => d.label).sort(),
    xpsAfterDrop.seat.incomingOmarchyAddress,
    xpsAfterDrop.seat.switching,
    xpsAfterDrop.seat.omarchyTransitionLabel
  ],
  [["omarchy-mbp"], ["lg-gram", "omarchy-xps"], peerAddr, true, "Switching…"]
)
const xpsAfterComplete = stepStatus(xpsAfterDrop, 5600, {
  local_address: localAddr, local_name: "omarchy-xps", connected: false, bluez_connected: false,
  devices: fleetDevs,
  fleet_outcome: { at_ms: 5600, result: "admitted", peer: peerAddr, retain: mbpAddr },
  fleet: {
    enrolled: true, phase: "idle",
    roster: { reporter: mbpAddr, peers: [mbpAddr], audio_source: mbpAddr, audio_idle: false, pending: false },
    routing: { phase: "success", busy: false, peer: peerAddr, retain: mbpAddr }
  }
})
check(
  "evictee keeps switching and incoming peer after route success until BLE roster includes incoming peer",
  [
    xpsAfterComplete.seat.seats.omarchy.map((d) => d.label),
    xpsAfterComplete.seat.availableOmarchy.map((d) => d.label).sort(),
    xpsAfterComplete.seat.incomingOmarchyAddress,
    xpsAfterComplete.seat.switching,
    xpsAfterComplete.seat.omarchyTransitionLabel
  ],
  [["omarchy-mbp"], ["lg-gram", "omarchy-xps"], peerAddr, true, "Switching…"]
)
const xpsAfterGramJoined = stepStatus(xpsAfterComplete, 6200, {
  local_address: localAddr, local_name: "omarchy-xps", connected: false, bluez_connected: false,
  devices: fleetDevs,
  fleet_outcome: { at_ms: 5600, result: "admitted", peer: peerAddr, retain: mbpAddr },
  fleet: {
    enrolled: true, phase: "idle",
    roster: { reporter: mbpAddr, peers: [mbpAddr, peerAddr], audio_source: mbpAddr, audio_idle: false, pending: false },
    routing: { phase: "success", busy: false, peer: peerAddr, retain: mbpAddr }
  }
})
check(
  "evictee clears switching once BLE roster confirms incoming peer joined",
  [
    xpsAfterGramJoined.seat.seats.omarchy.map((d) => d.label).sort(),
    xpsAfterGramJoined.seat.switching,
    xpsAfterGramJoined.seat.attempt.kind,
    xpsAfterGramJoined.handedOverAddress
  ],
  [["lg-gram", "omarchy-mbp"], false, "none", ""]
)
// 5. Unseated 4th observer immediately moves outgoing peer to tray when handover is observed over BLE.
const dev4Addr = "11:22:33:44:55:66"
const dev4Obs = stepStatus(null, 5700, {
  local_address: dev4Addr, local_name: "omarchy-four", connected: false,
  devices: fleetDevs.concat([{ address: dev4Addr, label: "omarchy-four", kind: "omarchy", discovered: false, nearby: false }]),
  fleet: {
    enrolled: true, phase: "idle",
    roster: { reporter: mbpAddr, peers: [mbpAddr, localAddr], audio_source: mbpAddr, audio_idle: true, pending: false },
    routing: { phase: "idle", busy: false, peer: "", retain: "", handover: { outgoing: localAddr, incoming: peerAddr } }
  }
})
check(
  "unseated observer moves outgoing peer to tray on observed handover",
  [
    dev4Obs.seat.seats.omarchy.map((d) => d.label),
    dev4Obs.seat.availableOmarchy.map((d) => d.label).sort(),
    dev4Obs.seat.incomingOmarchyAddress,
    dev4Obs.seat.switching,
    dev4Obs.seat.omarchyTransitionLabel
  ],
  [["omarchy-mbp"], ["lg-gram", "omarchy-four", "omarchy-xps"], peerAddr, true, "Switching…"]
)

// 6. Connecting Omarchy host with unknown Apple seat (before direct PodPeers arrives) must NOT
//    clear the playing Omarchy peer's glow and music effects when fleet roster drops out.
const xpsJoiningMidConnect = stepStatus(null, 7000, {
  local_address: localAddr, local_name: "omarchy-xps",
  connected: true, bluez_connected: true,
  control_connection: { stage: "ready" },
  connected_peers: [localAddr, mbpAddr],
  peer_list_updated_ms: 0,
  audio_owner: { holder: "remote", playing: true },
  remote_playing: true,
  roster_audio_owner: mbpAddr,
  devices: fleetDevs.concat([{ address: iphoneAddr, label: "iPhone", kind: "apple", model: "iPhone16,1" }]),
  fleet: {
    enrolled: true, phase: "idle",
    roster: { reporter: mbpAddr, peers: [mbpAddr, localAddr], audio_source: mbpAddr, audio_idle: false, pending: false },
    routing: { phase: "idle", busy: false }
  }
})
check(
  "unknown Apple seat during direct connect keeps playing Omarchy peer glow and effects",
  [
    xpsJoiningMidConnect.seat.omarchyOwnsAudio,
    xpsJoiningMidConnect.seat.audioPlaying,
    xpsJoiningMidConnect.seat.audioDeviceAddress
  ],
  [true, true, mbpAddr]
)

// 7. Apple tray devices stay visible on both incoming and outgoing Omarchy hosts while
//    the left Omarchy seat is vacated during a background handover and MBP stays seated right.
const fleetWithApple = fleetDevs.concat([{ address: iphoneAddr, label: "iPhone", kind: "apple", model: "iPhone16,1" }])
const xpsBeforeJoin = stepStatus(null, 8000, {
  local_address: localAddr, local_name: "omarchy-xps", connected: false, bluez_connected: false,
  devices: fleetWithApple,
  audio_owner: { holder: "remote", playing: true },
  fleet: {
    enrolled: true, phase: "idle",
    roster: { reporter: mbpAddr, peers: [mbpAddr, peerAddr], audio_source: mbpAddr, audio_idle: false, pending: false },
    routing: { phase: "idle", busy: false }
  }
})
const xpsDuringJoin = stepStatus(xpsBeforeJoin, 8200, {
  local_address: localAddr, local_name: "omarchy-xps", connected: false, bluez_connected: false,
  devices: fleetWithApple,
  audio_owner: { holder: "remote", playing: true },
  fleet: {
    enrolled: true, phase: "idle",
    roster: { reporter: mbpAddr, peers: [mbpAddr, peerAddr], audio_source: mbpAddr, audio_idle: false, pending: false },
    routing: { phase: "waiting_admission", busy: true, peer: peerAddr, retain: mbpAddr }
  }
})
const xpsAppleTray = Model.appleSeat(
  xpsDuringJoin.seat.seats.apple, xpsDuringJoin.seat.availableApple, xpsDuringJoin.seat.audioDeviceAddress,
  { busy: false, connected: false, enabled: false }, xpsDuringJoin.seat.appleTrayAvailable, xpsDuringJoin.seat.appleTrayRemembered
)
check(
  "incoming host keeps Apple tray visible while peer vacates left Omarchy seat",
  [xpsDuringJoin.seat.appleTrayAvailable, xpsAppleTray.waiting.map((d) => d.label)],
  [true, ["iPhone"]]
)

const gramBeforeVacate = stepStatus(null, 9000, {
  local_address: peerAddr, local_name: "lg-gram", connected: true, bluez_connected: true,
  control_connection: { stage: "ready" }, connected_peers: [peerAddr, mbpAddr], peer_list_updated_ms: 9000,
  audio_owner: { holder: "remote", playing: true }, remote_source_address: mbpAddr, roster_audio_owner: mbpAddr,
  devices: fleetWithApple,
  fleet: { enrolled: true, phase: "idle", routing: { phase: "idle", busy: false } }
})
const gramDuringHandover = stepStatus(gramBeforeVacate, 9200, {
  local_address: peerAddr, local_name: "lg-gram", connected: false, bluez_connected: false,
  control_connection: { stage: "idle" }, connected_peers: [], peer_list_updated_ms: 0,
  audio_owner: { holder: "remote", playing: true }, remote_source_address: mbpAddr, roster_audio_owner: mbpAddr,
  devices: fleetWithApple,
  fleet: { enrolled: true, phase: "idle", routing: { phase: "waiting_connection", busy: true, peer: localAddr, retain: mbpAddr } }
})
const gramAppleTray = Model.appleSeat(
  gramDuringHandover.seat.seats.apple, gramDuringHandover.seat.availableApple, gramDuringHandover.seat.audioDeviceAddress,
  { busy: false, connected: false, enabled: false }, gramDuringHandover.seat.appleTrayAvailable, gramDuringHandover.seat.appleTrayRemembered
)
check(
  "outgoing host keeps Apple tray visible while vacating left Omarchy seat during handover",
  [gramDuringHandover.seat.appleTrayAvailable, gramAppleTray.waiting.map((d) => d.label)],
  [true, ["iPhone"]]
)

if (failures > 0) Deno.exit(1)
console.log("model.test.js: all checks passed")
