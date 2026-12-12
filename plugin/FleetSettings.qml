pragma ComponentBehavior: Bound
import QtQuick
import QtQuick.Controls
import QtQuick.Layouts
import qs.Commons

ColumnLayout {
  id: root
  // Modes: "" (closed), "create", "signin", "settings", "remove", "passwd", "result"
  property string mode: ""
  property bool upgrading: false
  property string peerAddress: ""
  property string peerName: ""
  property string incomingJoinPeer: ""
  property var members: []
  property color foreground: "#e6e6e6"
  property color background: "#1a1a1e"
  property color accent: foreground
  property color urgent: "#f7768e"
  property string fontFamily: "sans-serif"
  property bool busy: false
  property string errorText: ""

  signal createRequested(string passphrase, bool staySignedIn)
  signal unlockRequested(string passphrase, bool staySignedIn)
  signal lockRequested()
  signal removeRequested(string address)
  signal changePassphraseRequested(string passphrase, string newPassphrase)
  signal closed()

  property bool staySignedIn: true
  property bool showPassphrase: false
  property string removeTargetAddress: ""
  property string removeTargetName: ""
  property string resultHeading: ""
  property string resultMessage: ""
  property string resultCaption: ""
  property var activePassField: firstField

  readonly property Item focusTarget: mode === "settings" ? closeButton
    : mode === "result" ? resultDoneButton
    : mode === "remove" ? primaryButton
    : (activePassField && activePassField.visible ? activePassField : firstField)

  function clearFields() {
    firstField.text = ""
    secondField.text = ""
    thirdField.text = ""
    errorText = ""
    showPassphrase = false
    activePassField = firstField
  }
  function openMode(nextMode) {
    clearFields()
    if (nextMode === "create" || nextMode === "signin") staySignedIn = true
    mode = nextMode
    Qt.callLater(function() { if (root.visible && root.mode !== "") focusTarget.forceActiveFocus() })
  }
  function openRemove(addr, name) {
    removeTargetAddress = addr
    removeTargetName = name
    openMode("remove")
  }
  function openResult(heading, message, caption) {
    resultHeading = heading || ""
    resultMessage = message || ""
    resultCaption = caption || ""
    openMode("result")
  }
  function submitPrimary() {
    if (busy) return
    errorText = ""
    if (mode === "create") {
      if (firstField.text.length < 6) { errorText = "Password must be at least 6 characters."; return }
      if (firstField.text !== secondField.text) { errorText = "Passwords do not match."; return }
      createRequested(firstField.text, staySignedIn)
    } else if (mode === "signin") {
      if (!firstField.text.length) { errorText = "Enter the fleet admin password."; return }
      unlockRequested(firstField.text, staySignedIn)
    } else if (mode === "remove") {
      removeRequested(removeTargetAddress)
    } else if (mode === "passwd") {
      if (!firstField.text.length) { errorText = "Enter your current admin password."; return }
      if (secondField.text.length < 6) { errorText = "New password must be at least 6 characters."; return }
      if (secondField.text !== thirdField.text) { errorText = "New passwords do not match."; return }
      changePassphraseRequested(firstField.text, secondField.text)
    }
  }
  function handleClose() {
    if (busy) return
    if (mode === "remove" || mode === "passwd") openMode("settings")
    else { clearFields(); closed() }
  }

  onVisibleChanged: if (!visible) clearFields()
  Keys.onEscapePressed: handleClose()

  component PassField: TextField {
    id: pf
    Layout.fillWidth: true
    implicitHeight: 34
    enabled: !root.busy
    selectByMouse: true
    echoMode: root.showPassphrase ? TextInput.Normal : TextInput.Password
    inputMethodHints: Qt.ImhSensitiveData | Qt.ImhNoAutoUppercase | Qt.ImhNoPredictiveText
    color: root.foreground
    placeholderTextColor: Qt.alpha(root.foreground, 0.45)
    font { family: root.fontFamily; pixelSize: 13 }
    leftPadding: 10; rightPadding: 10
    onActiveFocusChanged: if (activeFocus) root.activePassField = pf
    onFocusChanged: if (focus) root.activePassField = pf
    background: Rectangle {
      radius: 4
      color: root.background
      border { color: pf.activeFocus ? root.accent : Qt.alpha(root.foreground, 0.28); width: 1 }
    }
    Keys.onPressed: function(e) {
      if (e.key === Qt.Key_Escape) { root.handleClose(); e.accepted = true }
      else if ((e.modifiers & Qt.ControlModifier) && (e.modifiers & Qt.ShiftModifier)) {
        if (e.key === Qt.Key_V) { pf.paste(); e.accepted = true }
        else if (e.key === Qt.Key_C) { pf.copy(); e.accepted = true }
        else if (e.key === Qt.Key_X) { pf.cut(); e.accepted = true }
      } else if (e.key === Qt.Key_Insert && (e.modifiers & Qt.ShiftModifier)) {
        pf.paste(); e.accepted = true
      }
    }
  }

  component ActionButton: Button {
    id: ab
    property bool primary: false
    property bool danger: false
    implicitHeight: 32
    implicitWidth: Math.max(78, abLabel.implicitWidth + 22)
    enabled: !root.busy
    hoverEnabled: true
    HoverHandler { cursorShape: Qt.PointingHandCursor }
    Keys.onReturnPressed: click()
    Keys.onEnterPressed: click()
    contentItem: Text {
      id: abLabel; text: ab.text; textFormat: Text.PlainText
      color: ab.danger ? root.urgent : root.foreground
      font { family: root.fontFamily; pixelSize: 12; bold: ab.primary }
      horizontalAlignment: Text.AlignHCenter; verticalAlignment: Text.AlignVCenter
    }
    background: Rectangle {
      radius: 4
      border.width: 1
      border.color: ab.danger ? root.urgent : ab.primary ? root.accent : Qt.alpha(root.foreground, 0.28)
      color: ab.danger
        ? Qt.alpha(root.urgent, ab.down ? 0.28 : ab.hovered ? 0.18 : 0.1)
        : ab.primary
          ? Qt.alpha(root.accent, ab.down ? 0.34 : ab.hovered ? 0.24 : 0.16)
          : (ab.hovered || ab.visualFocus ? Qt.alpha(root.foreground, 0.08) : "transparent")
    }
  }

  spacing: 10

  // Header
  RowLayout {
    Layout.fillWidth: true; spacing: 8
    Text {
      objectName: "fleetSettingsHeading"; Layout.fillWidth: true
      textFormat: Text.PlainText; color: root.foreground; wrapMode: Text.Wrap
      font { family: root.fontFamily; bold: true; pixelSize: 15 }
      text: root.mode === "create" ? (root.upgrading ? "Upgrade your fleet" : "Start a fleet")
        : root.mode === "signin" ? (root.incomingJoinPeer ? "Approve join request" : "Sign in to fleet")
        : root.mode === "remove" ? ("Remove " + root.removeTargetName + "?")
        : root.mode === "passwd" ? "Change admin password"
        : root.mode === "result" ? root.resultHeading
        : "Fleet settings"
    }
    Button {
      id: closeButton; objectName: "fleetSettingsClose"; text: "×"
      Layout.preferredWidth: 28; Layout.preferredHeight: 28
      enabled: !root.busy; hoverEnabled: true
      HoverHandler { cursorShape: Qt.PointingHandCursor }
      Accessible.name: "Close fleet settings"
      onClicked: root.handleClose()
      contentItem: Text {
        text: closeButton.text; textFormat: Text.PlainText; color: root.foreground; opacity: 0.7; font.pixelSize: 18
        horizontalAlignment: Text.AlignHCenter; verticalAlignment: Text.AlignVCenter
      }
      background: Rectangle {
        border.width: 0
        color: closeButton.hovered || closeButton.visualFocus ? Qt.alpha(root.foreground, 0.08) : "transparent"
      }
    }
  }

  Rectangle { Layout.fillWidth: true; implicitHeight: 1; color: Qt.alpha(root.foreground, 0.16) }

  // Subtitle / description
  Text {
    objectName: "fleetSettingsCopy"; Layout.fillWidth: true
    visible: text !== ""
    textFormat: Text.PlainText; wrapMode: Text.Wrap
    color: Qt.alpha(root.foreground, 0.82)
    font { family: root.fontFamily; pixelSize: 12 }
    text: root.mode === "create"
      ? (root.upgrading
        ? "Your fleet now uses an admin password to protect membership. Use it on any member computer to add or remove devices."
        : "Set an admin password for this fleet. Use it on any member computer to add or remove devices.")
      : root.mode === "signin"
        ? (root.incomingJoinPeer
          ? (root.incomingJoinPeer + " wants to join your fleet. Sign in as fleet admin to approve.")
          : "Sign in as fleet admin to add or remove devices.")
      : root.mode === "remove"
        ? ("Fleet keys will rotate so " + root.removeTargetName + " can no longer access this fleet.")
      : root.mode === "passwd"
        ? "Rotating your admin password updates fleet keys across nearby member computers."
      : ""
  }

  // Settings member list (mode === "settings")
  ColumnLayout {
    visible: root.mode === "settings"
    Layout.fillWidth: true; spacing: 6
    Text {
      textFormat: Text.PlainText; text: "FLEET MEMBERS"
      color: Qt.alpha(root.foreground, 0.55)
      font { family: root.fontFamily; pixelSize: 10; bold: true; letterSpacing: 1 }
    }
    Repeater {
      model: root.members
      delegate: Rectangle {
        id: memberRow
        required property var modelData
        required property int index
        objectName: "fleetMemberRow" + index
        Layout.fillWidth: true; implicitHeight: 36; radius: 4
        color: Qt.alpha(root.foreground, 0.04)
        border { color: Qt.alpha(root.foreground, 0.12); width: 1 }
        RowLayout {
          anchors { fill: parent; leftMargin: 10; rightMargin: 6 }
          spacing: 8
          Text {
            objectName: "fleetMemberName" + memberRow.index
            Layout.fillWidth: true; textFormat: Text.PlainText; elide: Text.ElideRight
            color: root.foreground; font { family: root.fontFamily; pixelSize: 13 }
            text: memberRow.modelData.label + (memberRow.modelData.isLocal ? " (this computer)" : "")
          }
          Button {
            id: removeBtn
            objectName: "fleetMemberRemove" + memberRow.index
            visible: !memberRow.modelData.isLocal
            Layout.preferredWidth: 26; Layout.preferredHeight: 26
            enabled: !root.busy; hoverEnabled: true
            HoverHandler { cursorShape: Qt.PointingHandCursor }
            Accessible.name: "Remove " + memberRow.modelData.label
            onClicked: root.openRemove(memberRow.modelData.address, memberRow.modelData.label)
            contentItem: Text {
              text: "×"; textFormat: Text.PlainText; font.pixelSize: 16
              color: removeBtn.hovered ? root.urgent : Qt.alpha(root.foreground, 0.7)
              horizontalAlignment: Text.AlignHCenter; verticalAlignment: Text.AlignVCenter
            }
            background: Rectangle {
              radius: 4; border.width: 0
              color: removeBtn.hovered ? Qt.alpha(root.urgent, 0.16) : "transparent"
            }
          }
        }
      }
    }
    RowLayout {
      Layout.fillWidth: true; Layout.topMargin: 6; spacing: 8
      ActionButton {
        objectName: "fleetChangePassphraseButton"; text: "Change password"
        onClicked: root.openMode("passwd")
      }
      Item { Layout.fillWidth: true }
      ActionButton {
        objectName: "fleetSignOutButton"; text: "Sign out"
        onClicked: root.lockRequested()
      }
    }
  }

  // Result confirmation (mode === "result")
  ColumnLayout {
    visible: root.mode === "result"
    Layout.fillWidth: true; Layout.topMargin: 6; spacing: 8
    Text {
      objectName: "fleetSettingsResultMessage"
      Layout.fillWidth: true; textFormat: Text.PlainText; wrapMode: Text.Wrap
      horizontalAlignment: Text.AlignHCenter
      color: root.foreground; font { family: root.fontFamily; pixelSize: 13 }
      text: root.resultMessage
    }
    Text {
      objectName: "fleetSettingsResultCaption"
      visible: text !== ""
      Layout.fillWidth: true; textFormat: Text.PlainText; wrapMode: Text.Wrap
      horizontalAlignment: Text.AlignHCenter
      color: Qt.alpha(root.foreground, 0.7); font { family: root.fontFamily; pixelSize: 11 }
      text: root.resultCaption
    }
    ActionButton {
      id: resultDoneButton; objectName: "fleetSettingsDone"
      Layout.alignment: Qt.AlignHCenter; Layout.topMargin: 6
      text: "Done"
      onClicked: root.handleClose()
    }
  }

  // Passphrase form (modes: create, signin, remove, passwd)
  ColumnLayout {
    visible: root.mode !== "" && root.mode !== "settings" && root.mode !== "result"
    Layout.fillWidth: true; Layout.maximumWidth: root.width; spacing: 8

    PassField {
      id: firstField; objectName: "fleetPassphraseInput"
      visible: root.mode !== "remove"
      placeholderText: root.mode === "create" ? "password (6+ characters)"
        : root.mode === "passwd" ? "current password"
        : "password"
      onAccepted: {
        if (secondField.visible) secondField.forceActiveFocus()
        else root.submitPrimary()
      }
    }

    PassField {
      id: secondField; objectName: "fleetPassphraseSecond"
      visible: root.mode === "create" || root.mode === "passwd"
      placeholderText: root.mode === "create" ? "confirm password" : "new password (6+ characters)"
      onAccepted: {
        if (thirdField.visible) thirdField.forceActiveFocus()
        else root.submitPrimary()
      }
    }

    PassField {
      id: thirdField; objectName: "fleetPassphraseThird"
      visible: root.mode === "passwd"
      placeholderText: "confirm new password"
      onAccepted: root.submitPrimary()
    }

    RowLayout {
      visible: root.mode !== "remove"
      Layout.fillWidth: true; spacing: 6
      CheckBox {
        id: stayBox; objectName: "fleetStaySignedIn"
        visible: root.mode === "create" || root.mode === "signin"
        Layout.fillWidth: true; Layout.minimumWidth: 0; Layout.alignment: Qt.AlignVCenter
        padding: 0
        checked: root.staySignedIn
        enabled: !root.busy
        onToggled: root.staySignedIn = checked
        text: "Stay signed in on this device"
        contentItem: Text {
          leftPadding: stayBox.indicator.width + 6
          text: stayBox.text; textFormat: Text.PlainText; color: root.foreground
          elide: Text.ElideRight
          font { family: root.fontFamily; pixelSize: 12 }
          verticalAlignment: Text.AlignVCenter
        }
      }
      Item { Layout.fillWidth: !stayBox.visible }
      Button {
        id: showToggle; text: root.showPassphrase ? "Hide" : "Show"
        Layout.alignment: Qt.AlignVCenter
        flat: true; enabled: !root.busy; hoverEnabled: true; focusPolicy: Qt.NoFocus
        padding: 0; leftPadding: 2; rightPadding: 2
        HoverHandler { cursorShape: Qt.PointingHandCursor }
        onClicked: root.showPassphrase = !root.showPassphrase
        contentItem: Text {
          text: showToggle.text; textFormat: Text.PlainText
          color: Qt.alpha(root.foreground, showToggle.hovered ? 0.95 : 0.7)
          font { family: root.fontFamily; pixelSize: 12 }
          verticalAlignment: Text.AlignVCenter
        }
        background: Item {}
      }
    }

    Text {
      objectName: "fleetSettingsError"
      visible: root.errorText !== ""
      Layout.fillWidth: true; textFormat: Text.PlainText; wrapMode: Text.Wrap
      color: root.urgent; font { family: root.fontFamily; pixelSize: 12 }
      text: root.errorText
    }

    RowLayout {
      Layout.fillWidth: true; Layout.topMargin: 4; spacing: 8
      ActionButton {
        objectName: "fleetSettingsSecondary"
        text: (root.mode === "remove" || root.mode === "passwd") ? "Back" : "Cancel"
        onClicked: root.handleClose()
      }
      Item { Layout.fillWidth: true }
      ActionButton {
        id: primaryButton
        objectName: "fleetSettingsPrimary"
        primary: root.mode !== "remove"
        danger: root.mode === "remove"
        text: root.busy ? "Working…"
          : root.mode === "create" ? (root.upgrading ? "Upgrade" : "Continue")
          : root.mode === "signin" ? "Sign in"
          : root.mode === "remove" ? "Remove"
          : "Update"
        onClicked: root.submitPrimary()
      }
    }
  }
}
