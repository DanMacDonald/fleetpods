import QtQuick
import Quickshell
import Quickshell.Io
import Quickshell.Wayland
import qs.Commons
import qs.Commons as Commons
import qs.Ui

Item {
  id: root
  property var bar: null
  property bool notificationsEnabled: true
  property bool doNotDisturb: false
  property var presentation: ({ visible: false, episode: 0 })
  property var shownPresentation: ({ visible: false, episode: 0, phase: "", name: "", variant: "max", battery: -1, volume: -1, artworkProgress: 0, text: { detail: "" } })
  property var pendingPresentation: null
  property var activeEpisode: null
  property var dismissedEpisode: null
  property bool active: false
  property bool mapped: false
  property int publications: 0
  signal changed()
  signal activated()

  readonly property bool quieted: !notificationsEnabled || doNotDisturb || !!(bar && bar.sessionLocked)
  readonly property string barPosition: bar && bar.position ? String(bar.position) : "top"
  readonly property int barThickness: bar && bar.barHidden ? 0
    : (bar && bar.barSize > 0 ? bar.barSize : (barPosition === "left" || barPosition === "right" ? Style.bar.sizeVertical : Style.bar.sizeHorizontal))
  readonly property int topInset: (barPosition === "top" ? barThickness : 0) + Style.gapsOut
  readonly property int rightInset: (barPosition === "right" ? barThickness : 0) + Style.gapsOut

  onQuietedChanged: {
    if (quieted) {
      pendingPresentation = null
      close(true)
    }
    changed()
  }

  function parseQuiet(raw) {
    try {
      const parsed = raw ? JSON.parse(raw) : null
      if (parsed && typeof parsed.dnd === "boolean") doNotDisturb = parsed.dnd
    } catch (e) {}
  }
  function checkDnd() {
    if (!dndCheck.running) dndCheck.running = true
  }
  function reveal(next) {
    if (quieted || !next || !next.visible) {
      close(quieted)
      return
    }
    if (next.episode !== activeEpisode) {
      activeEpisode = next.episode
      dismissedEpisode = null
      publications++
    }
    shownPresentation = next
    unmapTimer.stop()
    const newlyAttached = !(active && mapped)
    active = true
    mapped = true
    if (newlyAttached) changed()
  }
  function dismissCurrent() {
    if (presentation && presentation.episode !== undefined) dismissedEpisode = presentation.episode
    pendingPresentation = null
    close(false)
    changed()
  }
  function close(immediate) {
    active = false
    if (!mapped) return
    const exitMs = immediate ? 0 : Style.duration(120)
    if (exitMs <= 0) { unmapTimer.stop(); mapped = false }
    else unmapTimer.restart()
  }
  function observation(now) {
    return {
      episode: presentation.episode,
      attached: active && mapped && !quieted,
      failed: false,
      dismissed: dismissedEpisode !== null && dismissedEpisode === presentation.episode
    }
  }
  function sync(next, now) {
    presentation = next
    if (quieted || !next || !next.visible) {
      pendingPresentation = null
      close(quieted)
      return
    }
    if (mapped) {
      pendingPresentation = null
      reveal(next)
      return
    }
    pendingPresentation = next
    checkDnd()
  }
  function diagnostics() {
    return {
      id: activeEpisode ? 1 : 0,
      overlays: mapped && !quieted ? 1 : 0,
      native: false,
      dnd: doNotDisturb,
      enabled: notificationsEnabled,
      quieted: quieted,
      publications: publications,
      motion: mapped && !quieted ? [content.motionState()] : []
    }
  }

  FileView {
    id: quietFile
    readonly property string home: Quickshell.env("HOME") || ""
    path: home ? home + "/.local/state/omarchy/notifications/quiet.json" : ""
    watchChanges: true
    printErrors: false
    onLoaded: root.parseQuiet(text())
    onFileChanged: reload()
  }

  Process {
    id: dndCheck
    command: ["omarchy-shell", "notifications", "isDnd"]
    stdout: StdioCollector { id: dndReply; waitForEnd: true }
    onExited: function(code) {
      const out = dndReply.text.trim()
      if (code === 0 && (out === "on" || out === "off")) root.doNotDisturb = out === "on"
      const pending = root.pendingPresentation
      root.pendingPresentation = null
      if (root.quieted) {
        root.close(true)
        root.changed()
      } else if (pending && pending.visible && root.presentation && root.presentation.visible && root.presentation.episode === pending.episode) {
        root.reveal(root.presentation)
      }
    }
  }

  Timer {
    id: unmapTimer
    interval: Math.max(1, Style.duration(120))
    repeat: false
    onTriggered: if (!root.active) root.mapped = false
  }

  QtObject {
    id: overlaySource
    property var presentation: root.shownPresentation
  }

  OverlayWindow {
    id: window
    shown: root.mapped && !root.quieted
    shownKeyboardFocus: WlrKeyboardFocus.None
    mask: Region { item: window.shown ? card : null }

    BorderSurface {
      id: card
      objectName: "fleetpodsToastCard"
      readonly property real contentPadX: Style.space(12)
      readonly property real contentPadY: Style.space(10)
      readonly property real iconExtent: Style.space(40)
      anchors {
        top: parent.top; right: parent.right
        topMargin: root.topInset; rightMargin: root.rightInset
      }
      width: Style.space(380)
      height: borderTop + borderBottom + contentPadY * 2 + (root.shownPresentation.phase === "invite" ? Style.space(48) : iconExtent)
      radius: Style.cornerRadius
      color: Commons.Color.notifications.background
      borderSpec: Border.surfaceSpec("notifications", "border", Commons.Color.notifications.border, Math.max(1, Style.space(2)))
      opacity: root.active && !root.quieted ? 1 : 0
      scale: root.active && !root.quieted ? 1 : 0.96
      transformOrigin: Item.TopRight
      Behavior on opacity { NumberAnimation { duration: Style.duration(root.active ? 180 : 120); easing.type: Easing.OutCubic } }
      Behavior on scale { NumberAnimation { duration: Style.duration(root.active ? 180 : 120); easing.type: Easing.Bezier; easing.bezierCurve: Style.easeOut } }

      NotificationOverlay {
        id: content
        objectName: "fleetpodsToastOverlay"
        anchors {
          fill: parent
          leftMargin: card.borderLeft + card.contentPadX
          rightMargin: card.borderRight + card.contentPadX
          topMargin: card.borderTop + card.contentPadY
          bottomMargin: card.borderBottom + card.contentPadY
        }
        source: overlaySource
        fillBackground: false
        iconSize: card.iconExtent
        contentOpacity: 1
      }

      MouseArea {
        objectName: "fleetpodsToastClickArea"
        anchors.fill: parent
        acceptedButtons: Qt.LeftButton | Qt.RightButton
        hoverEnabled: true
        cursorShape: Qt.PointingHandCursor
        onClicked: function(mouse) {
          const invite = mouse.button === Qt.LeftButton && root.shownPresentation.phase === "invite"
          root.dismissCurrent()
          if (invite) root.activated()
        }
      }
    }
  }

  Component.onCompleted: checkDnd()
  Component.onDestruction: close(true)
}
