import QtQuick
import QtQuick.Shapes

Item {
  id: root; required property color ink; property bool paired: false
  implicitWidth: 24; implicitHeight: 24; layer.enabled: true; opacity: ink.a
  Item {
    anchors.centerIn: parent; width: 24; height: 24; scale: root.width / width
    Ship { visible: root.paired; x: 7; y: -1; scale: 0.72; opacity: 0.45 }
    Ship { x: root.paired ? -1 : 0; y: root.paired ? 4 : 0; scale: root.paired ? 0.82 : 1 }
  }
  component Ship: Shape {
    width: 24; height: 24; transformOrigin: Item.TopLeft
    ShapePath { strokeWidth: -1; fillColor: Qt.rgba(root.ink.r, root.ink.g, root.ink.b, 1); PathSvg { path: "M 11 1 H 13 V 5 H 18 V 10 L 22 12 L 19 19 L 12 23 L 5 19 L 2 12 L 6 10 V 5 H 11 Z" } }
  }
}
