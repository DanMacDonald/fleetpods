#!/usr/bin/env python3
"""Generate high-fidelity low-poly notification LOD meshes from AirPodsMaxMesh.js and AirPodsMesh.js.

Merges same-material batches within each articulated group, welds seam vertices,
decimates via area-weighted Garland-Heckbert QEM with strong boundary preservation,
and transfers exact surface normals from the full-resolution source mesh.
"""
import heapq
import json
import pathlib
import re
import numpy as np

ROOT = pathlib.Path(__file__).resolve().parents[2]


def load_geom(path):
    txt = pathlib.Path(path).read_text()
    m = re.search(r"var\s+geometry\s*=\s*(\{.*\})", txt, re.S)
    raw = re.sub(
        r"([\{,])\s*([a-zA-Z_][a-zA-Z0-9_]*)\s*:",
        r'\1"\2":',
        m.group(1).rstrip().rstrip(";"),
    )
    return json.loads(raw)


def merge_same_material(batches):
    """Merge batches within a rigid group that share identical (shade, matte, has_cavity)."""
    grouped = {}
    order = []
    for b in batches:
        key = (b["shade"], bool(b.get("matte", False)), b.get("cavity") is not None)
        if key not in grouped:
            grouped[key] = {
                "vertices": [],
                "triangles": [],
                "shade": b["shade"],
                "matte": bool(b.get("matte", False)),
                "cavity": [] if b.get("cavity") is not None else None,
            }
            order.append(key)
        dst = grouped[key]
        base = len(dst["vertices"])
        dst["vertices"].extend(b["vertices"])
        for t in b["triangles"]:
            dst["triangles"].append([t[0] + base, t[1] + base, t[2] + base])
        if dst["cavity"] is not None:
            dst["cavity"].extend(b["cavity"])
    out = []
    for k in order:
        d = grouped[k]
        item = {"vertices": d["vertices"], "triangles": d["triangles"], "shade": d["shade"]}
        if d["matte"]:
            item["matte"] = True
        if d["cavity"] is not None:
            item["cavity"] = d["cavity"]
        out.append(item)
    return out


def batch_surface_area(batch):
    vs = np.asarray(batch["vertices"], dtype=np.float64)[:, :3]
    ts = np.asarray(batch["triangles"], dtype=np.int32)
    if len(ts) == 0:
        return 0.0
    v0, v1, v2 = vs[ts[:, 0]], vs[ts[:, 1]], vs[ts[:, 2]]
    return float(0.5 * np.linalg.norm(np.cross(v1 - v0, v2 - v0), axis=1).sum())


def weld_vertices(verts_raw, tris_raw, cav_raw, eps=1e-4, norm_dot=0.90):
    grid = {}
    new_pos, new_nrm, new_cav, counts = [], [], [], []
    remap = [0] * len(verts_raw)
    inv_eps = 1.0 / eps
    for i, v in enumerate(verts_raw):
        px, py, pz, nx, ny, nz = v
        gx, gy, gz = int(round(px * inv_eps)), int(round(py * inv_eps)), int(round(pz * inv_eps))
        found = -1
        for dx in (-1, 0, 1):
            for dy in (-1, 0, 1):
                for dz in (-1, 0, 1):
                    for cand in grid.get((gx + dx, gy + dy, gz + dz), ()):
                        cn = new_nrm[cand]
                        c_len = np.linalg.norm(cn)
                        if c_len > 1e-12 and (cn[0] * nx + cn[1] * ny + cn[2] * nz) / c_len >= norm_dot:
                            dp = new_pos[cand] / counts[cand] - np.array([px, py, pz])
                            if np.dot(dp, dp) <= eps * eps:
                                found = cand
                                break
                    if found >= 0:
                        break
                if found >= 0:
                    break
            if found >= 0:
                break
        if found >= 0:
            remap[i] = found
            new_pos[found] += np.array([px, py, pz])
            new_nrm[found] += np.array([nx, ny, nz])
            if cav_raw is not None:
                new_cav[found] += cav_raw[i]
            counts[found] += 1
        else:
            idx = len(new_pos)
            remap[i] = idx
            new_pos.append(np.array([px, py, pz], dtype=np.float64))
            new_nrm.append(np.array([nx, ny, nz], dtype=np.float64))
            if cav_raw is not None:
                new_cav.append(float(cav_raw[i]))
            counts.append(1)
            grid.setdefault((gx, gy, gz), []).append(idx)

    pos = np.asarray([p / c for p, c in zip(new_pos, counts)], dtype=np.float64)
    nrm = np.asarray(new_nrm, dtype=np.float64)
    lens = np.linalg.norm(nrm, axis=1, keepdims=True)
    nrm = np.where(lens > 1e-12, nrm / np.maximum(lens, 1e-12), nrm)
    cav = np.asarray([c / cnt for c, cnt in zip(new_cav, counts)], dtype=np.float64) if cav_raw is not None else None
    tris = []
    for a, b, c in tris_raw:
        ra, rb, rc = remap[a], remap[b], remap[c]
        if ra != rb and rb != rc and rc != ra:
            tris.append([ra, rb, rc])
    return pos, nrm, cav, tris


def transfer_exact_normals(new_pos, new_nrm, orig_pos, orig_nrm):
    if len(new_pos) == 0 or len(orig_pos) == 0:
        return new_nrm
    out = new_nrm.copy()
    for i in range(len(new_pos)):
        diffs = orig_pos - new_pos[i]
        d2 = np.einsum("ij,ij->i", diffs, diffs)
        k = min(8, len(d2))
        idxs = np.argpartition(d2, k - 1)[:k]
        dots = orig_nrm[idxs] @ new_nrm[i]
        mask = dots > 0.35
        if np.any(mask):
            sel = idxs[mask]
            w = 1.0 / (d2[sel] + 1e-8)
            blended = (orig_nrm[sel] * w[:, None]).sum(axis=0)
            bl = np.linalg.norm(blended)
            if bl > 1e-12:
                out[i] = blended / bl
    return out


def decimate_batch(batch, target_tris, boundary_weight=25.0):
    verts_raw = batch["vertices"]
    tris_raw = batch["triangles"]
    cav_raw = batch.get("cavity")
    if len(tris_raw) <= target_tris:
        out = {"vertices": verts_raw, "triangles": tris_raw, "shade": batch["shade"]}
        if batch.get("matte"):
            out["matte"] = True
        if cav_raw is not None:
            out["cavity"] = cav_raw
        return out

    orig_pos = np.asarray([[v[0], v[1], v[2]] for v in verts_raw], dtype=np.float64)
    orig_nrm = np.asarray([[v[3], v[4], v[5]] for v in verts_raw], dtype=np.float64)

    pos, nrm, cav, tris = weld_vertices(verts_raw, tris_raw, cav_raw)
    n_v = len(pos)
    alive_tri = [True] * len(tris)
    alive_v = [True] * n_v

    v_tris = [set() for _ in range(n_v)]
    edge_tris = {}
    for ti, (a, b, c) in enumerate(tris):
        v_tris[a].add(ti)
        v_tris[b].add(ti)
        v_tris[c].add(ti)
        for u, v in ((a, b), (b, c), (c, a)):
            k = (u, v) if u < v else (v, u)
            edge_tris.setdefault(k, []).append(ti)

    Q = np.zeros((n_v, 4, 4), dtype=np.float64)
    for ti, (a, b, c) in enumerate(tris):
        p0, p1, p2 = pos[a], pos[b], pos[c]
        cr = np.cross(p1 - p0, p2 - p0)
        area2 = np.linalg.norm(cr)
        if area2 < 1e-12:
            continue
        fn = cr / area2
        d = -np.dot(fn, p0)
        plane = np.array([fn[0], fn[1], fn[2], d])
        Kp = np.outer(plane, plane) * (0.5 * area2)
        Q[a] += Kp
        Q[b] += Kp
        Q[c] += Kp

    for (u, v), tlist in edge_tris.items():
        if len(tlist) == 1:
            ti = tlist[0]
            a, b, c = tris[ti]
            cr = np.cross(pos[b] - pos[a], pos[c] - pos[a])
            area2 = np.linalg.norm(cr)
            if area2 < 1e-12:
                continue
            fn = cr / area2
            ev = pos[v] - pos[u]
            elen = np.linalg.norm(ev)
            if elen < 1e-12:
                continue
            bn = np.cross(ev / elen, fn)
            bn_len = np.linalg.norm(bn)
            if bn_len < 1e-12:
                continue
            bn /= bn_len
            d = -np.dot(bn, pos[u])
            bp = np.array([bn[0], bn[1], bn[2], d])
            Kb = np.outer(bp, bp) * (boundary_weight * elen * elen)
            Q[u] += Kb
            Q[v] += Kb

    def edge_cost(u, v):
        q = Q[u] + Q[v]
        A = q[:3, :3]
        b = -q[:3, 3]
        det = np.linalg.det(A)
        best_p = None
        if abs(det) > 1e-10:
            try:
                p = np.linalg.solve(A, b)
                mid = 0.5 * (pos[u] + pos[v])
                elen = np.linalg.norm(pos[v] - pos[u])
                if np.linalg.norm(p - mid) <= max(elen * 1.25, 1e-4):
                    best_p = p
            except np.linalg.LinAlgError:
                best_p = None
        if best_p is None:
            best_c = float("inf")
            for cand in (pos[u], pos[v], 0.5 * (pos[u] + pos[v])):
                h = np.array([cand[0], cand[1], cand[2], 1.0])
                c_val = float(h @ q @ h)
                if c_val < best_c:
                    best_c = c_val
                    best_p = cand
            return max(0.0, best_c), best_p
        h = np.array([best_p[0], best_p[1], best_p[2], 1.0])
        return max(0.0, float(h @ q @ h)), best_p

    v_ver = [0] * n_v
    heap = []
    for (u, v) in edge_tris.keys():
        cost, p = edge_cost(u, v)
        heapq.heappush(heap, (cost, u, v, 0, 0, p[0], p[1], p[2]))

    cur_tris = len(tris)
    while cur_tris > target_tris and heap:
        cost, u, v, vu, vv, px, py, pz = heapq.heappop(heap)
        if not alive_v[u] or not alive_v[v] or v_ver[u] != vu or v_ver[v] != vv or u == v:
            continue
        new_p = np.array([px, py, pz])
        shared = v_tris[u] & v_tris[v]

        flipped = False
        for vert in (u, v):
            for ti in v_tris[vert]:
                if ti in shared or not alive_tri[ti]:
                    continue
                a, b, c = tris[ti]
                old_cr = np.cross(pos[b] - pos[a], pos[c] - pos[a])
                pa = new_p if a == vert else pos[a]
                pb = new_p if b == vert else pos[b]
                pc = new_p if c == vert else pos[c]
                new_cr = np.cross(pb - pa, pc - pa)
                if np.dot(old_cr, new_cr) <= 0:
                    flipped = True
                    break
            if flipped:
                break
        if flipped:
            continue

        du = np.linalg.norm(new_p - pos[u])
        dv = np.linalg.norm(new_p - pos[v])
        w_u = dv / (du + dv) if (du + dv) > 1e-12 else 0.5
        nn = w_u * nrm[u] + (1.0 - w_u) * nrm[v]
        nn_len = np.linalg.norm(nn)
        if nn_len > 1e-12:
            nrm[u] = nn / nn_len
        if cav is not None:
            cav[u] = w_u * cav[u] + (1.0 - w_u) * cav[v]

        pos[u] = new_p
        Q[u] = Q[u] + Q[v]
        alive_v[v] = False
        v_ver[u] += 1

        for ti in shared:
            if alive_tri[ti]:
                alive_tri[ti] = False
                cur_tris -= 1
                for x in tris[ti]:
                    v_tris[x].discard(ti)

        for ti in list(v_tris[v]):
            if not alive_tri[ti]:
                continue
            t = tris[ti]
            for k in range(3):
                if t[k] == v:
                    t[k] = u
            if t[0] == t[1] or t[1] == t[2] or t[2] == t[0]:
                alive_tri[ti] = False
                cur_tris -= 1
                for x in t:
                    v_tris[x].discard(ti)
            else:
                v_tris[u].add(ti)
        v_tris[v].clear()

        neighbors = set()
        for ti in v_tris[u]:
            if alive_tri[ti]:
                for x in tris[ti]:
                    if x != u and alive_v[x]:
                        neighbors.add(x)
        for nb in neighbors:
            a, b = (u, nb) if u < nb else (nb, u)
            c_val, bp = edge_cost(a, b)
            heapq.heappush(heap, (c_val, a, b, v_ver[a], v_ver[b], bp[0], bp[1], bp[2]))

    remap = {}
    surv_pos, surv_nrm, surv_cav = [], [], ([] if cav is not None else None)
    new_tris = []
    for ti, t in enumerate(tris):
        if not alive_tri[ti]:
            continue
        out_t = []
        for vi in t:
            if vi not in remap:
                remap[vi] = len(surv_pos)
                surv_pos.append(pos[vi])
                surv_nrm.append(nrm[vi])
                if surv_cav is not None:
                    surv_cav.append(cav[vi])
            out_t.append(remap[vi])
        new_tris.append(out_t)

    sp = np.asarray(surv_pos, dtype=np.float64)
    sn = transfer_exact_normals(sp, np.asarray(surv_nrm, dtype=np.float64), orig_pos, orig_nrm)
    new_verts = [
        [
            round(float(sp[i, 0]), 4), round(float(sp[i, 1]), 4), round(float(sp[i, 2]), 4),
            round(float(sn[i, 0]), 4), round(float(sn[i, 1]), 4), round(float(sn[i, 2]), 4),
        ]
        for i in range(len(sp))
    ]
    out = {"vertices": new_verts, "triangles": new_tris, "shade": batch["shade"]}
    if batch.get("matte"):
        out["matte"] = True
    if surv_cav is not None:
        out["cavity"] = [round(float(c), 4) for c in surv_cav]
    return out


def decimate_group(batches, total_budget):
    merged = merge_same_material(batches)
    areas = [batch_surface_area(b) for b in merged]
    total_area = sum(areas) or 1.0
    result = []
    for b, area in zip(merged, areas):
        min_t = min(len(b["triangles"]), 30 if b["shade"] <= 0.2 else 20)
        alloc = max(min_t, int(round(total_budget * (area / total_area))))
        result.append(decimate_batch(b, alloc))
    return result


def main():
    g_max = load_geom(ROOT / "plugin/artwork/AirPodsMaxMesh.js")
    g_pro = load_geom(ROOT / "plugin/artwork/AirPodsMesh.js")

    max_budget = 900
    bud_budget = 450
    group_areas = {k: sum(batch_surface_area(b) for b in g_max[k]) for k in ("band", "left", "right")}
    tot_max_area = sum(group_areas.values())
    max_lod = {
        "pivots": g_max["pivots"],
        "band": decimate_group(g_max["band"], int(round(max_budget * group_areas["band"] / tot_max_area))),
        "left": decimate_group(g_max["left"], int(round(max_budget * group_areas["left"] / tot_max_area))),
        "right": decimate_group(g_max["right"], int(round(max_budget * group_areas["right"] / tot_max_area))),
    }
    pro_lod = {
        "bud": decimate_group(g_pro["bud"], bud_budget),
        "dock": g_pro["dock"],
        "dockAngle": g_pro["dockAngle"],
    }

    mv = sum(len(b["vertices"]) for k in ("band", "left", "right") for b in max_lod[k])
    mt = sum(len(b["triangles"]) for k in ("band", "left", "right") for b in max_lod[k])
    mb = sum(len(max_lod[k]) for k in ("band", "left", "right"))
    pv = sum(len(b["vertices"]) for b in pro_lod["bud"])
    pt = sum(len(b["triangles"]) for b in pro_lod["bud"])
    pb = len(pro_lod["bud"])

    out_path = ROOT / "plugin/artwork/NotificationMesh.js"
    js = (
        ".pragma library\n"
        "var _cache = Object.create(null), _keys = [], _MAX_CACHE = 192;\n"
        "function getCached(key) { return _cache[key] || null; }\n"
        "function putCached(key, frame) {\n"
        "  if (!_cache[key]) {\n"
        "    if (_keys.length >= _MAX_CACHE) delete _cache[_keys.shift()];\n"
        "    _keys.push(key);\n"
        "  }\n"
        "  _cache[key] = frame;\n"
        "  return frame;\n"
        "}\n"
        "function clearCache() { _cache = Object.create(null); _keys = []; }\n"
        f"var max = {json.dumps(max_lod, separators=(',', ':'))};\n"
        f"var pro = {json.dumps(pro_lod, separators=(',', ':'))};\n"
    )
    out_path.write_text(js)
    print(f"Wrote {out_path.relative_to(ROOT)}: {len(js)/1024:.1f} KB")
    print(f"  Max: {mb} batches, {mv} verts, {mt} tris")
    print(f"  Pro (1 bud): {pb} batches, {pv} verts, {pt} tris (2 buds: {2*pt} tris)")


if __name__ == "__main__":
    main()
