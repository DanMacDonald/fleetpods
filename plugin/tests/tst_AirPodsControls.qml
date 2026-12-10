import QtQuick
import QtTest
import ".." as Pods

// Run with the shared plugin/tests/imports stubs, like the other QML tests.
TestCase {
  id: test; name: "AirPodsControls"; when: windowShown; visible: true; width: 360; height: 520

  readonly property int off: 0
  readonly property int anc: 1
  readonly property int transparency: 2
  readonly property int adaptive: 3
  readonly property var fullView: ({
    hasAirPods: true, supportsNoiseControl: true, supportsAdaptive: true, supportsNoiseOff: true,
    supportsConversationalAwareness: true, conversationalAwareness: false,
    supportsOneBudANC: true, oneBudANC: true, adaptiveNoiseLevel: 40, earDetectionBehavior: 1
  })

  // Records every call so tests assert exactly what the control dispatched.
  Component {
    id: serviceComp
    QtObject {
      property var view: ({})
      property int noiseMode: 1
      property var calls: []
      function setNoiseMode(m) { calls = calls.concat([["setNoiseMode", m]]) }
      function setAdaptiveNoiseLevel(v) { calls = calls.concat([["setAdaptiveNoiseLevel", v]]) }
      function setConversationalAwareness(v) { calls = calls.concat([["setConversationalAwareness", v]]) }
      function setOneBudANC(v) { calls = calls.concat([["setOneBudANC", v]]) }
      function cycleEarDetection() { calls = calls.concat([["cycleEarDetection"]]) }
    }
  }
  // A service from before the control methods existed.
  Component { id: bareServiceComp; QtObject { property var view: ({}); property int noiseMode: 1 } }
  Component { id: controlsComp; Pods.AirPodsControls { width: 340; fontFamily: "monospace" } }

  function make(view, extra) {
    var svc = createTemporaryObject(serviceComp, test, Object.assign({ view: view }, extra || {}))
    var ui = createTemporaryObject(controlsComp, test, { service: svc })
    verify(svc && ui)
    return { svc: svc, ui: ui }
  }
  function walk(item, pred) {
    if (pred(item)) return item
    for (var i = 0; i < item.children.length; ++i) {
      var hit = walk(item.children[i], pred)
      if (hit) return hit
    }
    return null
  }
  function mode(ui, label) { return walk(ui, function(i) { return i.focusable !== undefined && i.selected !== undefined && i.text === label }) }
  function toggle(ui, label) { return walk(ui, function(i) { return i.label === label && i.checked !== undefined }) }
  function slider(ui) { return walk(ui, function(i) { return i.stepSize !== undefined && i.pressed !== undefined }) }
  function ear(ui) { return walk(ui, function(i) { return typeof i.text === "string" && i.text.indexOf("Ear detection") === 0 && i.focusable !== undefined }) }
  // One Text carries whichever notice applies; it is hidden when controls are usable.
  function notice(ui) { return walk(ui, function(i) { return i.text === disconnectedText || i.text === unsupportedText }) }
  readonly property string disconnectedText: "Connect your AirPods to change controls."
  readonly property string unsupportedText: "Controls are unavailable until the service supports them."
  function noticeShows(ui, text) { var n = notice(ui); return n.visible && n.text === text }
  function allControls(ui) {
    return [mode(ui, "Noise Cancellation"), mode(ui, "Transparency"), mode(ui, "Adaptive"), mode(ui, "Off"),
      toggle(ui, "Conversational Awareness"), toggle(ui, "Noise Cancellation with one AirPod"), ear(ui)]
  }
  function viewWith(patch) { return Object.assign({}, fullView, patch) }

  function test_everyCapabilityShowsEveryControl() {
    var t = make(fullView, { noiseMode: adaptive })
    allControls(t.ui).forEach(function(c) { verify(c, "control exists"); verify(c.visible, c.text || c.label); verify(c.enabled) })
    verify(slider(t.ui).visible && slider(t.ui).enabled)
    verify(!notice(t.ui).visible)
  }

  function test_noiseModeVisibilityFollowsCapabilities_data() {
    return [
      { tag: "noise control unsupported", patch: { supportsNoiseControl: false }, anc: false, transparency: false, adaptive: false, off: false },
      { tag: "no adaptive", patch: { supportsAdaptive: false }, anc: true, transparency: true, adaptive: false, off: true },
      { tag: "no off", patch: { supportsNoiseOff: false }, anc: true, transparency: true, adaptive: true, off: false },
      { tag: "no adaptive nor off", patch: { supportsAdaptive: false, supportsNoiseOff: false }, anc: true, transparency: true, adaptive: false, off: false },
      { tag: "flags must be exactly true", patch: { supportsNoiseControl: 1 }, anc: false, transparency: false, adaptive: false, off: false }
    ]
  }
  function test_noiseModeVisibilityFollowsCapabilities(d) {
    var ui = make(viewWith(d.patch)).ui
    compare(mode(ui, "Noise Cancellation").visible, d.anc)
    compare(mode(ui, "Transparency").visible, d.transparency)
    compare(mode(ui, "Adaptive").visible, d.adaptive)
    compare(mode(ui, "Off").visible, d.off)
  }

  function test_noiseModeSelectionTracksService() {
    var t = make(fullView, { noiseMode: transparency })
    compare(allControls(t.ui).slice(0, 4).map(function(b) { return b.selected }), [false, true, false, false])
    t.svc.noiseMode = off
    compare(allControls(t.ui).slice(0, 4).map(function(b) { return b.selected }), [false, false, false, true])
    t.svc.noiseMode = -1
    compare(allControls(t.ui).slice(0, 4).map(function(b) { return b.selected }), [false, false, false, false])
  }

  function test_toggleAndEarDetectionVisibility_data() {
    return [
      { tag: "no awareness", patch: { supportsConversationalAwareness: false }, awareness: false, oneBud: true },
      { tag: "no one-bud", patch: { supportsOneBudANC: false }, awareness: true, oneBud: false },
      { tag: "neither", patch: { supportsConversationalAwareness: false, supportsOneBudANC: false }, awareness: false, oneBud: false },
      { tag: "missing flags", patch: { supportsConversationalAwareness: undefined, supportsOneBudANC: undefined }, awareness: false, oneBud: false }
    ]
  }
  function test_toggleAndEarDetectionVisibility(d) {
    var ui = make(viewWith(d.patch)).ui
    compare(toggle(ui, "Conversational Awareness").visible, d.awareness)
    compare(toggle(ui, "Noise Cancellation with one AirPod").visible, d.oneBud)
    verify(ear(ui).visible, "ear detection is not capability gated")
  }

  function test_clickDispatchesEachControl() {
    var t = make(fullView, { noiseMode: anc })
    mouseClick(mode(t.ui, "Noise Cancellation"))
    mouseClick(mode(t.ui, "Transparency"))
    mouseClick(mode(t.ui, "Adaptive"))
    mouseClick(mode(t.ui, "Off"))
    compare(t.svc.calls, [["setNoiseMode", anc], ["setNoiseMode", transparency], ["setNoiseMode", adaptive], ["setNoiseMode", off]])
    t.svc.calls = []
    mouseClick(toggle(t.ui, "Conversational Awareness"))
    mouseClick(toggle(t.ui, "Noise Cancellation with one AirPod"))
    mouseClick(ear(t.ui))
    // Toggles send the inverse of the reported state, not a local flip.
    compare(t.svc.calls, [["setConversationalAwareness", true], ["setOneBudANC", false], ["cycleEarDetection"]])
    mouseClick(toggle(t.ui, "Conversational Awareness"))
    compare(t.svc.calls.length, 4)
    compare(t.svc.calls[3], ["setConversationalAwareness", true])
    t.svc.view = viewWith({ conversationalAwareness: true })
    mouseClick(toggle(t.ui, "Conversational Awareness"))
    compare(t.svc.calls[4], ["setConversationalAwareness", false])
  }

  function test_focusRevealEmitsFocusedItem() {
    var t = make(fullView)
    var seen = []
    t.ui.focusedItem.connect(function(item) { seen.push(item) })
    var button = mode(t.ui, "Off"), checkbox = toggle(t.ui, "Noise Cancellation with one AirPod"), cycle = ear(t.ui)
    button.forceActiveFocus(); checkbox.forceActiveFocus(); cycle.forceActiveFocus()
    compare(seen, [button, checkbox, cycle])
    t.ui.focusFirst()
    compare(seen[3], mode(t.ui, "Noise Cancellation"))
  }

  function test_disconnectedControlsAreDisabledAndDispatchNothing_data() {
    return [
      { tag: "no pods", view: viewWith({ hasAirPods: false }) },
      { tag: "hasAirPods not boolean true", view: viewWith({ hasAirPods: "yes" }) },
      { tag: "empty view", view: {} }
    ]
  }
  function test_disconnectedControlsAreDisabledAndDispatchNothing(d) {
    var t = make(d.view, { noiseMode: adaptive })
    verify(!t.ui.connected)
    verify(noticeShows(t.ui, disconnectedText))
    if (d.view.supportsNoiseControl) {
      var buttons = allControls(t.ui)
      buttons.forEach(function(c) { verify(!c.enabled, c.text || c.label) })
      buttons.slice(0, 4).forEach(function(b) { mouseClick(b) })
      mouseClick(buttons[4]); mouseClick(buttons[5]); mouseClick(buttons[6])
      verify(!slider(t.ui).enabled)
    }
    compare(t.svc.calls, [])
    t.svc.view = fullView
    verify(t.ui.connected)
    verify(!notice(t.ui).visible)
    verify(mode(t.ui, "Off").enabled)
  }

  function test_serviceWithoutControlMethodsIsDisabledWithExplanation() {
    var svc = createTemporaryObject(bareServiceComp, test, { view: fullView })
    var ui = createTemporaryObject(controlsComp, test, { service: svc })
    verify(noticeShows(ui, unsupportedText))
    allControls(ui).forEach(function(c) { verify(!c.enabled, c.text || c.label) })
    mouseClick(mode(ui, "Off")); mouseClick(ear(ui))  // must not throw on missing methods
  }

  function test_noServiceIsSafe() {
    var ui = createTemporaryObject(controlsComp, test, {})
    verify(ui)
    verify(!ui.connected)
    verify(!mode(ui, "Off").visible)
    verify(!slider(ui).visible)
  }

  function test_individualDataGapsDisableOnlyThatControl() {
    var t = make(viewWith({ conversationalAwareness: undefined, oneBudANC: "on", earDetectionBehavior: undefined, adaptiveNoiseLevel: undefined }), { noiseMode: adaptive })
    verify(!toggle(t.ui, "Conversational Awareness").enabled)
    verify(!toggle(t.ui, "Noise Cancellation with one AirPod").enabled)
    verify(!ear(t.ui).enabled)
    compare(ear(t.ui).text, "Ear detection: Unknown")
    verify(!slider(t.ui).enabled)
    compare(slider(t.ui).value, 0)
    verify(mode(t.ui, "Adaptive").enabled)
    mouseClick(toggle(t.ui, "Conversational Awareness")); mouseClick(ear(t.ui))
    compare(t.svc.calls, [])
  }

  function test_earDetectionLabelNamesBehavior_data() {
    return [
      { tag: "one", value: 0, text: "Ear detection: Pause when one is removed" },
      { tag: "both", value: 1, text: "Ear detection: Pause when both are removed" },
      { tag: "off", value: 2, text: "Ear detection: Off" },
      { tag: "out of range", value: 9, text: "Ear detection: Unknown" }
    ]
  }
  function test_earDetectionLabelNamesBehavior(d) {
    compare(ear(make(viewWith({ earDetectionBehavior: d.value })).ui).text, d.text)
  }

  function test_adaptiveSliderShownOnlyForAdaptiveModeWithSupport() {
    var t = make(fullView, { noiseMode: anc })
    verify(!slider(t.ui).visible)
    t.svc.noiseMode = adaptive
    verify(slider(t.ui).visible)
    t.svc.noiseMode = transparency
    verify(!slider(t.ui).visible)
    t.svc.noiseMode = adaptive
    t.svc.view = viewWith({ supportsAdaptive: false })
    verify(!slider(t.ui).visible, "unsupported adaptive hides the slider even in adaptive mode")
    t.svc.view = viewWith({ supportsNoiseControl: false })
    verify(slider(t.ui).visible, "slider follows supportsAdaptive, independent of mode buttons")
  }

  function test_adaptiveSliderReflectsServiceValueWithoutDispatching() {
    var t = make(viewWith({ adaptiveNoiseLevel: 25 }), { noiseMode: adaptive })
    var s = slider(t.ui)
    compare([s.from, s.to, s.stepSize, s.value], [0, 100, 1, 25])
    t.svc.view = viewWith({ adaptiveNoiseLevel: 80 })
    compare(s.value, 80)
    compare(s.pressed, false)
    compare(t.svc.calls, [])
  }

  function test_adaptiveSliderDispatchesRoundedValueOnRelease() {
    var t = make(viewWith({ adaptiveNoiseLevel: 20 }), { noiseMode: adaptive })
    var s = slider(t.ui)
    var p = s.mapToItem(test, 0, 0)
    mousePress(test, p.x + s.width * 0.25, p.y + s.height / 2)
    verify(s.pressed)
    mouseMove(test, p.x + s.width * 0.75, p.y + s.height / 2)
    compare(t.svc.calls, [], "dragging must not flood the service")
    mouseRelease(test, p.x + s.width * 0.75, p.y + s.height / 2)
    verify(!s.pressed)
    compare(t.svc.calls.length, 1)
    compare(t.svc.calls[0][0], "setAdaptiveNoiseLevel")
    var sent = t.svc.calls[0][1]
    compare(sent, Math.round(sent))
    verify(sent > 60 && sent < 90, "sent " + sent)
    compare(sent, Math.round(s.value))
  }

  function test_adaptiveSliderKeyboardDispatchesImmediately() {
    var t = make(viewWith({ adaptiveNoiseLevel: 40 }), { noiseMode: adaptive })
    var s = slider(t.ui)
    s.forceActiveFocus()
    keyClick(Qt.Key_Right)
    compare(t.svc.calls, [["setAdaptiveNoiseLevel", 41]])
    keyClick(Qt.Key_Left); keyClick(Qt.Key_Left)
    compare(t.svc.calls.slice(1), [["setAdaptiveNoiseLevel", 40], ["setAdaptiveNoiseLevel", 39]])
  }

  function test_adaptiveSliderDisconnectedIgnoresInput() {
    var t = make(viewWith({ hasAirPods: false, adaptiveNoiseLevel: 40 }), { noiseMode: adaptive })
    var s = slider(t.ui)
    verify(!s.enabled)
    var p = s.mapToItem(test, 0, 0)
    mouseClick(test, p.x + s.width * 0.9, p.y + s.height / 2)
    s.forceActiveFocus(); keyClick(Qt.Key_Right)
    compare(t.svc.calls, [])
    compare(s.value, 40)
  }

  function test_adaptiveSliderRevealsOnFocus() {
    var t = make(fullView, { noiseMode: adaptive })
    var seen = []
    t.ui.focusedItem.connect(function(item) { seen.push(item) })
    slider(t.ui).forceActiveFocus()
    compare(seen, [slider(t.ui)])
  }
}
