pragma ComponentBehavior: Bound
import QtQuick
import QtQuick.Layouts
ColumnLayout {
  id: root
  property string peerName: ""; property bool incoming: false; property bool busy: false; property string error: ""
  property color foreground: "#e6e6e6"; property color background: "#1a1a1e"; property color urgent: "#f7768e"; property string fontFamily: "sans-serif"
  signal leaveAndJoin(); signal inviteInstead(); signal dismiss(); spacing: 16
  component CBtn: FleetButton { variant: "outline"; minWidth: 50; enabled: !root.busy; foreground: root.foreground; backgroundColor: root.background; fontFamily: root.fontFamily }
  RowLayout {
    Layout.fillWidth: true
    Text { Layout.fillWidth: true; text: "Join " + root.peerName + "’s fleet"; textFormat: Text.PlainText; color: root.foreground; font { family: root.fontFamily; pixelSize: 15 } wrapMode: Text.Wrap }
    CBtn { text: "×"; Accessible.name: "Close fleet choice"; onClicked: root.dismiss() }
  }
  Rectangle { Layout.fillWidth: true; implicitHeight: 1; color: Qt.alpha(root.foreground, 0.2) }
  Text { objectName: "fleetChoiceMessage"; Layout.fillWidth: true; text: "To join " + root.peerName + "’s fleet, this laptop will leave its current fleet."; textFormat: Text.PlainText; color: root.foreground; font { family: root.fontFamily; pixelSize: 12 } wrapMode: Text.Wrap }
  Text { Layout.fillWidth: true; text: "Your AirPods will stay paired."; textFormat: Text.PlainText; color: Qt.alpha(root.foreground, 0.7); font { family: root.fontFamily; pixelSize: 11 } wrapMode: Text.Wrap }
  Text { Layout.fillWidth: true; visible: root.error !== ""; text: root.error; textFormat: Text.PlainText; color: root.urgent; font { family: root.fontFamily; pixelSize: 12 } wrapMode: Text.Wrap }
  RowLayout {
    Layout.fillWidth: true; Item { Layout.fillWidth: true }
    CBtn { objectName: "fleetChoiceNo"; text: root.incoming ? "Decline" : "Invite instead"; onClicked: root.incoming ? root.dismiss() : root.inviteInstead() }
    CBtn { objectName: "fleetChoiceYes"; text: "Leave & join"; onClicked: root.leaveAndJoin() }
  }
}
