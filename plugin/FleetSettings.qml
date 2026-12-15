pragma ComponentBehavior: Bound
import QtQuick
import QtQuick.Controls
import QtQuick.Layouts
ColumnLayout {
  id: root
  property string mode: ""; property bool upgrading: false; property string incomingJoinPeer: ""; property var members: []
  property color foreground: "#e6e6e6"; property color background: "#1a1a1e"; property color accent: foreground; property color urgent: "#f7768e"
  property string fontFamily: "sans-serif"; property bool busy: false; property string errorText: ""
  property bool staySignedIn: true; property bool showPassphrase: false; property string removeTargetAddress: ""; property string removeTargetName: ""
  property string resultHeading: ""; property string resultMessage: ""; property string resultCaption: ""; property var activePassField: firstField
  signal createRequested(string passphrase, bool staySignedIn); signal unlockRequested(string passphrase, bool staySignedIn)
  signal lockRequested(); signal removeRequested(string address); signal changePassphraseRequested(string passphrase, string newPassphrase); signal closed()
  readonly property Item focusTarget: mode === "settings" ? closeButton : mode === "result" ? resultDoneButton : mode === "remove" ? primaryButton : (activePassField && activePassField.visible ? activePassField : firstField)
  function clearFields() { firstField.text = secondField.text = thirdField.text = errorText = ""; showPassphrase = false; activePassField = firstField }
  function openMode(nextMode) { clearFields(); if (nextMode === "create" || nextMode === "signin") staySignedIn = true; mode = nextMode; Qt.callLater(function() { if (root.visible && root.mode !== "") focusTarget.forceActiveFocus() }) }
  function openRemove(addr, name) { removeTargetAddress = addr; removeTargetName = name; openMode("remove") }
  function openResult(h, m, c) { resultHeading = h || ""; resultMessage = m || ""; resultCaption = c || ""; openMode("result") }
  function submitPrimary() {
    if (busy) return; errorText = ""
    if (mode === "remove") { removeRequested(removeTargetAddress); return }
    var p1 = firstField.text, p2 = secondField.text, p3 = thirdField.text
    if (mode === "create") { if (p1.length < 6) { errorText = "Password must be at least 6 characters."; return } if (p1 !== p2) { errorText = "Passwords do not match."; return } clearFields(); createRequested(p1, staySignedIn) }
    else if (mode === "signin") { if (!p1.length) { errorText = "Enter the fleet admin password."; return } clearFields(); unlockRequested(p1, staySignedIn) }
    else if (mode === "passwd") { if (!p1.length) { errorText = "Enter your current admin password."; return } if (p2.length < 6) { errorText = "New password must be at least 6 characters."; return } if (p2 !== p3) { errorText = "New passwords do not match."; return } clearFields(); changePassphraseRequested(p1, p2) }
  }
  function handleClose() { if (!busy) { if (mode === "remove" || mode === "passwd") openMode("settings"); else { clearFields(); closed() } } }
  onVisibleChanged: if (!visible) clearFields(); Keys.onEscapePressed: handleClose()
  component PassField: TextField {
    id: pf; Layout.fillWidth: true; implicitHeight: 34; enabled: !root.busy; selectByMouse: true; leftPadding: 10; rightPadding: 10
    echoMode: root.showPassphrase ? TextInput.Normal : TextInput.Password; inputMethodHints: Qt.ImhSensitiveData | Qt.ImhNoAutoUppercase | Qt.ImhNoPredictiveText
    color: root.foreground; placeholderTextColor: Qt.alpha(root.foreground, 0.45); font { family: root.fontFamily; pixelSize: 13 }
    onActiveFocusChanged: if (activeFocus) root.activePassField = pf; onFocusChanged: if (focus) root.activePassField = pf
    background: Rectangle { radius: 4; color: root.background; border { color: pf.activeFocus ? root.accent : Qt.alpha(root.foreground, 0.28); width: 1 } }
    Keys.onPressed: function(e) { if (e.key === Qt.Key_Escape) { root.handleClose(); e.accepted = true } else if ((e.modifiers & Qt.ShiftModifier) && (((e.modifiers & Qt.ControlModifier) && e.key === Qt.Key_V) || e.key === Qt.Key_Insert)) { pf.paste(); e.accepted = true } }
  }
  component SBtn: FleetButton { enabled: !root.busy; foreground: root.foreground; backgroundColor: root.background; accent: root.accent; urgent: root.urgent; fontFamily: root.fontFamily }
  spacing: 10
  RowLayout {
    Layout.fillWidth: true; spacing: 8
    Text { objectName: "fleetSettingsHeading"; Layout.fillWidth: true; textFormat: Text.PlainText; color: root.foreground; wrapMode: Text.Wrap; font { family: root.fontFamily; bold: true; pixelSize: 15 } text: ({ create: root.upgrading ? "Upgrade your fleet" : "Start a fleet", signin: root.incomingJoinPeer ? "Approve join request" : "Sign in to fleet", remove: "Remove " + root.removeTargetName + "?", passwd: "Change admin password", result: root.resultHeading })[root.mode] || "Fleet settings" }
    SBtn { id: closeButton; objectName: "fleetSettingsClose"; variant: "close"; text: "×"; Layout.preferredWidth: 28; Layout.preferredHeight: 28; Accessible.name: "Close fleet settings"; onClicked: root.handleClose() }
  }
  Rectangle { Layout.fillWidth: true; implicitHeight: 1; color: Qt.alpha(root.foreground, 0.16) }
  Text { objectName: "fleetSettingsCopy"; Layout.fillWidth: true; visible: text !== ""; textFormat: Text.PlainText; wrapMode: Text.Wrap; color: Qt.alpha(root.foreground, 0.82); font { family: root.fontFamily; pixelSize: 12 } text: ({ create: root.upgrading ? "Your fleet now uses an admin password to protect membership. Use it on any member computer to add or remove devices." : "Set an admin password for this fleet. Use it on any member computer to add or remove devices.", signin: root.incomingJoinPeer ? root.incomingJoinPeer + " wants to join your fleet. Sign in as fleet admin to approve." : "Sign in as fleet admin to add or remove devices.", remove: "Fleet keys will rotate so " + root.removeTargetName + " can no longer access this fleet.", passwd: "Rotating your admin password updates fleet keys across nearby member computers." })[root.mode] || "" }
  ColumnLayout {
    visible: root.mode === "settings"; Layout.fillWidth: true; spacing: 6
    Text { textFormat: Text.PlainText; text: "FLEET MEMBERS"; color: Qt.alpha(root.foreground, 0.55); font { family: root.fontFamily; pixelSize: 10; bold: true; letterSpacing: 1 } }
    Repeater {
      model: root.members
      delegate: Rectangle {
        id: row; required property var modelData; required property int index; objectName: "fleetMemberRow" + index; Layout.fillWidth: true; implicitHeight: 36; radius: 4; color: Qt.alpha(root.foreground, 0.04); border { color: Qt.alpha(root.foreground, 0.12); width: 1 }
        RowLayout {
          anchors { fill: parent; leftMargin: 10; rightMargin: 6 } spacing: 8
          Text { objectName: "fleetMemberName" + row.index; Layout.fillWidth: true; textFormat: Text.PlainText; elide: Text.ElideRight; color: root.foreground; font { family: root.fontFamily; pixelSize: 13 } text: row.modelData.label + (row.modelData.isLocal ? " (this computer)" : "") }
          SBtn { objectName: "fleetMemberRemove" + row.index; variant: "remove"; visible: !row.modelData.isLocal; Layout.preferredWidth: 26; Layout.preferredHeight: 26; text: "×"; Accessible.name: "Remove " + row.modelData.label; onClicked: root.openRemove(row.modelData.address, row.modelData.label) }
        }
      }
    }
    RowLayout { Layout.fillWidth: true; Layout.topMargin: 6; spacing: 8; SBtn { objectName: "fleetChangePassphraseButton"; text: "Change password"; onClicked: root.openMode("passwd") } Item { Layout.fillWidth: true } SBtn { objectName: "fleetSignOutButton"; text: "Sign out"; onClicked: root.lockRequested() } }
  }
  ColumnLayout {
    visible: root.mode === "result"; Layout.fillWidth: true; Layout.topMargin: 6; spacing: 8
    Text { objectName: "fleetSettingsResultMessage"; Layout.fillWidth: true; textFormat: Text.PlainText; wrapMode: Text.Wrap; horizontalAlignment: Text.AlignHCenter; color: root.foreground; font { family: root.fontFamily; pixelSize: 13 } text: root.resultMessage }
    Text { objectName: "fleetSettingsResultCaption"; visible: text !== ""; Layout.fillWidth: true; textFormat: Text.PlainText; wrapMode: Text.Wrap; horizontalAlignment: Text.AlignHCenter; color: Qt.alpha(root.foreground, 0.7); font { family: root.fontFamily; pixelSize: 11 } text: root.resultCaption }
    SBtn { id: resultDoneButton; objectName: "fleetSettingsDone"; Layout.alignment: Qt.AlignHCenter; Layout.topMargin: 6; text: "Done"; onClicked: root.handleClose() }
  }
  ColumnLayout {
    visible: root.mode !== "" && root.mode !== "settings" && root.mode !== "result"; Layout.fillWidth: true; Layout.maximumWidth: root.width; spacing: 8
    PassField { id: firstField; objectName: "fleetPassphraseInput"; visible: root.mode !== "remove"; placeholderText: root.mode === "create" ? "password (6+ characters)" : root.mode === "passwd" ? "current password" : "password"; onAccepted: secondField.visible ? secondField.forceActiveFocus() : root.submitPrimary() }
    PassField { id: secondField; objectName: "fleetPassphraseSecond"; visible: root.mode === "create" || root.mode === "passwd"; placeholderText: root.mode === "create" ? "confirm password" : "new password (6+ characters)"; onAccepted: thirdField.visible ? thirdField.forceActiveFocus() : root.submitPrimary() }
    PassField { id: thirdField; objectName: "fleetPassphraseThird"; visible: root.mode === "passwd"; placeholderText: "confirm new password"; onAccepted: root.submitPrimary() }
    RowLayout {
      visible: root.mode !== "remove"; Layout.fillWidth: true; spacing: 6
      CheckBox { id: stayBox; objectName: "fleetStaySignedIn"; visible: root.mode === "create" || root.mode === "signin"; Layout.fillWidth: true; Layout.minimumWidth: 0; Layout.alignment: Qt.AlignVCenter; padding: 0; checked: root.staySignedIn; enabled: !root.busy; onToggled: root.staySignedIn = checked; text: "Stay signed in on this device"; contentItem: Text { leftPadding: stayBox.indicator.width + 6; text: stayBox.text; textFormat: Text.PlainText; color: root.foreground; elide: Text.ElideRight; font { family: root.fontFamily; pixelSize: 12 } verticalAlignment: Text.AlignVCenter } }
      Item { Layout.fillWidth: !stayBox.visible }
      Button { id: showToggle; text: root.showPassphrase ? "Hide" : "Show"; Layout.alignment: Qt.AlignVCenter; flat: true; enabled: !root.busy; hoverEnabled: true; focusPolicy: Qt.NoFocus; padding: 0; leftPadding: 2; rightPadding: 2; HoverHandler { cursorShape: Qt.PointingHandCursor } onClicked: root.showPassphrase = !root.showPassphrase; contentItem: Text { text: showToggle.text; textFormat: Text.PlainText; color: Qt.alpha(root.foreground, showToggle.hovered ? 0.95 : 0.7); font { family: root.fontFamily; pixelSize: 12 } verticalAlignment: Text.AlignVCenter } background: Item {} }
    }
    Text { objectName: "fleetSettingsError"; visible: root.errorText !== ""; Layout.fillWidth: true; textFormat: Text.PlainText; wrapMode: Text.Wrap; color: root.urgent; font { family: root.fontFamily; pixelSize: 12 } text: root.errorText }
    RowLayout { Layout.fillWidth: true; Layout.topMargin: 4; spacing: 8; SBtn { objectName: "fleetSettingsSecondary"; text: (root.mode === "remove" || root.mode === "passwd") ? "Back" : "Cancel"; onClicked: root.handleClose() } Item { Layout.fillWidth: true } SBtn { id: primaryButton; objectName: "fleetSettingsPrimary"; variant: root.mode === "remove" ? "danger" : "primary"; text: root.busy ? "Working…" : ({ create: root.upgrading ? "Upgrade" : "Continue", signin: "Sign in", remove: "Remove" })[root.mode] || "Update"; onClicked: root.submitPrimary() } }
  }
}
