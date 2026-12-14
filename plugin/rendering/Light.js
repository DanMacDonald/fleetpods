.import "Raster.js" as Raster
.import "CoveredDeck.js" as CoveredDeck

function zeroTone() { return 0 }
function ndot(n, a, b) { return n[a * 3] * n[b * 3] + n[a * 3 + 1] * n[b * 3 + 1] + n[a * 3 + 2] * n[b * 3 + 2] }

function prepareScene(scene, view) {
  var mapped = scene.map(function(p) { return p.mesh.matte && p.shade < 0.95 ? Object.assign({}, p, { shade: 0.57 }) : p })
  var separatePods = view.state !== "" && view.lid > 0.03, dockedPods = {}, groups = [], openingSurfaces = {}
  for (var p = 0; p < mapped.length; p++) {
    var part = mapped[p]
    if (part.dockedPod) dockedPods[part.surfaceId] = true
    if (part.dockedPod || view.state === "") openingSurfaces[part.surfaceId] = true
    if (separatePods) groups[part.surfaceId] = part.dockedPod ? part.surfaceId : 1
  }
  return { scene: mapped, separatePods: separatePods, dockedPods: dockedPods, groups: groups, openingSurfaces: openingSurfaces }
}

function shadeRaster(s, prep, view) {
  var cols = view.columns, rows = view.rows, scale = view.scale, state = view.state
  var depth = s.depth, normals = s.normals, surfaces = s.surfaces, materials = s.materials
  var edges = prep.separatePods ? featureEdges(depth, normals, surfaces, cols, rows) : null
  var shading = prep.separatePods ? composeShading(s.layers, prep.groups, surfaces, cols, rows, scale)
    : surfaceShading(depth, normals, materials, cols, rows, scale)
  var boundary = silhouetteDistance(depth, cols, rows)
  var values = new Float32Array(shading.length)
  for (var i = 0; i < values.length; i++) {
    if (depth[i] === -100) continue
    var v = shading[i]
    if (boundary[i] === 1) {
      var c = 2 * (1 - v) * 0.1
      v += 1.5 * c
      if (c > 0) v = Math.min(1, v * 4)
    }
    values[i] = state === "" && materials[i] >= 0.85 ? 0.63 * shading[i] + Math.max(0, v - shading[i]) : v
  }
  lidMaterialBoundaries(values, shading, s, prep.scene, cols, rows, boundary)
  if (prep.separatePods) dockedPodContrast(values, shading, depth, surfaces, materials, prep.dockedPods, cols, rows, edges, normals, s.cavities)
  lidRimSeparation(values, s, prep.scene, view, boundary)
  for (var i = 0; i < values.length; i++) values[i] = Math.max(values[i], s.openingCoverage[i])
  if (prep.separatePods) dockedOpeningSeparation(values, s, prep.dockedPods, cols, rows, boundary)
  for (var i = 0; i < values.length; i++) {
    if (materials[i] <= 0.2 && depth[i] !== -100 && boundary[i] !== 1) values[i] *= 0.8
    values[i] = Math.max(0, Math.min(1, values[i]))
  }
  CoveredDeck.blend(values, s, view)
  return values
}

function render(scene, view) {
  var prep = prepareScene(scene, view)
  var s = Raster.rasterize(prep.scene, view, { toneMode: 0, surfaceData: true, groups: prep.groups, openingSurfaces: prep.openingSurfaces })
  return { values: shadeRaster(s, prep, view), tonal: true }
}

function renderSSAA(scene, view) {
  var prep = prepareScene(scene, view)
  var bufs = Raster.rasterizeSSAA(prep.scene, view, { toneMode: 0, surfaceData: true, groups: prep.groups, openingSurfaces: prep.openingSurfaces })
  var len = view.columns * view.rows, values = new Float32Array(len)
  for (var b = 0; b < 4; b++) {
    var sample = shadeRaster(bufs[b], prep, view)
    for (var i = 0; i < len; i++) values[i] += sample[i] * 0.25
  }
  return { values: values, tonal: true, coverage: null }
}

function lidMaterialBoundaries(values, shading, s, scene, cols, rows, boundary) {
  var shades = []
  for (var p = 0; p < scene.length; p++)
    if (scene[p].surfaceId === 2 && scene[p].mesh.matte && scene[p].shade < 0.95) shades.push(scene[p].shade)
  if (!shades.length) return
  var depth = s.depth, surfaces = s.surfaces, materials = s.materials
  for (var y = 1; y < rows - 1; y++) for (var x = 1; x < cols - 1; x++) {
    var i = y * cols + x
    if (surfaces[i] !== 2 || materials[i] < 0.95 || boundary[i] <= 1 || values[i] <= shading[i]) continue
    for (var dy = -1; dy <= 1; dy++) for (var dx = -1; dx <= 1; dx++) {
      var j = i + dy * cols + dx
      if (surfaces[j] !== 2 || depth[j] > depth[i] + 0.01) continue
      for (var k = 0; k < shades.length; k++)
        if (Math.abs(materials[j] - shades[k]) < 0.0001) { values[i] = shading[i]; dy = 2; dx = 2; break }
    }
  }
}

function dockedOpeningSeparation(values, s, dockedPods, cols, rows, boundary) {
  var surfaces = s.surfaces, materials = s.materials, depth = s.depth, cov = s.openingCoverage
  for (var y = 1; y < rows - 1; y++) for (var x = 1; x < cols - 1; x++) {
    var i = y * cols + x, surface = surfaces[i]
    if (!dockedPods[surface] || materials[i] < 0.95 || cov[i] > 0.2 || boundary[i] === 1) continue
    var lidBehind = false, nearOpening = false
    for (var dy = -1; dy <= 1 && !lidBehind; dy++) for (var dx = -1; dx <= 1; dx++)
      if (surfaces[(y + dy) * cols + x + dx] === 2 && depth[(y + dy) * cols + x + dx] < depth[i]) lidBehind = true
    if (!lidBehind) continue
    for (var dy = -2; dy <= 2 && !nearOpening; dy++) for (var dx = -2; dx <= 2; dx++) {
      var sx = x + dx, sy = y + dy
      if (sx >= 0 && sy >= 0 && sx < cols && sy < rows && surfaces[sy * cols + sx] === surface && materials[sy * cols + sx] <= 0.2) nearOpening = true
    }
    if (nearOpening) values[i] = Math.min(values[i], 0.02)
  }
}

function lidRimSeparation(values, s, scene, view, boundary) {
  if (view.state === "" || view.lid < 0.3) return
  var lidPart = scene.find(function(p) { return p.surfaceId === 2 })
  if (!lidPart) return
  var a = lidPart.angle, face = Raster.rotate(0, -1, 0, a[0], a[1], a[2])
  if (Raster.rotate(face[0], face[1], face[2], view.pitch, view.yaw, 0)[2] < 0.5) return
  var surfaces = s.surfaces, materials = s.materials, cols = view.columns, rows = view.rows
  for (var y = 1; y < rows - 1; y++) for (var x = 1; x < cols - 1; x++) {
    var i = y * cols + x
    if (surfaces[i] !== 2 || boundary[i] <= 1) continue
    for (var dy = -1; dy <= 1; dy++) for (var dx = -1; dx <= 1; dx++) {
      var j = i + dy * cols + dx
      if ((dx || dy) && surfaces[j] === 2 && materials[j] >= 0.95 && boundary[j] === 1) { values[i] = Math.min(values[i], 0.02); dy = 2; break }
    }
  }
}

function dotStyle(pitch, background) {
  return {
    levels: 64, size: Math.max(1.05, pitch * 0.48), base: background, exponent: 1.75,
    level: function(v) { return Math.round(v * 64) },
    tone: function(t) { return t < 0.17 ? 0.17 * Math.pow(t / 0.17, 3) : 1 - 0.83 * Math.pow((1 - t) / 0.83, 3) }
  }
}

function composeShading(layers, groups, surfaces, cols, rows, scale) {
  var result = new Float32Array(surfaces.length), mask = new Uint8Array(surfaces.length)
  for (var g = 0; g < layers.length; g++) {
    var layer = layers[g]
    if (!layer) continue
    for (var i = 0; i < result.length; i++) mask[i] = groups[surfaces[i]] === g ? 1 : 0
    var tone = surfaceShading(layer.depth, layer.normals, layer.materials, cols, rows, scale, mask)
    for (var i = 0; i < result.length; i++) if (mask[i]) result[i] = tone[i]
  }
  return result
}

function dockedPodContrast(values, shading, depth, surfaces, materials, dockedPods, cols, rows, features, normals, cavities) {
  for (var y = 0; y < rows; y++) for (var x = 0; x < cols; x++) {
    var i = y * cols + x
    if (!dockedPods[surfaces[i]] || materials[i] <= 0.2) continue
    var ns = [x > 0 ? i - 1 : i, x + 1 < cols ? i + 1 : i, y > 0 ? i - cols : i, y + 1 < rows ? i + cols : i]
    var exposed = false, joint = false, overlap = false, hardBend = false
    for (var k = 0; k < 4; k++) {
      var j = ns[k]
      if (depth[j] === -100) exposed = true
      if (surfaces[j] === surfaces[i] && materials[j] > materials[i] + 0.04) joint = true
      if (depth[j] !== -100 && surfaces[j] !== surfaces[i] && depth[j] < depth[i]) overlap = true
      if (normals && surfaces[j] === surfaces[i]) {
        if (1 - ndot(normals, i, j) > 0.15 || Math.abs(depth[i] - depth[j]) > 0.08) hardBend = true
      }
    }
    if (exposed) continue
    var pale = Math.pow(shading[i], 0.85) * 0.34, internal = normals && normals[i * 3 + 2] > 0.45
    for (var dy = -2; internal && dy <= 2; dy++) for (var dx = -2; dx <= 2; dx++) {
      var sx = x + dx, sy = y + dy
      if (sx < 0 || sx >= cols || sy < 0 || sy >= rows || surfaces[sy * cols + sx] !== surfaces[i]) { internal = false; break }
    }
    var detail = joint ? 0.8 : overlap ? 0.7 : internal && hardBend && features ? features[i] * 0.85 : 0
    var shadow = internal ? Math.pow(Math.max(0, (shading[i] - 0.45) / 0.55), 1.5) * 0.65 : 0
    values[i] = Math.max(pale, detail, shadow, cavities ? Math.pow(cavities[i], 0.7) * 0.95 : 0)
  }
}

function featureEdges(depth, normals, surfaces, cols, rows) {
  var res = Math.max(1, Math.min(cols, rows) / 64), thr = 0.18 / (res * res)
  var horiz = new Float32Array(depth.length), vert = new Float32Array(depth.length), edges = new Float32Array(depth.length)
  function bend(a, b) {
    return depth[a] === -100 || depth[b] === -100 || surfaces[a] !== surfaces[b] ? 0 : Math.max(0, 1 - ndot(normals, a, b))
  }
  for (var y = 1; y < rows - 1; y++) for (var x = 1; x < cols - 1; x++) {
    var i = y * cols + x
    if (depth[i] === -100) continue
    horiz[i] = bend(i - 1, i + 1); vert[i] = bend(i - cols, i + cols)
    var ns = [i - 1, i + 1, i - cols, i + cols]
    for (var k = 0; k < 4; k++) {
      var j = ns[k]
      if (depth[j] !== -100 && surfaces[i] !== surfaces[j] && (depth[i] > depth[j] || (depth[i] === depth[j] && surfaces[i] > surfaces[j]))) edges[i] = 0.94
    }
  }
  for (var y = 1; y < rows - 1; y++) for (var x = 1; x < cols - 1; x++) {
    var i = y * cols + x
    if ((horiz[i] > thr && horiz[i] >= horiz[i - 1] && horiz[i] > horiz[i + 1])
        || (vert[i] > thr && vert[i] >= vert[i - cols] && vert[i] > vert[i + cols])) edges[i] = 0.94
  }
  return edges
}

function recessTone(depth, normals, cols, rows, scale, mask) {
  var tones = new Float32Array(depth.length), need = null, radius = Math.max(1, Math.round(scale * 0.10))
  if (mask) {
    need = new Uint8Array(depth.length)
    for (var y = 0; y < rows; y++) for (var x = 0; x < cols; x++) if (mask[y * cols + x])
      for (var dy = Math.max(0, y - 1); dy <= Math.min(rows - 1, y + 1); dy++)
        for (var dx = Math.max(0, x - 1); dx <= Math.min(cols - 1, x + 1); dx++) need[dy * cols + dx] = 1
  }
  function nearby(i, j) { return depth[j] !== -100 && Math.abs(depth[i] - depth[j]) < 0.16 && ndot(normals, i, j) > 0.75 }
  for (var y = radius; y < rows - radius; y++) for (var x = radius; x < cols - radius; x++) {
    var i = y * cols + x
    if (depth[i] === -100 || (need && !need[i])) continue
    var bend = 0, weight = 0
    for (var r = 1; r <= radius; r++) {
      var w = 1 - r / (radius + 1), curve = 0
      if (nearby(i, i - r) && nearby(i, i + r)) curve += normals[(i - r) * 3] - normals[(i + r) * 3]
      if (nearby(i, i - r * cols) && nearby(i, i + r * cols)) curve += normals[(i + r * cols) * 3 + 1] - normals[(i - r * cols) * 3 + 1]
      bend += Math.max(0, curve - 0.035) * w; weight += w
    }
    tones[i] = Math.min(0.65, bend / weight * 3.2)
  }
  var softened = new Float32Array(depth.length)
  for (var y = 1; y < rows - 1; y++) for (var x = 1; x < cols - 1; x++) {
    var i = y * cols + x
    if (depth[i] === -100 || (mask && !mask[i])) continue
    var total = 0, weight = 0
    for (var dy = -1; dy <= 1; dy++) for (var dx = -1; dx <= 1; dx++) {
      var j = i + dy * cols + dx
      if (!nearby(i, j)) continue
      var w = (dx === 0 ? 2 : 1) * (dy === 0 ? 2 : 1)
      total += tones[j] * w; weight += w
    }
    softened[i] = total / weight
  }
  return softened
}

function surfaceShading(depth, normals, materials, cols, rows, scale, mask) {
  var density = new Float32Array(depth.length), relief = recessTone(depth, normals, cols, rows, scale, mask)
  var radius = Math.max(2, Math.round(scale * 0.18))
  var dirs = [[1, 0], [1, 1], [0, 1], [-1, 1], [-1, 0], [-1, -1], [0, -1], [1, -1]]
  for (var y = 0; y < rows; y++) for (var x = 0; x < cols; x++) {
    var i = y * cols + x, z = depth[i]
    if (z === -100 || (mask && !mask[i])) continue
    if (materials[i] <= 0.2) { density[i] = 1; continue }
    var nx = normals[i * 3], ny = normals[i * 3 + 1], nz = normals[i * 3 + 2]
    var step = (1 - z / 6) / scale, px = (x + 0.5 - cols / 2) * step, py = (rows / 2 - y - 0.5) * step, occ = 0
    for (var k = 0; k < 8; k++) {
      var sx = x + dirs[k][0] * radius, sy = y + dirs[k][1] * radius
      if (sx < 0 || sx >= cols || sy < 0 || sy >= rows) continue
      var sz = depth[sy * cols + sx]
      if (sz === -100) continue
      var ss = (1 - sz / 6) / scale
      var dx = (sx + 0.5 - cols / 2) * ss - px, dy = (rows / 2 - sy - 0.5) * ss - py, dz = sz - z
      var dist = Math.sqrt(dx * dx + dy * dy + dz * dz)
      if (dist <= 0.50 && dist >= 0.0001) occ += Math.max(0, (nx * dx + ny * dy + nz * dz) / dist - 0.12) * Math.max(0, 1 - dist / 0.50)
    }
    var diffuse = Math.max(0, -0.13 * nx + 0.14 * ny + 0.9539392014 * 0.72 * nz)
    var tone = Math.pow(Math.max(0, Math.min(1, (0.84 - diffuse) / 0.74)), 1.15) * 0.85 * 1.57
    var ambient = Math.max(0, occ / 8 * 3.0 - 0.035)
    var volume = Math.min(0.9, tone + (ambient * 0.65 * 0.8 + relief[i] * 0.42) * (1 - tone))
    var abs = Math.max(0, Math.min(1, (1 - materials[i]) / 0.8))
    density[i] = volume + abs * (1 - volume)
  }
  return density
}

function silhouetteDistance(depth, cols, rows) {
  var d = new Uint8Array(depth.length)
  for (var y = 0; y < rows; y++) for (var x = 0; x < cols; x++)
    if (depth[y * cols + x] !== -100) d[y * cols + x] = Math.min(x === 0 ? 1 : d[y * cols + x - 1] + 1, y === 0 ? 1 : d[(y - 1) * cols + x] + 1, 4)
  for (var y = rows - 1; y >= 0; y--) for (var x = cols - 1; x >= 0; x--)
    if (depth[y * cols + x] !== -100) d[y * cols + x] = Math.min(d[y * cols + x], x === cols - 1 ? 1 : d[y * cols + x + 1] + 1, y === rows - 1 ? 1 : d[(y + 1) * cols + x] + 1)
  return d
}
