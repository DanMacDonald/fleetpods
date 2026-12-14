import QtQuick
import "DotMesh.js" as Mesh
import "artwork/AirPodsMesh.js" as AirPods

Item {
  id: root
  property color backgroundColor: "#1c1d26"; property color foregroundColor: "#e6e5df"
  property color shadowColor: Qt.tint(backgroundColor, Qt.rgba(foregroundColor.r, foregroundColor.g, foregroundColor.b, 0.08))
  readonly property bool lightBackground: backgroundColor.hslLightness > 0.5
  property bool brightLidEdge: false
  readonly property color litForeground: lightBackground ? foregroundColor : Qt.lighter(foregroundColor, 1.16)
  property string caseState: ""; property bool animatePodLifts: true
  property real dotPitch: 3; property real dotFill: 0; property real zoom: 1; property bool smoothSampling: false
  readonly property real pixelRatio: Math.max(1, Window.window ? Window.window.devicePixelRatio : Screen.devicePixelRatio)
  function effectivePitchFor(ratio) {
    var dpr = Math.max(1, ratio || pixelRatio)
    return Math.max(2, Math.round(Math.max(1.5, dotPitch) * dpr)) / dpr
  }
  readonly property real effectiveDotPitch: effectivePitchFor(pixelRatio)
  property real yaw: -0.32; property real pitch: 0.24
  property real budsArrival: 1; property real leftTurn: 0; property real rightTurn: 0
  property real lid: caseState === "closed" ? 0 : 1
  property real rightLift: caseState === "open-left" || caseState === "open-empty" ? 1 : 0
  property real leftLift: caseState === "open-right" || caseState === "open-empty" ? 1 : 0
  property real artworkTop: height * 0.17; readonly property var geometry: AirPods.geometry
  implicitWidth: 128; implicitHeight: 128

  function canvasScale(ext) { var p = Math.max(1, ext * pixelRatio); return Math.round(p) / p }
  function screenSize(req, pitch) {
    var nom = Math.max(0.5, Math.floor(req * 2) / 2)
    return pixelRatio === 1 ? Math.max(1, Math.min(pitch - 1, nom)) : Math.max(1, Math.min(Math.round(pitch * pixelRatio) - 1, Math.round(nom * pixelRatio))) / pixelRatio
  }
  function dotSizeFor(pitch, styleSize, ratio) {
    var dpr = Math.max(1, ratio || pixelRatio)
    if (dotFill > 0) {
      var pitchPhys = Math.round(pitch * dpr)
      return Math.max(1, Math.min(pitchPhys - 1, Math.round(pitchPhys * dotFill))) / dpr
    }
    return screenSize(Math.min(pitch * 0.85, styleSize * 1.4), pitch)
  }
  function renderFrame(columns, rows) {
    return Mesh.renderFrame(root.geometry, root.caseState, root.lid, 0,
      root.yaw, root.pitch, columns, rows, root.lightBackground,
      root.rightLift, root.zoom, root.leftLift, root.budsArrival, root.smoothSampling,
      { left: root.leftTurn, right: root.rightTurn }, root.brightLidEdge)
  }
  function requestPaint() { canvas.requestPaint() }

  Behavior on lid { enabled: root.visible; NumberAnimation { duration: 350; easing.type: Easing.InOutCubic } }
  Behavior on rightLift { id: liftBehavior; enabled: root.visible && root.animatePodLifts; NumberAnimation { duration: liftBehavior.targetValue === 1 ? 840 : 420; easing.type: Easing.InOutCubic } }
  Behavior on leftLift { id: leftLiftBehavior; enabled: root.visible && root.animatePodLifts; NumberAnimation { duration: leftLiftBehavior.targetValue === 1 ? 840 : 420; easing.type: Easing.InOutCubic } }
  onVisibleChanged: if (visible) requestPaint()
  onBudsArrivalChanged: requestPaint(); onLeftTurnChanged: requestPaint(); onRightTurnChanged: requestPaint()
  onLidChanged: requestPaint(); onRightLiftChanged: requestPaint(); onLeftLiftChanged: requestPaint(); onCaseStateChanged: requestPaint()
  onBrightLidEdgeChanged: requestPaint(); onYawChanged: requestPaint(); onPitchChanged: requestPaint(); onDotPitchChanged: requestPaint(); onDotFillChanged: requestPaint()
  onZoomChanged: requestPaint(); onSmoothSamplingChanged: requestPaint(); onPixelRatioChanged: requestPaint()
  onLitForegroundChanged: requestPaint(); onShadowColorChanged: requestPaint(); onBackgroundColorChanged: requestPaint()

  Canvas {
    id: canvas; width: Math.ceil(root.width); height: Math.ceil(root.height)
    transform: Scale { xScale: root.canvasScale(canvas.width); yScale: root.canvasScale(canvas.height) }
    smooth: false; antialiasing: root.pixelRatio === 1
    property var _bandHead: new Int32Array(65)
    property var _bandNext: new Int32Array(0)
    property string _styleKey: ""
    property var _styleCache: null
    function cachedStyle(tonal, pitch) {
      var bg = root.backgroundColor, fg = root.litForeground, sh = root.shadowColor
      var key = (tonal ? "1|" : "0|") + pitch + "|" + bg + "|" + fg + "|" + sh
      if (_styleCache && _styleKey === key) return _styleCache
      var s = Mesh.dotStyle(tonal, pitch, bg, fg, sh)
      var fills = new Array(s.levels + 1)
      for (var b = 1; b <= s.levels; b++) {
        var c = s.colors[b]
        fills[b] = "rgb(" + Math.round(c[0] * 255) + "," + Math.round(c[1] * 255) + "," + Math.round(c[2] * 255) + ")"
      }
      s.fills = fills
      _styleKey = key; _styleCache = s
      return s
    }
    onPaint: {
      if (!root.visible) return
      var ctx = getContext("2d")
      ctx.clearRect(0, 0, canvas.width, canvas.height)
      var pr = root.pixelRatio, invPr = 1 / pr
      var pitch = root.effectiveDotPitch, cols = Math.max(1, Math.floor(root.width / pitch)), rows = Math.max(1, Math.floor(root.height / pitch))
      var frame = root.renderFrame(cols, rows), values = frame.values, len = values.length
      var style = cachedStyle(frame.tonal, pitch)
      var size = root.dotSizeFor(pitch, style.size, pr)
      var ox = Math.round((root.width - cols * pitch) * 0.5 * pr) * invPr
      var oy = Math.round((root.height - rows * pitch) * 0.5 * pr) * invPr
      var levels = style.levels, head = _bandHead
      if (head.length <= levels) { head = new Int32Array(levels + 1); _bandHead = head }
      head.fill(-1, 0, levels + 1)
      var next = _bandNext
      if (next.length < len) { next = new Int32Array(len); _bandNext = next }
      var levelFn = style.level
      for (var i = len - 1; i >= 0; i--) {
        var b = levelFn(values[i])
        if (b > 0) { next[i] = head[b]; head[b] = i }
      }
      var cov = frame.coverage, fills = style.fills, halfOff = 0.5 * pitch - size * 0.5, lastAlpha = -1
      for (var band = 1; band <= levels; band++) {
        var idx = head[band]
        if (idx === -1) continue
        ctx.fillStyle = fills[band]
        while (idx !== -1) {
          var alpha = cov ? cov[idx] : 1
          if (alpha !== lastAlpha) { ctx.globalAlpha = alpha; lastAlpha = alpha }
          var row = (idx / cols) | 0, col = idx - row * cols
          var left = Math.round((ox + col * pitch + halfOff) * pr) * invPr
          var top = Math.round((oy + row * pitch + halfOff) * pr) * invPr
          ctx.fillRect(left, top, size, size)
          idx = next[idx]
        }
      }
      if (lastAlpha !== 1) ctx.globalAlpha = 1
    }
  }
}
