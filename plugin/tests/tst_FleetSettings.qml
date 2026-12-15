import QtQuick
import QtTest
import ".."
import "../Model.js" as Model

Item {
  width: 460; height: 640

  Component {
    id: settingsComponent
    FleetSettings { width: 380 }
  }

  Component {
    id: iconComponent
    FleetAdminIcon { width: 20; height: 20; ink: "#e6e6e6" }
  }

  Component {
    id: seatsComponent
    SeatsView {
      width: 416
      animatePlacement: false
      presentation: ({
        seats: { apple: [], omarchy: [] },
        availableOmarchy: [{ address: "AA:BB:CC:DD:EE:02", label: "omarchy-mbp", kind: "omarchy", discovered: true, fleetEnrolled: false }],
        audioPeer: { label: "", kind: "", address: "" },
        connectedToOmarchy: false, audioPlaying: false, appleOwnsAudio: false, omarchyOwnsAudio: false,
        audioDeviceAddress: "", appleSeatUnknown: false, appleTrayRemembered: false
      })
    }
  }

  TestCase {
    name: "FleetSettings"
    when: windowShown

    function byName(item, name) {
      if (!item) return null
      if (item.objectName === name) return item
      for (var i = 0; i < item.children.length; i++) {
        var found = byName(item.children[i], name)
        if (found) return found
      }
      return null
    }

    function test_startAFleetCopyValidationPasteBoundsAndSubmit() {
      var item = createTemporaryObject(settingsComponent, parent, { peerAddress: "AA:BB:CC:DD:EE:02", peerName: "omarchy-mbp" })
      verify(item !== null)
      item.openMode("create")
      wait(10)

      compare(byName(item, "fleetSettingsHeading").text, "Start a fleet")
      compare(byName(item, "fleetSettingsCopy").text, "Set an admin password for this fleet. Use it on any member computer to add or remove devices.")
      compare(byName(item, "fleetStaySignedIn").checked, true)

      var first = byName(item, "fleetPassphraseInput")
      var second = byName(item, "fleetPassphraseSecond")
      verify(first.width <= item.width + 0.5)
      verify(byName(item, "fleetSettingsPrimary").x + byName(item, "fleetSettingsPrimary").width <= item.width + 0.5)

      // Ctrl+Shift+V (sent by Omarchy's Super+V when a terminal sits behind the panel)
      var helper = Qt.createQmlObject('import QtQuick; TextEdit { visible: false }', item)
      helper.text = "vault-pass-99"
      helper.selectAll()
      helper.copy()
      first.forceActiveFocus()
      keyClick(Qt.Key_V, Qt.ControlModifier | Qt.ShiftModifier)
      compare(first.text, "vault-pass-99")
      second.forceActiveFocus()
      keyClick(Qt.Key_V, Qt.ControlModifier | Qt.ShiftModifier)
      compare(second.text, "vault-pass-99")
      helper.destroy()

      var created = []
      item.createRequested.connect(function(pw, stay) { created.push({ pw: pw, stay: stay }) })

      // Too short (< 6 chars)
      first.text = "12345"
      second.text = "12345"
      byName(item, "fleetSettingsPrimary").clicked()
      verify(byName(item, "fleetSettingsError").text.indexOf("6 characters") >= 0)
      compare(created.length, 0)

      // Mismatch
      first.text = "secret"
      second.text = "other1"
      byName(item, "fleetSettingsPrimary").clicked()
      verify(byName(item, "fleetSettingsError").text.indexOf("do not match") >= 0)
      compare(created.length, 0)

      // Valid 6-char passphrase succeeds
      second.text = "secret"
      byName(item, "fleetSettingsPrimary").clicked()
      compare(created.length, 1)
      compare(created[0].pw, "secret")
      compare(created[0].stay, true)
    }

    function test_memberSignInAndIncomingJoinChallenge() {
      var item = createTemporaryObject(settingsComponent, parent, { incomingJoinPeer: "omarchy-mbp" })
      item.openMode("signin")
      wait(10)

      compare(byName(item, "fleetSettingsHeading").text, "Approve join request")
      verify(byName(item, "fleetSettingsCopy").text.indexOf("omarchy-mbp wants to join") >= 0)

      var unlocks = []
      item.unlockRequested.connect(function(pw, stay) { unlocks.push({ pw: pw, stay: stay }) })
      byName(item, "fleetPassphraseInput").text = "secret"
      byName(item, "fleetSettingsPrimary").clicked()
      compare(unlocks.length, 1)
      compare(unlocks[0].pw, "secret")
      compare(unlocks[0].stay, true)
    }

    function test_fleetSettingsMembersRemovalAndSignOut() {
      var item = createTemporaryObject(settingsComponent, parent, {
        members: [
          { address: "AA:BB:CC:DD:EE:01", label: "omarchy-xps", isLocal: true, nearby: true },
          { address: "AA:BB:CC:DD:EE:02", label: "omarchy-mbp", isLocal: false, nearby: true }
        ]
      })
      item.openMode("settings")
      wait(10)

      compare(byName(item, "fleetMemberName0").text, "omarchy-xps (this computer)")
      compare(byName(item, "fleetMemberRemove0").visible, false)
      compare(byName(item, "fleetMemberName1").text, "omarchy-mbp")
      compare(byName(item, "fleetMemberRemove1").visible, true)

      var removals = []
      item.removeRequested.connect(function(addr) { removals.push(addr) })
      byName(item, "fleetMemberRemove1").clicked()
      wait(10)
      compare(item.mode, "remove")
      compare(byName(item, "fleetSettingsHeading").text, "Remove omarchy-mbp?")
      compare(byName(item, "fleetPassphraseInput").visible, false)
      compare(byName(item, "fleetPassphraseSecond").visible, false)
      compare(byName(item, "fleetPassphraseThird").visible, false)

      // One-click removal without password inputs
      byName(item, "fleetSettingsPrimary").clicked()
      compare(removals.length, 1)
      compare(removals[0], "AA:BB:CC:DD:EE:02")

      // Result confirmation screen closes on Done
      var closedCount = 0
      item.closed.connect(function() { closedCount += 1 })
      item.openResult("Device removed", "omarchy-mbp was removed from your fleet.", "Fleet keys rotated. Other computers update when nearby.")
      wait(10)
      compare(byName(item, "fleetSettingsHeading").text, "Device removed")
      compare(byName(item, "fleetSettingsResultMessage").text, "omarchy-mbp was removed from your fleet.")
      byName(item, "fleetSettingsDone").clicked()
      compare(closedCount, 1)

      // Sign out emits lockRequested
      item.openMode("settings")
      var locked = 0
      item.lockRequested.connect(function() { locked += 1 })
      byName(item, "fleetSignOutButton").clicked()
      compare(locked, 1)
    }

    function test_adminIconEnrollCtaStatesAndRevalidatingGate() {
      var icon = createTemporaryObject(iconComponent, parent, { adminUnlocked: false })
      verify(icon !== null)
      icon.adminUnlocked = true
      verify(icon.adminUnlocked)

      var seats = createTemporaryObject(seatsComponent, parent, { fleetEnrolled: false, fleetLegacyMembers: [] })
      wait(10)
      compare(byName(seats, "fleetEnrollButton").text, "Start a fleet")
      seats.fleetLegacyMembers = ["AA:BB:CC:DD:EE:02"]
      wait(10)
      compare(byName(seats, "fleetEnrollButton").text, "Upgrade fleet")
      seats.fleetLegacyMembers = []
      seats.fleetEnrolled = true
      wait(10)
      compare(byName(seats, "fleetEnrollButton").text, "+ Add to fleet")
      seats.presentation = ({
        seats: { apple: [], omarchy: [] },
        availableOmarchy: [{ address: "AA:BB:CC:DD:EE:02", label: "omarchy-mbp", kind: "omarchy", discovered: true, fleetEnrolled: true }],
        audioPeer: { label: "", kind: "", address: "" },
        connectedToOmarchy: false, audioPlaying: false, appleOwnsAudio: false, omarchyOwnsAudio: false,
        audioDeviceAddress: "", appleSeatUnknown: false, appleTrayRemembered: false
      })
      wait(10)
      // Already-enrolled host still shows "+ Add to fleet" even when peer advertises another fleet.
      compare(byName(seats, "fleetEnrollButton").text, "+ Add to fleet")
      seats.fleetEnrolled = false
      wait(10)
      compare(byName(seats, "fleetEnrollButton").text, "Join fleet")

      // Revalidating hides enrollment actions regardless of nearby peer fleet status, until confirmed.
      var status = Model.parseStatus(JSON.stringify({
        schema_version: 1,
        local_address: "AA:BB:CC:DD:EE:01",
        local_name: "omarchy-xps",
        fleet: { enrolled: false, revalidating: true },
        devices: [
          { address: "AA:BB:CC:DD:EE:02", label: "omarchy-mbp", kind: "omarchy", discovered: true, nearby: true, fleet_enrolled: false }
        ]
      }))
      verify(status.ok)
      compare(status.fleet.enrolled, false)
      compare(status.fleetRevalidating, true)

      seats.fleetEnrolled = status.fleet.enrolled === true
      seats.fleetRevalidating = status.fleetRevalidating
      wait(10)
      compare(seats.showEnrollment, false)
      compare(byName(seats, "fleetEnrollButton").visible, false)

      seats.fleetRevalidating = false
      seats.fleetEnrolled = true
      wait(10)
      compare(seats.showEnrollment, true)
      compare(byName(seats, "fleetEnrollButton").visible, true)
      compare(byName(seats, "fleetEnrollButton").text, "+ Add to fleet")
    }

    function test_fleetOverlayGateRejectsInteractiveModesOnAuthorityLoss() {
      compare(Model.fleetOverlayAllowed("settings", { enrolled: true, revalidating: false, waiting_for_keyring: false }), true)
      compare(Model.fleetOverlayAllowed("settings", { enrolled: false, revalidating: true, waiting_for_keyring: false }), false)
      compare(Model.fleetOverlayAllowed("remove", { enrolled: false, revalidating: false, waiting_for_keyring: true }), false)
      compare(Model.fleetOverlayAllowed("passwd", { enrolled: false, revalidating: false, waiting_for_keyring: false }), false)
      compare(Model.fleetOverlayAllowed("create", { enrolled: false, revalidating: true, waiting_for_keyring: false }), false)
      compare(Model.fleetOverlayAllowed("result", { enrolled: false, revalidating: true, waiting_for_keyring: false }), true)
    }
  }
}
