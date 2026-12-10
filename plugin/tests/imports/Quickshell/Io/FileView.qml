import QtQuick
QtObject {
  property string path: ""
  property bool watchChanges: false
  property bool printErrors: false
  property bool blockLoading: false
  property bool atomicWrites: false
  property string _text: ""
  signal loaded()
  signal loadFailed()
  signal fileChanged()
  function text() { return _text }
  function setText(t) { _text = String(t) }
  function reload() { loaded() }
}
