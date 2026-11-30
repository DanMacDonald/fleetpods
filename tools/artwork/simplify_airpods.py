"""Export the CC0 reference into the dot renderer's small, untextured mesh format."""
import argparse
import hashlib
import json
import math
from pathlib import Path
import sys

import bmesh
import bpy
from mathutils import Matrix, Vector

ROOT, SOURCE = Path(__file__).resolve().parents[2], Path(__file__).with_name('airpods-artwork.blend')
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('--full', action='store_true')
parser.add_argument('--output', type=Path)
args = parser.parse_args(sys.argv[sys.argv.index('--') + 1:] if '--' in sys.argv else [])
if args.full and not args.output:
    parser.error('--full requires a separate --output path')
OUTPUT, FULL = args.output or ROOT / 'plugin/artwork/AirPodsMesh.js', args.full
AXES, SCALE, CENTER = Matrix(((1, 0, 0), (0, 0, 1), (0, -1, 0))), 20, Vector((0, 0.30, 0))


def shade(mat):
    if 'artwork_shade' in mat:
        return float(mat['artwork_shade'])
    fixed = {'lifght green': 1.5, 'metal': 0.55, 'gold': 0.4, 'Material.010': 0.86}
    if mat.name in fixed:
        return fixed[mat.name]
    p = next((n for n in mat.node_tree.nodes if n.type == 'BSDF_PRINCIPLED'), None)
    return 0.10 if p and max(p.inputs['Base Color'].default_value[:3]) < 0.02 else 1


def export_object(name, ratio, mode):
    obj = bpy.data.objects[name]
    bpy.context.view_layer.objects.active = obj
    obj.modifiers.clear()
    obj.data.calc_loop_triangles()
    original, lid_face = len(obj.data.loop_triangles), []
    if mode == 'lid' and not FULL:
        ft = AXES * (obj.matrix_world.to_scale().x * SCALE)
        patch, verts = bmesh.new(), {}
        for tri in obj.data.loop_triangles:
            if shade(obj.data.materials[tri.material_index]) != 1:
                continue
            pos = [ft @ obj.data.vertices[i].co for i in tri.vertices]
            if all(abs(p.y) < 0.005 for p in pos):
                corners = [verts.setdefault((round(p.x, 5), 0, round(p.z, 5)), patch.verts.new((round(p.x, 5), 0, round(p.z, 5)))) for p in pos]
                if len(set(corners)) == 3:
                    patch.faces.new(corners)
        bmesh.ops.remove_doubles(patch, verts=list(patch.verts), dist=0.02)
        bmesh.ops.triangulate(patch, faces=list(patch.faces))
        lid_face = [[tuple(round(c, 5) for c in (*v.co, 0, -1, 0)) for v in f.verts] for f in patch.faces]
        patch.free()
    if not FULL:
        mod = obj.modifiers.new('Dot grid simplification', 'DECIMATE')
        mod.ratio, mod.use_collapse_triangulate = ratio, True
        bpy.ops.object.modifier_apply(modifier=mod.name)
    mesh = obj.data
    mesh.calc_loop_triangles()
    w = obj.matrix_world.copy()
    if mode == 'world':
        transform, origin = AXES @ w.to_3x3() * SCALE, AXES @ w.translation * SCALE + CENTER
    elif mode == 'lid':
        transform, origin = AXES * (w.to_scale().x * SCALE), Vector((0, 0, 0))
    else:
        transform, origin = Matrix.Identity(3) * (w.to_scale().x * SCALE), Vector((0, 0, 0))
    normals, batches = transform.inverted().transposed(), {}
    add_v = lambda b, d: b['_indices'].setdefault(d, len(b['vertices'])) if d in b['_indices'] else (b['vertices'].append(d) or b['_indices'].setdefault(d, len(b['vertices']) - 1))
    for tri in mesh.loop_triangles:
        mat = mesh.materials[tri.material_index]
        tone = shade(mat)
        b = batches.setdefault(tone, {'shade': tone, 'vertices': [], 'triangles': [], '_indices': {}})
        if mat.get('artwork_matte', False):
            b['matte'] = True
        planar = mode == 'lid' and tone == 1 and all(abs((transform @ mesh.vertices[i].co + origin).y) < 0.005 for i in tri.vertices)
        face = []
        for li in tri.loops:
            pos = transform @ mesh.vertices[mesh.loops[li].vertex_index].co + origin
            nrm = Vector((0, -1, 0)) if planar or (mode == 'lid' and mat.name == 'Artwork lid rim') else (normals @ mesh.corner_normals[li].vector).normalized()
            face.append(add_v(b, tuple(round(c, 5) for c in (*pos, *nrm))))
        b['triangles'].append(face)
    for vs in lid_face:
        batches[1]['triangles'].append([add_v(batches[1], d) for d in vs])
    for b in batches.values():
        del b['_indices']
        if mode == 'bud' and b['shade'] == 0.86:
            b['cavity'] = [round(max(0, min(1, (-(ny * (y - 0.18) + nz * (z - 0.095)) / max(math.hypot(y - 0.18, z - 0.095), 1e-5) - 0.05) / 0.65)), 5) for _, y, z, _, ny, nz in b['vertices']]
    count = sum(len(b['triangles']) for b in batches.values())
    return list(batches.values()), original, count


bpy.ops.wm.open_mainfile(filepath=str(SOURCE))
geometry, stats = {'body': [], 'lid': [], 'bud': []}, {}
for name, ratio, key, mode in [('buttom', 0.12, 'body', 'world'), ('Cube', 0.15, 'body', 'world'), ('top ', 0.14, 'lid', 'lid'), ('earbuds.001', 0.12, 'bud', 'bud')]:
    batches, before, after = export_object(name, ratio, mode)
    geometry[key].extend(batches)
    stats[name.strip()] = {'sourceTriangles': before, 'triangles': after}
lid, bud = bpy.data.objects['top '], bpy.data.objects['earbuds.001']
geometry['hinge'] = [round(v, 5) for v in AXES @ lid.matrix_world.translation * SCALE + CENTER]
geometry['lidAngle'] = round(lid.rotation_euler.x, 6)
for key, half in [
    ('body', [(0.5055, 0.3862, 0.4116), (0.5000, 0.3625, 0.4116), (0.4759, 0.3390, 0.4116), (0.4465, 0.3317, 0.4117)]),
    ('lid', [(0.5055, 0.3881, 0.4146), (0.5013, 0.4081, 0.4114), (0.4814, 0.4318, 0.4113), (0.4508, 0.4423, 0.4112)]),
]:
    batch, off = next(b for b in geometry[key] if b['shade'] == 1), (geometry['hinge'] if key == 'lid' else [0, 0, 0])
    cands = [i for i, v in enumerate(batch['vertices']) if v[5] > 0.95]
    indices = []
    for pt in [(-x, y, z) for x, y, z in half] + list(reversed(half)):
        tgt = [pt[i] - off[i] for i in range(3)]
        idx = min(cands, key=lambda i: sum((batch['vertices'][i][j] - tgt[j]) ** 2 for j in range(3)))
        assert sum((batch['vertices'][idx][j] - tgt[j]) ** 2 for j in range(3)) < 0.015 ** 2
        indices.append(idx)
    batch['contours'] = [indices]
geometry['dock'] = [round(v, 5) for v in AXES @ bud.matrix_world.translation * SCALE + CENTER]
geometry['dockAngle'] = round(bud.rotation_euler.x - math.pi / 2, 6)
geometry['stats'] = stats
OUTPUT.write_text('.pragma library\n// Generated by tools/artwork/simplify_airpods.py. CC0 source: see README.md.\nvar geometry = ' + json.dumps(geometry, separators=(',', ':')) + '\n')
print(OUTPUT, OUTPUT.stat().st_size, 'bytes', hashlib.sha256(SOURCE.read_bytes()).hexdigest())
