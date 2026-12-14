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

function rotMat(ax, ay, az) {
  var cz = Math.cos(az), sz = Math.sin(az), cx = Math.cos(ax), sx = Math.sin(ax), cy = Math.cos(ay), sy = Math.sin(ay)
  return [
    cz * cy + sz * sx * sy, -sz * cy + cz * sx * sy, cx * sy,
    sz * cx,                 cz * cx,                -sx,
    -cz * sy + sz * sx * cy, sz * sy + cz * sx * cy, cx * cy
  ]
}

function mulMat(a, b) {
  return [
    a[0] * b[0] + a[1] * b[3] + a[2] * b[6], a[0] * b[1] + a[1] * b[4] + a[2] * b[7], a[0] * b[2] + a[1] * b[5] + a[2] * b[8],
    a[3] * b[0] + a[4] * b[3] + a[5] * b[6], a[3] * b[1] + a[4] * b[4] + a[5] * b[7], a[3] * b[2] + a[4] * b[5] + a[5] * b[8],
    a[6] * b[0] + a[7] * b[3] + a[8] * b[6], a[6] * b[1] + a[7] * b[4] + a[8] * b[7], a[6] * b[2] + a[7] * b[5] + a[8] * b[8]
  ]
}

function packMesh(mesh) {
  var p = mesh._packed
  if (p && p.vRef === mesh.vertices && p.tRef === mesh.triangles && p.cRef === mesh.cavity) return p
  var verts = mesh.vertices, tris = mesh.triangles, vc = verts.length, tc = tris.length
  var vBuf = new Float64Array(vc * 6), tBuf = vc <= 65535 ? new Uint16Array(tc * 3) : new Uint32Array(tc * 3)
  for (var i = 0; i < vc; i++) {
    var v = verts[i], o = i * 6
    vBuf[o] = v[0]; vBuf[o + 1] = v[1]; vBuf[o + 2] = v[2]; vBuf[o + 3] = v[3]; vBuf[o + 4] = v[4]; vBuf[o + 5] = v[5]
  }
  for (var f = 0; f < tc; f++) {
    var tri = tris[f], o = f * 3
    tBuf[o] = tri[0]; tBuf[o + 1] = tri[1]; tBuf[o + 2] = tri[2]
  }
  p = { vRef: verts, tRef: tris, cRef: mesh.cavity, vBuf: vBuf, tBuf: tBuf, vc: vc, tc: tc, cav: mesh.cavity ? Float64Array.from(mesh.cavity) : null, matte: !!mesh.matte, cache: [] }
  Object.defineProperty(mesh, "_packed", { value: p, enumerable: false, configurable: true })
  return p
}

function projectFlat(part, view, toneMode, vertexTone) {
  var pk = packMesh(part.mesh), cache = pk.cache
  var a = part.angle, at = part.at, mirror = part.mirror, sc = part.scale, shade = part.shade, roll = view.roll || 0
  var key = a[0] + "," + a[1] + "," + a[2] + "," + at[0] + "," + at[1] + "," + at[2] + "," +
    mirror + "," + sc + "," + shade + "," + view.pitch + "," + view.yaw + "," + roll + "," +
    view.columns + "," + view.rows + "," + view.scale + "," + toneMode
  var toneTag = toneMode === 3 ? vertexTone : toneMode
  for (var i = 0; i < cache.length; i++) if (cache[i].tag === toneTag && cache[i].key === key) return cache[i].data
  var out = cache.length >= 6 ? cache.shift().data : new Float64Array(pk.vc * 8)

  var local = rotMat(a[0], a[1], a[2]), cam = rotMat(view.pitch, view.yaw, 0)
  if (roll) { var rc = Math.cos(roll), rs = Math.sin(roll); cam = mulMat([rc, -rs, 0, rs, rc, 0, 0, 0, 1], cam) }
  var M = mulMat(cam, local)
  var m00 = M[0] * mirror * sc, m01 = M[1] * sc, m02 = M[2] * sc
  var m10 = M[3] * mirror * sc, m11 = M[4] * sc, m12 = M[5] * sc
  var m20 = M[6] * mirror * sc, m21 = M[7] * sc, m22 = M[8] * sc
  var n00 = M[0] * mirror, n01 = M[1], n02 = M[2], n10 = M[3] * mirror, n11 = M[4], n12 = M[5], n20 = M[6] * mirror, n21 = M[7], n22 = M[8]
  var tx = cam[0] * at[0] + cam[1] * at[1] + cam[2] * at[2]
  var ty = cam[3] * at[0] + cam[4] * at[1] + cam[5] * at[2]
  var tz = cam[6] * at[0] + cam[7] * at[1] + cam[8] * at[2]
  var halfC = view.columns * 0.5, halfR = view.rows * 0.5, vScale = view.scale
  var vBuf = pk.vBuf, vc = pk.vc, cav = pk.cav, matte = pk.matte, glossy = !matte && shade >= 0.85
  var nTmp = toneMode === 3 ? [0, 0, 0] : null

  for (var k = 0; k < vc; k++) {
    var vi = k * 6, oi = k * 8
    var vx = vBuf[vi], vy = vBuf[vi + 1], vz = vBuf[vi + 2], vnx = vBuf[vi + 3], vny = vBuf[vi + 4], vnz = vBuf[vi + 5]
    var px = m00 * vx + m01 * vy + m02 * vz + tx, py = m10 * vx + m11 * vy + m12 * vz + ty, pz = m20 * vx + m21 * vy + m22 * vz + tz
    var nx = n00 * vnx + n01 * vny + n02 * vnz, ny = n10 * vnx + n11 * vny + n12 * vnz, nz = n20 * vnx + n21 * vny + n22 * vnz
    var persp = 6 / (6 - pz), tone = 0
    if (toneMode === 1 || toneMode === 2) {
      var diff = -0.45 * nx + 0.65 * ny + 0.61 * nz; if (diff < 0) diff = 0
      if (matte) tone = shade * (0.24 + 0.40 * (diff > 1 ? 1 : diff))
      else {
        var r = 1 - (nz < 0 ? -nz : nz), h = -0.25 * nx + 0.36 * ny + 0.90 * nz, hi = 0
        if (h > 0) { var h2 = h * h, h4 = h2 * h2, h8 = h4 * h4; hi = h8 * h8 * h8 }
        var t0 = (0.08 + 0.77 * diff + 0.28 * hi + r * r * r * 0.10) * shade; if (t0 > 1) t0 = 1
        tone = toneMode === 1 && glossy ? Math.max(0, Math.min(1, 0.73 * (t0 + 0.57 * (nz > 0 ? nz : 0) * (shade - t0)))) : t0
      }
    } else if (toneMode === 3) { nTmp[0] = nx; nTmp[1] = ny; nTmp[2] = nz; tone = vertexTone(nTmp, shade, matte) }
    out[oi] = halfC + px * vScale * persp; out[oi + 1] = halfR - py * vScale * persp; out[oi + 2] = pz
    out[oi + 3] = tone; out[oi + 4] = nz; out[oi + 5] = nx; out[oi + 6] = ny; out[oi + 7] = cav ? cav[k] : 0
  }
  cache.push({ tag: toneTag, key: key, data: out })
  return out
}

function makeBuf(len, surf) {
  return {
    depth: new Float32Array(len).fill(-100), light: new Float32Array(len),
    surfaces: new Uint8Array(len), materials: new Float32Array(len),
    normals: surf ? new Float32Array(len * 3) : null, cavities: surf ? new Float32Array(len) : null
  }
}

var bufPool = [], silPool = { len: 0, ext: null, q: null }
function pooledBuf(slot, len, surf) {
  var b = bufPool[slot]
  if (!b || b.depth.length !== len || (surf && !b.normals)) { b = makeBuf(len, surf); bufPool[slot] = b }
  else {
    b.depth.fill(-100); b.light.fill(0); b.surfaces.fill(0); b.materials.fill(0)
    if (surf) { b.normals.fill(0); b.cavities.fill(0) }
  }
  return b
}

function rasterize(scene, view, options) { return rasterizeCore(scene, view, options, false)[0] }
function rasterizeSSAA(scene, view, options) { return rasterizeCore(scene, view, options, true) }

// Unified single-pass rasterizer for both 1x (ssaa=false) and 2x2 SSAA (ssaa=true).
function rasterizeCore(scene, view, options, ssaa) {
  var cols = view.columns, rows = view.rows, len = cols * rows, surf = !!options.surfaceData
  var sub = ssaa ? 2 : 1, shift = ssaa ? 1 : 0, half = ssaa ? 0.5 : 1, nBuf = ssaa ? 4 : 1
  var limX = cols * sub - 1, limY = rows * sub - 1, loOff = ssaa ? 1 : 0.75, hiOff = ssaa ? 0 : 0.25
  var ox = ssaa ? 0 : (view.sampleX || 0), oy = ssaa ? 0 : (view.sampleY || 0)
  var groups = options.groups || [], hasGroups = groups.length > 0
  var bufs = new Array(nBuf), fringes = new Array(nBuf), layerSets = hasGroups ? new Array(nBuf) : null
  for (var b = 0; b < nBuf; b++) {
    bufs[b] = ssaa ? pooledBuf(4 + b, len, surf) : makeBuf(len, surf)
    fringes[b] = pooledBuf(b, len, surf)
    if (hasGroups) layerSets[b] = []
  }
  var openingTris = options.openingSurfaces ? [] : null
  var toneMode = options.toneMode !== undefined ? options.toneMode : (options.vertexTone ? 3 : 0)
  var vertexTone = options.vertexTone

  for (var p = 0; p < scene.length; p++) {
    var part = scene[p], group = hasGroups ? groups[part.surfaceId] : undefined, pLayers = null
    if (group !== undefined) {
      pLayers = new Array(nBuf)
      for (var b = 0; b < nBuf; b++) {
        pLayers[b] = layerSets[b][group] || (layerSets[b][group] = {
          depth: new Float32Array(len).fill(-100), normals: new Float32Array(len * 3), materials: new Float32Array(len)
        })
      }
    }
    var pk = packMesh(part.mesh), proj = projectFlat(part, view, toneMode, vertexTone)
    var tris = pk.tBuf, tc = pk.tc, surfId = part.surfaceId, shade = part.shade
    var wantOpen = !!(openingTris && options.openingSurfaces[surfId] && shade <= 0.2)

    for (var f = 0; f < tc; f++) {
      var ti = f * 3, o0 = tris[ti] * 8, o1 = tris[ti + 1] * 8, o2 = tris[ti + 2] * 8
      var nz0 = proj[o0 + 4], nz1 = proj[o1 + 4], nz2 = proj[o2 + 4]
      if (nz0 < 0 && nz1 < 0 && nz2 < 0) continue

      var x0v = proj[o0] + ox, y0v = proj[o0 + 1] + oy, x1v = proj[o1] + ox, y1v = proj[o1 + 1] + oy, x2v = proj[o2] + ox, y2v = proj[o2 + 1] + oy
      var minX = x0v < x1v ? (x0v < x2v ? x0v : x2v) : (x1v < x2v ? x1v : x2v)
      var maxX = x0v > x1v ? (x0v > x2v ? x0v : x2v) : (x1v > x2v ? x1v : x2v)
      var minY = y0v < y1v ? (y0v < y2v ? y0v : y2v) : (y1v < y2v ? y1v : y2v)
      var maxY = y0v > y1v ? (y0v > y2v ? y0v : y2v) : (y1v > y2v ? y1v : y2v)
      var lx = sub * minX - loOff, hx = sub * maxX - hiOff, ly = sub * minY - loOff, hy = sub * maxY - hiOff
      var sx0 = lx > 0 ? Math.ceil(lx) : 0, sx1 = hx < limX ? (hx | 0) : limX
      var sy0 = ly > 0 ? Math.ceil(ly) : 0, sy1 = hy < limY ? (hy | 0) : limY
      var inBox = hx >= 0 && sx0 <= sx1 && hy >= 0 && sy0 <= sy1
      if (!inBox && !wantOpen) continue

      var du1 = y1v - y2v, dv1 = x2v - x1v, du2 = y2v - y0v, dv2 = x0v - x2v
      var area = du1 * (x0v - x2v) + dv1 * (y0v - y2v)
      if (area > -0.00001 && area < 0.00001) continue
      if (wantOpen) openingTris.push(x0v, y0v, proj[o0 + 2], x1v, y1v, proj[o1 + 2], x2v, y2v, proj[o2 + 2], surfId)
      if (!inBox) continue

      var invArea = 1 / area, z0v = proj[o0 + 2], z1v = proj[o1 + 2], z2v = proj[o2 + 2]
      var l0v = proj[o0 + 3], l1v = proj[o1 + 3], l2v = proj[o2 + 3]
      var eInit = false, areaSq = 0, e0Sq = 0, e1Sq = 0, e2Sq = 0

      for (var sy = sy0; sy <= sy1; sy++) {
        var py = (sy + 0.5) * half, cy = py - y2v, rowOff = (sy >> shift) * cols, subY = ssaa ? (sy & 1) << 1 : 0
        for (var sx = sx0; sx <= sx1; sx++) {
          var px = (sx + 0.5) * half, cx = px - x2v
          var u = (du1 * cx + dv1 * cy) * invArea, w = (du2 * cx + dv2 * cy) * invArea, t = 1 - u - w
          var outside = u < 0 || w < 0 || t < 0
          if (outside) {
            if (!eInit) {
              areaSq = area * area; e0Sq = dv1 * dv1 + du1 * du1; e1Sq = dv2 * dv2 + du2 * du2
              var dx2 = x0v - x1v, dy2 = y0v - y1v; e2Sq = dx2 * dx2 + dy2 * dy2; eInit = true
            }
            if ((u < 0 && u * u * areaSq > 0.0625 * e0Sq) || (w < 0 && w * w * areaSq > 0.0625 * e1Sq) || (t < 0 && t * t * areaSq > 0.0625 * e2Sq)) continue
            if (u < 0) u = 0; if (w < 0) w = 0; if (t < 0) t = 0
            var invSum = 1 / (u + w + t); u *= invSum; w *= invSum; t *= invSum
            var dx = px - (u * x0v + w * x1v + t * x2v), dy = py - (u * y0v + w * y1v + t * y2v)
            if (dx * dx + dy * dy > 0.0625) continue
          }
          var z = u * z0v + w * z1v + t * z2v, bIdx = ssaa ? (subY | (sx & 1)) : 0, idx = rowOff + (sx >> shift)
          var layer = pLayers ? pLayers[bIdx] : null, wantLayer = !outside && layer && z > layer.depth[idx]
          var dst = outside ? fringes[bIdx] : bufs[bIdx], wantDst = z > dst.depth[idx]
          if (!wantLayer && !wantDst) continue
          if (wantLayer || (wantDst && surf)) {
            var nx = u * proj[o0 + 5] + w * proj[o1 + 5] + t * proj[o2 + 5]
            var ny = u * proj[o0 + 6] + w * proj[o1 + 6] + t * proj[o2 + 6]
            var nz = u * nz0 + w * nz1 + t * nz2, nl = Math.sqrt(nx * nx + ny * ny + nz * nz) || 1
            nx /= nl; ny /= nl; nz /= nl
            if (wantLayer) { layer.depth[idx] = z; layer.materials[idx] = shade; layer.normals[idx * 3] = nx; layer.normals[idx * 3 + 1] = ny; layer.normals[idx * 3 + 2] = nz }
            if (wantDst && surf) { dst.cavities[idx] = u * proj[o0 + 7] + w * proj[o1 + 7] + t * proj[o2 + 7]; dst.normals[idx * 3] = nx; dst.normals[idx * 3 + 1] = ny; dst.normals[idx * 3 + 2] = nz }
          }
          if (!wantDst) continue
          dst.depth[idx] = z; dst.light[idx] = u * l0v + w * l1v + t * l2v; dst.surfaces[idx] = surfId; dst.materials[idx] = shade
        }
      }
    }
  }

  for (var b = 0; b < nBuf; b++) {
    var s = bufs[b]
    s.layers = layerSets ? layerSets[b] : []
    smoothSilhouette(s, fringes[b], groups, cols, rows)
    if (openingTris) {
      var oox = ssaa ? ((b & 1) ? -0.25 : 0.25) : 0, ooy = ssaa ? ((b & 2) ? -0.25 : 0.25) : 0
      s.openingCoverage = openingFootprints(openingTris, s, cols, rows, 0.65, oox, ooy)
    }
  }
  return bufs
}

function openingFootprints(tris, s, cols, rows, radius, ox, oy) {
  var cov = new Float32Array(cols * rows), radSq = radius * radius, invRad = 1 / radius
  var surfaces = s.surfaces, materials = s.materials, depth = s.depth
  for (var f = 0; f < tris.length; f += 10) {
    var ax = tris[f] + ox, ay = tris[f + 1] + oy, az = tris[f + 2]
    var bx = tris[f + 3] + ox, by = tris[f + 4] + oy, bz = tris[f + 5]
    var cx = tris[f + 6] + ox, cy = tris[f + 7] + oy, cz = tris[f + 8], surfId = tris[f + 9]
    var x0 = Math.max(0, Math.floor(Math.min(ax, bx, cx) - radius)), x1 = Math.min(cols - 1, Math.ceil(Math.max(ax, bx, cx) + radius))
    var y0 = Math.max(0, Math.floor(Math.min(ay, by, cy) - radius)), y1 = Math.min(rows - 1, Math.ceil(Math.max(ay, by, cy) + radius))
    if (x0 > x1 || y0 > y1) continue
    var xs = [ax, bx, cx], ys = [ay, by, cy], zs = [az, bz, cz]
    for (var y = y0; y <= y1; y++) {
      var py = y + 0.5, rowOff = y * cols
      for (var x = x0; x <= x1; x++) {
        var i = rowOff + x
        if (surfaces[i] !== surfId || materials[i] < 0.95) continue
        var px = x + 0.5, distSq = radSq, z = -100
        for (var e = 0; e < 3; e++) {
          var n = e === 2 ? 0 : e + 1, ex = xs[n] - xs[e], ey = ys[n] - ys[e], el = ex * ex + ey * ey
          var t = el ? Math.max(0, Math.min(1, ((px - xs[e]) * ex + (py - ys[e]) * ey) / el)) : 0
          var dx = px - xs[e] - t * ex, dy = py - ys[e] - t * ey, d2 = dx * dx + dy * dy
          if (d2 < distSq) { distSq = d2; z = zs[e] + t * (zs[n] - zs[e]) }
        }
        if (z < depth[i] - 0.03) continue
        var w = 1 - Math.sqrt(distSq) * invRad, val = w * w * (3 - 2 * w) * 0.85
        if (val > cov[i]) cov[i] = val
      }
    }
  }
  return cov
}

function smoothSilhouette(s, fringe, groups, cols, rows) {
  var depth = s.depth, len = depth.length
  if (silPool.len < len) { silPool.len = len; silPool.ext = new Uint8Array(len); silPool.q = new Int32Array(len) }
  else silPool.ext.fill(0, 0, len)
  var ext = silPool.ext, q = silPool.q, head = 0, tail = 0
  function visit(i) { if (depth[i] === -100 && !ext[i]) { ext[i] = 1; q[tail++] = i } }
  for (var x = 0; x < cols; x++) { visit(x); visit((rows - 1) * cols + x) }
  for (var y = 0; y < rows; y++) { visit(y * cols); visit(y * cols + cols - 1) }
  while (head < tail) {
    var i = q[head++], x = i % cols, y = (i / cols) | 0
    if (x > 0) visit(i - 1); if (x + 1 < cols) visit(i + 1)
    if (y > 0) visit(i - cols); if (y + 1 < rows) visit(i + cols)
  }
  var sSurf = s.surfaces, sMat = s.materials, fDepth = fringe.depth, fSurf = fringe.surfaces, fMat = fringe.materials
  function same(i, j) { return depth[j] !== -100 && sSurf[j] === fSurf[i] && sMat[j] === fMat[i] && Math.abs(depth[j] - fDepth[i]) < 0.12 }
  function supported(i, step, before, after, cross) {
    var a = 1, b = 1
    while (a <= 2 && a <= before && depth[i - a * step] === -100) a++
    while (b <= 2 && b <= after && depth[i + b * step] === -100) b++
    return a <= before && b <= after && a + b <= 3 && same(i, i - a * step) && same(i, i + b * step)
      && ((same(i, i + cross) && ext[i - cross]) || (same(i, i - cross) && ext[i + cross]))
  }
  var repairs = []
  for (var y = 1; y < rows - 1; y++) {
    var rowOff = y * cols
    for (var x = 1; x < cols - 1; x++) {
      var i = rowOff + x
      if (ext[i] && fDepth[i] !== -100 && (supported(i, 1, x, cols - x - 1, cols) || supported(i, cols, y, rows - y - 1, 1))) repairs.push(i)
    }
  }
  for (var r = 0; r < repairs.length; r++) {
    var i = repairs[r], n3 = i * 3
    depth[i] = fDepth[i]; s.light[i] = fringe.light[i]; sSurf[i] = fSurf[i]; sMat[i] = fMat[i]
    if (!s.normals) continue
    s.cavities[i] = fringe.cavities[i]
    s.normals[n3] = fringe.normals[n3]; s.normals[n3 + 1] = fringe.normals[n3 + 1]; s.normals[n3 + 2] = fringe.normals[n3 + 2]
    var layer = s.layers[groups[fSurf[i]]]
    if (layer && fDepth[i] > layer.depth[i]) {
      layer.depth[i] = fDepth[i]; layer.materials[i] = fMat[i]
      layer.normals[n3] = fringe.normals[n3]; layer.normals[n3 + 1] = fringe.normals[n3 + 1]; layer.normals[n3 + 2] = fringe.normals[n3 + 2]
    }
  }
}
