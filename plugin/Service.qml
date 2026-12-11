import QtQuick
import Quickshell
import Quickshell.Io
import Quickshell.Wayland
import "Model.js" as Model

Item {
  id: root
  Component.onCompleted: console.log("fleetpods-activity policy=fresh-input-only")
  property var settings: ({}); readonly property bool fleetBusy: fleetProcess.running; property string fleetRequestError: ""
  signal fleetRequestFinished(bool ok, string error)
  function fleetCommand(request) {
    if (fleetProcess.running) return
    fleetRequestError = ""; fleetProcess.request = JSON.stringify(request); fleetProcess.running = true
  }
  Process {
    id: fleetProcess; property string request: ""; command: [root.ctlPath, "fleet"]; stdinEnabled: true
    onStarted: { write(request + "\n"); request = "" }
    stdout: StdioCollector { id: fleetReply; waitForEnd: true }
    stderr: StdioCollector { id: fleetError; waitForEnd: true }
    onExited: function(code) {
      var reply = (fleetReply.text || fleetError.text).trim(), ok = code === 0 && reply.indexOf("error:") !== 0
      if (!ok) root.fleetRequestError = reply.replace(/^error:\s*/, "") || "Fleet request failed. Check Bluetooth and try again."
      root.fleetRequestFinished(ok, root.fleetRequestError); root.refresh()
    }
  }

  IdleMonitor {
    id: desk; timeout: 2; respectInhibitors: false; property bool observedIdle: false
    onIsIdleChanged: {
      console.log("fleetpods-activity idle=" + isIdle); root.reportDesk(isIdle)
      if (isIdle) observedIdle = true
      else if (observedIdle && !screensaverCheck.running) { screensaverCheck.observedMs = Date.now(); screensaverCheck.running = true }
    }
  }
  property string deskPending: ""
  function reportDesk(idle) {
    var report = "desktop-idle:" + (idle ? "1" : "0") + ":" + Date.now().toFixed(0)
    if (deskProcess.running) deskPending = report; else { deskProcess.report = report; deskProcess.running = true }
  }
  Process {
    id: deskProcess; property string report: ""; command: [root.ctlPath, report]
    onExited: { if (!root.deskPending) return; report = root.deskPending; root.deskPending = ""; running = true }
  }
  property string scanPausePending: ""
  function setScanPaused(paused) {
    var verb = paused ? "scan:pause" : "scan:resume"
    if (scanPauseProcess.running) scanPausePending = verb
    else { scanPauseProcess.verb = verb; scanPauseProcess.running = true }
  }
  Process {
    id: scanPauseProcess; property string verb: ""; command: [root.ctlPath, verb]
    onExited: { if (!root.scanPausePending) return; verb = root.scanPausePending; root.scanPausePending = ""; running = true }
  }
  property string panelOpenPending: ""
  function setPanelOpen(open) {
    var verb = open ? "panel:open" : "panel:closed"
    if (panelOpenProcess.running) panelOpenPending = verb
    else { panelOpenProcess.verb = verb; panelOpenProcess.running = true }
  }
  Process {
    id: panelOpenProcess; property string verb: ""; command: [root.ctlPath, verb]
    onExited: { if (!root.panelOpenPending) return; verb = root.panelOpenPending; root.panelOpenPending = ""; running = true }
  }
  Process {
    id: screensaverCheck; property real observedMs: 0
    command: ["sh", "-c", "up() { hyprctl clients -j | grep -q '\"class\": \"org.omarchy.screensaver\"'; }; up || exit 0; for i in $(seq 12); do sleep 0.25; up || exit 0; done; exit 1"]
    onExited: function(code) { if (code === 0) root.requestActivity("desktop-resumed", observedMs); else console.log("fleetpods-activity ignored: the screensaver is still up") }
  }

  readonly property int activityHoldMs: 9000; property bool activityHold: false; property real activityRequestedMs: 0; property real routeFailedMs: 0
  property var statusLogState: Model.statusLogState()
  function stepStatusLog(event) {
    event.t = Date.now(); statusLogState = Model.statusLog(statusLogState, event)
    if (statusLogState.wakeAt > 0) { statusLogWake.interval = Math.max(1, statusLogState.wakeAt - event.t); statusLogWake.restart() } else statusLogWake.stop()
  }
  function noteSeatClick() { stepStatusLog({ ev: "click" }) }
  Timer { id: statusLogWake; repeat: false; onTriggered: root.stepStatusLog({ ev: "tick" }) }

  function requestActivity(source, observedMs) {
    if (!daemonReachable || busy || activityHold || activityProcess.running) return
    console.log("fleetpods-activity request source=" + String(source || "unspecified") + " connected=" + connected + " idle=" + desk.isIdle)
    activityHold = !connected; activityRequestedMs = Date.now(); activityProcess.observedMs = observedMs; activityProcess.running = true
  }
  function routeFailedSinceRequest() { return activityRequestedMs > 0 && routeFailedMs >= activityRequestedMs }
  function releaseActivityHold() { activitySettle.stop(); activityHold = false }
  Process {
    id: activityProcess; property real observedMs: 0; command: [root.ctlPath, "desktop-activity:" + observedMs.toFixed(0)]
    stdout: StdioCollector { id: activityOut; waitForEnd: true }
    onExited: function (code) {
      if (root.connected) { root.releaseActivityHold(); return }
      var reply = String(activityOut.text || "").trim(), last = reply.length ? reply.split("\n").pop().trim() : ""
      if (code === 0 && last !== "ignored" && !root.routeFailedSinceRequest()) { root.activityHold = true; activitySettle.restart(); return }
      root.releaseActivityHold()
    }
  }
  Timer { id: activitySettle; interval: root.activityHoldMs; onTriggered: root.activityHold = false }

  readonly property var view: statusLogState.view; readonly property bool daemonReachable: view.daemonReachable; readonly property bool connected: view.connected
  property int noiseMode: Model.NOISE_UNKNOWN; property string caseIconState: "closed"; property bool caseIconReady: false
  property bool lastAnyInEar: false; property var rememberedPlacement: ({ left: null, right: null }); property bool schemaUnsupported: false
  readonly property string ctlPath: String(setting("ctlPath", "") || "fleetpods"); readonly property bool busy: commandProcess.running
  readonly property string statePath: {
    var dir = Model.stateRoot(Quickshell.env("XDG_STATE_HOME"), Quickshell.env("HOME"))
    return dir ? dir + "/fleetpods/status.json" : ""
  }
  onDaemonReachableChanged: if (daemonReachable) root.reportDesk(desk.isIdle)
  onConnectedChanged: if (connected) { releaseActivityHold(); root.reportDesk(desk.isIdle) }
  property int _pendingNoise: Model.NOISE_UNKNOWN; property var _queued: null

  function setting(name, fallback) { var v = settings ? settings[name] : undefined; return v === undefined || v === null ? fallback : v }
  function refresh() { stateFile.reload() }
  function applyLine(raw) {
    var status = Model.parseStatus(raw); stepStatusLog({ ev: "status", status: status }); schemaUnsupported = !status.ok && status.schemaTooNew
    if (!status.ok) { resetConnectionState(); return }
    rememberedPlacement = status.bluetoothPaired === false ? { left: null, right: null }
      : { left: Model.rememberPodPlacement(status.left, rememberedPlacement.left), right: Model.rememberPodPlacement(status.right, rememberedPlacement.right) }
    if (Model.fleetRouteFailed(statusLogState.routeEnded)) { routeFailedMs = Date.now(); if (activityHold && routeFailedSinceRequest()) releaseActivityHold() }
    tickCaseIcon(); caseIconReady = caseIconReady || Model.casePlacementKnown(view)
    if (status.earReported) lastAnyInEar = status.left.inEar || status.right.inEar
    noiseMode = _pendingNoise === Model.NOISE_UNKNOWN ? status.noiseMode : status.noiseMode === _pendingNoise ? (_clearPending(), status.noiseMode) : _pendingNoise
  }
  function resetConnectionState() {
    caseIconState = "closed"; caseIconReady = false; lastAnyInEar = false; rememberedPlacement = { left: null, right: null }; _queued = null; _clearPending(); releaseActivityHold()
  }
  function stateGone() { resetConnectionState(); schemaUnsupported = false; stepStatusLog({ ev: "gone" }) }
  function _clearPending() { _pendingNoise = Model.NOISE_UNKNOWN; settleTimer.stop() }
  function _send(verb, optimisticNoise) {
    if (!verb) return
    stepStatusLog({ ev: "send", verb: verb })
    if (optimisticNoise !== undefined) { _pendingNoise = optimisticNoise; noiseMode = optimisticNoise; settleTimer.restart() }
    if (commandProcess.running) { _queued = { verb: verb, noise: optimisticNoise }; return }
    commandProcess.command = [ctlPath, verb]; commandProcess.running = true
  }
  function cycleNoiseMode() {
    if (!view.hasAirPods) return
    var modes = Model.availableModes(view.supportsNoiseControl, view.supportsNoiseOff, view.supportsAdaptive)
    if (!modes.length) return
    var mode = modes[(modes.indexOf(noiseMode) + 1) % modes.length]
    _send(Model.noiseModeVerb(mode), mode)
  }
  function tickCaseIcon() {
    if (view.pairingMode && (!view.bluetoothPaired || !view.pairingKeysReady)) { caseIconState = "open"; return }
    caseIconState = Model.caseIconState(view.isHeadset, view.iconLidState, view.left, view.right, caseIconState, lastAnyInEar,
      view.lastAdvertisementMs, Number(view.lastAdvertisementMs || 0) > 1000000000000 ? Date.now() : 0, 20000, view.connected,
      view.earReported, (!view.bluetoothPaired || !view.pairingKeysReady), rememberedPlacement)
  }
  function claimOwnership() { _send("connect") }
  function reconnectPeer() { _send("reconnect-peer") }
  function releaseOwnership() { _send("handoff:release") }

  Timer { id: settleTimer; interval: 4000; repeat: false; onTriggered: { root._clearPending(); root.refresh() } }
  FileView { id: stateFile; path: root.statePath; watchChanges: true; printErrors: false; onFileChanged: reload(); onLoaded: root.applyLine(text()); onLoadFailed: root.stateGone() }
  Process {
    id: commandProcess; running: false; command: []
    stderr: StdioCollector { id: commandErr; waitForEnd: true }
    onExited: function (code) {
      if (code !== 0) { root._clearPending(); root.refresh(); root._queued = null; root.stepStatusLog({ ev: "reply", error: Model.elideError(commandErr.text || "fleetpods rejected the command") }) }
      if (root._queued) { var next = root._queued; root._queued = null; root._send(next.verb, next.noise) }
    }
  }
}
