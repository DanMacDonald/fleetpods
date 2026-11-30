"""Build the editable artwork variant from the untouched CC0 reference."""
import argparse
from collections import defaultdict
from pathlib import Path
import sys

import bpy
import numpy as np
from mathutils import Matrix, Vector

ROOT = Path(__file__).resolve().parent
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('--length-scale', type=float, default=0.52)
parser.add_argument('--width-scale', type=float, default=0.55)
parser.add_argument('--tip-shift', type=float, default=0.045)
parser.add_argument('--output', type=Path, default=ROOT / 'airpods-artwork.blend')
args = parser.parse_args(sys.argv[sys.argv.index('--') + 1:] if '--' in sys.argv else [])
if not (0 < args.length_scale <= 1 and 0 < args.width_scale <= 1):
    parser.error('Vent scales must be in (0, 1]')
if not (0 <= args.tip_shift <= 0.08):
    parser.error('Tip shift must be in [0, 0.08]')


def material_islands(mesh, material):
    by_vertex = defaultdict(list)
    for face in mesh.polygons:
        if mesh.materials[face.material_index].name == material:
            for i in face.vertices:
                by_vertex[i].append(face.index)
    remaining, result = {i for faces in by_vertex.values() for i in faces}, []
    while remaining:
        pending, vertices = [min(remaining)], set()
        while pending:
            i = pending.pop()
            if i not in remaining:
                continue
            remaining.remove(i)
            for j in mesh.polygons[i].vertices:
                vertices.add(j)
                pending.extend(k for k in by_vertex[j] if k in remaining)
        result.append(sorted(vertices))
    return result


def smooth_falloff(distance, inner, outer):
    t = np.clip((distance - inner) / (outer - inner), 0, 1)
    return 1 - t * t * (3 - 2 * t)


def scaled_points(obj):
    unit = abs(obj.matrix_world.to_scale().x) * 20
    return unit, np.array([tuple(v.co) for v in obj.data.vertices]) * unit


def edit_vent(obj):
    mesh = obj.data
    unit, points = scaled_points(obj)
    islands = [ids for ids in material_islands(mesh, 'Material.003')
               if points[ids].mean(axis=0)[1] > 0.2 and points[ids].mean(axis=0)[2] > 0.3]
    assert len(islands) == 2, 'Reference side-vent topology changed'
    target = sorted({i for ids in islands for i in ids})
    outer = points[max(islands, key=len)]
    center = outer.mean(axis=0)
    _, axes = np.linalg.eigh(np.cov((outer - center).T))
    frame = axes[:, [2, 1, 0]]
    if frame[2, 2] < 0:
        frame[:, 2] *= -1
    bounds = (outer - center) @ frame
    center += frame[:, :2] @ ((bounds[:, :2].min(axis=0) + bounds[:, :2].max(axis=0)) / 2)
    local = (points - center) @ frame
    radius = np.linalg.norm(local[:, :2] / (np.ptp(bounds[:, :2], axis=0) / 2), axis=1)
    weight = smooth_falloff(radius, 1.15, 2.1) * smooth_falloff(abs(local[:, 2]), 0.045, 0.12)
    plastic, protected = set(), set()
    for face in mesh.polygons:
        (plastic if mesh.materials[face.material_index].name == 'Material.002' else protected).update(face.vertices)
    protected.difference_update(target)
    allowed = plastic | set(target)
    weight[[i for i in range(len(points)) if i not in allowed or i in protected]] = 0
    weight[target] = 1
    normals = np.array([tuple(v.normal) for v in mesh.vertices])
    fit = np.array([i for i in plastic if 0.9 < radius[i] < 2.1 and abs(local[i, 2]) < 0.08 and normals[i] @ frame[:, 2] > 0.5])
    assert len(fit) >= 12
    basis = lambda uv: np.column_stack((uv[:, 0] ** 2, uv[:, 0] * uv[:, 1], uv[:, 1] ** 2, uv[:, 0], uv[:, 1], np.ones(len(uv))))
    curve = np.linalg.lstsq(basis(local[fit]), local[fit, 2], rcond=None)[0]
    moved = local.copy()
    moved[:, 0] *= 1 - weight * (1 - args.length_scale)
    moved[:, 1] *= 1 - weight * (1 - args.width_scale)
    moved[:, :2] += weight[:, None] * (np.array([-args.tip_shift, 0, 0]) @ frame)[:2]
    moved[:, 2] += (basis(moved) - basis(local)) @ curve
    result = (center + moved @ frame.T) / unit
    for i in np.flatnonzero(weight):
        mesh.vertices[int(i)].co = result[i]
    mesh.update()
    obj['artwork_vent_length_scale'], obj['artwork_vent_width_scale'], obj['artwork_vent_tip_shift'] = (
        args.length_scale, args.width_scale, args.tip_shift)


def widen_x(obj, x_fn, y_mid, y_lo, y_hi, z_lo, z_hi, amount, prop):
    unit, points = scaled_points(obj)
    w = smooth_falloff(x_fn(points[:, 0]), y_lo[0], y_lo[1])
    w *= smooth_falloff(abs(-points[:, 1] - y_mid), y_hi[0], y_hi[1])
    w *= smooth_falloff(abs(points[:, 2]), z_lo, z_hi)
    disp = np.sign(points[:, 0]) * amount * w
    for i in np.flatnonzero(abs(disp) > 1e-8):
        obj.data.vertices[int(i)].co.x += disp[i] / unit
    obj.data.update()
    obj[prop] = amount


def smooth_lid_skirt(obj):
    unit, points = scaled_points(obj)
    p = points[:, [0, 2, 1]].copy()
    p[:, 2] *= -1
    dx, dz = np.maximum(abs(p[:, 0]) - 0.734, 0), p[:, 2] - 0.411
    radius, angle = np.hypot(dx, dz), np.arctan2(dz, dx)
    rim = (abs(p[:, 1]) < 1e-5) & (radius > 0.39) & (abs(p[:, 0]) > 0.74)
    order = np.argsort(angle[rim])
    base = np.interp(angle, angle[rim][order], radius[rim][order])
    target = base * np.sqrt(np.maximum(0, 1 - (p[:, 1] / 0.50) ** 2)) - 0.018 * smooth_falloff(p[:, 1], 0, 0.14)
    weight = (1 - smooth_falloff(radius / base, 0.95, 0.97)) * smooth_falloff(p[:, 1], 0.08, 0.14) * (1 - smooth_falloff(abs(p[:, 0]), 0.70, 0.90))
    weight[p[:, 1] < -1e-5] = 0
    disp = (target - radius) * weight
    p[:, 0] += np.sign(p[:, 0]) * dx / np.maximum(radius, 1e-8) * disp
    p[:, 2] += dz / np.maximum(radius, 1e-8) * disp
    for i in np.flatnonzero(abs(disp) > 1e-8):
        obj.data.vertices[int(i)].co = (p[i, 0] / unit, -p[i, 2] / unit, p[i, 1] / unit)
    obj.data.update()
    obj['artwork_smooth_lid_skirt'] = True
    plastic = next(i for i, m in enumerate(obj.data.materials) if m.name == 'Material.002')
    rim_mat = obj.data.materials[plastic].copy()
    rim_mat.name = 'Artwork lid rim'
    obj.data.materials.append(rim_mat)
    rim_index = len(obj.data.materials) - 1
    for face in obj.data.polygons:
        ids, mat = list(face.vertices), obj.data.materials[face.material_index].name
        lower = mat == 'Material.002' and min(abs(p[ids, 0])) > 0.70 and max(p[ids, 2]) < 0.15 and min(p[ids, 1]) > -0.006 and max(p[ids, 1]) < 0.18
        if (mat == 'Material.001' or lower) and (
                lower or (min(radius[ids]) > 0.365 and min(p[ids, 1]) < 0.07 and max(p[ids, 1]) < 0.15)
                or (min(abs(p[ids, 0])) > 0.78 and min(radius[ids]) > 0.29 and max(p[ids, 1]) < 0.30)):
            face.material_index = rim_index
    normals = [tuple(n.vector) for n in obj.data.corner_normals]
    for face in obj.data.polygons:
        if face.material_index == rim_index:
            for loop in face.loop_indices:
                normals[loop] = (0, 0, -1)
    obj.data.normals_split_custom_set(normals)


def darken_recesses(obj, lid):
    axes = Matrix(((1, 0, 0), (0, 0, 1), (0, -1, 0)))
    transform = axes * (obj.matrix_world.to_scale().x * 20) if lid else axes @ obj.matrix_world.to_3x3() * 20
    origin = Vector((0, 0, 0)) if lid else axes @ obj.matrix_world.translation * 20 + Vector((0, 0.30, 0))
    normals = transform.inverted().transposed()
    mat = bpy.data.materials.get('Artwork recess plastic')
    if mat is None:
        mat = next(m for m in obj.data.materials if m.name == 'Material.002').copy()
        mat.name, mat['artwork_shade'], mat['artwork_matte'], mat.diffuse_color = 'Artwork recess plastic', 0.60, True, (0.60, 0.60, 0.60, 1)
        node = next(n for n in mat.node_tree.nodes if n.type == 'BSDF_PRINCIPLED')
        node.inputs['Base Color'].default_value, node.inputs['Roughness'].default_value, node.inputs['Specular IOR Level'].default_value = (0.60, 0.60, 0.60, 1), 1, 0
    obj.data.materials.append(mat)
    idx, count = len(obj.data.materials) - 1, 0
    for face in obj.data.polygons:
        if obj.data.materials[face.material_index].name != 'Material.002':
            continue
        p, n = transform @ face.center + origin, (normals @ face.normal).normalized()
        center = Vector((0.60 if p.x >= 0 else -0.60, 0 if lid else 0.386, 0.411 if lid else 0))
        width = 0.60 if lid and abs(p.x) < 0.60 else 0.46
        mouth = ((p.x - center.x) / width) ** 4 + ((p.z - center.z) / 0.36) ** 4
        if (p.y > 0.008 if lid else p.y < 0.385) and mouth < 1 and n.dot(center - p) > 0.01:
            face.material_index = idx
            count += 1
    assert count > 100


def straighten_lid_rim(obj):
    unit, points = scaled_points(obj)
    c = points[:, [0, 2, 1]].copy()
    c[:, 2] *= -1
    profile = {}
    for x, _, z in c[(abs(c[:, 1]) < 0.005) & (c[:, 2] > 0.79)]:
        k = round(abs(x), 4)
        profile[k] = max(profile.get(k, 0), z)
    xs = sorted(profile)
    relief = np.maximum(0, np.interp(abs(c[:, 0]), xs, [profile[x] for x in xs]) - 0.81433)
    disp = relief * smooth_falloff(abs(c[:, 1]), 0.005, 0.08) * (1 - smooth_falloff(c[:, 2], 0.74, 0.80))
    for i in np.flatnonzero(disp > 1e-8):
        obj.data.vertices[int(i)].co.y += disp[i] / unit
    obj.data.update()
    obj['artwork_lid_rim_plane'] = 0.81433


bpy.ops.wm.open_mainfile(filepath=str(ROOT / 'airpods-reference.blend'))
bpy.context.view_layer.update()
for name in ('earbuds.001', 'earbuds.002'):
    edit_vent(bpy.data.objects[name])
lid_obj = bpy.data.objects['top ']
straighten_lid_rim(lid_obj)
widen_x(lid_obj, lambda x: abs(x), 0.445, (0.12, 0.25), (0.045, 0.18), 0.01, 0.12, 0.012, 'artwork_lid_divider_widening')
widen_x(lid_obj, lambda x: abs(abs(x) - 1.0), 0.43, (0.04, 0.13), (0.055, 0.19), 0.01, 0.16, 0.035, 'artwork_lid_recess_side_extension')
smooth_lid_skirt(lid_obj)
darken_recesses(lid_obj, True)
darken_recesses(bpy.data.objects['buttom'], False)
bpy.context.scene['artwork_source'] = 'airpods-reference.blend (CC0); edited for dot-mesh artwork'
bpy.context.preferences.filepaths.save_version = 0
bpy.ops.wm.save_as_mainfile(filepath=str(args.output))
