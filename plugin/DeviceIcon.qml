import QtQuick
import QtQuick.Shapes
import Qt5Compat.GraphicalEffects

Item {
  id: root
  property bool phone: false; property bool unknown: false; property int level: 0; readonly property bool selected: level >= 2; property bool playing: false; property bool connecting: false
  property int pulseState: 0; property real pulseOpacity: 0; property int arriveHoldMs: 450
  onConnectingChanged: {
    if (connecting && !unknown) { if (pulseState !== 1) pulseState = 1 }
    else if (pulseState === 1) pulseState = 2
  }
  onUnknownChanged: if (unknown && pulseState !== 0) pulseState = 0
  onPulseStateChanged: {
    pulseLoop.stop(); pulseFade.stop(); pulseArrive.stop()
    if (pulseState === 1) pulseLoop.restart()
    else if (pulseState === 2) pulseFade.restart()
    else if (pulseState === 3) pulseArrive.restart()
    else pulseOpacity = 0
  }
  function holdArrival(fromOpacity, holdMs) {
    if (unknown) return
    pulseLoop.stop(); pulseFade.stop(); pulseArrive.stop()
    pulseOpacity = Math.max(0, Math.min(1, fromOpacity))
    arriveHoldMs = holdMs > 0 ? holdMs : 450
    if (pulseState === 3) pulseArrive.restart()
    else pulseState = 3
  }
  Component.onCompleted: if (connecting && !unknown) pulseState = 1
  required property color lineColor; required property color screenFill
  property string fontFamily: ""; property string markObjectName: ""
  readonly property color litColor: screenFill.hslLightness > 0.5 ? lineColor : Qt.lighter(lineColor, 1.16)
  readonly property color strokeColor: selected ? litColor : Qt.tint(Qt.rgba(screenFill.r, screenFill.g, screenFill.b, 1), Qt.rgba(lineColor.r, lineColor.g, lineColor.b, level === 1 ? 0.65 : 0.4))
  readonly property color fillColor: Qt.darker(Qt.rgba(screenFill.r, screenFill.g, screenFill.b, 1), 1.2)
  readonly property string assetPrefix: "assets/devices/" + (phone || unknown ? "phone" : "laptop")
  width: unknown ? 26 : phone ? 20 : 35; height: unknown ? 32 : phone ? 32.5 : 22.5

  Item {
    id: musicNotes; objectName: "musicNotes"; anchors.fill: parent
    readonly property bool emitting: root.selected && root.playing && root.visible
    property real sway: 0; opacity: emitting ? 1 : 0; visible: opacity > 0
    Behavior on opacity { NumberAnimation { duration: 400; easing.type: Easing.OutSine } }
    NumberAnimation on sway { running: musicNotes.emitting; from: 0; to: Math.PI * 2; duration: 2400; loops: Animation.Infinite; easing.type: Easing.Linear }
    Repeater {
      objectName: "musicStreams"; model: 9
      Text {
        id: note; required property int index; property real progress: 0
        readonly property int stream: index % 3; readonly property int beat: Math.floor(index / 3)
        text: index % 2 === 0 ? "♪" : "♫"; color: root.litColor; font { family: "sans-serif"; pixelSize: 14 }
        x: (root.width - width) / 2 + (stream - 1) * (root.phone || root.unknown ? 6 : 10) + Math.sin(musicNotes.sway + stream * Math.PI * 2 / 3) * 1.5
        y: root.height * 0.4 - (root.height * 0.4 + 28) * progress - height / 2
        opacity: Math.min(1, progress * 6) * Math.pow(1 - progress, 1.2)
        SequentialAnimation {
          running: musicNotes.emitting
          PropertyAction { target: note; property: "progress"; value: 0 }
          PauseAnimation { duration: (note.beat + note.stream / 3) * 600 }
          NumberAnimation { target: note; property: "progress"; from: 0; to: 1; duration: 1800; loops: Animation.Infinite; easing.type: Easing.Linear }
        }
      }
    }
  }
  Rectangle { visible: root.unknown; anchors.fill: parent; anchors.margins: -2; radius: 7; color: root.screenFill }
  component TintedLayer: Item {
    required property string suffix; required property color tint; property string overlayName: ""; property real layerOpacity: 1
    anchors.fill: parent
    Image { id: img; anchors.fill: parent; source: root.assetPrefix + suffix; visible: false; mipmap: true }
    ColorOverlay {
      objectName: overlayName; anchors.fill: parent; source: img; color: tint; opacity: parent.layerOpacity; visible: opacity > 0
      Behavior on opacity { enabled: overlayName === "halo"; NumberAnimation { duration: 400; easing.type: Easing.OutSine } }
    }
  }
  Item {
    x: -15; y: -15; width: root.width + 30; height: root.height + 30
    TintedLayer { suffix: "-selected.png"; tint: root.litColor; overlayName: "halo"; layerOpacity: root.selected && root.playing ? 1 : 0 }
    TintedLayer { visible: !root.unknown; suffix: "-screen.png"; tint: root.fillColor }
    TintedLayer { visible: !root.unknown; suffix: "-unselected.png"; tint: root.strokeColor; overlayName: "outline" }
    TintedLayer { visible: !root.unknown; suffix: "-unselected.png"; tint: root.litColor; overlayName: "connectingPulse"; layerOpacity: root.pulseOpacity }
  }
  SequentialAnimation {
    id: pulseLoop; loops: Animation.Infinite
    NumberAnimation { target: root; property: "pulseOpacity"; to: 1; duration: 650; easing.type: Easing.InOutSine }
    NumberAnimation { target: root; property: "pulseOpacity"; to: 0; duration: 650; easing.type: Easing.InOutSine }
  }
  NumberAnimation {
    id: pulseFade; target: root; property: "pulseOpacity"; to: 0; duration: 220; easing.type: Easing.OutSine
    onFinished: if (root.pulseState === 2) root.pulseState = 0
  }
  SequentialAnimation {
    id: pulseArrive
    NumberAnimation { target: root; property: "pulseOpacity"; to: 1; duration: 100; easing.type: Easing.OutCubic }
    PauseAnimation { duration: Math.max(0, root.arriveHoldMs - 100) }
    NumberAnimation { target: root; property: "pulseOpacity"; to: 0; duration: 260; easing.type: Easing.OutSine }
    onFinished: if (root.pulseState === 3) root.pulseState = 0
  }
  Item {
    visible: root.unknown; anchors.fill: parent
    Rectangle { anchors.fill: parent; radius: 5; color: root.fillColor }
    Shape {
      anchors.fill: parent; preferredRendererType: Shape.CurveRenderer
      ShapePath {
        strokeColor: root.strokeColor; strokeWidth: 1.25; strokeStyle: ShapePath.DashLine
        dashPattern: [3, 3]; capStyle: ShapePath.RoundCap; fillColor: "transparent"
        startX: 5.5; startY: 0.75
        PathLine { x: 20.5; y: 0.75 }
        PathQuad { x: 25.25; y: 5.5; controlX: 25.25; controlY: 0.75 }
        PathLine { x: 25.25; y: 26.5 }
        PathQuad { x: 20.5; y: 31.25; controlX: 25.25; controlY: 31.25 }
        PathLine { x: 5.5; y: 31.25 }
        PathQuad { x: 0.75; y: 26.5; controlX: 0.75; controlY: 31.25 }
        PathLine { x: 0.75; y: 5.5 }
        PathQuad { x: 5.5; y: 0.75; controlX: 0.75; controlY: 0.75 }
      }
    }
    Text {
      objectName: root.markObjectName; textFormat: Text.PlainText
      anchors.centerIn: parent; text: "?"
      color: root.strokeColor
      font { family: root.fontFamily; pixelSize: 21; weight: Font.Normal }
    }
  }
}
