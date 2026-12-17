.pragma library
.import "Model.js" as Model
var owner = "", ownerAt = 0, serial = 0, diagnostic = {}, machine = initial(), previewAt = 0, demo = 0, volume = volumeInitial(), volumeDemo = 0, invite = inviteInitial(), inviteDemo = 0, LIMIT_MS = 30000
function acquire(tok, now) { if (!owner || owner === tok || (now && ownerAt && now - ownerAt > 1500)) owner = tok; if (owner === tok && now) ownerAt = now; return owner === tok }
function release(tok) { if (owner === tok) { machine.visible = invite.visible = false; previewAt = demo = inviteDemo = ownerAt = 0; owner = "" } }
function token() { return "fleetpods-toast-" + (++serial) }
function preview(now) { previewAt = now }
function previewVolume(now) { volumeDemo = now }
function previewInvite(now) { inviteDemo = now }
function needsTick() { return !!(machine.visible || invite.visible || volume.visible || previewAt || demo || inviteDemo || volumeDemo) }
function reset() { machine = initial(); volume = volumeInitial(); invite = inviteInitial(); volumeDemo = inviteDemo = 0 }
function initial() { return { busy: false, key: "", target: null, started: 0, ended: 0, phase: "", visible: false, suppressed: false, artworkStarted: null, input: {} } }
function inviteInitial() { return { id: "", peer: "", dismissed: "", episode: "", visible: false } }
function volumeInitial() { return { started: 0, at: 0, dismissed: 0, visible: false, input: {} } }
function label(v) { return String(v || "AirPods").slice(0, 100).replace(/[<>]/g, function(c) { return c === "<" ? "‹" : "›" }).replace(/&/g, "＆").replace(/[\x00-\x1f\x7f]/g, " ") }
function opensToast(p) { return ["connecting", "preparing", "routing", "playing"].indexOf(p) >= 0 }
function wasClosed(vis, ep, obs) { return !!(vis && obs && obs.episode === ep && (obs.dismissed || obs.failed)) }
function advance(input, now, observed, duration, enabled) {
  if (enabled === false) { previewAt = demo = inviteDemo = volumeDemo = 0; machine = initial() }
  if (previewAt !== demo) { demo = previewAt; machine = initial() }
  if (demo) { var age = now - demo; input = Object.assign({}, input, { key: "preview", target: "preview", busy: age < 5000, phase: age < 2000 ? "connecting" : age < 4000 ? "preparing" : age < 5000 ? "routing" : "playing" }) }
  machine = step(machine, input, now, observed, duration, enabled)
  var res = presentation(machine, now, duration); res.preview = demo !== 0
  if (demo && (!machine.visible || now - demo >= 14000)) { previewAt = demo = 0; machine = initial() }
  if (inviteDemo && now - inviteDemo >= 6000) inviteDemo = 0
  var invIn = inviteDemo ? Object.assign({}, input, { inviteId: "preview-" + inviteDemo, invitePeer: "omarchy-xps", panelOpen: false }) : input
  var inv = Object.assign({}, invite); if (wasClosed(inv.visible, inv.episode, observed)) inv.dismissed = inv.id
  inv.id = invIn.inviteId || ""; inv.peer = invIn.invitePeer || ""; if (inv.id && (invIn.panelOpen || enabled === false)) inv.dismissed = inv.id
  inv.visible = enabled !== false && inv.id !== "" && !invIn.panelOpen && inv.id !== inv.dismissed; if (inv.visible && invite.id !== inv.id) inv.episode = "invite:" + inv.id; invite = inv
  if (invite.visible) return { episode: invite.episode, visible: true, phase: "invite", name: "Fleet invitation", variant: "fleet", battery: -1, volume: -1, artworkProgress: 1, animating: false, preview: inviteDemo !== 0, text: { detail: (invite.peer || "A nearby machine") + " is inviting you to join their fleet" } }
  if (volumeDemo && now - volumeDemo >= 3000) volumeDemo = 0
  if (volumeDemo) input = Object.assign({}, input, { volumeAt: now, volume: Math.round(50 + 35 * Math.sin((now - volumeDemo) / 450)) })
  var vol = Object.assign({}, volume, { input: input }); if (wasClosed(vol.visible, -vol.started, observed)) vol.dismissed = vol.at
  vol.at = input.volumeAt || 0; if (vol.at > 0 && enabled === false) vol.dismissed = vol.at
  vol.visible = enabled !== false && input.volume >= 0 && vol.at > 0 && vol.at !== vol.dismissed && Math.abs(now - vol.at) < 2000; if (vol.visible && !volume.visible) vol.started = now; volume = vol
  return res.visible || !volume.visible ? res : { episode: -volume.started, visible: true, phase: "volume", name: volume.input.name || "AirPods", variant: volume.input.variant || "max", battery: volume.input.battery, volume: volume.input.volume, artworkProgress: 1, animating: volumeDemo !== 0, preview: volumeDemo !== 0, text: { detail: "" } }
}
function project(status, reachable, now, panelOpen) {
  var s = status || {}, life = s.connectionLifecycle || {}, native = s.nativeHandoff || {}, state = life.state || "", fleet = s.fleet || {}, route = fleet.routing || {}
  var key = (s.accessories || []).filter(function(a) { return a.selected }).map(function(a) { return a.address }).join("") || s.deviceName || s.modelName || "pods"
  var ok = state === "streaming" && s.audioTransportActive === true, waitOut = life.waiting_for === "output_running", busy = reachable && !ok && !waitOut && Model.acquiringPlayback(s)
  var phase = !reachable ? "offline" : state === "failed" || (!busy && !ok && !waitOut && (native.failure || route.phase === "failed")) ? "failed" : waitOut ? "waiting" : state === "interrupted" || (!busy && !ok) ? "cancelled" : ok ? "playing" : state === "routing" ? "routing" : (state === "preparing_paths" || state === "completing_profiles") ? "preparing" : "connecting"
  var taker = phase === "cancelled" && Model.playingOn(s, "remote") ? Model.peerInfo(s.remoteSourceAddress, s.localAddress, s.localName, s.devices) : null
  var levels = (s.isHeadset ? [s.headset] : [s.left, s.right]).filter(function(p) { return p && typeof p.level === "number" && p.level >= 0 && p.level <= 100 }).map(function(p) { return p.level })
  var fresh = s.connected || (Number(s.lastAdvertisementMs) > 0 && now - s.lastAdvertisementMs < 300000), vol = s.volume || {}, inviteId = reachable && fleet.phase === "incoming" ? String(fleet.id || "") : ""
  var audible = !(native.enabled === true && native.audio_active === false)
  var claimed = opensToast(phase) && (busy || (s.ownershipIntent === "claim" && ok && audible))
  var target = reachable && state ? (claimed ? key : "") : null
  return { key: key, target: target, busy: busy, phase: phase, transportActive: s.audioTransportActive === true, name: label(s.modelName || s.deviceName), takenBy: taker && taker.kind !== "unknown" ? label(taker.label) : "", volume: typeof vol.percent === "number" ? vol.percent : -1, volumeAt: vol.adjustedMs || 0, inviteId: inviteId, invitePeer: inviteId ? label(fleet.peer_name || fleet.peer_address || "A nearby machine") : "", panelOpen: panelOpen === true, variant: s.isHeadset ? "max" : "pro", battery: fresh && levels.length ? Math.min.apply(Math, levels) : -1 }
}
function step(prev, input, now, obs, duration, enabled) {
  obs = obs || {}; duration = duration === undefined ? 1000 : duration
  var busy = enabled !== false && input.busy, s = Object.assign({}, prev), already = (input.transportActive === true && (s.target === null || s.target === input.key)) || (s.target === input.key && !s.visible && input.phase === "routing")
  var acquired = input.target && s.target !== null && input.target !== s.target && opensToast(input.phase), prog = busy && !already && opensToast(input.phase) && (!s.busy || s.key !== input.key || !s.started)
  if ((!s.visible || s.key !== input.key) && (acquired || prog)) s = Object.assign(initial(), { key: input.key, started: now, visible: true })
  var keep = !s.visible && (input.phase === "waiting" || input.phase === "playing") && (s.target === input.key || (s.target === null && input.phase === "waiting"))
  s.busy = busy; s.target = input.target == null ? null : (input.target || (input.transportActive === true && s.target === null ? input.key : "") || (keep ? input.key : "")); s.input = input; s.phase = input.phase
  var cur = obs.episode === undefined || obs.episode === s.started
  if (enabled === false || (cur && (obs.dismissed || obs.failed))) s.suppressed = true
  if (s.visible) {
    if (s.key !== input.key) s.suppressed = true
    if (cur && obs.attached && input.phase === "playing" && s.artworkStarted === null) s.artworkStarted = now
    if (busy) s.ended = 0; else if (!s.ended || (input.phase === "playing" && prev.phase !== "playing")) s.ended = now
    var dl = s.ended + (input.phase === "playing" ? 1000 : input.phase === "waiting" ? 800 : 3000)
    if (input.phase === "playing" && s.artworkStarted !== null) dl = Math.max(dl, s.artworkStarted + 1500 + duration)
    if (s.suppressed || now - s.started >= 30000 || (s.ended && now >= dl)) s.visible = false
  }
  return s
}
function presentation(s, now, dur) {
  var p = s.artworkStarted === null ? 0 : dur <= 0 ? 1 : Math.max(0, Math.min(1, (now - s.artworkStarted - 500) / dur))
  return { episode: s.started, visible: s.visible, phase: s.phase, name: s.input.name || "AirPods", variant: s.input.variant || "max", battery: s.input.battery === undefined ? -1 : s.input.battery, artworkProgress: p, animating: s.visible && s.artworkStarted !== null && p < 1, text: text(s.input) }
}
function text(i) {
  var d = ({ connecting: "Connecting…", preparing: "Preparing audio…", routing: "Routing audio…", waiting: "Routing audio…", playing: "Playing", failed: "Check FleetPods for details", offline: "Check FleetPods for details" })[i.phase]
  return { detail: d || (i.takenBy ? i.takenBy + " took them back" : "Audio connection cancelled") }
}
