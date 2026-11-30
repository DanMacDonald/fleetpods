import QtQuick
import QtTest
import ".." as Pods

TestCase {
  name: "ReconnectSeat"
  when: windowShown
  visible: true
  width: 440
  height: 520

  Component {
    id: view
    Pods.SeatsView { width: 400; fontFamily: "monospace"; podsVariant: "pro" }
  }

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
    compare(active.width, seat.linkWidth)
    compare(other.width, seat.linkWidth)
    var shot = grabImage(seat)
    var scale = Math.round(shot.width / seat.width)
    function paintedWidth(join) {
      var y = Math.floor((join.y + join.height / 2) * scale), sum = 0
      var background = shot.red(Math.floor(join.x * scale) - 3, y)
      var contrast = Math.abs(background - item.foreground.r * 255)
      for (var x = Math.floor(join.x * scale) - 2; x <= Math.ceil((join.x + join.width) * scale) + 2; ++x)
        sum += Math.abs(shot.red(x, y) - background) / contrast
      return sum / scale
    }
    fuzzyCompare(paintedWidth(active), seat.linkWidth, 0.1)
    fuzzyCompare(paintedWidth(other), seat.linkWidth, 0.1)
  }

  function test_seatsRenderOccupantsAudioGlowAndNotes() {
    var iphone = { address: "02:00:00:00:00:02", label: "iPhone", onAcl: true }
    var xps = { address: "02:00:00:00:00:01", label: "omarchy-xps", onAcl: true }
    var item = createTemporaryObject(view, this, {
      connectedToOmarchy: true, appleDevices: [iphone], omarchyDevices: [xps],
      appleOwnsAudio: true, audioPlaying: true, activeDeviceAddress: iphone.address
    })
    wait(100)
    compare(findChild(item, "appleSeat").occupantLabel, "iPhone")
    compare(findChild(item, "omarchySeat").occupantLabel, "omarchy-xps")
    verify(findChild(item, "seatGlowApple").visible)
    verify(!findChild(item, "seatGlowOmarchy").visible)
    var dev = findChild(item, "deviceApple0")
    compare(dev.level, 2)
    verify(findChild(dev, "musicNotes").emitting)
  }

  function test_reconnectActionAndClickDispatch() {
    var item = createTemporaryObject(view, this, { connectedToOmarchy: true, reconnectEnabled: true })
    var reconnected = 0, omarchyClicks = 0
    item.reconnectClicked.connect(function() { reconnected++ })
    item.omarchyClicked.connect(function() { omarchyClicks++ })
    compare(findChild(item, "seatActionApple").text, "Reconnect")
    item.activateApple()
    compare(reconnected, 1)
    item.reconnectBusy = true
    item.activateApple()
    compare(reconnected, 1)
    mouseClick(findChild(item, "seatClickOmarchy"))
    compare(omarchyClicks, 0)
    item.reconnectBusy = false
    mouseClick(findChild(item, "seatClickOmarchy"))
    compare(omarchyClicks, 1)
  }

  function test_enrollmentButtonEmitsEnrollClicked() {
    var peer = { address: "02:00:00:00:00:09", label: "lg-gram", discovered: true, fleetEnrolled: false }
    var item = createTemporaryObject(view, this, { availableOmarchy: [peer] })
    var seen = null
    item.enrollClicked.connect(function(a, n, e) { seen = [a, n, e] })
    var btn = findChild(item, "fleetEnrollButton")
    verify(btn && btn.visible)
    compare(btn.text, "+ Add to fleet")
    btn.clicked()
    compare(seen, [peer.address, "lg-gram", false])
  }

  function test_attemptTraceFollowsSpinAndCompletion() {
    var item = createTemporaryObject(view, this, { attemptKind: "connecting", connectionSpinVisible: true })
    tryCompare(item, "connectorPhase", 1, 500)
    verify(findChild(item, "connectionTrace").visible)
    item.connectionComplete = true
    item.connectionSpinVisible = false
    tryCompare(item, "connectorPhase", 2, 500)
    tryCompare(item, "connectorPhase", 0, 1500)
  }

  function test_switchingAttemptStartsQuietWithoutTrace() {
    var item = createTemporaryObject(view, this, { attemptKind: "switching", connectionSpinVisible: true })
    wait(100)
    compare(item.connectorPhase, 0)
    compare(findChild(item, "seatStatusOmarchy").text, "")
    item.omarchyTransitionLabel = "Switching…"
    compare(findChild(item, "seatStatusOmarchy").text, "Switching…")
  }

  function test_secondaryAccessoryPromotesOnSelectionChange() {
    var other = { address: "AA:BB:CC:DD:EE:02", label: "AirPods Max", isHeadset: true, headsetWorn: false, caseState: "" }
    var item = createTemporaryObject(view, this, {
      primaryAccessoryAddress: "AA:BB:CC:DD:EE:01", nearbyAccessory: other, animatePlacement: false
    })
    wait(50)
    var nearby = findChild(item, "nearbyAccessoryArtwork")
    verify(nearby.visible)
    compare(findChild(item, "nearbyAccessoryLabel").text, "AirPods Max")
    item.primaryAccessoryAddress = other.address
    item.podsVariant = "max"
    item.nearbyAccessory = null
    tryCompare(item, "presentedPrimaryAddress", other.address, 500)
    compare(findChild(item, "seatPodsArtwork").variant, "max")
  }

  function test_pairJoinOrderKeepsOldestLeftNewestRight() {
    var xps = { address: "02:00:00:00:00:02", label: "omarchy-xps", onAcl: true }
    var gram = { address: "02:00:00:00:00:01", label: "lg-gram" }
    var item = createTemporaryObject(view, this, {
      connectedToOmarchy: true, omarchyDevices: [xps], availableOmarchy: [gram], localAddress: xps.address
    })
    wait(100)
    item.omarchyDevices = [xps, Object.assign({}, gram, { onAcl: true })]
    item.availableOmarchy = []
    wait(600)
    var seat = findChild(item, "omarchySeat")
    compare(seat.occupantLabel, "omarchy-xps")
    compare(seat.occupantTwoLabel, "lg-gram")
    var xpsIcon = findChild(item, "deviceOmarchy0"), gramIcon = findChild(item, "deviceOmarchy1")
    verify(xpsIcon.mapToItem(item, xpsIcon.width / 2, 0).x < gramIcon.mapToItem(item, gramIcon.width / 2, 0).x)
  }

  function test_savedPairOrderRestoresAcrossRestart() {
    var a = { address: "02:00:00:00:00:01", label: "iPad", onAcl: true }
    var b = { address: "02:00:00:00:00:02", label: "iPhone", onAcl: true }
    var item = createTemporaryObject(view, this, {
      appleDevices: [a, b], savedOrders: { apple: { pair: [b.address, a.address] } }
    })
    wait(50)
    var seat = findChild(item, "appleSeat")
    compare(seat.occupantLabel, "iPhone")
    compare(seat.occupantTwoLabel, "iPad")
  }
}
