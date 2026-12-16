#!/usr/bin/env python3
"""Writes crates/vmm/src/icons.rs: the Hesperides icons Proteus draws, as polylines on a 24-unit grid.

The SVG markup below is copied from the Hesperides design system (tooling/icons.py, 1.2), so this
runs without it. Needs fontTools (`pip install fonttools`) for its path parser; the output is
committed, so building Proteus does not.

    python3 scripts/gen-icons.py
"""
import math
import os
import re

from fontTools.pens.basePen import BasePen
from fontTools.svgLib.path import parse_path

SVG = {
    'arrow-left': '<path d="M21 12H4M9 7l-5 5 5 5"/>',
    'home': '<path d="M3.5 11L12 4l8.5 7M6 9v11h12V9M10 20v-5.5h4V20"/>',
    'recents': '<path d="M5 8h14v12H5zM8 5h8"/>',
    'power': '<path d="M12 3v8M7 6.5a7 7 0 1 0 10 0"/>',
    'volume-up': '<path d="M3.5 9H7l5-4v14l-5-4H3.5zM18 9v6M15 12h6"/>',
    'volume-down': '<path d="M3.5 9H7l5-4v14l-5-4H3.5zM15 12h6"/>',
    'rotate-left': '<path d="M4 4v5h5M4.6 9a8 8 0 1 1 1.7 8.6"/>',
    'rotate-right': '<path d="M20 4v5h-5M19.4 9a8 8 0 1 0-1.7 8.6"/>',
    'camera': '<path d="M3 7.5h4l2-3h6l2 3h4V20H3z"/><circle cx="12" cy="13.5" r="3.75"/>',
    'clipboard': '<path d="M8 5.5H5V21h14V5.5h-3M9 3.5h6v4H9zM8.5 12h7M8.5 15.5h5"/>',
    'keyboard': '<path d="M2.5 6h19v12h-19zM6 10h1M10 10h1M14 10h1M17.5 10h1M7 14h10"/>',
    'grid': '<path d="M4 4h6.5v6.5H4zM13.5 4H20v6.5h-6.5zM4 13.5h6.5V20H4zM13.5 13.5H20V20h-6.5z"/>',
    'pin': '<path d="M12 21s-6.5-6-6.5-11a6.5 6.5 0 0 1 13 0c0 5-6.5 11-6.5 11z"/><circle cx="12" cy="10" r="2.3"/>',
    'gyroscope': '<circle cx="12" cy="12" r="8.5"/><ellipse cx="12" cy="12" rx="8.5" ry="3.5"/><path d="M12 3.5v17"/>',
    'play': '<path d="M7.5 5v14l11-7z"/>',
    'key': '<circle cx="7.5" cy="12" r="4"/><path d="M11.5 12h9M17 12v3.5M20.5 12v2.5"/>',
    'image': '<path d="M3.5 4.5h17v15h-17zM3.5 16l5-5 4 4 2.5-2.5 5.5 5.5"/><circle cx="15.5" cy="9" r="1.5"/>',
    'sliders': '<path d="M3.5 7h9.5M17 7h3.5M3.5 17h3.5M11 17h9.5"/><circle cx="15" cy="7" r="2"/><circle cx="9" cy="17" r="2"/>',
    'chevron-left': '<path d="M14.5 5.5L8 12l6.5 6.5"/>',
    'chevron-right': '<path d="M9.5 5.5l6.5 6.5-6.5 6.5"/>',
    'phone': '<path d="M7 2.5h10v19H7zM10.5 5h3M11 18.5h2"/>',
    'temple': '<path d="M3 9l9-5 9 5zM3.5 9h17M6 11v7M10 11v7M14 11v7M18 11v7M4 18.5h16M3 20.5h18"/>',
    'folder': '<path d="M3 6h6l2 2.5h10V19H3z"/>',
    'cpu': '<path d="M6.5 6.5h11v11h-11zM9.5 9.5h5v5h-5zM9.5 3.5v3M14.5 3.5v3M9.5 17.5v3M14.5 17.5v3M3.5 9.5h3M3.5 14.5h3M17.5 9.5h3M17.5 14.5h3"/>',
    'gamepad': '<path d="M7 7h10a4.5 4.5 0 0 1 4.5 4.5v1a4.5 4.5 0 0 1-8 2.8h-3a4.5 4.5 0 0 1-8-2.8v-1A4.5 4.5 0 0 1 7 7zM7.5 10v4M5.5 12h4"/><circle cx="16" cy="11" r="1" fill="currentColor" stroke="none"/><circle cx="18" cy="13" r="1" fill="currentColor" stroke="none"/>',
    'globe': '<circle cx="12" cy="12" r="8.5"/><ellipse cx="12" cy="12" rx="3.6" ry="8.5"/><path d="M3.5 12h17M4.7 7.75h14.6M4.7 16.25h14.6"/>',
    'list': '<path d="M9 6h11.5M9 12h11.5M9 18h11.5"/><path d="M4.75 5l1 1-1 1-1-1zM4.75 11l1 1-1 1-1-1zM4.75 17l1 1-1 1-1-1z" fill="currentColor" stroke="none"/>',
    'plus': '<path d="M12 4v16M4 12h16"/>',
    'more': '<circle cx="5.5" cy="12" r="1.1" fill="currentColor" stroke="none"/><circle cx="12" cy="12" r="1.1" fill="currentColor" stroke="none"/><circle cx="18.5" cy="12" r="1.1" fill="currentColor" stroke="none"/>',
    'info': '<circle cx="12" cy="12" r="8.5"/><path d="M12 10.5v6"/><circle cx="12" cy="7.6" r="0.95" fill="currentColor" stroke="none"/>',
    'refresh': '<path d="M20 12a8 8 0 1 1-2.34-5.66M20 3.5v4.75h-4.75"/>',
    'arch': '<path d="M5 21V10a7 7 0 0 1 14 0v11M3 21h18"/><circle cx="12" cy="10" r="1.5"/>',
}

# Points per curve when flattening: enough that a 24 px icon shows no facets.
CURVE_STEPS = 8
# Points around an ellipse drawn as a polyline.
RING_STEPS = 32


class Flatten(BasePen):
    """Collects each subpath as a list of points, curves cut into straight runs."""

    def __init__(self):
        super().__init__(None)
        self.lines, self.cur = [], []

    def _moveTo(self, p):
        self._flush()
        self.cur = [p]

    def _lineTo(self, p):
        self.cur.append(p)

    def _curveToOne(self, p1, p2, p3):
        p0 = self.cur[-1]
        for i in range(1, CURVE_STEPS + 1):
            t = i / CURVE_STEPS
            u = 1 - t
            self.cur.append(tuple(u ** 3 * a + 3 * u * u * t * b + 3 * u * t * t * c + t ** 3 * d
                                  for a, b, c, d in zip(p0, p1, p2, p3)))

    def _closePath(self):
        if self.cur and self.cur[0] != self.cur[-1]:
            self.cur.append(self.cur[0])
        self._flush()

    def _endPath(self):
        self._flush()

    def _flush(self):
        if len(self.cur) > 1:
            self.lines.append(self.cur)
        self.cur = []


def attrs(tag):
    return dict(re.findall(r'([a-z-]+)="([^"]*)"', tag))


def parts(markup):
    """(kind, data) per element: ('line', points), ('ring', (cx, cy, r)) or ('dot', (cx, cy, r))."""
    out = []
    for tag in re.findall(r'<(?:path|circle|ellipse)[^>]*>', markup):
        a = attrs(tag)
        if tag.startswith('<path'):
            pen = Flatten()
            parse_path(a['d'], pen)
            pen._flush()
            out += [('line', line) for line in pen.lines]
        elif tag.startswith('<circle'):
            kind = 'dot' if a.get('fill') == 'currentColor' else 'ring'
            out.append((kind, (float(a['cx']), float(a['cy']), float(a['r']))))
        else:  # an ellipse, possibly turned
            cx, cy, rx, ry = (float(a[k]) for k in ('cx', 'cy', 'rx', 'ry'))
            turn = re.match(r'rotate\(([-\d.]+)', a.get('transform', 'rotate(0'))
            turn = math.radians(float(turn.group(1)))
            pts = []
            for i in range(RING_STEPS + 1):
                t = 2 * math.pi * i / RING_STEPS
                x, y = rx * math.cos(t), ry * math.sin(t)
                pts.append((cx + x * math.cos(turn) - y * math.sin(turn),
                            cy + x * math.sin(turn) + y * math.cos(turn)))
            out.append(('line', pts))
    return out


def num(v):
    s = f'{v:.2f}'.rstrip('0').rstrip('.')
    s = '0' if s in ('-0', '') else s
    return s if '.' in s else s + '.0'


def rust(name, markup):
    items = []
    for kind, data in parts(markup):
        if kind == 'line':
            items.append('Part::Line(&[' + ', '.join(f'[{num(x)}, {num(y)}]' for x, y in data) + '])')
        else:
            cx, cy, r = data
            variant = 'Dot' if kind == 'dot' else 'Ring'
            items.append(f'Part::{variant} {{ center: [{num(cx)}, {num(cy)}], radius: {num(r)} }}')
    const = name.upper().replace('-', '_')
    return f'pub const {const}: Icon = &[\n' + ''.join(f'    {i},\n' for i in items) + '];\n'


VARIANTS = {
    'line': "    /// A run of straight segments; a closed shape ends where it began.\n    Line(&'static [[f32; 2]]),\n",
    'ring': "    /// A stroked circle.\n    Ring { center: [f32; 2], radius: f32 },\n",
    'dot': "    /// A filled dot.\n    Dot { center: [f32; 2], radius: f32 },\n",
}


def header(kinds):
    """The module's head, with only the kinds of part these icons use."""
    return ("//! The Hesperides icons Proteus draws: strokes on a 24-unit grid, painted by `style::icon`.\n"
            "//! Generated by `scripts/gen-icons.py` from the design system's drawings. Do not edit by hand.\n"
            "// Coordinates, not constants: a point may land near pi.\n#![allow(clippy::approx_constant)]\n\n"
            "/// One stroke or mark of an icon, in grid units (0 to 24, y down).\npub enum Part {\n"
            + ''.join(VARIANTS[k] for k in VARIANTS if k in kinds)
            + "}\n\npub type Icon = &'static [Part];\n\n")

if __name__ == '__main__':
    here = os.path.dirname(os.path.abspath(__file__))
    path = os.path.normpath(os.path.join(here, '..', 'crates', 'vmm', 'src', 'icons.rs'))
    kinds = {kind for m in SVG.values() for kind, _ in parts(m)}
    open(path, 'w').write(header(kinds) + '\n'.join(rust(n, m) for n, m in SVG.items()))
    print(len(SVG), 'icons ->', path)
