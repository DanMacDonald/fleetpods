#!/usr/bin/env python3
"""Rebuild the device alpha masks with Python 3 and rsvg-convert."""
import math, subprocess
from pathlib import Path

DEST, PAD, SCALE, PITCH, REACH, ALPHA = Path(__file__).resolve().parent, 15, 4, 12 * 128 / 633, 13, 0.86
def raster(name, w, h, shapes):
    svg = f'<svg xmlns="http://www.w3.org/2000/svg" width="{w * SCALE}" height="{h * SCALE}" viewBox="{-PAD} {-PAD} {w} {h}">{shapes}</svg>'
    subprocess.run(['rsvg-convert', '-o', str(DEST / name)], input=svg.encode(), check=True)

for kind, w, h, r in [('phone', 20, 32.5, 5), ('laptop', 35, 22.5, 2.5)]:
    sw, sh = (w, h) if kind == 'phone' else (30, 17.5)
    out = f'<rect x="{(w - sw) / 2}" y="0" width="{sw}" height="{sh}" rx="{r}"'
    surf, strokes = out + ' fill="white"/>', out + ' fill="none" stroke="white" stroke-width="1.5"/>'
    if kind == 'phone': strokes += '<path d="M 8.125 3.125 H 11.875" stroke="white" stroke-width="1.25" stroke-linecap="round"/>'
    else: base = '<path d="M 0 20 H 35 L 32.5 22.5 H 2.5 Z" fill="white"/>'; surf += base; strokes += base
    hw, hh, fall = w / 2 + REACH, h / 2 + REACH, (2.4 if kind == 'phone' else 2)
    rows, cols, dots = math.ceil(hh / PITCH), math.ceil(hw / PITCH), []
    for row in range(-rows, rows + 1):
        for col in range(-cols, cols + 1):
            x, y = w / 2 + col * PITCH, h / 2 + row * PITCH
            d = math.hypot((x - w / 2) / hw, (y - h / 2) / hh)
            if d < 1: s = min(1, (1 - d) * fall); dots.append(f'<circle cx="{x:.3f}" cy="{y:.3f}" r="{0.22 + 0.85 * s:.3f}" fill="white" opacity="{ALPHA * s:.3f}"/>')
    cw, ch = w + PAD * 2, h + PAD * 2
    raster(f'{kind}-screen.png', cw, ch, surf); raster(f'{kind}-unselected.png', cw, ch, strokes); raster(f'{kind}-selected.png', cw, ch, ''.join(dots))
