"""Build the editable artwork variant from the untouched CC0 reference."""
import argparse, sys
from collections import defaultdict
from pathlib import Path
import bpy, numpy as np
from mathutils import Matrix, Vector

ROOT = Path(__file__).resolve().parent
ap = argparse.ArgumentParser(description=__doc__)
ap.add_argument('--length-scale', type=float, default=0.52)
ap.add_argument('--width-scale', type=float, default=0.55)
ap.add_argument('--tip-shift', type=float, default=0.045)
ap.add_argument('--output', type=Path, default=ROOT / 'airpods-artwork.blend')
args = ap.parse_args(sys.argv[sys.argv.index('--') + 1:] if '--' in sys.argv else [])
if not (0 < args.length_scale <= 1 and 0 < args.width_scale <= 1): ap.error('Vent scales must be in (0, 1]')
if not (0 <= args.tip_shift <= 0.08): ap.error('Tip shift must be in [0, 0.08]')

def falloff(d, lo, hi):
    t = np.clip((d - lo) / (hi - lo), 0, 1)
    return 1 - t * t * (3 - 2 * t)

def scaled_points(obj):
    u = abs(obj.matrix_world.to_scale().x) * 20
    return u, np.array([tuple(v.co) for v in obj.data.vertices]) * u

def material_islands(mesh, mat):
    by_v = defaultdict(list)
    for f in mesh.polygons:
        if mesh.materials[f.material_index].name == mat:
            for i in f.vertices: by_v[i].append(f.index)
    rem, res = {i for fs in by_v.values() for i in fs}, []
    while rem:
        q, vs = [min(rem)], set()
        while q:
            i = q.pop()
            if i not in rem: continue
            rem.remove(i)
            for j in mesh.polygons[i].vertices: vs.add(j); q.extend(k for k in by_v[j] if k in rem)
        res.append(sorted(vs))
    return res

def edit_vent(obj):
    mesh, (unit, pts) = obj.data, scaled_points(obj)
    islands = [ids for ids in material_islands(mesh, 'Material.003') if pts[ids].mean(axis=0)[1] > 0.2 and pts[ids].mean(axis=0)[2] > 0.3]
    assert len(islands) == 2, 'Reference side-vent topology changed'
    target, outer = sorted({i for ids in islands for i in ids}), pts[max(islands, key=len)]
    center = outer.mean(axis=0)
    frame = np.linalg.eigh(np.cov((outer - center).T))[1][:, [2, 1, 0]]
    if frame[2, 2] < 0: frame[:, 2] *= -1
    bounds = (outer - center) @ frame
    center += frame[:, :2] @ ((bounds[:, :2].min(axis=0) + bounds[:, :2].max(axis=0)) / 2)
    local = (pts - center) @ frame
    rad = np.linalg.norm(local[:, :2] / (np.ptp(bounds[:, :2], axis=0) / 2), axis=1)
    w = falloff(rad, 1.15, 2.1) * falloff(abs(local[:, 2]), 0.045, 0.12)
    plastic, prot = set(), set()
    for f in mesh.polygons: (plastic if mesh.materials[f.material_index].name == 'Material.002' else prot).update(f.vertices)
    prot.difference_update(target); allowed = plastic | set(target)
    w[[i for i in range(len(pts)) if i not in allowed or i in prot]] = 0; w[target] = 1
    nrm = np.array([tuple(v.normal) for v in mesh.vertices])
    fit = np.array([i for i in plastic if 0.9 < rad[i] < 2.1 and abs(local[i, 2]) < 0.08 and nrm[i] @ frame[:, 2] > 0.5])
    assert len(fit) >= 12
    basis = lambda uv: np.column_stack((uv[:, 0] ** 2, uv[:, 0] * uv[:, 1], uv[:, 1] ** 2, uv[:, 0], uv[:, 1], np.ones(len(uv))))
    curve = np.linalg.lstsq(basis(local[fit]), local[fit, 2], rcond=None)[0]
    mv = local.copy(); mv[:, 0] *= 1 - w * (1 - args.length_scale); mv[:, 1] *= 1 - w * (1 - args.width_scale)
    mv[:, :2] += w[:, None] * (np.array([-args.tip_shift, 0, 0]) @ frame)[:2]
    mv[:, 2] += (basis(mv) - basis(local)) @ curve
    res = (center + mv @ frame.T) / unit
    for i in np.flatnonzero(w): mesh.vertices[int(i)].co = res[i]
    mesh.update()
    obj['artwork_vent_length_scale'], obj['artwork_vent_width_scale'], obj['artwork_vent_tip_shift'] = args.length_scale, args.width_scale, args.tip_shift

def widen_x(obj, x_fn, y_mid, y_lo, y_hi, z_lo, z_hi, amt, prop):
    u, pts = scaled_points(obj)
    disp = np.sign(pts[:, 0]) * amt * falloff(x_fn(pts[:, 0]), *y_lo) * falloff(abs(-pts[:, 1] - y_mid), *y_hi) * falloff(abs(pts[:, 2]), z_lo, z_hi)
    for i in np.flatnonzero(abs(disp) > 1e-8): obj.data.vertices[int(i)].co.x += disp[i] / u
    obj.data.update(); obj[prop] = amt

def smooth_lid_skirt(obj):
    u, pts = scaled_points(obj)
    p = pts[:, [0, 2, 1]].copy(); p[:, 2] *= -1
    dx, dz = np.maximum(abs(p[:, 0]) - 0.734, 0), p[:, 2] - 0.411
    rad, ang = np.hypot(dx, dz), np.arctan2(dz, dx)
    rim = (abs(p[:, 1]) < 1e-5) & (rad > 0.39) & (abs(p[:, 0]) > 0.74)
    order = np.argsort(ang[rim])
    base = np.interp(ang, ang[rim][order], rad[rim][order])
    tgt = base * np.sqrt(np.maximum(0, 1 - (p[:, 1] / 0.50) ** 2)) - 0.018 * falloff(p[:, 1], 0, 0.14)
    w = (1 - falloff(rad / base, 0.95, 0.97)) * falloff(p[:, 1], 0.08, 0.14) * (1 - falloff(abs(p[:, 0]), 0.70, 0.90))
    w[p[:, 1] < -1e-5] = 0; disp = (tgt - rad) * w
    p[:, 0] += np.sign(p[:, 0]) * dx / np.maximum(rad, 1e-8) * disp; p[:, 2] += dz / np.maximum(rad, 1e-8) * disp
    for i in np.flatnonzero(abs(disp) > 1e-8): obj.data.vertices[int(i)].co = (p[i, 0] / u, -p[i, 2] / u, p[i, 1] / u)
    obj.data.update(); obj['artwork_smooth_lid_skirt'] = True
    rim_mat = next(m for m in obj.data.materials if m.name == 'Material.002').copy()
    rim_mat.name = 'Artwork lid rim'; obj.data.materials.append(rim_mat); rim_idx = len(obj.data.materials) - 1
    for f in obj.data.polygons:
        ids, mat = list(f.vertices), obj.data.materials[f.material_index].name
        lower = mat == 'Material.002' and min(abs(p[ids, 0])) > 0.70 and max(p[ids, 2]) < 0.15 and min(p[ids, 1]) > -0.006 and max(p[ids, 1]) < 0.18
        if (mat == 'Material.001' or lower) and (lower or (min(rad[ids]) > 0.365 and min(p[ids, 1]) < 0.07 and max(p[ids, 1]) < 0.15)
                or (min(abs(p[ids, 0])) > 0.78 and min(rad[ids]) > 0.29 and max(p[ids, 1]) < 0.30)):
            f.material_index = rim_idx
    nrms = [tuple(n.vector) for n in obj.data.corner_normals]
    for f in obj.data.polygons:
        if f.material_index == rim_idx:
            for l in f.loop_indices: nrms[l] = (0, 0, -1)
    obj.data.normals_split_custom_set(nrms)

def darken_recesses(obj, lid):
    axes = Matrix(((1, 0, 0), (0, 0, 1), (0, -1, 0)))
    tf = axes * (obj.matrix_world.to_scale().x * 20) if lid else axes @ obj.matrix_world.to_3x3() * 20
    org = Vector((0, 0, 0)) if lid else axes @ obj.matrix_world.translation * 20 + Vector((0, 0.30, 0))
    nrms, mat = tf.inverted().transposed(), bpy.data.materials.get('Artwork recess plastic')
    if mat is None:
        mat = next(m for m in obj.data.materials if m.name == 'Material.002').copy()
        mat.name, mat['artwork_shade'], mat['artwork_matte'], mat.diffuse_color = 'Artwork recess plastic', 0.60, True, (0.60, 0.60, 0.60, 1)
        node = next(n for n in mat.node_tree.nodes if n.type == 'BSDF_PRINCIPLED')
        node.inputs['Base Color'].default_value, node.inputs['Roughness'].default_value, node.inputs['Specular IOR Level'].default_value = (0.60, 0.60, 0.60, 1), 1, 0
    obj.data.materials.append(mat); idx, count = len(obj.data.materials) - 1, 0
    for f in obj.data.polygons:
        if obj.data.materials[f.material_index].name != 'Material.002': continue
        p, n = tf @ f.center + org, (nrms @ f.normal).normalized()
        c = Vector((0.60 if p.x >= 0 else -0.60, 0 if lid else 0.386, 0.411 if lid else 0))
        mouth = ((p.x - c.x) / (0.60 if lid and abs(p.x) < 0.60 else 0.46)) ** 4 + ((p.z - c.z) / 0.36) ** 4
        if (p.y > 0.008 if lid else p.y < 0.385) and mouth < 1 and n.dot(c - p) > 0.01: f.material_index = idx; count += 1
    assert count > 100

def straighten_lid_rim(obj):
    u, pts = scaled_points(obj)
    c = pts[:, [0, 2, 1]].copy(); c[:, 2] *= -1; prof = {}
    for x, _, z in c[(abs(c[:, 1]) < 0.005) & (c[:, 2] > 0.79)]: k = round(abs(x), 4); prof[k] = max(prof.get(k, 0), z)
    xs = sorted(prof)
    disp = np.maximum(0, np.interp(abs(c[:, 0]), xs, [prof[x] for x in xs]) - 0.81433) * falloff(abs(c[:, 1]), 0.005, 0.08) * (1 - falloff(c[:, 2], 0.74, 0.80))
    for i in np.flatnonzero(disp > 1e-8): obj.data.vertices[int(i)].co.y += disp[i] / u
    obj.data.update(); obj['artwork_lid_rim_plane'] = 0.81433

bpy.ops.wm.open_mainfile(filepath=str(ROOT / 'airpods-reference.blend')); bpy.context.view_layer.update()
for name in ('earbuds.001', 'earbuds.002'): edit_vent(bpy.data.objects[name])
lid_obj = bpy.data.objects['top ']
straighten_lid_rim(lid_obj)
widen_x(lid_obj, abs, 0.445, (0.12, 0.25), (0.045, 0.18), 0.01, 0.12, 0.012, 'artwork_lid_divider_widening')
widen_x(lid_obj, lambda x: abs(abs(x) - 1.0), 0.43, (0.04, 0.13), (0.055, 0.19), 0.01, 0.16, 0.035, 'artwork_lid_recess_side_extension')
smooth_lid_skirt(lid_obj); darken_recesses(lid_obj, True); darken_recesses(bpy.data.objects['buttom'], False)
bpy.context.scene['artwork_source'] = 'airpods-reference.blend (CC0); edited for dot-mesh artwork'
bpy.context.preferences.filepaths.save_version = 0
bpy.ops.wm.save_as_mainfile(filepath=str(args.output))
