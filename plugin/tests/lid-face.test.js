import { loadQmlJs } from '../../tools/artwork/load_qml_js.js'
const load = (p) => loadQmlJs(new URL(p, import.meta.url))
const Mesh = load('../DotMesh.js'), Raster = load('../rendering/Raster.js'), Dark = load('../rendering/Dark.js'), Light = load('../rendering/Light.js'), CoveredDeck = load('../rendering/CoveredDeck.js')
const geometry = new Function(Deno.readTextFileSync(new URL('../artwork/AirPodsMesh.js', import.meta.url)).replace(/^\.pragma library\s*/, '') + '; return geometry')()
const check = (c, m) => { if (!c) throw new Error(m) }

let shadowedDeck = 0
for (const size of [64, 71, 80, 96, 128]) for (const yaw of [-0.1, 0, 0.1]) {
  const view = { state: 'closed', lid: 0, columns: size, rows: size, scale: size / 3.6 * 0.98, yaw, pitch: 0.24 }
  const scene = Mesh.parts(geometry, 'closed', 0, 0), raw = Raster.rasterize(scene, view, { vertexTone: Dark.vertexTone, surfaceData: true })
  const closed = Dark.render(scene, view).values, closedInk = Light.render(scene, view).values, up = Raster.rotate(0, 1, 0, view.pitch, yaw, 0)
  for (let i = 0; i < closed.length; i++) {
    if (raw.surfaces[i] !== 1 || raw.light[i] < 0.6 || up.reduce((s, v, a) => s + v * raw.normals[i * 3 + a], 0) < 0.99) continue
    check(closed[i] < raw.light[i] - 0.05, `closed deck must lose its overhead highlight at ${size} cells, sample ${i}`)
    check(Math.abs(closed[i] - closed[i + size]) < 0.04, `covered deck must join the shell without a dark pinhole at ${size} cells, sample ${i}`)
    check(Math.abs(closedInk[i] - closedInk[i + size]) < 0.04, `covered deck must join the light shell without dark flecks at ${size} cells, sample ${i}`)
    shadowedDeck++
  }
}
check(shadowedDeck > 10, 'exercise visible deck slivers at multiple grid sizes and angles')

for (const ink of [false, true]) for (const lid of [0, 0.075, 0.15, 1]) {
  const deck = ink ? 0.9 : 0.8, shell = ink ? 0.25 : 0.4, values = new Float32Array([deck, deck, deck, shell, shell, shell])
  CoveredDeck.blend(values, { surfaces: [1, 2, 3, 1, 2, 3], normals: [0, 1, 0, 0, 1, 0, 0, 1, 0, 0, 0, 1, 0, 0, 1, 0, 0, 1] }, { state: 'open', lid, columns: 3, rows: 2, pitch: 0, yaw: 0 })
  check(Math.abs(values[0] - (deck + Math.max(0, 1 - lid / 0.15) * (shell - deck))) < 1e-6, 'covered deck fades continuously during closing')
  check(Math.abs(values[1] - deck) < 1e-6 && Math.abs(values[2] - deck) < 1e-6, 'lid and pod surfaces must not receive case-deck correction')
}

for (const size of [80, 96, 128]) {
  const frame = Mesh.frame(geometry, 'open', 1, 0, 0, 0.24, size, size, true)
  for (const fraction of [0.35, 0.40, 0.60, 0.65]) {
    const x = Math.floor(size * fraction); let y = 0; while (y < size && frame[y * size + x] === 0) y++
    check(frame[y * size + x] > 0.89, 'keep the thinner lid silhouette visible')
    check(frame[(y + 1) * size + x] <= 0.04, `keep a pale row between outline and socket at ${size} cells, column ${x}`)
    check(Math.max(...[2, 3, 4, 5].map(dy => frame[(y + dy) * size + x])) > 0.65, 'retain deep socket shading below the lip')
  }
}

for (const yaw of [-0.01, 0, 0.01]) {
  const f96 = Mesh.frame(geometry, 'open', 1, 0, yaw, 0.24, 96, 96, false)
  check(Math.abs(f96[21 * 96 + 21] - f96[20 * 96 + 21]) < 1e-6, 'the flat lid rim must not reveal a dark speck as it rotates')
  const f80 = Mesh.frame(geometry, 'open', 1, 0, yaw, 0.24, 80, 80, false, 0, 0.98)
  for (const y of [21, 22]) for (const [e, ins] of [[17, 18], [62, 61]]) check(Math.abs(f80[y * 80 + e] - f80[y * 80 + ins]) < 1e-6, 'smoothed side rim must share the face lighting instead of retaining a dim groove')
}

let checked = 0
for (const size of [64, 96, 132]) for (let step = 0; step <= 20; step++) {
  const yaw = -0.55 + step * 0.055, view = { columns: size, rows: size, scale: size / 3.6, yaw, pitch: 0.24 }, scene = Mesh.parts(geometry, 'open', 1, 0)
  const flat = scene.filter(p => p.surfaceId === 2 && p.shade === 1).map(p => ({ ...p, mesh: { ...p.mesh, triangles: p.mesh.triangles.filter(f => f.every(i => { const v = p.mesh.vertices[i]; return v[3] === 0 && v[4] === -1 && v[5] === 0 })) } }))
  const plane = Raster.rasterize(flat, view, { vertexTone: Dark.vertexTone }), actual = Raster.rasterize(scene, view, { vertexTone: Dark.vertexTone })
  const expected = Dark.vertexTone(Raster.rotate(...Raster.rotate(0, -1, 0, geometry.lidAngle, 0, 0), view.pitch, yaw, 0), 1)
  for (let i = 0; i < plane.depth.length; i++) {
    const x = i % size, y = Math.floor(i / size)
    if (plane.depth[i] === -100 || actual.depth[i] > plane.depth[i] + 1e-6 || x < 1 || y < 1 || x + 1 >= size || y + 1 >= size || [i - 1, i + 1, i - size, i + size].some(j => plane.depth[j] === -100)) continue
    check(actual.surfaces[i] === 2 && actual.materials[i] === 1, 'the opaque rim must hide the backing')
    check(Math.abs(actual.light[i] - expected) < 1e-6, 'a flat lid face must use consistent lighting'); checked++
  }
}
check(checked > 1000, 'the flat face must retain meaningful coverage at all preview scales')
console.log(`Flat lid lighting and backing occlusion passed across 63 animated views (${checked} samples)`)

for (const size of [40, 43, 44, 45, 46, 48, 50]) for (const state of ['open', 'open-left', 'open-right', 'open-empty', 'closed', '']) {
  const lid = state === 'closed' ? 0 : 1, view = { state, lid, columns: size, rows: size, scale: size / 3.6 * 0.98, yaw: 0, pitch: 0.24 }
  const scene = Mesh.parts(geometry, state, lid, 0), raw = Raster.rasterize(scene, view, { vertexTone: Dark.artworkTone })
  const normal = Dark.render(scene, view).values, bright = Dark.render(scene, { ...view, brightLidEdge: true }).values, edge = new Set()
  if (state.startsWith('open')) {
    for (let x = 0; x < size; x++) { let y = 0; while (y < size && !raw.surfaces[y * size + x]) y++; if (y < size && raw.surfaces[y * size + x] === 2) edge.add(y * size + x) }
    check(edge.size > size / 2, 'exercise the full visible lid width')
    for (const i of edge) check(bright[i] === 1, `unbroken bright lid at ${size}/${state}/${i}`)
  }
  for (let i = 0; i < bright.length; i++) if (!edge.has(i)) check(bright[i] === normal[i], 'only the visible top lid contour may brighten')
}
console.log('secondary lid edge: all checks passed')
