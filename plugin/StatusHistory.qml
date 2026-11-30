import QtQuick

Item {
  id: root
  property var rows: []
  readonly property alias entries: messages
  ListModel { id: messages }
  function fields(row) {
    return {
      accessory: row.accessory || "", kind: row.kind, retryAt: row.retryAt || 0, retryPeer: row.retryPeer || "",
      eventKind: row.event && row.event.kind || "", message: row.message, live: row.live,
      device: row.event && row.event.device || "", detail: row.detail
    }
  }
  function sync() {
    var list = rows || [], first = list.length ? list[0].id : Infinity
    while (messages.count > 0 && messages.get(0).rowId < first) messages.remove(0)
    for (var i = 0; i < list.length; ++i) {
      var row = list[i], f = fields(row)
      if (i < messages.count) {
        var shown = messages.get(i)
        for (var k in f) if (shown[k] !== f[k]) messages.setProperty(i, k, f[k])
      } else {
        messages.append(Object.assign({ rowId: row.id, time: Qt.formatTime(new Date(row.at), "HH:mm:ss") }, f))
      }
    }
  }
  onRowsChanged: sync()
  Component.onCompleted: sync()
}
