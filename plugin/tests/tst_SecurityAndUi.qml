import QtQuick
import QtTest
import Quickshell
import Quickshell.Io
import ".." as Pods

TestCase {
  id: test; name: "SecurityAndUi"; when: windowShown; visible: true; width: 460; height: 380
  Component { id: choice; Pods.FleetChoice { width: 420; peerName: "lg-gram" } }
  Component { id: seatsComp; Pods.SeatsView { width: 420 } }
  Component { id: icon; Pods.DeviceIcon { lineColor: "white"; screenFill: "black" } }
  Component { id: adapter; Pods.NativeNotification {} }
  Component { id: overlayComp; Pods.NotificationOverlay { width: 400; height: 80 } }
  Component { id: podsIcon; Pods.AirPodsIcon { iconSize: 128; pixelArt: true } }

  function init() { Transport.calls = []; Quickshell.commands = [] }
  function finishLast(out, code) { Transport.finish(Transport.calls.length - 1, out, code) }
  function invPres(ep, peer) { return { episode: ep, phase: "invite", visible: true, name: "Fleet invitation", variant: "fleet", battery: -1, artworkProgress: 1, text: { detail: peer + " is inviting you to join their fleet" } } }

  function test_fleetChoicePlainTextTransitionsAndBusyGuard() {
    var item = createTemporaryObject(choice, this, { peerName: "<img src='bad'>" }), ev = []
    compare(findChild(item, "fleetChoiceMessage").textFormat, Text.PlainText); verify(findChild(item, "fleetChoiceMessage").text.indexOf("<img") >= 0)
    item.leaveAndJoin.connect(function() { ev.push("leave") }); item.inviteInstead.connect(function() { ev.push("invite") }); item.dismiss.connect(function() { ev.push("dismiss") })
    compare([findChild(item, "fleetChoiceNo").text, findChild(item, "fleetChoiceYes").text], ["Invite instead", "Leave & join"])
    mouseClick(findChild(item, "fleetChoiceNo")); compare(ev, ["invite"])
    mouseClick(findChild(item, "fleetChoiceYes")); compare(ev, ["invite", "leave"])
    item.busy = true; verify(!findChild(item, "fleetChoiceYes").enabled && !findChild(item, "fleetChoiceNo").enabled)
    var inc = createTemporaryObject(choice, this, { incoming: true }), dismissed = 0; inc.dismiss.connect(function() { dismissed++ })
    compare(findChild(inc, "fleetChoiceNo").text, "Decline"); mouseClick(findChild(inc, "fleetChoiceNo")); compare(dismissed, 1)
  }

  function test_overlayRetirementVolumeAndLateReply() {
    var cover = createTemporaryObject(overlayComp, test, { presentation: { phase: "volume", artworkProgress: 1, variant: "max", name: "AirPods Max 2", battery: 92, volume: 25, text: { detail: "" } } })
    verify(findChild(cover, "notificationVolume").visible); fuzzyCompare(findChild(cover, "notificationRing").doneSweep, Math.PI * 2 * 0.92, 0.001)
    var art = findChild(cover, "notificationDotArtwork")
    compare([art.effectivePitchFor(1), art.dotSizeFor(art.effectivePitchFor(1), 1, 1), art.effectivePitchFor(2), art.dotSizeFor(art.effectivePitchFor(2), 1, 2)], [3, 2, 2.5, 1.5])
    fuzzyCompare(art.effectivePitchFor(1.5), 4 / 1.5, 0.001); fuzzyCompare(art.dotSizeFor(art.effectivePitchFor(1.5), 1, 1.5), 2 / 1.5, 0.001)
    var darkMax = art.renderFrame(13, 13); verify(darkMax.values.some(function(v) { return v > 0 })); compare(art.renderFrame(13, 13), darkMax)
    art.backgroundColor = "#f5f5f5"; art.foregroundColor = "#1a1a1a"
    var lightMax = art.renderFrame(13, 13); verify(lightMax !== darkMax && lightMax.tonal === true && darkMax.tonal === false && lightMax.values.some(function(v) { return v > 0 }))
    art.backgroundColor = "#1c1d26"; art.foregroundColor = "#e6e5df"
    cover.presentation = { phase: "playing", artworkProgress: 0.5, variant: "max", name: "AirPods Max 2", battery: 92, volume: -1, text: { detail: "Playing" } }
    var midMax = art.renderFrame(13, 13); verify(midMax !== darkMax && midMax.values.some(function(v) { return v > 0 }))
    cover.presentation = { phase: "playing", artworkProgress: 1, variant: "pro", name: "AirPods Pro 3", battery: 80, volume: -1, text: { detail: "Playing" } }
    verify(art.renderFrame(15, 15).values.some(function(v) { return v > 0 }) && art.renderFrame(12, 12).values.some(function(v) { return v > 0 }))
    cover.presentation = invPres("invite:0", "omarchy-xps")
    verify(findChild(cover, "notificationFleetIcon").visible && !findChild(cover, "notificationDotArtwork").visible && !findChild(cover, "notificationRing").visible)

    var n = createTemporaryObject(adapter, test, { bar: { position: "right", barSize: 28, barHidden: false, sessionLocked: false } })
    compare([n.topInset, n.rightInset, n.policyKnown, Transport.calls[0].command], [5, 33, false, ["omarchy-shell", "notifications", "isDnd"]])
    finishLast("off\n", 0); compare([n.policyKnown, n.doNotDisturb], [true, false])
    var v = function(ep) { return { episode: ep, phase: "connecting", visible: true, name: "AirPods", variant: "pro", battery: 92, artworkProgress: 0, text: { detail: "d" } } }
    n.sync(v(800)); compare(n.mapped, false); finishLast("", 1); compare([n.policyKnown, n.mapped, n.diagnostics().overlays, n.observation().failed], [false, false, 0, true])
    n.sync(v(850)); finishLast("unexpected\n", 0); compare([n.policyKnown, n.mapped, n.diagnostics().overlays, n.observation().failed], [false, false, 0, true])
    n.sync(v(900)); compare(n.mapped, false); finishLast("on\n", 0); compare([n.doNotDisturb, n.quieted, n.mapped, n.diagnostics().overlays], [true, true, false, 0])
    n.parseQuiet('{"dnd":false}'); n.sync(v(1000)); finishLast("off\n", 0); compare([n.observation().attached, n.observation().dismissed, n.diagnostics().overlays, n.diagnostics().publications], [true, false, 1, 1])
    var callsBeforeSameEp = Transport.calls.length; n.sync(Object.assign(v(1000), { phase: "playing" })); compare([Transport.calls.length, n.shownPresentation.phase, n.mapped], [callsBeforeSameEp, "playing", true])
    n.sync(invPres("invite:secret-1", "secret-peer")); compare([n.mapped, n.shownPresentation.phase, Transport.calls.length], [false, "playing", callsBeforeSameEp + 1])
    finishLast("on\n", 0); compare([n.doNotDisturb, n.mapped, n.diagnostics().overlays, n.shownPresentation.phase], [true, false, 0, "playing"])
    n.parseQuiet('{"dnd":false}'); n.sync(v(1900)); var staleIdx = Transport.calls.length - 1
    n.sync(v(2000)); Transport.finish(staleIdx, "off\n", 0); compare([n.mapped, Transport.calls.length], [false, staleIdx + 2])
    finishLast("off\n", 0); compare([n.diagnostics().publications, n.observation().attached], [2, true])
    var clicks = 0; n.activated.connect(function() { clicks++ })
    mouseClick(findChild(n, "fleetpodsToastClickArea")); compare([n.observation().dismissed, clicks], [true, 0])
    n.sync(invPres("invite:inv-1", "omarchy-xps")); finishLast("off\n", 0); compare([n.observation().attached, n.observation().dismissed], [true, false])
    mouseClick(findChild(n, "fleetpodsToastClickArea")); compare([n.observation().dismissed, clicks], [true, 1])
    n.notificationsEnabled = false; n.sync(invPres("invite:inv-2", "omarchy-xps")); compare([n.mapped, n.quieted, n.diagnostics().overlays], [false, true, 0])
    n.notificationsEnabled = true; n.sync(v(5000)); finishLast("off\n", 0); compare(n.mapped, true)
    n.close(false); compare([n.active, n.mapped], [false, true]); var callsBeforeReopen = Transport.calls.length
    n.sync(v(5000)); compare([n.mapped, Transport.calls.length], [false, callsBeforeReopen + 1])
    finishLast("on\n", 0); compare([n.doNotDisturb, n.mapped, n.diagnostics().overlays], [true, false, 0])
    n.parseQuiet('{"dnd":false}'); n.sync(v(6000)); finishLast("off\n", 0); compare(n.mapped, true)
    n.checkDnd(6000); finishLast("", 1); compare([n.policyKnown, n.mapped, n.diagnostics().overlays, n.observation().failed], [false, false, 0, true])
    n.sync(v(7000)); finishLast("off\n", 0); compare(n.mapped, true)
    n.parseQuiet('{"dnd":true}'); compare([n.mapped, n.quieted, n.diagnostics().overlays], [false, true, 0])
    n.close(true); compare([n.mapped, n.diagnostics().overlays], [false, 0])
  }

  function test_deviceGlowFollowsPlayback() {
    var known = createTemporaryObject(icon, test, { unknown: false, level: 2, playing: true }), unknown = createTemporaryObject(icon, test, { unknown: true, level: 2, playing: true })
    tryVerify(function() { return findChild(known, "halo").opacity === 1 && findChild(known, "musicNotes").opacity === 1 && findChild(unknown, "halo").opacity === 1 && findChild(unknown, "musicNotes").opacity === 1 }, 800)
    known.playing = unknown.playing = false
    tryVerify(function() { return findChild(known, "halo").opacity === 0 && findChild(unknown, "halo").opacity === 0 }, 800)
  }

  function test_closedPanelAndHeadsetNeverDropMeshFromAbove() {
    var closed = createTemporaryObject(podsIcon, this, { variant: "pro", caseState: "closed", animatePlacement: false })
    closed.caseState = ""; closed.animatePlacement = true; wait(20); compare([closed.budsIn, findChild(closed, "artworkMotion").y], [1, 0])
    var max = createTemporaryObject(podsIcon, this, { variant: "max", caseState: "closed", animatePlacement: true })
    max.caseState = ""; wait(20); compare([max.budsIn, findChild(max, "artworkMotion").y], [1, 0])
  }

  function test_occupantNameIsPlainTextAndUnderFullscreenSuppressesToast() {
    var view = createTemporaryObject(seatsComp, this, { presentation: { seats: { apple: [{ address: "AA:BB:CC:DD:EE:01", label: "<img src='bad'>", onAcl: true }], omarchy: [{ address: "11:22:33:44:55:02", label: "<b>xps</b>", onAcl: true }] }, availableApple: [], availableOmarchy: [], appleOwnsAudio: false, omarchyOwnsAudio: true, audioPlaying: false, connectedToOmarchy: true, appleSeatUnknown: false, audioSubtitle: "", audioDeviceAddress: "", omarchyTransitionLabel: "", attempt: { kind: "none" } } })
    wait(20); var appleName = findChild(view, "nameApple0"), omarchyName = findChild(view, "nameOmarchy0")
    verify(appleName !== null && omarchyName !== null)
    compare([appleName.textFormat, omarchyName.textFormat, appleName.text, omarchyName.text], [Text.PlainText, Text.PlainText, "<img src='bad'>", "<b>xps</b>"])
    var toast = createTemporaryObject(adapter, this, { notificationsEnabled: true, underFullscreen: true })
    compare([toast.blocked, toast.quieted], [true, true])
  }
}
