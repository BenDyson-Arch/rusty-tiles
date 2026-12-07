#!/usr/bin/env python3
"""Synthetic surveyed terrain for the quick coarse mode (`mesh --coarseMode quick`): the public
reproducer of the large-scan defects that make ideal coarse builds omit cells, small enough
for library tests.

An fBm terrain over a W x W metre square, delivered as a grid of survey patches, each its own
primitive and unwelded from its neighbours, with the defects large survey merges carry:

- seams: patch borders duplicate their positions; some neighbours differ in resolution
  (T-junctions) and some are offset vertically by mm to cm;
- overlaps (a patch past its +x/+y border) and cuts (a straight gap along -x/-y);
- a ragged survey boundary and fractal holes;
- curtains: vertical wall strips hanging from terrain grid lines (non-manifold edges);
- folds: strips displaced horizontally so the surface overhangs;
- twins: a fraction of faces repeated with the reverse winding, in contiguous regions.

Standard library only, the same bytes on every platform (Python 3.12+): IEEE arithmetic,
floor, hypot and fmod, and a SplitMix64 stream for the random choices. It ports the numpy
generator used for the coarse-rework measurements (same construction, its own random stream).

usage: terrain.py OUT.glb [--cells N] [--patches P] [--size W] [--seed S] [--twins F] ...
       terrain.py --fixtures-only     write fixtures/ (the test corpus)
"""
import argparse
import json
import math
import os
import struct

MASK = (1 << 64) - 1


class Stream:
    """SplitMix64."""

    def __init__(self, seed):
        self.state = seed & MASK

    def next(self):
        self.state = (self.state + 0x9E3779B97F4A7C15) & MASK
        z = self.state
        z = ((z ^ (z >> 30)) * 0xBF58476D1CE4E5B9) & MASK
        z = ((z ^ (z >> 27)) * 0x94D049BB133111EB) & MASK
        return z ^ (z >> 31)

    def random(self):
        return (self.next() >> 11) / float(1 << 53)

    def integers(self, lo, hi):
        """An integer in [lo, hi)."""
        return lo + self.next() % (hi - lo)

    def choice(self, values):
        return values[self.next() % len(values)]


def fbm(x, y, octaves, seed, freq):
    """Value-noise fBm on a hashed lattice."""
    total, amp = 0.0, 1.0
    for o in range(octaves):
        f = freq * 2.0 ** o
        xs, ys = x * f, y * f
        x0, y0 = math.floor(xs), math.floor(ys)
        tx, ty = xs - x0, ys - y0
        tx, ty = tx * tx * (3 - 2 * tx), ty * ty * (3 - 2 * ty)
        s = (seed + o * 1013) * 2147483647

        def h(i, j):
            v = (i * 374761393 + j * 668265263 + s) & 0xFFFFFFFF
            v = (v ^ (v >> 13)) * 1274126177 & 0xFFFFFFFF
            return (v & 0xFFFF) / 32767.5 - 1.0
        a, b = h(x0, y0), h(x0 + 1, y0)
        c, d = h(x0, y0 + 1), h(x0 + 1, y0 + 1)
        total += amp * ((a * (1 - tx) + b * tx) * (1 - ty) + (c * (1 - tx) + d * tx) * ty)
        amp *= 0.5
    return total


def height(x, y, seed):
    base = 60.0 * fbm(x, y, 8, seed, 1 / 900.0)
    ridges = 25.0 * abs(fbm(x, y, 5, seed + 7, 1 / 300.0))
    # Terraces: steep steps (cliff bands) where a slow field crosses levels.
    t = fbm(x, y, 3, seed + 11, 1 / 500.0) * 4.0
    return base + ridges + 6.0 * math.floor(t * 2.0) / 2.0


def wave(t):
    """A triangle wave in [-1, 1] of period 2 (exact on every platform, unlike sin)."""
    return 2.0 * abs(math.fmod(abs(t), 2.0) - 1.0) - 1.0


class Writer:
    """One GLB of many primitives, POSITION float32 and uint32 indices."""

    def __init__(self):
        self.bin = bytearray()
        self.views, self.accessors, self.prims = [], [], []

    def _view(self, data, target):
        self.bin.extend(b'\0' * (-len(self.bin) % 4))
        self.views.append(dict(buffer=0, byteOffset=len(self.bin), byteLength=len(data), target=target))
        self.bin.extend(data)
        return len(self.views) - 1

    def add(self, pos, tri):
        if not tri:
            return
        packed = struct.pack('<%df' % (3 * len(pos)), *[c for p in pos for c in p])
        f32 = [struct.unpack_from('<3f', packed, 12 * i) for i in range(len(pos))]
        pv = self._view(packed, 34962)
        self.accessors.append(dict(bufferView=pv, componentType=5126, count=len(pos), type='VEC3',
                                   min=[min(p[k] for p in f32) for k in range(3)],
                                   max=[max(p[k] for p in f32) for k in range(3)]))
        iv = self._view(struct.pack('<%dI' % (3 * len(tri)), *[v for t in tri for v in t]), 34963)
        self.accessors.append(dict(bufferView=iv, componentType=5125, count=3 * len(tri), type='SCALAR'))
        self.prims.append(dict(attributes=dict(POSITION=len(self.accessors) - 2),
                               indices=len(self.accessors) - 1, material=0))

    def write(self, path):
        doc = dict(asset=dict(version='2.0', generator='terrain.py'), scene=0,
                   scenes=[dict(nodes=[0])], nodes=[dict(mesh=0)], meshes=[dict(primitives=self.prims)],
                   materials=[dict(pbrMetallicRoughness=dict(baseColorFactor=[0.6, 0.55, 0.5, 1],
                                                             metallicFactor=0, roughnessFactor=1))],
                   buffers=[dict(byteLength=len(self.bin))], bufferViews=self.views,
                   accessors=self.accessors)
        js = json.dumps(doc, separators=(',', ':')).encode()
        js += b' ' * (-len(js) % 4)
        self.bin.extend(b'\0' * (-len(self.bin) % 4))
        with open(path, 'wb') as f:
            f.write(struct.pack('<III', 0x46546C67, 2, 12 + 8 + len(js) + 8 + len(self.bin)))
            f.write(struct.pack('<II', len(js), 0x4E4F534A))
            f.write(js)
            f.write(struct.pack('<II', len(self.bin), 0x004E4942))
            f.write(self.bin)


def generate(a):
    rng = Stream(a.seed)
    w = Writer()
    P, N, W = a.patches, a.cells, a.size
    per = N // P
    stats = dict(patches=0, curtains=0, triangles=0, twins=0)
    for pi in range(P):
        for pj in range(P):
            # Resolution: most patches at 1x, some at 2x or 0.5x (T-junction seams).
            res = rng.choice([1.0, 1.0, 1.0, 2.0, 0.5])
            n = max(4, int(per * res))
            h = W / P / n
            x0, y0 = pi * W / P, pj * W / P
            # Overlap past the +x / +y border; cut back from the -x / -y border.
            ox = rng.integers(2, 6) if rng.random() < 0.3 else 0
            oy = rng.integers(2, 6) if rng.random() < 0.3 else 0
            cx = rng.integers(1, 3) if rng.random() < 0.2 else 0
            cy = rng.integers(1, 3) if rng.random() < 0.2 else 0
            nx, ny = n + ox - cx, n + oy - cy
            xs = [x0 + (cx + i) * h for i in range(nx + 1)]
            ys = [y0 + (cy + j) * h for j in range(ny + 1)]
            lift = rng.choice([0.0, 0.0, 0.003, 0.02])
            fold = rng.random() < 0.25
            pos = []
            for x in xs:
                for y in ys:
                    z = height(x, y, a.seed) + lift
                    xd = x
                    if fold and fbm(x, y, 3, a.seed + 31, 1 / 200.0) > 0.35:
                        xd = x + 3.0 * h + 2.0 * wave(y / 17.0)
                    pos.append((xd, z, -y))  # glTF Y up
            # Kept cells: inside the ragged boundary, outside the holes; twin field.
            tri, twins = [], []
            for i in range(nx):
                for j in range(ny):
                    mx, my = (xs[i] + xs[i + 1]) / 2, (ys[j] + ys[j + 1]) / 2
                    r = math.hypot(mx - W / 2, my - W / 2) / (W / 2)
                    if r >= 0.92 + 0.12 * fbm(mx, my, 6, a.seed + 3, 1 / a.edge_scale):
                        continue
                    if fbm(mx, my, 5, a.seed + 5, 1 / a.hole_scale) > a.hole_level:
                        continue
                    v = i * (ny + 1) + j
                    p, q, c, d = v, v + 1, v + ny + 1, v + ny + 2
                    # Alternate the diagonal by parity.
                    pair = [(p, c, q), (q, c, d)] if (i + j) & 1 else [(p, c, d), (p, d, q)]
                    tri.extend(pair)
                    twins.append((fbm(mx, my, 4, a.seed + 41, 1 / 40.0), pair))
            if not tri:
                continue
            if a.twins > 0:
                # Two-sided regions: cells whose field lies in the top `twins` fraction.
                ranked = sorted(f for f, _ in twins)
                cut = ranked[min(len(ranked) - 1, int(len(ranked) * (1.0 - a.twins)))]
                for f, pair in twins:
                    if f > cut:
                        tri.extend((t[0], t[2], t[1]) for t in pair)
                        stats['twins'] += 2
            # Curtains: vertical strips hanging from grid lines (non-manifold edges).
            for _ in range(rng.integers(0, a.curtains) if a.curtains > 0 else 0):
                i = rng.integers(1, nx)
                j0 = rng.integers(0, max(1, ny - 8))
                j1 = min(ny, j0 + rng.integers(8, max(9, ny // 2)))
                depth = 2.0 + 6.0 * rng.random()
                top = [i * (ny + 1) + j for j in range(j0, j1 + 1)]
                bottom = []
                for v in top:
                    x, z, y = pos[v]
                    bottom.append(len(pos))
                    pos.append((x, z - depth, y))
                for k in range(len(top) - 1):
                    tri.append((top[k], bottom[k], top[k + 1]))
                    tri.append((top[k + 1], bottom[k], bottom[k + 1]))
                stats['curtains'] += 1
            # Compact to the used vertices, in first-use order.
            remap, used = {}, []
            for t in tri:
                for v in t:
                    if v not in remap:
                        remap[v] = len(used)
                        used.append(pos[v])
            w.add(used, [tuple(remap[v] for v in t) for t in tri])
            stats['patches'] += 1
            stats['triangles'] += len(tri)
    return w, stats


def parser():
    ap = argparse.ArgumentParser()
    ap.add_argument('out', nargs='?')
    ap.add_argument('--fixtures-only', action='store_true')
    ap.add_argument('--cells', type=int, default=128, help='grid cells per side')
    ap.add_argument('--patches', type=int, default=4, help='survey patches per side')
    ap.add_argument('--size', type=float, default=512.0, help='square side, metres')
    ap.add_argument('--seed', type=int, default=420)
    ap.add_argument('--hole-scale', type=float, default=30.0)
    ap.add_argument('--hole-level', type=float, default=0.4)
    ap.add_argument('--edge-scale', type=float, default=60.0)
    ap.add_argument('--curtains', type=int, default=4, help='curtains per patch, at most (exclusive)')
    ap.add_argument('--twins', type=float, default=0.07)
    return ap


# The test corpus: (file, arguments).
FIXTURES = [
    ('terrain-small.glb', []),
]


def main():
    ap = parser()
    a = ap.parse_args()
    if a.fixtures_only:
        here = os.path.dirname(os.path.abspath(__file__))
        os.makedirs(os.path.join(here, 'fixtures'), exist_ok=True)
        for name, args in FIXTURES:
            w, stats = generate(ap.parse_args(args))
            w.write(os.path.join(here, 'fixtures', name))
            print(json.dumps(dict(out=name, **stats)))
        return
    if not a.out:
        ap.error('OUT.glb or --fixtures-only')
    w, stats = generate(a)
    w.write(a.out)
    print(json.dumps(dict(out=a.out, **stats, bytes=len(w.bin))))


if __name__ == '__main__':
    main()
