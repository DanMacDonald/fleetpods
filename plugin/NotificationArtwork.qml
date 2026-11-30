import QtQuick
import "DotMesh.js" as Mesh
import "rendering/Max.js" as Max
import "artwork/AirPodsMaxMesh.js" as Headset

DotPods {
  id: root
  property string variant: "max"
  property real progress: 0
  animating: false; animatePodLifts: false; smoothSampling: true; dotPitch: 1.5
  readonly property real turnProgress: progress <= 0 ? 0 : progress >= 1 ? 1
    : progress < 0.5 ? 4 * progress * progress * progress : 1 - Math.pow(2 * (1 - progress), 3) / 2
  yaw: variant === "max" ? Math.PI * (1 + turnProgress) : 0
  pitch: variant === "max" ? 0 : -0.24
  shadowColor: Qt.tint(backgroundColor, Qt.rgba(foregroundColor.r, foregroundColor.g, foregroundColor.b, 0.08))
  function budParts() {
    var scene = Mesh.parts(geometry, "", 1, 0, 1, 1, 1), sep = 0.5 + 0.15 * turnProgress, dist = 0.3 * turnProgress
    for (var i = 0; i < scene.length; i++) {
      var side = scene[i].at[0] < 0 ? -1 : 1
      scene[i].angle[1] = -side * (1.05 + (Math.PI - 1.05) * turnProgress)
      scene[i].at = [side * sep, -Math.sin(pitch) * dist, -Math.cos(pitch) * dist]
    }
    return scene
  }
  function renderFrame(columns, rows) {
    if (variant === "max") return Max.frame(Headset.geometry, 0, yaw, pitch, columns, rows, lightBackground, 0)
    return Mesh.renderScene(budParts(), {
      state: "", lid: 1, yaw: yaw, pitch: pitch, columns: columns, rows: rows,
      scale: Math.min(columns, rows) / 2.95 * 1.3
    }, lightBackground, true)
  }
  onTurnProgressChanged: requestPaint()
  onVariantChanged: requestPaint()
}
