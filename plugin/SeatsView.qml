import QtQuick
import "Motion.js" as Motion
import QtQuick.Shapes
import QtQuick.Controls
import qs.Commons
import "Model.js" as Model

Item {
  id: root
  property var presentation
  readonly property var presentationSeats: presentation && presentation.seats ? presentation.seats : { apple: [], omarchy: [] }
  property var appleDevices: presentationSeats.apple
  property var omarchyDevices: presentationSeats.omarchy
  property var availableApple: presentation ? presentation.availableApple : []
  property var availableOmarchy: presentation ? presentation.availableOmarchy : []
  property bool linuxHeld: presentation ? presentation.linuxHeld : false
  property bool ownershipUnknown: presentation ? presentation.viewOwnershipUnknown : false
  property bool connectedToOmarchy: presentation ? presentation.connectedToOmarchy : false
  property bool audioPlaying: presentation ? presentation.audioPlaying : false
  property string omarchyTransitionLabel: presentation ? presentation.omarchyTransitionLabel : ""
  property bool appleTrayAvailable: presentation ? presentation.appleTrayAvailable : true
  property bool appleSeatUnknown: presentation ? presentation.appleSeatUnknown === true : false
  property bool appleTrayRemembered: presentation ? presentation.appleTrayRemembered === true : false
  readonly property bool rememberedAppleTray: appleSeatUnknown || appleTrayRemembered
  property bool appleOwnsAudio: presentation ? presentation.appleOwnsAudio : false
  property bool omarchyOwnsAudio: presentation ? presentation.omarchyOwnsAudio : false
  property string activeDeviceAddress: presentation ? presentation.audioDeviceAddress : ""
  property string localAddress: ""
  property var savedOrders: ({})
  signal orderDrawn(string seatName, string slot, var keys)
  function restoredOrder(saved, keys) {
    return saved && saved.length === 2 && keys.length === 2 && keys.every(function (k) { return saved.indexOf(k) >= 0 }) ? saved.slice() : null
  }
  function sameOrder(a, b) { return !!a && !!b && a.length === b.length && a.every(function (k, i) { return b[i] === k }) }

  property color foreground: "#e6e6e6"
  property color accent: "#7aa2f7"
  property color dim: "#888888"
  property color screenFill: "#1a1a1e"
  property string fontFamily: ""
  property string podsVariant: "buds"
  property var headsetWorn: null
  property var nearbyAccessory: null
  property string primaryAccessoryAddress: ""
  property string presentedPrimaryAddress: ""
  property var presentedPrimaryPose: null
  property string accessoryPhase: "idle"
  property real accessoryProgress: 1
  readonly property real promotionProgress: accessoryPhase === "promoting" ? accessoryProgress : 1
  property real promotionSourceX: 0
  property real promotionSourceY: 0
  property real promotionSourceSize: 0

  function primaryPose() { return { variant: podsVariant, worn: headsetWorn, caseState: caseState, pairing: pairingMode } }
  function canAnimateAccessories() { return root.visible && root.animatePlacement && Motion.duration(Style, 1) > 0 }
  function startAccessoryPhase(phase) { accessoryMotion.stop(); accessoryPhase = phase; accessoryProgress = 0; accessoryMotion.start() }
  function settleAccessoryArtwork() {
    accessoryMotion.stop(); accessoryPhase = "idle"; accessoryProgress = 1
    presentedPrimaryAddress = primaryAccessoryAddress; presentedPrimaryPose = primaryPose()
    secondaryAccessory.present(root.nearbyAccessory, false); secondaryAccessory.settle()
  }
  onPrimaryAccessoryAddressChanged: artworkUpdate.restart()
  onPodsVariantChanged: artworkUpdate.restart()
  onHeadsetWornChanged: artworkUpdate.restart()
  onCaseStateChanged: artworkUpdate.restart()
  onPairingModeChanged: artworkUpdate.restart()
  function reconcileAccessoryArtwork() {
    if (accessoryPhase === "receding") {
      if (!canAnimateAccessories() || primaryAccessoryAddress === presentedPrimaryAddress) settleAccessoryArtwork()
      return
    }
    if (primaryAccessoryAddress !== presentedPrimaryAddress) {
      if (accessoryPhase === "promoting") { settleAccessoryArtwork(); return }
      if (presentedPrimaryAddress && presentedPrimaryPose && canAnimateAccessories()) { slideIn.stop(); startAccessoryPhase("receding"); return }
      applyAccessorySelection(canAnimateAccessories()); return
    }
    presentedPrimaryPose = primaryPose()
    secondaryAccessory.present(root.nearbyAccessory, secondaryAccessory.initialized && canAnimateAccessories())
  }
  function applyAccessorySelection(animate) {
    var prev = secondaryAccessory.displayedAccessory
    var promoted = animate && primaryAccessoryAddress !== "" && prev && prev.address === primaryAccessoryAddress && secondaryAccessory.visible
    if (promoted) {
      promotionSourceX = secondaryAccessory.x + secondaryAccessory.width / 2
      promotionSourceY = secondaryAccessory.y + secondaryAccessory.height / 2
      promotionSourceSize = secondaryAccessory.width * 0.9
      secondaryAccessory.displayedAccessory = null
    }
    presentedPrimaryAddress = primaryAccessoryAddress; presentedPrimaryPose = primaryPose()
    if (promoted) startAccessoryPhase("promoting"); else { accessoryPhase = "idle"; accessoryProgress = 1 }
    secondaryAccessory.present(root.nearbyAccessory, animate)
  }
  Timer { id: artworkUpdate; interval: 0; onTriggered: root.reconcileAccessoryArtwork() }
  NumberAnimation {
    id: accessoryMotion; target: root; property: "accessoryProgress"; from: 0; to: 1
    duration: Motion.duration(Style, root.accessoryPhase === "receding" ? 200 : 280); easing.type: Easing.OutCubic
    onFinished: { if (root.accessoryPhase === "receding") root.applyAccessorySelection(root.canAnimateAccessories()); else { root.accessoryPhase = "idle"; root.accessoryProgress = 1 } }
  }

  property string caseState: ""
  property bool animatePlacement: true
  property bool pairingMode: false
  property int leftBatteryLevel: -1
  property int rightBatteryLevel: -1
  property int caseBatteryLevel: -1
  property int headsetBatteryLevel: -1
  property bool headsetCharging: false
  property color lowBatteryColor: "#f7768e"
  readonly property bool caseNeedsDockedBud: leftBatteryLevel >= 0 && rightBatteryLevel >= 0 && caseBatteryLevel < 0
  readonly property bool showBattery: podsVariant === "max" ? headsetBatteryLevel >= 0 : leftBatteryLevel >= 0 || rightBatteryLevel >= 0 || caseBatteryLevel >= 0
  property bool connectionSpinVisible: false
  property bool connectionComplete: false
  property string attemptKind: presentation && presentation.attempt ? presentation.attempt.kind : "none"
  property int connectorPhase: 0
  property real connectorOpacity: 0
  readonly property bool connectionAnimating: connectorPhase !== 0
  readonly property bool attemptActive: connectionAnimating || attemptKind === "connecting" || attemptKind === "reconnecting"
  property bool attemptQuiet: false
  property bool reconnectBusy: false
  property bool reconnectEnabled: true
  property bool fleetWaitingForKeyring: false

  signal enrollClicked(string address, string name, bool peerEnrolled)
  signal reconnectClicked
  signal appleClicked
  signal omarchyClicked

  function activateApple() {
    if (root.reconnectBusy || root.rememberedAppleTray) return
    if (appleSeat.actionLabel) { if (appleSeat.actionEnabled) { appleSeat.holdTray(); root.reconnectClicked() } }
    else if (root.connectedToOmarchy) root.appleClicked()
  }

  readonly property real seatShare: 0.46
  readonly property int budsSize: buds.usesPixelArt ? 128 : 56
  readonly property int caseGap: 8
  readonly property real artworkY: root.linkY + root.captionGap + root.caseGap
  readonly property real connectorEndY: buds.y + buds.connectorTop(root.budsSize, root.artworkY - buds.y)
  readonly property real revealedConnectorEndY: buds.y + buds.revealedConnectorTop(root.budsSize, root.artworkY - buds.y)
  readonly property int connectorDrawMs: 8000
  readonly property int wireGap: 10
  readonly property int moveMs: 450
  readonly property int traySwapStaggerMs: 25
  readonly property int traySwapMoveMs: moveMs - traySwapStaggerMs
  readonly property int riseHorizontalMs: 495
  readonly property var riseHorizontalCurve: [0.12, 0.5, 0.6, 1.45, 0.82, 1.45, 0.9, 1.45, 0.93, 1, 1, 1]
  readonly property real waitingIconScale: 0.75
  readonly property int seatedLabelPx: 11
  readonly property int waitingLabelPx: 9
  readonly property int enrollButtonHeight: 20
  readonly property bool showEnrollment: availableOmarchy.some(function (d) { return d.discovered === true })
  readonly property int recenterDelayMs: moveMs

  QtObject {
    id: motionHistory
    readonly property int lifetimeMs: 1000
    property var placements: ({}); property var seatedSpots: ({}); property var departedAt: ({}); property var departed: ({}); property int departures: 0
    function capture(addr, pt, seated, iconScale, labelSize) {
      if (addr) placements[addr] = { x: pt.x, y: pt.y, seated: seated, iconScale: iconScale, labelSize: labelSize, at: Date.now() }
    }
    function departure(addr, pt, iconScale, labelSize, label) {
      if (!addr) return
      var now = Date.now()
      if (seatedSpots[addr]) seatedSpots[addr].leftAt = now
      capture(addr, pt, true, iconScale, labelSize)
      departedAt[addr] = now; departed[addr] = { address: addr, label: label || "", at: now }; ++departures
    }
    function rest(addr, pt) { if (addr) seatedSpots[addr] = { x: pt.x, y: pt.y, seated: true } }
    function seatedOrigin(addr) { const r = seatedSpots[addr]; return r && (!r.leftAt || Date.now() - r.leftAt < lifetimeMs) ? r : null }
    function origin(addr, seated, slotFrom) {
      const saved = placements[addr], placed = saved && Date.now() - saved.at < lifetimeMs ? saved : null
      return seated ? (placed && !placed.seated ? placed : slotFrom || placed) : placed
    }
  }

  property real connectionProgress: 0
  readonly property int seatsHeight: Math.ceil(Math.max(120, appleSeat.waitingClearance, omarchySeat.waitingClearance))
  readonly property real lowerLabelBottom: Math.max(appleSeat.titleBottom, omarchySeat.titleBottom)
  property real captionGap: 12
  readonly property real linkY: root.lowerLabelBottom + root.captionGap
  readonly property real artworkBottom: root.showBattery ? batteryRow.y + batteryRow.height : buds.y + buds.height
  implicitHeight: artworkBottom + captionGap

  SeatChannel {
    id: appleSeat; objectName: "appleSeat"; title: "Apple"; orderName: "apple"
    waitingUnconfirmed: root.rememberedAppleTray
    waitingLit: root.reconnectBusy || (!!occupant && occupantOnAcl && !root.audioPlaying && Model.seatDeviceLit({ address: occupant.address, onAcl: occupantOnAcl }, layout, ownsAudio))
    layout: Model.appleSeat(root.appleDevices, root.availableApple, root.activeDeviceAddress,
      { busy: root.reconnectBusy, connected: root.connectedToOmarchy, enabled: root.reconnectEnabled }, root.appleTrayAvailable, root.rememberedAppleTray)
    ownsAudio: root.appleOwnsAudio; otherOwnsAudio: root.omarchyOwnsAudio; clickSuspended: root.reconnectBusy
    lineColor: root.foreground; dimColor: root.dim; screenFill: root.screenFill; fontFamily: root.fontFamily
    width: parent.width * root.seatShare; height: root.seatsHeight; x: 0
    onClicked: root.activateApple()
  }
  SeatChannel {
    id: omarchySeat; objectName: "omarchySeat"; title: "Omarchy"; orderName: "omarchy"; joinOrdered: true
    statusText: root.omarchyTransitionLabel; switching: root.attemptKind === "switching"; connecting: root.attemptActive
    layout: Model.omarchySeat(root.omarchyDevices, root.availableOmarchy, root.activeDeviceAddress,
      root.connectedToOmarchy, root.linuxHeld, root.ownershipUnknown, root.localAddress)
    ownsAudio: root.omarchyOwnsAudio; otherOwnsAudio: root.appleOwnsAudio
    reconnectSeatGuard: true; waitingAlwaysActive: true; clickSuspended: root.reconnectBusy
    lineColor: root.foreground; dimColor: root.dim; screenFill: root.screenFill; fontFamily: root.fontFamily
    width: parent.width * root.seatShare; height: root.seatsHeight; x: parent.width - width
    onClicked: root.omarchyClicked()
  }
  SeatLink { seat: appleSeat; towardCenter: 1 }
  SeatLink { id: omarchyLink; objectName: "omarchyLink"; seat: omarchySeat; towardCenter: -1; connecting: root.connectionAnimating }

  AirPodsIcon {
    id: buds; objectName: "seatPodsArtwork"; z: 4; iconSize: usesMeshCase ? 137 : root.budsSize; pixelArt: true; color: root.foreground
    variant: root.presentedPrimaryPose ? root.presentedPrimaryPose.variant : root.podsVariant
    headsetWorn: root.presentedPrimaryPose ? root.presentedPrimaryPose.worn : root.headsetWorn
    caseState: root.presentedPrimaryPose ? root.presentedPrimaryPose.caseState : root.caseState
    animatePlacement: root.animatePlacement && root.accessoryPhase === "idle"
    pairingMode: root.presentedPrimaryPose ? root.presentedPrimaryPose.pairing : root.pairingMode
    y: root.artworkY + (usesMeshCase ? -4.5 : 0); anchors.horizontalCenter: parent.horizontalCenter
    layer.enabled: root.accessoryPhase !== "idle"; layer.smooth: true; layer.mipmap: true
    opacity: root.accessoryPhase === "receding" ? 1 - root.accessoryProgress : 0.65 + 0.35 * root.promotionProgress
    scale: root.accessoryPhase === "receding" ? 1 - 0.85 * root.accessoryProgress : root.promotionProgress + (1 - root.promotionProgress) * root.promotionSourceSize / width
    transform: Translate {
      x: (root.promotionSourceX - buds.x - buds.width / 2) * (1 - root.promotionProgress)
      y: (root.promotionSourceY - buds.y - buds.height / 2) * (1 - root.promotionProgress)
    }
  }

  Item {
    id: secondaryAccessory; objectName: "nearbyAccessoryArtwork"
    property var displayedAccessory: null; property bool initialized: false; property real entrance: 1
    readonly property real restingX: (buds.x - width) / 2
    function present(acc, animate) {
      if (!acc) return
      var entering = !displayedAccessory || displayedAccessory.address !== acc.address || opacity === 0
      displayedAccessory = acc
      if (!entering) return
      slideIn.stop(); if (animate) slideIn.start(); else entrance = 1
    }
    function settle() { slideIn.stop(); entrance = 1 }
    Connections {
      target: root
      function onNearbyAccessoryChanged() { artworkUpdate.restart() }
      function onVisibleChanged() { if (!root.visible) root.settleAccessoryArtwork() }
      function onAnimatePlacementChanged() { if (!root.animatePlacement) root.settleAccessoryArtwork() }
    }
    Component.onCompleted: { present(root.nearbyAccessory, false); initialized = true }
    width: Math.min(96, Math.max(0, buds.x - 24)); height: width
    x: -width + entrance * (restingX + width); y: root.artworkY + (root.budsSize - height) / 2
    opacity: (root.accessoryPhase === "receding" ? displayedAccessory !== null : !!root.nearbyAccessory) ? 0.65 : 0
    visible: displayedAccessory !== null && opacity > 0 && width > 0
    Behavior on opacity { NumberAnimation { duration: Motion.duration(Style, 180); easing.type: Easing.OutCubic } }
    NumberAnimation { id: slideIn; target: secondaryAccessory; property: "entrance"; from: 0; to: 1; duration: Motion.duration(Style, 260); easing.type: Easing.OutCubic }
    MeshArtwork {
      id: secondaryCaseMesh; objectName: "nearbyCaseMesh"
      visible: !secondaryAccessory.displayedAccessory || !secondaryAccessory.displayedAccessory.isHeadset
      brightLidEdge: true; anchors.centerIn: parent; width: parent.width * 0.9; height: parent.height * 0.9
      foregroundColor: root.foreground; backgroundColor: root.screenFill
      caseState: secondaryAccessory.displayedAccessory ? secondaryAccessory.displayedAccessory.caseState : "closed"
    }
    MaxArtwork {
      id: secondaryMaxMesh; objectName: "nearbyMaxArtwork"
      visible: !!secondaryAccessory.displayedAccessory && secondaryAccessory.displayedAccessory.isHeadset === true
      anchors.centerIn: parent; width: parent.width * 0.9; height: parent.height * 0.9
      foregroundColor: root.foreground; backgroundColor: root.screenFill
      rest: secondaryAccessory.displayedAccessory && secondaryAccessory.displayedAccessory.headsetWorn === true ? 0 : 1
      poseDuration: Motion.duration(Style, 240)
    }
    Text {
      objectName: "nearbyAccessoryLabel"
      y: (secondaryAccessory.displayedAccessory && secondaryAccessory.displayedAccessory.isHeadset
        ? secondaryMaxMesh.y + secondaryMaxMesh.height : secondaryCaseMesh.y + secondaryCaseMesh.caseBottom) + 4
      width: parent.width; text: secondaryAccessory.displayedAccessory ? secondaryAccessory.displayedAccessory.label : ""
      textFormat: Text.PlainText; horizontalAlignment: Text.AlignHCenter; elide: Text.ElideRight
      font { family: root.fontFamily; pixelSize: Style.font.caption } color: root.foreground
    }
  }

  Row {
    id: batteryRow; objectName: "podBatteryIndicators"
    opacity: root.accessoryPhase === "receding" ? 0 : root.promotionProgress; visible: root.showBattery
    anchors.horizontalCenter: buds.horizontalCenter; y: root.artworkY + root.budsSize + 4; spacing: 16
    BatteryIndicator { objectName: "leftBatteryIndicator"; visible: root.podsVariant !== "max"; width: (Math.max(128, root.budsSize) - batteryRow.spacing) / 2; height: implicitHeight; label: "L"; level: root.leftBatteryLevel; foreground: root.foreground; lowColor: root.lowBatteryColor; fontFamily: root.fontFamily }
    BatteryIndicator { objectName: "rightBatteryIndicator"; visible: root.podsVariant !== "max"; width: (Math.max(128, root.budsSize) - batteryRow.spacing) / 2; height: implicitHeight; label: "R"; level: root.rightBatteryLevel; foreground: root.foreground; lowColor: root.lowBatteryColor; fontFamily: root.fontFamily }
    BatteryIndicator { objectName: "headsetBatteryIndicator"; visible: root.podsVariant === "max"; height: implicitHeight; width: implicitWidth; level: root.headsetBatteryLevel; charging: root.headsetCharging; foreground: root.foreground; lowColor: root.lowBatteryColor; fontFamily: root.fontFamily }
  }

  Column {
    id: caseBattery; objectName: "caseBatteryIndicator"
    opacity: root.accessoryPhase === "receding" ? 0 : root.promotionProgress
    visible: root.showBattery && root.podsVariant !== "max"
    x: buds.x + buds.width / 2 + Math.max(128, root.budsSize) / 2 + 27
    y: (root.artworkY + root.artworkBottom - height) / 2; width: 64; spacing: 8
    Item {
      anchors.horizontalCenter: parent.horizontalCenter; width: 32; height: 28
      Rectangle {
        anchors.centerIn: parent; width: 32; height: 24; radius: 7; color: "transparent"; border { color: root.dim; width: 1.25 }
        Rectangle { x: 1; y: 8; width: 30; height: 1; color: root.dim }
        Rectangle { anchors.horizontalCenter: parent.horizontalCenter; y: 13; width: 2; height: 2; radius: 1; color: root.dim }
      }
    }
    BatteryIndicator {
      objectName: "caseBatteryLevel"; anchors.horizontalCenter: parent.horizontalCenter; width: implicitWidth; height: implicitHeight
      label: "CASE"; level: root.caseBatteryLevel; unknownCaption: root.caseNeedsDockedBud ? "Dock a bud" : ""
      foreground: root.foreground; lowColor: root.lowBatteryColor; fontFamily: root.fontFamily
    }
  }
  Rectangle { visible: caseBattery.visible; x: caseBattery.x - 12; y: caseBattery.y; width: 1; height: caseBattery.height; color: Qt.alpha(root.foreground, 0.25) }

  Shape {
    objectName: "connectionTrace"; anchors.fill: parent; preferredRendererType: Shape.CurveRenderer
    visible: root.connectionAnimating; opacity: root.connectorOpacity
    ShapePath {
      strokeColor: root.foreground; strokeWidth: 1.25; capStyle: ShapePath.RoundCap; fillColor: "transparent"
      trim.end: root.connectionProgress; startX: omarchyLink.wireX; startY: root.revealedConnectorEndY
      PathLine { x: omarchyLink.wireX; y: root.linkY + omarchyLink.cornerRadius }
      PathQuad { x: omarchyLink.wireX + omarchyLink.cornerRadius; y: root.linkY; controlX: omarchyLink.wireX; controlY: root.linkY }
      PathLine { x: omarchySeat.titleCenterX - omarchyLink.cornerRadius; y: root.linkY }
      PathQuad { x: omarchySeat.titleCenterX; y: root.linkY - omarchyLink.cornerRadius; controlX: omarchySeat.titleCenterX; controlY: root.linkY }
      PathLine { x: omarchySeat.titleCenterX; y: omarchySeat.titleBottom }
    }
  }

  function resetTrace() { drawing.stop(); finishing.stop(); connectorPhase = 0; connectorOpacity = 0; connectionProgress = 0 }
  function reconcileAttempt() {
    if (attemptKind === "waiting") { if (connectorPhase === 1) resetTrace(); return }
    if (connectionSpinVisible) {
      if (attemptKind === "switching" && connectorPhase === 0) attemptQuiet = true
      if (attemptQuiet) return
      if (connectorPhase !== 1) { finishing.stop(); connectorPhase = 1; connectorOpacity = 1; drawing.restart() }
      return
    }
    attemptQuiet = false
    if (connectionComplete && connectorPhase === 1) { drawing.stop(); connectorPhase = 2; finishing.restart() }
    else if (attemptKind !== "connecting" && attemptKind !== "reconnecting" && connectorPhase === 1) resetTrace()
  }
  onConnectionSpinVisibleChanged: Qt.callLater(reconcileAttempt)
  onConnectionCompleteChanged: Qt.callLater(reconcileAttempt)
  onAttemptKindChanged: Qt.callLater(reconcileAttempt)
  Component.onCompleted: { presentedPrimaryAddress = primaryAccessoryAddress; presentedPrimaryPose = primaryPose(); reconcileAttempt() }

  NumberAnimation { id: drawing; target: root; property: "connectionProgress"; from: 0; to: 1; duration: root.connectorDrawMs; easing.type: Easing.InOutQuad; loops: Animation.Infinite }
  SequentialAnimation {
    id: finishing
    NumberAnimation { target: root; property: "connectionProgress"; to: 1; duration: root.moveMs; easing.type: Easing.OutCubic }
    PauseAnimation { duration: 200 }
    NumberAnimation { target: root; property: "connectorOpacity"; to: 0; duration: 200 }
    onFinished: root.connectorPhase = 0
  }

  component SeatLink: Shape {
    id: branch
    required property Item seat; required property real towardCenter; property bool connecting: false
    readonly property bool solid: connecting || seat.connectorConnected
    readonly property real attachX: seat.titleCenterX; readonly property real attachY: seat.titleBottom
    readonly property real cornerRadius: 8; readonly property real wireX: root.width / 2 - towardCenter * root.wireGap / 2
    anchors.fill: parent; preferredRendererType: Shape.CurveRenderer
    readonly property real paintFactor: connecting ? 0.25 : seat.connectorConnected && !seat.drawnConnected ? 0.5 : seat.linkOpacity
    ShapePath {
      strokeColor: branch.seat.paint(branch.paintFactor); strokeWidth: branch.solid ? 1.25 : branch.seat.linkWidth
      strokeStyle: branch.solid ? ShapePath.SolidLine : ShapePath.DashLine; dashPattern: [3, 4]
      capStyle: ShapePath.RoundCap; fillColor: "transparent"; startX: branch.attachX; startY: branch.attachY
      PathLine { x: branch.attachX; y: root.linkY - branch.cornerRadius }
      PathQuad { x: branch.attachX + branch.towardCenter * branch.cornerRadius; y: root.linkY; controlX: branch.attachX; controlY: root.linkY }
      PathLine { x: branch.wireX - branch.towardCenter * branch.cornerRadius; y: root.linkY }
      PathQuad { x: branch.wireX; y: root.linkY + branch.cornerRadius; controlX: branch.wireX; controlY: root.linkY }
      PathLine { x: branch.wireX; y: root.revealedConnectorEndY }
    }
  }

  component SeatChannel: Item {
    id: seat
    required property var layout
    property string orderName: ""; property bool joinOrdered: false
    readonly property var savedOrder: root.savedOrders && root.savedOrders[orderName] || ({})
    readonly property string actionLabel: layout.actionLabel; readonly property bool actionEnabled: layout.actionEnabled
    readonly property bool showWaiting: layout.showWaiting; readonly property bool linkConnected: layout.linkConnected
    readonly property bool arriving: firstPerson.arriving || secondPerson.arriving
    property bool drawnConnected: false; property bool switching: false; property bool connecting: false
    readonly property bool connectorConnected: drawnConnected || switching || connecting || (linkConnected && arriving)
    Component.onCompleted: { drawnConnected = linkConnected; restoreSavedPair() }
    function holdTray() { waitingStack.captureHold() }
    function syncDrawn() { if (linkConnected && !arriving) drawnConnected = true }
    onLinkConnectedChanged: { if (!linkConnected) drawnConnected = false; else drawnSync.restart() }
    onArrivingChanged: drawnSync.restart()
    Timer { id: drawnSync; interval: 0; onTriggered: seat.syncDrawn() }
    property bool ownsAudio: false
    readonly property string audioDeviceAddress: layout.audioDeviceAddress
    readonly property string linkState: !drawnConnected ? "disconnected" : ownsAudio ? "claimed" : "connected"
    readonly property real linkOpacity: linkState === "claimed" ? 1 : drawnConnected ? 0.5 : 0.25
    readonly property real linkWidth: drawnConnected ? 1.25 : 1
    readonly property real ellipseOpacity: drawnConnected ? 0.3 : linkOpacity
    function paint(factor) {
      return Qt.rgba(screenFill.r + (lineColor.r - screenFill.r) * factor, screenFill.g + (lineColor.g - screenFill.g) * factor, screenFill.b + (lineColor.b - screenFill.b) * factor, 1)
    }
    readonly property color ellipsePaint: paint(ellipseOpacity); readonly property real ellipseWidth: linkWidth
    property string title: ""; property string statusText: ""; property bool waitingUnconfirmed: false
    property bool waitingLit: false; property bool otherOwnsAudio: false; property bool waitingAlwaysActive: false
    property bool reconnectSeatGuard: false; property bool clickSuspended: false
    readonly property real titleCenterX: x + width / 2; readonly property var devices: layout.devices; readonly property var waiting: layout.waiting
    property color lineColor; property color dimColor; property color screenFill; property string fontFamily: ""
    signal clicked

    readonly property real padW: width * 0.94; readonly property int padH: 72; readonly property int titleGap: 16
    readonly property real padFlat: 0.36; readonly property real padY: height - titleGap - padH / 2 - padH * padFlat
    property var pairHold: ({ pair: [], emptied: false }); property bool reconnectEmptied: false
    onDevicesChanged: {
      pairHold = Model.seatPairHold(pairHold, devices, root.reconnectBusy)
      if (devices.length === 2) reconnectEmptied = false
      else if (root.reconnectBusy && pairHold.emptied) reconnectEmptied = true
    }
    Connections { target: root; function onReconnectBusyChanged() { if (!root.reconnectBusy) seat.reconnectEmptied = false } }
    readonly property var seated: {
      const list = Model.seatedDevices(devices, pairHold, root.reconnectBusy)
      if (!reconnectSeatGuard || !root.reconnectBusy || !reconnectEmptied) return list
      return list.filter(function (d) { return Model.normalizeAddress(d.address || "") === Model.normalizeAddress(root.localAddress) })
    }
    property var pairOrder: []; property var lastPairOrder: []; property var previousSeatedKeys: []; property bool pairOrderGuessed: true
    function restoreSavedPair() {
      const saved = savedOrder.pair
      if (!pairOrderGuessed || !saved || saved.length !== 2) return
      if (pairOrder.length === 2) { if (joinOrdered) return; const r = root.restoredOrder(saved, pairOrder); if (!r) return; pairOrder = r }
      if (lastPairOrder.length === 0 || root.restoredOrder(saved, lastPairOrder)) lastPairOrder = saved.slice()
    }
    onSavedOrderChanged: restoreSavedPair()
    onLastPairOrderChanged: if (orderName && !root.sameOrder(lastPairOrder, savedOrder.pair || [])) root.orderDrawn(orderName, "pair", lastPairOrder.slice())
    function seatedKey(d) { return Model.normalizeAddress(d && d.address || "") }
    onSeatedChanged: {
      const list = seated || [], keys = list.map(seatedKey)
      if (list.length === 2 && joinOrdered) {
        pairOrderGuessed = false
        if (!root.sameOrder(keys, pairOrder)) pairOrder = keys.slice()
        if (!root.sameOrder(pairOrder, lastPairOrder)) lastPairOrder = pairOrder.slice()
      } else if (list.length === 2) {
        const samePair = pairOrder.length === 2 && pairOrder.every(function (k) { return keys.indexOf(k) >= 0 })
        if (!samePair) {
          const fresh = list.filter(function (d) { return previousSeatedKeys.indexOf(seatedKey(d)) < 0 })
          const restored = fresh.length === 1 ? null : root.restoredOrder(savedOrder.pair, keys)
          if (fresh.length === 1 || restored) pairOrderGuessed = false
          pairOrder = fresh.length === 1 ? [seatedKey(fresh[0]), keys.find(function (k) { return k !== seatedKey(fresh[0]) })] : restored || keys.slice()
        }
        if (pairOrder.length === 2 && !root.sameOrder(pairOrder, lastPairOrder)) lastPairOrder = pairOrder.slice()
      } else {
        pairOrder = []
        if (list.length === 1 && !list[0].standIn && lastPairOrder.length === 2 && lastPairOrder.indexOf(keys[0]) >= 0) {
          pairOrderGuessed = false; lastPairOrder = []
        }
      }
      previousSeatedKeys = keys
    }
    readonly property var seatedOrdered: {
      if (!seated || seated.length !== 2 || pairOrder.length !== 2) return seated
      const byKey = {}; seated.forEach(function (d) { byKey[seatedKey(d)] = d })
      return pairOrder.map(function (k) { return byKey[k] }).filter(function (d) { return !!d })
    }
    readonly property var occupant: seatedOrdered && seatedOrdered.length ? seatedOrdered[0] : null
    readonly property var occupantTwo: seatedOrdered && seatedOrdered.length > 1 ? seatedOrdered[1] : null
    property string lastOccupantAddress: ""
    onOccupantChanged: if (occupant) lastOccupantAddress = Model.normalizeAddress(occupant.address || "")
    readonly property bool pairIncoming: switching && !occupantTwo && !!occupant && root.localAddress !== ""
      && Model.normalizeAddress(occupant.address || "") !== Model.normalizeAddress(root.localAddress)
      && (waiting || []).some(function (d) { return Model.normalizeAddress(d.address || "") === Model.normalizeAddress(root.localAddress) })
    readonly property var incomingDevice: (waiting || []).find(function (d) { return Model.normalizeAddress(d.address || "") === Model.normalizeAddress(root.localAddress) }) || null
    readonly property string incomingLabel: incomingDevice ? String(incomingDevice.label || "") : ""
    readonly property var waiter: waiting && waiting.length ? waiting[0] : null
    readonly property string occupantLabel: occupant ? String(occupant.label) : "Empty"
    readonly property string occupantTwoLabel: occupantTwo ? String(occupantTwo.label) : ""
    readonly property bool occupantPhone: Model.isPhone(occupantLabel)
    readonly property bool occupantTwoPhone: Model.isPhone(occupantTwoLabel)
    readonly property bool occupantOnAcl: occupant ? occupant.onAcl !== false : false
    readonly property bool occupantTwoOnAcl: occupantTwo ? occupantTwo.onAcl !== false : false
    readonly property string waiterLabel: waiter ? String(waiter.label) : ""
    readonly property bool hasWaitingDevice: showWaiting && waiterLabel !== ""
    readonly property real ellipseRadiusX: padW * 0.48
    readonly property real ellipseCenter: padY + padH / 2
    readonly property real ellipseTop: ellipseCenter - padH * padFlat
    readonly property real ellipseBottom: ellipseCenter + padH * padFlat
    readonly property real titleBottom: seatTitle.y + seatTitle.height
    readonly property real titleTop: seatTitle.y
    readonly property int pairGap: 26; readonly property int labelGutter: 16; readonly property int iconOverlap: 14; readonly property int waitingGap: 10
    readonly property real tallestSeatedRise: 32.5 - iconOverlap
    readonly property real trayHeight: 32.5 * waitingStack.iconScale + 6 + Math.ceil(trayLabel.height) + (root.showEnrollment ? 6 + root.enrollButtonHeight : 0)
    readonly property real waitingClearance: titleGap + 2 * padH * padFlat + tallestSeatedRise + waitingGap + trayHeight
    readonly property real stackChipH: (occupantPhone || occupantTwoPhone) ? 32.5 : 22.5
    readonly property color ink: drawnConnected ? lineColor : dimColor

    FontMetrics { id: trayLabel; font.family: seat.fontFamily; font.pixelSize: 9 }

    Item {
      id: waitingStack; parent: seat.parent; z: 2
      readonly property bool requested: seat.hasWaitingDevice || (holdingTray && heldDevices.length > 0)
      readonly property int revealDelay: 400; readonly property int fadeDuration: 300; readonly property real iconScale: root.waitingIconScale
      property var heldDevices: []; property bool trayHeld: false; readonly property bool holdingTray: trayHeld || root.reconnectBusy
      function captureHold() {
        trayHeld = true; var held = []
        for (var i = 0; i < waitingModel.count; ++i) held.push(waitingModel.get(i).device)
        heldDevices = held; holdExpiry.restart(); syncDevices()
      }
      Timer { id: holdExpiry; interval: 30000; onTriggered: if (!root.reconnectBusy) { waitingStack.trayHeld = false; waitingStack.heldDevices = []; waitingStack.syncDevices() } }
      Connections {
        target: root
        function onReconnectBusyChanged() {
          if (root.reconnectBusy) waitingStack.captureHold()
          else { waitingStack.trayHeld = false; waitingStack.heldDevices = []; waitingStack.syncDevices() }
        }
      }
      readonly property var shown: {
        motionHistory.departures
        let base = Model.trayDevices(seat.waiting, motionHistory.departedAt)
        if (holdingTray) {
          const seated = {}; seat.seated.forEach(function (d) { seated[Model.normalizeAddress(d.address || "")] = true })
          const extras = []
          heldDevices.forEach(function (d) {
            const key = Model.normalizeAddress(d.address || "")
            if (!seated[key] && !base.some(function (x) { return Model.normalizeAddress(x.address || "") === key })
              && !extras.some(function (x) { return Model.normalizeAddress(x.address || "") === key })) extras.push(d)
          })
          base = base.concat(extras).slice(0, 2)
        }
        if (base.length === 2 && !(Model.normalizeAddress(base[0].address || "") in motionHistory.departedAt)
          && !(Model.normalizeAddress(base[1].address || "") in motionHistory.departedAt)) {
          const restored = root.restoredOrder(seat.savedOrder.tray, base.map(function (d) { return Model.normalizeAddress(d.address || "") }))
          if (restored) base.sort(function (a, b) { return restored.indexOf(Model.normalizeAddress(a.address || "")) - restored.indexOf(Model.normalizeAddress(b.address || "")) })
        }
        if (base.length === 2 && seat.lastPairOrder.length === 2) {
          const order = {}; seat.lastPairOrder.forEach(function (k, at) { order[k] = at })
          const first = Model.normalizeAddress(base[0].address || ""), second = Model.normalizeAddress(base[1].address || "")
          if (first in order && second in order) base.sort(function (a, b) { return order[Model.normalizeAddress(a.address || "")] - order[Model.normalizeAddress(b.address || "")] })
        }
        return base
      }
      onShownChanged: syncDevices()
      Component.onCompleted: syncDevices()
      function syncDevices() {
        const beforeKeys = []
        for (var b = 0; b < waitingModel.count; ++b) beforeKeys.push(waitingModel.get(b).key)
        const effective = shown.slice()
        if (holdingTray) {
          const seatedKeys = {}; seat.seated.forEach(function (d) { seatedKeys[Model.normalizeAddress(d.address || "")] = true })
          const guardActive = seat.reconnectSeatGuard && root.reconnectBusy, localKey = Model.normalizeAddress(root.localAddress)
          for (var r = 0; r < waitingModel.count; ++r) {
            const item = waitingModel.get(r)
            const retain = guardActive ? item.key !== localKey || !seatedKeys[item.key] : !seatedKeys[item.key]
            if (retain && !effective.some(function (d) { return Model.normalizeAddress(d.address || "") === item.key })) effective.push(item.device)
          }
        }
        shrank = effective.length < waitingModel.count
        for (var i = waitingModel.count - 1; i >= 0; --i) {
          var key = waitingModel.get(i).key
          if (!effective.some(function (d) { return Model.normalizeAddress(d.address || "") === key })) { waitingDevices.itemAt(i).recordPlacement(); waitingModel.remove(i) }
        }
        for (var at = 0; at < effective.length; ++at) {
          var device = effective[at], key = Model.normalizeAddress(device.address || ""), found = -1
          for (var j = at; j < waitingModel.count; ++j) if (waitingModel.get(j).key === key) { found = j; break }
          if (found < 0) waitingModel.insert(at, { key: key, device: device })
          else { if (found !== at) waitingModel.move(found, at, 1); waitingModel.setProperty(at, "device", device) }
        }
        const last = seat.lastOccupantAddress
        const risenPair = seat.lastPairOrder.length === 2 && waitingModel.count === 2
          && seat.lastPairOrder.indexOf(waitingModel.get(0).key) >= 0 && seat.lastPairOrder.indexOf(waitingModel.get(1).key) >= 0
        if (!risenPair && last !== "" && beforeKeys.length > 0 && beforeKeys.indexOf(last) < 0 && last !== Model.normalizeAddress(seat.occupant && seat.occupant.address || "")) {
          for (var m = 0; m < waitingModel.count; ++m) if (waitingModel.get(m).key === last && m < waitingModel.count - 1) { waitingModel.move(m, waitingModel.count - 1, 1); break }
        }
        if (seat.orderName && waitingModel.count === 2) {
          const drawn = [waitingModel.get(0).key, waitingModel.get(1).key]
          if (!root.sameOrder(drawn, seat.savedOrder.tray)) root.orderDrawn(seat.orderName, "tray", drawn)
        }
      }
      ListModel { id: waitingModel; dynamicRoles: true }
      readonly property real slotWidth: (width - seat.labelGutter) / 2
      property bool instant: false; property bool shrank: false
      function revealNow() { instant = true; opacity = 0.85 }
      visible: requested; width: seat.width - 2 * seat.labelGutter; height: seat.trayHeight
      x: seat.titleCenterX - width / 2; y: seat.ellipseTop - seat.tallestSeatedRise - seat.waitingGap - height; opacity: 0
      onRequestedChanged: if (!requested) { opacity = 0; instant = false }
      SequentialAnimation {
        running: waitingStack.requested && !waitingStack.instant
        PauseAnimation { duration: waitingStack.revealDelay }
        NumberAnimation { target: waitingStack; property: "opacity"; from: 0; to: 0.85; duration: waitingStack.fadeDuration; easing.type: Easing.OutCubic }
      }
      Repeater {
        id: waitingDevices; model: waitingModel
        delegate: Column {
          id: waitingDevice; required property var device; required property int index
          readonly property string label: String(device.label || ""); readonly property bool phone: Model.isPhone(label)
          readonly property real iconSpan: (phone ? 20 : 35) * waitingStack.iconScale
          readonly property real labelSpan: Math.min(waitingLabel.implicitWidth, waitingStack.slotWidth)
          readonly property string key: Model.normalizeAddress(device.address || "")
          property real entryFade: 1
          Component.onCompleted: {
            var fresh = false
            for (var other in motionHistory.departed) if (Date.now() - motionHistory.departed[other].at < 1000) fresh = true
            if (!motionHistory.departed[key] && fresh) { entryFade = 0; entryFadeTimer.start() }
          }
          Timer { id: entryFadeTimer; interval: root.moveMs + 150; onTriggered: entryFadeAnim.start() }
          NumberAnimation { id: entryFadeAnim; target: waitingDevice; property: "entryFade"; to: 1; duration: 300; easing.type: Easing.OutCubic }
          readonly property real glideX: motion.shift.x; readonly property real glideY: motion.shift.y
          opacity: (motion.pending ? 0 : seat.waitingUnconfirmed ? 0.45 : 1) * entryFade; transform: motion.shift
          function recordPlacement() { motion.capture() }
          objectName: "waiting" + seat.title + index
          width: Math.max(iconSpan, labelSpan, enrollButton.visible ? enrollButton.width : 0)
          readonly property int slotIndex: waitingModel.count === 1 && seat.lastPairOrder.length === 2 && seat.lastPairOrder[1] === key ? 1 : index
          x: slotIndex * (waitingStack.slotWidth + seat.labelGutter) + (waitingStack.slotWidth - width) / 2
          onXChanged: motion.relayout(x); spacing: 6
          Item {
            width: parent.width; height: 32.5 * waitingStack.iconScale
            DeviceIcon {
              id: waitingIcon; anchors { horizontalCenter: parent.horizontalCenter; bottom: parent.bottom }
              scale: waitingStack.iconScale * motion.iconGrow; transformOrigin: Item.Bottom; phone: waitingDevice.phone
              level: seat.waitingLit || seat.waitingAlwaysActive ? 1 : 0; lineColor: seat.lineColor; screenFill: seat.screenFill
            }
          }
          Text {
            id: waitingLabel; width: parent.width; textFormat: Text.PlainText; text: waitingDevice.label
            color: waitingIcon.strokeColor; font { family: seat.fontFamily; pixelSize: root.waitingLabelPx }
            scale: motion.labelGrow; transformOrigin: Item.Top; horizontalAlignment: Text.AlignHCenter; elide: Text.ElideRight
          }
          Button {
            id: enrollButton; objectName: seat.title === "Omarchy" ? "fleetEnrollButton" : ""
            visible: seat.title === "Omarchy" && waitingDevice.device.discovered === true && !root.fleetWaitingForKeyring
            width: Math.min(waitingStack.slotWidth + seat.labelGutter - 4, contentItem.implicitWidth + 12)
            x: (parent.width - width) / 2; height: root.enrollButtonHeight
            text: waitingDevice.device.fleetEnrolled === true ? "Join fleet" : "+ Add to fleet"; hoverEnabled: true
            HoverHandler { cursorShape: Qt.PointingHandCursor }
            onClicked: root.enrollClicked(waitingDevice.device.address, waitingDevice.label, waitingDevice.device.fleetEnrolled === true)
            contentItem: Text { text: enrollButton.text; color: root.foreground; font { family: seat.fontFamily; pixelSize: 8 } horizontalAlignment: Text.AlignHCenter; verticalAlignment: Text.AlignVCenter }
            background: Rectangle { radius: 4; color: Qt.alpha(root.accent, enrollButton.down ? 0.3 : enrollButton.hovered ? 0.23 : 0.15); border { color: root.accent; width: enrollButton.activeFocus ? 2 : 1 } }
          }
          Glide { id: motion; icon: waitingIcon; labelItem: waitingLabel; address: waitingDevice.key; shouldRecenter: function () { return waitingStack.shrank }; onRising: waitingStack.revealNow() }
        }
      }
    }

    Shape {
      id: pad; objectName: "seatPad" + seat.title; z: 0
      x: (parent.width - seat.padW) / 2; y: seat.padY; width: seat.padW; height: seat.padH; preferredRendererType: Shape.CurveRenderer
      ShapePath { strokeColor: "transparent"; fillColor: seat.screenFill; PathAngleArc { centerX: pad.width / 2; centerY: pad.height / 2; radiusX: seat.ellipseRadiusX; radiusY: pad.height * seat.padFlat; startAngle: 0; sweepAngle: 360 } }
      ShapePath {
        strokeColor: seat.ellipsePaint; strokeWidth: seat.ellipseWidth
        strokeStyle: seat.connectorConnected ? ShapePath.SolidLine : ShapePath.DashLine; dashPattern: [3, 4]
        capStyle: seat.pairGapDegrees > 0 ? ShapePath.FlatCap : ShapePath.RoundCap; fillColor: "transparent"
        PathAngleArc { objectName: "seatOutline" + seat.title; centerX: pad.width / 2; centerY: pad.height / 2; radiusX: seat.ellipseRadiusX; radiusY: pad.height * seat.padFlat; startAngle: 90 + seat.pairGapDegrees; sweepAngle: 360 - 2 * seat.pairGapDegrees }
      }
    }

    readonly property real pairJoinGutter: 9
    readonly property real pairJoinOffset: (linkWidth + pairJoinGutter) / 2
    readonly property real pairGapDegrees: occupantTwo && drawnConnected ? Math.asin(Math.min(1, pairJoinGutter / 2 / ellipseRadiusX)) * 180 / Math.PI : 0
    readonly property int joinSide: glow.litX >= 0 && glow.litX < glow.width / 2 ? -1 : 1
    readonly property real joinY: linkState === "claimed" ? ellipseBottom + glow.stroke / 2 : ellipseBottom + ellipseWidth / 2
    readonly property color joinColor: linkState === "claimed" ? lineColor : ellipsePaint

    Rectangle {
      objectName: "seatJoin" + seat.title; antialiasing: true; visible: seat.connectorConnected; z: 1
      readonly property real joinTop: y; readonly property real joinBottom: y + height
      width: seat.linkWidth; x: (seat.width - width) / 2 + (seat.occupantTwo ? seat.joinSide * seat.pairJoinOffset : 0)
      y: seat.joinY; height: seat.titleTop - y; color: seat.joinColor
    }
    Rectangle {
      objectName: "seatJoinSecond" + seat.title; antialiasing: true; visible: seat.drawnConnected && !!seat.occupantTwo; z: 1
      width: seat.linkWidth; x: (seat.width - width) / 2 - seat.joinSide * seat.pairJoinOffset
      y: seat.joinY; height: seat.titleTop - y; color: seat.joinColor
    }
    Shape {
      objectName: "seatJoinDashed" + seat.title; visible: !seat.connectorConnected; z: 1; anchors.fill: parent; preferredRendererType: Shape.CurveRenderer
      readonly property real joinTop: seat.ellipseBottom + seat.ellipseWidth / 2; readonly property real joinBottom: seat.titleTop
      ShapePath {
        strokeColor: seat.ellipsePaint; strokeWidth: seat.linkWidth; strokeStyle: ShapePath.DashLine; dashPattern: [3, 4]
        capStyle: ShapePath.FlatCap; fillColor: "transparent"; startX: seat.width / 2; startY: seat.ellipseBottom + seat.ellipseWidth / 2
        PathLine { x: seat.width / 2; y: seat.titleTop }
      }
    }

    Canvas {
      id: glow; objectName: "seatGlow" + seat.title; readonly property real margin: 2; readonly property real stroke: 1.5
      visible: seat.linkState === "claimed"; z: 1; x: pad.x - margin; y: pad.y - margin; width: pad.width + 2 * margin; height: pad.height + 2 * margin
      onWidthChanged: requestPaint(); onHeightChanged: requestPaint(); onVisibleChanged: if (visible) requestPaint()
      readonly property var litPerson: !seat.occupantTwo ? null : secondPerson.lit ? secondPerson : firstPerson.lit ? firstPerson : null
      readonly property real litX: litPerson ? iconStack.x + litPerson.x + litPerson.iconWidth / 2 - x : -1
      onLitXChanged: requestPaint()
      Connections { target: seat; function onLineColorChanged() { glow.requestPaint() } }
      function shade(alpha) { return Qt.rgba(seat.lineColor.r, seat.lineColor.g, seat.lineColor.b, alpha) }
      function falloff() {
        if (litX < 0) return { start: -Math.PI / 2, stops: [[0, 1], [0.1, 0.55], [0.22, 0.2], [0.38, 0], [0.62, 0], [0.78, 0.2], [0.9, 0.55], [1, 1]] }
        const rx = seat.ellipseRadiusX, ry = pad.height * seat.padFlat, dx = Math.min(Math.abs(litX - width / 2), rx * 0.98)
        const edge = Math.atan2(seat.linkWidth / 2, ry), join = seat.pairJoinOffset, turn = 2 * Math.PI
        const joinAngle = Math.atan2(join, ry * Math.sqrt(1 - join * join / (rx * rx)))
        const end = (edge + Math.atan2(dx, -ry * Math.sqrt(1 - dx * dx / (rx * rx))) - joinAngle) / turn
        const other = 1 - (2 * joinAngle - edge) / turn, otherInner = other + edge / turn
        const toward = [[0, 1], [end / 2, 0.7], [end, 1], [end + 0.02, 0], [other - 0.12, 0], [other - 0.06, 0.4], [otherInner, 1], [otherInner + 0.0005, 0], [1, 0]]
        return litX > width / 2 ? { start: -Math.PI / 2 + joinAngle - edge, stops: toward }
          : { start: -Math.PI / 2 - joinAngle + edge, stops: toward.map(function (s) { return [1 - s[0], s[1]] }).reverse() }
      }
      onPaint: {
        const ctx = getContext("2d"), path = falloff()
        ctx.reset()
        const grad = ctx.createConicalGradient(width / 2, height / 2, path.start)
        for (const s of path.stops) grad.addColorStop(s[0], shade(s[1]))
        ctx.strokeStyle = grad; ctx.lineWidth = stroke; ctx.beginPath()
        ctx.ellipse(margin + pad.width / 2 - seat.ellipseRadiusX, margin + pad.height / 2 - pad.height * seat.padFlat, 2 * seat.ellipseRadiusX, 2 * pad.height * seat.padFlat)
        ctx.stroke()
      }
    }

    Item {
      id: iconStack; z: 8; anchors { left: parent.left; right: parent.right }
      readonly property real centerDistance: !(seat.occupantTwo || seat.pairIncoming) ? 0
        : Math.max(seat.pairGap + firstPerson.iconWidth / 2 + secondPerson.iconWidth / 2, seat.labelGutter + firstPerson.labelWidth / 2 + secondPerson.labelWidth / 2)
      height: Math.max(firstPerson.height, secondPerson.height); y: seat.ellipseTop - seat.stackChipH + seat.iconOverlap
      Occupant {
        id: firstPerson; x: seat.occupantTwo || seat.pairIncoming ? parent.width / 2 - iconStack.centerDistance / 2 - iconWidth / 2 : (parent.width - iconWidth) / 2
        channel: seat; visible: !!seat.occupant && !seat.occupant.standIn; label: seat.occupantLabel; phone: seat.occupantPhone
        onAcl: seat.occupantOnAcl; deviceIndex: 0; address: seat.occupant ? seat.occupant.address || "" : ""
      }
      Occupant {
        id: secondPerson; x: parent.width / 2 + iconStack.centerDistance / 2 - iconWidth / 2
        channel: seat; visible: !!seat.occupantTwo && !seat.occupantTwo.standIn
        label: seat.occupantTwo ? seat.occupantTwoLabel : seat.incomingLabel; phone: seat.occupantTwoPhone
        onAcl: seat.occupantTwoOnAcl; deviceIndex: 1; address: seat.occupantTwo ? seat.occupantTwo.address || "" : ""
      }
    }

    Text {
      objectName: "seatAction" + seat.title; visible: !seat.occupant && text !== ""; z: 8
      anchors.horizontalCenter: parent.horizontalCenter; y: seat.ellipseCenter - height / 2; text: seat.actionLabel
      color: seat.lineColor; opacity: seat.actionEnabled ? 1 : seat.ellipseOpacity; font { family: seat.fontFamily; pixelSize: 12 }
    }
    Text {
      objectName: "seatStatus" + seat.title; z: 8; anchors.horizontalCenter: parent.horizontalCenter; y: seat.ellipseCenter - height / 2
      text: seat.statusText; color: seat.lineColor; font { family: seat.fontFamily; pixelSize: 12 } horizontalAlignment: Text.AlignHCenter
      property real shown: seat.statusText && !seat.occupant ? 1 : 0
      Behavior on shown { NumberAnimation { duration: 200; easing.type: Easing.OutSine } }
      opacity: shown * seat.ellipseOpacity; visible: shown > 0
    }
    Column {
      id: seatTitle; anchors.horizontalCenter: parent.horizontalCenter; y: root.seatsHeight
      Text { anchors.horizontalCenter: parent.horizontalCenter; text: seat.title; color: seat.ink; font { family: seat.fontFamily; pixelSize: 13 } horizontalAlignment: Text.AlignHCenter }
      Text { objectName: seat.objectName + "FleetLabel"; anchors.horizontalCenter: parent.horizontalCenter; text: "FLEET"; color: seat.dimColor; font { family: seat.fontFamily; pixelSize: 8; letterSpacing: 1.5 } horizontalAlignment: Text.AlignHCenter }
    }
    MouseArea {
      objectName: "seatClick" + seat.title; z: 10; anchors.fill: parent
      enabled: !seat.clickSuspended && (!seat.actionLabel || seat.actionEnabled); preventStealing: true; cursorShape: Qt.PointingHandCursor
      onClicked: seat.clicked()
    }
  }

  component Glide: Item {
    id: motion; visible: false; readonly property alias shift: offset
    property real iconGrow: 1; property real labelGrow: 1; property int holdMs: 0
    property bool leavingSeat: false; property bool slidingLeftInTray: false
    readonly property int easing: leavingSeat ? Easing.InCubic : Easing.OutCubic
    readonly property bool running: settle.running || horizontal.running
    required property Item icon; required property Item labelItem; property string address: ""; property bool seated: false
    required property var shouldRecenter; property bool pending: !seated
    readonly property bool arriving: pending || (running && fromTray)
    property bool fromTray: false; property string lastAddress: ""; property var slotFrom: null
    property real restX: NaN; property string restAddress: ""; property bool laidOut: false
    signal rising

    function paintedPoint() { return icon.mapToItem(root, icon.width / 2, icon.height) }
    function destination() { const pt = paintedPoint(); return Qt.point(pt.x - offset.x, pt.y - offset.y) }
    function capture() { motionHistory.capture(address, paintedPoint(), seated, icon.scale, labelItem.font.pixelSize * labelItem.scale) }
    function recordRest() { if (seated && address && !running) motionHistory.rest(address, paintedPoint()) }
    function arrive() {
      pending = false; const from = motionHistory.origin(address, seated, slotFrom); slotFrom = null
      if (!address || !from) return
      const here = destination()
      if (Math.abs(from.x - here.x) < 1 && Math.abs(from.y - here.y) < 1) return
      leavingSeat = !seated && from.seated; slidingLeftInTray = !seated && !from.seated && from.x > here.x
      holdMs = from.seated === seated && shouldRecenter() ? root.recenterDelayMs : 0
      fromTray = seated && !from.seated
      if (leavingSeat) { rising(); iconGrow = 1 / root.waitingIconScale; labelGrow = root.seatedLabelPx / root.waitingLabelPx }
      else if (fromTray) { iconGrow = from.iconScale; labelGrow = from.labelSize / root.seatedLabelPx }
      start(from.x - here.x, from.y - here.y)
    }
    function relayout(x) {
      if (seated) {
        restRecord.restart()
        if (laidOut && !isNaN(restX) && address && address === restAddress && !running && Math.abs(x - restX) > 1) {
          holdMs = shouldRecenter() ? root.recenterDelayMs : 0; start(offset.x + restX - x, offset.y)
        }
      } else if (!pending && !isNaN(restX) && Math.abs(x - restX) > 1) {
        holdMs = !running && shouldRecenter() ? root.traySwapStaggerMs : 0; slidingLeftInTray = x < restX; shiftX(restX - x)
      }
      restX = x; restAddress = address
    }
    onAddressChanged: {
      if (!seated) return
      if (lastAddress) motionHistory.departure(lastAddress, destination(), icon.scale, labelItem.font.pixelSize * labelItem.scale, labelItem.text)
      lastAddress = address; slotFrom = address ? motionHistory.seatedOrigin(address) : null; restRecord.restart()
      if (address) { pending = true; glideStart.restart() }
    }
    Timer { id: glideStart; interval: 0; onTriggered: motion.arrive() }
    Timer { id: restRecord; interval: 0; onTriggered: motion.recordRest() }
    Timer { id: layoutDone; interval: 0; onTriggered: { motion.laidOut = true; motion.recordRest() } }
    Component.onCompleted: { if (seated) layoutDone.start(); else glideStart.start() }
    function start(dx, dy) { offset.x = dx; offset.y = dy; horizontal.restart(); settle.restart() }
    function shiftX(dx) { offset.x += dx; horizontal.restart() }
    Translate { id: offset }
    SequentialAnimation {
      id: horizontal; onFinished: if (!settle.running) motion.recordRest()
      PauseAnimation { duration: motion.holdMs }
      NumberAnimation {
        target: offset; property: "x"; to: 0
        duration: motion.slidingLeftInTray ? root.traySwapMoveMs : motion.leavingSeat ? root.riseHorizontalMs : root.moveMs
        easing: motion.slidingLeftInTray ? { type: Easing.InOutCirc }
          : motion.leavingSeat ? { type: Easing.BezierSpline, bezierCurve: root.riseHorizontalCurve } : { type: Easing.OutCubic }
      }
    }
    SequentialAnimation {
      id: settle; onFinished: if (!horizontal.running) motion.recordRest()
      PauseAnimation { duration: motion.holdMs }
      ParallelAnimation {
        NumberAnimation { target: offset; property: "y"; to: 0; duration: root.moveMs; easing.type: motion.easing }
        NumberAnimation { target: motion; property: "iconGrow"; to: 1; duration: root.moveMs; easing.type: motion.easing }
        NumberAnimation { target: motion; property: "labelGrow"; to: 1; duration: root.moveMs; easing.type: motion.easing }
      }
    }
  }

  component Occupant: Item {
    id: person; required property SeatChannel channel
    property string label; property bool phone; property bool onAcl; property int deviceIndex; property string address
    readonly property real iconWidth: device.width
    readonly property bool lit: Model.seatDeviceLit({ address: person.address, onAcl: person.onAcl }, person.channel.layout, person.channel.ownsAudio)
    readonly property real labelWidth: name.implicitWidth
    readonly property real labelGap: person.channel.padH * person.channel.padFlat - person.channel.iconOverlap - name.implicitHeight / 2
    readonly property string shown: visible ? Model.normalizeAddress(address) : ""
    readonly property real glideX: motion.shift.x; readonly property real glideY: motion.shift.y
    opacity: motion.pending ? 0 : 1; readonly property bool arriving: motion.arriving
    onXChanged: motion.relayout(x); transform: motion.shift
    Glide { id: motion; icon: device; labelItem: name; address: person.shown; seated: true; shouldRecenter: function () { return !person.channel.occupantTwo && !person.channel.pairIncoming } }
    width: iconWidth; height: iconSlot.height + labelGap + name.implicitHeight
    Item {
      id: iconSlot; width: person.iconWidth; height: person.channel.stackChipH
      DeviceIcon {
        id: device; objectName: "device" + person.channel.title + person.deviceIndex
        level: !person.onAcl ? 0 : person.lit ? 2 : 1; playing: root.audioPlaying
        anchors { horizontalCenter: parent.horizontalCenter; bottom: parent.bottom }
        scale: motion.iconGrow; transformOrigin: Item.Bottom; phone: person.phone
        lineColor: person.onAcl ? person.channel.ink : person.channel.dimColor; screenFill: person.channel.screenFill
      }
    }
    Text {
      id: name; objectName: "name" + person.channel.title + person.deviceIndex
      anchors { horizontalCenter: iconSlot.horizontalCenter; top: iconSlot.bottom; topMargin: person.labelGap }
      text: person.label; color: person.onAcl ? person.channel.ink : person.channel.dimColor
      opacity: person.onAcl ? (device.level >= 2 ? 1 : device.level === 1 ? 0.75 : 0.5) : 1
      font { family: person.channel.fontFamily; pixelSize: root.seatedLabelPx }
      scale: motion.labelGrow; transformOrigin: Item.Top
    }
  }
}
