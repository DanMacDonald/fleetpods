import QtQuick
import Qt5Compat.GraphicalEffects

Item {
  id: root
  property bool phone: false; property int level: 0; readonly property bool selected: level >= 2; property bool playing: false
  required property color lineColor; required property color screenFill
  readonly property color litColor: screenFill.hslLightness > 0.5 ? lineColor : Qt.lighter(lineColor, 1.16)
  readonly property color strokeColor: selected ? litColor : Qt.tint(Qt.rgba(screenFill.r, screenFill.g, screenFill.b, 1), Qt.rgba(lineColor.r, lineColor.g, lineColor.b, level === 1 ? 0.65 : 0.4))
  readonly property string assetPrefix: "assets/devices/" + (phone ? "phone" : "laptop")
  width: phone ? 20 : 35; height: phone ? 32.5 : 22.5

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
        x: (root.width - width) / 2 + (stream - 1) * (root.phone ? 6 : 10) + Math.sin(musicNotes.sway + stream * Math.PI * 2 / 3) * 1.5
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
    TintedLayer { suffix: "-screen.png"; tint: Qt.darker(Qt.rgba(root.screenFill.r, root.screenFill.g, root.screenFill.b, 1), 1.2) }
    TintedLayer { suffix: "-unselected.png"; tint: root.strokeColor; overlayName: "outline" }
  }
}
