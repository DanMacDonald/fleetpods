import QtQuick
Rectangle {
  property var borderSpec: null
  readonly property real borderTop: borderSpec ? borderSpec.width : 0
  readonly property real borderRight: borderSpec ? borderSpec.width : 0
  readonly property real borderBottom: borderSpec ? borderSpec.width : 0
  readonly property real borderLeft: borderSpec ? borderSpec.width : 0
}
