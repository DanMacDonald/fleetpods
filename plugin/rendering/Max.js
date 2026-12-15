.import "../DotMesh.js" as Mesh
function frame(geometry, rest, yaw, pitch, columns, rows, ink, roll) {
  var closed = Math.max(0, Math.min(1, rest)), travel = closed * 0.15949, wornTilt = (1 - closed) * 27.9 * Math.PI / 180, bandWidth = 1 - travel / geometry.pivots.right[0], scene = []
  function add(name, side, id) {
    var pivot = geometry.pivots[name]
    for (var i = 0; i < geometry[name].length; i++) {
      var src = geometry[name][i], mesh = name === "band" && travel > 0 ? {
        vertices: src.vertices.map(function(v) { var nx = v[3] / bandWidth, len = Math.hypot(nx, v[4], v[5]); return [v[0] * bandWidth, v[1], v[2], nx / len, v[4] / len, v[5] / len] }),
        triangles: src.triangles, matte: src.matte
      } : src
      scene.push({ mesh: mesh, at: [pivot[0] - side * travel, pivot[1], pivot[2]], angle: [0, 0, side * wornTilt], mirror: 1, scale: 1, shade: src.shade, surfaceId: id })
    }
  }
  add("band", 0, 1); add("left", -1, 2); add("right", 1, 3)
  return Mesh.renderScene(scene, { state: "", lid: 1, yaw: yaw, pitch: pitch, roll: roll, columns: columns, rows: rows, scale: Math.min(columns, rows) / 3.0 * 1.1 }, ink, true)
}
