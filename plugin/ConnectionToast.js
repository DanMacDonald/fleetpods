.pragma library
.import "Model.js" as Model

var owner = "", ownerAt = 0, serial = 0, diagnostic = {}, machine = initial(), previewAt = 0, demo = 0
var volume = volumeInitial(), volumeDemo = 0
var invite = inviteInitial(), inviteDemo = 0
var VOLUME_MS = 2000, LEAD = 500, HOLD = 1000, LIMIT_MS = 30000, WAITING_MS = 10000, PREVIEW_MS = 14000, LEASE_MS = 1500

function acquire(tok, now) {
  if (!owner || owner === tok || (now && ownerAt && now - ownerAt > LEASE_MS)) owner = tok
  if (owner === tok && now) ownerAt = now
  return owner === tok
}
function release(tok) { if (owner === tok) { machine.visible = false; invite.visible = false; previewAt = demo = inviteDemo = 0; owner = ""; ownerAt = 0 } }
function token() { return "fleetpods-toast-" + (++serial) }
function preview(now) { previewAt = now }
function previewVolume(now) { volumeDemo = now }
function previewInvite(now) { inviteDemo = now }
function reset() { machine = initial(); volume = volumeInitial(); invite = inviteInitial(); volumeDemo = 0; inviteDemo = 0 }
function endPreview() { previewAt = demo = 0; machine = initial() }
function previewInput(age) {
  return { key: "preview", target: "preview", busy: age < 5000,
    phase: age < 2000 ? "connecting" : age < 4000 ? "preparing" : age < 5000 ? "routing" : "playing" }
}
function advance(input, now, observed, duration, enabled) {
  if (enabled === false) { endPreview(); inviteDemo = 0; volumeDemo = 0 }
  if (previewAt !== demo) { demo = previewAt; machine = initial() }
  if (demo) input = Object.assign({}, input, previewInput(now - demo))
  machine = step(machine, input, now, observed, duration, enabled)
  var result = presentation(machine, now, duration)
  result.preview = demo !== 0
  if (demo && (!machine.visible || now - demo >= PREVIEW_MS)) endPreview()
  if (inviteDemo && now - inviteDemo >= 6000) inviteDemo = 0
  var inviteInput = inviteDemo ? Object.assign({}, input, { inviteId: "preview-" + inviteDemo, invitePeer: "omarchy-xps", panelOpen: false }) : input
  invite = inviteStep(invite, inviteInput, observed, enabled)
  if (invite.visible) return invitePresentation(invite, inviteDemo !== 0)
  if (volumeDemo && now - volumeDemo >= 3000) volumeDemo = 0
  if (volumeDemo) input = Object.assign({}, input, { volumeAt: now, volume: Math.round(50 + 35 * Math.sin((now - volumeDemo) / 450)) })
  volume = volumeStep(volume, input, now, observed, enabled)
  return result.visible || !volume.visible ? result : volumePresentation(volume, volumeDemo !== 0)
}

function inviteInitial() { return { id: "", peer: "", dismissed: "", episode: "", visible: false } }
function inviteStep(previous, input, observed, enabled) {
  observed = observed || {}
  var s = Object.assign({}, previous)
  if (s.visible && observed.episode === s.episode && (observed.dismissed || observed.failed)) s.dismissed = s.id
  s.id = input.inviteId || ""; s.peer = input.invitePeer || ""
  if (s.id && (input.panelOpen || enabled === false)) s.dismissed = s.id
  s.visible = enabled !== false && s.id !== "" && !input.panelOpen && s.id !== s.dismissed
  if (s.visible && previous.id !== s.id) s.episode = "invite:" + s.id
  return s
}
function invitePresentation(s, prev) {
  var peer = s.peer || "A nearby machine", body = peer + " is inviting you to join their fleet"
  return { episode: s.episode, visible: true, phase: "invite", name: "Fleet invitation", variant: "fleet",
    battery: -1, volume: -1, artworkProgress: 1, animating: false, preview: prev, sticky: true,
    text: { summary: "Fleet invitation", body: body, detail: body } }
}

function volumeInitial() { return { started: 0, at: 0, dismissed: 0, visible: false, input: {} } }
function volumeStep(previous, input, now, observed, enabled) {
  observed = observed || {}
  var s = Object.assign({}, previous, { input: input })
  if (s.visible && observed.episode === -s.started && (observed.dismissed || observed.failed)) s.dismissed = s.at
  s.at = input.volumeAt || 0
  if (s.at > 0 && enabled === false) s.dismissed = s.at
  s.visible = enabled !== false && input.volume >= 0 && s.at > 0 && s.at !== s.dismissed && Math.abs(now - s.at) < VOLUME_MS
  if (s.visible && !previous.visible) s.started = now
  return s
}
function volumePresentation(s, prev) {
  var name = s.input.name || "AirPods"
  return { episode: -s.started, visible: true, phase: "volume", name: name, variant: s.input.variant || "max",
    battery: s.input.battery, volume: s.input.volume, artworkProgress: 1, animating: prev, preview: prev,
    text: { summary: name + " volume", body: s.input.volume + "%", detail: "" } }
}

function initial() {
  return { busy: false, key: "", target: null, started: 0, ended: 0, phase: "", visible: false, suppressed: false, artworkStarted: null, input: {} }
}
function label(value) {
  return String(value || "AirPods").slice(0, 100).replace(/[<>]/g, function(c) { return c === "<" ? "‹" : "›" })
    .replace(/&/g, "＆").replace(/[\x00-\x1f\x7f]/g, " ")
}
function opensToast(phase) {
  return phase === "connecting" || phase === "preparing" || phase === "routing" || phase === "playing"
}
function project(status, reachable, now, panelOpen) {
  var s = status || {}, life = s.connectionLifecycle || {}, native = s.nativeHandoff || {}, state = life.state || "", fleet = s.fleet || {}, route = fleet.routing || {}
  var key = (s.accessories || []).filter(function(a) { return a.selected }).map(function(a) { return a.address }).join("") || s.deviceName || s.modelName || "pods"
  var success = state === "streaming" && s.audioTransportActive === true
  var busy = reachable && !success && Model.acquiringPlayback(s)
  var phase = success ? "playing" : state === "routing" ? "routing" : state === "preparing_paths" || state === "completing_profiles" ? "preparing" : "connecting"
  if (life.waiting_for === "output_running") phase = "waiting"
  if (state === "failed" || (!busy && !success && (native.failure || route.phase === "failed"))) phase = "failed"
  else if (state === "interrupted" || (!busy && !success)) phase = "cancelled"
  if (!reachable) phase = "offline"
  var taker = phase === "cancelled" && Model.playingOn(s, "remote") ? Model.peerInfo(s.remoteSourceAddress, s.localAddress, s.localName, s.devices) : null
  var levels = (s.isHeadset ? [s.headset] : [s.left, s.right]).filter(function(p) { return p && typeof p.level === "number" && p.level >= 0 && p.level <= 100 }).map(function(p) { return p.level })
  var fresh = s.connected || (Number(s.lastAdvertisementMs) > 0 && now - s.lastAdvertisementMs < 300000)
  var target = reachable && state ? ((opensToast(phase) && (busy || (s.ownershipIntent === "claim" && success))) || s.audioTransportActive === true ? key : "") : null
  var vol = s.volume || {}, inviteId = reachable && fleet.phase === "incoming" ? String(fleet.id || "") : ""
  var invitePeer = inviteId ? label(fleet.peer_name || fleet.peer_address || "A nearby machine") : ""
  return { key: key, target: target, busy: busy, phase: phase, transportActive: s.audioTransportActive === true, name: label(s.modelName || s.deviceName),
    takenBy: taker && taker.kind !== "unknown" ? label(taker.label) : "",
    volume: typeof vol.percent === "number" ? vol.percent : -1, volumeAt: vol.adjustedMs || 0,
    inviteId: inviteId, invitePeer: invitePeer, panelOpen: panelOpen === true,
    variant: s.isHeadset ? "max" : "pro", battery: fresh && levels.length ? Math.min.apply(Math, levels) : -1 }
}
function step(previous, input, now, observed, duration, enabled) {
  observed = observed || {}; duration = duration === undefined ? 1000 : duration
  var busy = enabled !== false && input.busy, s = Object.assign({}, previous)
  var alreadyStreaming = input.transportActive === true && (s.target === null || s.target === input.key)
  var acquired = input.target && s.target !== null && input.target !== s.target && opensToast(input.phase)
  var progressing = busy && !alreadyStreaming && opensToast(input.phase) && (!s.busy || s.key !== input.key || !s.started)
  if ((!s.visible || s.key !== input.key) && (acquired || progressing)) s = Object.assign(initial(), { key: input.key, started: now, visible: true })
  s.busy = busy; s.target = input.target === undefined ? null : input.target; s.input = input; s.phase = input.phase
  var current = observed.episode === undefined || observed.episode === s.started
  if (enabled === false || (current && (observed.dismissed || observed.failed))) s.suppressed = true
  if (s.visible) {
    if (s.key !== input.key) s.suppressed = true
    if (current && observed.attached && input.phase === "playing" && s.artworkStarted === null) s.artworkStarted = now
    if (busy) s.ended = 0
    else if (!s.ended || (input.phase === "playing" && previous.phase !== "playing")) s.ended = now
    var deadline = s.ended + (input.phase === "playing" ? HOLD : 3000)
    if (input.phase === "playing" && s.artworkStarted !== null) deadline = Math.max(deadline, s.artworkStarted + LEAD + duration + HOLD)
    if (s.suppressed || now - s.started >= LIMIT_MS || (s.ended && now >= deadline) || (input.phase === "waiting" && now - s.started >= WAITING_MS)) s.visible = false
  }
  return s
}
function presentation(s, now, duration) {
  var progress = s.artworkStarted === null ? 0 : duration <= 0 ? 1 : Math.max(0, Math.min(1, (now - s.artworkStarted - LEAD) / duration))
  return { episode: s.started, visible: s.visible, phase: s.phase, name: s.input.name || "AirPods", variant: s.input.variant || "max",
    battery: s.input.battery === undefined ? -1 : s.input.battery, artworkProgress: progress,
    animating: s.visible && s.artworkStarted !== null && progress < 1, text: text(s.input) }
}
function text(input) {
  var suffix = { connecting: "connecting…", preparing: "preparing audio…", routing: "routing audio…",
    waiting: "connected", playing: "playing", failed: "couldn’t connect", offline: "connection interrupted", cancelled: "connection ended" }
  var body = input.phase === "waiting" ? "Waiting for audio" : input.phase === "playing" ? "Audio is playing on your pods"
    : input.phase === "failed" || input.phase === "offline" ? "Check FleetPods for details"
    : input.phase === "cancelled" ? (input.takenBy ? input.takenBy + " took them back" : "Audio connection cancelled") : "Connecting audio"
  return { summary: (input.name || "AirPods") + " " + (suffix[input.phase] || "connecting…"), body: body,
    detail: ({ connecting: "Connecting…", preparing: "Preparing audio…", routing: "Routing audio…", playing: "Playing" })[input.phase] || body }
}
