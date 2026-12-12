import QtQuick
import QtTest
import ".." as Pods

TestCase {
  id: test
  name: "FleetPairing"
  when: windowShown
  visible: true
  width: 440
  height: 400

  Component {
    id: dialog
    Pods.FleetPairing {
      width: 380; height: implicitHeight; fontFamily: "monospace"
      visible: !hiddenWhilePairing
    }
  }

  function state(phase, extra) {
    return Object.assign({ id: "a", phase: phase, peer_name: "omarchy-xps", expires_ms: Date.now() + 100000 }, extra)
  }
  function openDialog(phase, extra) {
    return createTemporaryObject(dialog, test, { pairing: state(phase, extra) })
  }
  function text(item, name) { return findChild(item, name).text }
  function enterCode() {
    for (const key of [Qt.Key_0, Qt.Key_0, Qt.Key_1, Qt.Key_2, Qt.Key_3, Qt.Key_4]) keyClick(key)
  }

  function test_submitOnceAndMaskUntilConfirmed() {
    const item = openDialog("incoming"), submitted = []
    item.submit.connect(code => submitted.push(code))
    tryVerify(() => item.codeInput.activeFocus)
    const cell = findChild(item, "fleetCodeDigit0")
    waitForRendering(item)
    const initial = cell.mapToItem(item, 0, 0)
    enterCode()
    compare(submitted, ["001234"])
    compare(item.codeInput.text, "")
    verify(!item.codeInput.enabled)
    compare(text(item, "fleetMessage"), "Checking code with omarchy-xps…")
    compare(text(item, "fleetClose"), "×")
    compare(text(item, "fleetCaption"), "")
    for (let i = 0; i < 6; ++i) compare(findChild(item, "fleetCodeDigit" + i).digit, "•")
    item.busy = true
    item.pairing = state("incoming")
    item.busy = false
    item.pairing = state("exchanging")
    wait(20)
    compare(cell.mapToItem(item, 0, 0), initial)
    compare(submitted, ["001234"])
    item.pairing = state("waiting_commit")
    verify(text(item, "fleetCaption").includes("Fleet keys saved"))
    verify(!cell.visible)
    compare(text(item, "fleetMessage"), "Finalizing with omarchy-xps…")
  }

  function test_wrongCodeRearmsEvenIfExchangeWasNotObserved() {
    const item = openDialog("incoming"), submitted = []
    item.submit.connect(code => submitted.push(code))
    tryVerify(() => item.codeInput.activeFocus)
    enterCode()
    keyClick(Qt.Key_Escape)
    verify(!item.visible)
    item.pairing = state("incoming", { code_attempt: 1, error: "Incorrect code. Try again." })
    tryVerify(() => item.visible && item.codeInput.activeFocus)
    compare(item.codeInput.text, "")
    verify(text(item, "fleetCaption").includes("4 tries left"))
    keyClick(Qt.Key_0)
    verify(text(item, "fleetCaption").startsWith("EXPIRES IN"))
    keyClick(Qt.Key_Backspace)
    enterCode()
    compare(submitted, ["001234", "001234"])
    compare(text(item, "fleetCaption"), "")
    item.pairing = state("exchanging", { code_attempt: 1 })
    item.pairing = state("incoming", { code_attempt: 4, error: "Incorrect code. Try again." })
    tryVerify(() => item.codeInput.activeFocus)
    verify(text(item, "fleetCaption").includes("1 try left"))
  }

  function test_closeCancelsBeforeInputAndDismissesAfterSuccess() {
    const item = openDialog("incoming"), events = []
    item.cancel.connect(() => events.push("cancel"))
    item.dismiss.connect(() => events.push("dismiss"))
    const closeButton = findChild(item, "fleetClose")
    tryVerify(() => item.codeInput.activeFocus)
    mouseClick(closeButton)
    compare(events, ["cancel"])
    item.pairing = state("success", { id: "b" })
    tryVerify(() => findChild(item, "fleetDone").activeFocus)
    mouseClick(closeButton)
    compare(events, ["cancel", "dismiss"])
  }

  function test_hideThroughConfirmationAndDismissWithEnter() {
    const item = openDialog("exchanging"), events = []
    item.dismiss.connect(() => events.push("dismiss"))
    item.cancel.connect(() => events.push("cancel"))
    mouseClick(findChild(item, "fleetClose"))
    verify(!item.visible)
    item.pairing = state("waiting_commit")
    verify(!item.visible)
    compare(events, [])
    item.pairing = state("success")
    const done = findChild(item, "fleetDone")
    tryVerify(() => done.visible && done.activeFocus)
    verify(findChild(item, "fleetClose").visible)
    compare(done.text, "Done")
    compare(text(item, "fleetMessage"), "You joined omarchy-xps’s fleet.")
    keyClick(Qt.Key_Return)
    compare(events, ["dismiss"])
  }

  function test_failedSubmissionReopensAndKeepsAttempts() {
    const item = openDialog("incoming"), submitted = []
    item.submit.connect(code => submitted.push(code))
    tryVerify(() => item.codeInput.activeFocus)
    enterCode()
    item.busy = true
    item.closeDialog()
    item.busy = false
    item.resetCode("Could not send the code.")
    tryVerify(() => item.visible && item.codeInput.activeFocus)
    compare(text(item, "fleetCaption"), "Could not send the code.")
    compare(item.codeInput.text, "")
    enterCode()
    compare(submitted, ["001234", "001234"])
    compare(text(item, "fleetCaption"), "")
  }

  function test_editAndReplaceSelectedDigit() {
    const item = openDialog("incoming"), submitted = []
    item.submit.connect(code => submitted.push(code))
    tryVerify(() => item.codeInput.activeFocus)
    waitForRendering(item)
    for (const key of [Qt.Key_1, Qt.Key_2, Qt.Key_3, Qt.Key_4, Qt.Key_5]) keyClick(key)
    mouseClick(findChild(item, "fleetCodeDigit1"))
    keyClick(Qt.Key_0)
    compare(item.codeInput.text, "10345")
    keyClick(Qt.Key_End)
    keyClick(Qt.Key_6)
    compare(submitted, ["103456"])
  }

  function test_inviterMilestonesAndStableLayout() {
    const item = openDialog("connecting", { initiator: true, code: "001234" })
    item.accent = "#7aa2f7"
    wait(20)
    const height = item.implicitHeight
    const closeButton = findChild(item, "fleetClose"), done = findChild(item, "fleetDone")
    const phases = ["connecting", "inviting", "waiting_ack", "waiting_done", "success"]
    for (let i = 0; i < phases.length; ++i) {
      item.pairing = state(phases[i], { initiator: true, code: "001234" })
      wait(20)
      compare(item.implicitHeight, height)
      compare(text(item, "fleetHeading"), i === 4 ? "Fleet joined" : "Add to fleet")
      compare(done.visible, i === 4)
      verify(closeButton.visible)
      compare(closeButton.text, "×")
      compare([closeButton.width, closeButton.height], [28, 28])
      compare(closeButton.background.border.width, 0)
      compare(findChild(item, "fleetDisplayCode").visible, i === 1)
      if (i === 1) {
        compare(text(item, "fleetDisplayCode"), "001 234")
        verify(text(item, "fleetCaption").startsWith("EXPIRES IN 01:"))
      }
      compare(text(item, "fleetCaption").includes("Code matched"), i === 2 || i === 3)
      const current = [0, 1, 2, 2, -1][i]
      for (let j = 0; j < 3; ++j) {
        const segment = findChild(item, "fleetStep" + j)
        compare(!!segment && segment.current, j === current)
      }
    }
    compare(text(item, "fleetMessage"), "omarchy-xps joined your fleet.")
    compare(done.height, 32)
    verify(done.width >= 72)
    compare(done.background.border.width, 1)
    compare(done.background.border.color, item.foreground)
    compare(done.contentItem.color, item.foreground)
    let dismissed = 0
    item.dismiss.connect(() => dismissed++)
    mouseClick(done)
    compare(dismissed, 1)
  }

  function test_slowWaitDoesNotAdvanceOrResetOnStatusRefresh() {
    const item = openDialog("waiting_offer")
    verify(!findChild(item, "fleetCaption").visible)
    item.nowMs = Date.now() + 6500
    verify(text(item, "fleetCaption").includes("nearby"))
    item.pairing = state("incoming")
    item.pairing = state("exchanging")
    compare(text(item, "fleetCaption"), "")
    item.waitStartedMs = Date.now() - 13000
    item.pairing = state("exchanging")
    compare(text(item, "fleetCaption"), "Still working…")
    item.pairing = state("waiting_commit")
    compare(text(item, "fleetCaption"), "Still working…")
    item.pairing = state("connecting", { id: "b", initiator: true })
    verify(!findChild(item, "fleetCaption").visible)
  }

  function test_otherMembersUpdateWithoutAnotherPairingStep() {
    const item = openDialog("success")
    const done = findChild(item, "fleetDone"), caption = findChild(item, "fleetCaption")
    tryVerify(() => done.activeFocus)
    waitForRendering(item)
    verify(!caption.visible)
    const height = item.implicitHeight
    item.hasOtherMembers = true
    waitForRendering(item)
    verify(caption.visible)
    compare(caption.text, "Other laptops update when nearby.")
    compare(item.implicitHeight, height)
    verify(done.enabled && done.activeFocus)
  }

  function test_escapeCancelsBeforeSubmitAndHiddenResultReturns() {
    const item = openDialog("incoming"), events = []
    item.cancel.connect(() => events.push("cancel"))
    tryVerify(() => item.codeInput.activeFocus)
    keyClick(Qt.Key_Escape)
    compare(events, ["cancel"])
    for (const phase of ["cancelled", "expired", "error"]) {
      item.pairing = state("exchanging")
      item.closeDialog()
      verify(!item.visible)
      item.pairing = state(phase, { error: "Too many incorrect codes. Start a new invitation." })
      verify(item.visible)
      verify(findChild(item, "fleetClose").visible)
      tryVerify(() => findChild(item, "fleetDone").activeFocus)
    }
    compare(events, ["cancel"])
    verify(text(item, "fleetMessage").includes("Too many incorrect codes"))
  }

  function test_newInvitationDropsOldInputAndRendersNamesAsText() {
    const item = openDialog("incoming")
    tryVerify(() => item.codeInput.activeFocus)
    keyClick(Qt.Key_4)
    item.pairing = state("incoming", { id: "b", peer_name: "<b>other</b>" })
    compare(item.codeInput.text, "")
    compare(findChild(item, "fleetHeading").textFormat, Text.PlainText)
    compare(findChild(item, "fleetMessage").textFormat, Text.PlainText)
    verify(text(item, "fleetMessage").includes("<b>other</b>"))
  }

  function test_legacyUpgradeShowsUpgradeCopyWithoutCode() {
    const item = openDialog("connecting", { initiator: true, upgrading: true, peer_name: "lg-gram" })
    compare(text(item, "fleetHeading"), "Upgrading fleet")
    compare(text(item, "fleetMessage"), "Reaching lg-gram…")
    verify(!findChild(item, "fleetDisplayCode").visible)

    item.pairing = state("inviting", { initiator: true, upgrading: true, peer_name: "lg-gram" })
    compare(text(item, "fleetMessage"), "Verifying lg-gram…")
    verify(!findChild(item, "fleetDisplayCode").visible)

    item.pairing = state("waiting_ack", { initiator: true, upgrading: true, peer_name: "lg-gram" })
    compare(text(item, "fleetMessage"), "Saving upgraded fleet…")
    compare(text(item, "fleetCaption"), "✓ Fleet key verified")

    item.pairing = state("waiting_done", { initiator: true, upgrading: true, peer_name: "lg-gram" })
    compare(text(item, "fleetMessage"), "Sending encrypted fleet keys to lg-gram…")
    compare(text(item, "fleetCaption"), "✓ Fleet key verified")

    item.pairing = state("waiting_done", { initiator: true, upgrading: true, peer_saved: true, peer_name: "lg-gram" })
    compare(text(item, "fleetMessage"), "Finalizing with lg-gram…")
    compare(text(item, "fleetCaption"), "✓ Fleet keys received")

    item.pairing = state("success", { initiator: true, upgrading: true, peer_name: "lg-gram" })
    compare(text(item, "fleetHeading"), "Fleet upgraded")
    compare(text(item, "fleetMessage"), "Fleet upgraded with lg-gram.")

    item.pairing = state("success", { initiator: false, upgrading: true, peer_name: "omarchy-xps" })
    compare(text(item, "fleetHeading"), "Fleet upgraded")
    compare(text(item, "fleetMessage"), "omarchy-xps upgraded your fleet.")
  }

  function test_postCodeMatchKeyTransferProgressOnBothSides() {
    const item = openDialog("exchanging", { initiator: false, peer_name: "omarchy-xps" })
    compare(text(item, "fleetMessage"), "Checking code with omarchy-xps…")
    verify(item.codeInput.visible)

    // As soon as encrypted fleet key fragments arrive, hide dots and show live progress.
    item.pairing = state("exchanging", { initiator: false, peer_name: "omarchy-xps", transfer_received: 3, transfer_total: 6 })
    compare(text(item, "fleetMessage"), "Receiving encrypted fleet keys (3/6)…")
    compare(text(item, "fleetCaption"), "✓ Code matched")
    verify(!item.codeInput.parent.visible)
    compare(item.step, 2)

    item.pairing = state("exchanging", { initiator: false, peer_name: "omarchy-xps", saving_grant: true })
    compare(text(item, "fleetMessage"), "Saving encrypted fleet…")
    compare(text(item, "fleetCaption"), "✓ Fleet keys received")

    item.pairing = state("waiting_commit", { initiator: false, peer_name: "omarchy-xps" })
    compare(text(item, "fleetMessage"), "Finalizing with omarchy-xps…")
    compare(text(item, "fleetCaption"), "✓ Fleet keys saved")

    // Inviter side shows outbound x/y packet progress while sending encrypted fleet keys.
    item.pairing = state("waiting_done", { initiator: true, peer_name: "lg-gram", transfer_sent: 2, transfer_total: 6 })
    compare(text(item, "fleetMessage"), "Sending encrypted fleet keys to lg-gram (2/6)…")
    compare(text(item, "fleetCaption"), "✓ Code matched")

    item.pairing = state("waiting_done", { initiator: true, peer_name: "lg-gram", peer_saved: true })
    compare(text(item, "fleetMessage"), "Finalizing with lg-gram…")
    compare(text(item, "fleetCaption"), "✓ Fleet keys received")
  }
}
