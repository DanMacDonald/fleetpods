import QtQuick
import QtTest
import ".." as Pods

TestCase {
  name: "ReconnectSeat"; when: windowShown; visible: true; width: 440; height: 520
  Component { id: view; Pods.SeatsView { width: 440; height: implicitHeight; fontFamily: "monospace"; podsVariant: "pro" } }
  function basePres(over) {
    return Object.assign({ seats: { apple: [], omarchy: [] }, availableApple: [], availableOmarchy: [], appleElsewhere: false, appleElsewherePlaying: false, appleSeatUnknown: false, appleTrayAvailable: true, appleTrayRemembered: false, appleOwnsAudio: false, omarchyOwnsAudio: false, audioPlaying: false, connectedToOmarchy: false, audioDeviceAddress: "", omarchyTransitionLabel: "", attempt: { kind: "none" }, incomingOmarchyAddress: "" }, over)
  }

  function test_seatsOccupantsAudioActionsAndPromotion() {
    var iphone = { address: "02:00:00:00:00:02", label: "iPhone", onAcl: true }, xps = { address: "02:00:00:00:00:01", label: "omarchy-xps", onAcl: true }
    var peer = { address: "02:00:00:00:00:09", label: "lg-gram", discovered: true, fleetEnrolled: false }, other = { address: "AA:BB:CC:DD:EE:02", label: "AirPods Max", isHeadset: true, headsetWorn: false, caseState: "" }
    var pres = function(appleList) { return basePres({ seats: { apple: appleList, omarchy: [xps] }, availableOmarchy: [peer], connectedToOmarchy: true, appleOwnsAudio: true, audioPlaying: true, audioDeviceAddress: iphone.address }) }
    var item = createTemporaryObject(view, this, { reconnectEnabled: true, animatePlacement: false, presentation: pres([iphone]), primaryAccessoryAddress: "AA:BB:CC:DD:EE:01", nearbyAccessory: other })
    wait(100)
    var mesh = findChild(item, "budsMesh"), pos = mesh.mapToItem(item, 0, 0)
    fuzzyCompare(pos.x * mesh.pixelRatio, Math.round(pos.x * mesh.pixelRatio), 0.001); fuzzyCompare(pos.y * mesh.pixelRatio, Math.round(pos.y * mesh.pixelRatio), 0.001)
    compare([findChild(item, "appleSeat").occupantLabel, findChild(item, "omarchySeat").occupantLabel], ["iPhone", "omarchy-xps"])
    verify(findChild(item, "seatGlowApple").visible && !findChild(item, "seatGlowOmarchy").visible)
    var dev = findChild(item, "deviceApple0"); compare(dev.level, 2); verify(findChild(dev, "musicNotes").emitting)
    var reconnected = 0, omarchyClicks = 0, enrolled = null
    item.reconnectClicked.connect(function() { reconnected++ }); item.omarchyClicked.connect(function() { omarchyClicks++ }); item.enrollClicked.connect(function(a, n, e) { enrolled = [a, n, e] })
    item.presentation = pres([]); item.activateApple(); compare(reconnected, 1)
    item.reconnectBusy = true; item.activateApple(); mouseClick(findChild(item, "seatClickOmarchy")); compare([reconnected, omarchyClicks], [1, 0])
    item.reconnectBusy = false; mouseClick(findChild(item, "seatClickOmarchy")); compare(omarchyClicks, 1)
    item.pairingRequired = true; item.activateApple(); mouseClick(findChild(item, "seatClickOmarchy")); compare([reconnected, omarchyClicks], [1, 1])
    findChild(item, "fleetEnrollButton").clicked(); compare(enrolled, [peer.address, "lg-gram", false])
    item.pairingRequired = false; verify(findChild(item, "nearbyAccessoryArtwork").visible)
    item.primaryAccessoryAddress = other.address; item.podsVariant = "max"; item.nearbyAccessory = null
    tryCompare(item, "presentedPrimaryAddress", other.address, 500); compare(findChild(item, "seatPodsArtwork").variant, "max")
  }

  function test_playingUnknownAppleMorphsInPlaceToIphone() {
    var iphone = { address: "28:02:2E:BF:7F:7D", label: "iPhone", onAcl: true }, xps = { address: "A8:72:4D:0C:7C:EE", label: "omarchy-xps", onAcl: true }
    var item = createTemporaryObject(view, this, { presentation: basePres({ availableApple: [iphone], availableOmarchy: [xps], appleElsewhere: true, appleElsewherePlaying: true, appleSeatUnknown: true, appleTrayRemembered: true, omarchyTransitionLabel: "Connecting…", attempt: { kind: "connecting" } }), localAddress: xps.address, animatePlacement: false })
    var appleSeat = findChild(item, "appleSeat"); appleSeat.unknownPhase = "shown"
    verify(appleSeat.unknownShownAt > 0 && appleSeat.unknownMorphPlaying)
    tryVerify(function() { return findChild(findChild(item, "unknownBadgeApple"), "musicNotes").emitting }, 500)
    item.presentation = basePres({ seats: { apple: [], omarchy: [xps] }, availableApple: [iphone], connectedToOmarchy: true }); wait(30)
    item.presentation = basePres({ seats: { apple: [iphone], omarchy: [xps] }, appleOwnsAudio: true, audioPlaying: true, connectedToOmarchy: true, audioDeviceAddress: iphone.address })
    verify(appleSeat.unknownMorphing); wait(30); verify(!appleSeat.arriving)
    tryCompare(appleSeat, "unknownMorphing", false, 800); compare(appleSeat.occupantLabel, "iPhone")
  }

  function test_ownerStaysRightWithContinuousEffectsAcrossHandover() {
    var gram = { address: "D0:C6:37:2F:D0:9F", label: "lg-gram", onAcl: true }, xps = { address: "A8:72:4D:0C:7C:EE", label: "omarchy-xps", onAcl: true }, mbp = { address: "70:13:84:E6:89:84", label: "omarchy-mbp", onAcl: true }
    var pres = function(over) { return basePres(Object.assign({ omarchyOwnsAudio: true, audioPlaying: true, connectedToOmarchy: true, linuxHeld: true, viewOwnershipUnknown: false, audioDeviceAddress: mbp.address }, over)) }
    var live = createTemporaryObject(view, this, { presentation: pres({ seats: { apple: [], omarchy: [mbp] }, availableOmarchy: [xps, gram], attempt: { kind: "connecting" }, incomingOmarchyAddress: xps.address }), localAddress: mbp.address, animatePlacement: true })
    var liveSeat = findChild(live, "omarchySeat"), mbpIcon = findChild(liveSeat, "deviceOmarchy0"), mbpHalo = findChild(mbpIcon, "halo"), mbpNotes = findChild(mbpIcon, "musicNotes")
    tryVerify(function () { return mbpNotes.emitting && Math.abs(mbpHalo.opacity - 1) <= 0.02 }, 500)
    var drops = 0; mbpNotes.emittingChanged.connect(function () { if (!mbpNotes.emitting) ++drops })
    live.presentation = pres({ seats: { apple: [], omarchy: [xps, mbp] }, availableOmarchy: [gram] })
    for (var i = 0; i < 4; ++i) { wait(30); compare([findChild(liveSeat, "deviceOmarchy1"), mbpNotes.emitting, mbpIcon.parent.parent.opacity], [mbpIcon, true, 1]); fuzzyCompare(mbpHalo.opacity, 1, 0.02) }
    compare([liveSeat.occupantLabel, liveSeat.occupantTwoLabel], ["omarchy-xps", "omarchy-mbp"]); verify(mbpIcon.parent.parent.x > liveSeat.width / 2)
    live.presentation = pres({ seats: { apple: [], omarchy: [mbp] }, availableOmarchy: [gram, xps], attempt: { kind: "switching" }, incomingOmarchyAddress: gram.address }); wait(60)
    compare(findChild(liveSeat, "deviceOmarchy0"), mbpIcon); verify(liveSeat.holdRight && mbpIcon.parent.parent.x > liveSeat.width / 2 && mbpNotes.emitting); fuzzyCompare(mbpHalo.opacity, 1, 0.02)
    live.presentation = pres({ seats: { apple: [], omarchy: [gram, mbp] }, availableOmarchy: [xps] })
    for (var j = 0; j < 4; ++j) { wait(30); compare([findChild(liveSeat, "deviceOmarchy1"), mbpNotes.emitting, mbpIcon.parent.parent.opacity], [mbpIcon, true, 1]); verify(mbpIcon.parent.parent.x > liveSeat.width / 2); fuzzyCompare(mbpHalo.opacity, 1, 0.02) }
    compare([liveSeat.occupantLabel, liveSeat.occupantTwoLabel, liveSeat.holdRight, drops], ["lg-gram", "omarchy-mbp", false, 0])

    var take = createTemporaryObject(view, this, { presentation: pres({ seats: { apple: [], omarchy: [mbp] }, availableOmarchy: [xps, gram], attempt: { kind: "switching" }, incomingOmarchyAddress: xps.address }), localAddress: xps.address, animatePlacement: true })
    var takeSeat = findChild(take, "omarchySeat"), prevIcon = findChild(takeSeat, "deviceOmarchy0"); wait(60)
    var rightX = prevIcon.mapToItem(takeSeat, prevIcon.width / 2, 0).x; verify(rightX > takeSeat.width / 2)
    take.presentation = pres({ seats: { apple: [], omarchy: [mbp, xps] }, availableOmarchy: [gram], audioDeviceAddress: xps.address })
    wait(160)
    var midX = prevIcon.mapToItem(takeSeat, prevIcon.width / 2, 0).x
    verify(midX < rightX - 10, "previous owner should slide left while incoming owner glides down (rightX=" + rightX + ", midX=" + midX + ")")
    wait(400)
    verify(prevIcon.mapToItem(takeSeat, prevIcon.width / 2, 0).x < takeSeat.width / 2)

    var seatView = createTemporaryObject(view, this, { presentation: pres({ seats: { apple: [], omarchy: [mbp, xps] }, availableOmarchy: [gram] }), localAddress: xps.address, animatePlacement: false }); wait(20)
    var seat = findChild(seatView, "omarchySeat"), first = findChild(seat, "deviceOmarchy0").parent.parent, second = findChild(seat, "deviceOmarchy1").parent.parent
    compare([seat.occupantLabel, seat.occupantTwoLabel], ["omarchy-xps", "omarchy-mbp"]); verify(second.x > seat.width / 2)
    seatView.presentation = pres({ seats: { apple: [], omarchy: [mbp] }, availableOmarchy: [gram, xps], connectedToOmarchy: false, attempt: { kind: "switching" }, incomingOmarchyAddress: gram.address }); wait(20)
    verify(seat.pairIncoming && seat.holdRight && first.x > seat.width / 2)
    seatView.presentation = pres({ seats: { apple: [], omarchy: [mbp, gram] }, availableOmarchy: [xps], connectedToOmarchy: false }); wait(20); compare([seat.occupantLabel, seat.occupantTwoLabel], ["lg-gram", "omarchy-mbp"])
    seatView.presentation = pres({ seats: { apple: [], omarchy: [mbp] }, availableOmarchy: [xps, gram], connectedToOmarchy: false, attempt: { kind: "switching" }, incomingOmarchyAddress: xps.address }); wait(20); verify(seat.holdRight && first.x > seat.width / 2)
    seatView.presentation = pres({ seats: { apple: [], omarchy: [mbp] }, availableOmarchy: [xps, gram], connectedToOmarchy: false, attempt: { kind: "connecting" }, incomingOmarchyAddress: xps.address }); wait(20); verify(seat.pairIncoming && seat.holdRight && first.x > seat.width / 2)
    seatView.presentation = pres({ seats: { apple: [], omarchy: [mbp] }, availableOmarchy: [xps, gram], connectedToOmarchy: false, attempt: { kind: "none" }, incomingOmarchyAddress: "" }); wait(250); verify(seat.holdRight && first.x > seat.width / 2)
    seatView.presentation = pres({ seats: { apple: [], omarchy: [xps, mbp] }, availableOmarchy: [gram], connectedToOmarchy: true }); wait(20); compare([seat.occupantLabel, seat.occupantTwoLabel, seat.holdRight], ["omarchy-xps", "omarchy-mbp", false])
    seatView.localAddress = mbp.address
    seatView.presentation = pres({ seats: { apple: [], omarchy: [mbp] }, availableOmarchy: [gram, xps] }); wait(20); verify(seat.holdRight && first.x > seat.width / 2)
    seatView.presentation = pres({ seats: { apple: [], omarchy: [gram, mbp] }, availableOmarchy: [xps] }); wait(20); compare([seat.occupantLabel, seat.occupantTwoLabel, seat.holdRight], ["lg-gram", "omarchy-mbp", false])
    seatView.presentation = pres({ seats: { apple: [], omarchy: [xps, mbp] }, availableOmarchy: [] }); wait(20)
    seatView.presentation = pres({ seats: { apple: [], omarchy: [mbp] }, availableOmarchy: [xps] }); wait(20); verify(!seat.holdRight)
  }

  function test_connectingTrayDevicePulsesThenHoldsThroughGlideAndFadesOnArrival() {
    var gram = { address: "D0:C6:37:2F:D0:9F", label: "lg-gram", onAcl: true }, xps = { address: "A8:72:4D:0C:7C:EE", label: "omarchy-xps", onAcl: true }, mbp = { address: "70:13:84:E6:89:84", label: "omarchy-mbp", onAcl: true }
    var iphone = { address: "28:02:2E:BF:7F:7D", label: "iPhone", onAcl: false }, mac = { address: "F0:2F:4B:14:DE:29", label: "MacBook Pro", onAcl: false }
    var pres = function(over) { return basePres(Object.assign({ seats: { apple: [], omarchy: [mbp] }, availableApple: [iphone, mac], availableOmarchy: [gram, xps], omarchyOwnsAudio: true, audioPlaying: true, audioDeviceAddress: mbp.address, omarchyTransitionLabel: "Switching…", attempt: { kind: "switching" }, incomingOmarchyAddress: gram.address }, over)) }
    var item = createTemporaryObject(view, this, { presentation: pres({}), localAddress: xps.address, animatePlacement: false })
    var w0 = findChild(item, "waitingOmarchy0"), w1 = findChild(item, "waitingOmarchy1"), gramTile = w0.label === "lg-gram" ? w0 : w1, xpsTile = w0.label === "omarchy-xps" ? w0 : w1
    verify(gramTile.connecting && !xpsTile.connecting)
    var gramPulse = findChild(gramTile, "connectingPulse"), xpsPulse = findChild(xpsTile, "connectingPulse")
    tryVerify(function() { return gramPulse.visible && gramPulse.opacity > 0.2 }, 500); verify(!xpsPulse.visible)
    item.presentation = pres({ seats: { apple: [], omarchy: [mbp, gram] }, availableOmarchy: [xps], omarchyTransitionLabel: "", attempt: { kind: "none" }, incomingOmarchyAddress: "" }); wait(150)
    var xpsOnly = findChild(item, "waitingOmarchy0"); verify(!xpsOnly.connecting && !findChild(xpsOnly, "connectingPulse").visible)
    var gramSeatedIcon = findChild(item, "deviceOmarchy0"); compare(gramSeatedIcon.pulseState, 3); fuzzyCompare(gramSeatedIcon.pulseOpacity, 1, 0.02); verify(findChild(gramSeatedIcon, "connectingPulse").visible)
    wait(150); fuzzyCompare(gramSeatedIcon.pulseOpacity, 1, 0.02); tryCompare(gramSeatedIcon, "pulseState", 0, 550); verify(!findChild(gramSeatedIcon, "connectingPulse").visible)
    var a0 = findChild(item, "waitingApple0"), a1 = findChild(item, "waitingApple1"); verify(!a0.connecting && !a1.connecting)
    item.reconnectBusy = true; var phoneTile = a0.phone ? a0 : a1, macTile = a0.phone ? a1 : a0; verify(phoneTile.connecting && macTile.connecting)
    var phonePulse = findChild(phoneTile, "connectingPulse"), macPulse = findChild(macTile, "connectingPulse")
    tryVerify(function() { return phonePulse.visible && phonePulse.opacity > 0.2 && macPulse.visible && macPulse.opacity > 0.2 }, 500)
    item.reconnectBusy = false; wait(40); verify(!phoneTile.connecting && !macTile.connecting); tryCompare(phonePulse, "visible", false, 400); tryCompare(macPulse, "visible", false, 400)
  }

  function test_backgroundSeatSwitchReplacesUninvolvedTrayDeviceAndGlidesIncomingForward() {
    var iphone = { address: "28:02:2E:BF:7F:7D", label: "iPhone", onAcl: true }, gram = { address: "D0:C6:37:2F:D0:9F", label: "lg-gram", onAcl: true }
    var xps = { address: "A8:72:4D:0C:7C:EE", label: "omarchy-xps", onAcl: true }, mbp = { address: "70:13:84:E6:89:84", label: "omarchy-mbp", onAcl: true }
    var pres = function(over) { return basePres(Object.assign({ appleOwnsAudio: true, audioPlaying: true, audioDeviceAddress: iphone.address }, over)) }
    // Case 0: mbp (slot 0) takes seat from xps -> lg-gram returns to slot 1 sliding in from the right.
    // Case 1: gram (slot 1) takes seat from xps -> omarchy-mbp returns to slot 0 sliding in from the left.
    var cases = [
      { inc: mbp, other: gram, incSlot: 0, retSlot: 1, finalTray: ["omarchy-xps", "lg-gram"], saved: [gram.address, mbp.address] },
      { inc: gram, other: mbp, incSlot: 1, retSlot: 0, finalTray: ["omarchy-mbp", "omarchy-xps"], saved: [gram.address, mbp.address] },
    ]
    for (var c = 0; c < cases.length; ++c) {
      var tc = cases[c], otherSlot = 1 - tc.incSlot
      var item = createTemporaryObject(view, this, { presentation: pres({ seats: { apple: [iphone], omarchy: [xps] }, availableOmarchy: [gram, mbp], connectedToOmarchy: true }), savedOrders: { omarchy: { tray: tc.saved } }, localAddress: xps.address, animatePlacement: true })
      wait(60)
      compare([findChild(item, "waitingOmarchy0").label, findChild(item, "waitingOmarchy1").label], ["omarchy-mbp", "lg-gram"])
      item.presentation = pres({ seats: { apple: [iphone], omarchy: [] }, availableOmarchy: [gram, mbp, xps], connectedToOmarchy: false, omarchyTransitionLabel: "Switching…", attempt: { kind: "switching" }, incomingOmarchyAddress: tc.inc.address })
      wait(120)
      var incTile = findChild(item, "waitingOmarchy" + tc.incSlot), xpsTile = findChild(item, "waitingOmarchy" + otherSlot)
      compare([xpsTile.label, incTile.label, incTile.connecting], ["omarchy-xps", tc.inc.label, true])
      item.presentation = pres({ seats: { apple: [iphone], omarchy: [tc.inc] }, availableOmarchy: [xps, tc.other], connectedToOmarchy: false, omarchyTransitionLabel: "", attempt: { kind: "none" }, incomingOmarchyAddress: "" })
      wait(80)
      var omSeat = findChild(item, "omarchySeat"), seated = findChild(omSeat, "deviceOmarchy0").parent.parent, retTile = findChild(item, "waitingOmarchy" + tc.retSlot)
      verify(omSeat.arriving && seated.transform[0].y < -5, "incoming device should glide forward from tray (y=" + seated.transform[0].y + ")")
      compare(retTile.entryFade, 0)
      verify(tc.retSlot === 0 ? retTile.entrySlide < -10 : retTile.entrySlide > 10, "returning device should start off to the side (slide=" + retTile.entrySlide + ")")
      tryCompare(omSeat, "arriving", false, 700)
      tryCompare(retTile, "entryFade", 1, 600); tryCompare(retTile, "entrySlide", 0, 200)
      compare([omSeat.occupantLabel, findChild(item, "waitingOmarchy0").label, findChild(item, "waitingOmarchy1").label], [tc.inc.label, tc.finalTray[0], tc.finalTray[1]])
      item.destroy()
    }
  }
}
