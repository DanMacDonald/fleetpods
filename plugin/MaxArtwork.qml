import QtQuick
import "artwork/AirPodsMaxMesh.js" as Asset
import "rendering/Max.js" as Scene

DotPods {
  id: root
  property real rest: 0
  property bool animatePose: true
  property int poseDuration: 240
  property real roll: 0.133 * rest
  artworkTop: height * 0.10
  animating: false
  smoothSampling: true
  yaw: (Math.PI - 2.6) * rest
  pitch: 0.24
  transform: Translate { x: root.effectiveDotPitch * root.rest; y: 2 * root.effectiveDotPitch }
  shadowColor: Qt.tint(backgroundColor, Qt.rgba(foregroundColor.r, foregroundColor.g, foregroundColor.b, 0.08))
  onRestChanged: requestPaint()
  onRollChanged: requestPaint()
  Behavior on rest {
    id: poseChange
    enabled: root.visible && root.animatePose
    NumberAnimation { duration: poseChange.targetValue === 1 ? root.poseDuration / 2 : root.poseDuration; easing.type: Easing.OutCubic }
  }
  function renderFrame(columns, rows) {
    return Scene.frame(Asset.geometry, rest, yaw, pitch, columns, rows, lightBackground, roll)
  }
}
