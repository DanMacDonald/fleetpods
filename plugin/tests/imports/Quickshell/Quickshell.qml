pragma Singleton
import QtQuick
QtObject {
  property var commands: []
  function env(name) { return "" }
  function execDetached(command) { commands = commands.concat([command]) }
}
