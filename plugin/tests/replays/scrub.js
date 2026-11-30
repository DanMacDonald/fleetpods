const text = new TextDecoder().decode(await new Response(Deno.stdin.readable).arrayBuffer())
const addresses = new Map()
const placeholder = (raw) => {
  const key = raw.toUpperCase().replace(/_/g, ":")
  if (!addresses.has(key)) addresses.set(key, "02:00:00:00:00:" + String(addresses.size + 1).padStart(2, "0"))
  let v = addresses.get(key)
  if (raw.includes("_")) v = v.replace(/:/g, "_")
  return raw === raw.toLowerCase() ? v.toLowerCase() : v
}
const scrub = (s) => s.replace(/(?<![0-9A-Fa-f])(?:[0-9A-Fa-f]{2}[:_]){5}[0-9A-Fa-f]{2}(?![0-9A-Fa-f])/g, placeholder)
  .replace(/\b[A-Z][a-z]+(?:’|')s\s+/g, "").replace(/("(?:device_name|peer_name)":")[^"]*"/g, '$1AirPods"').replace(/("id":")[0-9a-fA-F-]{6,}"/g, '$1fleet"')
const out = []
let last = null
for (const line of text.split("\n")) {
  const at = line.indexOf("fleetpods-replay "); if (at < 0) continue
  const ev = JSON.parse(line.slice(at + 17))
  if (ev.message !== undefined) ev.message = scrub(ev.message)
  if (ev.raw !== undefined) {
    const st = JSON.parse(scrub(ev.raw))
    if (last) {
      delete ev.raw
      const set = {}, drop = []
      for (const k of Object.keys(st)) if (JSON.stringify(st[k]) !== JSON.stringify(last[k])) set[k] = st[k]
      for (const k of Object.keys(last)) if (!(k in st)) drop.push(k)
      ev.set = set; if (drop.length) ev.drop = drop
    } else ev.raw = JSON.stringify(st)
    last = st
  }
  out.push(JSON.stringify(ev))
}
const leftover = out.join("\n").match(/(?:[0-9A-Fa-f]{2}[:_]){5}[0-9A-Fa-f]{2}/g)?.filter((a) => !/^02[:_]00[:_]00/i.test(a))
if (leftover?.length) throw new Error("unscrubbed address left: " + leftover.length)
console.log(out.join("\n"))
