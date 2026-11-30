import QtQuick
import QtTest
import Quickshell
import Quickshell.Io
import ".." as Pods

TestCase {
  id: test; name: "SecurityAndUi"; when: windowShown; visible: true; width: 460; height: 380
  property int destroyedOverlays: 0
  Component { id: choice; Pods.FleetChoice { width: 420; peerName: "lg-gram" } }
  Component { id: icon; Pods.DeviceIcon { lineColor: "white"; screenFill: "black" } }
  Component { id: adapter; Pods.NativeNotification {} }
  Component { id: overlayComp; Pods.NotificationOverlay { Component.onDestruction: test.destroyedOverlays++ } }
  Component {
    id: cardComp
    Rectangle {
      width: 400; height: 80; color: "#ff00ff"
      property real contentOpacity: 1; property bool redacted: false; property real textOffset: 0; property real textBlock: 40; property alias slot: slot
      Item { id: slot; x: 12; y: 20; width: 40; height: 40 }
    }
  }
  Component {
    id: ctrlComp
    QtObject {
      property string phase: "playing"; property real artworkProgress: 1; property string variant: "max"
      property var input: ({ name: "AirPods Max 2", battery: 92 })
      readonly property var presentation: ({ phase: phase, artworkProgress: artworkProgress, variant: variant, name: input.name, battery: input.battery, text: { detail: phase } })
    }
  }

  function init() { Transport.calls = []; Quickshell.commands = [] }

  function test_peerNameIsPlainText() {
    var item = createTemporaryObject(choice, this, { peerName: "<img src='bad'>", stage: "invite" })
    compare(findChild(item, "fleetChoiceMessage").textFormat, Text.PlainText)
    verify(findChild(item, "fleetChoiceMessage").text.indexOf("<img") >= 0)
  }

  function test_fleetChoiceTransitionsAndBusyGuard() {
    var item = createTemporaryObject(choice, this), ev = []
    item.leaveAndJoin.connect(function() { ev.push("leave") })
    item.inviteInstead.connect(function() { ev.push("invite") })
    item.dismiss.connect(function() { ev.push("dismiss") })
    mouseClick(findChild(item, "fleetChoiceNo"))
    mouseClick(findChild(item, "fleetChoiceYes"))
    compare(ev, ["invite"])
    item.busy = true
    verify(!findChild(item, "fleetChoiceYes").enabled && !findChild(item, "fleetChoiceNo").enabled)
    var inc = createTemporaryObject(choice, this, { incoming: true }), dismissed = 0
    inc.dismiss.connect(function() { dismissed++ })
    mouseClick(findChild(inc, "fleetChoiceNo")); compare(dismissed, 1)
  }

  function test_overlayRetirementVolumeAndLateReply() {
    var card = createTemporaryObject(cardComp, test), ctrl = createTemporaryObject(ctrlComp, test)
    var cover = createTemporaryObject(overlayComp, card, { source: ctrl, width: 400, height: 80, contentOpacity: Qt.binding(function() { return card.contentOpacity }) })
    var d0 = destroyedOverlays
    cover.retire(); ctrl.phase = "connecting"; ctrl.variant = "pro"
    compare([cover.presentation.phase, cover.presentation.variant, destroyedOverlays], ["playing", "max", d0])
    cover.presentation = { phase: "volume", artworkProgress: 1, variant: "max", name: "AirPods Max 2", battery: 92, volume: 25, text: { detail: "" } }
    verify(findChild(cover, "notificationVolume").visible)
    fuzzyCompare(findChild(cover, "notificationRing").doneSweep, Math.PI * 2 * 0.92, 0.001)
    var art = findChild(cover, "notificationDotArtwork")
    verify(art.renderFrame(16, 16).values.some(function(v) { return v > 0 }))
    cover.presentation = { phase: "playing", artworkProgress: 1, variant: "pro", name: "AirPods Pro 3", battery: 80, volume: -1, text: { detail: "Playing" } }
    verify(art.renderFrame(16, 16).values.some(function(v) { return v > 0 }))
    cover.presentation = { phase: "invite", artworkProgress: 1, variant: "fleet", name: "Fleet invitation", battery: -1, volume: -1, text: { detail: "omarchy-xps is inviting you to join their fleet" } }
    verify(findChild(cover, "notificationFleetIcon").visible)
    verify(!findChild(cover, "notificationDotArtwork").visible && !findChild(cover, "notificationRing").visible)
    card.destroy(); tryCompare(test, "destroyedOverlays", d0 + 1)
    var n = createTemporaryObject(adapter, test)
    var v = function(ep) { return { episode: ep, phase: "connecting", visible: true, name: "AirPods", variant: "pro", battery: 92, artworkProgress: 0, text: { summary: "s", body: "b", detail: "d" } } }
    n.sync(v(1000), 1000); n.sync(v(2000), 2000); Transport.finish(0, 41, 0)
    compare(n.observation(2000).failed, false)
    n.sync(v(2000), 2000); compare([Transport.calls.length, Quickshell.commands[0].slice(-2)], [2, ["u", "41"]])
    Transport.finish(1, 42, 0)
    n.sync({ episode: "invite:inv-1", phase: "invite", visible: true, sticky: true, execArgv: ["omarchy-shell", "fleetpods", "open"], name: "Fleet invitation", variant: "fleet", battery: -1, artworkProgress: 1, text: { summary: "Fleet invitation", body: "omarchy-xps is inviting you to join their fleet", detail: "omarchy-xps is inviting you to join their fleet" } }, 3000)
    var cmd = Transport.calls[Transport.calls.length - 1].command
    verify(cmd.indexOf("omarchy-sticky") >= 0 && cmd.indexOf("omarchy-exec-argv") >= 0)
    compare(cmd[cmd.length - 1], "0")
  }

  function test_deviceGlowFollowsPlayback() {
    var item = createTemporaryObject(icon, this, { level: 2, playing: true })
    tryCompare(findChild(item, "halo"), "opacity", 1, 800)
    tryCompare(findChild(item, "musicNotes"), "opacity", 1, 800)
    item.playing = false
    tryCompare(findChild(item, "halo"), "opacity", 0, 800)
  }

  Component { id: podsIcon; Pods.AirPodsIcon { iconSize: 128; pixelArt: true } }

  function test_closedPanelAndHeadsetNeverDropMeshFromAbove() {
    var closed = createTemporaryObject(podsIcon, this, { variant: "pro", caseState: "closed", animatePlacement: false })
    closed.caseState = ""
    closed.animatePlacement = true
    wait(20)
    compare(closed.budsIn, 1)
    compare(findChild(closed, "artworkMotion").y, 0)

    var max = createTemporaryObject(podsIcon, this, { variant: "max", caseState: "closed", animatePlacement: true })
    max.caseState = ""
    wait(20)
    compare(max.budsIn, 1)
    compare(findChild(max, "artworkMotion").y, 0)
  }
}
