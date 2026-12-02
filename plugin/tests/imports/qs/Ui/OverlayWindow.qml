import QtQuick
Item {
  property bool shown: false
  property int shownKeyboardFocus: 0
  property var mask: null
  visible: shown
  width: 800; height: 600
}
