import { loadQmlJs } from './load_qml_js.js'
const root = new URL('../../', import.meta.url), Mesh = loadQmlJs(new URL('plugin/DotMesh.js', root))
const geometry = new Function(Deno.readTextFileSync(new URL('plugin/artwork/AirPodsMesh.js', root)).replace(/^\.pragma library\s*/, '') + '; return geometry')()
const bg = '#1c1d26', fg = '#fbfaf4', sh = '#465675', muted = '#9aa3c7'
const rgb = h => ({ r: parseInt(h.slice(1, 3), 16) / 255, g: parseInt(h.slice(3, 5), 16) / 255, b: parseInt(h.slice(5, 7), 16) / 255 })
const css = c => '#' + c.map(v => Math.round(Math.max(0, Math.min(1, v)) * 255).toString(16).padStart(2, '0')).join('')

function pods(size, cells, x0, y0) {
  const pitch = size / cells, frame = Mesh.renderFrame(geometry, '', 1, 0, -0.32, 0.24, cells, cells, false, 0, 1, 0, 1, true, null)
  const style = Mesh.dotStyle(false, pitch, rgb(bg), rgb(fg), rgb(sh)), dot = Math.min(pitch * 0.85, style.size * 1.4), shapes = new Map(), d = dot.toFixed(2)
  for (let i = 0; i < frame.values.length; i++) {
    const band = style.level(frame.values[i]); if (!band) continue
    const x = x0 + (i % cells + 0.5) * pitch - dot / 2, y = y0 + (Math.floor(i / cells) + 0.5) * pitch - dot / 2
    const key = css(style.colors[band]) + ' ' + (frame.coverage ? frame.coverage[i] : 1)
    if (!shapes.has(key)) shapes.set(key, [])
    shapes.get(key).push(`M${x.toFixed(1)} ${y.toFixed(1)}h${d}v${d}h-${d}z`)
  }
  return [...shapes].map(([k, p]) => { const [f, a] = k.split(' '); return `<path fill="${f}"${a < 1 ? ` fill-opacity="${a}"` : ''} d="${p.join('')}"/>` }).join('\n')
}
Deno.writeTextFileSync(new URL('docs/images/fleetpods-logo.svg', root),
  `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 512 512" width="512" height="512">\n<title>FleetPods</title>\n<rect width="512" height="512" rx="112" fill="${bg}"/>\n${pods(580, 120, -19.5, -41)}\n</svg>\n`)
const svg = await Deno.makeTempFile({ suffix: '.svg' })
Deno.writeTextFileSync(svg, `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1280 640" width="1280" height="640">\n<title>FleetPods</title>\n<rect width="1280" height="640" fill="${bg}"/>\n${pods(640, 132, 27, -9.5)}\n<text x="660" y="315" fill="${fg}" font-family="JetBrains Mono, monospace" font-size="92" font-weight="700">FleetPods</text>\n<text x="664" y="385" fill="${muted}" font-family="JetBrains Mono, monospace" font-size="30">Your AirPods, on every</text>\n<text x="664" y="427" fill="${muted}" font-family="JetBrains Mono, monospace" font-size="30">computer you own.</text>\n</svg>\n`)
const res = await new Deno.Command('rsvg-convert', { args: [svg, '-o', new URL('docs/images/fleetpods-social.png', root).pathname] }).output()
Deno.removeSync(svg)
if (!res.success) throw new Error(new TextDecoder().decode(res.stderr))
