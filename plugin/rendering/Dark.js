.import "Raster.js" as Raster
.import "CoveredDeck.js" as CoveredDeck
function finish(samples, view, cover) {
  if (cover > 0) CoveredDeck.blend(samples.light, samples, view)
  if (view.brightLidEdge && view.state && view.lid > 0.85) {
    var amt = Math.min(1, (view.lid - 0.85) / 0.15)
    for (var x = 0; x < view.columns; x++) for (var y = 0; y < view.rows; y++) { var i = y * view.columns + x; if (!samples.surfaces[i]) continue; if (samples.surfaces[i] === 2) samples.light[i] += (1 - samples.light[i]) * amt; break }
  }
  return samples.light
}
function render(scene, view) { var cover = view.state === "" ? 0 : Math.max(0, 1 - view.lid / 0.15); return { values: finish(Raster.rasterize(scene, view, { toneMode: 1, surfaceData: cover > 0 }), view, cover), tonal: false } }
function renderSSAA(scene, view) {
  var cover = view.state === "" ? 0 : Math.max(0, 1 - view.lid / 0.15), bufs = Raster.rasterizeSSAA(scene, view, { toneMode: 1, surfaceData: cover > 0 }), len = view.columns * view.rows, values = new Float32Array(len), coverage = new Float32Array(len)
  for (var b = 0; b < 4; b++) { var l = finish(bufs[b], view, cover); for (var i = 0; i < len; i++) if (l[i] > 0) { values[i] += l[i] * 0.25; coverage[i] += 0.25 } }
  for (var i = 0; i < len; i++) if (coverage[i] > 0) values[i] /= coverage[i]
  return { values: values, tonal: false, coverage: coverage }
}
function artworkTone(n, shade, matte) { var t = vertexTone(n, shade, matte); return matte || shade < 0.85 ? t : Math.max(0, Math.min(1, 0.73 * (t + 0.57 * Math.max(0, n[2]) * (shade - t)))) }
function vertexTone(n, shade, matte) {
  var diff = Math.max(0, -0.45 * n[0] + 0.65 * n[1] + 0.61 * n[2]); if (matte) return shade * (0.24 + 0.40 * Math.min(1, diff))
  var r = 1 - Math.abs(n[2]), h = Math.max(0, -0.25 * n[0] + 0.36 * n[1] + 0.90 * n[2]), h2 = h * h, h4 = h2 * h2, h8 = h4 * h4
  return Math.min(1, (0.08 + 0.77 * diff + 0.28 * h8 * h8 * h8 + r * r * r * 0.10) * shade)
}
function dotStyle(pitch, bg, shadow) {
  return { levels: 16, size: Math.max(0.85, pitch * 0.40), base: shadow, exponent: 0.85, level: function(v) { if (v <= 0) return 0; if (v > 0.40) v = 0.40 + (v - 0.40) * 1.85; var t = Math.max(0, Math.min(1, (v - 0.16) / 0.64)); return Math.max(1, Math.ceil(t * t * (3 - 2 * t) * 16)) } }
}
