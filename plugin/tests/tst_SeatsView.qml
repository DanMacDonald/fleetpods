import QtQuick
import QtTest
import ".." as Pods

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
    findChild(item, "fleetEnrollButton").clicked(); compare(enrolled, [peer.address, "lg-gram", false])
    verify(findChild(item, "nearbyAccessoryArtwork").visible)
    item.primaryAccessoryAddress = other.address; item.podsVariant = "max"; item.nearbyAccessory = null
    tryCompare(item, "presentedPrimaryAddress", other.address, 500)
    compare(findChild(item, "seatPodsArtwork").variant, "max")
  }

  function test_playingUnknownAppleMorphsInPlaceToIphone() {
    var iphone = { address: "28:02:2E:BF:7F:7D", label: "iPhone", onAcl: true }
    var xps = { address: "A8:72:4D:0C:7C:EE", label: "omarchy-xps", onAcl: true }
    var item = createTemporaryObject(view, this, {
      presentation: {
        seats: { apple: [], omarchy: [] }, availableApple: [iphone], availableOmarchy: [xps],
        appleElsewhere: true, appleElsewherePlaying: true, appleSeatUnknown: true, appleTrayAvailable: true, appleTrayRemembered: true,
        appleOwnsAudio: false, omarchyOwnsAudio: false, audioPlaying: false, connectedToOmarchy: false,
        audioDeviceAddress: "", omarchyTransitionLabel: "Connecting…", attempt: { kind: "connecting" }
      },
      localAddress: xps.address, animatePlacement: false
    })
    var appleSeat = findChild(item, "appleSeat")
    appleSeat.unknownPhase = "shown"
    verify(appleSeat.unknownShownAt > 0 && appleSeat.unknownMorphPlaying)
    tryVerify(function() { return findChild(findChild(item, "unknownBadgeApple"), "musicNotes").emitting }, 500)
    // Simulate a brief intermediate tick where appleElsewhere clears before iPhone lands in connected_peers.
    item.presentation = {
      seats: { apple: [], omarchy: [xps] }, availableApple: [iphone], availableOmarchy: [],
      appleElsewhere: false, appleElsewherePlaying: false, appleSeatUnknown: false, appleTrayAvailable: true, appleTrayRemembered: false,
      appleOwnsAudio: false, omarchyOwnsAudio: false, audioPlaying: false, connectedToOmarchy: true,
      audioDeviceAddress: "", omarchyTransitionLabel: "", attempt: { kind: "none" }
    }
    wait(30)
    item.presentation = {
      seats: { apple: [iphone], omarchy: [xps] }, availableApple: [], availableOmarchy: [],
      appleElsewhere: false, appleElsewherePlaying: false, appleSeatUnknown: false, appleTrayAvailable: true, appleTrayRemembered: false,
      appleOwnsAudio: true, omarchyOwnsAudio: false, audioPlaying: true, connectedToOmarchy: true,
      audioDeviceAddress: iphone.address, omarchyTransitionLabel: "", attempt: { kind: "none" }
    }
    verify(appleSeat.unknownMorphing)
    wait(30)
    verify(!appleSeat.arriving)
    tryCompare(appleSeat, "unknownMorphing", false, 800)
    compare(appleSeat.occupantLabel, "iPhone")
  }
}
