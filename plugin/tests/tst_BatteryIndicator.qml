import QtQuick
import QtTest
import ".." as Pods

TestCase {
  name: "BatteryIndicator"; when: windowShown
  Component { id: indicator; Pods.BatteryIndicator { width: 64; height: implicitHeight } }
  Component { id: seats; Pods.SeatsView { width: 440; height: implicitHeight } }

  function test_themeAndLowBatteryBoundaries() {
    var item = createTemporaryObject(indicator, this, { level: 80 })
    for (var t of [{fg: "#000000", tinted: true}, {fg: "#242424", tinted: true}, {fg: "#a9b1d6", tinted: false}, {fg: "#ffffff", tinted: false}]) {
      item.foreground = t.fg
      compare(item.tintedTrack, t.tinted)
      verify(item.fillColor.g > item.fillColor.r + 0.1 && item.fillColor.g > item.fillColor.b + 0.1)
    }
    for (var c of [{l: -1, f: 0, low: false}, {l: 0, f: 0, low: true}, {l: 9, f: 0.09, low: true}, {l: 10, f: 0.1, low: false}, {l: 100, f: 1, low: false}]) {
      item.level = c.l
      compare([item.fraction, item.known, item.fillColor], [c.f, c.l >= 0, c.low ? item.lowColor : item.healthyColor])
    }
  }

  function test_caseLayoutStabilityAndCaptions() {
    failOnWarning(/.*Cannot open.*/)
    var item = createTemporaryObject(seats, this, { podsVariant: "pro", caseState: "open-left", leftBatteryLevel: 82, rightBatteryLevel: 8, caseBatteryLevel: 63 })
    wait(50)
    var row = findChild(item, "podBatteryIndicators"), ci = findChild(item, "caseBatteryIndicator")
    var initial = [item.implicitHeight, row.y, ci.y]
    item.caseState = ""; wait(200); compare([item.implicitHeight, row.y, ci.y], initial)
    item.caseState = "open-left"; wait(200); compare([item.implicitHeight, row.y, ci.y], initial)
    item.caseBatteryLevel = -1; compare(findChild(item, "caseBatteryLevel").caption, "Dock a bud")
    item.rightBatteryLevel = -1; compare(findChild(item, "caseBatteryLevel").caption, "CASE --")
    item.leftBatteryLevel = -1; compare(item.showBattery, false)
  }
}
