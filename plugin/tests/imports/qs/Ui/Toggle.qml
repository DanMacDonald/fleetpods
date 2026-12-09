import QtQuick

// Minimal stand-in for the Omarchy Ui.Toggle: stateless `checked`, clicked() on press.
Rectangle {
  property string label: ""
  property bool checked: false
  property color foreground: "white"
  property string fontFamily: "monospace"
  signal clicked()
  implicitWidth: 200; implicitHeight: 30; color: "transparent"
  activeFocusOnTab: true
  MouseArea { anchors.fill: parent; onClicked: parent.clicked() }
}
