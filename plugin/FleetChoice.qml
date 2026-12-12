pragma ComponentBehavior: Bound
import QtQuick
import QtQuick.Controls
import QtQuick.Layouts

ColumnLayout {
  id: root
  property string peerName: ""; property bool incoming: false; property bool busy: false; property string error: ""
  property color foreground: "#e6e6e6"; property color background: "#1a1a1e"; property color urgent: "#f7768e"; property string fontFamily: "sans-serif"
  signal leaveAndJoin(); signal inviteInstead(); signal dismiss(); spacing: 16
  RowLayout {
    Layout.fillWidth: true
    Text { Layout.fillWidth: true; text: "Join " + root.peerName + "’s fleet"; textFormat: Text.PlainText; color: root.foreground; font { family: root.fontFamily; pixelSize: 15 } wrapMode: Text.Wrap }
    ChoiceButton { text: "×"; enabled: !root.busy; Accessible.name: "Close fleet choice"; onClicked: root.dismiss() }
  }
  Rectangle { Layout.fillWidth: true; implicitHeight: 1; color: Qt.alpha(root.foreground, 0.2) }
  Text { objectName: "fleetChoiceMessage"; Layout.fillWidth: true; text: "To join " + root.peerName + "’s fleet, this laptop will leave its current fleet."; textFormat: Text.PlainText; color: root.foreground; font { family: root.fontFamily; pixelSize: 12 } wrapMode: Text.Wrap }
  Text { Layout.fillWidth: true; text: "Your AirPods will stay paired."; textFormat: Text.PlainText; color: Qt.alpha(root.foreground, 0.7); font { family: root.fontFamily; pixelSize: 11 } wrapMode: Text.Wrap }
  Text { Layout.fillWidth: true; visible: root.error !== ""; text: root.error; textFormat: Text.PlainText; color: root.urgent; font { family: root.fontFamily; pixelSize: 12 } wrapMode: Text.Wrap }
  RowLayout {
    Layout.fillWidth: true; Item { Layout.fillWidth: true }
    ChoiceButton { objectName: "fleetChoiceNo"; text: root.incoming ? "Decline" : "Invite instead"; enabled: !root.busy; onClicked: root.incoming ? root.dismiss() : root.inviteInstead() }
    ChoiceButton { objectName: "fleetChoiceYes"; text: "Leave & join"; enabled: !root.busy; onClicked: root.leaveAndJoin() }
  }
  component ChoiceButton: Button {
    id: button; implicitWidth: Math.max(50, label.implicitWidth + 24); implicitHeight: 32
    contentItem: Text { id: label; text: button.text; textFormat: Text.PlainText; color: root.foreground; font { family: root.fontFamily; pixelSize: 12 } horizontalAlignment: Text.AlignHCenter; verticalAlignment: Text.AlignVCenter }
    Keys.onReturnPressed: click()
    Keys.onEnterPressed: click()
    background: Rectangle { color: button.down || button.visualFocus ? Qt.alpha(root.foreground, 0.1) : root.background; border.color: root.foreground; opacity: button.enabled ? 1 : 0.4 }
  }
}
