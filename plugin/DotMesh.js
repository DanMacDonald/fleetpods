.import "rendering/Light.js" as Light
.import "rendering/Dark.js" as Dark

function parts(geometry, state, lid, time, rightLift, leftLift, budsArrival, podTurns) {
  if (rightLift === undefined) rightLift = state === "open-left" || state === "open-empty" ? 1 : 0
  if (leftLift === undefined) leftLift = state === "open-right" || state === "open-empty" ? 1 : 0
  var result = [], surfaceId = 0
  function add(batches, at, angle, mirror, scale, dockedPod) {
    surfaceId++
    for (var i = 0; i < batches.length; i++)
      result.push({ mesh: batches[i], at: at, angle: angle, surfaceId: surfaceId, shade: batches[i].shade,
        mirror: mirror || 1, scale: scale || 1, dockedPod: !!dockedPod })
  }
  function bud(side, docked, lift) {
    if (docked) {
      var turn = podTurns ? Math.max(0, Math.min(1, podTurns[side < 0 ? "left" : "right"] || 0)) : 0
      add(geometry.bud, [side * geometry.dock[0], geometry.dock[1] + (lift || 0) * 2.4, geometry.dock[2]],
        [geometry.dockAngle + (-0.50 - geometry.dockAngle) * turn, side * (Math.PI - 1.05) * turn, side * 0.05 * turn],
        side, 1, true)
    } else {
      var turn = budsArrival === undefined ? 1 : Math.max(0, Math.min(1, budsArrival))
      var turnAngle = (0.50 + Math.PI) * (1 - turn) + 1.05 * turn
      var separation = 0.55 - 0.05 * turn - 0.04 * Math.sin(Math.PI * turn)
      add(geometry.bud, [side * separation, 0, 0], [-0.50, -side * turnAngle, -side * 0.05], -side, 1.2)
    }
  }
  if (state === "") { bud(-1, false); bud(1, false) }
  else {
    add(geometry.body, [0, 0, 0], [0, 0, 0])
    add(geometry.lid, geometry.hinge, [lid * geometry.lidAngle, 0, 0])
    if (lid > 0.03) {
      if (leftLift < 1) bud(-1, true, leftLift)
      surfaceId = 3
      if (rightLift < 1) bud(1, true, rightLift)
    }
  }
  return result
}

function frame(geometry, state, lid, time, yaw, pitch, columns, rows, ink, rightLift, zoom, leftLift, budsArrival, smoothSampling, podTurns) {
  return renderFrame(geometry, state, lid, time, yaw, pitch, columns, rows, ink, rightLift, zoom, leftLift, budsArrival, smoothSampling, podTurns).values
}

function renderFrame(geometry, state, lid, time, yaw, pitch, columns, rows, ink, rightLift, zoom, leftLift, budsArrival, smoothSampling, podTurns, brightLidEdge) {
  var scene = parts(geometry, state, lid, time, rightLift, leftLift, budsArrival, podTurns)
  return renderScene(scene, {
    state: state, lid: lid, yaw: yaw, pitch: pitch, columns: columns, rows: rows, brightLidEdge: brightLidEdge === true,
    scale: Math.min(columns, rows) / (state === "" ? 2.95 : 3.6) * (zoom === undefined ? 1 : zoom)
  }, ink, smoothSampling)
}

function renderScene(scene, view, ink, smoothSampling) {
  var renderer = ink ? Light : Dark
  return smoothSampling ? renderer.renderSSAA(scene, view) : renderer.render(scene, view)
}

function dotStyle(tonal, pitch, background, foreground, shadow) {
  var style = (tonal ? Light : Dark).dotStyle(pitch, background, shadow)
  style.colors = []
  for (var band = 1; band <= style.levels; band++) {
    var mix = Math.pow(band / style.levels, style.exponent), base = style.base
    if (style.tone) mix = style.tone(mix)
    style.colors[band] = [base.r + (foreground.r - base.r) * mix, base.g + (foreground.g - base.g) * mix, base.b + (foreground.b - base.b) * mix]
  }
  return style
}
