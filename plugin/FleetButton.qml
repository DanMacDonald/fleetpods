pragma ComponentBehavior: Bound
import QtQuick
import QtQuick.Controls
Button {
  id: btn
  property string variant: "default" // "default" | "primary" | "danger" | "outline" | "close" | "remove"
  property int minWidth: 78
  property color foreground: "#e6e6e6"; property color backgroundColor: "#1a1a1e"
  property color accent: foreground; property color urgent: "#f7768e"; property string fontFamily: "sans-serif"
  readonly property bool isIcon: variant === "close" || variant === "remove"
  implicitHeight: variant === "close" ? 28 : variant === "remove" ? 26 : 32
  implicitWidth: isIcon ? implicitHeight : Math.max(minWidth, lbl.implicitWidth + (variant === "outline" ? 24 : 22))
  hoverEnabled: true; HoverHandler { cursorShape: Qt.PointingHandCursor }
  Keys.onReturnPressed: click(); Keys.onEnterPressed: click()
  contentItem: Text {
    id: lbl; text: btn.text; textFormat: Text.PlainText
    color: btn.variant === "danger" || (btn.variant === "remove" && btn.hovered) ? btn.urgent : btn.foreground
    opacity: btn.variant === "close" ? 0.7 : (btn.variant === "remove" && !btn.hovered ? 0.7 : 1)
    font { family: btn.fontFamily; pixelSize: btn.variant === "close" ? 18 : btn.variant === "remove" ? 16 : 12; bold: btn.variant === "primary" }
    horizontalAlignment: Text.AlignHCenter; verticalAlignment: Text.AlignVCenter
  }
  background: Rectangle {
    radius: btn.variant === "close" || btn.variant === "outline" ? 0 : 4
    border.width: btn.isIcon ? 0 : 1
    border.color: btn.variant === "danger" ? btn.urgent : btn.variant === "primary" ? btn.accent : btn.variant === "outline" ? btn.foreground : Qt.alpha(btn.foreground, 0.28)
    opacity: btn.variant === "outline" && !btn.enabled ? 0.4 : 1
    color: btn.variant === "danger" ? Qt.alpha(btn.urgent, btn.down ? 0.28 : btn.hovered ? 0.18 : 0.1)
      : btn.variant === "primary" ? Qt.alpha(btn.accent, btn.down ? 0.34 : btn.hovered ? 0.24 : 0.16)
      : btn.variant === "remove" ? (btn.hovered ? Qt.alpha(btn.urgent, 0.16) : "transparent")
      : btn.variant === "outline" ? (btn.down ? Qt.lighter(btn.backgroundColor, 1.6) : btn.visualFocus ? Qt.alpha(btn.foreground, 0.1) : btn.backgroundColor)
      : (btn.hovered || btn.visualFocus ? Qt.alpha(btn.foreground, 0.08) : "transparent")
  }
}
