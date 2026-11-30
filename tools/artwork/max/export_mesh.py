"""Export Mr.Philin's CC BY 4.0 Max mesh for the panel."""
import hashlib, json
from pathlib import Path
import bpy
from mathutils import Matrix, Vector

HERE = Path(__file__).resolve().parent
SOURCE, AXES, CENTER = HERE / 'reference.fbx', Matrix(((1, 0, 0), (0, 0, 1), (0, -1, 0))), Vector((0, 0, 0.8114))
bpy.ops.wm.read_factory_settings(use_empty=True); bpy.context.preferences.filepaths.use_scripts_auto_execute = False
bpy.ops.import_scene.fbx(filepath=str(SOURCE))
bpy.context.view_layer.objects.active = bpy.context.selected_objects[0]
bpy.ops.object.mode_set(mode='EDIT'); bpy.ops.mesh.select_all(action='SELECT'); bpy.ops.mesh.separate(type='LOOSE'); bpy.ops.object.mode_set(mode='OBJECT')

geom, src_tris, out_tris = {'band': [], 'left': [], 'right': [], 'pivots': {}}, 0, 0
for obj in sorted(bpy.context.selected_objects, key=lambda o: o.name):
    mesh = obj.data; pts = [obj.matrix_world @ v.co for v in mesh.vertices]
    low, high = Vector([min(p[i] for p in pts) for i in range(3)]), Vector([max(p[i] for p in pts) for i in range(3)])
    side = 1 if (low.x + high.x) > 0 else -1
    part = 'band' if high.z > 0.87 else ('right' if side > 0 else 'left')
    pivot = Vector((side * 0.515, 0, 0.82)) if part != 'band' else CENTER
    geom['pivots'][part] = [round(v, 6) for v in AXES @ (pivot - CENTER) * 2]
    mat = mesh.materials[mesh.polygons[0].material_index].name
    matte = (mat in ('Pod1', 'Pod2') and high.z > 0.8) or 'cloth' in mat.lower()
    mesh.calc_loop_triangles(); before = len(mesh.loop_triangles); src_tris += before
    if before > 120:
        bpy.context.view_layer.objects.active = obj; mod = obj.modifiers.new('Decimate', 'DECIMATE')
        mod.ratio, mod.use_collapse_triangulate = 0.24, True; bpy.ops.object.modifier_apply(modifier=mod.name)
    mesh = obj.data; mesh.calc_loop_triangles(); out_tris += len(mesh.loop_triangles)
    batch, idx, nrms = {'vertices': [], 'triangles': [], 'shade': 0.70 if matte else 1, 'matte': matte}, {}, obj.matrix_world.to_3x3().inverted().transposed()
    for tri in mesh.loop_triangles:
        cs = []
        for v, l in zip(tri.vertices, tri.loops):
            key = tuple(round(c, 5) for c in (*(AXES @ (obj.matrix_world @ mesh.vertices[v].co - pivot) * 2), *(AXES @ nrms @ mesh.corner_normals[l].vector).normalized()))
            if key not in idx: idx[key] = len(batch['vertices']); batch['vertices'].append(key)
            cs.append(idx[key])
        batch['triangles'].append(cs)
    geom[part].append(batch)

geom['sourceTriangles'], geom['triangles'] = src_tris, out_tris
hdr = ('// Airpods max by Mr.Philin (yarik.chilin), CC BY 4.0. See AirPodsMaxMesh.LICENSE.md.\n'
       '// Simplified, regrouped and normalized by FleetPods; textures omitted.\n'
       '// Source FBX SHA-256: ' + hashlib.sha256(SOURCE.read_bytes()).hexdigest() + '\n')
(HERE.parents[2] / 'plugin/artwork/AirPodsMaxMesh.js').write_text('.pragma library\n' + hdr + 'var geometry = ' + json.dumps(geom, separators=(',', ':')) + '\n')
print(f'Max study: {src_tris:,} -> {out_tris:,} triangles')
