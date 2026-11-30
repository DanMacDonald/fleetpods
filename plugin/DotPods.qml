import QtQuick
import "DotMesh.js" as Mesh
import "artwork/AirPodsMesh.js" as AirPods

Item {
  id: root
  property color backgroundColor: "#1c1d26"; property color foregroundColor: "#e6e5df"; property color shadowColor: "#465675"
  readonly property bool lightBackground: backgroundColor.hslLightness > 0.5
  property bool highlighted: true; property bool brightLidEdge: false
  readonly property color litForeground: lightBackground ? foregroundColor : Qt.lighter(foregroundColor, 1.16)
  property string caseState: ""; property bool animating: true; property bool animatePodLifts: true
  property real dotPitch: 3; property real dotScale: 1.4; property real zoom: 1
  property bool smoothSampling: false; property bool alignDotsToPixels: true
  readonly property real pixelRatio: Math.max(1, Window.window ? Window.window.devicePixelRatio : Screen.devicePixelRatio)
  readonly property bool softDotEdges: alignDotsToPixels && pixelRatio === 1
  readonly property real effectiveDotPitch: alignDotsToPixels ? Math.max(2, Math.round(Math.max(1.5, dotPitch) * pixelRatio)) / pixelRatio : Math.max(1.5, dotPitch)
  property real yaw: -0.32; property real pitch: 0.24; property real time: 0
  property real budsArrival: 1; property real leftTurn: 0; property real rightTurn: 0
  property real lid: caseState === "closed" ? 0 : 1
  property real rightLift: caseState === "open-left" || caseState === "open-empty" ? 1 : 0
  property real leftLift: caseState === "open-right" || caseState === "open-empty" ? 1 : 0
  property real artworkTop: height * 0.17; readonly property var geometry: AirPods.geometry
  readonly property bool animationRunning: ticker.running
  implicitWidth: 128; implicitHeight: 128

  function canvasScale(ext) { var p = Math.max(1, ext * pixelRatio); return Math.round(p) / p }
  function screenSize(req, pitch) {
    var nom = Math.max(0.5, Math.floor(req * 2) / 2)
    return pixelRatio === 1 ? Math.max(1, Math.min(pitch - 1, nom)) : Math.max(1, Math.min(Math.round(pitch * pixelRatio) - 1, Math.round(nom * pixelRatio))) / pixelRatio
  }
  function renderFrame(columns, rows) {
    return Mesh.renderFrame(root.geometry, root.caseState, root.lid, root.time,
      root.yaw + Math.sin(root.time * 0.45) * 0.22, root.pitch, columns, rows, root.lightBackground,
      root.rightLift, root.zoom, root.leftLift, root.budsArrival, root.smoothSampling,
      { left: root.leftTurn, right: root.rightTurn }, root.brightLidEdge)
  }
  function requestPaint() { canvas.requestPaint() }

  Behavior on lid { enabled: root.visible; NumberAnimation { duration: 350; easing.type: Easing.InOutCubic } }
  Behavior on rightLift { id: liftBehavior; enabled: root.visible && root.animatePodLifts; NumberAnimation { duration: liftBehavior.targetValue === 1 ? 840 : 420; easing.type: Easing.InOutCubic } }
  Behavior on leftLift { id: leftLiftBehavior; enabled: root.visible && root.animatePodLifts; NumberAnimation { duration: leftLiftBehavior.targetValue === 1 ? 840 : 420; easing.type: Easing.InOutCubic } }
  onVisibleChanged: if (visible) requestPaint()
  onTimeChanged: requestPaint(); onBudsArrivalChanged: requestPaint(); onLeftTurnChanged: requestPaint(); onRightTurnChanged: requestPaint()
  onLidChanged: requestPaint(); onRightLiftChanged: requestPaint(); onLeftLiftChanged: requestPaint(); onCaseStateChanged: requestPaint()
  onBrightLidEdgeChanged: requestPaint(); onYawChanged: requestPaint(); onPitchChanged: requestPaint(); onDotPitchChanged: requestPaint()
  onDotScaleChanged: requestPaint(); onZoomChanged: requestPaint(); onSmoothSamplingChanged: requestPaint(); onAlignDotsToPixelsChanged: requestPaint()
  onPixelRatioChanged: requestPaint(); onLitForegroundChanged: requestPaint(); onShadowColorChanged: requestPaint(); onBackgroundColorChanged: requestPaint()

  Timer { id: ticker; interval: 50; running: root.animating && root.visible; repeat: true; onTriggered: root.time += interval / 1000 }
  Canvas {
    id: canvas; opacity: root.highlighted ? 1 : 0.62
    Behavior on opacity { NumberAnimation { duration: 180; easing.type: Easing.OutSine } }
    width: Math.ceil(root.width); height: Math.ceil(root.height)
    transform: Scale { xScale: root.alignDotsToPixels ? root.canvasScale(canvas.width) : 1; yScale: root.alignDotsToPixels ? root.canvasScale(canvas.height) : 1 }
    smooth: !root.alignDotsToPixels; antialiasing: root.softDotEdges
    onPaint: {
      if (!root.visible) return
      var ctx = getContext("2d"); ctx.reset()
      var pitch = root.effectiveDotPitch, cols = Math.max(1, Math.floor(root.width / pitch)), rows = Math.max(1, Math.floor(root.height / pitch))
      var frame = root.renderFrame(cols, rows), values = frame.values
      var style = Mesh.dotStyle(frame.tonal, pitch, root.backgroundColor, root.litForeground, root.shadowColor)
      var size = Math.min(pitch * 0.85, style.size * root.dotScale)
      if (root.alignDotsToPixels) size = root.screenSize(size, pitch)
      var bands = new Uint8Array(values.length)
      for (var i = 0; i < values.length; i++) bands[i] = style.level(values[i])
      for (var band = 1; band <= style.levels; band++) {
        var c = style.colors[band]; ctx.fillStyle = Qt.rgba(c[0], c[1], c[2], 1)
        for (var i = 0; i < values.length; i++) {
          if (bands[i] !== band) continue
          var left = (i % cols + 0.5) * pitch - size / 2, top = (Math.floor(i / cols) + 0.5) * pitch - size / 2
          if (root.alignDotsToPixels) { left = Math.round(left * root.pixelRatio) / root.pixelRatio; top = Math.round(top * root.pixelRatio) / root.pixelRatio }
          ctx.globalAlpha = frame.coverage ? frame.coverage[i] : 1; ctx.fillRect(left, top, size, size)
        }
      }
    }
  }
}
