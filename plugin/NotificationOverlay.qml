import QtQuick
import "Motion.js" as Motion
import "DotMesh.js" as Mesh
import "rendering/Max.js" as Max
import "artwork/AirPodsMaxMesh.js" as Headset
import qs.Commons as Commons

Item {
  id: root
  required property var source
  property var presentation: source.presentation
  property real iconSize: Commons.Style.space(40); property real contentOpacity: 1; property bool fillBackground: true
  readonly property bool volume: presentation.phase === "volume"
  readonly property bool invite: presentation.phase === "invite"
  readonly property bool chargeRing: volume && presentation.battery >= 0
  function motionState() {
    return { visible: visible, phase: presentation.phase, rotation: ring.rotation, running: spin.running, duration: spin.duration,
      width: width, height: height, battery: presentation.battery, artworkYaw: artwork.yaw, artworkProgress: presentation.artworkProgress }
  }
  function retire() { presentation = presentation; source = null }

  Rectangle { visible: root.fillBackground; anchors.fill: parent; color: Qt.rgba(Commons.Color.notifications.background.r, Commons.Color.notifications.background.g, Commons.Color.notifications.background.b, 1) }
  Item {
    anchors.fill: parent; opacity: root.contentOpacity
    Item {
      id: device; width: root.iconSize; height: width; y: (root.height - height) / 2
      DotPods {
        id: artwork; objectName: "notificationDotArtwork"; visible: !root.invite; anchors.centerIn: parent
        anchors.verticalCenterOffset: root.presentation.variant === "max" ? -Commons.Style.space(2) : 0
        width: parent.width * (root.presentation.variant === "max" ? 0.60 : 0.759); height: width
        property string variant: root.presentation.variant; property real progress: root.presentation.artworkProgress
        animatePodLifts: false; smoothSampling: true; dotPitch: 1.5
        foregroundColor: Commons.Color.notifications.text; backgroundColor: Commons.Color.notifications.background
        readonly property real tp: progress <= 0 ? 0 : progress >= 1 ? 1 : progress < 0.5 ? 4 * progress * progress * progress : 1 - Math.pow(2 * (1 - progress), 3) / 2
        yaw: variant === "max" ? Math.PI * (1 + tp) : 0; pitch: variant === "max" ? 0 : -0.24
        function renderFrame(cols, rows) {
          if (variant === "max") return Max.frame(Headset.geometry, 0, yaw, pitch, cols, rows, lightBackground, 0)
          var scene = Mesh.parts(geometry, "", 1, 0, 1, 1, 1), sep = 0.5 + 0.15 * tp, dist = 0.3 * tp
          for (var i = 0; i < scene.length; i++) {
            var side = scene[i].at[0] < 0 ? -1 : 1
            scene[i].angle[1] = -side * (1.05 + (Math.PI - 1.05) * tp)
            scene[i].at = [side * sep, -Math.sin(pitch) * dist, -Math.cos(pitch) * dist]
          }
          return Mesh.renderScene(scene, { state: "", lid: 1, yaw: yaw, pitch: pitch, columns: cols, rows: rows, scale: Math.min(cols, rows) / 2.95 * 1.3 }, lightBackground, true)
        }
        onTpChanged: requestPaint(); onVariantChanged: requestPaint()
      }
      ConnectionRing {
        id: ring; anchors.fill: parent; objectName: "notificationRing"; visible: !root.invite
        ringColor: root.chargeRing ? charge.fillColor : Commons.Color.notifications.text
        spinning: root.presentation.phase !== "playing" && !root.volume && !root.invite; sweep: 1.6
        doneSweep: Math.PI * 2 * (root.chargeRing ? Math.min(100, root.presentation.battery) / 100 : 1); doneOpacity: spinning ? 0 : 1
        RotationAnimation on rotation {
          id: spin; from: 0; to: 360; duration: Math.max(1, Motion.duration(Commons.Style, 1800))
          loops: Animation.Infinite; running: ring.spinning && root.visible && Motion.duration(Commons.Style, 1800) > 0
        }
      }
      FleetIcon {
        objectName: "notificationFleetIcon"; visible: root.invite; anchors.centerIn: parent
        width: parent.width * 0.78; height: width; ink: Commons.Color.notifications.text; paired: true
      }
    }
    Column {
      x: device.width + Commons.Style.space(12); y: device.y + (device.height - height) / 2
      width: Math.max(0, root.width - x - (loudness.visible ? loudness.width + Commons.Style.space(12) : charge.visible ? charge.width + Commons.Style.space(12) : 0))
      spacing: Commons.Style.space(3)
      Text { width: parent.width; text: root.presentation.name; textFormat: Text.PlainText; elide: Text.ElideRight; color: Commons.Color.notifications.text; font { family: Commons.Style.font.family; pixelSize: Commons.Style.font.title; bold: true } }
      Text { width: parent.width; text: root.presentation.text.detail; visible: text !== ""; textFormat: Text.PlainText; wrapMode: root.invite ? Text.Wrap : Text.NoWrap; maximumLineCount: root.invite ? 2 : 1; elide: Text.ElideRight; color: Commons.Color.notifications.text; opacity: 0.8; font { family: Commons.Style.font.family; pixelSize: Commons.Style.font.body } }
    }
    BatteryIndicator {
      id: charge; objectName: "notificationBattery"; anchors.right: parent.right; y: device.y; width: ringSize; height: ringSize
      ringSize: root.iconSize; captionInside: true; level: root.presentation.battery; visible: level >= 0 && !root.volume && !root.invite
      foreground: Commons.Color.notifications.text; lowColor: Commons.Color.urgent; fontFamily: Commons.Style.font.family
    }
    Column {
      id: loudness; objectName: "notificationVolume"
      readonly property real fraction: Math.max(0, Math.min(1, (root.presentation.volume || 0) / 100))
      visible: root.volume; anchors.right: parent.right; y: device.y + (device.height - height) / 2
      width: Math.min(Commons.Style.space(112), root.width * 0.36); spacing: Commons.Style.space(6)
      Item {
        width: parent.width; height: caption.height
        Text { id: caption; textFormat: Text.PlainText; text: "Volume"; color: Commons.Color.notifications.text; opacity: 0.8; font { family: Commons.Style.font.family; pixelSize: Commons.Style.font.body } }
        Text { anchors.right: parent.right; textFormat: Text.PlainText; text: Math.round(loudness.fraction * 100) + "%"; color: Commons.Color.notifications.text; font { family: Commons.Style.font.family; pixelSize: Commons.Style.font.body; bold: true } }
      }
      Rectangle {
        width: parent.width; height: Commons.Style.space(6); radius: height / 2
        color: Qt.rgba(Commons.Color.notifications.text.r, Commons.Color.notifications.text.g, Commons.Color.notifications.text.b, 0.2)
        Rectangle {
          objectName: "notificationVolumeFill"; height: parent.height; radius: parent.radius
          width: Math.max(loudness.fraction > 0 ? height : 0, parent.width * loudness.fraction); color: Commons.Color.notifications.text
          Behavior on width { NumberAnimation { duration: Motion.duration(Commons.Style, 90) } }
        }
      }
    }
  }
}
