function rotate(x, y, z, ax, ay, az) {
  var out = [0, 0, 0]
  turn(out, x, y, z, turns(ax, ay, az))
  return out
}

function turns(ax, ay, az) {
  return [Math.cos(az), Math.sin(az), Math.cos(ax), Math.sin(ax), Math.cos(ay), Math.sin(ay)]
}

function turn(out, x, y, z, r) {
  var t = x * r[0] - y * r[1]; y = x * r[1] + y * r[0]; x = t
  t = y * r[2] - z * r[3]; z = y * r[3] + z * r[2]; y = t
  t = x * r[4] + z * r[5]; z = -x * r[5] + z * r[4]; x = t
  out[0] = x; out[1] = y; out[2] = z
}

function projection(part, view, vertexTone) {
  var a = part.angle, at = part.at, mesh = part.mesh, cache = mesh.projections
  var key = [a[0], a[1], a[2], at[0], at[1], at[2], part.mirror, part.scale, part.shade,
    view.pitch, view.yaw, view.roll || 0, view.columns, view.rows, view.scale].join(",")
  if (!cache) { cache = []; Object.defineProperty(mesh, "projections", { value: cache, enumerable: false }) }
  for (var i = 0; i < cache.length; i++) if (cache[i].tone === vertexTone && cache[i].key === key) return cache[i]
  if (cache.length >= 6) cache.shift()
  var local = turns(a[0], a[1], a[2]), cam = turns(view.pitch, view.yaw, 0), roll = view.roll || 0
  var rc = Math.cos(roll), rs = Math.sin(roll), pos = [0, 0, 0], n = [0, 0, 0], points = []
  var verts = mesh.vertices, matte = !!mesh.matte, cavity = mesh.cavity
  for (var k = 0; k < verts.length; k++) {
    var v = verts[k]
    turn(pos, v[0] * part.mirror * part.scale, v[1] * part.scale, v[2] * part.scale, local)
    turn(n, v[3] * part.mirror, v[4], v[5], local)
    turn(pos, pos[0] + at[0], pos[1] + at[1], pos[2] + at[2], cam)
    turn(n, n[0], n[1], n[2], cam)
    if (roll) {
      var px = pos[0], nx = n[0]
      pos[0] = px * rc - pos[1] * rs; pos[1] = px * rs + pos[1] * rc
      n[0] = nx * rc - n[1] * rs; n[1] = nx * rs + n[1] * rc
    }
    var persp = 6 / (6 - pos[2])
    points.push([view.columns / 2 + pos[0] * view.scale * persp, view.rows / 2 - pos[1] * view.scale * persp,
      pos[2], vertexTone([n[0], n[1], n[2]], part.shade, matte), n[2], n[0], n[1], cavity ? cavity[k] : 0])
  }
  var entry = { tone: vertexTone, key: key, points: points }
  cache.push(entry)
  return entry
}

function makeBuf(len, surf) {
  return {
    depth: new Float32Array(len).fill(-100), light: new Float32Array(len),
    surfaces: new Uint8Array(len), materials: new Float32Array(len),
    facing: surf ? new Float32Array(len) : null, normals: surf ? new Float32Array(len * 3) : null,
    cavities: surf ? new Float32Array(len) : null
  }
}

function rasterize(scene, view, options) {
  var cols = view.columns, rows = view.rows, len = cols * rows, surf = !!options.surfaceData
  var s = makeBuf(len, surf), fringe = makeBuf(len, surf)
  var layers = [], openingTris = [], groups = options.groups || []
  for (var p = 0; p < scene.length; p++) {
    var part = scene[p], layer = null, group = groups[part.surfaceId]
    if (group !== undefined) {
      layer = layers[group] || (layers[group] = { depth: new Float32Array(len).fill(-100), normals: new Float32Array(len * 3), materials: new Float32Array(len) })
    }
    var cached = projection(part, view, options.vertexTone).points
    var ox = view.sampleX || 0, oy = view.sampleY || 0
    var proj = !ox && !oy ? cached : cached.map(function(b) { return [b[0] + ox, b[1] + oy, b[2], b[3], b[4], b[5], b[6], b[7]] })
    for (var f = 0; f < part.mesh.triangles.length; f++) {
      var face = part.mesh.triangles[f], v0 = proj[face[0]], v1 = proj[face[1]], v2 = proj[face[2]]
      if (v0[4] < 0 && v1[4] < 0 && v2[4] < 0) continue
      var area = (v1[1] - v2[1]) * (v0[0] - v2[0]) + (v2[0] - v1[0]) * (v0[1] - v2[1])
      if (Math.abs(area) < 0.00001) continue
      if (options.openingSurfaces && options.openingSurfaces[part.surfaceId] && part.shade <= 0.2)
        openingTris.push({ vertices: [v0, v1, v2], surface: part.surfaceId })
      var a0 = Math.abs(area) / Math.hypot(v1[0] - v2[0], v1[1] - v2[1])
      var a1 = Math.abs(area) / Math.hypot(v2[0] - v0[0], v2[1] - v0[1])
      var a2 = Math.abs(area) / Math.hypot(v0[0] - v1[0], v0[1] - v1[1])
      var x0 = Math.max(0, Math.floor(Math.min(v0[0], v1[0], v2[0]))), x1 = Math.min(cols - 1, Math.ceil(Math.max(v0[0], v1[0], v2[0])))
      var y0 = Math.max(0, Math.floor(Math.min(v0[1], v1[1], v2[1]))), y1 = Math.min(rows - 1, Math.ceil(Math.max(v0[1], v1[1], v2[1])))
      var x2 = v2[0], y2 = v2[1], du1 = v1[1] - v2[1], dv1 = v2[0] - v1[0], du2 = v2[1] - v0[1], dv2 = v0[0] - v2[0]
      for (var y = y0; y <= y1; y++) for (var x = x0; x <= x1; x++) {
        var cx = x + 0.5 - x2, cy = y + 0.5 - y2, u = (du1 * cx + dv1 * cy) / area, w = (du2 * cx + dv2 * cy) / area, t = 1 - u - w
        var outside = u < 0 || w < 0 || t < 0
        if (outside) {
          if (-u * a0 > 0.25 || -w * a1 > 0.25 || -t * a2 > 0.25) continue
          u = Math.max(0, u); w = Math.max(0, w); t = Math.max(0, t)
          var sum = u + w + t; u /= sum; w /= sum; t /= sum
          if (Math.hypot(x + 0.5 - (u * v0[0] + w * v1[0] + t * v2[0]), y + 0.5 - (u * v0[1] + w * v1[1] + t * v2[1])) > 0.25) continue
        }
        var z = u * v0[2] + w * v1[2] + t * v2[2], idx = y * cols + x
        if (!outside && layer && z > layer.depth[idx]) {
          var lx = u * v0[5] + w * v1[5] + t * v2[5], ly = u * v0[6] + w * v1[6] + t * v2[6], lz = u * v0[4] + w * v1[4] + t * v2[4]
          var ll = Math.sqrt(lx * lx + ly * ly + lz * lz) || 1
          layer.depth[idx] = z; layer.materials[idx] = part.shade
          layer.normals[idx * 3] = lx / ll; layer.normals[idx * 3 + 1] = ly / ll; layer.normals[idx * 3 + 2] = lz / ll
        }
        var dst = outside ? fringe : s
        if (z <= dst.depth[idx]) continue
        dst.depth[idx] = z; dst.light[idx] = u * v0[3] + w * v1[3] + t * v2[3]
        dst.surfaces[idx] = part.surfaceId; dst.materials[idx] = part.shade
        if (surf) {
          var nz = u * v0[4] + w * v1[4] + t * v2[4], nx = u * v0[5] + w * v1[5] + t * v2[5], ny = u * v0[6] + w * v1[6] + t * v2[6]
          var nl = Math.sqrt(nx * nx + ny * ny + nz * nz) || 1
          dst.facing[idx] = nz; dst.cavities[idx] = u * v0[7] + w * v1[7] + t * v2[7]
          dst.normals[idx * 3] = nx / nl; dst.normals[idx * 3 + 1] = ny / nl; dst.normals[idx * 3 + 2] = nz / nl
        }
      }
    }
  }
  s.layers = layers
  smoothSilhouette(s, fringe, groups, cols, rows)
  if (options.openingSurfaces) s.openingCoverage = openingFootprints(openingTris, s, cols, rows, 0.65)
  return s
}

function openingFootprints(tris, s, cols, rows, radius) {
  var cov = new Float32Array(cols * rows)
  for (var f = 0; f < tris.length; f++) {
    var tri = tris[f], v = tri.vertices
    var x0 = Math.max(0, Math.floor(Math.min(v[0][0], v[1][0], v[2][0]) - radius)), x1 = Math.min(cols - 1, Math.ceil(Math.max(v[0][0], v[1][0], v[2][0]) + radius))
    var y0 = Math.max(0, Math.floor(Math.min(v[0][1], v[1][1], v[2][1]) - radius)), y1 = Math.min(rows - 1, Math.ceil(Math.max(v[0][1], v[1][1], v[2][1]) + radius))
    for (var y = y0; y <= y1; y++) for (var x = x0; x <= x1; x++) {
      var i = y * cols + x
      if (s.surfaces[i] !== tri.surface || s.materials[i] < 0.95) continue
      var dist = radius, z = -100
      for (var e = 0; e < 3; e++) {
        var a = v[e], b = v[(e + 1) % 3], dx = b[0] - a[0], dy = b[1] - a[1], len = dx * dx + dy * dy
        var t = len ? Math.max(0, Math.min(1, ((x + 0.5 - a[0]) * dx + (y + 0.5 - a[1]) * dy) / len)) : 0
        var d = Math.hypot(x + 0.5 - a[0] - t * dx, y + 0.5 - a[1] - t * dy)
        if (d < dist) { dist = d; z = a[2] + t * (b[2] - a[2]) }
      }
      if (z < s.depth[i] - 0.03) continue
      var w = 1 - dist / radius
      cov[i] = Math.max(cov[i], w * w * (3 - 2 * w) * 0.85)
    }
  }
  return cov
}

function smoothSilhouette(s, fringe, groups, cols, rows) {
  var depth = s.depth, ext = new Uint8Array(depth.length), q = new Int32Array(depth.length), head = 0, tail = 0
  function visit(i) { if (depth[i] === -100 && !ext[i]) { ext[i] = 1; q[tail++] = i } }
  for (var x = 0; x < cols; x++) { visit(x); visit((rows - 1) * cols + x) }
  for (var y = 0; y < rows; y++) { visit(y * cols); visit(y * cols + cols - 1) }
  while (head < tail) {
    var i = q[head++], x = i % cols, y = Math.floor(i / cols)
    if (x > 0) visit(i - 1); if (x + 1 < cols) visit(i + 1)
    if (y > 0) visit(i - cols); if (y + 1 < rows) visit(i + cols)
  }
  function same(i, j) {
    return depth[j] !== -100 && s.surfaces[j] === fringe.surfaces[i] && s.materials[j] === fringe.materials[i] && Math.abs(depth[j] - fringe.depth[i]) < 0.12
  }
  function supported(i, step, before, after, cross) {
    var a = 1, b = 1
    while (a <= 2 && a <= before && depth[i - a * step] === -100) a++
    while (b <= 2 && b <= after && depth[i + b * step] === -100) b++
    return a <= before && b <= after && a + b <= 3 && same(i, i - a * step) && same(i, i + b * step)
      && ((same(i, i + cross) && ext[i - cross]) || (same(i, i - cross) && ext[i + cross]))
  }
  var repairs = []
  for (var y = 1; y < rows - 1; y++) for (var x = 1; x < cols - 1; x++) {
    var i = y * cols + x
    if (ext[i] && fringe.depth[i] !== -100 && (supported(i, 1, x, cols - x - 1, cols) || supported(i, cols, y, rows - y - 1, 1))) repairs.push(i)
  }
  for (var r = 0; r < repairs.length; r++) {
    var i = repairs[r]
    depth[i] = fringe.depth[i]; s.light[i] = fringe.light[i]; s.surfaces[i] = fringe.surfaces[i]; s.materials[i] = fringe.materials[i]
    if (!s.normals) continue
    s.facing[i] = fringe.facing[i]; s.cavities[i] = fringe.cavities[i]
    for (var n = 0; n < 3; n++) s.normals[i * 3 + n] = fringe.normals[i * 3 + n]
    var layer = s.layers[groups[fringe.surfaces[i]]]
    if (layer && fringe.depth[i] > layer.depth[i]) {
      layer.depth[i] = fringe.depth[i]; layer.materials[i] = fringe.materials[i]
      for (var n = 0; n < 3; n++) layer.normals[i * 3 + n] = fringe.normals[i * 3 + n]
    }
  }
}
