import QtQuick
import QtTest
import ".."
import "../Model.js" as Model

Item {
  width: 460; height: 640
  Component { id: settingsComponent; FleetSettings { width: 380 } }
  Component { id: iconComponent; FleetAdminIcon { width: 20; height: 20; ink: "#e6e6e6" } }
  Component {
    id: seatsComponent
    SeatsView {
      width: 416; animatePlacement: false
      presentation: ({ seats: { apple: [], omarchy: [] }, availableOmarchy: [{ address: "AA:BB:CC:DD:EE:02", label: "omarchy-mbp", kind: "omarchy", discovered: true, fleetEnrolled: false }], audioPeer: { label: "", kind: "", address: "" }, connectedToOmarchy: false, audioPlaying: false, appleOwnsAudio: false, omarchyOwnsAudio: false, audioDeviceAddress: "", appleSeatUnknown: false, appleTrayRemembered: false })
    }
  }

  TestCase {
    name: "FleetSettings"; when: windowShown
    function byName(item, name) {
      if (!item || item.objectName === name) return item || null
      for (var i = 0; i < item.children.length; i++) { var f = byName(item.children[i], name); if (f) return f }
      return null
    }

    function test_startAFleetCopyValidationPasteBoundsAndSubmit() {
      var item = createTemporaryObject(settingsComponent, parent); verify(item !== null); item.openMode("create"); wait(10)
      compare([byName(item, "fleetSettingsHeading").text, byName(item, "fleetSettingsCopy").text, byName(item, "fleetStaySignedIn").checked],
        ["Start a fleet", "Set an admin password for this fleet. Use it on any member computer to add or remove devices.", true])
      var first = byName(item, "fleetPassphraseInput"), second = byName(item, "fleetPassphraseSecond"), prim = byName(item, "fleetSettingsPrimary")
      verify(first.width <= item.width + 0.5 && prim.x + prim.width <= item.width + 0.5)
      var helper = Qt.createQmlObject('import QtQuick; TextEdit { visible: false }', item)
      helper.text = "vault-pass-99"; helper.selectAll(); helper.copy()
      first.forceActiveFocus(); keyClick(Qt.Key_V, Qt.ControlModifier | Qt.ShiftModifier); compare(first.text, "vault-pass-99")
      second.forceActiveFocus(); keyClick(Qt.Key_V, Qt.ControlModifier | Qt.ShiftModifier); compare(second.text, "vault-pass-99"); helper.destroy()
      var created = []; item.createRequested.connect(function(pw, stay) { created.push({ pw: pw, stay: stay }) })
      first.text = second.text = "12345"; prim.clicked(); verify(byName(item, "fleetSettingsError").text.indexOf("6 characters") >= 0); compare(created.length, 0)
      first.text = "secret"; second.text = "other1"; prim.clicked(); verify(byName(item, "fleetSettingsError").text.indexOf("do not match") >= 0); compare(created.length, 0)
      second.text = "secret"; prim.clicked(); compare(created, [{ pw: "secret", stay: true }])
    }

    function test_memberSignInAndIncomingJoinChallenge() {
      var item = createTemporaryObject(settingsComponent, parent, { incomingJoinPeer: "omarchy-mbp" }); item.openMode("signin"); wait(10)
      compare(byName(item, "fleetSettingsHeading").text, "Approve join request")
      verify(byName(item, "fleetSettingsCopy").text.indexOf("omarchy-mbp wants to join") >= 0)
      var unlocks = []; item.unlockRequested.connect(function(pw, stay) { unlocks.push({ pw: pw, stay: stay }) })
      byName(item, "fleetPassphraseInput").text = "secret"; byName(item, "fleetSettingsPrimary").clicked()
      compare(unlocks, [{ pw: "secret", stay: true }])
    }

    function test_fleetSettingsMembersRemovalAndSignOut() {
      var item = createTemporaryObject(settingsComponent, parent, { members: [{ address: "AA:BB:CC:DD:EE:01", label: "omarchy-xps", isLocal: true, nearby: true }, { address: "AA:BB:CC:DD:EE:02", label: "omarchy-mbp", isLocal: false, nearby: true }] })
      item.openMode("settings"); wait(10)
      compare([byName(item, "fleetMemberName0").text, byName(item, "fleetMemberRemove0").visible, byName(item, "fleetMemberName1").text, byName(item, "fleetMemberRemove1").visible],
        ["omarchy-xps (this computer)", false, "omarchy-mbp", true])
      var removals = []; item.removeRequested.connect(function(a) { removals.push(a) })
      byName(item, "fleetMemberRemove1").clicked(); wait(10)
      compare([item.mode, byName(item, "fleetSettingsHeading").text, byName(item, "fleetPassphraseInput").visible, byName(item, "fleetPassphraseSecond").visible, byName(item, "fleetPassphraseThird").visible],
        ["remove", "Remove omarchy-mbp?", false, false, false])
      byName(item, "fleetSettingsPrimary").clicked(); compare(removals, ["AA:BB:CC:DD:EE:02"])
      var closedCount = 0; item.closed.connect(function() { closedCount++ })
      item.openResult("Device removed", "omarchy-mbp was removed from your fleet.", "Fleet keys rotated. Other computers update when nearby."); wait(10)
      compare([byName(item, "fleetSettingsHeading").text, byName(item, "fleetSettingsResultMessage").text], ["Device removed", "omarchy-mbp was removed from your fleet."])
      byName(item, "fleetSettingsDone").clicked(); compare(closedCount, 1)
      item.openMode("settings"); var locked = 0; item.lockRequested.connect(function() { locked++ })
      byName(item, "fleetSignOutButton").clicked(); compare(locked, 1)
    }

    function test_adminIconEnrollCtaStatesAndRevalidatingGate() {
      var icon = createTemporaryObject(iconComponent, parent, { adminUnlocked: false }); verify(icon !== null); icon.adminUnlocked = true; verify(icon.adminUnlocked)
      var seats = createTemporaryObject(seatsComponent, parent, { fleetEnrolled: false, fleetLegacyMembers: [] }); wait(10)
      compare(byName(seats, "fleetEnrollButton").text, "Start a fleet")
      seats.fleetLegacyMembers = ["AA:BB:CC:DD:EE:02"]; wait(10); compare(byName(seats, "fleetEnrollButton").text, "Upgrade fleet")
      seats.fleetLegacyMembers = []; seats.fleetEnrolled = true; wait(10); compare(byName(seats, "fleetEnrollButton").text, "+ Add to fleet")
      seats.presentation = ({ seats: { apple: [], omarchy: [] }, availableOmarchy: [{ address: "AA:BB:CC:DD:EE:02", label: "omarchy-mbp", kind: "omarchy", discovered: true, fleetEnrolled: true }], audioPeer: { label: "", kind: "", address: "" }, connectedToOmarchy: false, audioPlaying: false, appleOwnsAudio: false, omarchyOwnsAudio: false, audioDeviceAddress: "", appleSeatUnknown: false, appleTrayRemembered: false })
      wait(10); compare(byName(seats, "fleetEnrollButton").text, "+ Add to fleet")
      seats.fleetEnrolled = false; wait(10); compare(byName(seats, "fleetEnrollButton").text, "Join fleet")
      var status = Model.parseStatus(JSON.stringify({ schema_version: 1, local_address: "AA:BB:CC:DD:EE:01", local_name: "omarchy-xps", fleet: { enrolled: false, revalidating: true }, devices: [{ address: "AA:BB:CC:DD:EE:02", label: "omarchy-mbp", kind: "omarchy", discovered: true, nearby: true, fleet_enrolled: false }] }))
      verify(status.ok); compare([status.fleet.enrolled, status.fleetRevalidating], [false, true])
      seats.fleetEnrolled = status.fleet.enrolled === true; seats.fleetRevalidating = status.fleetRevalidating; wait(10)
      compare([seats.showEnrollment, byName(seats, "fleetEnrollButton").visible], [false, false])
      seats.fleetRevalidating = false; seats.fleetEnrolled = true; wait(10)
      compare([seats.showEnrollment, byName(seats, "fleetEnrollButton").visible, byName(seats, "fleetEnrollButton").text], [true, true, "+ Add to fleet"])
    }

    function test_fleetOverlayGateRejectsInteractiveModesOnAuthorityLoss() {
      compare([
        Model.fleetOverlayAllowed("settings", { enrolled: true, revalidating: false, waiting_for_keyring: false }),
        Model.fleetOverlayAllowed("settings", { enrolled: false, revalidating: true, waiting_for_keyring: false }),
        Model.fleetOverlayAllowed("remove", { enrolled: false, revalidating: false, waiting_for_keyring: true }),
        Model.fleetOverlayAllowed("passwd", { enrolled: false, revalidating: false, waiting_for_keyring: false }),
        Model.fleetOverlayAllowed("create", { enrolled: false, revalidating: true, waiting_for_keyring: false }),
        Model.fleetOverlayAllowed("result", { enrolled: false, revalidating: true, waiting_for_keyring: false })
      ], [true, false, false, false, false, true])
    }
  }
}
