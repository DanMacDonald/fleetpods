.import "rendering/Light.js" as Light
.import "rendering/Dark.js" as Dark
function parts(geometry, state, lid, time, rightLift, leftLift, budsArrival, podTurns) {
  if (rightLift === undefined) rightLift = state === "open-left" || state === "open-empty" ? 1 : 0
  if (leftLift === undefined) leftLift = state === "open-right" || state === "open-empty" ? 1 : 0
  var result = [], surfaceId = 0
  function add(batches, at, angle, mirror, scale, dockedPod) { surfaceId++; for (var i = 0; i < batches.length; i++) result.push({ mesh: batches[i], at: at, angle: angle, surfaceId: surfaceId, shade: batches[i].shade, mirror: mirror || 1, scale: scale || 1, dockedPod: !!dockedPod }) }
  function bud(side, docked, lift) {
    if (docked) { var t = podTurns ? Math.max(0, Math.min(1, podTurns[side < 0 ? "left" : "right"] || 0)) : 0; add(geometry.bud, [side * geometry.dock[0], geometry.dock[1] + (lift || 0) * 2.4, geometry.dock[2]], [geometry.dockAngle + (-0.50 - geometry.dockAngle) * t, side * (Math.PI - 1.05) * t, side * 0.05 * t], side, 1, true) }
    else { var t = budsArrival === undefined ? 1 : Math.max(0, Math.min(1, budsArrival)); add(geometry.bud, [side * (0.55 - 0.05 * t - 0.04 * Math.sin(Math.PI * t)), 0, 0], [-0.50, -side * ((0.50 + Math.PI) * (1 - t) + 1.05 * t), -side * 0.05], -side, 1.2) }
  }
  if (state === "") { bud(-1, false); bud(1, false) }
  else { add(geometry.body, [0, 0, 0], [0, 0, 0]); add(geometry.lid, geometry.hinge, [lid * geometry.lidAngle, 0, 0]); if (lid > 0.03) { if (leftLift < 1) bud(-1, true, leftLift); surfaceId = 3; if (rightLift < 1) bud(1, true, rightLift) } }
  return result
}
function frame(g, st, lid, t, y, p, c, r, ink, rl, z, ll, ba, ss, pt) { return renderFrame(g, st, lid, t, y, p, c, r, ink, rl, z, ll, ba, ss, pt).values }
function renderFrame(g, st, lid, t, y, p, c, r, ink, rl, z, ll, ba, ss, pt, ble) { return renderScene(parts(g, st, lid, t, rl, ll, ba, pt), { state: st, lid: lid, yaw: y, pitch: p, columns: c, rows: r, brightLidEdge: ble === true, scale: Math.min(c, r) / (st === "" ? 2.95 : 3.6) * (z === undefined ? 1 : z) }, ink, ss) }
function renderScene(scene, view, ink, ss) { var r = ink ? Light : Dark; return ss ? r.renderSSAA(scene, view) : r.render(scene, view) }
function dotStyle(tonal, pitch, bg, fg, shadow) {
  var style = (tonal ? Light : Dark).dotStyle(pitch, bg, shadow); style.colors = []
  for (var b = 1; b <= style.levels; b++) { var m = Math.pow(b / style.levels, style.exponent), base = style.base; if (style.tone) m = style.tone(m); style.colors[b] = [base.r + (fg.r - base.r) * m, base.g + (fg.g - base.g) * m, base.b + (fg.b - base.b) * m] }
  return style
}
