import QtQuick
import QtTest
import ".." as Pods
import "../rendering/Raster.js" as Raster

TestCase {
  id: test; name: "NotificationOverlay"; when: windowShown; visible: true; width: 400; height: 80
  property int destroyedOverlays: 0
  Component {
    id: cardComponent
    Rectangle {
      width: 400; height: 80; color: "#ff00ff"
      property real contentOpacity: 1; property bool redacted: false; property real textOffset: 0; property real textBlock: 40; property alias slot: slot
      Item { id: slot; x: 12; y: 20; width: 40; height: 40 }
    }
  }
  Component {
    id: controllerComponent
    QtObject {
      property string phase: "playing"; property real artworkProgress: 0; property string variant: "max"
      property var input: ({name: "AirPods Max 2", battery: 92})
      readonly property var presentation: ({phase: phase, artworkProgress: artworkProgress, variant: variant, name: input.name, battery: input.battery, text: {detail: phase}})
    }
  }
  Component { id: overlayComponent; Pods.NotificationOverlay { Component.onDestruction: test.destroyedOverlays++ } }

  function test_singleHalfTurnContinuesThroughPlaying_data() { return [{tag: "max", variant: "max"}, {tag: "pods", variant: "pro"}] }
  function test_singleHalfTurnContinuesThroughPlaying(data) {
    var card = createTemporaryObject(cardComponent, test), controller = createTemporaryObject(controllerComponent, test, {phase: "routing", variant: data.variant})
    var cover = createTemporaryObject(overlayComponent, card, {source: controller, width: card.width, height: card.height, contentOpacity: Qt.binding(function() { return card.contentOpacity })})
    var artwork = findChild(cover, "notificationDotArtwork")
    compare(artwork.yaw, data.variant === "max" ? Math.PI : 0)
    var initialParts = data.variant === "pro" ? artwork.budParts() : []
    for (var angle = 0; angle <= 12; angle++) {
      controller.artworkProgress = angle / 12
      if (data.variant === "pro") {
        var parts = artwork.budParts()
        compare(artwork.yaw, 0)
        for (var p = 0; p < parts.length; p++) {
          verify(parts[p].at[0] * initialParts[p].at[0] > 0 && Math.abs(parts[p].at[0]) >= Math.abs(initialParts[p].at[0]) && parts[p].at[2] <= 0)
          var side = parts[p].at[0] < 0 ? -1 : 1, expected = -side * (1.05 * (1 - artwork.turnProgress) + Math.PI * artwork.turnProgress)
          verify(Math.abs(parts[p].angle[1] - expected) < 0.000001)
        }
      }
      var pitch = artwork.effectiveDotPitch, columns = Math.floor(artwork.width / pitch), frame = artwork.renderFrame(columns, columns)
      if (data.variant === "pro" && angle === 12) {
        var leftEdge = -Infinity, rightEdge = Infinity, view = {columns: columns, rows: columns, yaw: artwork.yaw, pitch: artwork.pitch, scale: columns / 2.95 * 1.3}
        for (var p2 = 0; p2 < parts.length; p2++)
          for (var pt of Raster.projection(parts[p2], view, function() { return 1 }).points)
            if (parts[p2].at[0] < 0) leftEdge = Math.max(leftEdge, pt[0]); else rightEdge = Math.min(rightEdge, pt[0])
        verify(rightEdge - leftEdge > 1)
      }
      for (var i = 0; i < frame.values.length; i++) {
        if (!(frame.coverage ? frame.coverage[i] > 0 : frame.values[i] > 0)) continue
        verify(Math.hypot(artwork.x + (i % columns + 0.5) * pitch - artwork.parent.width / 2, artwork.y + (Math.floor(i / columns) + 0.5) * pitch - artwork.parent.height / 2) + pitch / Math.sqrt(2) < 17.2)
      }
    }
    controller.artworkProgress = 0.5; var mid = artwork.turnProgress; compare(mid, 0.5)
    controller.phase = "playing"; compare(artwork.turnProgress, mid)
    controller.artworkProgress = 1; compare(artwork.turnProgress, 1)
    cover.retire(); controller.artworkProgress = 0; compare(artwork.turnProgress, 1)
  }

  function test_retirementKeepsCompletionCoveredUntilCardIsDestroyed() {
    var card = createTemporaryObject(cardComponent, test), controller = createTemporaryObject(controllerComponent, test)
    var cover = createTemporaryObject(overlayComponent, card, {source: controller, width: card.width, height: card.height, contentOpacity: Qt.binding(function() { return card.contentOpacity })})
    var destroyed = destroyedOverlays
    cover.retire()
    controller.phase = "connecting"; controller.variant = "pro"; controller.input = {name: "Other pods", battery: 10}
    wait(600)
    compare(destroyedOverlays, destroyed)
    compare([cover.presentation.phase, cover.presentation.name, cover.presentation.variant, cover.presentation.battery], ["playing", "AirPods Max 2", "max", 92])
    card.contentOpacity = 0; waitForRendering(card)
    var img = grabImage(card)
    compare([img.red(200, 25), img.green(200, 25), img.blue(200, 25)], [26, 27, 38])
    card.destroy(); tryCompare(test, "destroyedOverlays", destroyed + 1)
  }

  function test_volumeCardShowsChargeOnTheArtworkRing() {
    var card = createTemporaryObject(cardComponent, test), controller = createTemporaryObject(controllerComponent, test, {phase: "playing"})
    var cover = createTemporaryObject(overlayComponent, card, {source: controller, width: card.width, height: card.height})
    var level = findChild(cover, "notificationVolume"), fill = findChild(cover, "notificationVolumeFill")
    verify(!level.visible)
    cover.presentation = {phase: "volume", artworkProgress: 1, variant: "max", name: "AirPods Max 2", battery: 92, volume: 25, text: {detail: ""}}
    var charge = findChild(cover, "notificationBattery"), ring = findChild(cover, "notificationRing")
    verify(level.visible && !charge.visible && !cover.motionState().running)
    compare(ring.ringColor, charge.fillColor)
    fuzzyCompare(ring.doneSweep, Math.PI * 2 * 0.92, 0.001)
    tryCompare(fill, "width", fill.parent.width * 0.25)
    cover.presentation = Object.assign({}, cover.presentation, {volume: 100})
    tryCompare(fill, "width", fill.parent.width)
  }
}
