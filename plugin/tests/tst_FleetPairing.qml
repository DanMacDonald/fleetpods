import QtQuick
import QtTest
import ".." as Pods

TestCase {
  name: "FleetPairing"; when: windowShown; visible: true; width: 440; height: 400
  Component { id: pane; Pods.FleetPairing { width: 400 } }
  SignalSpy { id: submitSpy; signalName: "submit" }
  SignalSpy { id: cancelSpy; signalName: "cancel" }
  SignalSpy { id: dismissSpy; signalName: "dismiss" }
  function spyOn(item) { submitSpy.target = item; submitSpy.clear(); cancelSpy.target = item; cancelSpy.clear(); dismissSpy.target = item; dismissSpy.clear() }

  function test_waitingAndInvitationSixDigitFlow() {
    var item = createTemporaryObject(pane, this, { pairing: { phase: "waiting_offer", peer_name: "Laptop A", initiator: false } })
    spyOn(item)
    compare(findChild(item, "fleetHeading").text, "Join Laptop A's fleet")
    compare(findChild(item, "fleetMessage").text, "Receiving the invitation from Laptop A…")
    verify(!item.codeInput.visible)
    item.pairing = { phase: "incoming", peer_name: "Laptop A", id: "session", code_attempt: 0 }
    var input = item.codeInput
    verify(input.visible)
    input.forceActiveFocus()
    for (var k of [Qt.Key_0, Qt.Key_1, Qt.Key_2, Qt.Key_3, Qt.Key_4]) keyClick(k)
    mouseClick(findChild(item, "fleetCodeDigit2")); keyClick(Qt.Key_9); compare(input.text, "01934")
    keyClick(Qt.Key_Backspace); keyClick(Qt.Key_A); compare(input.text, "0134"); compare(submitSpy.count, 0)
    input.text = "012345"; input.selectAll(); input.copy(); input.clear(); input.paste()
    compare([submitSpy.count, submitSpy.signalArguments[0][0]], [1, "012345"])
    item.pairing = { phase: "exchanging", peer_name: "Laptop A", id: "session" }
    compare(input.text, ""); verify(!input.visible)
    item.pairing = { phase: "incoming", peer_name: "Laptop A", id: "session", code_attempt: 1, error: "Incorrect code. Try again." }
    verify(findChild(item, "fleetCodeError").visible); tryCompare(input, "activeFocus", true)
    for (var i = 0; i < 6; ++i) keyClick(Qt.Key_2)
    compare([submitSpy.count, submitSpy.signalArguments[1][0]], [2, "222222"])
  }

  function test_inviterCountdownCloseAndFinishingDismissOnly() {
    var now = Date.now()
    var item = createTemporaryObject(pane, this, { pairing: { phase: "inviting", peer_name: "Laptop B", initiator: true, code: "012345", expires_ms: now + 102000 } })
    spyOn(item); item.nowMs = now
    compare(findChild(item, "fleetDisplayCode").text, "012 345")
    compare(findChild(item, "fleetCodeExpiry").text, "EXPIRES IN 01:42")
    item.nowMs = now + 103000; compare(findChild(item, "fleetCodeExpiry").text, "EXPIRES IN 00:00")
    verify(!findChild(item, "fleetCancel").visible)
    mouseClick(findChild(item, "fleetClose")); compare(cancelSpy.count, 1)
    cancelSpy.clear()
    for (var phase of ["exchanging", "waiting_ack", "waiting_commit", "waiting_done"]) {
      item.pairing = { phase: phase, peer_name: "Laptop B" }
      verify(!findChild(item, "fleetCancel").visible)
      mouseClick(findChild(item, "fleetClose"))
    }
    compare([cancelSpy.count, dismissSpy.count], [0, 4])
    item.pairing = { phase: "success", peer_name: "Laptop B" }
    compare([findChild(item, "fleetHeading").text, findChild(item, "fleetCancel").text], ["Fleet joined", "Done"])
  }
}
