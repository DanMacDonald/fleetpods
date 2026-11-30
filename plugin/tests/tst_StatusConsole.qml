import QtQuick
import QtTest
import ".." as Pods

TestCase {
  name: "StatusConsole"
  when: windowShown
  visible: true
  width: 440
  height: 400

  Component {
    id: consoleComp
    Pods.StatusConsole {
      width: 400; foreground: "#c0caf5"; urgent: "#f7768e"; fontFamily: "monospace"
      deviceNames: ["iPhone", "omarchy-xps"]; nameColor: "#7aa2f7"
      messages: ListModel { id: rows }
      property alias rows: rows
    }
  }

  function test_toggleExpandsAndGuidanceCollapsesConsole() {
    var item = createTemporaryObject(consoleComp, this)
    item.rows.append({ rowId: 1, time: "12:00:00", kind: "status", eventKind: "connected", accessory: "AirPods Pro 3", message: "Connected to AirPods Pro 3.", live: false, detail: "", retryPeer: "", retryAt: 0, device: "" })
    compare(item.expanded, false)
    verify(findChild(item, "latestStatus").text.indexOf("<b>AirPods Pro 3</b>") >= 0)
    findChild(item, "statusToggle").clicked()
    compare(item.expanded, true)
    compare(findChild(item, "statusEventCount").text, "1 event")
    item.guidanceText = "Open the lid."
    compare(item.expanded, false)
    verify(findChild(item, "statusGuidance").visible)
  }

  function test_liveRetryAndStateMapping() {
    var item = createTemporaryObject(consoleComp, this)
    compare(item.messageState(null), "idle")
    compare(item.messageState({ kind: "error", eventKind: "", message: "err", live: false }), "error")
    compare(item.messageState({ kind: "audio", eventKind: "audioTaken", message: "", live: false }), "audio")
    compare(item.messageState({ kind: "status", eventKind: "pairedAlongside", message: "", live: false }), "fleetPair")
    var liveRow = { kind: "connection", eventKind: "connecting", accessory: "AirPods Max", message: "", live: true, detail: "(Retrying 1 of 3)", retryPeer: "", retryAt: 0, device: "omarchy-xps" }
    verify(item.styledText(liveRow).indexOf("omarchy-xps") >= 0)
    verify(item.styledText(liveRow).indexOf("<b>AirPods Max</b>") >= 0)
  }
}
