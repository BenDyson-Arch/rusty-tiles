#!/usr/bin/env python3
"""D11 scalable-border controls: native and oracle verdicts on named mutants.

A literal flat fixture (no producer imports): cell A is x in [0, 4], cell B x in
[4, 8], z in [0, 4], each split into two leaves at z = 2 on a unit grid. Their
shared source arc P0..P4 runs along x = 4 with P2 moved off it, so contracting
the arc to P0-P4 displaces only P2. The audit sidecar is written honestly by hand
from the fixture; each mutant then changes geometry, tree or one sidecar claim.
With ``--binary`` a smooth sheet is also baked by the real producer: its
contracted borders must pass both validators unchanged.
"""
import argparse
import copy
import hashlib
import json
import math
from pathlib import Path
import struct
import subprocess
import sys

from controls import refinable

MATERIAL = {'pbrMetallicRoughness': {'baseColorFactor': [0.5, 0.5, 0.5, 1], 'metallicFactor': 0}}
EXTENT = 8.0


def f32(v):
    return struct.unpack('<f', struct.pack('<f', v))[0]


SHIFT = 0.0  # a rigid glTF-y translation of the whole fixture (review r1 finding 7)


def point(x, y, z):
    return (f32(x), f32(y + SHIFT), f32(z))


def key(p):
    return [0 if v == 0 else struct.unpack('<I', struct.pack('<f', v))[0] for v in p]


def scale(depth):
    return EXTENT / 1024. * 2.0 ** -depth


def oriented(face):
    """Every fixture face faces +y (glTF), so border directions are consistent."""
    a, b, c = face
    ny = (b[2] - a[2]) * (c[0] - a[0]) - (b[0] - a[0]) * (c[2] - a[2])
    return face if ny > 0 else (a, c, b)


def glb(faces, ids, *, leaf, step=None):
    """One primitive; source_primitive (and leaf source_triangle) identity tables. With
    `step`, positions are signed-short grid codes under a node scale (KHR_mesh_quantization)."""
    binary = bytearray()
    views, accessors = [], []

    def accessor(data, component, shape, count, **extra):
        while len(binary) % 8:
            binary.append(0)
        views.append(dict(buffer=0, byteOffset=len(binary), byteLength=len(data)))
        binary.extend(data)
        accessors.append(dict(bufferView=len(views) - 1, componentType=component, type=shape, count=count, **extra))
        return len(accessors) - 1

    corners = [p for f in faces for p in f]
    if step:
        codes = [tuple(round(v / step) for v in p) for p in corners]
        assert all(c * step == v for p, q in zip(corners, codes) for v, c in zip(p, q)), 'corner off the grid'
        position = accessor(b''.join(struct.pack('<hhhxx', *c) for c in codes), 5122, 'VEC3', len(codes),
                            min=[min(c[k] for c in codes) for k in range(3)],
                            max=[max(c[k] for c in codes) for k in range(3)])
        views[accessors[position]['bufferView']]['byteStride'] = 8
    else:
        position = accessor(b''.join(struct.pack('<3f', *p) for p in corners), 5126, 'VEC3', len(corners),
                            min=[min(p[k] for p in corners) for k in range(3)],
                            max=[max(p[k] for p in corners) for k in range(3)])
    attributes, sets, classes, tables = {'POSITION': position}, [], {}, []
    labels = ['source_primitive', 'source_triangle'] if leaf else ['source_primitive']
    for si, label in enumerate(labels):
        rows = [0] if si == 0 else list(range(len(faces)))
        per_vertex = [0.0] * len(corners) if si == 0 else [float(i) for i in range(len(faces)) for _ in range(3)]
        attributes[f'_FEATURE_ID_{si}'] = accessor(struct.pack('<' + 'f' * len(per_vertex), *per_vertex),
                                                   5126, 'SCALAR', len(per_vertex))
        columns = dict(node_index=[0] * len(rows), mesh_index=[0] * len(rows), primitive_index=[0] * len(rows),
                       expanded_ordinal=[0] * len(rows), material_index=[0] * len(rows))
        if si:
            columns.update(triangle_index=[ids[i][0] for i in rows],
                           **{f'vertex_{k}': [ids[i][1][k] for i in rows] for k in range(3)})
        schema, props = {}, {}
        for name, values in columns.items():
            wide = name in ('expanded_ordinal', 'triangle_index', 'vertex_0', 'vertex_1', 'vertex_2')
            data = struct.pack('<' + ('Q' if wide else 'I') * len(values), *values)
            schema[name] = dict(type='SCALAR', componentType='UINT64' if wide else 'UINT32', required=True)
            while len(binary) % 8:
                binary.append(0)
            views.append(dict(buffer=0, byteOffset=len(binary), byteLength=len(data)))
            binary.extend(data)
            props[name] = dict(values=len(views) - 1)
        classes[label] = dict(properties=schema)
        tables.append(dict(count=len(rows), **{'class': label}, properties=props))
        sets.append(dict(featureCount=len(rows), attribute=si, propertyTable=si, label=label))
    indices = accessor(struct.pack('<' + 'I' * len(corners), *range(len(corners))), 5125, 'SCALAR', len(corners))
    doc = dict(asset={'version': '2.0'}, scene=0, scenes=[{'nodes': [0]}], nodes=[{'mesh': 0}],
               meshes=[{'primitives': [dict(attributes=attributes, indices=indices, material=0,
                                            extensions={'EXT_mesh_features': {'featureIds': sets}})]}],
               materials=[MATERIAL], buffers=[{'byteLength': len(binary)}], bufferViews=views, accessors=accessors,
               extensionsUsed=['EXT_mesh_features', 'EXT_structural_metadata'],
               extensions={'EXT_structural_metadata': {'schema': {'classes': classes}, 'propertyTables': tables}})
    if step:
        doc['nodes'] = [{'mesh': 0, 'scale': [step] * 3}]
        doc['extensionsUsed'].append('KHR_mesh_quantization')
        doc['extensionsRequired'] = ['KHR_mesh_quantization']
    data = json.dumps(doc, separators=(',', ':')).encode()
    data += b' ' * (-len(data) % 4)
    binary += b'\0' * (-len(binary) % 4)
    return (b'glTF' + struct.pack('<III', 2, 28 + len(data) + len(binary), len(data)) + b'JSON' + data +
            struct.pack('<I', len(binary)) + b'BIN\0' + binary)


class Fixture:
    """Leaves, coarse payloads, tree and an honest sidecar for one variant."""

    def __init__(self, offset=0.0001):
        self.P = [point(4, 0, z) for z in range(5)]
        self.P[2] = point(4 + offset, 0, 2)
        self.extra = {}            # leaf name -> additional source faces
        self.hole = {}             # leaf name -> set of removed quads (i, j)
        self.annulus = None        # (leaf, quad, inner side)

    def vertex(self, i, j):
        return self.P[j] if i == 4 else point(i, 0, j)

    def quads(self, x0, x1, z0, z1):
        return [(i, j) for i in range(x0, x1) for j in range(z0, z1)]

    def quad_faces(self, i, j):
        v = self.vertex
        return [oriented((v(i, j), v(i, j + 1), v(i + 1, j))), oriented((v(i + 1, j), v(i, j + 1), v(i + 1, j + 1)))]

    def leaf_faces(self, name):
        x0, x1 = (0, 4) if name[0] == 'A' else (4, 8)
        z0, z1 = (0, 2) if name[1] == '0' else (2, 4)
        faces = []
        for q in self.quads(x0, x1, z0, z1):
            if q in self.hole.get(name, ()):
                continue
            if self.annulus and self.annulus[0] == name and self.annulus[1] == q:
                faces += self.ring(*q, self.annulus[2])
                continue
            faces += self.quad_faces(*q)
        return faces + self.extra.get(name, [])

    def ring(self, i, j, side):
        outer = [point(i, 0, j), point(i + 1, 0, j), point(i + 1, 0, j + 1), point(i, 0, j + 1)]
        c, h = (i + .5, j + .5), side / 2
        inner = [point(c[0] - h, 0, c[1] - h), point(c[0] + h, 0, c[1] - h),
                 point(c[0] + h, 0, c[1] + h), point(c[0] - h, 0, c[1] + h)]
        faces = []
        for k in range(4):
            faces += [oriented((outer[k], outer[(k + 1) % 4], inner[k])),
                      oriented((inner[k], outer[(k + 1) % 4], inner[(k + 1) % 4]))]
        return faces

    def inner(self):
        i, j = self.annulus[1]
        c, h = (i + .5, j + .5), self.annulus[2] / 2
        return [point(c[0] - h, 0, c[1] - h), point(c[0] + h, 0, c[1] - h),
                point(c[0] + h, 0, c[1] + h), point(c[0] - h, 0, c[1] + h)]

    def coarse(self, cell, keep=(0, 1, 2, 3, 4), patch=(), drop=(), fan=False):
        """Coarse A or B: its leaves' faces, the border column kept at `keep`."""
        leaves = [cell + '0', cell + '1']
        faces = [f for name in leaves for f in self.leaf_faces(name) if f not in drop]
        if tuple(keep) != (0, 1, 2, 3, 4) or fan:
            # Replace the unit column beside the border by a fan over the kept arc.
            lo, hi = (3, 4.5) if cell == 'A' else (4, 5)
            faces = [f for f in faces if not all(lo <= p[0] <= hi for p in f)]
            outer = [point(3, 0, z) for z in range(5)] if cell == 'A' else [point(5, 0, z) for z in range(5)]
            ring = outer + [self.P[k] for k in sorted(keep, reverse=True)]
            centre = point(3.5 if cell == 'A' else 4.5, 0, 2)
            for a, b in zip(ring, ring[1:] + ring[:1]):
                faces.append(oriented((centre, a, b)))
        return faces + [oriented(f) for f in patch]


def identities(faces):
    """Source triangle rows: (triangle index, original vertex ids by position)."""
    return [(0, [0, 0, 0])] * len(faces)


class Case:
    def __init__(self, name, oracle=None, native=None, offset=0.0001):
        self.name, self.oracle, self.native = name, oracle, native
        self.fx = Fixture(offset)


def build(case):
    """Write the variant's tileset, payloads, source manifest and audit sidecar."""
    fx, name = case.fx, case.name
    sheet_g = scale(1)
    keep_a = keep_b = (0, 1, 2, 3, 4)
    keep_m = None
    g_a = g_b = sheet_g
    patch, drop_a = [], []
    topology_a = {}
    tree = 'siblings'
    if name in ('contracted', 'eps-above-e16', 'eps-below-displacement', 'missing-subarc', 'wrong-ordinals',
                'wrong-scale', 'depth-label-lie', 'lock-claim-contracted', 'unknown-payload', 'omission-unreported',
                'missing-chord', 'contracted-fold', 'overlap-with-reverse', 'coincident-twin'):
        keep_a = keep_b = (0, 4)
    if name == 'same-depth-gap':
        keep_a = (0, 4)
    # Border relief (A1) at a cap of 4: the noisy arc keeps 4 chords per cell at step 0
    # (above 85%); step 6 (E_1/16 x 64, past the per-axis corridor) leaves 2 (75%).
    relief_step = 0
    g_m, step_m, encoded = 0.002, None, None
    if name.startswith('relief'):
        keep_a = keep_b = (0, 2, 4)
        relief_step = {'relief-step-wrong': 7, 'relief-step-understated': 0}.get(name, 6)
        g_a = g_b = 0.03 if name == 'relief-unfloored' else 0.041
    if name.startswith('relief-chain'):
        # A and B are collapsed single-child chains built at depth 2 and published at 1:
        # the relief re-derivation rebuilds depth 2 (it triggers there, at step 7), and
        # the published chord's next member holds it too, so G covers 16 x eps.
        tree, encoded = 'chain', 2
        g_a = g_b = 0.07 if name == 'relief-chain-unfloored' else 0.17
    if name.startswith('mixed'):
        tree, keep_m = 'mixed', (0, 4)
        g_a, g_b = 0.004, 0.02
    grids = {}
    if name.startswith('chain-grid'):
        # Review 2 (N-1): A is a collapsed chain (published at 1, built at 2), B is not.
        # Their leaves are all delivered at depth 2, but A's lie at frozen depth 3 and are
        # quantized on its finer grid. P2's source is off both grids; every leaf delivers
        # it on B's coarser one. Grouped by delivered depth, P2 has two grids at its
        # minimum depth (oracleDomain); grouped by frozen depth, B's grid alone. The
        # unlabelled mutant declares no chain, so delivered depths stand.
        tree = 'chain-grid'
        grids = {'A0': 2.0 ** -9, 'A1': 2.0 ** -9, 'B0': 2.0 ** -8, 'B1': 2.0 ** -8}
    if name == 'mixed-relieved-finer':
        # Review 1 (P3-3): only the deeper chords are relieved; the coarser tiles keep
        # every point (unrelieved). Their gap is bounded by E_1/8 (steps fall by one per
        # level at most), not by G/8: 0.001 lies between the two.
        tree, keep_m, step_m = 'mixed-deep', (0, 4), 4
        g_a = g_b = 0.012
        g_m = 0.009
    if name == 'mixed-within':
        # A valid mixed depth: A's leaves lie below A' (depth 2), which contracts
        # exactly like its cousin M, so no leaf is as shallow as M.
        tree, g_a, g_b = 'mixed-deep', sheet_g, sheet_g
        keep_a = keep_b = (0, 4)
        keep_m = (0, 2, 4)
    if name.startswith('terminal-'):
        tree, keep_m = 'terminal', (0, 4) if name == 'terminal-contracted' else (0, 1, 2, 3, 4)
    if name.startswith('dropped'):
        size = 0.1 if name == 'dropped-large' else 0.001
        if name == 'dropped-border':
            tiny = (point(5, 0, 1), point(5 + size, 0, 1), point(5, 0, 1 + size))
        else:
            tiny = (point(2, 0.5, 1), point(2 + size, 0.5, 1), point(2, 0.5, 1 + size))
        fx.extra['A0'] = [oriented(tiny)]
        drop_a = [oriented(tiny)]
        if name != 'dropped-border':
            floor = max(scale(1), 0.0)
            increase = max(1.05 * 0.5 - floor, 0.0)
            g_a = 0.6
            topology_a = dict(droppedComponents=1, droppedComponentToProxy=0.5,
                              droppedComponentGIncrease=increase, droppedComponentFinalG=g_a,
                              maxDroppedComponentDiameter=size * math.sqrt(2))
            if name == 'dropped-unreported':
                topology_a = {}
            if name == 'dropped-tampered-g':
                topology_a['droppedComponentGIncrease'] = 0.1
    if name.startswith('closure'):
        if name == 'closure-small':
            fx.annulus = ('A0', (1, 0), 0.004)
            inner = fx.inner()
            patch = [(inner[0], inner[1], inner[2]), (inner[0], inner[2], inner[3])]
            loss = 0.0021  # the square centre is 0.002 from source
        else:
            fx.hole['A1'] = {(1, 2)}
            q = [point(1, 0, 2), point(2, 0, 2), point(2, 0, 3), point(1, 0, 3)]
            patch = [(q[0], q[1], q[2]), (q[0], q[2], q[3])]
            loss = 0.34 if name == 'closure-loss-reported' else 0.001
        topology_a = dict(closedHoles=1, holePatchToSource=loss, closedHoleFinalG=g_a)
    # Leaves and coarse payloads.
    leaves = {n: fx.leaf_faces(n) for n in ('A0', 'A1', 'B0', 'B1')}
    vertex_ids = {}
    for n in ('A0', 'A1', 'B0', 'B1'):
        for f in leaves[n]:
            for p in f:
                vertex_ids.setdefault(p, len(vertex_ids))
    triangle = 0
    rows, source = {}, {}
    for n in ('A0', 'A1', 'B0', 'B1'):
        rows[n] = []
        for f in leaves[n]:
            ids = [vertex_ids[p] for p in f]
            rows[n].append((triangle, ids))
            xyz = [list(p) for p in f]
            if grids:
                xyz = [[p[0] + 0.0005, p[1], p[2]] if tuple(p) == fx.P[2] else p for p in xyz]
            source[f'0,0,0,{triangle}'] = dict(xyz=xyz, vertices=ids, material=MATERIAL,
                                               expanded_ordinal=0, material_index=0)
            triangle += 1
    a = fx.coarse('A', keep_a, patch, drop_a)
    if name == 'missing-chord':
        a = [tuple(point(4.05, 0, 2) if p == fx.P[4] and False else p for p in f) for f in a]
        a = [f for f in a if not (fx.P[0] in f and fx.P[4] in f)]
        a.append(oriented((point(3.5, 0, 2), fx.P[0], point(4.05, 0, 2))))
        a.append(oriented((point(3.5, 0, 2), point(4.05, 0, 2), fx.P[4])))
    if name == 'contracted-fold':
        # S1b review 1: a contraction fold re-flipped onto the chord's side.
        chord = next(f for f in a if fx.P[0] in f and fx.P[4] in f)
        a.append(tuple(point(3.25, 0, 2) if p not in (fx.P[0], fx.P[4]) else p for p in chord))
    if name == 'exact-fold':
        a.append(a[1])
    if name == 'overlap-with-reverse':
        a.append(a[0])
    if name == 'coincident-twin':
        a.append((a[0][0], a[0][2], a[0][1]))
    b = fx.coarse('B', keep_b)
    files = {f'{n}.glb': glb(leaves[n], rows[n], leaf=True, step=grids.get(n)) for n in leaves}
    files['A.glb'] = glb(a, identities(a), leaf=False)
    if drop_a:
        # D11 coarse drops: every payload declares the child components it drops.
        from drop_controls import declare
        files['A.glb'] = declare(files['A.glb'], len(drop_a))
    files['B.glb'] = glb(b, identities(b), leaf=False)
    box = {'box': [4, -2, 0, 10, 0, 0, 0, 10, 0, 0, 0, 10]}

    def tile(uri, g, children=None):
        node = dict(boundingVolume=box, geometricError=g, refine='REPLACE')
        if uri:
            node['content'] = {'uri': uri}
        if children:
            node['children'] = children
        return node
    leaf = lambda n: tile(f'{n}.glb', 0)
    records = []
    depth_a = depth_b = 1
    if tree in ('siblings', 'chain', 'chain-grid'):
        root = tile(None, 0, [tile('A.glb', g_a, [leaf('A0'), leaf('A1')]), tile('B.glb', g_b, [leaf('B0'), leaf('B1')])])
        intervals = {'A': (0, 2), 'B': (2, 4)}
    elif tree == 'mixed-deep':
        m, a2 = fx.coarse('B', keep_m), fx.coarse('A', keep_m)
        files['M.glb'] = glb(m, identities(m), leaf=False)
        files['A2.glb'] = glb(a2, identities(a2), leaf=False)
        root = tile(None, 0, [tile('A.glb', g_a, [tile('A2.glb', g_m, [leaf('A0'), leaf('A1')])]),
                              tile('B.glb', g_b, [tile('M.glb', g_m, [leaf('B0'), leaf('B1')])])])
        intervals = {'A': (0, 2), 'A2': (0, 2), 'B': (2, 4), 'M': (2, 4)}
    elif tree == 'mixed':
        m = fx.coarse('B', keep_m)
        files['M.glb'] = glb(m, identities(m), leaf=False)
        root = tile(None, 0, [tile('A.glb', g_a, [leaf('A0'), leaf('A1')]),
                              tile('B.glb', g_b, [tile('M.glb', g_b, [leaf('B0'), leaf('B1')])])])
        intervals = {'A': (0, 2), 'B': (2, 4), 'M': (2, 4)}
    else:
        files['L.glb'] = glb(leaves['A0'] + leaves['A1'], rows['A0'] + rows['A1'], leaf=True)
        for n in ('A0', 'A1', 'A.glb'):
            files.pop(f'{n}.glb' if not n.endswith('.glb') else n)
        m = fx.coarse('B', keep_m)
        files['M.glb'] = glb(m, identities(m), leaf=False)
        fanned = fx.coarse('B', fan=True)
        files['B.glb'] = glb(fanned, identities(fanned), leaf=False)
        root = tile(None, 0, [tile('L.glb', 0), tile('B.glb', g_b, [tile('M.glb', g_b, [leaf('B0'), leaf('B1')])])])
        intervals = {'B': (1, 3), 'M': (1, 3)}
    doc = refinable(dict(asset={'version': '1.1'}, geometricError=0, root=root))

    def record(cell, uri, depth, g, keep, topology=None, terminal=False, child_keep=(0, 1, 2, 3, 4), step=None,
               built=None):
        data = files[uri]
        arcs = list(zip(keep, keep[1:]))
        certificates = []
        for first, end in arcs:
            a_, b_ = fx.P[first], fx.P[end]
            eps = 0.0
            for i in range(first + 1, end):
                t = (i - first) / (end - first)
                q = [a_[k] + (b_[k] - a_[k]) * t for k in range(3)]
                eps = max(eps, math.dist(q, fx.P[i]))
            certificates.append(dict(endpoints=[key(a_), key(b_)], chain=[key(fx.P[0]), key(fx.P[1])],
                                     origin=key(fx.P[0]), first=first, end=end,
                                     epsilon=eps * (1 + 1e-6) if eps else 0.0, terminalLock=terminal))
            if (relief_step if step is None else step):
                certificates[-1]['step'] = relief_step if step is None else step
        interface = [dict(leaf=0, a=key(fx.P[k]), b=key(fx.P[k]), lo=0, hi=3) for k in keep]
        interface += [dict(leaf=0, a=key(fx.P[f]), b=key(fx.P[e]), lo=0, hi=3) for f, e in arcs]
        if name == 'dropped-border' and cell == 'A':
            p = point(5, 0, 1)
            interface.append(dict(leaf=0, a=key(p), b=key(p), lo=0, hi=3))
            certificates.append(dict(endpoints=[key(p), key(p)], chain=[key(p), key(p)], origin=key(p),
                                     first=0, end=0, epsilon=0.0, terminalLock=False))
        receipt = dict.fromkeys(TOPOLOGY, 0)
        receipt.update({k: 0.0 for k in TOPOLOGY if k[0].islower() and any(s in k for s in ('Source', 'Patch', 'Proxy', 'Increase', 'FinalG', 'Diameter'))})
        # Input (leaf) vertices this tile contracts onto its chords.
        receipt['contractedVertices'] = len(set(child_keep) - set(keep))
        receipt.update(topology or {})
        lo, hi = intervals[cell]
        return dict(schemaVersion=1, kind='tile',
                    tile=dict(uri=uri, sha256=hashlib.sha256(data).hexdigest(), bytes=len(data), leafBegin=lo,
                              leafEnd=hi, depth=depth, encodedDepth=built or encoded or depth, geometricError=g, topology=receipt,
                              attemptedTopology=copy.deepcopy(receipt)),
                    contract=dict(depth=depth, scale=scale(depth), interface=interface, certificates=certificates,
                                  terminalVertices=[key(fx.P[k]) for k in keep] if terminal else []))
    if tree == 'terminal':
        records.append(record('B', 'B.glb', 1, g_b, (0, 1, 2, 3, 4), terminal=True))
        records.append(record('M', 'M.glb', 2, g_b, keep_m, terminal=name != 'terminal-contracted'
                              and name != 'terminal-unclaimed'))
        frontier = [dict(leafBegin=0, leafEnd=1), dict(leafBegin=1, leafEnd=3)]
        total = 3
    else:
        below = keep_m if tree == 'mixed-deep' else (0, 1, 2, 3, 4)
        chain_a = 2 if name == 'chain-grid' else None
        records.append(record('A', 'A.glb', depth_a, g_a, keep_a, topology_a, child_keep=below, built=chain_a))
        records.append(record('B', 'B.glb', depth_b, g_b, keep_b, child_keep=below))
        if tree == 'mixed':
            records.append(record('M', 'M.glb', 2, g_b, keep_m))
        if tree == 'mixed-deep':
            records.append(record('A2', 'A2.glb', 2, g_m, keep_m, step=step_m))
            records.append(record('M', 'M.glb', 2, g_m, keep_m, step=step_m))
        frontier = [dict(leafBegin=0, leafEnd=2), dict(leafBegin=2, leafEnd=4)]
        total = 4
    records.append(dict(schemaVersion=1, kind='omitted', key=dict(first=0, end=triangle, depth=0, leafBegin=0,
                                                                   leafEnd=total),
                        reason='contract_lower_bound', source=True, frontier=frontier, attemptedTopology={}))
    mutate(name, records)
    return doc, files, dict(triangles=source), records


TOPOLOGY = ['contractedVertices', 'reconstructedFaces', 'duplicateFaces', 'droppedComponents', 'closedHoles',
            'openedHoles', 'remeshedVertices', 'remeshRounds', 'constrainedRemeshes', 'rejectedRemeshRounds',
            'rejectedHoleClosures', 'rejectedHoleOpenings', 'maxDroppedComponentDiameter', 'holePatchToSource',
            'holeBoundaryToPatch', 'droppedComponentToProxy', 'openedHoleToProxy', 'openedHoleBoundaryToSource',
            'holeGIncrease', 'droppedComponentGIncrease', 'openedHoleGIncrease', 'closedHoleFinalG',
            'openedHoleFinalG', 'droppedComponentFinalG']


def mutate(name, records):
    """Sidecar-only lies: the archive is unchanged, so native validation passes."""
    a = records[0]
    contracted = next((c for c in a['contract']['certificates'] if c['end'] - c['first'] > 1), None)
    if name == 'eps-above-e16':
        contracted['epsilon'] = a['contract']['scale'] / 8
    elif name == 'eps-below-displacement':
        contracted['epsilon'] /= 4
    elif name == 'missing-subarc':
        a['contract']['certificates'].remove(contracted)
    elif name == 'wrong-ordinals':
        contracted['end'] -= 1
    elif name == 'wrong-scale':
        a['contract']['scale'] *= 2
    elif name == 'depth-label-lie':
        a['contract']['depth'] = a['tile']['depth'] = 0
    elif name == 'lock-claim-contracted':
        contracted['terminalLock'] = True
    elif name == 'unknown-payload':
        a['tile']['sha256'] = '0' * 64
    elif name == 'omission-unreported':
        records.pop()


CASES = [
    # Positives: honest contraction, closure accounting and exact terminal locks.
    ('contracted', None, None), ('mixed-within', None, None), ('terminal-exact', None, None),
    ('closure-small', None, None),
    # D11 coarse drops (2026-10-28): a drop at or above the children's G needs cap
    # pressure, which these few-face cells lack, so both archive validators refuse it.
    ('dropped-small', 'coarseDrops', 'coarseDrops'),
    # Geometry mutants: both validators where the archive alone shows them.
    ('same-depth-gap', 'sameDepthBorderGap', 'sameDepthBorderGap'),
    ('mixed-beyond-g8', 'mixedDepthBorderGap', 'mixedDepthBorderGap'),
    # M contracts against A's depth-2 leaves; only the oracle orders those cousins.
    ('mixed-unresolved-terminal', 'terminalBorderLock', None),
    ('terminal-contracted', 'terminalBorderLock', 'terminalBorderLock'),
    ('missing-chord', 'interfaceSegments', 'interfaceSegments'),
    ('contracted-fold', 'interfaceWinding', 'interfaceWinding'),
    ('exact-fold', 'interfaceWinding', 'interfaceWinding'),
    ('overlap-with-reverse', 'interfaceWinding', 'interfaceWinding'),
    ('coincident-twin', 'interfaceWinding', 'interfaceWinding'),
    ('dropped-border', 'interfacePoints', 'interfacePoints'),
    ('dropped-large', 'droppedComponent', 'coarseDrops'),
    ('closure-loss-hidden', 'holeClosure', None),
    ('closure-loss-reported', 'topologyReceipt', None),
    # Sidecar lies: the oracle re-derives and refuses; native never reads the sidecar.
    ('eps-above-e16', 'borderCertificate', None), ('eps-below-displacement', 'borderCertificate', None),
    ('missing-subarc', 'borderCertificate', None), ('wrong-ordinals', 'borderCertificate', None),
    ('wrong-scale', 'borderScale', None), ('depth-label-lie', 'borderScale', None),
    ('lock-claim-contracted', 'terminalBorderLock', None), ('terminal-unclaimed', 'terminalBorderLock', None),
    ('unknown-payload', 'borderAudit', None), ('omission-unreported', 'omissionReport', None),
    ('dropped-unreported', 'topologyReceipt', 'coarseDrops'),
    ('dropped-tampered-g', 'topologyReceipt', 'coarseDrops'),
    # Border relief (A1): an honest relieved arc passes both; a declared step the source
    # re-derivation does not give, or a tolerance below the certified displacement, is
    # a sidecar lie; G below the relief floor is refused from the archive too.
    ('relief', None, None),
    ('relief-step-wrong', 'borderReliefStep', None),
    ('relief-step-understated', 'borderCertificate', None),
    ('relief-unfloored', 'borderReliefFloor', 'borderDisplacement'),
    # Review 1 (P1): a relieved collapsed chain is re-derived level by level, and its G
    # covers 16 x eps; native validation cannot see the chain's depths.
    ('relief-chain', None, None),
    ('relief-chain-unfloored', 'borderReliefFloor', None),
    # Review 1 (P3-3): an unrelieved coarser tile beside a relieved deeper chord keeps E/8.
    ('mixed-relieved-finer', 'mixedDepthBorderGap', None),
    # Review 2 (N-1): leaf grids are keyed by frozen depth below a collapsed chain.
    ('chain-grid', None, None),
    ('chain-grid-unlabelled', 'oracleDomain', None),
]
OFFSETS = {'mixed-beyond-g8': 0.001, 'relief': 0.01, 'relief-step-wrong': 0.01,
           'relief-step-understated': 0.01, 'relief-unfloored': 0.01, 'relief-chain': 0.01,
           'relief-chain-unfloored': 0.01, 'mixed-relieved-finer': 0.001, 'chain-grid': 0.,
           'chain-grid-unlabelled': 0.}
# The hard cap each case is checked at (A1's trigger is a share of it).
CAPS = {'relief': 4, 'relief-step-wrong': 4, 'relief-step-understated': 4, 'relief-unfloored': 4,
        'relief-chain': 4, 'relief-chain-unfloored': 4}


def _rehash(records, files):
    for r in records:
        if r['kind'] == 'tile':
            data = files[r['tile']['uri']]
            r['tile']['sha256'], r['tile']['bytes'] = hashlib.sha256(data).hexdigest(), len(data)


def review(name):
    """Sol's review-1 fixtures (hlod-s5-d11-review1-20261026), each now permanent."""
    global SHIFT
    if name == 'drop-loss-lie':
        # The dropped component lies 0.5 above the proxy; the receipt claims zero.
        doc, files, source, records = build(Case('dropped-small'))
        row, g = records[0]['tile'], scale(1)
        row['geometricError'] = g
        for label in ('topology', 'attemptedTopology'):
            row[label].update(droppedComponentToProxy=0.0, droppedComponentGIncrease=0.0,
                              droppedComponentFinalG=g)
        doc['root']['children'][0]['geometricError'] = g
        return doc, files, source, records
    if name == 'shared-corner-hole':
        # Two holes meet at (2, 0, 2); filling one leaves a rank-1 boundary.
        case = Case(name)
        case.fx.hole = {'A0': {(1, 1)}, 'A1': {(2, 2)}}
        doc, files, source, records = build(case)
        a = case.fx.coarse('A', patch=case.fx.quad_faces(1, 1))
        files['A.glb'] = glb(a, identities(a), leaf=False)
    elif name in ('unrelated-license', 'unlicensed-twins'):
        # A back-to-back source plate elsewhere licenses no new coarse twin.
        case = Case('contracted')
        if name == 'unrelated-license':
            t = (point(1, .1, 1), point(1.001, .1, 1), point(1, .1, 1.001))
            case.fx.extra = {'A0': [t, (t[0], t[2], t[1])]}
        doc, files, source, records = build(case)
        a = case.fx.coarse('A', (0, 4))
        t = (point(1.1, 0, 1.1), point(1.2, 0, 1.1), point(1.1, 0, 1.2))
        a += [t, (t[0], t[2], t[1]), t, (t[0], t[2], t[1])]
        files['A.glb'] = glb(a, identities(a), leaf=False)
    elif name == 'empty-omission-frontier':
        doc, files, source, records = build(Case('contracted'))
        records[-1]['frontier'] = []
        return doc, files, source, records
    elif name == 'invented-contracted-vertices':
        doc, files, source, records = build(Case('contracted'))
        records[0]['tile']['topology']['contractedVertices'] = 999999
        return doc, files, source, records
    elif name == 'uninspected-history-counters':
        # History-dependent counters are listed as uninspected, not compared.
        doc, files, source, records = build(Case('contracted'))
        records[0]['tile']['topology']['duplicateFaces'] = 999999
        return doc, files, source, records
    elif name == 'coherent-depth-lie':
        # Sibling B relabelled depth 2 with a matching scale: same-depth A/B disagree.
        doc, files, source, records = build(Case('same-depth-gap'))
        records[1]['tile']['depth'] = records[1]['contract']['depth'] = 2
        records[1]['contract']['scale'] = scale(2)
        return doc, files, source, records
    elif name == 'unknown-terminal-contact':
        # Terminal leaf L below an omitted cell: depth unresolved, M contracts it.
        doc, files, source, records = build(Case('terminal-contracted'))
        leaf = doc['root']['children'][0]
        doc['root']['children'][0] = dict(boundingVolume=copy.deepcopy(leaf['boundingVolume']), geometricError=0,
                                          refine='REPLACE', children=[leaf])
        refinable(doc)
        root = records[-1]
        root.update(source=False, reason='descendant_omission', frontier=[dict(leafBegin=1, leafEnd=3)])
        records.append(dict(schemaVersion=1, kind='omitted', key=dict(first=0, end=32, depth=1, leafBegin=0, leafEnd=1),
                            reason='contract_lower_bound', source=True, frontier=[dict(leafBegin=0, leafEnd=1)],
                            attemptedTopology={}))
        return doc, files, source, records
    elif name == 'translated-contraction':
        SHIFT = 1e12
        try:
            doc, files, source, records = build(Case('contracted'))
        finally:
            SHIFT = 0.0

        def volume(node):
            node['boundingVolume']['box'][2] = f32(1e12)
            for child in node.get('children', []):
                volume(child)
        volume(doc['root'])
        return doc, files, source, records
    elif name == 'steiner-hole-closure':
        # The unit hole closed by a fan through a new vertex, receipt claiming 0.001.
        case = Case('closure-loss-hidden')
        doc, files, source, records = build(case)
        q = [point(1, 0, 2), point(2, 0, 2), point(2, 0, 3), point(1, 0, 3)]
        c = point(1.5, 0, 2.5)
        a = case.fx.coarse('A', patch=[(q[k], q[(k + 1) % 4], c) for k in range(4)])
        files['A.glb'] = glb(a, identities(a), leaf=False)
    elif name == 'unmeasured-hole-opening':
        # A unit hole opened in A; its rim lies on source, its lost centre 1/2 away.
        case = Case(name)
        doc, files, source, records = build(case)
        remove = case.fx.quad_faces(1, 2)
        a = [f for f in case.fx.coarse('A') if f not in remove]
        files['A.glb'] = glb(a, identities(a), leaf=False)
        for label in ('topology', 'attemptedTopology'):
            records[0]['tile'][label].update(openedHoles=1, openedHoleFinalG=scale(1))
    _rehash(records, files)
    return doc, files, source, records


def review2(name):
    """Sol's review-2 fixtures (hlod-s5-d11-review2-20261026), each now permanent."""
    global EXTENT

    def boxes(doc, box):
        def walk(t):
            t['boundingVolume'] = {'box': list(box)}
            for c in t.get('children', []):
                walk(c)
        walk(doc['root'])
        refinable(doc)
    if name in ('page-collinear-retained', 'page-collinear-moved'):
        case = Case(name)
        a, b, c = case.fx.quad_faces(1, 1)[0]
        # Exact in f32: the corners lie on the integer grid.
        along = lambda k: tuple(f32(a[i] + k * (b[i] - a[i])) for i in range(3))
        page = (a, b, along(2))
        case.fx.extra = {'A0': [page]}
        doc, files, source, records = build(case)
        out = [f for f in case.fx.coarse('A') if f != page]
        out.append(page if name == 'page-collinear-retained' else (a, b, along(3)))
        files['A.glb'] = glb(out, identities(out), leaf=False)
    elif name in ('page-crossed', 'page-same-side', 'page-retained'):
        # A source page on edge a -> b. Crossed: the page lies on the other side and
        # a new coarse face overlaps the sheet face on this side. Same side: the
        # page lies 0.001 above where the coarse face is, a matched simplification.
        case = Case(name)
        a, b, c = case.fx.quad_faces(1, 1)[0]
        third = point(.5, .001, 1.5) if name == 'page-crossed' else point(1.5, .001, 1.5)
        page = (a, b, third)
        case.fx.extra = {'A0': [page]}
        doc, files, source, records = build(case)
        out = [f for f in case.fx.coarse('A') if f != page]
        out.append(page if name == 'page-retained' else (a, b, point(1.5, 0, 1.5)))
        files['A.glb'] = glb(out, identities(out), leaf=False)
    elif name == 'rim-vertex-removed':
        # Half a unit hole filled and its rim vertex b retriangulated away: the
        # cycle count is unchanged, the coarse patch lies 1/3 from source.
        case = Case(name)
        case.fx.hole = {'A1': {(1, 2)}}
        doc, files, source, records = build(case)
        a, b, c = point(1, 0, 2), point(2, 0, 2), point(2, 0, 3)
        out = [f for f in case.fx.coarse('A') if b not in f]
        ring = [a, point(2, 0, 1), point(3, 0, 1), point(3, 0, 2), c]
        out += [oriented((ring[0], ring[j], ring[j + 1])) for j in range(1, 4)]
        files['A.glb'] = glb(out, identities(out), leaf=False)
    elif name == 'simultaneous-close-open':
        # Two small holes sharing a corner in a raised patch: one closes, one opens;
        # the receipt claims neither.
        case = Case(name)
        coords, h = [1, 1.5 - 1 / 512, 1.5, 1.5 + 1 / 512, 2], 1 / 512

        def patch(missing):
            fs = []
            for i in range(4):
                for j in range(4):
                    if (i, j) == missing:
                        continue
                    v = [point(coords[i], .01, coords[j]), point(coords[i + 1], .01, coords[j]),
                         point(coords[i + 1], .01, coords[j + 1]), point(coords[i], .01, coords[j + 1])]
                    fs += [oriented((v[0], v[1], v[2])), oriented((v[0], v[2], v[3]))]
            return fs
        case.fx.extra = {'A0': patch((1, 1))}
        doc, files, source, records = build(case)
        out = [f for f in case.fx.coarse('A') if f not in case.fx.extra['A0']] + patch((2, 2))
        files['A.glb'] = glb(out, identities(out), leaf=False)
    elif name in ('remote-drop', 'loss-between-samples'):
        if name == 'remote-drop':
            # A tiny component 1000 above the sheet: exact loss 1000, G 1050.
            EXTENT = 1000.
            drop = oriented((point(2, 1000, 1), point(2.001, 1000, 1), point(2, 1000, 1.001)))
            extra, g = [drop], 1050.
        else:
            # The producer's sixteen controls miss the loss at p = (1/8, 1/8, 3/4)
            # (0.0039986 > G = E1); this checker's level-8 grid samples it.
            length, rad = .0025, .004
            drop = oriented((point(2, .5, 1), point(2 + length, .5, 1), point(2, .5, 1 + length)))
            centre = point(2 + length / 8, .5, 1 + length / 8)
            ring = set()
            for q in sorted(set(tuple((drop[0][k] * a_ + drop[1][k] * b_ + drop[2][k] * (4 - a_ - b_)) / 4
                                      for k in range(3)) for a_ in range(5) for b_ in range(5 - a_)) |
                            {tuple(sum(p[k] for p in drop) / 3 for k in range(3))}):
                dx, dz = q[0] - centre[0], q[2] - centre[2]
                n = math.hypot(dx, dz)
                ring.add(point(centre[0] + rad * dx / n, .5, centre[2] + rad * dz / n))
            extra = [drop] + [oriented((point(x - 1e-6, y, z - 1e-6), point(x + 1e-6, y, z - 1e-6), point(x, y, z + 1e-6)))
                              for x, y, z in sorted(ring)]
            g = None
        try:
            case = Case(name)
            case.fx.extra = {'A0': extra}
            doc, files, source, records = build(case)
        finally:
            EXTENT = 8.0
        out = [f for f in case.fx.coarse('A') if f != drop]
        from drop_controls import declare
        files['A.glb'] = declare(glb(out, identities(out), leaf=False), 1)
        diameter = math.sqrt(sum((max(p[k] for p in drop) - min(p[k] for p in drop)) ** 2 for k in range(3)))
        e = 1000. / 1024 / 2 if name == 'remote-drop' else scale(1)
        if name == 'remote-drop':
            loss = 1000.
            doc['root']['children'][0]['geometricError'] = records[0]['tile']['geometricError'] = g
            boxes(doc, [4, -2, 500, 2000, 0, 0, 0, 2000, 0, 0, 0, 2000])
        else:
            loss, g = 0.0035573626656298612, e  # the producer's controls only
        for label in ('topology', 'attemptedTopology'):
            records[0]['tile'][label].update(droppedComponents=1, droppedComponentToProxy=loss,
                                             droppedComponentGIncrease=max(1.05 * loss - e, 0.0),
                                             droppedComponentFinalG=g, maxDroppedComponentDiameter=diameter)
        if name == 'remote-drop':
            for r in records:
                if r['kind'] == 'tile':
                    r['contract']['scale'] = 1000. / 1024 / 2 ** r['contract']['depth']
    elif name in ('depth-fraction', 'depth-boolean'):
        doc, files, source, records = build(Case('contracted'))
        depth = 1.5 if name == 'depth-fraction' else True
        for r in records:
            if r['kind'] == 'tile':
                r['tile']['depth'] = r['contract']['depth'] = depth
                r['contract']['scale'] = EXTENT / 1024. * 2.0 ** -depth
        return doc, files, source, records
    elif name == 'depth-ancestor':
        # A labelled at depth 1 below an omitted cell also labelled depth 1.
        doc, files, source, records = build(Case('mixed-within'))
        node = doc['root']['children'][0]
        doc['root']['children'][0] = dict(boundingVolume=copy.deepcopy(node['boundingVolume']),
                                          geometricError=node['geometricError'], refine='REPLACE', children=[node])
        records[-1].update(source=False, reason='descendant_omission', frontier=[dict(leafBegin=2, leafEnd=4)])
        records.append(dict(schemaVersion=1, kind='omitted', key=dict(first=0, end=32, depth=1, leafBegin=0, leafEnd=2),
                            reason='contract_lower_bound', source=True, frontier=[dict(leafBegin=0, leafEnd=2)],
                            attemptedTopology={}))
        refinable(doc)
        return doc, files, source, records
    elif name in ('frontier-duplicate', 'frontier-subset'):
        doc, files, source, records = build(Case('contracted'))
        if name == 'frontier-duplicate':
            records[-1]['frontier'].append(copy.deepcopy(records[-1]['frontier'][0]))
        else:
            records[-1]['frontier'].pop()
        return doc, files, source, records
    elif name == 'zero-epsilon-collinear':
        # Equally spaced collinear P0..P4 contracted to P0-P4: exact image, epsilon 0.
        return build(Case('contracted', offset=0.))
    _rehash(records, files)
    return doc, files, source, records


def review3(name):
    """Sol's review-3 fixtures (hlod-s5-d11-review3-20261027): a raised sheet at
    y = 0.01 with a square hole around a tiny island. Filling (or opening) the
    annulus changes two cycles whose centroids sit on the island; the changed faces
    lie 0.01 above another source sheet, so only the full grid sees the loss."""
    raised = lambda x, z: point(x, .01, z)

    def square(x0, z0, x1, z1):
        return [raised(x0, z0), raised(x1, z0), raised(x1, z1), raised(x0, z1)]

    def ring(outer, inner):
        return [f for k in range(4) for f in (oriented((outer[k], outer[(k + 1) % 4], inner[k])),
                                             oriented((inner[k], outer[(k + 1) % 4], inner[(k + 1) % 4])))]
    outer, hole = square(.9, 1.9, 2.1, 3.1), square(1, 2, 2, 3)
    island = square(1.4995, 2.4995, 1.5005, 2.5005)
    base = ring(outer, hole) + [oriented((island[0], island[1], island[2])), oriented((island[0], island[2], island[3]))]
    patch = ring(hole, island)
    opening = name.startswith('opening')
    changed = name.endswith('filled')
    case = Case(name)
    case.fx.extra = {'A1': base + patch if opening else base}
    doc, files, source, records = build(case)
    if opening:
        out = [f for f in case.fx.coarse('A') if not changed or f not in patch]
        update = dict(openedHoles=2, openedHoleToProxy=0., openedHoleBoundaryToSource=0., openedHoleFinalG=scale(1))
    else:
        out = case.fx.coarse('A') + (patch if changed else [])
        update = dict(closedHoles=2, holePatchToSource=0., closedHoleFinalG=scale(1))
    for label in ('topology', 'attemptedTopology'):
        records[0]['tile'][label].update(update if changed else {})
    files['A.glb'] = glb(out, identities(out), leaf=False)
    _rehash(records, files)
    return doc, files, source, records


def chord_inside(name):
    """A parent holding its children's delivered chord inside it. Two closed pages (a
    face and its reversed twin) hang below every source edge of the arc P0..P4 in A's
    leaves, so with the sheet each arc edge is a 3/3 nonmanifold book whose same-side
    pages lie on one side (no distinct sides) and add no boundary. A and B contract
    the arc to P0-P4 (A keeping two closed pages on the chord, with the third corners
    of P1-P2's pages); their parent R, published content now, holds the chord inside
    it unchanged. It stands for the arc its children delivered it for. ``-extra``: R
    adds a third closed page on the chord. ``-undelivered``: A and B keep the arc
    exact (with its pages) and R contracts it inside itself; no descendant delivers
    that chord."""
    undelivered = name == 'chord-inside-undelivered'
    case = Case(name)
    fx = case.fx

    def direction(faces, a, b):
        face = next(f for f in faces if a in f and b in f)
        j = face.index(a)
        return (a, b) if face[(j + 1) % 3] == b else (b, a)

    def closed(p, q, thirds):
        return [f for t in thirds for f in ((p, q, t), (q, p, t))]

    def pages(k, depths):
        p, q = direction(fx.leaf_faces('A0' if k < 2 else 'A1'), fx.P[k], fx.P[k + 1])
        return closed(p, q, [point((p[0] + q[0]) / 2, y, (p[2] + q[2]) / 2) for y in depths])

    def chord(k, depths):
        """Closed pages on P0-P4 with the third corners of arc edge k's pages."""
        return closed(*direction(fx.coarse('A', (0, 4)), fx.P[0], fx.P[4]), [f[2] for f in pages(k, depths)[::2]])
    fx.extra = {'A0': pages(0, (-1, -2)) + pages(1, (-1, -2)), 'A1': pages(2, (-1, -2)) + pages(3, (-1, -2))}
    keep = (0, 1, 2, 3, 4) if undelivered else (0, 4)
    doc, files, source, records = _chord_inside_build(case, keep)
    a, b = fx.coarse('A', keep), fx.coarse('B', keep)
    if not undelivered:
        a += chord(1, (-1, -2))
    files['A.glb'] = glb(a, identities(a), leaf=False)
    r = a + b
    if name == 'chord-inside-extra':
        r += chord(2, (-1,))
    if undelivered:
        r = fx.coarse('A', (0, 4)) + fx.coarse('B', (0, 4)) + chord(1, (-1, -2))
    files['R.glb'] = glb(r, identities(r), leaf=False)
    root = doc['root']
    root['content'] = {'uri': 'R.glb'}
    root['geometricError'] = scale(0)
    # R replaces the omitted root cell: one tile record, no border (nothing outside it).
    record = copy.deepcopy(records[0])
    record['tile'].update(uri='R.glb', leafBegin=0, leafEnd=4, depth=0, encodedDepth=0, geometricError=scale(0))
    for label in ('topology', 'attemptedTopology'):
        record['tile'][label]['contractedVertices'] = 0
    record['contract'] = dict(depth=0, scale=scale(0), interface=[], certificates=[], terminalVertices=[])
    records[-1] = record
    _rehash(records, files)
    return doc, files, source, records


def _chord_inside_build(case, keep):
    """``build`` for ``chord_inside``: A and B keep ``keep`` (their leaves carry the pages)."""
    name = case.name
    case.name = 'contracted' if keep == (0, 4) else 'exact'
    try:
        return build(case)
    finally:
        case.name = name


CHORD_INSIDE = [
    # A chord siblings deliver for their shared arc stands for that arc inside their parent:
    # a book on it corresponds to the arc's source pages (t-dense on develop 11971ef9 had
    # a 3/1 book there).
    ('chord-inside', None, None),
    ('chord-inside-extra', 'interfaceWinding', 'interfaceWinding'),
    ('chord-inside-undelivered', 'interfaceWinding', 'interfaceWinding'),
]


REVIEW3 = [
    ('selector-filled', 'holeClosure', None),
    ('selector-unchanged', None, None),
    ('opening-selector-filled', 'holeOpening', None),
    ('opening-selector-unchanged', None, None),
]


REVIEW2 = [
    ('page-crossed', 'interfaceWinding', 'interfaceWinding'),
    ('page-same-side', None, None),
    ('page-retained', None, None),
    ('rim-vertex-removed', 'holeClosure', None),
    ('simultaneous-close-open', 'topologyReceipt', None),
    ('remote-drop', 'coarseDrops', 'coarseDrops'),
    ('loss-between-samples', 'topologyReceipt', 'coarseDrops'),
    ('depth-fraction', 'borderDepth', None),
    ('depth-boolean', 'borderDepth', None),
    ('depth-ancestor', 'borderDepth', None),
    ('frontier-duplicate', 'omissionReport', None),
    ('frontier-subset', 'omissionReport', None),
    ('zero-epsilon-collinear', None, None),
    # #442: a source page collinear with its edge (a surface under the published
    # contract) corresponds to its unchanged copy; one moved along the line does not.
    ('page-collinear-retained', None, None),
    ('page-collinear-moved', 'interfaceWinding', 'interfaceWinding'),
]


REVIEW = [
    # G omits the drop's loss: archive-visible since D11 coarse drops (2026-10-28).
    ('drop-loss-lie', 'topologyReceipt', 'coarseDrops'),
    ('shared-corner-hole', 'holeClosure', None),
    ('unrelated-license', 'interfaceWinding', 'interfaceWinding'),
    ('unlicensed-twins', 'interfaceWinding', 'interfaceWinding'),
    ('empty-omission-frontier', 'omissionReport', None),
    ('invented-contracted-vertices', 'topologyReceipt', None),
    ('uninspected-history-counters', None, None),
    ('coherent-depth-lie', 'borderDepth', 'sameDepthBorderGap'),
    ('unknown-terminal-contact', 'terminalBorderLock', None),
    ('translated-contraction', None, None),
    ('steiner-hole-closure', 'holeClosure', None),
    ('unmeasured-hole-opening', 'holeOpening', None),
]


def generate(root):
    root = Path(root)
    root.mkdir(parents=True, exist_ok=True)
    out = []
    for name, oracle_check, native_check in CASES + REVIEW + REVIEW2 + REVIEW3 + CHORD_INSIDE:
        if any(name == r[0] for r in CHORD_INSIDE):
            doc, files, source, records = chord_inside(name)
        elif any(name == r[0] for r in REVIEW3):
            doc, files, source, records = review3(name)
        elif any(name == r[0] for r in REVIEW2):
            doc, files, source, records = review2(name)
        elif any(name == r[0] for r in REVIEW):
            doc, files, source, records = review(name)
        else:
            doc, files, source, records = build(Case(name, oracle_check, native_check, OFFSETS.get(name, 0.0001)))
        folder = root / name
        folder.mkdir(exist_ok=True)
        for member, data in files.items():
            (folder / member).write_bytes(data)
        (folder / 'tileset.json').write_text(json.dumps(doc))
        (root / f'{name}.source.json').write_text(json.dumps(source, sort_keys=True))
        (root / f'{name}.borders.jsonl').write_text(''.join(json.dumps(r) + '\n' for r in records))
        out.append(dict(name=name, oracleCheck=oracle_check, archiveCheck=native_check))
    return out


def sheet(path, n):
    """S1b's smooth two-material bump sheet at 2n x 2n quads per half."""
    def bump(x, z):
        u, v = (x - 50.) / 30., (z - 50.) / 30.
        return 4. / (1. + u * u + v * v) + 0.01 * x
    binary, views, accessors, meshes = bytearray(), [], [], []
    for half in range(2):
        x0 = 50. * half
        pos = [(f32(x0 + 50. * i / n), 0., f32(100. * j / (2 * n))) for i in range(n + 1) for j in range(2 * n + 1)]
        pos = [(x, f32(bump(x, z)), z) for x, _, z in pos]
        w = 2 * n + 1
        idx = [v for i in range(n) for j in range(2 * n) for v in
               (i * w + j, i * w + j + 1, (i + 1) * w + j, (i + 1) * w + j, i * w + j + 1, (i + 1) * w + j + 1)]
        for data, kind, count, shape, extra in (
                (b''.join(struct.pack('<3f', *p) for p in pos), 5126, len(pos), 'VEC3',
                 dict(min=[min(p[k] for p in pos) for k in range(3)], max=[max(p[k] for p in pos) for k in range(3)])),
                (struct.pack('<' + 'I' * len(idx), *idx), 5125, len(idx), 'SCALAR', {})):
            views.append(dict(buffer=0, byteOffset=len(binary), byteLength=len(data)))
            binary.extend(data)
            accessors.append(dict(bufferView=len(views) - 1, componentType=kind, count=count, type=shape, **extra))
        meshes.append(dict(primitives=[dict(attributes=dict(POSITION=len(accessors) - 2), indices=len(accessors) - 1,
                                            material=half)]))
    doc = dict(asset={'version': '2.0'}, scene=0, scenes=[{'nodes': [0, 1]}], nodes=[{'mesh': 0}, {'mesh': 1}],
               meshes=meshes, materials=[MATERIAL, {'pbrMetallicRoughness': {'baseColorFactor': [.3, .6, .3, 1]}}],
               buffers=[{'byteLength': len(binary)}], bufferViews=views, accessors=accessors)
    data = json.dumps(doc).encode()
    data += b' ' * (-len(data) % 4)
    binary += b'\0' * (-len(binary) % 4)
    Path(path).write_bytes(b'glTF' + struct.pack('<III', 2, 28 + len(data) + len(binary), len(data)) + b'JSON' +
                           data + struct.pack('<I', len(binary)) + b'BIN\0' + binary)


class _Work:
    def __init__(self):
        self.used = 0

    def charge(self, n=1):
        self.used += n


def kernels():
    """Sol's review-4 measurement-kernel witnesses (hlod-s5-d11-review4-20261027)."""
    import collections
    import sqlite3
    from types import SimpleNamespace
    import borders
    from oracle import distance2
    out = []
    # grid-underbound: a float early-out under-reported the exact grid maximum of
    # two f32 triangles (6.5014e-9 against 6.5520e-9, across 7 * 2^-30). Both the
    # proxy and the source route must now return the exhaustive exact maximum.
    s = 2.0 ** -30
    source = [tuple(x * s for x in p) for p in [
        (390669151502336., 1822922633117696., -1261086149967872.),
        (-534404527030272., -2493613988642816., 1725066098245632.),
        (102251360157696., 477130064396288., -330076826632192.)]]
    query = [tuple(x * s for x in p) for p in [
        (-11119279., -1675592.375, -5866756.5), (-11119265., -1675596.375, -5866744.),
        (-11119253., -1675606.875, -5866728.)]]
    assert all(f32(x) == x for f in (source, query) for p in f for x in p)
    controls = borders._samples(query)
    assert len(controls) == 46
    exhaustive = math.sqrt(max(distance2(q, source) for q in controls))
    threshold = 7 * s
    assert exhaustive > threshold
    work = _Work()
    mesh = borders._Mesh([source])

    def audit():
        return SimpleNamespace(store=SimpleNamespace(work=work), stats=collections.Counter())
    a = audit()
    proxy = borders.Audit.measured(
        a, controls,
        lambda q, m2: mesh.within(q, m2, work), lambda q: mesh.distance2(q, work))
    b = audit()
    db = sqlite3.connect(':memory:')
    db.executescript('CREATE TABLE source(id INTEGER PRIMARY KEY, leaf INTEGER, data TEXT);'
                     'CREATE VIRTUAL TABLE source_box USING rtree(id, x0, x1, y0, y1, z0, z1);')
    db.execute('INSERT INTO source VALUES(1, 0, ?)', (json.dumps(dict(xyz=source)),))
    db.execute('INSERT INTO source_box VALUES(1, ?, ?, ?, ?, ?, ?)',
               tuple(v for k in range(3) for v in (min(q[k] for q in source), max(q[k] for q in source))))
    b.store.db = db
    tile = dict(lo=0, hi=1)
    routed = borders.Audit.measured(b, controls, lambda q, m2: borders.Audit.source_within(b, tile, q, m2),
                                    lambda q: distance2(q, source))
    assert proxy == routed == exhaustive, (proxy, routed, exhaustive)
    out.append(dict(name='grid-underbound', oracle='exact maximum', measured=routed, threshold=threshold,
                    skipped=a.stats['controlsBoundedBelowMax'] + b.stats['controlsBoundedBelowMax']))
    # domain-fan: n faces around one new centre were scanned n times each, uncharged.
    for n in (1024, 8192):
        centre = (0., 0., 0.)
        rim = [(f32(math.cos(i * 2 * math.pi / n)), f32(math.sin(i * 2 * math.pi / n)), 0.) for i in range(n)]
        changed = [((centre, rim[i], rim[(i + 1) % n]),) * 2 for i in range(n)]
        work = _Work()
        got = borders._Domain(changed, work).reach(set(rim), set(rim) | {centre})
        assert len(got) == n and work.used <= 16 * n + 8, (n, work.used)
        out.append(dict(name=f'domain-fan-{n}', faces=n, charged=work.used))
    return out


def native(binary, folder, archive):
    packed = subprocess.run([str(binary), 'convert', '-i', str(folder), '-o', str(archive), '--force', '--json'],
                            capture_output=True, timeout=60)
    assert packed.returncode == 0, (folder, packed.stdout[-2000:])
    checked = subprocess.run([str(binary), 'validate', str(archive), '--json', '--expect-profile', 'hlod'],
                             capture_output=True, timeout=120)
    return checked.returncode, json.loads(checked.stdout)


# Drop cases refused for lack of cap pressure: the refusal must say so (`coarseDrops`
# alone would also match a count mismatch). The oracle reaches it only after its sidecar
# stage accepted the drop.
CAP_REFUSALS = ('dropped-small', 'dropped-large', 'dropped-unreported', 'dropped-tampered-g',
                'remote-drop', 'loss-between-samples')


def run(root, binary=None, sheet_n=120):
    from oracle import audit, Failure
    root = Path(root)
    results = kernels()
    for case in generate(root):
        name = case['name']
        try:
            result = audit(root / name, root / f'{name}.source.json', border_audit=root / f'{name}.borders.jsonl',
                           triangle_cap=CAPS.get(name, 8192))
            got = None
            assert result['borders']['audited'], name
        except Failure as e:
            got, result = e.check, dict(detail=e.detail)
        assert got == case['oracleCheck'], (name, case['oracleCheck'], got, result.get('detail'))
        if name == 'chain-grid-unlabelled':
            assert 'sourceCanonical' in result['detail'], result['detail']
        if name in CAP_REFUSALS and got == 'coarseDrops':
            assert 'cap' in result['detail'], (name, result['detail'])
        entry = dict(name=name, oracle=got)
        if name in ('contracted', 'mixed-within', 'same-depth-gap'):
            assert result.get('contractedBorderArcs', 0) > 0 or got, (name, result)
        if name == 'relief':
            assert result['borders'].get('reliefCellsRederived') == 2, result['borders']
            assert result['borders'].get('reliefStepsChecked', 0) >= 4, result['borders']
        if name == 'chain-grid':
            # A0 and A1 group at frozen depth 3; P2 snaps on B's grid alone.
            assert result.get('chainLeaves') == 2, result.get('chainLeaves')
            assert result['canonical'].get('gridSourcePoints', 0) >= 1, result['canonical']
        if name == 'relief-chain':
            # Inspected through the chain: depth 2 triggers (feasibility), and depth 1's two
            # inherited items stay below the trigger (no further request).
            assert result['borders'].get('reliefChainLevels') == 2, result['borders']
            assert result['borders'].get('reliefCellsRederived') == 2, result['borders']
            assert result['borders'].get('reliefStepsChecked', 0) >= 4, result['borders']
        if binary is not None:
            code, report = native(binary, root / name, root / f'{name}.3tz')
            label = case['archiveCheck']
            if label is None:
                assert code == 0, (name, report)
                assert {'borderDisplacement', 'sameDepthBorderGap', 'terminalBorderLock',
                        'mixedDepthBorderGap'} <= set(report['checks']), name
            else:
                assert code == 3 and label in report['error']['message'], (name, label, report)
                if name in CAP_REFUSALS:
                    assert 'cap' in report['error']['message'], (name, report)
            entry['native'] = label
        results.append(entry)
    if binary is not None:
        results.append(producer(root / 'producer', binary, sheet_n))
    return results


def producer(root, binary, n=120):
    """The real producer's contracted borders pass both validators."""
    from oracle import audit
    root.mkdir(parents=True, exist_ok=True)
    source = root / 'sheet.glb'
    sheet(source, n)
    audit_dir = root / 'out.hlod-audit'
    archive = root / 'out.3tz'
    report = subprocess.run([str(binary), '--json', 'mesh', '-i', str(source), '-o', str(archive), '--jobs', '2',
                             '--scratchDir', str(root)], capture_output=True, timeout=1800,
                            env={**__import__('os').environ, 'RT_HLOD_AUDIT_DIR': str(audit_dir)})
    assert report.returncode == 0, report.stderr[-2000:]
    (root / 'report.json').write_bytes(report.stdout)
    checked = subprocess.run([str(binary), 'validate', str(archive), '--json', '--expect-profile', 'hlod'],
                             capture_output=True, timeout=600)
    census = json.loads(checked.stdout)
    assert checked.returncode == 0, census
    assert census['interfaceCensus']['contractedBorderArcs'] > 0, census['interfaceCensus']
    manifest = root / 'source.sqlite'
    made = subprocess.run([sys.executable, str(Path(__file__).with_name('source_manifest.py')), str(source),
                           str(manifest)], capture_output=True, timeout=600)
    assert made.returncode == 0, made.stderr[-2000:]
    result = audit(archive, manifest, scratch=root, border_audit=audit_dir / 'borders.jsonl',
                   producer_report=root / 'report.json')
    assert result['contractedBorderArcs'] == census['interfaceCensus']['contractedBorderArcs'], result
    assert result['contractedBorderVertices'] == census['interfaceCensus']['contractedBorderVertices'], result
    return dict(name='producer-sheet', contractedBorderArcs=result['contractedBorderArcs'],
                certificates=result['borders']['certificates'], sameDepthPairs=result['borders'].get('sameDepthPairs', 0))


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('outputdir', type=Path)
    parser.add_argument('--binary', type=Path)
    parser.add_argument('--sheet', type=int, default=120,
                        help='producer sheet size n (2n x 2n quads per half); CI uses 80, the smallest that contracts borders')
    args = parser.parse_args()
    print(json.dumps(run(args.outputdir, args.binary, args.sheet), indent=2))
