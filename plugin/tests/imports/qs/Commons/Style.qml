pragma Singleton
import QtQuick

// The console test needs spacing and type sizes without starting the Quickshell runtime.
QtObject {
  function space(value) { return value }
  function duration(value) { return value }
  property int gapsOut: 5
  property int cornerRadius: 0
  property var easeOut: [0.22, 1, 0.36, 1, 1, 1]
  property QtObject bar: QtObject {
    property int sizeHorizontal: 26
    property int sizeVertical: 28
  }
  property QtObject font: QtObject {
    property string family: "monospace"
    property int subtitle: 14
    property int caption: 12
    property int title: 14
    property int body: 12
  }
}
