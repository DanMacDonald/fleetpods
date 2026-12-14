import QtQuick
import QtQuick.Shapes
import Qt5Compat.GraphicalEffects

Item {
  id: root
  property bool phone: false; property bool unknown: false; property int level: 0; readonly property bool selected: level >= 2; property bool playing: false; property bool connecting: false; property int spinDuration: 13000
  property int ringState: 0; property real ringProgress: 0.025; property real ringOpacity: 0
  onConnectingChanged: {
    if (connecting && !unknown) { if (ringState !== 1) ringState = 1 }
    else if (ringState === 1) ringState = 2
  }
  onUnknownChanged: if (unknown && ringState !== 0) ringState = 0
  onRingStateChanged: {
    ringSpin.stop(); ringComplete.stop()
    if (ringState === 1) { ringProgress = 0.025; ringOpacity = 1; ringSpin.restart() }
    else if (ringState === 2) { ringFill.from = ringProgress; ringOpacity = 1; ringComplete.restart() }
    else { ringOpacity = 0 }
  }
  function completeFrom(progress) {
    if (unknown) return
    ringSpin.stop(); ringComplete.stop()
    ringProgress = Math.max(0.025, Math.min(1, progress)); ringOpacity = 1
    ringState = 2
  }
  Component.onCompleted: if (connecting && !unknown) ringState = 1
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
  }
  Item {
    id: perimeterProgress; objectName: "connectingSpinner"
    opacity: root.ringOpacity; visible: !root.unknown && opacity > 0
    x: -4; y: -4; width: root.width + 8; height: root.height + 8
    readonly property real x0: (root.phone ? 0.0 : 2.5) + 4
    readonly property real x1: (root.phone ? 20.0 : 32.5) + 4
    readonly property real y0: 4.0
    readonly property real y1: (root.phone ? 32.5 : 17.5) + 4
    readonly property real r: root.phone ? 3.0 : 1.75
    readonly property real cx: (x0 + x1) / 2
    Shape {
      anchors.fill: parent; preferredRendererType: Shape.CurveRenderer
      ShapePath {
        objectName: "connectingTracePath"
        strokeColor: root.litColor; strokeWidth: 1.5; capStyle: ShapePath.RoundCap; fillColor: "transparent"
        trim.end: root.ringProgress
        startX: perimeterProgress.cx; startY: perimeterProgress.y1
        PathLine { x: perimeterProgress.x0 + perimeterProgress.r; y: perimeterProgress.y1 }
        PathQuad { x: perimeterProgress.x0; y: perimeterProgress.y1 - perimeterProgress.r; controlX: perimeterProgress.x0; controlY: perimeterProgress.y1 }
        PathLine { x: perimeterProgress.x0; y: perimeterProgress.y0 + perimeterProgress.r }
        PathQuad { x: perimeterProgress.x0 + perimeterProgress.r; y: perimeterProgress.y0; controlX: perimeterProgress.x0; controlY: perimeterProgress.y0 }
        PathLine { x: perimeterProgress.x1 - perimeterProgress.r; y: perimeterProgress.y0 }
        PathQuad { x: perimeterProgress.x1; y: perimeterProgress.y0 + perimeterProgress.r; controlX: perimeterProgress.x1; controlY: perimeterProgress.y0 }
        PathLine { x: perimeterProgress.x1; y: perimeterProgress.y1 - perimeterProgress.r }
        PathQuad { x: perimeterProgress.x1 - perimeterProgress.r; y: perimeterProgress.y1; controlX: perimeterProgress.x1; controlY: perimeterProgress.y1 }
        PathLine { x: perimeterProgress.cx; y: perimeterProgress.y1 }
      }
    }
    NumberAnimation { id: ringSpin; target: root; property: "ringProgress"; from: 0.025; to: 1; duration: root.spinDuration; loops: Animation.Infinite; alwaysRunToEnd: false }
    SequentialAnimation {
      id: ringComplete
      NumberAnimation { id: ringFill; target: root; property: "ringProgress"; to: 1; duration: 160 }
      PauseAnimation { duration: 140 }
      NumberAnimation { target: root; property: "ringOpacity"; to: 0; duration: 150 }
      onFinished: if (root.ringState === 2) root.ringState = 0
    }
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
