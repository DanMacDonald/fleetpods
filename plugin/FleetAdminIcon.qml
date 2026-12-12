import QtQuick
import QtQuick.Shapes

Item {
  id: root
  required property color ink
  property bool adminUnlocked: false
  implicitWidth: 20
  implicitHeight: 20
  layer.enabled: true
  opacity: ink.a

  readonly property color solidInk: Qt.rgba(root.ink.r, root.ink.g, root.ink.b, 1)

  // Signed out (Member): account/pawn silhouette + small padlock
  Item {
    visible: !root.adminUnlocked
    anchors.centerIn: parent
    width: 24; height: 24
    scale: Math.min(root.width, root.height) / 24
    Shape {
      anchors.fill: parent
      preferredRendererType: Shape.CurveRenderer
      // Pawn head + shoulders
      ShapePath {
        strokeWidth: -1; fillColor: root.solidInk
        PathSvg { path: "M 9 4 A 3.6 3.6 0 1 0 9 11.2 A 3.6 3.6 0 1 0 9 4 Z M 2.5 20 C 2.5 15.8 5.2 13 9 13 C 10.6 13 12 13.5 13 14.3 L 13 20 Z" }
      }
      // Small padlock body (bottom-right)
      ShapePath {
        strokeWidth: -1; fillColor: root.solidInk
        PathSvg { path: "M 14.5 14.5 H 21.5 A 1 1 0 0 1 22.5 15.5 V 20.5 A 1 1 0 0 1 21.5 21.5 H 14.5 A 1 1 0 0 1 13.5 20.5 V 15.5 A 1 1 0 0 1 14.5 14.5 Z" }
      }
      // Padlock shackle
      ShapePath {
        strokeColor: root.solidInk; strokeWidth: 1.7; fillColor: "transparent"; capStyle: ShapePath.RoundCap
        PathSvg { path: "M 15.8 14.5 V 12.6 A 2.2 2.2 0 0 1 20.2 12.6 V 14.5" }
      }
    }
  }

  // Signed in (Admin): crisp settings gear
  Item {
    visible: root.adminUnlocked
    anchors.centerIn: parent
    width: 24; height: 24
    scale: Math.min(root.width, root.height) / 24
    Shape {
      anchors.fill: parent
      preferredRendererType: Shape.CurveRenderer
      ShapePath {
        strokeWidth: -1; fillColor: root.solidInk; fillRule: ShapePath.OddEvenFill
        PathSvg {
          path: "M 10.3 2.5 H 13.7 L 14.3 5.2 C 15.1 5.5 15.8 5.9 16.4 6.4 L 19 5.5 L 20.7 8.4 L 18.6 10.2 C 18.7 10.8 18.8 11.4 18.8 12 C 18.8 12.6 18.7 13.2 18.6 13.8 L 20.7 15.6 L 19 18.5 L 16.4 17.6 C 15.8 18.1 15.1 18.5 14.3 18.8 L 13.7 21.5 H 10.3 L 9.7 18.8 C 8.9 18.5 8.2 18.1 7.6 17.6 L 5 18.5 L 3.3 15.6 L 5.4 13.8 C 5.3 13.2 5.2 12.6 5.2 12 C 5.2 11.4 5.3 10.8 5.4 10.2 L 3.3 8.4 L 5 5.5 L 7.6 6.4 C 8.2 5.9 8.9 5.5 9.7 5.2 Z M 12 8.6 A 3.4 3.4 0 1 0 12 15.4 A 3.4 3.4 0 1 0 12 8.6 Z"
        }
      }
    }
  }
}
