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

  property string pluginVersion: ""; property var seatOrders: ({}); property bool seatOrdersRead: false
  FileView { path: Qt.resolvedUrl("../manifest.json"); printErrors: false; onLoaded: { try { root.pluginVersion = String(JSON.parse(text()).version || "") } catch (e) { root.pluginVersion = "" } } }
  FileView {
    id: seatOrderFile; path: (Quickshell.env("XDG_STATE_HOME") || Quickshell.env("HOME") + "/.local/state") + "/fleetpods/panel-seats.json"
    blockLoading: true; printErrors: false
    onLoaded: { try { root.seatOrders = JSON.parse(text()) || {} } catch (e) { root.seatOrders = {} }; root.seatOrdersRead = true }
    onLoadFailed: root.seatOrdersRead = true
  }
  function saveSeatOrder(seatName, slot, keys) {
    if (!seatOrdersRead) return
    Qt.callLater(function() {
      const cur = seatOrders && seatOrders[seatName] && seatOrders[seatName][slot]
      if (cur && JSON.stringify(cur) === JSON.stringify(keys)) return
      const next = JSON.parse(JSON.stringify(seatOrders || {}))
      next[seatName] = Object.assign({}, next[seatName] || {}, { [slot]: keys })
      seatOrders = next; seatOrderFile.setText(JSON.stringify(next))
    })
  }

  property string shownFleetId: ""; property string dismissedFleetId: "-"; property bool fleetAutoOpened: false; property var fleetChoicePeer: null
  readonly property bool incomingInvitePending: pods.view.fleet.phase === "incoming" && String(pods.view.fleet.id || "") !== dismissedFleetId
  readonly property bool fleetVisible: fleetChoicePeer !== null || (pods.view.fleet.phase !== "idle" && !!pods.view.fleet.phase && String(pods.view.fleet.id || "") !== dismissedFleetId)
  function chooseFleet(address, name, peerEnrolled) {
    if (pods.fleetBusy || pods.view.fleetWaitingForKeyring) return
    if (peerEnrolled && pods.view.fleet.enrolled === true) { fleetChoice.stage = "leave"; fleetChoice.error = ""; fleetChoicePeer = { address: address, name: name } }
    else { dismissedFleetId = "-"; pods.fleetCommand({ action: peerEnrolled ? "join" : "invite", address: address, name: name }) }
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
    pods.fleetCommand({ action: join ? "join" : "invite", address: fleetChoicePeer.address, name: fleetChoicePeer.name, leave: join })
  }
  Connections {
    target: pods
    function onFleetRequestFinished(ok, error) { if (!root.fleetChoicePeer) return; if (ok) { root.fleetChoicePeer = null; root.dismissedFleetId = "-" } else fleetChoice.error = error }
  }
  function syncFleet() {
    var st = pods.view.fleet
    if ((st.phase === "incoming" || st.phase === "inviting") && st.id !== shownFleetId) {
      shownFleetId = st.id; dismissedFleetId = "-"
      var addr = Model.normalizeAddress(st.peer_address), known = pods.view.devices[addr]
      if (st.phase === "incoming" && st.enrolled === true && !(known && known.discovered !== true)) {
        fleetChoice.stage = "leave"; fleetChoice.error = ""; root.fleetChoicePeer = { address: addr, name: st.peer_name, invitationId: st.id }
      }
      if (st.phase === "inviting") { fleetAutoOpened = !opened; root.open() }
      else fleetAutoOpened = false
      if (opened) Qt.callLater(function() { if (!root.fleetChoicePeer) fleetPane.codeInput.forceActiveFocus() })
    }
    if (st.phase === "cancelled" || st.phase === "expired") { dismissedFleetId = String(st.id || ""); if (fleetAutoOpened) root.close(); fleetAutoOpened = false }
  }

  property int cursorIndex: 0; property bool cursorActive: false
  readonly property color foreground: bar ? bar.foreground : Commons.Color.foreground
  readonly property color urgent: bar ? bar.urgent : Commons.Color.urgent
  readonly property color dim: Qt.darker(foreground, 1.55)
  readonly property color barIconColor: root.barForeground
  readonly property string fontFamily: bar ? bar.fontFamily : Style.font.family
  readonly property bool guidanceVisible: pods.statusLogState.guidanceVisible === true && !pods.schemaUnsupported
  readonly property bool pairingRequired: pods.statusLogState.pairingRequired === true

  property int nearbyTick: 0
  readonly property real batteryNow: { var _ = nearbyTick; return Date.now() }
  readonly property bool podsInCase: !Model.budsOut(pods.view.lidState, pods.view.leftPod, pods.view.rightPod, pods.view.lastAdvertisementMs, batteryNow, pods.view.connected, 20000, pods.view.caseBattery)
  readonly property bool showConnecting: (pods.view.connecting || pods.view.holdingOmarchySeat || root.takingOmarchySeat) && !podsInCase && (pods.view.hasAirPods || pods.view.hasBattery || pods.view.holdingOmarchySeat || root.takingOmarchySeat)
  readonly property int connectionSpinMs: { var v = Number(setting("connectionSpinMs", 13000)); return v >= 3000 && v <= 20000 ? v : 13000 }
  property int connectionRingState: 0; property real connectionSweep: 0.15; property real connectionDoneSweep: 0.15; property real connectionDoneOpacity: 0; property bool connectionSpinVisible: false
  function syncConnectionRing() { if (pods.view.connecting) { if (connectionRingState !== 1) connectionRingState = 1 } else if (connectionRingState === 1) connectionRingState = 2 }

  readonly property string podsVariant: Model.iconVariant(pods.view.isHeadset, pods.view.isProSeries, pods.view.modelInt)
  readonly property string barCaseState: pods.caseIconState
  readonly property bool telemetryUnavailable: Model.telemetryUnavailable(pods.view.connected, pods.view.lastAdvertisementMs, batteryNow)
  readonly property var seatPresentation: pods.statusLogState.seat
  readonly property string localConnectionLabel: pods.view.daemonReachable ? Model.localConnectionLabel(pods.view) : ""
  readonly property bool takingOmarchySeat: pods.statusLogState.taking === true
  function beginOmarchyClaim(origin) { if (!root.pairingRequired) { console.log("fleetpods ownership requested via " + origin); pods.noteSeatClick(); pods.claimOwnership() } }
  property string selectedSeat: pods.statusLogState.linuxHeld || pods.view.remoteOmarchyAudio ? "omarchy" : "apple"
  readonly property bool showSeats: pods.statusLogState.showSeats === true
  readonly property var cursorRows: root.showSeats && !root.pairingRequired ? ["apple", "omarchy"] : []
  readonly property string cursorRow: cursorRows.length === 0 ? "" : cursorRows[Math.max(0, Math.min(cursorIndex, cursorRows.length - 1))]
  function moveCursor(dy) { cursorActive = true; if (cursorRows.length) cursorIndex = Math.max(0, Math.min(cursorRows.length - 1, cursorIndex + dy)) }
  function nudgeCursor(dx) { if (dx && cursorRows.length) { cursorActive = true; cursorIndex = dx < 0 ? 0 : 1; selectedSeat = cursorRow } }
  function activateCursor() { if (cursorRow === "apple") seats.activateApple(); else if (cursorRow === "omarchy") beginOmarchyClaim("keyboard Enter") }

  visible: true; implicitWidth: button.implicitWidth; implicitHeight: button.implicitHeight
  Component.onCompleted: console.log("fleetpods-ring panel-ready fade_ms=200 activity_hold_ms=" + pods.activityHoldMs + " keys=arrows-enter activity=fresh-input audio=domain roster=fleet local-link=explicit caption=local")
  onOpenedChanged: {
    connectionNotification.tick()
    if (!opened) return
    statusConsole.expanded = false; cursorActive = false; cursorIndex = 0; pods.refresh()
    if (!fleetVisible) pods.requestActivity("panel-opened", Date.now())
    Qt.callLater(function () {
      if (fleetVisible && pods.view.fleet.phase === "incoming") fleetPane.codeInput.forceActiveFocus()
      else if (fleetVisible) fleetOverlay.forceActiveFocus()
      else keyCatcher.forceActiveFocus()
    })
  }

  Service { id: pods; settings: root.settings; onViewChanged: root.syncFleet() }
  readonly property bool podsConnecting: pods.view.connecting === true
  readonly property var notificationHost: typeof shell !== "undefined" ? shell : null
  onPodsConnectingChanged: syncConnectionRing()
  Item {
    id: connectionNotification
    readonly property string publisher: Toast.token()
    readonly property int artworkDuration: Motion.duration(Style, 1000)
    readonly property bool toastEnabled: !root.settings || root.settings.connectionNotifications !== false
    property bool ready: false
    property var presentation: Object.assign(Toast.presentation(Toast.initial(), 0, artworkDuration), { preview: false })
    function tick() {
      if (!ready || !Toast.acquire(publisher)) return
      var now = Date.now()
      presentation = Toast.advance(Toast.project(pods.statusLogState.status, pods.daemonReachable, now, root.opened), now, nativeCard.observation(now), artworkDuration, toastEnabled)
      nativeCard.sync(presentation, now)
      Toast.diagnostic = Object.assign(nativeCard.diagnostics(), { phase: presentation.phase, visible: presentation.visible, preview: presentation.preview, publisher: publisher })
    }
    NativeNotification { id: nativeCard; shell: root.notificationHost || (root.bar ? root.bar.shell : null); onChanged: Qt.callLater(connectionNotification.tick) }
    Timer { interval: connectionNotification.presentation.animating ? 33 : 250; running: true; repeat: true; onTriggered: connectionNotification.tick() }
    Connections { target: pods; function onStatusLogStateChanged() { connectionNotification.tick() } function onDaemonReachableChanged() { connectionNotification.tick() } }
    onToastEnabledChanged: tick()
    Component.onCompleted: { ready = true; tick() }
    Component.onDestruction: Toast.release(publisher)
  }
  Timer { interval: 2000; running: true; repeat: true; onTriggered: { pods.refresh(); pods.tickCaseIcon(); root.nearbyTick++ } }

  IpcHandler {
    target: root.ipcTarget
    function open(): void { root.open() }
    function close(): void { root.close() }
    function toggle(): void { root.toggle() }
    function refresh(): string { pods.refresh(); return "ok" }
    function noise(): string { pods.cycleNoiseMode(); return "ok" }
    function status(): string { return Model.noiseModeName(pods.noiseMode) }
    function connecting(): bool { return root.showConnecting }
    function connectionToastPreview(): string { Toast.preview(Date.now()); return "Connection preview queued; audio is unchanged" }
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
        description: pods.statusLogState.description || "", color: String(root.barIconColor), foreground: String(root.barForeground)
      })
    }
  }

  BarIconButton {
    id: button; anchors.fill: parent; bar: root.bar
    iconComponent: Component {
      Item {
        readonly property real drop: root.incomingInvitePending ? 0 : Math.max(0, barPods.inkBox.width - barPods.inkBox.height) / 4
        AirPodsIcon { id: barPods; visible: !root.incomingInvitePending; anchors.centerIn: parent; iconSize: Style.space(13); color: root.barIconColor; variant: root.podsVariant; caseState: root.barCaseState; animatePlacement: pods.caseIconReady; opacity: 0 }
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
    id: connectionMark; visible: !root.incomingInvitePending; anchors.centerIn: button; width: Style.space(21); height: width; z: 1
    function applyState() {
      spinning.stop(); completion.stop()
      if (root.connectionRingState === 1) { root.connectionDoneOpacity = 0; root.connectionDoneSweep = 0.15; root.connectionSpinVisible = true; spinning.restart() }
      else if (root.connectionRingState === 2) { fill.from = root.connectionSweep; root.connectionDoneSweep = root.connectionSweep; root.connectionDoneOpacity = 1; root.connectionSpinVisible = false; completion.restart() }
      else { root.connectionSpinVisible = false; root.connectionDoneOpacity = 0 }
    }
    Component.onCompleted: applyState()
    Connections { target: root; function onConnectionRingStateChanged() { connectionMark.applyState() } }
    ConnectionRing { anchors.fill: parent; ringColor: root.barForeground; spinning: root.connectionSpinVisible; sweep: root.connectionSweep; doneSweep: root.connectionDoneSweep; doneOpacity: root.connectionDoneOpacity }
    NumberAnimation { id: spinning; target: root; property: "connectionSweep"; from: 0.15; to: Math.PI * 2; duration: root.connectionSpinMs; loops: Animation.Infinite; alwaysRunToEnd: false }
    SequentialAnimation {
      id: completion
      NumberAnimation { id: fill; target: root; property: "connectionDoneSweep"; to: Math.PI * 2; duration: 200 }
      PauseAnimation { duration: 500 }
      NumberAnimation { target: root; property: "connectionDoneOpacity"; to: 0; duration: 200 }
      onFinished: if (root.connectionRingState === 2) root.connectionRingState = 0
    }
  }

  KeyboardPanel {
    id: panel; anchorItem: button; owner: root; bar: root.bar; open: root.opened
    focusTarget: root.fleetVisible ? (fleetPane.incoming ? fleetPane.codeInput : fleetOverlay) : keyCatcher
    contentWidth: panel.fittedContentWidth(Style.space(440))
    contentHeight: panel.fittedContentHeight(Math.max(column.implicitHeight + statusConsole.height + (statusConsole.visible ? Style.space(12) : 0), root.fleetVisible ? fleetPane.implicitHeight + Style.space(64) : 0))

    Item {
      id: keyCatcher; anchors.fill: parent; focus: true; Keys.priority: Keys.BeforeItem
      Keys.onPressed: function(e) {
        if (root.fleetVisible) return
        var dir = { [Qt.Key_Left]: [-1, 0], [Qt.Key_Right]: [1, 0], [Qt.Key_Up]: [0, -1], [Qt.Key_Down]: [0, 1] }[e.key]
        if (dir) { if (!root.cursorActive) root.cursorActive = true; else if (dir[1]) root.moveCursor(dir[1]); else root.nudgeCursor(dir[0]) }
        else if (e.key === Qt.Key_Return || e.key === Qt.Key_Enter) { if (root.cursorActive) root.activateCursor() }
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
                width: parent.width; spacing: Style.space(12)
                Text { textFormat: Text.PlainText; Layout.fillWidth: true; text: pods.view.modelName || pods.view.deviceName || "FleetPods"; color: root.foreground; font { family: root.fontFamily; pixelSize: Style.font.title; bold: true } elide: Text.ElideRight }
                Text { textFormat: Text.PlainText; visible: root.pluginVersion !== ""; text: "beta v" + root.pluginVersion; color: root.dim; font { family: root.fontFamily; pixelSize: Style.font.caption } }
              }
              Text { textFormat: Text.PlainText; visible: text !== ""; width: parent.width; text: (pods.statusLogState.subtitle || "").toUpperCase(); color: Qt.darker(root.foreground, 1.4); font { family: root.fontFamily; pixelSize: Style.font.caption; bold: true; letterSpacing: 1.2 } elide: Text.ElideRight }
            }
          }
          PanelSeparator { foreground: root.foreground }
          Text { visible: pods.fleetRequestError !== ""; width: parent.width; text: pods.fleetRequestError; textFormat: Text.PlainText; color: root.urgent; font { family: root.fontFamily; pixelSize: Style.font.body } wrapMode: Text.WordWrap }
          Text { visible: pods.view.fleetWaitingForKeyring; width: parent.width; text: "Waiting for keyring…\nFleet membership will load automatically once it is available."; textFormat: Text.PlainText; color: root.dim; font { family: root.fontFamily; pixelSize: Style.font.body } wrapMode: Text.WordWrap }
          SeatsView {
            id: seats; enabled: !root.pairingRequired; visible: root.showSeats; width: parent.width; height: implicitHeight
            captionGap: Style.space(12); presentation: root.seatPresentation; fleetWaitingForKeyring: pods.view.fleetWaitingForKeyring
            audioPlaying: root.opened && root.seatPresentation.audioPlaying
            localAddress: pods.view && pods.view.localAddress ? String(pods.view.localAddress) : ""
            savedOrders: root.seatOrders; onOrderDrawn: function (s, slot, keys) { root.saveSeatOrder(s, slot, keys) }
            accent: Commons.Color.accent; foreground: root.foreground; dim: root.dim; screenFill: Commons.Color.popups.background; fontFamily: root.fontFamily
            podsVariant: root.podsVariant; headsetWorn: pods.view.headset.worn
            nearbyAccessory: pods.view.daemonReachable ? Model.nearbyAccessory(pods.view.accessories, root.batteryNow) : null
            primaryAccessoryAddress: { var sel = pods.view.accessories.filter(function (e) { return e.selected }); return sel.length ? sel[0].address : "" }
            connectionSpinVisible: root.connectionSpinVisible; connectionComplete: Model.localSeatConnected(pods.view)
            caseState: root.barCaseState; animatePlacement: root.opened && pods.caseIconReady; pairingMode: pods.view.pairingMode && (!pods.view.bluetoothPaired || !pods.view.pairingKeysReady)
            function shownBattery(level) {
              return (!pods.view.bluetoothPaired || !pods.view.pairingKeysReady) ? Model.LEVEL_UNKNOWN
                : Model.displayedBatteryLevel(level, pods.view.daemonReachable, pods.view.connected, pods.view.lastAdvertisementMs, root.batteryNow)
            }
            leftBatteryLevel: shownBattery(pods.view.leftPod.level); rightBatteryLevel: shownBattery(pods.view.rightPod.level)
            caseBatteryLevel: shownBattery(pods.view.caseBattery.level); headsetBatteryLevel: shownBattery(pods.view.headsetBattery.level)
            headsetCharging: pods.view.headsetBattery.charging; lowBatteryColor: root.urgent
            reconnectBusy: pods.view.controlConnection && pods.view.controlConnection.peer_reconnect === true
            reconnectEnabled: !pods.busy && !root.connectionSpinVisible && pods.view.bluetoothBonded !== false
            onEnrollClicked: function(a, n, e) { root.chooseFleet(a, n, e) }
            onReconnectClicked: pods.reconnectPeer()
            onAppleClicked: { root.selectedSeat = "apple"; pods.releaseOwnership() }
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
        onVisibleChanged: { if (visible) { if (!root.fleetChoicePeer && fleetPane.incoming) fleetPane.codeInput.forceActiveFocus(); else forceActiveFocus() } else if (root.opened) keyCatcher.forceActiveFocus() }
        Keys.onEscapePressed: if (root.fleetChoicePeer) root.dismissFleetChoice(); else fleetPane.closeDialog()
        Rectangle { anchors { fill: parent; margins: -panel.padding } color: "#88000000"; MouseArea { anchors.fill: parent; acceptedButtons: Qt.AllButtons; onWheel: function(e) { e.accepted = true } } }
        Rectangle {
          id: fleetCard; anchors.centerIn: parent; width: parent.width - Style.space(24); readonly property int padding: Style.space(18)
          height: Math.min(parent.height - Style.space(24), (root.fleetChoicePeer ? fleetChoice.implicitHeight : fleetPane.implicitHeight) + 2 * padding)
          color: Commons.Color.popups.background; border { color: Commons.Color.accent; width: 1 }
          Flickable {
            anchors { fill: parent; margins: fleetCard.padding } contentWidth: width
            contentHeight: root.fleetChoicePeer ? fleetChoice.implicitHeight : fleetPane.implicitHeight; clip: true; boundsBehavior: Flickable.StopAtBounds; interactive: contentHeight > height
            FleetChoice {
              id: fleetChoice; visible: root.fleetChoicePeer !== null; width: parent.width; peerName: root.fleetChoicePeer ? root.fleetChoicePeer.name : ""
              incoming: !!(root.fleetChoicePeer && root.fleetChoicePeer.invitationId); foreground: root.foreground; background: Commons.Color.popups.background; urgent: root.urgent; fontFamily: root.fontFamily; busy: pods.fleetBusy
              onLeaveAndJoin: root.sendFleetChoice(true); onInviteInstead: root.sendFleetChoice(false); onDismiss: root.dismissFleetChoice()
            }
            FleetPairing {
              id: fleetPane; visible: root.fleetChoicePeer === null; width: parent.width; pairing: pods.view.fleet
              foreground: root.foreground; background: Commons.Color.popups.background; accent: Commons.Color.accent; urgent: root.urgent; codeFontFamily: root.fontFamily; busy: pods.fleetBusy
              onSubmit: function(code) { pods.fleetCommand({ action: "submit", id: pods.view.fleet.id, code: code }) }
              onCancel: pods.fleetCommand({ action: "cancel", id: pods.view.fleet.id })
              onDismiss: { root.dismissedFleetId = String(pods.view.fleet.id || ""); root.fleetAutoOpened = false }
            }
          }
        }
      }
    }
  }
}
