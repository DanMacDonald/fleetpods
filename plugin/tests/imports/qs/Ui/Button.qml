import QtQuick

// Minimal stand-in for the Omarchy Ui.Button: same properties and clicked() signal,
// real mouse handling, and disabled state that blocks input like the real control.
Rectangle {
  property string text: ""
  property bool selected: false
  property bool focusable: false
  property bool bordered: false
  property bool leftAlign: false
  property color foreground: "white"
  property string fontFamily: "monospace"
  signal clicked()
  implicitWidth: 120; implicitHeight: 24; color: "transparent"
  activeFocusOnTab: focusable
  MouseArea { anchors.fill: parent; onClicked: parent.clicked() }
}
