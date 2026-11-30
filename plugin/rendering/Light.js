.import "Raster.js" as Raster
.import "CoveredDeck.js" as CoveredDeck

function defaults() {
  return {
    exteriorWidth: 0.1, exteriorOutline: 2, interiorWidth: 0, interiorOutline: 2,
    outline: 1.5, edgeGain: 4, podOutline: 1, podShading: 0.63, surfaceShading: 1.57,
    frontalLight: 0.72, lightX: -0.13, lightY: 0.14, softness: 1.15, contactShadows: 0.8,
    recessRelief: 0.42, recessShade: 0.57, ventInk: 0.8, paletteCurve: 1.75,
    contrast: 3, contrastPivot: 0.17, dotPitch: 3, dotSize: 2
  }
}

function render(scene, view) {
  var settings = defaults()
  scene = scene.map(function(part) {
    return part.mesh.matte && part.shade < 0.95 ? Object.assign({}, part, { shade: settings.recessShade }) : part
  })
  var columns = view.columns, rows = view.rows, scale = view.scale, state = view.state, lid = view.lid
  var separatePods = state !== "" && lid > 0.03
  var dockedPods = {}, shadingGroups = [], openingSurfaces = {}
  for (var p = 0; p < scene.length; p++) {
    var part = scene[p]
    if (part.dockedPod) dockedPods[part.surfaceId] = true
    if (part.dockedPod || state === "") openingSurfaces[part.surfaceId] = true
    if (separatePods) shadingGroups[part.surfaceId] = part.dockedPod ? part.surfaceId : 1
  }
  var samples = Raster.rasterize(scene, view, { vertexTone: vertexTone, surfaceData: true, groups: shadingGroups, openingSurfaces: openingSurfaces })
  var depth = samples.depth, light = samples.light, facing = samples.facing, normals = samples.normals
  var surfaces = samples.surfaces, materials = samples.materials, cavities = samples.cavities
  var edges = featureEdges(depth, normals, surfaces, columns, rows, state === "")
  if (state !== "" && lid <= 0.03) closedCaseSeam(edges, depth, surfaces, columns, rows)
  var traced = meshContours(samples.contours, depth, surfaces, columns, rows)
  for (var i = 0; i < edges.length; i++) edges[i] = Math.max(traced.interior[i] ? 0 : edges[i], traced.edges[i])
  var shading = separatePods ? composeSurfaceShading(samples.layers, shadingGroups, surfaces, columns, rows, scale, settings)
    : surfaceShading(light, depth, normals, materials, columns, rows, scale, settings)
  var values = stipple(light, depth, facing, columns, rows, edges, shading, settings)
  if (state === "") softenPodShell(values, shading, materials, settings)
  lidMaterialBoundaries(values, shading, samples, scene, columns, rows)
  dockedPodContrast(values, shading, depth, surfaces, materials, dockedPods, columns, rows, edges, normals, cavities)
  lidRimSeparation(values, samples, scene, view)
  for (var i = 0; i < values.length; i++) values[i] = Math.max(values[i], samples.openingCoverage[i])
  dockedOpeningSeparation(values, samples, dockedPods, columns, rows)
  for (var i = 0; i < values.length; i++) {
    if (materials[i] <= 0.2 && depth[i] !== -100 && !onSilhouette(depth, i, columns, rows)) values[i] *= settings.ventInk
    values[i] = Math.max(0, Math.min(1, values[i]))
  }
  CoveredDeck.blend(values, samples, view)
  return { values: values, tonal: true }
}

function onSilhouette(depth, i, columns, rows) {
  var x = i % columns, y = (i - x) / columns
  return x === 0 || y === 0 || x === columns - 1 || y === rows - 1
    || depth[i - 1] === -100 || depth[i + 1] === -100 || depth[i - columns] === -100 || depth[i + columns] === -100
}

function softenPodShell(values, shading, materials, settings) {
  settings = settings || defaults()
  for (var i = 0; i < values.length; i++)
    if (materials[i] >= 0.85) values[i] = settings.podShading * shading[i] + settings.podOutline * Math.max(0, values[i] - shading[i])
}

function lidMaterialBoundaries(values, shading, samples, scene, columns, rows) {
  var matte = {}
  for (var p = 0; p < scene.length; p++) {
    var part = scene[p]
    if (part.surfaceId === 2 && part.mesh.matte && part.shade < 0.95) (matte[part.surfaceId] = matte[part.surfaceId] || []).push(part.shade)
  }
  var depth = samples.depth, surfaces = samples.surfaces, materials = samples.materials
  var boundary = silhouetteDistance(depth, columns, rows)
  for (var y = 1; y < rows - 1; y++) for (var x = 1; x < columns - 1; x++) {
    var i = y * columns + x, shades = matte[surfaces[i]]
    if (!shades || materials[i] < 0.95 || boundary[i] <= 1 || values[i] <= shading[i]) continue
    var contrastEdge = false
    for (var dy = -1; dy <= 1 && !contrastEdge; dy++) for (var dx = -1; dx <= 1; dx++) {
      var j = i + dy * columns + dx
      if (surfaces[j] !== surfaces[i] || depth[j] > depth[i] + 0.01) continue
      for (var k = 0; k < shades.length; k++) if (Math.abs(materials[j] - shades[k]) < 0.0001) { contrastEdge = true; break }
    }
    if (contrastEdge) values[i] = shading[i]
  }
}

function dockedOpeningSeparation(values, samples, dockedPods, columns, rows) {
  var surfaces = samples.surfaces, materials = samples.materials, depth = samples.depth, coverage = samples.openingCoverage
  for (var y = 1; y < rows - 1; y++) for (var x = 1; x < columns - 1; x++) {
    var i = y * columns + x, surface = surfaces[i]
    if (!dockedPods[surface] || materials[i] < 0.95 || coverage[i] > 0.2 || onSilhouette(depth, i, columns, rows)) continue
    var lidBehind = false, nearOpening = false
    for (var dy = -1; dy <= 1 && !lidBehind; dy++) for (var dx = -1; dx <= 1; dx++) {
      var j = (y + dy) * columns + x + dx
      if (surfaces[j] === 2 && depth[j] < depth[i]) lidBehind = true
    }
    if (!lidBehind) continue
    for (var dy = -2; dy <= 2 && !nearOpening; dy++) for (var dx = -2; dx <= 2; dx++) {
      var sx = x + dx, sy = y + dy
      if (sx >= 0 && sy >= 0 && sx < columns && sy < rows && surfaces[sy * columns + sx] === surface && materials[sy * columns + sx] <= 0.2) nearOpening = true
    }
    if (nearOpening) values[i] = Math.min(values[i], 0.02)
  }
}

function lidRimSeparation(values, samples, scene, view) {
  if (view.state === "" || view.lid < 0.3) return
  var lidPart = scene.find(function(p) { return p.surfaceId === 2 })
  if (!lidPart) return
  var a = lidPart.angle, face = Raster.rotate(0, -1, 0, a[0], a[1], a[2])
  if (Raster.rotate(face[0], face[1], face[2], view.pitch, view.yaw, 0)[2] < 0.5) return
  var depth = samples.depth, surfaces = samples.surfaces, materials = samples.materials
  var columns = view.columns, rows = view.rows, boundary = silhouetteDistance(depth, columns, rows)
  for (var y = 1; y < rows - 1; y++) for (var x = 1; x < columns - 1; x++) {
    var i = y * columns + x
    if (surfaces[i] !== 2 || boundary[i] <= 1) continue
    for (var dy = -1; dy <= 1; dy++) for (var dx = -1; dx <= 1; dx++) {
      if (!dx && !dy) continue
      var j = i + dy * columns + dx
      if (surfaces[j] === 2 && materials[j] >= 0.95 && boundary[j] === 1) { values[i] = Math.min(values[i], 0.02); dy = 2; break }
    }
  }
}

function vertexTone(n, shade) {
  var diffuse = Math.max(0, -0.45 * n[0] + 0.65 * n[1] + 0.61 * n[2])
  return Math.min(1, (0.20 + 0.80 * diffuse) * shade)
}

function dotStyle(pitch, background) {
  var settings = defaults()
  return {
    levels: 64, size: Math.max(1.05, pitch * 0.48), base: background, exponent: settings.paletteCurve,
    level: function(value) { return Math.round(value * 64) },
    tone: function(mix) { return contrastTone(mix, settings.contrast, settings.contrastPivot) }
  }
}

function contrastTone(t, contrast, pivot) {
  return t < pivot ? pivot * Math.pow(t / pivot, contrast) : 1 - (1 - pivot) * Math.pow((1 - t) / (1 - pivot), contrast)
}

function closedCaseSeam(edges, depth, surfaces, columns, rows) {
  var seam = new Int32Array(columns)
  for (var x = 0; x < columns; x++) {
    seam[x] = -1
    for (var y = 0; y < rows - 1; y++) {
      var i = y * columns + x
      if (surfaces[i] === 2 && surfaces[i + columns] === 1 && (seam[x] < 0 || depth[i] > depth[seam[x] * columns + x])) seam[x] = y
    }
  }
  for (var x = 0; x < columns; x++) if (seam[x] >= 0) {
    for (var dy = -2; dy <= 2; dy++) for (var dx = -1; dx <= 1; dx++) {
      var sx = x + dx, sy = seam[x] + dy
      if (sx >= 0 && sx < columns && sy >= 0 && sy < rows) edges[sy * columns + sx] = 0
    }
  }
  for (var x = 0; x < columns; x++) if (seam[x] >= 0) edges[seam[x] * columns + x] = 0.94
}

function composeSurfaceShading(layers, groups, surfaces, columns, rows, scale, settings) {
  settings = settings || defaults()
  var result = new Float32Array(surfaces.length)
  for (var group = 0; group < layers.length; group++) {
    var layer = layers[group]
    if (!layer) continue
    var mask = new Uint8Array(surfaces.length)
    for (var i = 0; i < result.length; i++) mask[i] = groups[surfaces[i]] === group ? 1 : 0
    var tone = surfaceShading(null, layer.depth, layer.normals, layer.materials, columns, rows, scale, settings, mask)
    for (var i = 0; i < result.length; i++) if (mask[i]) result[i] = tone[i]
  }
  return result
}

function dockedPodContrast(values, shading, depth, surfaces, materials, dockedPods, columns, rows, features, normals, cavities) {
  for (var y = 0; y < rows; y++) for (var x = 0; x < columns; x++) {
    var i = y * columns + x
    if (!dockedPods[surfaces[i]] || materials[i] <= 0.2) continue
    var neighbors = [x > 0 ? i - 1 : i, x + 1 < columns ? i + 1 : i, y > 0 ? i - columns : i, y + 1 < rows ? i + columns : i]
    var exposed = false, joint = false, overlapBoundary = false, hardBend = false
    for (var k = 0; k < 4; k++) {
      var j = neighbors[k]
      if (depth[j] === -100) exposed = true
      if (surfaces[j] === surfaces[i] && materials[j] > materials[i] + 0.04) joint = true
      if (depth[j] !== -100 && surfaces[j] !== surfaces[i] && depth[j] < depth[i]) overlapBoundary = true
      if (normals && surfaces[j] === surfaces[i]) {
        var bend = 1 - normals[i * 3] * normals[j * 3] - normals[i * 3 + 1] * normals[j * 3 + 1] - normals[i * 3 + 2] * normals[j * 3 + 2]
        if (bend > 0.15 || Math.abs(depth[i] - depth[j]) > 0.08) hardBend = true
      }
    }
    if (exposed) continue
    var pale = Math.pow(shading[i], 0.85) * 0.34
    var internal = normals && normals[i * 3 + 2] > 0.45
    for (var dy = -2; internal && dy <= 2; dy++) for (var dx = -2; dx <= 2; dx++) {
      var sx = x + dx, sy = y + dy
      if (sx < 0 || sx >= columns || sy < 0 || sy >= rows || surfaces[sy * columns + sx] !== surfaces[i]) { internal = false; break }
    }
    var detail = joint ? 0.8 : overlapBoundary ? 0.7 : internal && hardBend && features ? features[i] * 0.85 : 0
    var shadow = internal ? Math.pow(Math.max(0, (shading[i] - 0.45) / 0.55), 1.5) * 0.65 : 0
    var cavity = cavities ? Math.pow(cavities[i], 0.7) * 0.95 : 0
    values[i] = Math.max(pale, detail, shadow, cavity)
  }
}

function meshContours(contours, depth, surfaces, columns, rows) {
  var result = new Float32Array(depth.length), interior = new Uint8Array(depth.length)
  for (var c = 0; c < contours.length; c++) {
    var contour = contours[c], pts = contour.points
    for (var p = 2; p < pts.length; p++) {
      var a = pts[0], b = pts[p - 1], d = pts[p]
      var area = (b[1] - d[1]) * (a[0] - d[0]) + (d[0] - b[0]) * (a[1] - d[1])
      if (Math.abs(area) < 0.00001) continue
      var x0 = Math.max(0, Math.floor(Math.min(a[0], b[0], d[0]))), x1 = Math.min(columns - 1, Math.ceil(Math.max(a[0], b[0], d[0])))
      var y0 = Math.max(0, Math.floor(Math.min(a[1], b[1], d[1]))), y1 = Math.min(rows - 1, Math.ceil(Math.max(a[1], b[1], d[1])))
      for (var y = y0; y <= y1; y++) for (var x = x0; x <= x1; x++) {
        var u = ((b[1] - d[1]) * (x + 0.5 - d[0]) + (d[0] - b[0]) * (y + 0.5 - d[1])) / area
        var v = ((d[1] - a[1]) * (x + 0.5 - d[0]) + (a[0] - d[0]) * (y + 0.5 - d[1])) / area
        var w = 1 - u - v, i = y * columns + x
        if (u >= 0 && v >= 0 && w >= 0 && surfaces[i] === contour.surfaceId && depth[i] !== -100
            && u * a[4] + v * b[4] + w * d[4] > 0.05 && depth[i] <= u * a[2] + v * b[2] + w * d[2] + 0.012) interior[i] = 1
      }
    }
    for (var p = 1; p < pts.length; p++) {
      var a = pts[p - 1], b = pts[p], x = Math.floor(a[0]), y = Math.floor(a[1]), endX = Math.floor(b[0]), endY = Math.floor(b[1])
      var dx = Math.abs(endX - x), dy = -Math.abs(endY - y), sx = x < endX ? 1 : -1, sy = y < endY ? 1 : -1, error = dx + dy
      var vx = b[0] - a[0], vy = b[1] - a[1], length2 = vx * vx + vy * vy
      var bias = 0.012 + Math.abs(b[2] - a[2]) / Math.max(1, Math.sqrt(length2))
      while (true) {
        var t = length2 ? Math.max(0, Math.min(1, ((x + 0.5 - a[0]) * vx + (y + 0.5 - a[1]) * vy) / length2)) : 0
        var z = a[2] + t * (b[2] - a[2]), nz = a[4] + t * (b[4] - a[4]), i = y * columns + x
        if (x >= 0 && x < columns && y >= 0 && y < rows && nz > 0.05 && surfaces[i] === contour.surfaceId
            && depth[i] !== -100 && depth[i] - z <= bias) result[i] = 0.82
        if (x === endX && y === endY) break
        var twice = 2 * error
        if (twice >= dy) { error += dy; x += sx }
        if (twice <= dx) { error += dx; y += sy }
      }
    }
  }
  return { edges: result, interior: interior }
}

function featureEdges(depth, normals, surfaces, columns, rows, sharpOnly) {
  var resolution = Math.max(1, Math.min(columns, rows) / 64), threshold = 0.18 / (resolution * resolution)
  var horizontal = new Float32Array(depth.length), vertical = new Float32Array(depth.length), edges = new Float32Array(depth.length)
  function bend(a, b) {
    if (depth[a] === -100 || depth[b] === -100 || surfaces[a] !== surfaces[b]) return 0
    return Math.max(0, 1 - normals[a * 3] * normals[b * 3] - normals[a * 3 + 1] * normals[b * 3 + 1] - normals[a * 3 + 2] * normals[b * 3 + 2])
  }
  function sharp(a, b) { return depth[a] !== -100 && depth[b] !== -100 && surfaces[a] === surfaces[b] && (bend(a, b) > 0.15 || Math.abs(depth[a] - depth[b]) > 0.08) }
  for (var y = 1; y < rows - 1; y++) for (var x = 1; x < columns - 1; x++) {
    var i = y * columns + x
    if (depth[i] === -100) continue
    horizontal[i] = bend(i - 1, i + 1); vertical[i] = bend(i - columns, i + columns)
    if (sharpOnly) {
      if (!sharp(i - 1, i) && !sharp(i, i + 1)) horizontal[i] = 0
      if (!sharp(i - columns, i) && !sharp(i, i + columns)) vertical[i] = 0
    }
    var ns = [i - 1, i + 1, i - columns, i + columns]
    for (var k = 0; k < 4; k++) {
      var j = ns[k]
      if (depth[j] !== -100 && surfaces[i] !== surfaces[j] && (depth[i] > depth[j] || (depth[i] === depth[j] && surfaces[i] > surfaces[j]))) edges[i] = 0.94
    }
  }
  for (var y = 1; y < rows - 1; y++) for (var x = 1; x < columns - 1; x++) {
    var i = y * columns + x
    if ((horizontal[i] > threshold && horizontal[i] >= horizontal[i - 1] && horizontal[i] > horizontal[i + 1])
        || (vertical[i] > threshold && vertical[i] >= vertical[i - columns] && vertical[i] > vertical[i + columns])) edges[i] = 0.94
  }
  return edges
}

function matteTone(nx, ny, nz, settings) {
  settings = settings || defaults()
  var diffuse = Math.max(0, settings.lightX * nx + settings.lightY * ny + 0.9539392014 * settings.frontalLight * nz)
  return Math.pow(Math.max(0, Math.min(1, (0.84 - diffuse) / 0.74)), settings.softness) * 0.85 * settings.surfaceShading
}

function recessTone(depth, normals, columns, rows, scale, mask) {
  var tones = new Float32Array(depth.length), need = null
  if (mask) {
    need = new Uint8Array(depth.length)
    for (var y = 0; y < rows; y++) for (var x = 0; x < columns; x++) if (mask[y * columns + x]) {
      for (var dy = Math.max(0, y - 1); dy <= Math.min(rows - 1, y + 1); dy++)
        for (var dx = Math.max(0, x - 1); dx <= Math.min(columns - 1, x + 1); dx++) need[dy * columns + dx] = 1
    }
  }
  var radius = Math.max(1, Math.round(scale * 0.10))
  function nearby(i, j) {
    return depth[j] !== -100 && Math.abs(depth[i] - depth[j]) < 0.16
      && normals[i * 3] * normals[j * 3] + normals[i * 3 + 1] * normals[j * 3 + 1] + normals[i * 3 + 2] * normals[j * 3 + 2] > 0.75
  }
  for (var y = radius; y < rows - radius; y++) for (var x = radius; x < columns - radius; x++) {
    var i = y * columns + x
    if (depth[i] === -100 || (need && !need[i])) continue
    var bend = 0, weight = 0
    for (var r = 1; r <= radius; r++) {
      var w = 1 - r / (radius + 1), curve = 0
      if (nearby(i, i - r) && nearby(i, i + r)) curve += normals[(i - r) * 3] - normals[(i + r) * 3]
      if (nearby(i, i - r * columns) && nearby(i, i + r * columns)) curve += normals[(i + r * columns) * 3 + 1] - normals[(i - r * columns) * 3 + 1]
      bend += Math.max(0, curve - 0.035) * w; weight += w
    }
    tones[i] = Math.min(0.65, bend / weight * 3.2)
  }
  var softened = new Float32Array(depth.length)
  for (var y = 1; y < rows - 1; y++) for (var x = 1; x < columns - 1; x++) {
    var i = y * columns + x
    if (depth[i] === -100 || (mask && !mask[i])) continue
    var total = 0, weight = 0
    for (var dy = -1; dy <= 1; dy++) for (var dx = -1; dx <= 1; dx++) {
      var j = i + dy * columns + dx
      if (!nearby(i, j)) continue
      var w = (dx === 0 ? 2 : 1) * (dy === 0 ? 2 : 1)
      total += tones[j] * w; weight += w
    }
    softened[i] = total / weight
  }
  return softened
}

function surfaceShading(light, depth, normals, materials, columns, rows, scale, settings, mask) {
  settings = settings || defaults()
  var density = new Float32Array(depth.length), relief = recessTone(depth, normals, columns, rows, scale, mask)
  var radius = Math.max(2, Math.round(scale * 0.18)), reach = 0.50
  var dirs = [[1, 0], [1, 1], [0, 1], [-1, 1], [-1, 0], [-1, -1], [0, -1], [1, -1]]
  for (var y = 0; y < rows; y++) for (var x = 0; x < columns; x++) {
    var i = y * columns + x, z = depth[i]
    if (z === -100 || (mask && !mask[i])) continue
    if (materials[i] <= 0.2) { density[i] = 1; continue }
    var nx = normals[i * 3], ny = normals[i * 3 + 1], nz = normals[i * 3 + 2]
    var step = (1 - z / 6) / scale, px = (x + 0.5 - columns / 2) * step, py = (rows / 2 - y - 0.5) * step, occlusion = 0
    for (var k = 0; k < 8; k++) {
      var sx = x + dirs[k][0] * radius, sy = y + dirs[k][1] * radius
      if (sx < 0 || sx >= columns || sy < 0 || sy >= rows) continue
      var sampleZ = depth[sy * columns + sx]
      if (sampleZ === -100) continue
      var sampleStep = (1 - sampleZ / 6) / scale
      var dx = (sx + 0.5 - columns / 2) * sampleStep - px, dy = (rows / 2 - sy - 0.5) * sampleStep - py, dz = sampleZ - z
      var dist = Math.sqrt(dx * dx + dy * dy + dz * dz)
      if (dist <= reach && dist >= 0.0001)
        occlusion += Math.max(0, (nx * dx + ny * dy + nz * dz) / dist - 0.12) * Math.max(0, 1 - dist / reach)
    }
    var ambient = Math.max(0, occlusion / 8 * 3.0 - 0.035), tone = matteTone(nx, ny, nz, settings)
    var volume = Math.min(0.9, tone + (ambient * 0.65 * settings.contactShadows + relief[i] * settings.recessRelief) * (1 - tone))
    var absorption = Math.max(0, Math.min(1, (1 - materials[i]) / 0.8))
    density[i] = volume + absorption * (1 - volume)
  }
  return density
}

function silhouetteDistance(depth, columns, rows) {
  var d = new Uint8Array(depth.length)
  for (var y = 0; y < rows; y++) for (var x = 0; x < columns; x++) {
    var i = y * columns + x
    if (depth[i] !== -100) d[i] = Math.min(x === 0 ? 1 : d[i - 1] + 1, y === 0 ? 1 : d[i - columns] + 1, 4)
  }
  for (var y = rows - 1; y >= 0; y--) for (var x = columns - 1; x >= 0; x--) {
    var i = y * columns + x
    if (depth[i] !== -100) d[i] = Math.min(d[i], x === columns - 1 ? 1 : d[i + 1] + 1, y === rows - 1 ? 1 : d[i + columns] + 1)
  }
  return d
}

function stipple(light, depth, facing, columns, rows, features, shading, settings) {
  settings = settings || defaults()
  var dots = new Float32Array(light.length), exterior = new Float32Array(light.length), interior = new Float32Array(light.length)
  var boundary = silhouetteDistance(depth, columns, rows)
  for (var y = 0; y < rows; y++) for (var x = 0; x < columns; x++) {
    var i = y * columns + x
    if (depth[i] === -100) continue
    var edge = boundary[i] === 1 ? 1 : boundary[i] > 2 && features ? features[i] : 0
    var ns = [x > 0 ? i - 1 : i, x + 1 < columns ? i + 1 : i, y > 0 ? i - columns : i, y + 1 < rows ? i + columns : i]
    for (var k = 0; k < 4; k++) if (depth[ns[k]] !== -100 && depth[i] - depth[ns[k]] > 0.16 && boundary[i] > 2) edge = Math.max(edge, 0.92)
    if (boundary[i] === 1) exterior[i] = edge; else interior[i] = edge
    dots[i] = shading ? shading[i] : Math.pow(Math.max(0, Math.min(1, (0.28 - light[i]) / 0.25)), 1.8)
  }
  var outside = outlineLayer(exterior, columns, rows, settings.exteriorWidth)
  var inside = outlineLayer(interior, columns, rows, settings.interiorWidth)
  var outerOpacity = Math.min(1, settings.exteriorWidth), innerOpacity = Math.min(1, settings.interiorWidth)
  for (var i = 0; i < dots.length; i++) {
    if (depth[i] === -100) continue
    var hasOuter = outside.coverage[i] > 0 && settings.exteriorOutline > 0
    var hasInner = inside.coverage[i] > 0 && settings.interiorOutline > 0
    var outer = settings.exteriorOutline * (outside.ink[i] - dots[i] * outside.coverage[i]) * outerOpacity
    var inner = settings.interiorOutline * (inside.ink[i] - dots[i] * inside.coverage[i]) * innerOpacity
    var contrast = hasOuter && hasInner ? Math.max(outer, inner) : hasOuter ? outer : hasInner ? inner : 0
    dots[i] += settings.outline * contrast
    if (contrast > 0) dots[i] = Math.min(1, dots[i] * settings.edgeGain)
  }
  return dots
}

function outlineLayer(outlines, columns, rows, width) {
  var mask = new Float32Array(outlines.length)
  for (var i = 0; i < mask.length; i++) mask[i] = outlines[i] > 0 ? 1 : 0
  return { ink: resizeOutlines(outlines, columns, rows, width), coverage: resizeOutlines(mask, columns, rows, width) }
}

function resizeOutlines(source, columns, rows, width) {
  if (width <= 0) return new Float32Array(source.length)
  if (width <= 1) return source
  var radius = (width - 1) / 2, inner = Math.floor(radius), outer = Math.ceil(radius), blend = radius - inner
  var result = new Float32Array(source.length)
  for (var y = 0; y < rows; y++) for (var x = 0; x < columns; x++) {
    var near = 0, far = 0
    for (var dy = -outer; dy <= outer; dy++) for (var dx = -outer; dx <= outer; dx++) {
      if (Math.abs(dx) + Math.abs(dy) > outer) continue
      var sx = x + dx, sy = y + dy
      if (sx < 0 || sx >= columns || sy < 0 || sy >= rows) continue
      var value = source[sy * columns + sx]
      far = Math.max(far, value)
      if (Math.abs(dx) + Math.abs(dy) <= inner) near = Math.max(near, value)
    }
    result[y * columns + x] = near + (far - near) * blend
  }
  return result
}
