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
  property var appleDevices: presentationSeats.apple; property var omarchyDevices: presentationSeats.omarchy
  property var availableOmarchy: presentation ? presentation.availableOmarchy : []
  property bool connectedToOmarchy: presentation ? presentation.connectedToOmarchy : false; property bool audioPlaying: presentation ? presentation.audioPlaying : false
  readonly property bool rememberedAppleTray: !!(presentation && (presentation.appleSeatUnknown || presentation.appleTrayRemembered))
  property bool appleOwnsAudio: presentation ? presentation.appleOwnsAudio : false; property bool omarchyOwnsAudio: presentation ? presentation.omarchyOwnsAudio : false
  property string activeDeviceAddress: presentation ? presentation.audioDeviceAddress : ""; property string localAddress: ""
  property var savedOrders: ({}); signal orderDrawn(string seatName, string slot, var keys)
  function norm(d) { return Model.normalizeAddress(typeof d === "string" ? d : d && d.address || "") }
  function restoredOrder(saved, keys) { return saved && saved.length === 2 && keys.length === 2 && keys.every(function (k) { return saved.indexOf(k) >= 0 }) ? saved.slice() : null }
  function sameOrder(a, b) { return !!a && !!b && a.length === b.length && a.every(function (k, i) { return b[i] === k }) }

  property color foreground: "#e6e6e6"; property color accent: "#7aa2f7"; property color dim: "#888888"; property color screenFill: "#1a1a1e"
  property string fontFamily: ""; property string podsVariant: "buds"; property var headsetWorn: null; property var nearbyAccessory: null
  property string primaryAccessoryAddress: ""; property string presentedPrimaryAddress: ""; property var presentedPrimaryPose: null
  property string accessoryPhase: "idle"; property real accessoryProgress: 1
  readonly property real promotionProgress: accessoryPhase === "promoting" ? accessoryProgress : 1
  property real promotionSourceX: 0; property real promotionSourceY: 0; property real promotionSourceSize: 0

  function primaryPose() { return { variant: podsVariant, worn: headsetWorn, caseState: caseState, pairing: pairingMode } }
  function canAnimateAccessories() { return root.visible && root.animatePlacement && Motion.duration(Style, 1) > 0 }
  function startAccessoryPhase(phase) { accessoryMotion.stop(); accessoryPhase = phase; accessoryProgress = 0; accessoryMotion.start() }
  function settleAccessoryArtwork() {
    accessoryMotion.stop(); accessoryPhase = "idle"; accessoryProgress = 1
    presentedPrimaryAddress = primaryAccessoryAddress; presentedPrimaryPose = primaryPose()
    secondaryAccessory.present(root.nearbyAccessory, false); secondaryAccessory.settle()
  }
  function scheduleArtworkReconcile() { Qt.callLater(reconcileAccessoryArtwork) }
  onPrimaryAccessoryAddressChanged: scheduleArtworkReconcile(); onPodsVariantChanged: scheduleArtworkReconcile()
  onHeadsetWornChanged: scheduleArtworkReconcile(); onCaseStateChanged: scheduleArtworkReconcile(); onPairingModeChanged: scheduleArtworkReconcile()
  function reconcileAccessoryArtwork() {
    if (accessoryPhase === "receding") { if (!canAnimateAccessories() || primaryAccessoryAddress === presentedPrimaryAddress) settleAccessoryArtwork(); return }
    if (primaryAccessoryAddress !== presentedPrimaryAddress) {
      if (accessoryPhase === "promoting") { settleAccessoryArtwork(); return }
      if (presentedPrimaryAddress && presentedPrimaryPose && canAnimateAccessories()) { slideIn.stop(); startAccessoryPhase("receding"); return }
      applyAccessorySelection(canAnimateAccessories()); return
    }
    presentedPrimaryPose = primaryPose(); secondaryAccessory.present(root.nearbyAccessory, secondaryAccessory.initialized && canAnimateAccessories())
  }
  function applyAccessorySelection(animate) {
    var prev = secondaryAccessory.displayedAccessory
    var promoted = animate && primaryAccessoryAddress !== "" && prev && prev.address === primaryAccessoryAddress && secondaryAccessory.visible
    if (promoted) { promotionSourceX = secondaryAccessory.x + secondaryAccessory.width / 2; promotionSourceY = secondaryAccessory.y + secondaryAccessory.height / 2; promotionSourceSize = secondaryAccessory.width * 0.9; secondaryAccessory.displayedAccessory = null }
    presentedPrimaryAddress = primaryAccessoryAddress; presentedPrimaryPose = primaryPose()
    if (promoted) startAccessoryPhase("promoting"); else { accessoryPhase = "idle"; accessoryProgress = 1 }
    secondaryAccessory.present(root.nearbyAccessory, animate)
  }
  NumberAnimation {
    id: accessoryMotion; target: root; property: "accessoryProgress"; from: 0; to: 1
    duration: Motion.duration(Style, root.accessoryPhase === "receding" ? 200 : 280); easing.type: Easing.OutCubic
    onFinished: { if (root.accessoryPhase === "receding") root.applyAccessorySelection(root.canAnimateAccessories()); else { root.accessoryPhase = "idle"; root.accessoryProgress = 1 } }
  }

  property string caseState: ""; property bool animatePlacement: true; property bool pairingMode: false
  property int leftBatteryLevel: -1; property int rightBatteryLevel: -1; property int caseBatteryLevel: -1; property int headsetBatteryLevel: -1
  property bool headsetCharging: false; property color lowBatteryColor: "#f7768e"
  readonly property bool caseNeedsDockedBud: leftBatteryLevel >= 0 && rightBatteryLevel >= 0 && caseBatteryLevel < 0
  readonly property bool showBattery: podsVariant === "max" ? headsetBatteryLevel >= 0 : leftBatteryLevel >= 0 || rightBatteryLevel >= 0 || caseBatteryLevel >= 0
  property bool connectionSpinVisible: false; property bool connectionComplete: false
  readonly property string attemptKind: presentation && presentation.attempt ? presentation.attempt.kind : "none"
  property int connectorPhase: 0; property real connectorOpacity: 0; property real connectionProgress: 0
  readonly property bool connectionAnimating: connectorPhase !== 0
  readonly property bool attemptActive: connectionAnimating || attemptKind === "connecting" || attemptKind === "reconnecting"
  property bool attemptQuiet: false; property bool reconnectBusy: false; property bool reconnectEnabled: true; property bool fleetWaitingForKeyring: false; property bool fleetRevalidating: false; property bool fleetEnrolled: false; property var fleetLegacyMembers: []; property bool pairingRequired: false
  signal enrollClicked(string address, string name, bool peerEnrolled); signal reconnectClicked; signal appleClicked; signal omarchyClicked
  function activateApple() {
    if (root.reconnectBusy || root.rememberedAppleTray || root.pairingRequired) return
    if (appleSeat.actionLabel) { if (appleSeat.actionEnabled) { appleSeat.holdTray(); root.reconnectClicked() } }
    else if (root.connectedToOmarchy) root.appleClicked()
  }

  readonly property int budsSize: buds.usesPixelArt ? 128 : 56
  readonly property real artworkY: Math.round(root.linkY + root.captionGap + 8)
  readonly property real revealedConnectorEndY: buds.y + buds.revealedConnectorTop(root.budsSize, root.artworkY - buds.y)
  readonly property int moveMs: 450
  readonly property bool showEnrollment: !root.fleetWaitingForKeyring && !root.fleetRevalidating && availableOmarchy.some(function (d) { return d.discovered === true })
  readonly property int seatsHeight: Math.ceil(Math.max(120, appleSeat.waitingClearance, omarchySeat.waitingClearance))
  property real captionGap: 12
  readonly property real linkY: Math.max(appleSeat.titleBottom, omarchySeat.titleBottom) + root.captionGap
  readonly property real artworkBottom: root.showBattery ? batteryRow.y + batteryRow.height : buds.y + buds.height
  implicitHeight: artworkBottom + captionGap

  QtObject {
    id: motionHistory
    property var placements: ({}); property var seatedSpots: ({}); property var departedAt: ({}); property int departures: 0
    function capture(addr, pt, seated, iconScale, labelSize, connectingPulse) { if (addr) placements[addr] = { x: pt.x, y: pt.y, seated: seated, iconScale: iconScale, labelSize: labelSize, connectingPulse: connectingPulse === undefined ? -1 : connectingPulse, at: Date.now() } }
    function departure(addr, pt, iconScale, labelSize) {
      if (!addr) return
      var now = Date.now()
      seatedSpots[addr] = { x: pt.x, y: pt.y, seated: true, leftAt: now }
      capture(addr, pt, true, iconScale, labelSize)
      departedAt[addr] = now; ++departures
    }
    function rest(addr, pt) { if (addr) seatedSpots[addr] = { x: pt.x, y: pt.y, seated: true } }
    function seatedOrigin(addr) { const r = seatedSpots[addr]; return r && (!r.leftAt || Date.now() - r.leftAt < 1000) ? r : null }
    function origin(addr, seated, slotFrom) {
      const saved = placements[addr], placed = saved && Date.now() - saved.at < 1000 ? saved : null
      return seated ? (placed && !placed.seated ? placed : slotFrom || placed) : placed
    }
  }

  SeatChannel {
    id: appleSeat; objectName: "appleSeat"; title: "Apple"; orderName: "apple"; waitingUnconfirmed: root.rememberedAppleTray
    unknownConnected: !!(root.presentation && root.presentation.appleElsewhere)
    unknownPlaying: !!(root.presentation && root.presentation.appleElsewherePlaying)
    connecting: root.reconnectBusy && !root.rememberedAppleTray && !appleSeat.occupant
    layout: Model.appleSeat(root.appleDevices, root.presentation ? root.presentation.availableApple : [], root.activeDeviceAddress,
      { busy: root.reconnectBusy, connected: root.connectedToOmarchy, enabled: root.reconnectEnabled }, root.presentation ? root.presentation.appleTrayAvailable : true, root.rememberedAppleTray)
    ownsAudio: root.appleOwnsAudio; clickSuspended: root.reconnectBusy || root.pairingRequired
    width: parent.width * 0.46; height: root.seatsHeight; x: 0; onClicked: root.activateApple()
  }
  SeatChannel {
    id: omarchySeat; objectName: "omarchySeat"; title: "Omarchy"; orderName: "omarchy"
    allowPairHold: !(root.appleDevices || []).some(function (d) { return d.onAcl === true })
    incomingAddress: root.presentation && root.presentation.incomingOmarchyAddress ? root.presentation.incomingOmarchyAddress : ""
    statusText: root.presentation ? root.presentation.omarchyTransitionLabel : ""; switching: root.attemptKind === "switching"; connecting: root.attemptActive
    layout: Model.omarchySeat(root.omarchyDevices, root.availableOmarchy, root.activeDeviceAddress, root.connectedToOmarchy,
      !!(root.presentation && root.presentation.linuxHeld), !!(root.presentation && root.presentation.viewOwnershipUnknown))
    ownsAudio: root.omarchyOwnsAudio; reconnectSeatGuard: true; clickSuspended: root.reconnectBusy || root.pairingRequired
    width: parent.width * 0.46; height: root.seatsHeight; x: parent.width - width; onClicked: root.omarchyClicked()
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
    y: root.artworkY + (usesMeshCase ? -4 : 0); anchors.horizontalCenter: parent.horizontalCenter
    layer.enabled: root.accessoryPhase !== "idle"; layer.smooth: true; layer.mipmap: true
    opacity: root.accessoryPhase === "receding" ? 1 - root.accessoryProgress : 0.65 + 0.35 * root.promotionProgress
    scale: root.accessoryPhase === "receding" ? 1 - 0.85 * root.accessoryProgress : root.promotionProgress + (1 - root.promotionProgress) * root.promotionSourceSize / width
    transform: Translate { x: (root.promotionSourceX - buds.x - buds.width / 2) * (1 - root.promotionProgress); y: (root.promotionSourceY - buds.y - buds.height / 2) * (1 - root.promotionProgress) }
  }

  Item {
    id: secondaryAccessory; objectName: "nearbyAccessoryArtwork"
    property var displayedAccessory: null; property bool initialized: false; property real entrance: 1
    function present(acc, animate) {
      if (!acc) return
      var entering = !displayedAccessory || displayedAccessory.address !== acc.address || opacity === 0
      displayedAccessory = acc; if (!entering) return
      slideIn.stop(); if (animate) slideIn.start(); else entrance = 1
    }
    function settle() { slideIn.stop(); entrance = 1 }
    Connections {
      target: root
      function onNearbyAccessoryChanged() { root.scheduleArtworkReconcile() }
      function onVisibleChanged() { if (!root.visible) root.settleAccessoryArtwork() }
      function onAnimatePlacementChanged() { if (!root.animatePlacement) root.settleAccessoryArtwork() }
    }
    Component.onCompleted: { present(root.nearbyAccessory, false); initialized = true }
    width: Math.min(96, Math.max(0, buds.x - 24)); height: width
    x: Math.round(-width + entrance * ((buds.x - width) / 2 + width)); y: Math.round(root.artworkY + (root.budsSize - height) / 2)
    opacity: (root.accessoryPhase === "receding" ? displayedAccessory !== null : !!root.nearbyAccessory) ? 0.65 : 0
    visible: displayedAccessory !== null && opacity > 0 && width > 0
    Behavior on opacity { NumberAnimation { duration: Motion.duration(Style, 180); easing.type: Easing.OutCubic } }
    NumberAnimation { id: slideIn; target: secondaryAccessory; property: "entrance"; from: 0; to: 1; duration: Motion.duration(Style, 260); easing.type: Easing.OutCubic }
    MeshArtwork {
      id: secondaryCaseMesh; objectName: "nearbyCaseMesh"; visible: !secondaryAccessory.displayedAccessory || !secondaryAccessory.displayedAccessory.isHeadset
      brightLidEdge: true; animatePodLifts: root.animatePlacement && Motion.duration(Style, 1) > 0; anchors.centerIn: parent; width: parent.width * 0.9; height: parent.height * 0.9
      foregroundColor: root.foreground; backgroundColor: root.screenFill; caseState: secondaryAccessory.displayedAccessory ? secondaryAccessory.displayedAccessory.caseState : "closed"
    }
    MaxArtwork {
      id: secondaryMaxMesh; objectName: "nearbyMaxArtwork"; visible: !!secondaryAccessory.displayedAccessory && secondaryAccessory.displayedAccessory.isHeadset === true
      anchors.centerIn: parent; width: parent.width * 0.9; height: parent.height * 0.9; foregroundColor: root.foreground; backgroundColor: root.screenFill
      rest: secondaryAccessory.displayedAccessory && secondaryAccessory.displayedAccessory.headsetWorn === true ? 0 : 1; poseDuration: Motion.duration(Style, 240)
    }
    Text {
      objectName: "nearbyAccessoryLabel"
      y: (secondaryAccessory.displayedAccessory && secondaryAccessory.displayedAccessory.isHeadset ? secondaryMaxMesh.y + secondaryMaxMesh.height : secondaryCaseMesh.y + secondaryCaseMesh.caseBottom) + 4
      width: parent.width; text: secondaryAccessory.displayedAccessory ? secondaryAccessory.displayedAccessory.label : ""; textFormat: Text.PlainText
      horizontalAlignment: Text.AlignHCenter; elide: Text.ElideRight; font { family: root.fontFamily; pixelSize: Style.font.caption } color: root.foreground
    }
  }

  Row {
    id: batteryRow; objectName: "podBatteryIndicators"; opacity: root.accessoryPhase === "receding" ? 0 : root.promotionProgress; visible: root.showBattery
    anchors.horizontalCenter: buds.horizontalCenter; y: root.artworkY + root.budsSize + 4; spacing: 16
    BatteryIndicator { objectName: "leftBatteryIndicator"; visible: root.podsVariant !== "max"; width: (Math.max(128, root.budsSize) - 16) / 2; height: implicitHeight; label: "L"; level: root.leftBatteryLevel; foreground: root.foreground; lowColor: root.lowBatteryColor; fontFamily: root.fontFamily }
    BatteryIndicator { objectName: "rightBatteryIndicator"; visible: root.podsVariant !== "max"; width: (Math.max(128, root.budsSize) - 16) / 2; height: implicitHeight; label: "R"; level: root.rightBatteryLevel; foreground: root.foreground; lowColor: root.lowBatteryColor; fontFamily: root.fontFamily }
    BatteryIndicator { objectName: "headsetBatteryIndicator"; visible: root.podsVariant === "max"; height: implicitHeight; width: implicitWidth; level: root.headsetBatteryLevel; charging: root.headsetCharging; foreground: root.foreground; lowColor: root.lowBatteryColor; fontFamily: root.fontFamily }
  }
  Column {
    id: caseBattery; objectName: "caseBatteryIndicator"; opacity: root.accessoryPhase === "receding" ? 0 : root.promotionProgress; visible: root.showBattery && root.podsVariant !== "max"
    x: buds.x + buds.width / 2 + Math.max(128, root.budsSize) / 2 + 27; y: (root.artworkY + root.artworkBottom - height) / 2; width: 64; spacing: 8
    Item {
      anchors.horizontalCenter: parent.horizontalCenter; width: 32; height: 28
      Rectangle {
        anchors.centerIn: parent; width: 32; height: 24; radius: 7; color: "transparent"; border { color: root.dim; width: 1.25 }
        Rectangle { x: 1; y: 8; width: 30; height: 1; color: root.dim }
        Rectangle { anchors.horizontalCenter: parent.horizontalCenter; y: 13; width: 2; height: 2; radius: 1; color: root.dim }
      }
    }
    BatteryIndicator { objectName: "caseBatteryLevel"; anchors.horizontalCenter: parent.horizontalCenter; width: implicitWidth; height: implicitHeight; label: "CASE"; level: root.caseBatteryLevel; unknownCaption: root.caseNeedsDockedBud ? "Dock a bud" : ""; foreground: root.foreground; lowColor: root.lowBatteryColor; fontFamily: root.fontFamily }
  }
  Rectangle { visible: caseBattery.visible; x: caseBattery.x - 12; y: caseBattery.y; width: 1; height: caseBattery.height; color: Qt.alpha(root.foreground, 0.25) }

  Shape {
    objectName: "connectionTrace"; anchors.fill: parent; preferredRendererType: Shape.CurveRenderer; visible: root.connectionAnimating; opacity: root.connectorOpacity
    ShapePath {
      strokeColor: root.foreground; strokeWidth: 1.25; capStyle: ShapePath.RoundCap; fillColor: "transparent"
      trim.end: root.connectionProgress; startX: omarchyLink.wireX; startY: root.revealedConnectorEndY
      PathLine { x: omarchyLink.wireX; y: root.linkY + 8 }
      PathQuad { x: omarchyLink.wireX + 8; y: root.linkY; controlX: omarchyLink.wireX; controlY: root.linkY }
      PathLine { x: omarchySeat.titleCenterX - 8; y: root.linkY }
      PathQuad { x: omarchySeat.titleCenterX; y: root.linkY - 8; controlX: omarchySeat.titleCenterX; controlY: root.linkY }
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
  onConnectionSpinVisibleChanged: Qt.callLater(reconcileAttempt); onConnectionCompleteChanged: Qt.callLater(reconcileAttempt); onAttemptKindChanged: Qt.callLater(reconcileAttempt)
  Component.onCompleted: { presentedPrimaryAddress = primaryAccessoryAddress; presentedPrimaryPose = primaryPose(); reconcileAttempt() }
  NumberAnimation { id: drawing; target: root; property: "connectionProgress"; from: 0; to: 1; duration: 8000; easing.type: Easing.InOutQuad }
  SequentialAnimation {
    id: finishing; onFinished: root.connectorPhase = 0
    NumberAnimation { target: root; property: "connectionProgress"; to: 1; duration: root.moveMs; easing.type: Easing.OutCubic }
    PauseAnimation { duration: 200 }
    NumberAnimation { target: root; property: "connectorOpacity"; to: 0; duration: 200 }
  }

  component SeatLink: Shape {
    id: branch; required property Item seat; required property real towardCenter; property bool connecting: false
    readonly property bool solid: connecting || seat.connectorConnected; readonly property real wireX: root.width / 2 - towardCenter * 5
    anchors.fill: parent; preferredRendererType: Shape.CurveRenderer
    ShapePath {
      strokeColor: branch.seat.paint(branch.connecting ? 0.25 : branch.seat.connectorConnected && !branch.seat.drawnConnected ? 0.5 : branch.seat.linkOpacity)
      strokeWidth: branch.solid ? 1.25 : branch.seat.linkWidth; strokeStyle: branch.solid ? ShapePath.SolidLine : ShapePath.DashLine
      dashPattern: [3, 4]; capStyle: ShapePath.RoundCap; fillColor: "transparent"; startX: branch.seat.titleCenterX; startY: branch.seat.titleBottom
      PathLine { x: branch.seat.titleCenterX; y: root.linkY - 8 }
      PathQuad { x: branch.seat.titleCenterX + branch.towardCenter * 8; y: root.linkY; controlX: branch.seat.titleCenterX; controlY: root.linkY }
      PathLine { x: branch.wireX - branch.towardCenter * 8; y: root.linkY }
      PathQuad { x: branch.wireX; y: root.linkY + 8; controlX: branch.wireX; controlY: root.linkY }
      PathLine { x: branch.wireX; y: root.revealedConnectorEndY }
    }
  }

  component SeatChannel: Item {
    id: seat
    required property var layout; property string orderName: ""
    readonly property var savedOrder: root.savedOrders && root.savedOrders[orderName] || ({})
    readonly property string actionLabel: layout.actionLabel; readonly property bool actionEnabled: layout.actionEnabled
    readonly property bool showWaiting: layout.showWaiting; readonly property bool linkConnected: layout.linkConnected
    property bool unknownConnected: false; property bool unknownPlaying: false
    property string unknownPhase: "idle" // "idle" | "holding" | "shown" | "morphing"
    property double unknownShownAt: 0
    property bool unknownMorphPlaying: false
    property real morphProgress: 1
    readonly property bool unknownActive: unknownConnected && !occupant
    readonly property bool unknownStable: unknownPhase === "shown"
    readonly property bool unknownMorphing: unknownPhase === "morphing"
    readonly property bool unknownShown: unknownPhase === "shown" && !occupant
    function resetUnknown() {
      unknownHold.stop(); unknownMorphAnim.stop()
      unknownPhase = "idle"; unknownShownAt = 0; unknownMorphPlaying = false; morphProgress = 1
    }
    onUnknownPhaseChanged: {
      if (unknownPhase === "shown") { unknownShownAt = Date.now(); unknownMorphPlaying = unknownPlaying }
      else if (unknownPhase === "idle" && unknownShownAt > 0) unknownShownAt = Date.now()
    }
    onUnknownPlayingChanged: if (unknownShown) unknownMorphPlaying = unknownPlaying
    Timer { id: unknownHold; interval: 1500; onTriggered: if (seat.unknownPhase === "holding" && seat.unknownActive) seat.unknownPhase = "shown" }
    NumberAnimation {
      id: unknownMorphAnim; target: seat; property: "morphProgress"; from: 0; to: 1; duration: 320; easing.type: Easing.OutCubic
      onFinished: { seat.unknownPhase = "idle"; seat.unknownMorphPlaying = false }
    }
    onUnknownActiveChanged: {
      if (unknownActive) {
        if (unknownPhase === "idle") { unknownPhase = "holding"; unknownHold.restart() }
      } else {
        unknownHold.stop()
        if (unknownPhase === "holding" || unknownPhase === "shown") unknownPhase = "idle"
      }
    }
    Connections { target: root; function onPrimaryAccessoryAddressChanged() { seat.resetUnknown() } }
    readonly property bool effectiveConnected: linkConnected || (unknownStable && !occupant)
    readonly property bool arriving: firstPerson.arriving || secondPerson.arriving
    property bool drawnConnected: false; property bool switching: false; property bool connecting: false
    readonly property bool connectorConnected: drawnConnected || switching || connecting || (effectiveConnected && arriving)
    Component.onCompleted: {
      drawnConnected = effectiveConnected
      if (seated && seated.length === 2) lastPairOrder = seated.map(root.norm)
      else if (rawSeated && rawSeated.length === 1 && !rawSeated[0].standIn) soloOccupant = root.norm(rawSeated[0])
      syncSlots()
    }
    function holdTray() { waitingStack.captureHold() }
    function syncDrawn() { if (effectiveConnected && !arriving) drawnConnected = true }
    onEffectiveConnectedChanged: { if (!effectiveConnected) drawnConnected = false; else Qt.callLater(syncDrawn) }
    onArrivingChanged: Qt.callLater(syncDrawn)
    property bool ownsAudio: false; property string title: ""; property string statusText: ""
    property bool waitingUnconfirmed: false
    property bool reconnectSeatGuard: false; property bool clickSuspended: false; signal clicked
    readonly property string linkState: !drawnConnected ? "disconnected" : (ownsAudio || (unknownStable && unknownPlaying && !occupant)) ? "claimed" : "connected"
    readonly property real linkOpacity: linkState === "claimed" ? 1 : drawnConnected ? 0.5 : 0.25
    readonly property real linkWidth: drawnConnected ? 1.25 : 1; readonly property real ellipseOpacity: drawnConnected ? 0.3 : linkOpacity
    function paint(f) { return Qt.rgba(root.screenFill.r + (root.foreground.r - root.screenFill.r) * f, root.screenFill.g + (root.foreground.g - root.screenFill.g) * f, root.screenFill.b + (root.foreground.b - root.screenFill.b) * f, 1) }
    readonly property color ellipsePaint: paint(ellipseOpacity); readonly property real titleCenterX: x + width / 2
    readonly property var devices: layout.devices; readonly property var waiting: layout.waiting

    readonly property real padW: width * 0.94; readonly property int padH: 72; readonly property real padRy: padH * 0.36
    readonly property real padY: height - 16 - padH / 2 - padRy
    property var pairHold: ({ pair: [], emptied: false }); property bool reconnectEmptied: false
    onDevicesChanged: { pairHold = Model.seatPairHold(pairHold, devices, root.reconnectBusy); if (devices.length === 2) reconnectEmptied = false; else if (root.reconnectBusy && pairHold.emptied) reconnectEmptied = true }
    Connections { target: root; function onReconnectBusyChanged() { if (!root.reconnectBusy) seat.reconnectEmptied = false } }
    readonly property var rawSeated: {
      const list = Model.seatedDevices(devices, pairHold, root.reconnectBusy)
      return reconnectSeatGuard && root.reconnectBusy && reconnectEmptied ? list.filter(function (d) { return root.norm(d) === root.norm(root.localAddress) }) : list
    }
    property bool allowPairHold: false
    property string incomingAddress: ""
    readonly property string activeAddress: layout.audioDeviceAddress
    property string soloOccupant: ""
    property var lastPairOrder: []
    property bool holdingRightSlot: false
    property string heldRightKey: ""
    property string holdPeerLabel: ""
    Timer { id: pairHoldRightTimer; interval: 12000; onTriggered: if (!seat.pairIncoming) seat.clearRightHold() }
    function holdRightSlotFor(key, label, ms) {
      heldRightKey = key
      if (label) holdPeerLabel = label
      holdingRightSlot = true
      pairHoldRightTimer.interval = ms
      pairHoldRightTimer.restart()
    }
    function clearRightHold() { pairHoldRightTimer.stop(); holdingRightSlot = false; heldRightKey = ""; holdPeerLabel = "" }
    readonly property var seated: {
      const list = rawSeated || []
      return list.length === 2 ? Model.orderSeatedPair(list, activeAddress, soloOccupant, lastPairOrder) : list
    }
    property string slotZeroKey: ""
    property string slotOneKey: ""
    function syncSlots() {
      const list = seated || []
      const keys = list.map(root.norm)
      if (keys.length === 0) { slotZeroKey = ""; slotOneKey = ""; return }
      if (keys.length === 1) {
        const k = keys[0]
        if (slotOneKey === k) slotZeroKey = ""
        else { slotZeroKey = k; slotOneKey = "" }
        return
      }
      const k0 = keys[0], k1 = keys[1]
      const z0 = slotZeroKey === k0, z1 = slotZeroKey === k1
      const o0 = slotOneKey === k0, o1 = slotOneKey === k1
      if ((z0 && o1) || (z1 && o0)) return
      if (z0) { slotOneKey = k1; return }
      if (z1) { slotOneKey = k0; return }
      if (o0) { slotZeroKey = k1; return }
      if (o1) { slotZeroKey = k0; return }
      slotZeroKey = k0; slotOneKey = k1
    }
    onSeatedChanged: syncSlots()
    function slotInfo(key, fallbackLabel) {
      const list = seated || []
      if (key) {
        for (var i = 0; i < list.length; ++i) {
          if (root.norm(list[i]) === key) {
            const d = list[i], lbl = String(d.label || "")
            return { device: d, visualIndex: i, label: lbl, phone: Model.isPhone(lbl), onAcl: d.onAcl !== false, address: d.address || "" }
          }
        }
      }
      const fb = fallbackLabel || ""
      return { device: null, visualIndex: -1, label: fb, phone: Model.isPhone(fb), onAcl: false, address: "" }
    }
    readonly property string holdFallbackLabel: seat.incomingDevice ? String(seat.incomingDevice.label || "") : seat.holdPeerLabel
    readonly property var slotZero: slotInfo(slotZeroKey, slotZeroKey === "" && slotOneKey !== "" ? holdFallbackLabel : "")
    readonly property var slotOne: slotInfo(slotOneKey, slotOneKey === "" && slotZeroKey !== "" ? holdFallbackLabel : "")
    function slotX(visualIndex, iconWidth) {
      if (seat.occupantTwo) {
        return visualIndex === 1
          ? iconStack.width / 2 + iconStack.centerDistance / 2 - iconWidth / 2
          : iconStack.width / 2 - iconStack.centerDistance / 2 - iconWidth / 2
      }
      return seat.holdRight
        ? iconStack.width / 2 + iconStack.centerDistance / 2 - iconWidth / 2
        : (iconStack.width - iconWidth) / 2
    }
    onLastPairOrderChanged: if (orderName && !root.sameOrder(lastPairOrder, savedOrder.pair || [])) root.orderDrawn(orderName, "pair", lastPairOrder.slice())
    function syncSeatedMemory() {
      const list = seated || []
      if (list.length === 2) {
        clearRightHold()
        const keys = list.map(root.norm)
        if (!root.sameOrder(keys, lastPairOrder)) lastPairOrder = keys.slice()
      } else if (list.length === 1 && !list[0].standIn) {
        const key = root.norm(list[0])
        const wasRight = lastPairOrder.length === 2 && lastPairOrder[1] === key
        const departed = wasRight ? lastPairOrder[0] : ""
        soloOccupant = key
        if (lastPairOrder.length === 2 && lastPairOrder.indexOf(key) >= 0) lastPairOrder = []
        if (wasRight && allowPairHold) {
          const candidate = (waiting || []).find(function (d) {
            const k = root.norm(d)
            return k && k !== key && k !== departed && d.discovered !== true
          }) || null
          if (candidate) {
            holdRightSlotFor(key, String(candidate.label || ""), 12000)
          } else {
            clearRightHold()
          }
        } else if (heldRightKey !== key) {
          clearRightHold()
        }
      } else if (list.length === 0) {
        clearRightHold()
        soloOccupant = ""
      }
    }
    onRawSeatedChanged: syncSeatedMemory()
    onActiveAddressChanged: {
      const list = seated || []
      if (list.length === 2) {
        const keys = list.map(root.norm)
        if (!root.sameOrder(keys, lastPairOrder)) lastPairOrder = keys.slice()
      }
    }
    readonly property var occupant: seated && seated.length ? seated[0] : null
    readonly property var occupantTwo: seated && seated.length > 1 ? seated[1] : null
    property string lastOccupantAddress: ""
    onOccupantChanged: {
      if (occupant) {
        const key = root.norm(occupant)
        lastOccupantAddress = key
        const recentlyUnknown = unknownPhase === "shown" || (unknownShownAt > 0 && Date.now() - unknownShownAt < 4000)
        if (!occupant.standIn && recentlyUnknown) {
          unknownHold.stop()
          unknownShownAt = 0
          delete motionHistory.placements[key]
          unknownPhase = "morphing"
          morphProgress = 0
          unknownMorphAnim.restart()
        } else {
          unknownShownAt = 0
        }
      } else if (unknownMorphing) {
        resetUnknown()
      }
    }
    readonly property var incomingDevice: {
      if (!waiting || !waiting.length) return null
      const target = root.norm(incomingAddress)
      if (target) return waiting.find(function (d) { return root.norm(d) === target }) || null
      if (!switching && !connecting) return null
      const occ = root.norm(occupant), local = root.norm(root.localAddress)
      return (local && local !== occ && waiting.find(function (d) { return root.norm(d) === local })) || null
    }
    readonly property bool pairIncoming: allowPairHold && (switching || connecting) && !occupantTwo && !!occupant && !!incomingDevice && root.norm(incomingDevice) !== root.norm(occupant)
    onPairIncomingChanged: {
      if (pairIncoming) holdRightSlotFor(root.norm(occupant), String(incomingDevice.label || ""), 12000)
      else if (holdingRightSlot && allowPairHold && !occupantTwo && !!occupant && root.norm(occupant) === heldRightKey) holdRightSlotFor(heldRightKey, holdPeerLabel, 6000)
    }
    readonly property bool holdRight: pairIncoming || (holdingRightSlot && allowPairHold && !occupantTwo && !!occupant && root.norm(occupant) === heldRightKey)
    readonly property string occupantLabel: occupant ? String(occupant.label) : "Empty"
    readonly property string occupantTwoLabel: occupantTwo ? String(occupantTwo.label) : ""
    readonly property bool occupantOnAcl: occupant ? occupant.onAcl !== false : false
    readonly property bool hasWaitingDevice: showWaiting && !!(waiting && waiting.length && String(waiting[0].label || ""))
    readonly property real ellipseRadiusX: padW * 0.48; readonly property real ellipseCenter: padY + padH / 2
    readonly property real ellipseTop: ellipseCenter - padRy; readonly property real ellipseBottom: ellipseCenter + padRy
    readonly property real titleBottom: seatTitle.y + seatTitle.height; readonly property real titleTop: seatTitle.y
    readonly property real trayHeight: 32.5 * 0.75 + 6 + Math.ceil(trayLabel.height) + (root.showEnrollment ? 26 : 0)
    readonly property real waitingClearance: 16 + 2 * padRy + (32.5 - 14) + 10 + trayHeight
    readonly property real stackChipH: Model.isPhone(occupantLabel) || Model.isPhone(occupantTwoLabel) ? 32.5 : 22.5
    readonly property color ink: drawnConnected ? root.foreground : root.dim
    FontMetrics { id: trayLabel; font.family: root.fontFamily; font.pixelSize: 9 }

    Item {
      id: waitingStack; parent: seat.parent; z: 2
      readonly property bool requested: seat.hasWaitingDevice || (holdingTray && heldDevices.length > 0)
      property var heldDevices: []; property bool trayHeld: false; readonly property bool holdingTray: trayHeld || root.reconnectBusy
      function captureHold() { trayHeld = true; var held = []; for (var i = 0; i < waitingModel.count; ++i) held.push(waitingModel.get(i).device); heldDevices = held; holdExpiry.restart(); syncDevices() }
      function clearHold() { trayHeld = false; heldDevices = []; syncDevices() }
      Timer { id: holdExpiry; interval: 30000; onTriggered: if (!root.reconnectBusy) waitingStack.clearHold() }
      Connections { target: root; function onReconnectBusyChanged() { if (root.reconnectBusy) waitingStack.captureHold(); else waitingStack.clearHold() } }
      readonly property var shown: {
        motionHistory.departures
        let base = Model.trayDevices(seat.waiting, motionHistory.departedAt)
        if (holdingTray) {
          const seated = {}; seat.seated.forEach(function (d) { seated[root.norm(d)] = true })
          const extras = []
          heldDevices.forEach(function (d) {
            const key = root.norm(d)
            if (!seated[key] && !base.some(function (x) { return root.norm(x) === key }) && !extras.some(function (x) { return root.norm(x) === key })) extras.push(d)
          })
          base = base.concat(extras).slice(0, 2)
        }
        if (base.length === 2 && !(root.norm(base[0]) in motionHistory.departedAt) && !(root.norm(base[1]) in motionHistory.departedAt)) {
          const restored = root.restoredOrder(seat.savedOrder.tray, base.map(root.norm))
          if (restored) base.sort(function (a, b) { return restored.indexOf(root.norm(a)) - restored.indexOf(root.norm(b)) })
        }
        if (base.length === 2 && seat.lastPairOrder.length === 2) {
          const order = {}; seat.lastPairOrder.forEach(function (k, at) { order[k] = at })
          if (root.norm(base[0]) in order && root.norm(base[1]) in order) base.sort(function (a, b) { return order[root.norm(a)] - order[root.norm(b)] })
        }
        return base
      }
      onShownChanged: syncDevices(); Component.onCompleted: syncDevices()
      function syncDevices() {
        const beforeKeys = []; for (var b = 0; b < waitingModel.count; ++b) beforeKeys.push(waitingModel.get(b).key)
        const effective = shown.slice()
        if (holdingTray) {
          const seatedKeys = {}; seat.seated.forEach(function (d) { seatedKeys[root.norm(d)] = true })
          const guard = seat.reconnectSeatGuard && root.reconnectBusy, localKey = root.norm(root.localAddress)
          for (var r = 0; r < waitingModel.count; ++r) {
            const item = waitingModel.get(r)
            if ((guard ? item.key !== localKey || !seatedKeys[item.key] : !seatedKeys[item.key]) && !effective.some(function (d) { return root.norm(d) === item.key })) effective.push(item.device)
          }
        }
        shrank = effective.length < waitingModel.count
        for (var i = waitingModel.count - 1; i >= 0; --i)
          if (!effective.some(function (d) { return root.norm(d) === waitingModel.get(i).key })) { waitingDevices.itemAt(i).recordPlacement(); waitingModel.remove(i) }
        for (var at = 0; at < effective.length; ++at) {
          var device = effective[at], key = root.norm(device), found = -1
          for (var j = at; j < waitingModel.count; ++j) if (waitingModel.get(j).key === key) { found = j; break }
          if (found < 0) waitingModel.insert(at, { key: key, device: device })
          else { if (found !== at) waitingModel.move(found, at, 1); waitingModel.setProperty(at, "device", device) }
        }
        const last = seat.lastOccupantAddress
        const risenPair = seat.lastPairOrder.length === 2 && waitingModel.count === 2 && seat.lastPairOrder.indexOf(waitingModel.get(0).key) >= 0 && seat.lastPairOrder.indexOf(waitingModel.get(1).key) >= 0
        if (!risenPair && last !== "" && beforeKeys.length > 0 && beforeKeys.indexOf(last) < 0 && last !== root.norm(seat.occupant))
          for (var m = 0; m < waitingModel.count; ++m) if (waitingModel.get(m).key === last && m < waitingModel.count - 1) { waitingModel.move(m, waitingModel.count - 1, 1); break }
        if (seat.orderName && waitingModel.count === 2) {
          const drawn = [waitingModel.get(0).key, waitingModel.get(1).key]
          if (!root.sameOrder(drawn, seat.savedOrder.tray)) root.orderDrawn(seat.orderName, "tray", drawn)
        }
      }
      ListModel { id: waitingModel; dynamicRoles: true }
      readonly property real slotWidth: (width - 16) / 2; property bool instant: false; property bool shrank: false
      function revealNow() { instant = true; opacity = 0.85 }
      visible: requested; width: seat.width - 32; height: seat.trayHeight; x: seat.titleCenterX - width / 2; y: seat.ellipseTop - (32.5 - 14) - 10 - height; opacity: 0
      onRequestedChanged: if (!requested) { opacity = 0; instant = false }
      SequentialAnimation { running: waitingStack.requested && !waitingStack.instant; PauseAnimation { duration: 400 } NumberAnimation { target: waitingStack; property: "opacity"; from: 0; to: 0.85; duration: 300; easing.type: Easing.OutCubic } }
      Repeater {
        id: waitingDevices; model: waitingModel
        delegate: Column {
          id: waitingDevice; required property var device; required property int index
          readonly property string label: String(device.label || ""); readonly property bool phone: Model.isPhone(label)
          readonly property string key: root.norm(device); property real entryFade: 1
          readonly property bool connecting: waitingDevice.device.discovered !== true && (seat.connecting || seat.switching)
            && (seat.incomingDevice ? key === root.norm(seat.incomingDevice) : seat.orderName === "apple" && seat.connecting)
          Component.onCompleted: {
            var fresh = false; for (var other in motionHistory.departedAt) if (Date.now() - motionHistory.departedAt[other] < 1000) fresh = true
            if (!motionHistory.departedAt[key] && fresh) { entryFade = 0; entryFadeTimer.start() }
          }
          Timer { id: entryFadeTimer; interval: root.moveMs + 150; onTriggered: entryFadeAnim.start() }
          NumberAnimation { id: entryFadeAnim; target: waitingDevice; property: "entryFade"; to: 1; duration: 300; easing.type: Easing.OutCubic }
          opacity: (motion.pending ? 0 : seat.waitingUnconfirmed ? 0.45 : 1) * entryFade; transform: motion.shift
          function recordPlacement() { motion.capture() }
          objectName: "waiting" + seat.title + index
          width: Math.max((phone ? 20 : 35) * 0.75, Math.min(waitingLabel.implicitWidth, waitingStack.slotWidth), enrollButton.visible ? enrollButton.width : 0)
          x: (waitingModel.count === 1 && seat.lastPairOrder.length === 2 && seat.lastPairOrder[1] === key ? 1 : index) * (waitingStack.slotWidth + 16) + (waitingStack.slotWidth - width) / 2
          onXChanged: motion.relayout(x); spacing: 6
          Item {
            width: parent.width; height: 32.5 * 0.75
            DeviceIcon { id: waitingIcon; anchors { horizontalCenter: parent.horizontalCenter; bottom: parent.bottom } scale: 0.75 * motion.iconGrow; transformOrigin: Item.Bottom; phone: waitingDevice.phone; level: 1; connecting: waitingDevice.connecting; lineColor: root.foreground; screenFill: root.screenFill }
          }
          Text { id: waitingLabel; width: parent.width; textFormat: Text.PlainText; text: waitingDevice.label; color: waitingDevice.connecting ? root.foreground : waitingIcon.strokeColor; font { family: root.fontFamily; pixelSize: 9 } scale: motion.labelGrow; transformOrigin: Item.Top; horizontalAlignment: Text.AlignHCenter; elide: Text.ElideRight }
          Button {
            id: enrollButton; objectName: seat.title === "Omarchy" ? "fleetEnrollButton" : ""
            readonly property bool isLegacyPeer: root.fleetLegacyMembers && root.fleetLegacyMembers.indexOf(waitingDevice.device.address) >= 0
            readonly property bool legacyUpgradePending: !root.fleetEnrolled && root.fleetLegacyMembers && root.fleetLegacyMembers.length > 0
            visible: seat.title === "Omarchy" && waitingDevice.device.discovered === true && !root.fleetWaitingForKeyring && !root.fleetRevalidating
              && (!legacyUpgradePending || isLegacyPeer || waitingDevice.device.fleetEnrolled === true)
            width: Math.min(waitingStack.slotWidth + 12, contentItem.implicitWidth + 12); x: (parent.width - width) / 2; height: 20
            text: root.fleetEnrolled ? "+ Add to fleet" : (waitingDevice.device.fleetEnrolled === true ? "Join fleet" : (isLegacyPeer ? "Upgrade fleet" : "Start a fleet")); hoverEnabled: true
            HoverHandler { cursorShape: Qt.PointingHandCursor }
            onClicked: root.enrollClicked(waitingDevice.device.address, waitingDevice.label, waitingDevice.device.fleetEnrolled === true)
            contentItem: Text { textFormat: Text.PlainText; text: enrollButton.text; color: root.foreground; font { family: root.fontFamily; pixelSize: 8 } horizontalAlignment: Text.AlignHCenter; verticalAlignment: Text.AlignVCenter }
            background: Rectangle { radius: 4; color: Qt.alpha(root.accent, enrollButton.down ? 0.3 : enrollButton.hovered ? 0.23 : 0.15); border { color: root.accent; width: enrollButton.activeFocus ? 2 : 1 } }
          }
          Glide { id: motion; icon: waitingIcon; labelItem: waitingLabel; address: waitingDevice.key; shouldRecenter: function () { return waitingStack.shrank }; onRising: waitingStack.revealNow() }
        }
      }
    }

    Shape {
      id: pad; objectName: "seatPad" + seat.title; z: 0; x: (parent.width - seat.padW) / 2; y: seat.padY; width: seat.padW; height: seat.padH; preferredRendererType: Shape.CurveRenderer
      ShapePath { strokeColor: "transparent"; fillColor: root.screenFill; PathAngleArc { centerX: pad.width / 2; centerY: pad.height / 2; radiusX: seat.ellipseRadiusX; radiusY: seat.padRy; startAngle: 0; sweepAngle: 360 } }
      ShapePath {
        strokeColor: seat.ellipsePaint; strokeWidth: seat.linkWidth; strokeStyle: seat.connectorConnected ? ShapePath.SolidLine : ShapePath.DashLine; dashPattern: [3, 4]
        capStyle: seat.pairGapDegrees > 0 ? ShapePath.FlatCap : ShapePath.RoundCap; fillColor: "transparent"
        PathAngleArc { objectName: "seatOutline" + seat.title; centerX: pad.width / 2; centerY: pad.height / 2; radiusX: seat.ellipseRadiusX; radiusY: seat.padRy; startAngle: 90 + seat.pairGapDegrees; sweepAngle: 360 - 2 * seat.pairGapDegrees }
      }
    }

    readonly property real pairJoinOffset: (linkWidth + 9) / 2
    readonly property real pairGapDegrees: occupantTwo && drawnConnected ? Math.asin(Math.min(1, 4.5 / ellipseRadiusX)) * 180 / Math.PI : 0
    readonly property int joinSide: glow.litX >= 0 && glow.litX < glow.width / 2 ? -1 : 1
    readonly property real joinY: ellipseBottom + (linkState === "claimed" ? 0.75 : linkWidth / 2)
    readonly property color joinColor: linkState === "claimed" ? root.foreground : ellipsePaint

    Rectangle { objectName: "seatJoin" + seat.title; antialiasing: true; visible: seat.connectorConnected; z: 1; width: seat.linkWidth; x: (seat.width - width) / 2 + (seat.occupantTwo ? seat.joinSide * seat.pairJoinOffset : 0); y: seat.joinY; height: seat.titleTop - y; color: seat.joinColor }
    Rectangle { objectName: "seatJoinSecond" + seat.title; antialiasing: true; visible: seat.drawnConnected && !!seat.occupantTwo; z: 1; width: seat.linkWidth; x: (seat.width - width) / 2 - seat.joinSide * seat.pairJoinOffset; y: seat.joinY; height: seat.titleTop - y; color: seat.joinColor }
    Shape {
      objectName: "seatJoinDashed" + seat.title; visible: !seat.connectorConnected; z: 1; anchors.fill: parent; preferredRendererType: Shape.CurveRenderer
      ShapePath { strokeColor: seat.ellipsePaint; strokeWidth: seat.linkWidth; strokeStyle: ShapePath.DashLine; dashPattern: [3, 4]; capStyle: ShapePath.FlatCap; fillColor: "transparent"; startX: seat.width / 2; startY: seat.ellipseBottom + seat.linkWidth / 2; PathLine { x: seat.width / 2; y: seat.titleTop } }
    }

    Canvas {
      id: glow; objectName: "seatGlow" + seat.title; visible: seat.linkState === "claimed"; z: 1
      x: pad.x - 2; y: pad.y - 2; width: pad.width + 4; height: pad.height + 4
      onWidthChanged: requestPaint(); onHeightChanged: requestPaint(); onVisibleChanged: if (visible) requestPaint()
      readonly property var litPerson: !seat.occupantTwo ? null : secondPerson.lit ? secondPerson : firstPerson.lit ? firstPerson : null
      readonly property real litX: litPerson ? iconStack.x + litPerson.x + litPerson.iconWidth / 2 - x : -1
      onLitXChanged: requestPaint()
      Connections { target: root; function onForegroundChanged() { glow.requestPaint() } }
      onPaint: {
        const ctx = getContext("2d"); ctx.reset()
        let start = -Math.PI / 2, stops = [[0, 1], [0.1, 0.55], [0.22, 0.2], [0.38, 0], [0.62, 0], [0.78, 0.2], [0.9, 0.55], [1, 1]]
        if (litX >= 0) {
          const rx = seat.ellipseRadiusX, ry = seat.padRy, dx = Math.min(Math.abs(litX - width / 2), rx * 0.98)
          const edge = Math.atan2(seat.linkWidth / 2, ry), join = seat.pairJoinOffset, turn = 2 * Math.PI
          const joinAngle = Math.atan2(join, ry * Math.sqrt(1 - join * join / (rx * rx)))
          const end = (edge + Math.atan2(dx, -ry * Math.sqrt(1 - dx * dx / (rx * rx))) - joinAngle) / turn
          const other = 1 - (2 * joinAngle - edge) / turn, otherInner = other + edge / turn
          const toward = [[0, 1], [end / 2, 0.7], [end, 1], [end + 0.02, 0], [other - 0.12, 0], [other - 0.06, 0.4], [otherInner, 1], [otherInner + 0.0005, 0], [1, 0]]
          start = litX > width / 2 ? -Math.PI / 2 + joinAngle - edge : -Math.PI / 2 - joinAngle + edge
          stops = litX > width / 2 ? toward : toward.map(function (s) { return [1 - s[0], s[1]] }).reverse()
        }
        const grad = ctx.createConicalGradient(width / 2, height / 2, start)
        for (const s of stops) grad.addColorStop(s[0], Qt.rgba(root.foreground.r, root.foreground.g, root.foreground.b, s[1]))
        ctx.strokeStyle = grad; ctx.lineWidth = 1.5; ctx.beginPath()
        ctx.ellipse(2 + pad.width / 2 - seat.ellipseRadiusX, 2 + pad.height / 2 - seat.padRy, 2 * seat.ellipseRadiusX, 2 * seat.padRy); ctx.stroke()
      }
    }

    Item {
      id: iconStack; z: 8; anchors { left: parent.left; right: parent.right }
      readonly property real centerDistance: !(seat.occupantTwo || seat.holdRight) ? 0
        : Math.max(26 + firstPerson.iconWidth / 2 + secondPerson.iconWidth / 2, 16 + firstPerson.labelWidth / 2 + secondPerson.labelWidth / 2)
      height: Math.max(firstPerson.height, secondPerson.height); y: seat.ellipseTop - seat.stackChipH + 14
      Occupant {
        id: firstPerson
        x: seat.slotX(seat.slotZero.visualIndex, iconWidth)
        channel: seat
        visible: !!seat.slotZero.device && !seat.slotZero.device.standIn
        label: seat.slotZero.label; phone: seat.slotZero.phone; onAcl: seat.slotZero.onAcl
        visualIndex: seat.slotZero.visualIndex
        deviceIndex: seat.slotZero.visualIndex >= 0 ? seat.slotZero.visualIndex : (seat.slotOne.visualIndex === 0 ? 1 : 0)
        address: seat.slotZero.address
      }
      Occupant {
        id: secondPerson
        x: seat.slotX(seat.slotOne.visualIndex, iconWidth)
        channel: seat
        visible: !!seat.slotOne.device && !seat.slotOne.device.standIn
        label: seat.slotOne.label; phone: seat.slotOne.phone; onAcl: seat.slotOne.onAcl
        visualIndex: seat.slotOne.visualIndex
        deviceIndex: seat.slotOne.visualIndex >= 0 ? seat.slotOne.visualIndex : (seat.slotZero.visualIndex === 1 ? 0 : 1)
        address: seat.slotOne.address
      }
    }

    Item {
      id: unknownOccupant; objectName: "unknownOccupant" + seat.title; z: 8
      readonly property bool shown: seat.unknownShown
      readonly property bool activePlay: seat.unknownPlaying || (seat.unknownMorphing && seat.unknownMorphPlaying)
      property real fadeOpacity: shown ? 1 : 0
      Behavior on fadeOpacity { enabled: !seat.occupant && !seat.unknownMorphing; NumberAnimation { duration: 220; easing.type: Easing.OutCubic } }
      opacity: seat.unknownMorphing ? 1 - seat.morphProgress : fadeOpacity
      visible: (!seat.occupant || seat.unknownMorphing) && opacity > 0
      anchors.horizontalCenter: parent.horizontalCenter
      y: seat.ellipseTop - 19; width: parent.width; height: seat.ellipseBottom - y
      DeviceIcon {
        id: unknownBadge; objectName: "unknownBadge" + seat.title
        anchors.horizontalCenter: parent.horizontalCenter; y: 0
        unknown: true; level: unknownOccupant.activePlay ? 2 : 1
        playing: (unknownOccupant.shown && seat.unknownPlaying) || (seat.unknownMorphing && seat.unknownMorphPlaying)
        lineColor: root.foreground; screenFill: root.screenFill
        fontFamily: root.fontFamily; markObjectName: "unknownMark" + seat.title
      }
      Text {
        id: unknownLabel; objectName: "unknownLabel" + seat.title; textFormat: Text.PlainText
        anchors.horizontalCenter: parent.horizontalCenter
        y: unknownBadge.height + (unknownOccupant.height - unknownBadge.height - height) / 2
        text: "apple device"; horizontalAlignment: Text.AlignHCenter
        color: unknownOccupant.activePlay ? root.foreground : seat.ink
        opacity: unknownOccupant.activePlay ? 1 : 0.75
        font { family: root.fontFamily; pixelSize: 11 }
      }
    }

    Text { objectName: "seatAction" + seat.title; textFormat: Text.PlainText; visible: !seat.occupant && text !== ""; z: 8; anchors.horizontalCenter: parent.horizontalCenter; y: seat.ellipseCenter - height / 2; text: seat.actionLabel; color: root.foreground; opacity: seat.actionEnabled ? 1 : seat.ellipseOpacity; font { family: root.fontFamily; pixelSize: 12 } }
    Text {
      objectName: "seatStatus" + seat.title; textFormat: Text.PlainText; z: 8; anchors.horizontalCenter: parent.horizontalCenter; y: seat.ellipseCenter - height / 2; text: seat.statusText; color: root.foreground; font { family: root.fontFamily; pixelSize: 12 } horizontalAlignment: Text.AlignHCenter
      property real shown: seat.statusText && !seat.occupant ? 1 : 0; Behavior on shown { NumberAnimation { duration: 200; easing.type: Easing.OutSine } }
      opacity: shown * seat.ellipseOpacity; visible: shown > 0
    }
    Column {
      id: seatTitle; anchors.horizontalCenter: parent.horizontalCenter; y: root.seatsHeight
      Text { textFormat: Text.PlainText; anchors.horizontalCenter: parent.horizontalCenter; text: seat.title; color: seat.ink; font { family: root.fontFamily; pixelSize: 13 } horizontalAlignment: Text.AlignHCenter }
      Text { objectName: seat.objectName + "FleetLabel"; textFormat: Text.PlainText; anchors.horizontalCenter: parent.horizontalCenter; text: "FLEET"; color: root.dim; font { family: root.fontFamily; pixelSize: 8; letterSpacing: 1.5 } horizontalAlignment: Text.AlignHCenter }
    }
    MouseArea { objectName: "seatClick" + seat.title; z: 10; anchors.fill: parent; enabled: !seat.clickSuspended && (!seat.actionLabel || seat.actionEnabled); preventStealing: true; cursorShape: Qt.PointingHandCursor; onClicked: seat.clicked() }
  }

  component Glide: Item {
    id: motion; visible: false; readonly property alias shift: offset
    property real iconGrow: 1; property real labelGrow: 1; property int holdMs: 0; property bool leavingSeat: false; property bool slidingLeftInTray: false
    readonly property int easing: Easing.OutCubic; readonly property bool running: settle.running || horizontal.running
    required property Item icon; required property Item labelItem; property string address: ""; property bool seated: false
    required property var shouldRecenter; property bool suppressGlide: false; property bool pending: !seated; readonly property bool arriving: pending || (running && fromTray)
    property bool fromTray: false; property string lastAddress: ""; property var slotFrom: null; property real restX: NaN; property string restAddress: ""; property bool laidOut: false
    signal rising

    function paintedPoint() { return icon.mapToItem(root, icon.width / 2, icon.height) }
    function destination() { const pt = paintedPoint(); return Qt.point(pt.x - offset.x, pt.y - offset.y) }
    function capture() { motionHistory.capture(address, paintedPoint(), seated, icon.scale, labelItem.font.pixelSize * labelItem.scale, !seated && icon.pulseState > 0 ? icon.pulseOpacity : -1) }
    function recordRest() { if (seated && address && !running) motionHistory.rest(address, paintedPoint()) }
    function arrive() {
      pending = false; restAddress = address
      if (suppressGlide) {
        slotFrom = null; offset.x = 0; offset.y = 0; iconGrow = 1; labelGrow = 1; fromTray = false; leavingSeat = false
        horizontal.stop(); settle.stop(); Qt.callLater(recordRest); return
      }
      const from = motionHistory.origin(address, seated, slotFrom); slotFrom = null
      if (!address || !from) return
      const here = destination(); if (Math.abs(from.x - here.x) < 1 && Math.abs(from.y - here.y) < 1) return
      leavingSeat = !seated && from.seated; slidingLeftInTray = !seated && !from.seated && from.x > here.x
      holdMs = from.seated === seated && shouldRecenter() ? root.moveMs : 0; fromTray = seated && !from.seated
      if (fromTray && from.connectingPulse >= 0 && typeof icon.holdArrival === "function") icon.holdArrival(from.connectingPulse, root.moveMs)
      if (leavingSeat) { rising(); iconGrow = 1 / 0.75; labelGrow = 11 / 9 } else if (fromTray) { iconGrow = from.iconScale; labelGrow = from.labelSize / 11 }
      offset.x = from.x - here.x; offset.y = from.y - here.y; horizontal.restart(); settle.restart()
    }
    function relayout(x) {
      if (seated) {
        Qt.callLater(recordRest)
        if (laidOut && !pending && !isNaN(restX) && address && address === restAddress && Math.abs(x - restX) > 1) {
          if (!horizontal.running) holdMs = shouldRecenter() ? root.moveMs : 0
          offset.x += restX - x; horizontal.restart()
        }
      } else if (!pending && !isNaN(restX) && Math.abs(x - restX) > 1) { holdMs = !running && shouldRecenter() ? 25 : 0; slidingLeftInTray = x < restX; offset.x += restX - x; horizontal.restart() }
      restX = x; restAddress = address
    }
    onAddressChanged: {
      if (!seated) return
      if (lastAddress) motionHistory.departure(lastAddress, paintedPoint(), icon.scale, labelItem.font.pixelSize * labelItem.scale, labelItem.text)
      lastAddress = address; slotFrom = address ? motionHistory.seatedOrigin(address) : null; Qt.callLater(recordRest)
      if (address) { pending = true; Qt.callLater(arrive) }
    }
    function markLaidOut() { laidOut = true; restAddress = address; recordRest() }
    Component.onCompleted: { if (seated) Qt.callLater(markLaidOut); else Qt.callLater(arrive) }
    Translate { id: offset }
    SequentialAnimation {
      id: horizontal; onFinished: if (!settle.running) motion.recordRest(); PauseAnimation { duration: motion.holdMs }
      NumberAnimation {
        target: offset; property: "x"; to: 0; duration: motion.slidingLeftInTray ? root.moveMs - 25 : root.moveMs
        easing.type: motion.slidingLeftInTray ? Easing.InOutCirc : motion.leavingSeat ? Easing.InOutCubic : Easing.OutCubic
      }
    }
    SequentialAnimation {
      id: settle; onFinished: if (!horizontal.running) motion.recordRest(); PauseAnimation { duration: motion.holdMs }
      ParallelAnimation {
        NumberAnimation { target: offset; property: "y"; to: 0; duration: root.moveMs; easing.type: motion.easing }
        NumberAnimation { target: motion; property: "iconGrow"; to: 1; duration: root.moveMs; easing.type: motion.easing }
        NumberAnimation { target: motion; property: "labelGrow"; to: 1; duration: root.moveMs; easing.type: motion.easing }
      }
    }
  }

  component Occupant: Item {
    id: person; required property SeatChannel channel
    property string label; property bool phone; property bool onAcl; property int deviceIndex; property int visualIndex: -1; property string address
    readonly property real iconWidth: device.width; readonly property real labelWidth: name.implicitWidth
    readonly property bool lit: Model.seatDeviceLit({ address: person.address, onAcl: person.onAcl }, person.channel.layout, person.channel.ownsAudio)
    readonly property real labelGap: person.channel.padRy - 14 - name.implicitHeight / 2
    readonly property string shown: visible ? root.norm(address) : ""
    readonly property bool morphingIn: person.visualIndex === 0 && person.channel.unknownMorphing
    opacity: motion.pending ? 0 : morphingIn ? person.channel.morphProgress : 1
    readonly property bool arriving: motion.arriving
    onXChanged: motion.relayout(x); transform: motion.shift
    Glide { id: motion; icon: device; labelItem: name; address: person.shown; seated: true; suppressGlide: person.morphingIn; shouldRecenter: function () { return !person.channel.occupantTwo && !person.channel.holdRight } }
    width: iconWidth; height: iconSlot.height + labelGap + name.implicitHeight
    Item {
      id: iconSlot; width: person.iconWidth; height: person.channel.stackChipH
      DeviceIcon { id: device; objectName: "device" + person.channel.title + person.deviceIndex; level: !person.onAcl ? 0 : person.lit ? 2 : 1; playing: root.audioPlaying; anchors { horizontalCenter: parent.horizontalCenter; bottom: parent.bottom } scale: motion.iconGrow; transformOrigin: Item.Bottom; phone: person.phone; lineColor: person.onAcl ? person.channel.ink : root.dim; screenFill: root.screenFill }
    }
    Text { id: name; objectName: "name" + person.channel.title + person.deviceIndex; textFormat: Text.PlainText; anchors { horizontalCenter: iconSlot.horizontalCenter; top: iconSlot.bottom; topMargin: person.labelGap } text: person.label; color: person.onAcl ? person.channel.ink : root.dim; opacity: person.onAcl ? (device.level >= 2 ? 1 : device.level === 1 ? 0.75 : 0.5) : 1; font { family: root.fontFamily; pixelSize: 11 } scale: motion.labelGrow; transformOrigin: Item.Top }
  }
}
