import QtQuick
import QtTest
import Quickshell
import Quickshell.Io
import ".." as Pods

TestCase {
  id: test; name: "SecurityAndUi"; when: windowShown; visible: true; width: 460; height: 380
  property int destroyedOverlays: 0
  Component { id: choice; Pods.FleetChoice { width: 420; peerName: "lg-gram" } }
  Component { id: seatsComp; Pods.SeatsView { width: 420 } }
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
    var n = createTemporaryObject(adapter, test, { bar: { position: "right", barSize: 28, barHidden: false, sessionLocked: false } })
    compare([n.topInset, n.rightInset, n.policyKnown], [5, 33, false])
    // Startup DND check ran; resolve it as "off".
    compare(Transport.calls[0].command, ["omarchy-shell", "notifications", "isDnd"])
    Transport.finish(0, "off\n", 0)
    compare([n.policyKnown, n.doNotDisturb], [true, false])
    var v = function(ep) { return { episode: ep, phase: "connecting", visible: true, name: "AirPods", variant: "pro", battery: 92, artworkProgress: 0, text: { summary: "s", body: "b", detail: "d" } } }
    // Failed policy lookup must fail closed (never reveal on non-zero exit or invalid output).
    n.sync(v(800), 800)
    compare(n.mapped, false)
    Transport.finish(1, "", 1)
    compare([n.policyKnown, n.mapped, n.diagnostics().overlays, n.observation(800).failed], [false, false, 0, true])
    n.sync(v(850), 850)
    Transport.finish(2, "unexpected\n", 0)
    compare([n.policyKnown, n.mapped, n.diagnostics().overlays, n.observation(850).failed], [false, false, 0, true])
    // Preflight DND check blocks reveal when Omarchy DND is active.
    n.sync(v(900), 900)
    compare(n.mapped, false)
    Transport.finish(3, "on\n", 0)
    compare([n.doNotDisturb, n.quieted, n.mapped, n.diagnostics().overlays], [true, true, false, 0])
    // Turning DND off via quiet.json allows subsequent overlay after preflight confirms "off".
    n.parseQuiet('{"dnd":false}')
    n.sync(v(1000), 1000)
    Transport.finish(4, "off\n", 0)
    compare([n.observation(1000).attached, n.observation(1000).dismissed, n.diagnostics().overlays, n.diagnostics().publications], [true, false, 1, 1])
    // Same-episode update stays mapped without spawning another DND check.
    var callsBeforeSameEp = Transport.calls.length
    n.sync(Object.assign(v(1000), { phase: "playing" }), 1200)
    compare([Transport.calls.length, n.shownPresentation.phase, n.mapped], [callsBeforeSameEp, "playing", true])
    // Replacing a visible toast with an invitation MUST re-run live DND check and never expose peer name during DND.
    var invSecret = { episode: "invite:secret-1", phase: "invite", visible: true, sticky: true, execArgv: ["omarchy-shell", "fleetpods", "open"], name: "Fleet invitation", variant: "fleet", battery: -1, artworkProgress: 1, text: { summary: "Fleet invitation", body: "secret-peer is inviting you to join their fleet", detail: "secret-peer is inviting you to join their fleet" } }
    n.sync(invSecret, 1500)
    compare([n.mapped, n.shownPresentation.phase, Transport.calls.length], [false, "playing", callsBeforeSameEp + 1])
    Transport.finish(Transport.calls.length - 1, "on\n", 0)
    compare([n.doNotDisturb, n.mapped, n.diagnostics().overlays, n.shownPresentation.phase], [true, false, 0, "playing"])
    // Stale in-flight DND check for episode 1900 cannot authorize a newer episode 2000; it must re-check.
    n.parseQuiet('{"dnd":false}')
    n.sync(v(1900), 1900)
    var staleIdx = Transport.calls.length - 1
    n.sync(v(2000), 2000)
    Transport.finish(staleIdx, "off\n", 0)
    compare([n.mapped, Transport.calls.length], [false, staleIdx + 2])
    Transport.finish(staleIdx + 1, "off\n", 0)
    compare([n.diagnostics().publications, n.observation(2000).attached], [2, true])
    var clicks = 0; n.activated.connect(function() { clicks++ })
    mouseClick(findChild(n, "fleetpodsToastClickArea"))
    compare([n.observation(2000).dismissed, clicks], [true, 0])
    var inv = { episode: "invite:inv-1", phase: "invite", visible: true, sticky: true, execArgv: ["omarchy-shell", "fleetpods", "open"], name: "Fleet invitation", variant: "fleet", battery: -1, artworkProgress: 1, text: { summary: "Fleet invitation", body: "omarchy-xps is inviting you to join their fleet", detail: "omarchy-xps is inviting you to join their fleet" } }
    n.sync(inv, 3000)
    Transport.finish(Transport.calls.length - 1, "off\n", 0)
    compare([n.observation(3000).attached, n.observation(3000).dismissed], [true, false])
    mouseClick(findChild(n, "fleetpodsToastClickArea"))
    compare([n.observation(3000).dismissed, clicks], [true, 1])
    // Disabling FleetPods notifications immediately unmaps and blocks invites.
    n.notificationsEnabled = false
    n.sync(Object.assign({}, inv, { episode: "invite:inv-2" }), 4000)
    compare([n.mapped, n.quieted, n.diagnostics().overlays], [false, true, 0])
    // Re-enabling notifications, then toggling DND mid-toast immediately unmaps it.
    n.notificationsEnabled = true
    n.sync(v(5000), 5000)
    Transport.finish(Transport.calls.length - 1, "off\n", 0)
    compare(n.mapped, true)
    // Closing fade must not allow the same episode to re-open without a fresh DND check.
    n.close(false)
    compare([n.active, n.mapped], [false, true])
    var callsBeforeReopen = Transport.calls.length
    n.sync(v(5000), 5050)
    compare([n.mapped, Transport.calls.length], [false, callsBeforeReopen + 1])
    Transport.finish(Transport.calls.length - 1, "on\n", 0)
    compare([n.doNotDisturb, n.mapped, n.diagnostics().overlays], [true, false, 0])
    // Active toast also fails closed when a mid-toast live DND check returns an error or "on".
    n.parseQuiet('{"dnd":false}')
    n.sync(v(6000), 6000)
    Transport.finish(Transport.calls.length - 1, "off\n", 0)
    compare(n.mapped, true)
    n.checkDnd(6000)
    Transport.finish(Transport.calls.length - 1, "", 1)
    compare([n.policyKnown, n.mapped, n.diagnostics().overlays, n.observation(6000).failed], [false, false, 0, true])
    n.sync(v(7000), 7000)
    Transport.finish(Transport.calls.length - 1, "off\n", 0)
    compare(n.mapped, true)
    n.parseQuiet('{"dnd":true}')
    compare([n.mapped, n.quieted, n.diagnostics().overlays], [false, true, 0])
    n.close(true)
    compare([n.mapped, n.diagnostics().overlays], [false, 0])
  }

  function test_deviceGlowFollowsPlayback() {
    var item = createTemporaryObject(icon, this, { level: 2, playing: true })
    tryCompare(findChild(item, "halo"), "opacity", 1, 800)
    tryCompare(findChild(item, "musicNotes"), "opacity", 1, 800)
    item.playing = false
    tryCompare(findChild(item, "halo"), "opacity", 0, 800)

    var unknown = createTemporaryObject(icon, this, { unknown: true, level: 2, playing: true })
    tryCompare(findChild(unknown, "halo"), "opacity", 1, 800)
    tryCompare(findChild(unknown, "musicNotes"), "opacity", 1, 800)
    unknown.playing = false
    tryCompare(findChild(unknown, "halo"), "opacity", 0, 800)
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

  function test_occupantNameIsPlainTextAndUnderFullscreenSuppressesToast() {
    var view = createTemporaryObject(seatsComp, this, {
      presentation: {
        seats: {
          apple: [{ address: "AA:BB:CC:DD:EE:01", label: "<img src='bad'>", onAcl: true }],
          omarchy: [{ address: "11:22:33:44:55:02", label: "<b>xps</b>", onAcl: true }]
        },
        availableApple: [], availableOmarchy: [],
        appleOwnsAudio: false, omarchyOwnsAudio: true, audioPlaying: false,
        connectedToOmarchy: true, appleSeatUnknown: false, audioSubtitle: "", audioDeviceAddress: "",
        omarchyTransitionLabel: "", attempt: { kind: "none" }
      }
    })
    wait(20)
    var appleName = findChild(view, "nameApple0")
    var omarchyName = findChild(view, "nameOmarchy0")
    verify(appleName !== null && omarchyName !== null)
    compare(appleName.textFormat, Text.PlainText)
    compare(omarchyName.textFormat, Text.PlainText)
    compare(appleName.text, "<img src='bad'>")
    compare(omarchyName.text, "<b>xps</b>")

    var toast = createTemporaryObject(adapter, this, { notificationsEnabled: true, underFullscreen: true })
    compare(toast.blocked, true)
    compare(toast.quieted, true)
  }
}
