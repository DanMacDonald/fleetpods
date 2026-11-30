.pragma library

var pitch = 3, scale = 1.4
function screenPitch(requested, pixelRatio) { return Math.max(2, Math.round(Math.max(1.5, requested) * pixelRatio)) / pixelRatio }
function screenSize(requested, dotPitch, pixelRatio) {
  var nominal = Math.max(0.5, Math.floor(requested * 2) / 2)
  return pixelRatio === 1 ? Math.max(1, Math.min(dotPitch - 1, nominal))
    : Math.max(1, Math.min(Math.round(dotPitch * pixelRatio) - 1, Math.round(nominal * pixelRatio))) / pixelRatio
}
function canvasScale(extent, pixelRatio) { var p = Math.max(1, extent * pixelRatio); return Math.round(p) / p }
