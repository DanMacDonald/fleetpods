pragma Singleton
import QtQuick
// Control process completions without spawning external commands.
QtObject {
  property var calls: []
  function finish(index, output, code) {
    var process = calls[index].process
    process.stdout.text = output !== undefined && output !== null ? String(output) : ""
    process.running = false
    process.exited(code || 0)
  }
}
