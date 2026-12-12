pragma ComponentBehavior: Bound
import QtQuick
import QtQuick.Controls
import QtQuick.Layouts
import qs.Commons
import "Motion.js" as Motion

ColumnLayout {
  id: root
  property var pairing: ({ phase: "idle" })
  property color foreground: "#e6e6e6"
  property color background: "#1a1a1e"
  property color accent: foreground
  property color urgent: "#f7768e"
  property string fontFamily: "sans-serif"
  property string codeFontFamily: "monospace"
  property bool busy: false
  property bool hasOtherMembers: false
  property string requestError: ""
  property bool submittingCode: false
  property bool hiddenWhilePairing: false
  property alias codeInput: field
  property real nowMs: Date.now()
  property real waitStartedMs: Date.now()

  signal submit(string code)
  signal cancel()
  signal dismiss()

  readonly property string invitationId: String(pairing.id || "")
  readonly property int codeAttempt: Number(pairing.code_attempt || 0)
  readonly property string peer: pairing.peer_name || "the other laptop"
  readonly property string phase: submittingCode && pairing.phase === "incoming" ? "exchanging" : pairing.phase || "idle"
  readonly property bool upgrading: pairing.upgrading === true
  readonly property int transferReceived: Number(pairing.transfer_received || 0)
  readonly property int transferSent: Number(pairing.transfer_sent || 0)
  readonly property int transferTotal: Number(pairing.transfer_total || 0)
  readonly property bool receivingKeys: !pairing.initiator && phase === "exchanging" && transferTotal > 1 && transferReceived > 0
  readonly property bool sendingKeys: pairing.initiator === true && phase === "waiting_done" && !peerSaved && transferTotal > 1
  readonly property bool savingGrant: !pairing.initiator && phase === "exchanging" && pairing.saving_grant === true
  readonly property bool peerSaved: pairing.initiator === true && phase === "waiting_done" && pairing.peer_saved === true
  readonly property bool incoming: phase === "incoming"
  readonly property bool entering: incoming || (phase === "inviting" && !upgrading)
  readonly property bool handshaking: ["exchanging", "waiting_ack", "waiting_commit", "waiting_done"].includes(phase) || (upgrading && phase === "inviting")
  readonly property bool preparing: phase === "connecting" || phase === "waiting_offer"
  readonly property bool active: preparing || entering || handshaking
  readonly property int step: preparing ? 0 : (entering || (phase === "exchanging" && !receivingKeys && !savingGrant) || (upgrading && phase === "inviting")) ? 1 : handshaking ? 2 : 3
  readonly property bool slow: nowMs - waitStartedMs >= (preparing ? 6000 : 12000)
  readonly property int remainingSeconds: Math.max(0, Math.ceil((Number(pairing.expires_ms || 0) - nowMs) / 1000))
  readonly property string expiryText: "EXPIRES IN " + String(Math.floor(remainingSeconds / 60)).padStart(2, "0") + ":" + String(remainingSeconds % 60).padStart(2, "0")
  readonly property Item focusTarget: incoming ? field : active ? root : done

  function closeDialog() {
    if (handshaking) hiddenWhilePairing = true
    else if (active) cancel()
    else dismiss()
  }
  function submitCode() {
    if (!incoming || busy || field.text.length !== 6) return
    const code = field.text
    submittingCode = true
    field.clear()
    submit(code)
  }
  function resetCode(error) {
    submittingCode = false
    requestError = error || ""
    field.clear()
    Qt.callLater(focusDialog)
  }
  function focusDialog() {
    if (visible && phase !== "idle") focusTarget.forceActiveFocus()
  }

  Keys.onEscapePressed: closeDialog()
  onInvitationIdChanged: { hiddenWhilePairing = false; waitStartedMs = Date.now(); resetCode() }
  onCodeAttemptChanged: resetCode()
  onPhaseChanged: { requestError = ""; field.clear(); Qt.callLater(focusDialog) }
  onHandshakingChanged: { hiddenWhilePairing = false; waitStartedMs = Date.now() }
  onPreparingChanged: if (preparing) waitStartedMs = Date.now()
  onBusyChanged: if (!busy && incoming) { submitCode(); Qt.callLater(focusDialog) }
  onVisibleChanged: {
    if (visible) { nowMs = Date.now(); Qt.callLater(focusDialog) }
    else field.clear()
  }
  onPairingChanged: {
    nowMs = Date.now()
    if (pairing.phase !== "incoming") submittingCode = false
  }
  Timer { interval: 250; repeat: true; running: root.visible && root.active; onTriggered: root.nowMs = Date.now() }

  component DialogButton: Button {
    onClicked: root.closeDialog()
    Keys.onReturnPressed: click()
    Keys.onEnterPressed: click()
    hoverEnabled: true; HoverHandler { cursorShape: Qt.PointingHandCursor }
  }

  spacing: 10
  RowLayout {
    Layout.fillWidth: true; spacing: 8
    FleetIcon { visible: root.phase === "success"; ink: root.foreground; paired: true }
    Text {
      objectName: "fleetHeading"; Layout.fillWidth: true; textFormat: Text.PlainText; color: root.foreground; wrapMode: Text.Wrap
      text: root.upgrading
        ? (({ success: "Fleet upgraded", error: "Could not upgrade fleet", expired: "Upgrade expired", cancelled: "Upgrade cancelled" })[root.phase] || "Upgrading fleet")
        : (({ success: "Fleet joined", error: "Could not join fleet", expired: "Invitation expired", cancelled: "Invitation cancelled" })[root.phase]
          || (root.pairing.initiator ? (root.pairing.enrolled === false ? "Start a fleet" : "Add to fleet") : "Join fleet"))
      font { family: root.fontFamily; bold: true; pixelSize: 15 }
    }
    DialogButton {
      id: closeButton; objectName: "fleetClose"; text: "×"
      Layout.preferredWidth: 28; Layout.preferredHeight: 28
      Accessible.name: root.handshaking ? "Hide pairing" : root.active ? "Cancel invitation" : "Close pairing dialog"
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
  RowLayout {
    Layout.fillWidth: true; spacing: 4
    Repeater {
      model: root.active ? 3 : 1
      delegate: Rectangle {
        id: rail
        required property int index
        objectName: "fleetStep" + index
        readonly property bool current: root.active && root.step === index
        Layout.fillWidth: true; implicitHeight: 1
        color: current ? root.accent : Qt.alpha(root.foreground, root.active && index < root.step ? 0.65 : 0.22)
        Behavior on color { ColorAnimation { duration: Motion.duration(Style, 150) } }
        SequentialAnimation on opacity {
          running: rail.visible && rail.current && !root.entering && Motion.duration(Style, 950) > 0
          loops: Animation.Infinite
          NumberAnimation { from: 1; to: 0.4; duration: 950; easing.type: Easing.InOutSine }
          NumberAnimation { to: 1; duration: 950; easing.type: Easing.InOutSine }
          onStopped: rail.opacity = 1
        }
      }
    }
  }

  Item {
    Layout.fillWidth: true; implicitHeight: Math.max(96, body.implicitHeight)
    ColumnLayout {
      id: body; width: parent.width; anchors.verticalCenter: parent.verticalCenter; spacing: 8
      Text {
        objectName: "fleetMessage"; Layout.fillWidth: true; Layout.minimumHeight: 22
        textFormat: Text.PlainText; wrapMode: Text.Wrap; horizontalAlignment: Text.AlignHCenter; verticalAlignment: Text.AlignVCenter
        color: root.phase === "error" ? root.urgent : root.foreground
        font { family: root.fontFamily; pixelSize: 13 }
        text: ({
          connecting: "Reaching " + root.peer + "…",
          waiting_offer: root.upgrading ? ("Upgrading fleet with " + root.peer + "…") : ("Receiving invitation from " + root.peer + "…"),
          inviting: root.upgrading ? ("Verifying " + root.peer + "…") : ("Enter this code on " + root.peer + "."),
          incoming: "Enter the code from " + root.peer + ".",
          exchanging: root.savingGrant
            ? "Saving encrypted fleet…"
            : root.receivingKeys
              ? ("Receiving encrypted fleet keys (" + root.transferReceived + "/" + root.transferTotal + ")…")
              : root.upgrading ? ("Verifying " + root.peer + "…") : ("Checking code with " + root.peer + "…"),
          waiting_ack: root.upgrading ? "Saving upgraded fleet…" : "Saving encrypted fleet…",
          waiting_commit: "Finalizing with " + root.peer + "…",
          waiting_done: root.peerSaved
            ? ("Finalizing with " + root.peer + "…")
            : root.sendingKeys
              ? ("Sending encrypted fleet keys to " + root.peer + " (" + root.transferSent + "/" + root.transferTotal + ")…")
              : ("Sending encrypted fleet keys to " + root.peer + "…"),
          success: root.upgrading
            ? (root.pairing.initiator ? ("Fleet upgraded with " + root.peer + ".") : (root.peer + " upgraded your fleet."))
            : (root.pairing.initiator ? root.peer + " joined your fleet." : "You joined " + root.peer + "’s fleet."),
          error: root.pairing.error || (root.upgrading ? "Try upgrading again." : "Start a new invitation to try again."),
          cancelled: root.upgrading ? "Try upgrading again." : "Start a new invitation to try again.",
          expired: root.upgrading ? "Try upgrading again." : "Start a new invitation to try again."
        })[root.phase] || ""
      }
      Item {
        Layout.fillWidth: true; implicitHeight: 40
        visible: root.entering || (!root.upgrading && root.phase === "exchanging" && !root.receivingKeys && !root.savingGrant)
        Text {
          objectName: "fleetDisplayCode"; anchors.centerIn: parent; visible: root.phase === "inviting" && !!root.pairing.code
          text: visible ? root.pairing.code.slice(0, 3) + " " + root.pairing.code.slice(3) : ""
          textFormat: Text.PlainText; color: root.foreground
          font { family: root.codeFontFamily; pixelSize: 26; letterSpacing: 1 }
        }
        TextField {
          id: field; objectName: "fleetCodeInput"; anchors.centerIn: parent; width: parent.width; height: digitSize
          visible: root.incoming || root.phase === "exchanging"; enabled: root.incoming && !root.busy
          readonly property int digitGap: 8
          readonly property int digitSize: Math.max(0, Math.min(40, Math.floor((width - 5 * digitGap - 12) / 6)))
          padding: 0; Accessible.name: "Six-digit fleet code"; maximumLength: 6
          validator: RegularExpressionValidator { regularExpression: /[0-9]{0,6}/ }
          inputMethodHints: Qt.ImhDigitsOnly | Qt.ImhNoPredictiveText; font { family: root.codeFontFamily; pixelSize: 24 }
          color: "transparent"; selectionColor: "transparent"; selectedTextColor: "transparent"; cursorDelegate: Item {} background: null
          Row {
            anchors.centerIn: parent; spacing: field.digitGap; z: 1
            Repeater {
              model: 6
              delegate: Rectangle {
                id: cell
                required property int index; objectName: "fleetCodeDigit" + index
                readonly property string digit: root.phase === "exchanging" ? "•" : field.text.charAt(index)
                readonly property bool selected: index >= field.selectionStart && index < field.selectionEnd
                readonly property bool current: field.enabled && field.activeFocus && (field.selectionStart !== field.selectionEnd ? selected : index === Math.min(field.cursorPosition, 5))
                width: field.digitSize; height: width; transform: Translate { x: cell.index < 3 ? -6 : 6 }
                color: selected ? Qt.alpha(root.foreground, 0.12) : root.background
                border.color: current ? root.accent : Qt.alpha(root.foreground, root.incoming ? 0.45 : 0.2)
                Behavior on border.color { ColorAnimation { duration: Motion.duration(Style, 150) } }
                Text { anchors.centerIn: parent; text: parent.digit; color: root.incoming ? root.foreground : root.accent; font { family: root.codeFontFamily; pixelSize: 24 } }
                Rectangle {
                  id: caret; anchors.centerIn: parent; width: 1; height: 22; color: root.foreground
                  visible: cell.current && cell.digit === "" && field.selectionStart === field.selectionEnd
                  SequentialAnimation on opacity {
                    running: caret.visible && Motion.duration(Style, 500) > 0; loops: Animation.Infinite
                    NumberAnimation { to: 1; duration: 0 }
                    PauseAnimation { duration: 500 }
                    NumberAnimation { to: 0; duration: 0 }
                    PauseAnimation { duration: 500 }
                    onStopped: caret.opacity = 1
                  }
                }
                MouseArea {
                  anchors.fill: parent; cursorShape: Qt.IBeamCursor
                  onClicked: {
                    field.forceActiveFocus()
                    if (cell.index < field.text.length) field.select(cell.index, cell.index + 1)
                    else field.cursorPosition = field.text.length
                  }
                }
              }
            }
          }
          onTextEdited: root.submitCode()
          onAccepted: root.submitCode()
        }
      }
      Text {
        objectName: "fleetCaption"; Layout.fillWidth: true; Layout.minimumHeight: 18
        readonly property bool failed: root.incoming && !field.length && !!(root.requestError || root.pairing.error)
        readonly property int triesLeft: 5 - root.codeAttempt
        visible: root.entering || root.handshaking || (root.preparing && root.slow) || (root.phase === "success" && root.hasOtherMembers)
        text: {
          if (root.phase === "success") return "Other laptops update when nearby."
          if (failed) {
            if (root.requestError || !root.codeAttempt) return root.requestError || root.pairing.error
            return "Code didn’t match. " + triesLeft + (triesLeft === 1 ? " try left." : " tries left.")
          }
          if (root.entering) return root.pairing.expires_ms ? root.expiryText : "The code expires after two minutes."
          if (root.slow && root.preparing) return "Still trying. Keep both laptops nearby."
          if (root.slow && root.handshaking) return root.pairing.initiator ? "Still working. Keep both laptops nearby." : "Still working…"
          if (root.step !== 2) return ""
          if (root.peerSaved || root.savingGrant) return "✓ Fleet keys received"
          if (root.phase === "waiting_commit") return "✓ Fleet keys saved"
          return root.upgrading ? "✓ Fleet key verified" : "✓ Code matched"
        }
        color: failed ? root.urgent : Qt.alpha(root.foreground, 0.7)
        font { family: root.codeFontFamily; pixelSize: root.entering && !failed ? 11 : 12 }
        textFormat: Text.PlainText; horizontalAlignment: Text.AlignHCenter; verticalAlignment: Text.AlignVCenter; wrapMode: Text.Wrap
      }
      DialogButton {
        id: done; objectName: "fleetDone"; visible: !root.active && root.phase !== "idle"
        Layout.alignment: Qt.AlignHCenter; Layout.topMargin: 6
        text: "Done"
        implicitWidth: Math.max(72, label.implicitWidth + 24); implicitHeight: 32
        contentItem: Text {
          id: label; text: done.text; textFormat: Text.PlainText; color: root.foreground
          font { family: root.fontFamily; pixelSize: 12 }
          horizontalAlignment: Text.AlignHCenter; verticalAlignment: Text.AlignVCenter
        }
        background: Rectangle {
          color: done.down ? Qt.lighter(root.background, 1.6) : done.visualFocus ? Qt.alpha(root.foreground, 0.1) : root.background
          border.color: root.foreground
        }
      }
    }
  }
}
