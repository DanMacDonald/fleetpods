import QtQuick
import QtTest
import ".." as Pods

TestCase {
  name: "AirPodsIcon"
  when: windowShown
  visible: true
  width: 200
  height: 200

  Component { id: iconComp; Pods.AirPodsIcon { iconSize: 128; pixelArt: true } }

  function test_selectsMeshRendererByVariantAndCaseState() {
    var item = createTemporaryObject(iconComp, this, { variant: "pro", caseState: "open", animatePlacement: false })
    verify(item.usesMeshCase && findChild(item, "caseMeshArtwork") !== null)
    item.caseState = ""
    verify(item.usesMeshBuds && findChild(item, "budsMeshArtwork") !== null)
    item.variant = "max"
    verify(item.usesMeshMax && findChild(item, "maxMeshArtwork") !== null)
  }

  function test_maxWearTogglesRestPose() {
    var item = createTemporaryObject(iconComp, this, { variant: "max", headsetWorn: false, animatePlacement: false })
    var mesh = findChild(item, "maxMeshArtwork")
    compare(mesh.rest, 1)
    item.headsetWorn = true
    compare(mesh.rest, 0)
  }

  function test_emptyCaseConfirmBeforeBudsDrop() {
    var item = createTemporaryObject(iconComp, this, { variant: "pro", caseState: "open-left", animatePlacement: true })
    compare(item.displayCaseState, "open-left")
    item.caseState = ""
    compare(item.displayCaseState, "open-left")
    tryCompare(item, "displayCaseState", "open-empty", 600)
    tryCompare(item, "displayCaseState", "", 1800)
  }

  function test_connectorTopStableDuringCaseExit() {
    var item = createTemporaryObject(iconComp, this, { variant: "pro", caseState: "open-empty", animatePlacement: true })
    var resting = item.restingPodsTop(128)
    verify(resting > 0 && resting < 128)
    item.caseState = ""
    verify(item.connectorTop(128, 0) > 0)
    verify(item.revealedConnectorTop(128, 0) <= item.connectorTop(128, 0))
  }
}
