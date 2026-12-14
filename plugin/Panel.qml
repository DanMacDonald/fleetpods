import QtQuick
import QtQuick.Controls
import QtQuick.Layouts
import Quickshell
import Quickshell.Io
import qs.Commons
import qs.Commons as Commons
import qs.Ui
import "Model.js" as Model
import "Motion.js" as Motion
import "ConnectionToast.js" as Toast

Panel {
  id: root
  moduleName: "io.github.danmacdonald.fleetpods"; ipcTarget: "fleetpods"; manageIpc: false
  property bool underFullscreen: false
  readonly property bool acceptsUnderFullscreen: true

  property string pluginVersion: ""; property var seatOrders: ({}); property bool seatOrdersRead: false
  readonly property string seatOrderPath: {
    var dir = Model.stateRoot(Quickshell.env("XDG_STATE_HOME"), Quickshell.env("HOME"))
    return dir ? dir + "/fleetpods/panel-seats.json" : ""
  }
  FileView { path: Qt.resolvedUrl("../manifest.json"); printErrors: false; onLoaded: { try { root.pluginVersion = String(JSON.parse(text()).version || "") } catch (e) { root.pluginVersion = "" } } }
  FileView {
    id: seatOrderFile; path: root.seatOrderPath
    blockLoading: true; atomicWrites: true; printErrors: false
    onLoaded: { try { root.seatOrders = JSON.parse(text()) || {} } catch (e) { root.seatOrders = {} }; root.seatOrdersRead = true }
    onLoadFailed: root.seatOrdersRead = true
  }
  function saveSeatOrder(seatName, slot, keys) {
    if (!seatOrdersRead || !seatOrderFile.path) return
    Qt.callLater(function() {
      const cur = seatOrders && seatOrders[seatName] && seatOrders[seatName][slot]
      if (cur && JSON.stringify(cur) === JSON.stringify(keys)) return
      const next = JSON.parse(JSON.stringify(seatOrders || {}))
      next[seatName] = Object.assign({}, next[seatName] || {}, { [slot]: keys })
      seatOrders = next; seatOrderFile.setText(JSON.stringify(next))
    })
  }

  property string shownFleetId: ""; property string dismissedFleetId: "-"; property var fleetChoicePeer: null
  property string fleetPendingAction: ""; property var fleetPendingPeer: null
  readonly property bool incomingInvitePending: (fleetPane.incoming || pods.view.fleet.phase === "awaiting_admin") && fleetPane.invitationId !== dismissedFleetId
  readonly property bool fleetSettingsVisible: fleetChoicePeer === null && fleetSettings.mode !== ""
  readonly property bool fleetPassphraseFormOpen: fleetSettingsVisible && fleetSettings.mode !== "settings"
  readonly property bool fleetPairingVisible: fleetChoicePeer === null && !fleetSettingsVisible && fleetPane.phase !== "idle" && fleetPane.phase !== "awaiting_admin" && fleetPane.invitationId !== dismissedFleetId && !fleetPane.hiddenWhilePairing
  readonly property bool fleetVisible: fleetChoicePeer !== null || fleetSettingsVisible || fleetPairingVisible
  property bool panelYielding: false
  property bool panelSawActive: false
  onFleetPassphraseFormOpenChanged: { if (!fleetPassphraseFormOpen) panelYielding = false }
  onPanelYieldingChanged: { if (!panelYielding) panelSawActive = fleetOverlay.Window.active }
  function chooseFleet(address, name, peerEnrolled) {
    if (pods.fleetBusy || pods.view.fleetWaitingForKeyring || pods.view.fleetRevalidating) return
    if (peerEnrolled && pods.view.fleet.enrolled === true) { fleetChoice.error = ""; fleetChoicePeer = { address: address, name: name } }
    else if (peerEnrolled) { dismissedFleetId = "-"; pods.fleetCommand({ action: "join", address: address, name: name }) }
    else if (pods.view.fleet.enrolled !== true) {
      fleetPendingAction = "create"; fleetPendingPeer = { address: address, name: name }
      fleetSettings.upgrading = pods.view.fleetLegacyMembers.indexOf(Model.normalizeAddress(address)) >= 0
      fleetSettings.peerAddress = address; fleetSettings.peerName = name; fleetSettings.incomingJoinPeer = ""
      fleetSettings.openMode("create")
    } else if (pods.view.fleet.admin_unlocked !== true) {
      fleetPendingAction = "invite"; fleetPendingPeer = { address: address, name: name }
      fleetSettings.peerAddress = address; fleetSettings.peerName = name; fleetSettings.incomingJoinPeer = ""
      fleetSettings.openMode("signin")
    } else {
      dismissedFleetId = "-"; pods.fleetCommand({ action: "invite", address: address, name: name })
    }
  }
  function openFleetAdmin() {
    if (pods.fleetBusy || pods.view.fleetWaitingForKeyring || pods.view.fleetRevalidating || pods.view.fleet.enrolled !== true) return
    fleetSettings.incomingJoinPeer = ""; fleetPendingPeer = null
    if (pods.view.fleet.admin_unlocked === true) { fleetPendingAction = ""; fleetSettings.openMode("settings") }
    else { fleetPendingAction = "settings"; fleetSettings.openMode("signin") }
  }
  function closeFleetSettings() {
    var awaitingId = pods.view.fleet.phase === "awaiting_admin" ? String(pods.view.fleet.id || "") : ""
    fleetSettings.mode = ""; fleetSettings.incomingJoinPeer = ""; fleetPendingAction = ""; fleetPendingPeer = null
    if (awaitingId) { dismissedFleetId = awaitingId; pods.fleetCommand({ action: "cancel", id: awaitingId }) }
  }
  function dismissFleetChoice() {
    if (pods.fleetBusy) return
    var id = fleetChoicePeer ? fleetChoicePeer.invitationId : ""
    if (id) dismissedFleetId = id
    fleetChoicePeer = null; if (id) pods.fleetCommand({ action: "cancel", id: id })
  }
  function sendFleetChoice(join) {
    if (!fleetChoicePeer || pods.fleetBusy) return
    if (join && fleetChoicePeer.invitationId) { pods.fleetCommand({ action: "leave_invitation", id: fleetChoicePeer.invitationId }); return }
    if (!join && pods.view.fleet.admin_unlocked !== true) {
      var target = fleetChoicePeer; fleetChoicePeer = null
      fleetPendingAction = "invite"; fleetPendingPeer = { address: target.address, name: target.name }
      fleetSettings.incomingJoinPeer = ""; fleetSettings.openMode("signin")
      return
    }
    pods.fleetCommand({ action: join ? "join" : "invite", address: fleetChoicePeer.address, name: fleetChoicePeer.name, leave: join })
  }
  Connections {
    target: pods
    function onFleetRequestFinished(ok, error) {
      if (!ok && fleetPane.submittingCode) fleetPane.resetCode(error)
      if (root.fleetChoicePeer) {
        if (ok) { root.fleetChoicePeer = null; root.dismissedFleetId = "-" }
        else fleetChoice.error = error
        return
      }
      if (fleetSettings.mode !== "") {
        if (!ok) { fleetSettings.errorText = error; return }
        var action = root.fleetPendingAction, peer = root.fleetPendingPeer
        root.fleetPendingAction = ""; root.fleetPendingPeer = null
        if (fleetSettings.mode === "create") {
          root.dismissedFleetId = "-"; fleetSettings.mode = ""
        } else if (fleetSettings.mode === "signin") {
          fleetSettings.incomingJoinPeer = ""
          if (action === "settings") fleetSettings.openMode("settings")
          else if (action === "invite" && peer) {
            fleetSettings.mode = ""; root.dismissedFleetId = "-"
            pods.fleetCommand({ action: "invite", address: peer.address, name: peer.name })
          } else {
            fleetSettings.mode = ""
          }
        } else if (fleetSettings.mode === "remove") {
          fleetSettings.openResult(
            "Device removed",
            fleetSettings.removeTargetName + " was removed from your fleet.",
            "Fleet keys rotated. Other computers update when nearby."
          )
        } else if (fleetSettings.mode === "passwd") {
          fleetSettings.openResult(
            "Admin password updated",
            "Your fleet admin password was changed.",
            "Fleet keys rotated. Other computers update when nearby."
          )
        } else if (fleetSettings.mode === "settings") {
          fleetSettings.mode = ""
        }
      }
    }
  }
  function syncFleet() {
    var st = pods.view.fleet
    if (fleetChoicePeer) {
      var keepChoice = st.enrolled === true && !st.revalidating && !st.waiting_for_keyring
        && (!fleetChoicePeer.invitationId || (st.phase === "incoming" && st.id === fleetChoicePeer.invitationId))
      if (!keepChoice) fleetChoicePeer = null
    }
    if (!pods.fleetBusy && fleetSettings.mode !== "" && !Model.fleetOverlayAllowed(fleetSettings.mode, st)) {
      fleetSettings.clearFields()
      fleetSettings.incomingJoinPeer = ""
      fleetPendingAction = ""; fleetPendingPeer = null
      fleetSettings.mode = ""
    }
    if (st.phase === "awaiting_admin" && st.id !== dismissedFleetId) {
      if (fleetSettings.mode !== "signin" || fleetSettings.incomingJoinPeer !== st.peer_name) {
        fleetPendingAction = "approve_join"; fleetPendingPeer = null
        fleetSettings.incomingJoinPeer = st.peer_name || "Another computer"
        fleetSettings.openMode("signin")
      }
      return
    } else if (fleetSettings.incomingJoinPeer !== "" && st.phase !== "awaiting_admin") {
      fleetSettings.incomingJoinPeer = ""
      if (fleetSettings.mode === "signin" && fleetPendingAction === "approve_join") fleetSettings.mode = ""
    }
    if ((st.phase === "incoming" || st.phase === "inviting") && st.id !== shownFleetId) {
      shownFleetId = st.id; dismissedFleetId = "-"
      var addr = Model.normalizeAddress(st.peer_address), known = pods.view.devices[addr]
      if (st.phase === "incoming" && st.enrolled === true && !(known && known.discovered !== true)) {
        fleetChoice.error = ""; root.fleetChoicePeer = { address: addr, name: st.peer_name, invitationId: st.id }
      }
    }
  }

  property int cursor: -1
  readonly property color foreground: bar ? bar.foreground : Commons.Color.foreground
  readonly property color urgent: bar ? bar.urgent : Commons.Color.urgent
  readonly property color dim: Qt.darker(foreground, 1.55)
  readonly property string fontFamily: bar ? bar.fontFamily : Style.font.family
  readonly property bool guidanceVisible: pods.statusLogState.guidanceVisible === true && !pods.schemaUnsupported
  readonly property bool pairingRequired: pods.statusLogState.pairingRequired === true

  property int nearbyTick: 0
  readonly property real batteryNow: { var _ = nearbyTick; return Date.now() }
  readonly property bool podsInCase: !Model.budsOut(pods.view.lidState, pods.view.left, pods.view.right, pods.view.lastAdvertisementMs, batteryNow, pods.view.connected, 20000, pods.view.caseBattery)
  readonly property bool showConnecting: (pods.view.connecting || pods.view.holdingOmarchySeat || root.takingOmarchySeat) && !podsInCase && (pods.view.hasAirPods || pods.view.hasBattery || pods.view.holdingOmarchySeat || root.takingOmarchySeat)
  readonly property int connectionSpinMs: { var v = Number(setting("connectionSpinMs", 13000)); return v >= 3000 && v <= 20000 ? v : 13000 }

  readonly property string podsVariant: Model.iconVariant(pods.view.isHeadset, pods.view.isProSeries, pods.view.modelInt)
  readonly property string barCaseState: pods.caseIconState
  readonly property bool telemetryUnavailable: Model.telemetryUnavailable(pods.view.connected, pods.view.lastAdvertisementMs, batteryNow)
  readonly property var seatPresentation: pods.statusLogState.seat
  readonly property string localConnectionLabel: pods.view.daemonReachable ? Model.localConnectionLabel(pods.view) : ""
  readonly property bool takingOmarchySeat: pods.statusLogState.taking === true
  function beginOmarchyClaim(origin) { if (!root.pairingRequired) { console.log("fleetpods ownership requested via " + origin); pods.noteSeatClick(); pods.claimOwnership() } }
  readonly property bool showSeats: pods.statusLogState.showSeats === true

  property string fixedEdge: "center"
  readonly property bool vertical: bar ? bar.vertical === true : false
  readonly property int barSize: bar && bar.barSize > 0 ? bar.barSize : (vertical ? Style.bar.sizeVertical : Style.bar.sizeHorizontal)
  visible: true
  implicitWidth: root.vertical ? root.barSize : button.implicitWidth
  implicitHeight: root.vertical ? button.implicitHeight : root.barSize
  readonly property bool foreignPopoutOpen: !!(bar && bar.activePopout && bar.activePopout.foreign === true)
  function anySibling(prop, excludeSelf) {
    var items = bar && typeof bar.moduleWidgets === "function" ? bar.moduleWidgets(moduleName) : [root]
    for (var i = 0; i < items.length; i++) if (items[i] && (!excludeSelf || items[i] !== root) && items[i][prop] === true) return true
    return !excludeSelf && root[prop] === true
  }
  onForeignPopoutOpenChanged: {
    if (foreignPopoutOpen) { foreignScanResume.stop(); pods.setScanPaused(true) }
    else if (!anySibling("foreignPopoutOpen", false)) foreignScanResume.restart()
  }
  Component.onCompleted: {
    console.log("fleetpods-ring panel-ready fade_ms=200 activity_hold_ms=" + pods.activityHoldMs + " keys=arrows-enter activity=fresh-input audio=domain roster=fleet local-link=explicit caption=local")
    if (foreignPopoutOpen) pods.setScanPaused(true)
    if (opened) pods.setPanelOpen(true)
  }
  Component.onDestruction: {
    if ((foreignPopoutOpen || foreignScanResume.running) && !anySibling("foreignPopoutOpen", true)) pods.setScanPaused(false)
    if (opened && !anySibling("opened", true)) pods.setPanelOpen(false)
  }
  onOpenedChanged: {
    connectionNotification.tick()
    if (opened) pods.setPanelOpen(true)
    else { panelYielding = false; panelSawActive = false; fleetSettings.clearFields(); if (!anySibling("opened", false)) pods.setPanelOpen(false) }
    if (!opened) return
    statusConsole.expanded = false; cursor = -1; fleetPane.hiddenWhilePairing = false; pods.refresh()
    if (!fleetVisible) pods.requestActivity("panel-opened", Date.now())
    Qt.callLater(function () { if (root.opened) panel.focusTarget.forceActiveFocus() })
  }

  Service { id: pods; settings: root.settings; onViewChanged: root.syncFleet() }
  Item {
    id: connectionNotification
    readonly property string publisher: Toast.token()
    readonly property int artworkDuration: Motion.duration(Style, 1000)
    readonly property bool toastEnabled: root.setting("connectionNotifications", true) !== false
    readonly property bool toastAllowed: toastEnabled && !nativeCard.doNotDisturb && !root.underFullscreen && !(root.bar && root.bar.sessionLocked)
    property bool ready: false
    property var presentation: Object.assign(Toast.presentation(Toast.initial(), 0, artworkDuration), { preview: false })
    function tick() {
      var now = Date.now()
      if (!ready || !Toast.acquire(publisher, now)) return
      presentation = Toast.advance(Toast.project(pods.statusLogState.status, pods.daemonReachable, now, root.opened), now, nativeCard.observation(now), artworkDuration, toastAllowed)
      nativeCard.sync(presentation, now)
      Toast.diagnostic = Object.assign(nativeCard.diagnostics(), { phase: presentation.phase, visible: presentation.visible, preview: presentation.preview, publisher: publisher })
    }
    NativeNotification { id: nativeCard; bar: root.bar; notificationsEnabled: connectionNotification.toastEnabled; underFullscreen: root.underFullscreen; onChanged: Qt.callLater(connectionNotification.tick); onActivated: root.open() }
    Timer { interval: connectionNotification.presentation.animating ? 33 : 250; running: true; repeat: true; onTriggered: connectionNotification.tick() }
    Connections { target: pods; function onStatusLogStateChanged() { connectionNotification.tick() } function onDaemonReachableChanged() { connectionNotification.tick() } }
    onToastAllowedChanged: tick()
    Component.onCompleted: { ready = true; tick() }
    Component.onDestruction: Toast.release(publisher)
  }
  Timer { id: panelOpenKeepalive; interval: 180000; repeat: true; running: root.opened; onTriggered: pods.setPanelOpen(true) }
  Timer { id: foreignScanKeepalive; interval: 60000; repeat: true; running: root.foreignPopoutOpen; onTriggered: pods.setScanPaused(true) }
  Timer { id: foreignScanResume; interval: 1500; repeat: false; onTriggered: if (!root.anySibling("foreignPopoutOpen", false)) pods.setScanPaused(false) }
  Timer { interval: 2000; running: true; repeat: true; onTriggered: { pods.refresh(); pods.tickCaseIcon(); root.nearbyTick++ } }

  ShellIpc {
    target: root.ipcTarget
    function open(): void { root.open() }
    function close(): void { root.close() }
    function toggle(): void { root.toggle() }
    function refresh(): string { pods.refresh(); return "ok" }
    function noise(): string { pods.cycleNoiseMode(); return "ok" }
    function status(): string { return Model.noiseModeName(pods.noiseMode) }
    function connecting(): bool { return root.showConnecting }
    function connectionToastPreview(): string { Toast.preview(Date.now()); connectionNotification.tick(); return "Connection preview queued; audio is unchanged" }
    function volumeToastPreview(): string { Toast.previewVolume(Date.now()); connectionNotification.tick(); return "Volume preview queued; volume is unchanged" }
    function inviteToastPreview(): string { Toast.previewInvite(Date.now()); connectionNotification.tick(); return "Invite preview queued" }
    function connectionToastState(): string { return JSON.stringify(Toast.diagnostic) }
    function iconState(): string {
      return JSON.stringify({
        connected: pods.view.hasAirPods, audioHere: pods.view.audioHere, remoteOmarchyAudio: pods.view.remoteOmarchyAudio,
        omarchyOwnsAudio: seats.omarchyOwnsAudio, appleOwnsAudio: seats.appleOwnsAudio, subtitle: pods.statusLogState.subtitle || "",
        fleetRoster: !!root.seatPresentation.fleetView, localConnection: root.localConnectionLabel,
        seatedOmarchy: root.seatPresentation.seats.omarchy.map(function (d) { return d.label }),
        seatedApple: root.seatPresentation.seats.apple.map(function (d) { return d.label }),
        omarchyPrompt: root.seatPresentation.omarchyTransitionLabel, appleSeatUnknown: root.seatPresentation.appleSeatUnknown === true,
        waitingOmarchy: seats.availableOmarchy.map(function (d) { return d.label }),
        caseState: root.barCaseState, reportedLid: pods.view.lidState, nearbyAccessory: seats.nearbyAccessory,
        pairingMode: pods.view.pairingMode, batteriesVisible: seats.showBattery, panelAvailable: true,
        panelOpen: root.opened, seatsVisible: root.showSeats, pluginVersion: root.pluginVersion,
        diagram: { visible: seats.visible, height: seats.height, contentHeight: panelContent.height, scale: column.scale, connectorPhase: seats.connectorPhase, connectorProgress: seats.connectionProgress },
        telemetryUnavailable: root.telemetryUnavailable, ownershipUnknown: root.seatPresentation.ownershipUnknown,
        description: pods.statusLogState.description || "", color: String(root.barForeground), foreground: String(root.barForeground)
      })
    }
  }

  BarIconButton {
    id: button; anchors.fill: parent; bar: root.bar
    iconComponent: Component {
      Item {
        readonly property real drop: root.incomingInvitePending ? 0 : Math.max(0, barPods.inkBox.width - barPods.inkBox.height) / 4
        AirPodsIcon { id: barPods; visible: !root.incomingInvitePending; anchors.centerIn: parent; iconSize: Style.space(13); color: root.barForeground; variant: root.podsVariant; caseState: root.barCaseState; animatePlacement: pods.caseIconReady; opacity: 0 }
        ShaderEffectSource { visible: !root.incomingInvitePending; x: barPods.x; y: barPods.y; width: barPods.width; height: barPods.height; sourceItem: barPods; textureSize: Qt.size(width * 8, height * 8); mipmap: true }
        FleetIcon { id: barFleet; objectName: "barFleetInviteIcon"; visible: root.incomingInvitePending; anchors.centerIn: parent; width: Style.space(13); height: width; ink: root.urgent }
        Rectangle {
          color: "transparent"
          width: root.incomingInvitePending ? barFleet.width * 20 / 24 : barPods.inkBox.width / 1.1
          height: root.incomingInvitePending ? barFleet.height * 22 / 24 : barPods.inkBox.height / 1.1
          x: root.incomingInvitePending ? barFleet.x + (barFleet.width - width) / 2 : barPods.x + barPods.inkBox.x + (barPods.inkBox.width - width) / 2
          y: root.incomingInvitePending ? barFleet.y + (barFleet.height - height) / 2 : barPods.y + barPods.inkBox.y + (barPods.inkBox.height - height) / 2 - parent.drop
        }
      }
    }
    onPressed: function (code) { if (code === Qt.RightButton) pods.cycleNoiseMode(); else root.toggle() }
  }

  Item {
    id: connectionMark; visible: !root.incomingInvitePending; anchors.centerIn: button
    width: Math.min(Style.space(21), Math.max(Style.space(16), root.barSize - Style.space(2))); height: width; z: 1
    readonly property bool connecting: pods.view.connecting === true
    property int ringState: 0; property real sweep: 0.15; property real doneSweep: 0.15; property real doneOpacity: 0; property bool spinVisible: false
    onConnectingChanged: if (connecting) { if (ringState !== 1) ringState = 1 } else if (ringState === 1) ringState = 2
    onRingStateChanged: {
      spinning.stop(); completion.stop()
      if (ringState === 1) { doneOpacity = 0; doneSweep = 0.15; spinVisible = true; spinning.restart() }
      else if (ringState === 2) { fill.from = sweep; doneSweep = sweep; doneOpacity = 1; spinVisible = false; completion.restart() }
      else { spinVisible = false; doneOpacity = 0 }
    }
    ConnectionRing { anchors.fill: parent; ringColor: root.barForeground; spinning: connectionMark.spinVisible; sweep: connectionMark.sweep; doneSweep: connectionMark.doneSweep; doneOpacity: connectionMark.doneOpacity }
    NumberAnimation { id: spinning; target: connectionMark; property: "sweep"; from: 0.15; to: Math.PI * 2; duration: root.connectionSpinMs; loops: Animation.Infinite; alwaysRunToEnd: false }
    SequentialAnimation {
      id: completion
      NumberAnimation { id: fill; target: connectionMark; property: "doneSweep"; to: Math.PI * 2; duration: 200 }
      PauseAnimation { duration: 500 }
      NumberAnimation { target: connectionMark; property: "doneOpacity"; to: 0; duration: 200 }
      onFinished: if (connectionMark.ringState === 2) connectionMark.ringState = 0
    }
  }

  KeyboardPanel {
    id: panel; anchorItem: button; owner: root; bar: root.bar; open: root.opened
    yielding: root.panelYielding && root.fleetPassphraseFormOpen
    focusTarget: root.fleetVisible ? (root.fleetChoicePeer ? fleetOverlay : root.fleetSettingsVisible ? fleetSettings.focusTarget : fleetPane.focusTarget) : keyCatcher
    contentWidth: panel.fittedContentWidth(Style.space(440))
    contentHeight: panel.fittedContentHeight(Math.max(column.implicitHeight + statusConsole.height + (statusConsole.visible ? Style.space(12) : 0), root.fleetVisible ? (root.fleetSettingsVisible ? fleetSettings.implicitHeight : fleetPane.implicitHeight) + Style.space(64) : 0))

    Item {
      id: keyCatcher; anchors.fill: parent; focus: true; Keys.priority: Keys.BeforeItem
      Keys.onPressed: function(e) {
        if (root.fleetVisible) return
        var dir = { [Qt.Key_Left]: [-1, 0], [Qt.Key_Right]: [1, 0], [Qt.Key_Up]: [0, -1], [Qt.Key_Down]: [0, 1] }[e.key]
        if (dir) { if (root.showSeats && !root.pairingRequired) root.cursor = root.cursor < 0 ? 0 : dir[1] ? Math.max(0, Math.min(1, root.cursor + dir[1])) : (dir[0] < 0 ? 0 : 1) }
        else if (e.key === Qt.Key_Return || e.key === Qt.Key_Enter) { if (root.cursor >= 0 && root.showSeats && !root.pairingRequired) { if (root.cursor === 0) seats.activateApple(); else root.beginOmarchyClaim("keyboard Enter") } }
        else if (e.key === Qt.Key_Escape) root.close()
        else if (e.key === Qt.Key_Tab || e.key === Qt.Key_Backtab) root.switchPanel((e.modifiers & Qt.ShiftModifier) || e.key === Qt.Key_Backtab ? -1 : 1)
        else return
        e.accepted = true
      }

      Item {
        id: panelContent; clip: true
        anchors { top: parent.top; left: parent.left; right: parent.right; bottom: statusConsole.top; bottomMargin: statusConsole.visible ? Style.space(12) : 0 }
        Column {
          id: column; width: panelContent.width; scale: implicitHeight > 0 ? Math.min(1, panelContent.height / implicitHeight) : 1; transformOrigin: Item.Top; spacing: Style.space(12)
          Item {
            width: parent.width; implicitHeight: Math.max(headerIcon.implicitHeight, headerLabels.implicitHeight)
            AirPodsIcon { id: headerIcon; anchors { left: parent.left; verticalCenter: parent.verticalCenter } iconSize: Style.font.display; color: root.foreground; variant: root.podsVariant; caseState: root.barCaseState; animatePlacement: root.opened && pods.caseIconReady }
            Column {
              id: headerLabels; anchors { left: headerIcon.right; leftMargin: Style.space(14); right: parent.right; verticalCenter: parent.verticalCenter } spacing: Style.space(2)
              RowLayout {
                width: parent.width; spacing: Style.space(8)
                Text { textFormat: Text.PlainText; Layout.fillWidth: true; text: pods.view.modelName || pods.view.deviceName || "FleetPods"; color: root.foreground; font { family: root.fontFamily; pixelSize: Style.font.title; bold: true } elide: Text.ElideRight }
                Text { textFormat: Text.PlainText; visible: root.pluginVersion !== ""; text: "beta v" + root.pluginVersion; color: root.dim; font { family: root.fontFamily; pixelSize: Style.font.caption } }
                Rectangle {
                  id: fleetAdminButton; objectName: "fleetAdminButton"
                  visible: pods.view.fleet.enrolled === true && !pods.view.fleetWaitingForKeyring && !pods.view.fleetRevalidating
                  Layout.preferredWidth: 26; Layout.preferredHeight: 26; radius: 4
                  color: fleetAdminMouse.containsMouse || fleetAdminButton.activeFocus ? Qt.alpha(root.foreground, 0.1) : "transparent"
                  Accessible.role: Accessible.Button
                  Accessible.name: pods.view.fleet.admin_unlocked === true ? "Fleet settings" : "Sign in to manage fleet"
                  Keys.onReturnPressed: root.openFleetAdmin()
                  Keys.onEnterPressed: root.openFleetAdmin()
                  FleetAdminIcon {
                    anchors.centerIn: parent; width: 18; height: 18
                    adminUnlocked: pods.view.fleet.admin_unlocked === true
                    ink: pods.view.fleet.admin_unlocked === true ? Commons.Color.accent : (fleetAdminMouse.containsMouse ? root.foreground : root.dim)
                  }
                  MouseArea {
                    id: fleetAdminMouse; anchors.fill: parent; hoverEnabled: true; cursorShape: Qt.PointingHandCursor
                    onClicked: root.openFleetAdmin()
                  }
                }
              }
              Text { textFormat: Text.PlainText; visible: text !== ""; width: parent.width; text: (pods.statusLogState.subtitle || "").toUpperCase(); color: Qt.darker(root.foreground, 1.4); font { family: root.fontFamily; pixelSize: Style.font.caption; bold: true; letterSpacing: 1.2 } elide: Text.ElideRight }
            }
          }
          PanelSeparator { foreground: root.foreground }
          Text { visible: pods.fleetRequestError !== ""; width: parent.width; text: pods.fleetRequestError; textFormat: Text.PlainText; color: root.urgent; font { family: root.fontFamily; pixelSize: Style.font.body } wrapMode: Text.WordWrap }
          Text { readonly property string warning: Model.bluetoothConfigWarning(pods.view); visible: warning !== ""; width: parent.width; text: warning; textFormat: Text.PlainText; color: root.urgent; font { family: root.fontFamily; pixelSize: Style.font.body } wrapMode: Text.WordWrap }
          Text { visible: pods.view.fleetWaitingForKeyring; width: parent.width; text: "Waiting for keyring…\nFleet membership will load automatically once it is available."; textFormat: Text.PlainText; color: root.dim; font { family: root.fontFamily; pixelSize: Style.font.body } wrapMode: Text.WordWrap }
          Text { objectName: "fleetRevalidatingNotice"; visible: pods.view.fleetRevalidating && !pods.view.fleetWaitingForKeyring; width: parent.width; text: "Fleet paused. Bring all fleet laptops nearby to reconnect."; textFormat: Text.PlainText; color: root.dim; font { family: root.fontFamily; pixelSize: Style.font.caption } wrapMode: Text.WordWrap }
          Rectangle {
            objectName: "fleetLegacyUpgradeNotice"
            visible: pods.view.fleetLegacyUpgrade && !pods.view.fleetWaitingForKeyring && !pods.view.fleetRevalidating
            width: parent.width; implicitHeight: upgradeNoticeText.implicitHeight + Style.space(12); radius: 4
            color: Qt.alpha(Commons.Color.accent, 0.1)
            border { color: Qt.alpha(Commons.Color.accent, 0.35); width: 1 }
            Text {
              id: upgradeNoticeText
              anchors { fill: parent; margins: Style.space(6) }
              text: {
                var nearbyLegacy = root.seatPresentation.availableOmarchy.some(function(d) {
                  return pods.view.fleetLegacyMembers.indexOf(Model.normalizeAddress(d.address)) >= 0
                })
                return nearbyLegacy
                  ? "Fleet upgrade ready — click Upgrade fleet below to set an admin password."
                  : "Fleet upgrade needed — bring a fleet computer nearby to set an admin password."
              }
              textFormat: Text.PlainText; color: root.foreground; font { family: root.fontFamily; pixelSize: Style.font.caption }
              wrapMode: Text.WordWrap; horizontalAlignment: Text.AlignHCenter
            }
          }
          SeatsView {
            id: seats; pairingRequired: root.pairingRequired; visible: root.showSeats; width: parent.width; height: implicitHeight
            captionGap: Style.space(12); presentation: root.seatPresentation; fleetWaitingForKeyring: pods.view.fleetWaitingForKeyring; fleetRevalidating: pods.view.fleetRevalidating; fleetEnrolled: pods.view.fleet.enrolled === true; fleetLegacyMembers: pods.view.fleetLegacyMembers
            audioPlaying: root.opened && root.seatPresentation.audioPlaying
            localAddress: pods.view && pods.view.localAddress ? String(pods.view.localAddress) : ""
            savedOrders: root.seatOrders; onOrderDrawn: function (s, slot, keys) { root.saveSeatOrder(s, slot, keys) }
            accent: Commons.Color.accent; foreground: root.foreground; dim: root.dim; screenFill: Commons.Color.popups.background; fontFamily: root.fontFamily
            podsVariant: root.podsVariant; headsetWorn: pods.view.headset.worn
            nearbyAccessory: pods.view.daemonReachable ? Model.nearbyAccessory(pods.view.accessories, root.batteryNow) : null
            primaryAccessoryAddress: Model.selectedAccessoryAddress(pods.view.accessories)
            connectionSpinVisible: connectionMark.spinVisible; connectionComplete: Model.localSeatConnected(pods.view); connectionSpinMs: root.connectionSpinMs
            caseState: root.barCaseState; animatePlacement: root.opened && pods.caseIconReady; pairingMode: pods.view.pairingMode && (!pods.view.bluetoothPaired || !pods.view.pairingKeysReady)
            function shownBattery(level) {
              return (!pods.view.bluetoothPaired || !pods.view.pairingKeysReady) ? Model.LEVEL_UNKNOWN
                : Model.displayedBatteryLevel(level, pods.view.daemonReachable, pods.view.connected, pods.view.lastAdvertisementMs, root.batteryNow)
            }
            leftBatteryLevel: shownBattery(pods.view.left.level); rightBatteryLevel: shownBattery(pods.view.right.level)
            caseBatteryLevel: shownBattery(pods.view.caseBattery.level); headsetBatteryLevel: shownBattery(pods.view.headset.level)
            headsetCharging: pods.view.headset.charging; lowBatteryColor: root.urgent
            reconnectBusy: pods.view.controlConnection && pods.view.controlConnection.peer_reconnect === true
            reconnectEnabled: !pods.busy && !connectionMark.spinVisible && pods.view.bluetoothBonded !== false
            onEnrollClicked: function(a, n, e) { root.chooseFleet(a, n, e) }
            onReconnectClicked: pods.reconnectPeer()
            onAppleClicked: pods.releaseOwnership()
            onOmarchyClicked: root.beginOmarchyClaim("seat click")
          }
        }
      }

      StatusConsole {
        id: statusConsole; rows: pods.statusLogState.rows
        guidanceText: Model.pairingWarning(pods.view) || (root.guidanceVisible
          ? Model.emptyGuidance(pods.view.daemonReachable, pods.view.bluetoothPaired && pods.view.pairingKeysReady,
              pods.view.modelInt, Model.podsNearby(pods.view.lastAdvertisementMs, Model.LID_UNKNOWN, root.batteryNow),
              pods.view.pairingMode, pods.view.pairingCandidates, pods.view.lidState === Model.LID_OPEN && pods.view.caseConfirmedDocked) : "")
        anchors { left: parent.left; right: parent.right; leftMargin: -panel.padding; rightMargin: -panel.padding; bottom: parent.bottom }
        height: visible ? implicitHeight : 0; playbackSummary: root.seatPresentation.audioPeer.label + (root.seatPresentation.audioPlaying ? " · Playing" : "")
        foreground: root.foreground; urgent: root.urgent; fontFamily: root.fontFamily
        deviceNames: Model.logDeviceNames(pods.view.devices, pods.view.localName); nameColor: Commons.Color.accent
      }

      FocusScope {
        id: fleetOverlay; anchors.fill: parent; visible: root.fleetVisible; z: 10
        onVisibleChanged: if (root.opened) Qt.callLater(function() { panel.focusTarget.forceActiveFocus() })
        Connections {
          target: fleetOverlay.Window.window
          function onActiveChanged() {
            if (fleetOverlay.Window.active) root.panelSawActive = true
            else if (root.panelSawActive && root.opened && panel.focusPrimed && root.fleetPassphraseFormOpen) root.panelYielding = true
          }
        }
        Keys.onEscapePressed: if (root.fleetChoicePeer) root.dismissFleetChoice(); else if (root.fleetSettingsVisible) fleetSettings.handleClose(); else fleetPane.closeDialog()
        Rectangle { anchors { fill: parent; margins: -panel.padding } color: "#88000000"; MouseArea { anchors.fill: parent; acceptedButtons: Qt.AllButtons; onWheel: function(e) { e.accepted = true } } }
        Rectangle {
          id: fleetCard; anchors.centerIn: parent; width: parent.width - Style.space(24); readonly property int padding: Style.space(18)
          readonly property real activeCardHeight: root.fleetChoicePeer ? fleetChoice.implicitHeight : root.fleetSettingsVisible ? fleetSettings.implicitHeight : fleetPane.implicitHeight
          height: Math.min(parent.height - Style.space(24), activeCardHeight + 2 * padding)
          color: Commons.Color.popups.background; border { color: Commons.Color.accent; width: 1 }
          MouseArea {
            anchors.fill: parent; z: 100; enabled: root.panelYielding; acceptedButtons: Qt.AllButtons
            onPressed: function(e) { e.accepted = false; root.panelYielding = false }
          }
          Flickable {
            anchors { fill: parent; margins: fleetCard.padding } contentWidth: width
            contentHeight: fleetCard.activeCardHeight; clip: true; boundsBehavior: Flickable.StopAtBounds; interactive: contentHeight > height
            FleetChoice {
              id: fleetChoice; visible: root.fleetChoicePeer !== null; width: parent.width; peerName: root.fleetChoicePeer ? root.fleetChoicePeer.name : ""
              incoming: !!(root.fleetChoicePeer && root.fleetChoicePeer.invitationId); foreground: root.foreground; background: Commons.Color.popups.background; urgent: root.urgent; fontFamily: root.fontFamily; busy: pods.fleetBusy
              onLeaveAndJoin: root.sendFleetChoice(true); onInviteInstead: root.sendFleetChoice(false); onDismiss: root.dismissFleetChoice()
            }
            FleetSettings {
              id: fleetSettings; visible: root.fleetSettingsVisible; width: parent.width
              members: Model.fleetMembersList(pods.view.devices, pods.view.localAddress, pods.view.localName)
              foreground: root.foreground; background: Commons.Color.popups.background; accent: Commons.Color.accent; urgent: root.urgent; fontFamily: root.fontFamily; busy: pods.fleetBusy
              onCreateRequested: function(passphrase, staySignedIn) {
                if (!root.fleetPendingPeer) return
                pods.fleetCommand({ action: "create", address: root.fleetPendingPeer.address, name: root.fleetPendingPeer.name, passphrase: passphrase, stay_signed_in: staySignedIn })
              }
              onUnlockRequested: function(passphrase, staySignedIn) {
                pods.fleetCommand({ action: "admin_unlock", passphrase: passphrase, stay_signed_in: staySignedIn })
              }
              onLockRequested: pods.fleetCommand({ action: "admin_lock" })
              onRemoveRequested: function(address) {
                pods.fleetCommand({ action: "remove", address: address })
              }
              onChangePassphraseRequested: function(passphrase, newPassphrase) {
                pods.fleetCommand({ action: "change_passphrase", passphrase: passphrase, new_passphrase: newPassphrase })
              }
              onClosed: root.closeFleetSettings()
            }
            FleetPairing {
              id: fleetPane; visible: root.fleetPairingVisible && panel.visible; width: parent.width; pairing: pods.view.fleet
              hasOtherMembers: phase === "success" && Object.values(pods.view.devices).filter(d => d.kind === "omarchy" && !d.discovered).length > 2
              foreground: root.foreground; background: Commons.Color.popups.background; accent: Commons.Color.accent; urgent: root.urgent; fontFamily: root.fontFamily; codeFontFamily: root.fontFamily; busy: pods.fleetBusy
              onSubmit: function(code) { pods.fleetCommand({ action: "submit", id: pods.view.fleet.id, code: code }) }
              onCancel: pods.fleetCommand({ action: "cancel", id: pods.view.fleet.id })
              onDismiss: {
                var id = String(pods.view.fleet.id || "")
                root.dismissedFleetId = id
                if (id) pods.fleetCommand({ action: "dismiss", id: id })
              }
            }
          }
        }
      }
    }
  }
}
