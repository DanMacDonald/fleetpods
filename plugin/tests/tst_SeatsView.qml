import QtQuick
import QtTest
import ".." as Pods
import "../Model.js" as Model

TestCase {
  name: "ReconnectSeat"
  when: windowShown
  visible: true
  width: 440
  height: 520

  Component { id: view; Pods.SeatsView { width: 440; height: implicitHeight; fontFamily: "monospace"; podsVariant: "pro" } }

  function test_pairedConnectorsHaveEqualPaintedWidth_data() {
    return [
      { tag: "light", foreground: "#000000", background: "#ffffff" },
      { tag: "dark", foreground: "#a9b1d6", background: "#1a1b26" }
    ]
  }
  function test_pairedConnectorsHaveEqualPaintedWidth(data) {
    if (GraphicsInfo.api === GraphicsInfo.Software)
      skip("Fractional stroke coverage requires the GPU renderer")
    var gram = { address: "02:00:00:00:00:01", label: "lg-gram", onAcl: true }
    var xps = { address: "02:00:00:00:00:02", label: "omarchy-xps", onAcl: true }
    var item = createTemporaryObject(view, this, {
      connectedToOmarchy: true, omarchyOwnsAudio: true,
      foreground: data.foreground, screenFill: data.background,
      omarchyDevices: [gram, xps], activeDeviceAddress: gram.address
    })
    wait(700)
    var seat = findChild(item, "omarchySeat")
    var active = findChild(item, "seatJoinOmarchy"), other = findChild(item, "seatJoinSecondOmarchy")
    compare([active.width, other.width], [seat.linkWidth, seat.linkWidth])
    var shot = grabImage(seat), scale = Math.round(shot.width / seat.width)
    function paintedWidth(join) {
      var y = Math.floor((join.y + join.height / 2) * scale), sum = 0
      var bg = shot.red(Math.floor(join.x * scale) - 3, y)
      var contrast = Math.abs(bg - item.foreground.r * 255)
      for (var x = Math.floor(join.x * scale) - 2; x <= Math.ceil((join.x + join.width) * scale) + 2; ++x)
        sum += Math.abs(shot.red(x, y) - bg) / contrast
      return sum / scale
    }
    fuzzyCompare(paintedWidth(active), seat.linkWidth, 0.1)
    fuzzyCompare(paintedWidth(other), seat.linkWidth, 0.1)
  }

  function test_seatsOccupantsAudioActionsAndPromotion() {
    var iphone = { address: "02:00:00:00:00:02", label: "iPhone", onAcl: true }
    var xps = { address: "02:00:00:00:00:01", label: "omarchy-xps", onAcl: true }
    var peer = { address: "02:00:00:00:00:09", label: "lg-gram", discovered: true, fleetEnrolled: false }
    var other = { address: "AA:BB:CC:DD:EE:02", label: "AirPods Max", isHeadset: true, headsetWorn: false, caseState: "" }
    var item = createTemporaryObject(view, this, {
      connectedToOmarchy: true, reconnectEnabled: true, animatePlacement: false,
      appleDevices: [iphone], omarchyDevices: [xps], availableOmarchy: [peer],
      appleOwnsAudio: true, audioPlaying: true, activeDeviceAddress: iphone.address,
      primaryAccessoryAddress: "AA:BB:CC:DD:EE:01", nearbyAccessory: other
    })
    wait(100)
    var mesh = findChild(item, "budsMesh"), pos = mesh.mapToItem(item, 0, 0)
    fuzzyCompare(pos.x * mesh.pixelRatio, Math.round(pos.x * mesh.pixelRatio), 0.001)
    fuzzyCompare(pos.y * mesh.pixelRatio, Math.round(pos.y * mesh.pixelRatio), 0.001)
    compare([findChild(item, "appleSeat").occupantLabel, findChild(item, "omarchySeat").occupantLabel], ["iPhone", "omarchy-xps"])
    verify(findChild(item, "seatGlowApple").visible && !findChild(item, "seatGlowOmarchy").visible)
    var dev = findChild(item, "deviceApple0")
    compare(dev.level, 2); verify(findChild(dev, "musicNotes").emitting)
    var reconnected = 0, omarchyClicks = 0, enrolled = null
    item.reconnectClicked.connect(function() { reconnected++ })
    item.omarchyClicked.connect(function() { omarchyClicks++ })
    item.enrollClicked.connect(function(a, n, e) { enrolled = [a, n, e] })
    item.appleDevices = []
    item.activateApple(); compare(reconnected, 1)
    item.reconnectBusy = true; item.activateApple(); mouseClick(findChild(item, "seatClickOmarchy"))
    compare([reconnected, omarchyClicks], [1, 0])
    item.reconnectBusy = false; mouseClick(findChild(item, "seatClickOmarchy")); compare(omarchyClicks, 1)
    item.pairingRequired = true; item.activateApple(); mouseClick(findChild(item, "seatClickOmarchy"))
    compare([reconnected, omarchyClicks], [1, 1])
    findChild(item, "fleetEnrollButton").clicked(); compare(enrolled, [peer.address, "lg-gram", false])
    item.pairingRequired = false
    verify(findChild(item, "nearbyAccessoryArtwork").visible)
    item.primaryAccessoryAddress = other.address; item.podsVariant = "max"; item.nearbyAccessory = null
    tryCompare(item, "presentedPrimaryAddress", other.address, 500)
    compare(findChild(item, "seatPodsArtwork").variant, "max")
  }

  function test_playingUnknownAppleMorphsInPlaceToIphone() {
    var iphone = { address: "28:02:2E:BF:7F:7D", label: "iPhone", onAcl: true }
    var xps = { address: "A8:72:4D:0C:7C:EE", label: "omarchy-xps", onAcl: true }
    var pres = function(over) {
      return Object.assign({
        seats: { apple: [], omarchy: [] }, availableApple: [], availableOmarchy: [],
        appleElsewhere: false, appleElsewherePlaying: false, appleSeatUnknown: false, appleTrayAvailable: true, appleTrayRemembered: false,
        appleOwnsAudio: false, omarchyOwnsAudio: false, audioPlaying: false, connectedToOmarchy: false,
        audioDeviceAddress: "", omarchyTransitionLabel: "", attempt: { kind: "none" }
      }, over)
    }
    var item = createTemporaryObject(view, this, {
      presentation: pres({ availableApple: [iphone], availableOmarchy: [xps], appleElsewhere: true, appleElsewherePlaying: true, appleSeatUnknown: true, appleTrayRemembered: true, omarchyTransitionLabel: "Connecting…", attempt: { kind: "connecting" } }),
      localAddress: xps.address, animatePlacement: false
    })
    var appleSeat = findChild(item, "appleSeat")
    appleSeat.unknownPhase = "shown"
    verify(appleSeat.unknownShownAt > 0 && appleSeat.unknownMorphPlaying)
    tryVerify(function() { return findChild(findChild(item, "unknownBadgeApple"), "musicNotes").emitting }, 500)
    // Simulate a brief intermediate tick where appleElsewhere clears before iPhone lands in connected_peers.
    item.presentation = pres({ seats: { apple: [], omarchy: [xps] }, availableApple: [iphone], connectedToOmarchy: true })
    wait(30)
    item.presentation = pres({ seats: { apple: [iphone], omarchy: [xps] }, appleOwnsAudio: true, audioPlaying: true, connectedToOmarchy: true, audioDeviceAddress: iphone.address })
    verify(appleSeat.unknownMorphing)
    wait(30)
    verify(!appleSeat.arriving)
    tryCompare(appleSeat, "unknownMorphing", false, 800)
    compare(appleSeat.occupantLabel, "iPhone")
  }

  function test_unseatedObserverKeepsAppleTrayWhenPeersHoldBothSeats() {
    var gram = "D0:C6:37:2F:D0:9F", xps = "A8:72:4D:0C:7C:EE", mbp = "70:13:84:E6:89:84"
    var iphone = "28:02:2E:BF:7F:7D", mac = "F0:2F:4B:14:DE:29"
    var state = {
      daemonReachable: true, connected: false, bluezConnected: false, localAddress: gram, localName: "lg-gram",
      connectedPeers: [], caseLidState: "open",
      devices: {
        "28:02:2E:BF:7F:7D": { label: "iPhone", kind: "apple" },
        "F0:2F:4B:14:DE:29": { label: "MacBook Pro", kind: "apple" },
        "A8:72:4D:0C:7C:EE": { label: "omarchy-xps", kind: "omarchy", nearby: true },
        "70:13:84:E6:89:84": { label: "omarchy-mbp", kind: "omarchy", nearby: true },
        "D0:C6:37:2F:D0:9F": { label: "lg-gram", kind: "omarchy" }
      },
      fleet: { roster: { reporter: xps, peers: [mbp, xps], audio_source: mbp, pending: false, audio_idle: false } },
      audioOwner: { holder: "remote", playing: true }
    }
    var pres = Model.seatPresentation(state, false, false, false)
    compare(pres.seats.apple.length, 0)
    compare(pres.seats.omarchy.length, 2)
    verify(pres.appleTrayAvailable)
    var apple = Model.appleSeat(pres.seats.apple, pres.availableApple, pres.audioDeviceAddress,
      { busy: false, connected: false, enabled: false }, pres.appleTrayAvailable, pres.appleTrayRemembered)
    compare(apple.waiting.length, 2)
    verify(apple.showWaiting)
  }

  function test_ownerStaysRightAcrossFleetAndIncomingLandsLeft() {
    var gram = { address: "D0:C6:37:2F:D0:9F", label: "lg-gram", onAcl: true }
    var xps = { address: "A8:72:4D:0C:7C:EE", label: "omarchy-xps", onAcl: true }
    var mbp = { address: "70:13:84:E6:89:84", label: "omarchy-mbp", onAcl: true }
    var pres = function(over) {
      return Object.assign({
        seats: { apple: [], omarchy: [] }, availableApple: [], availableOmarchy: [],
        appleElsewhere: false, appleElsewherePlaying: false, appleSeatUnknown: false, appleTrayAvailable: true, appleTrayRemembered: false,
        appleOwnsAudio: false, omarchyOwnsAudio: true, audioPlaying: true, connectedToOmarchy: true,
        audioDeviceAddress: mbp.address, omarchyTransitionLabel: "", attempt: { kind: "none" },
        incomingOmarchyAddress: ""
      }, over)
    }

    // 1. Evictee perspective (XPS): mbp owns audio on the right, xps on the left.
    // When xps leaves to admit gram, mbp stays parked on the right (never slides left or center)
    // and gram lands in the open left slot.
    var xpsView = createTemporaryObject(view, this, {
      presentation: pres({ seats: { apple: [], omarchy: [mbp, xps] }, availableOmarchy: [gram] }),
      localAddress: xps.address, animatePlacement: false
    })
    wait(30)
    var xpsSeat = findChild(xpsView, "omarchySeat")
    compare([xpsSeat.occupantLabel, xpsSeat.occupantTwoLabel], ["omarchy-xps", "omarchy-mbp"])
    var xpsFirst = findChild(xpsSeat, "deviceOmarchy0").parent.parent
    var xpsSecond = findChild(xpsSeat, "deviceOmarchy1").parent.parent
    verify(xpsSecond.x > xpsSeat.width / 2)

    xpsView.presentation = pres({
      seats: { apple: [], omarchy: [mbp] },
      availableOmarchy: [gram, xps],
      connectedToOmarchy: false,
      attempt: { kind: "switching" },
      incomingOmarchyAddress: gram.address
    })
    wait(30)
    verify(xpsSeat.pairIncoming)
    verify(xpsSeat.holdRight)
    verify(xpsFirst.x > xpsSeat.width / 2)

    xpsView.presentation = pres({
      seats: { apple: [], omarchy: [mbp, gram] },
      availableOmarchy: [xps],
      connectedToOmarchy: false
    })
    wait(30)
    compare([xpsSeat.occupantLabel, xpsSeat.occupantTwoLabel], ["lg-gram", "omarchy-mbp"])

    // 2. Stayer perspective (MBP): xps disconnects while gram is waiting in tray.
    // Even without switching=true, mbp holds the right slot until gram arrives on the left.
    var mbpView = createTemporaryObject(view, this, {
      presentation: pres({ seats: { apple: [], omarchy: [mbp, xps] }, availableOmarchy: [gram] }),
      localAddress: mbp.address, animatePlacement: false
    })
    wait(30)
    var mbpSeat = findChild(mbpView, "omarchySeat")
    compare([mbpSeat.occupantLabel, mbpSeat.occupantTwoLabel], ["omarchy-xps", "omarchy-mbp"])
    var mbpFirst = findChild(mbpSeat, "deviceOmarchy0").parent.parent

    mbpView.presentation = pres({
      seats: { apple: [], omarchy: [mbp] },
      availableOmarchy: [gram, xps]
    })
    wait(30)
    verify(mbpSeat.holdRight)
    verify(mbpFirst.x > mbpSeat.width / 2)

    mbpView.presentation = pres({
      seats: { apple: [], omarchy: [gram, mbp] },
      availableOmarchy: [xps]
    })
    wait(30)
    compare([mbpSeat.occupantLabel, mbpSeat.occupantTwoLabel], ["lg-gram", "omarchy-mbp"])
    verify(!mbpSeat.holdRight)

    // 3. Connecting phase & brief transition gap: when [gram, mbp] hands over to xps,
    //    mbp stays parked on the right across switching -> connecting -> brief none gap
    //    before xps lands on the left (never slides to center).
    var gapView = createTemporaryObject(view, this, {
      presentation: pres({ seats: { apple: [], omarchy: [gram, mbp] }, availableOmarchy: [xps], connectedToOmarchy: false }),
      localAddress: xps.address, animatePlacement: false
    })
    wait(30)
    var gapSeat = findChild(gapView, "omarchySeat")
    var gapFirst = findChild(gapSeat, "deviceOmarchy0").parent.parent
    gapView.presentation = pres({
      seats: { apple: [], omarchy: [mbp] }, availableOmarchy: [xps, gram], connectedToOmarchy: false,
      attempt: { kind: "switching" }, incomingOmarchyAddress: xps.address
    })
    wait(30)
    verify(gapSeat.holdRight && gapFirst.x > gapSeat.width / 2)
    // Transition from switching -> connecting keeps pairIncoming and right slot held.
    gapView.presentation = pres({
      seats: { apple: [], omarchy: [mbp] }, availableOmarchy: [xps, gram], connectedToOmarchy: false,
      attempt: { kind: "connecting" }, incomingOmarchyAddress: xps.address
    })
    wait(30)
    verify(gapSeat.pairIncoming && gapSeat.holdRight && gapFirst.x > gapSeat.width / 2)
    // Brief gap where attempt drops to none before the 2-device roster arrives still holds right.
    gapView.presentation = pres({
      seats: { apple: [], omarchy: [mbp] }, availableOmarchy: [xps, gram], connectedToOmarchy: false,
      attempt: { kind: "none" }, incomingOmarchyAddress: ""
    })
    wait(600)
    verify(gapSeat.holdRight && gapFirst.x > gapSeat.width / 2)
    gapView.presentation = pres({
      seats: { apple: [], omarchy: [xps, mbp] }, availableOmarchy: [gram], connectedToOmarchy: true
    })
    wait(30)
    compare([gapSeat.occupantLabel, gapSeat.occupantTwoLabel], ["omarchy-xps", "omarchy-mbp"])
    verify(!gapSeat.holdRight)

    // 4. 2-laptop departure (no other waiting peer besides the departed one): does not hold right.
    var soloView = createTemporaryObject(view, this, {
      presentation: pres({ seats: { apple: [], omarchy: [xps, mbp] }, availableOmarchy: [] }),
      localAddress: mbp.address, animatePlacement: false
    })
    wait(30)
    var soloSeat = findChild(soloView, "omarchySeat")
    soloView.presentation = pres({ seats: { apple: [], omarchy: [mbp] }, availableOmarchy: [xps] })
    wait(30)
    verify(!soloSeat.holdRight)
  }

  function test_connectingTrayDevicePulsesThenHoldsThroughGlideAndFadesOnArrival() {
    var gram = { address: "D0:C6:37:2F:D0:9F", label: "lg-gram", onAcl: true }
    var xps = { address: "A8:72:4D:0C:7C:EE", label: "omarchy-xps", onAcl: true }
    var mbp = { address: "70:13:84:E6:89:84", label: "omarchy-mbp", onAcl: true }
    var iphone = { address: "28:02:2E:BF:7F:7D", label: "iPhone", onAcl: false }
    var mac = { address: "F0:2F:4B:14:DE:29", label: "MacBook Pro", onAcl: false }
    var pres = function(over) {
      return Object.assign({
        seats: { apple: [], omarchy: [mbp] }, availableApple: [iphone, mac], availableOmarchy: [gram, xps],
        appleElsewhere: false, appleElsewherePlaying: false, appleSeatUnknown: false, appleTrayAvailable: true, appleTrayRemembered: false,
        appleOwnsAudio: false, omarchyOwnsAudio: true, audioPlaying: true, connectedToOmarchy: false,
        audioDeviceAddress: mbp.address, omarchyTransitionLabel: "Switching…", attempt: { kind: "switching" },
        incomingOmarchyAddress: gram.address
      }, over)
    }

    // 1. Omarchy tray during handover: only the connecting laptop (lg-gram) pulses its edge,
    //    not the displaced laptop (omarchy-xps) that just moved to the tray.
    var item = createTemporaryObject(view, this, {
      presentation: pres({}), localAddress: xps.address, animatePlacement: false
    })
    wait(350)
    var w0 = findChild(item, "waitingOmarchy0"), w1 = findChild(item, "waitingOmarchy1")
    var gramTile = w0.label === "lg-gram" ? w0 : w1
    var xpsTile = w0.label === "omarchy-xps" ? w0 : w1
    verify(gramTile.connecting)
    verify(!xpsTile.connecting)
    var gramPulse = findChild(gramTile, "connectingPulse")
    var xpsPulse = findChild(xpsTile, "connectingPulse")
    verify(gramPulse.visible && gramPulse.opacity > 0.2)
    verify(!xpsPulse.visible)

    // Once lg-gram seats, it keeps its edge bright while gliding to the seat (450ms),
    // then fades out after arriving in the seat.
    item.presentation = pres({
      seats: { apple: [], omarchy: [mbp, gram] }, availableOmarchy: [xps],
      omarchyTransitionLabel: "", attempt: { kind: "none" }, incomingOmarchyAddress: ""
    })
    wait(200)
    var xpsOnly = findChild(item, "waitingOmarchy0")
    verify(!xpsOnly.connecting)
    verify(!findChild(xpsOnly, "connectingPulse").visible)
    var gramSeatedIcon = findChild(item, "deviceOmarchy0")
    compare(gramSeatedIcon.pulseState, 3)
    fuzzyCompare(gramSeatedIcon.pulseOpacity, 1, 0.02)
    verify(findChild(gramSeatedIcon, "connectingPulse").visible)
    // Still bright near end of 450ms glide, then fades out upon arrival.
    wait(150)
    fuzzyCompare(gramSeatedIcon.pulseOpacity, 1, 0.02)
    tryCompare(gramSeatedIcon, "pulseState", 0, 550)
    verify(!findChild(gramSeatedIcon, "connectingPulse").visible)

    // 2. Apple tray during Reconnect: phone (iPhone) and laptop (MacBook Pro) pulse their edges
    //    while reconnectBusy is true, then fade out when reconnect finishes without seating.
    var a0 = findChild(item, "waitingApple0"), a1 = findChild(item, "waitingApple1")
    verify(!a0.connecting && !a1.connecting)
    item.reconnectBusy = true
    wait(350)
    var phoneTile = a0.phone ? a0 : a1
    var macTile = a0.phone ? a1 : a0
    verify(phoneTile.connecting && macTile.connecting)
    var phonePulse = findChild(phoneTile, "connectingPulse")
    var macPulse = findChild(macTile, "connectingPulse")
    verify(phonePulse.visible && phonePulse.opacity > 0.2)
    verify(macPulse.visible && macPulse.opacity > 0.2)

    item.reconnectBusy = false
    wait(40)
    verify(!phoneTile.connecting && !macTile.connecting)
    tryCompare(phonePulse, "visible", false, 400)
    tryCompare(macPulse, "visible", false, 400)
  }
}
