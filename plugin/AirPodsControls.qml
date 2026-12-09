import QtQuick
import QtQuick.Controls as Controls
import QtQuick.Layouts
import qs.Commons
import qs.Commons as Commons
import qs.Ui as Ui
import "Model.js" as Model

ColumnLayout {
  id: root
  property var service
  property color foreground: Commons.Color.foreground
  property color dim: Qt.darker(foreground, 1.55)
  property string fontFamily: Style.font.family
  readonly property var view: service ? service.view : ({})
  readonly property bool connected: view && view.hasAirPods === true
  signal focusedItem(var item)
  signal tabOut(bool forward)
  spacing: Style.space(8)

  function reveal(item) { focusedItem(item) }
  function contains(item) { for (var p = item; p; p = p.parent) if (p === root) return true; return false }
  // Tab walks the controls, then leaves them: past the last control moves to the next panel, back past the first returns to the panel.
  Keys.onPressed: function(e) {
    if (e.key !== Qt.Key_Tab && e.key !== Qt.Key_Backtab) return
    var forward = e.key === Qt.Key_Tab && !(e.modifiers & Qt.ShiftModifier), here = Window.window ? Window.window.activeFocusItem : null
    var next = here ? here.nextItemInFocusChain(forward) : null
    if (next && contains(next)) return
    tabOut(forward); e.accepted = true
  }
  function focusFirst() { if (modeRepeater.count && modeRepeater.itemAt(0)) modeRepeater.itemAt(0).forceActiveFocus() }

  Ui.PanelSeparator { Layout.fillWidth: true; foreground: root.foreground }
  Text { text: "AirPods controls"; textFormat: Text.PlainText; color: root.foreground; font { family: root.fontFamily; pixelSize: Style.font.subtitle; bold: true } }
  Text {
    visible: !root.connected || !root.service || typeof root.service.setNoiseMode !== "function"
    Layout.fillWidth: true; textFormat: Text.PlainText; wrapMode: Text.WordWrap
    text: !root.connected ? "Connect your AirPods to change controls." : "Controls are unavailable until the service supports them."
    color: root.dim; font { family: root.fontFamily; pixelSize: Style.font.body }
  }
  Text { visible: root.view.supportsNoiseControl === true; text: "Noise control"; textFormat: Text.PlainText; color: root.foreground; font { family: root.fontFamily; pixelSize: Style.font.body; bold: true } }
  GridLayout {
    Layout.fillWidth: true; columns: 2; columnSpacing: Style.space(6); rowSpacing: Style.space(6)
    Repeater {
      id: modeRepeater
      model: [ { label: "Noise Cancellation", mode: Model.NOISE_ANC }, { label: "Transparency", mode: Model.NOISE_TRANSPARENCY }, { label: "Adaptive", mode: Model.NOISE_ADAPTIVE }, { label: "Off", mode: Model.NOISE_OFF } ]
      delegate: Ui.Button {
        required property var modelData
        Layout.fillWidth: true; text: modelData.label; foreground: root.foreground; fontFamily: root.fontFamily
        focusable: true; bordered: true; selected: !!root.service && root.service.noiseMode === modelData.mode
        visible: root.view.supportsNoiseControl === true && (modelData.mode !== Model.NOISE_ADAPTIVE || root.view.supportsAdaptive === true) && (modelData.mode !== Model.NOISE_OFF || root.view.supportsNoiseOff === true)
        enabled: root.connected && !!root.service && !!root.service && typeof root.service.setNoiseMode === "function"
        Accessible.role: Accessible.RadioButton; Accessible.name: text; Accessible.checkable: true; Accessible.checked: selected
        onActiveFocusChanged: if (activeFocus) root.reveal(this)
        onClicked: root.service.setNoiseMode(modelData.mode)
      }
    }
  }
  ColumnLayout {
    Layout.fillWidth: true; visible: root.view.supportsAdaptive === true && !!root.service && root.service.noiseMode === Model.NOISE_ADAPTIVE
    spacing: Style.space(2)
    Text { text: "Adaptive noise level"; textFormat: Text.PlainText; color: root.foreground; font { family: root.fontFamily; pixelSize: Style.font.body; bold: true } }
    Controls.Slider {
      id: level; Layout.fillWidth: true; from: 0; to: 100; stepSize: 1
      value: typeof root.view.adaptiveNoiseLevel === "number" ? root.view.adaptiveNoiseLevel : 0
      enabled: root.connected && typeof root.view.adaptiveNoiseLevel === "number" && !!root.service && typeof root.service.setAdaptiveNoiseLevel === "function"
      Accessible.name: "Adaptive noise level"; onActiveFocusChanged: if (activeFocus) root.reveal(this)
      onMoved: if (!pressed) root.service.setAdaptiveNoiseLevel(Math.round(value))
      onPressedChanged: if (!pressed && enabled) root.service.setAdaptiveNoiseLevel(Math.round(value))
    }
    RowLayout { Layout.fillWidth: true
      Text { text: "Less noise reduction"; textFormat: Text.PlainText; color: root.dim; font { family: root.fontFamily; pixelSize: Style.font.caption } }
      Item { Layout.fillWidth: true }
      Text { text: "More"; textFormat: Text.PlainText; color: root.dim; font { family: root.fontFamily; pixelSize: Style.font.caption } }
    }
  }
  Ui.Toggle {
    Layout.fillWidth: true; visible: root.view.supportsConversationalAwareness === true
    label: "Conversational Awareness"; foreground: root.foreground; fontFamily: root.fontFamily
    checked: root.view.conversationalAwareness === true
    enabled: root.connected && typeof root.view.conversationalAwareness === "boolean" && !!root.service && typeof root.service.setConversationalAwareness === "function"
    Accessible.role: Accessible.CheckBox; Accessible.name: label; Accessible.checkable: true; Accessible.checked: checked
    onActiveFocusChanged: if (activeFocus) root.reveal(this)
    onClicked: root.service.setConversationalAwareness(!checked)
  }
  Ui.Toggle {
    Layout.fillWidth: true; visible: root.view.supportsOneBudANC === true
    label: "Noise Cancellation with one AirPod"; foreground: root.foreground; fontFamily: root.fontFamily
    checked: root.view.oneBudANC === true
    enabled: root.connected && typeof root.view.oneBudANC === "boolean" && !!root.service && typeof root.service.setOneBudANC === "function"
    Accessible.role: Accessible.CheckBox; Accessible.name: label; Accessible.checkable: true; Accessible.checked: checked
    onActiveFocusChanged: if (activeFocus) root.reveal(this)
    onClicked: root.service.setOneBudANC(!checked)
  }
  Ui.Button {
    Layout.fillWidth: true; leftAlign: true; bordered: true; focusable: true; foreground: root.foreground; fontFamily: root.fontFamily
    text: "Ear detection: " + (["Pause when one is removed", "Pause when both are removed", "Off"][root.view.earDetectionBehavior] || "Unknown")
    enabled: root.connected && typeof root.view.earDetectionBehavior === "number" && !!root.service && typeof root.service.cycleEarDetection === "function"
    Accessible.role: Accessible.Button; Accessible.name: text
    onActiveFocusChanged: if (activeFocus) root.reveal(this)
    onClicked: root.service.cycleEarDetection()
  }
}
