#!/usr/bin/env python3
"""Quick coarse tile controls (`mesh --coarseMode quick`): oracle and native verdicts.

Literal archives; no producer imports. Two leaves tile a 4 x 1 floor, their shared border
bending out to P = (2.25, 0.5, 0) between (2, 0, 0) and (2, 1, 0); the quick parent reduces
them to two faces over the floor's corners (every quick vertex is a leaf key) and declares
`coarse` {mode quick, surfaceTriangles 2, skirtLength 0.5} with `lastResort` {stage 3,
foldFaces 0}, as the producer does. Its skirt hangs 0.5 below each open surface edge: a face
on the reversed edge and its first corner's bottom, and a connector to the second corner's
bottom (eight faces). Unless named otherwise, `tileset.json` declares
`asset.extras.rustyTiles.coarseMode = "quick"`.

Valid in both validators (native `interfaceCensus.quickTiles`, `quickSkirtFaces` and
`quickUncoveredBorderEdges` equal the oracle's, and the three quick checks are listed):

- quick-valid; quick-skirt-removed (the surface alone, n = 2, L = 0); quick-skirt-doubled (a
  skirt face repeated: admitted only because folds are recounted on the surface alone).
- quick-fan: eight unit squares (two leaves of four), the quick surface over all of them and
  the producer's fan skirt: runs of four open border edges share their first vertex's bottom,
  each closed by a connector (18 edges, 23 faces).
- quick-nested: a quick root over a quick tile and a leaf. The inner tile's surface (the left
  leaf's rectangle) drops P, a shared border vertex 0.25 from its chord, more than G/8: it is
  admitted only because a quick tile is exempt from the border contract.
- quick-uncovered: quick-nested with the inner skirt missing under the edge (2,0)-(2,1),
  whose corners the right leaf holds: valid, and quickUncoveredBorderEdges is 1.
- quick-node-transform: the quick root's node scales by 2 and translates by (1, 0, 0).
- quick-multi-primitive: the quick root's surface faces in two primitives, its skirt in a third.
- quick-tile-transform: quick-nested with the inner tile translated by (-2^20, 2^20, -2^20)
  and its payload's node by (2^20, 2^20, 2^20) (glTF), its skirt 0.01 long. In the payload
  frame every bottom rounds to its top's f32 key; placed, they are distinct. Keys are the
  placed (common-frame) keys in both validators, distances payload-frame, with the absolute
  slack 4 ulp32(2^20) = 0.5. quick-absolute-slack hangs its bottoms 0.3 below with L = 0.01:
  admitted only by that absolute term.
- quick-external: quick-nested with the inner tile in an external tileset.
- quick-implicit: a quadtree implicit subtree over four one-square leaves at level 2, two
  quick tiles at level 1 and a quick root.
- ideal-only: an ideal root copying the leaves, no tileset declaration: neither report names
  quick.
- ideal-mode-all-quick: quick-nested under `coarseMode: "ideal"` (every coarse tile fell back).

Mixed archives (`coarseMode: "ideal"`, ideal mode's fallback): three leaves tile a 6 x 1 floor,
X = [0, 2], Y = [2, 4] and Z = [4, 6], the Y | Z border bending out to Q = (4.25, 0.5, 0). Two
ideal tiles copy X and Y (Y's copy keeps Q), a quick sibling reduces Z to its rectangle with a
skirt (dropping Q), and a quick root reduces all three. The ideal tile over Y keeps its exact
border beside its quick same-depth neighbour.

- mixed-valid: both validators pass; the census counts two quick tiles.
- mixed-skirt-removed: the quick sibling without its skirt: valid, its edge (4, 0)-(4, 1), held
  by leaf Y, is counted in quickUncoveredBorderEdges; outside the quick census and timings the
  oracle's report and native's checks and interfaceCensus equal mixed-valid's.

Refused, with the family both validators name:

- ideal-nested: an all-ideal archive whose inner tile (the left leaf's rectangle) drops P:
  native borderDisplacement; the oracle, without the audit sidecar, borderAudit. The attack
  controls below wrap it.
- quickDeclaration: n above the payload's faces, n = 0, mode "ideal", an unknown field, a
  repeated field (native refuses a repeated key in any payload JSON at decode, as invalid
  JSON, before any family reads it), a leaf declaring it, two references of one tile disagreeing;
  quick-attack-undeclared-archive (ideal-nested with both coarse tiles declaring
  {n = all, L = 0} and no tileset declaration); quick-attack-inner-undeclared (tileset
  declared "quick", the inner tile left ideal); tileset coarseMode "mixed" and 1;
  ideal-mode-no-quick (ideal-only declaring "ideal": no fallback occurred); mixed-undeclared
  (mixed-valid with no tileset declaration); mixed-mode-mixed (coarseMode "mixed").
- quickSkirt: L above 2 G; a bottom corner 0.75 below its top (beyond L); skirt faces with
  L = 0; a skirt face whose corners are all surface vertices; one with no surface corner;
  one whose two surface corners are an interior edge; one along an open edge in the surface's
  own direction; a connector whose surface corner is interior; bottoms 0.6 below in the
  translated frame (beyond L + 0.5); a fan run of six (its last face
  five open edges from the run's first vertex); a bottom within L of nothing.
- quickRegion: an ideal root over a quick tile (the attack with the root left undeclared),
  the same across an external tileset and inside an implicit subtree; a quick root declaring
  descendantRecovery; an ideal recovering root over a quick tile; mixed-ideal-parent (the mixed
  archive with an ideal root copying the leaves over the quick sibling); mixed-recovery (an
  ideal tile of the mixed archive, away from the quick region, declaring descendantRecovery).
- The ideal border family beside a quick neighbour: mixed-ideal-border-dropped (the ideal tile
  over Y as two unit squares, dropping Q from the border it shares with the quick sibling:
  native borderDisplacement, the oracle borderAudit, as ideal-nested); mixed-ideal-border-moved
  (Q moved to (4.25, 0.5, 0.25) on the ideal tile, a vertex no leaf holds: both validators
  interfaceSegments, the chord (4, 0)-(4, 1) of the exact leaf arc through Q missing).
- triangleCap: a quick payload whose surface and skirt together exceed 8,192.

Both the oracle and, with --binary, native validation must agree.
"""
import argparse
import copy
import json
from pathlib import Path
import struct
import subprocess

import controls
from exact_controls import payload, tile

G = 1.0
L = 0.5
BIG = 2.0 ** 20


def square(i):
    return [[[i, 0, 0], [i + 1, 0, 0], [i + 1, 1, 0]], [[i, 0, 0], [i + 1, 1, 0], [i, 1, 0]]]


def squares(a, b):
    return [f for i in range(a, b) for f in square(i)]


P = [2.25, 0.5, 0]
LEFT = square(0) + [[[1, 0, 0], [2, 0, 0], P], [[1, 0, 0], P, [2, 1, 0]], [[1, 0, 0], [2, 1, 0], [1, 1, 0]]]
RIGHT = [[[2, 0, 0], [3, 0, 0], P], [[3, 0, 0], [3, 1, 0], P], [[3, 1, 0], [2, 1, 0], P]] + square(3)


def surface(x0, x1):
    return [[[x0, 0, 0], [x1, 0, 0], [x1, 1, 0]], [[x0, 0, 0], [x1, 1, 0], [x0, 1, 0]]]


def down(p, length=L):
    return [p[0], p[1], p[2] - length]


def hang(faces, length=L, deeper=None, skip=()):
    """A skirt under the faces' open edges: [b, a, a'] and the connector [b, a', b'], with
    x' = x - (0, 0, length); `deeper` hangs one corner's bottom 1.5 times as far; edges in
    `skip` (as (a, b) tuples) get none."""
    uses = {}
    for f in faces:
        for j in range(3):
            a, b = tuple(f[j]), tuple(f[(j + 1) % 3])
            uses[frozenset((a, b))] = uses.get(frozenset((a, b)), 0) + 1
    out = []
    for f in faces:
        for j in range(3):
            a, b = tuple(f[j]), tuple(f[(j + 1) % 3])
            if uses[frozenset((a, b))] != 1 or frozenset((a, b)) in {frozenset(e) for e in skip}:
                continue

            def low(p):
                return [p[0], p[1], p[2] - length * (1.5 if deeper == p else 1)]
            out.append([list(b), list(a), low(a)])
            out.append([list(b), low(a), low(b)])
    return out


def strip_loop(k):
    """The open border of `squares(0, k)` in the surface's direction."""
    return [[i, 0, 0] for i in range(k + 1)] + [[i, 1, 0] for i in range(k, -1, -1)]


def fan(chain, run, length=L):
    """The producer's fan skirt along a closed chain: runs of `run` edges share their first
    vertex's bottom, each closed by a connector to its last vertex's bottom."""
    n, out, start = len(chain), [], 0
    while start < n:
        end = min(start + run, n)
        bottom = down(chain[start], length)
        out += [[chain[(j + 1) % n], chain[j], bottom] for j in range(start, end)]
        last = chain[end % n]
        out.append([last, bottom, down(last, length)])
        start = end
    return out


def edit(data, change):
    """Re-pack a GLB after `change(doc, binary)` edits its JSON and binary chunk in place."""
    length = int.from_bytes(data[12:16], 'little')
    doc, binary = json.loads(data[20:20 + length]), bytearray(data[28 + length:])
    raw = change(doc, binary)
    doc['buffers'][0]['byteLength'] = len(binary)
    text = raw if raw is not None else json.dumps(doc, separators=(',', ':')).encode()
    text += b' ' * (-len(text) % 4)
    binary.extend(bytes(-len(binary) % 4))
    return (b'glTF' + struct.pack('<III', 2, 28 + len(text) + len(binary), len(text)) + b'JSON' + text
            + struct.pack('<I', len(binary)) + b'BIN\0' + bytes(binary))


def declare(data, coarse=None, stage=3, recovery=False, repeat=None):
    """Adds rustyTiles extras; `repeat` writes the named coarse field twice (same value)."""
    def change(doc, binary):
        extras = {}
        if stage is not None:
            extras['lastResort'] = {'stage': stage, 'foldFaces': 0}
        if coarse is not None:
            extras['coarse'] = coarse
        if recovery:
            extras['descendantRecovery'] = 1
        if extras:
            doc['asset'].setdefault('extras', {})['rustyTiles'] = extras
        if repeat is None:
            return None
        text = json.dumps(doc, separators=(',', ':'))
        field = f'"{repeat}":' + json.dumps(coarse[repeat], separators=(',', ':'))
        assert text.count(field) == 1
        return text.replace(field, field + ',' + field).encode()
    return edit(data, change)


def split(data, ranges):
    """One primitive per face range, sharing the attributes, each with its own indices."""
    def change(doc, binary):
        primitive = doc['meshes'][0]['primitives'][0]
        primitives = []
        # The first range keeps the original indices accessor (no accessor goes unused).
        assert ranges[0][0] == 0
        doc['accessors'][primitive['indices']]['count'] = 3 * ranges[0][1]
        primitives.append(copy.deepcopy(primitive))
        for a, b in ranges[1:]:
            binary.extend(bytes(-len(binary) % 4))
            data = struct.pack(f'<{3 * (b - a)}I', *range(3 * a, 3 * b))
            doc['bufferViews'].append(dict(buffer=0, byteOffset=len(binary), byteLength=len(data)))
            binary.extend(data)
            doc['accessors'].append(dict(bufferView=len(doc['bufferViews']) - 1, componentType=5125,
                                         type='SCALAR', count=3 * (b - a)))
            primitives.append(dict(copy.deepcopy(primitive), indices=len(doc['accessors']) - 1))
        doc['meshes'][0]['primitives'] = primitives
    return edit(data, change)


def node(data, **transform):
    def change(doc, binary):
        doc['nodes'][0].update(transform)
    return edit(data, change)


def quick(faces, skirt, n=None, length=L, leaf=False, recovery=False, repeat=None, shape=None, **fields):
    """A quick payload; `shape(raw payload)` edits the GLB before the declaration."""
    coarse = dict(mode='quick', surfaceTriangles=len(faces) if n is None else n, skirtLength=length)
    coarse.update(fields)
    data = payload(faces + skirt, leaf=leaf)
    if shape is not None:
        data = shape(data)
    return declare(data, coarse, recovery=recovery, repeat=repeat)


def ideal(faces, **kwargs):
    return declare(payload(faces, leaf=False), stage=None, **kwargs)


def source(path, faces):
    path.write_text(json.dumps({'triangles': {f'0,0,0,{i}': dict(
        xyz=t, vertices=[i * 3 + k for k in range(3)], expanded_ordinal=0, material_index=0,
        material=controls.MATERIALS[0], normals=controls.NORMALS, uvs=controls.UVS)
        for i, t in enumerate(faces)}}, separators=(',', ':')) + '\n')


def tileset(root, mode='quick', g=G):
    asset = {'version': '1.1'}
    if mode is not None:
        asset['extras'] = {'rustyTiles': {'coarseMode': mode}}
    return json.dumps(dict(asset=asset, geometricError=g, root=root), separators=(',', ':'))


# The mixed archive's leaves: X = [0, 2], Y = [2, 4], Z = [4, 6], the Y | Z border through Q.
Q = [4.25, 0.5, 0]
X = squares(0, 2)
Y = square(2) + [[[3, 0, 0], [4, 0, 0], Q], [[3, 0, 0], Q, [4, 1, 0]], [[3, 0, 0], [4, 1, 0], [3, 1, 0]]]
Z = [[[4, 0, 0], [5, 0, 0], Q], [[5, 0, 0], [5, 1, 0], Q], [[5, 1, 0], [4, 1, 0], Q]] + square(5)


def generate(root):
    root = Path(root)
    root.mkdir(parents=True, exist_ok=True)
    cases = []
    top = surface(0, 4)
    skirt = hang(top)
    inner = surface(0, 2)
    whole = squares(0, 8)

    def case(name, coarse, check=None, reason=None, g=G, left=None, children=None, files=(), mode='quick',
             leaves=(LEFT, RIGHT), census=None, document=None):
        folder = root / name
        folder.mkdir(exist_ok=True)
        if document is None:
            (folder / 'left.glb').write_bytes(left or payload(leaves[0], leaf=True))
            (folder / 'right.glb').write_bytes(payload(leaves[1], leaf=True, first=len(leaves[0])))
            root_tile = tile(None, children or [tile('left.glb'), tile('right.glb')])
            for mine, given in zip(root_tile['children'], children or []):
                if 'transform' in given:
                    # A transformed child keeps its own (local-frame) box.
                    mine['boundingVolume'] = given['boundingVolume']
            if isinstance(coarse, bytes):
                (folder / 'coarse.glb').write_bytes(coarse)
                root_tile['content'] = {'uri': 'coarse.glb'}
            else:
                root_tile['contents'] = [{'uri': u} for u in coarse]
            root_tile['geometricError'] = g
            document = tileset(root_tile, mode, g)
        for member, data in files:
            (folder / member).write_bytes(data if isinstance(data, bytes) else data.encode())
        (folder / 'tileset.json').write_text(document)
        source(root / (name + '-source.json'), [f for part in leaves for f in part])
        cases.append(dict(name=name, check=check, reason=reason, source=name + '-source.json', census=census))

    def below(uri, child=None):
        # A tile over the left leaf, at the root's G.
        return [dict(tile(uri, [tile('left.glb')]), geometricError=G) if child is None else child, tile('right.glb')]

    def census(tiles, faces, uncovered=0):
        return dict(quickTiles=tiles, quickSkirtFaces=faces, quickUncoveredBorderEdges=uncovered)

    # Valid.
    case('quick-valid', quick(top, skirt), census=census(1, 8))
    case('quick-skirt-removed', quick(top, [], length=0), census=census(1, 0))
    case('quick-skirt-doubled', quick(top, skirt + [skirt[0]]), census=census(1, 9))
    case('quick-fan', quick(whole, fan(strip_loop(8), 4)), leaves=(squares(0, 4), squares(4, 8)),
         census=census(1, 23))
    case('quick-nested', quick(top, skirt), children=below('inner.glb'),
         files=[('inner.glb', quick(inner, hang(inner)))], census=census(2, 16))
    case('quick-uncovered', quick(top, skirt), children=below('inner.glb'),
         files=[('inner.glb', quick(inner, hang(inner, skip=[((2, 0, 0), (2, 1, 0))])))], census=census(2, 14, 1))
    # Node: x' = 2 x + (1, 0, 0), so the authored positions are (x - (1, 0, 0)) / 2.
    halve = lambda faces: [[[(p[0] - 1) / 2, p[1] / 2, p[2] / 2] for p in f] for f in faces]
    case('quick-node-transform', quick(halve(top), halve(skirt), length=L,
                                       shape=lambda d: node(d, translation=[1, 0, 0], scale=[2, 2, 2])),
         census=census(1, 8))
    case('quick-multi-primitive', quick(top, skirt, shape=lambda d: split(d, [(0, 1), (1, 2), (2, 2 + len(skirt))])),
         census=census(1, 8))
    # The inner tile and its leaf live BIG away in their own frames (glTF Y-up: a glTF
    # translation (t, t, t) is a tile translation (t, -t, t)).
    shift = lambda faces, t: [[[v + t for v in p] for p in f] for f in faces]
    box = lambda c: {'box': [c[0], c[1], c[2], 40000, 0, 0, 0, 40000, 0, 0, 0, 40000]}
    far_leaf = dict(tile('left.glb'), boundingVolume=box([20000 + BIG, -BIG, BIG]))
    far = dict(tile('inner.glb'), geometricError=G, transform=[1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, -BIG, BIG, -BIG, 1],
               boundingVolume=box([20000 + BIG, -BIG, BIG]), children=[far_leaf])
    def far_case(name, hung, check=None, reason=None, counts=None):
        case(name, quick(top, skirt), check, reason, children=below(None, far), census=counts,
             left=payload(shift(LEFT, BIG), leaf=True),
             files=[('inner.glb', quick(inner, hang(inner, hung), length=0.01,
                                        shape=lambda d: node(d, translation=[BIG, BIG, BIG])))])
    far_case('quick-tile-transform', 0.01, counts=census(2, 16))
    # The same with L = 0.01 and the bottoms 0.3 below: within L + 4 ulp32(2^20) = L + 0.5.
    far_case('quick-absolute-slack', 0.3, counts=census(2, 16))
    link = dict(tile(), geometricError=G, content={'uri': 'inner.json'})
    link.pop('refine')
    external = tileset(dict(tile('inner.glb', [tile('left.glb')]), geometricError=G), mode=None)
    case('quick-external', quick(top, skirt), children=below(None, link), census=census(2, 16),
         files=[('inner.glb', quick(inner, hang(inner))), ('inner.json', external)])

    def implicit(name, top_payload, check=None, reason=None, counts=None):
        # Quadtree over x [0, 4], y [0, 2] (tile frame; glTF z = -y), z [-0.5, 1.5]: level 2
        # holds one square per x cell at y index 0, level 1 two quick tiles, level 0 the root.
        r = dict(boundingVolume={'box': [2, 1, 0.5, 2, 0, 0, 0, 1, 0, 0, 0, 1]}, geometricError=G, refine='REPLACE',
                 content={'uri': '{level}-{x}-{y}.glb'},
                 implicitTiling=dict(subdivisionScheme='QUADTREE', subtreeLevels=3, availableLevels=3,
                                     subtrees={'uri': '{level}-{x}-{y}.subtree'}))
        subtree = dict(buffers=[{'byteLength': 11}],
                       bufferViews=[dict(buffer=0, byteOffset=0, byteLength=3), dict(buffer=0, byteOffset=8, byteLength=3)],
                       tileAvailability={'bitstream': 0}, contentAvailability=[{'bitstream': 1}],
                       childSubtreeAvailability={'constant': 0})
        data = json.dumps(subtree, separators=(',', ':')).encode()
        data += b' ' * (-len(data) % 8)
        # Bits 0 (root), 1-2 (level 1 Morton 0, 1), 5, 6, 9, 10 (level 2 Morton 0, 1, 4, 5).
        bits = bytes([0x67, 0x06, 0]) + bytes(5)
        files = [('0-0-0.subtree', b'subt' + struct.pack('<IQQ', 1, len(data), 16) + data + bits + bits),
                 ('0-0-0.glb', top_payload),
                 ('1-0-0.glb', quick(inner, hang(inner))), ('1-1-0.glb', quick(surface(2, 4), hang(surface(2, 4))))]
        files += [(f'2-{x}-0.glb', payload(square(x), leaf=True, first=2 * x)) for x in range(4)]
        folder = root / name
        folder.mkdir(exist_ok=True)
        case(name, None, check, reason, files=files, leaves=(squares(0, 2), squares(2, 4)), census=counts,
             document=tileset(r))
    implicit('quick-implicit', quick(top, skirt), counts=census(3, 24))
    case('ideal-only', ideal(LEFT + RIGHT), mode=None)
    case('ideal-mode-all-quick', quick(top, skirt), children=below('inner.glb'), mode='ideal',
         files=[('inner.glb', quick(inner, hang(inner)))], census=census(2, 16))
    case('ideal-mode-no-quick', ideal(LEFT + RIGHT), 'quickDeclaration', 'no coarse tile is quick', mode='ideal')

    def mixed(name, check=None, reason=None, mode='ideal', top_payload=None, a=None, b=None, c=None, counts=None):
        """Leaves X, Y, Z; tiles a (ideal over X), b (ideal over Y), c (quick over Z) under a
        quick root, unless replaced."""
        whole = surface(0, 6)
        sibling = surface(4, 6)
        files = [('x.glb', payload(X, leaf=True)), ('y.glb', payload(Y, leaf=True, first=len(X))),
                 ('z.glb', payload(Z, leaf=True, first=len(X) + len(Y))),
                 ('a.glb', a or ideal(X)), ('b.glb', b or ideal(Y)), ('c.glb', c or quick(sibling, hang(sibling))),
                 ('coarse.glb', top_payload or quick(whole, hang(whole)))]
        r = tile(None, [dict(tile(t + '.glb', [tile(leaf + '.glb')]), geometricError=G)
                        for t, leaf in (('a', 'x'), ('b', 'y'), ('c', 'z'))])
        r['content'] = {'uri': 'coarse.glb'}
        r['geometricError'] = G
        case(name, None, check, reason, files=files, leaves=(X, Y, Z), census=counts, document=tileset(r, mode))
    sibling = surface(4, 6)
    mixed('mixed-valid', counts=census(2, 16))
    mixed('mixed-skirt-removed', c=quick(sibling, [], length=0), counts=census(2, 8, 1))
    mixed('mixed-ideal-parent', 'quickRegion', 'is not quick', top_payload=ideal(X + Y + Z))
    mixed('mixed-undeclared', 'quickDeclaration', 'tileset.json does not declare', mode=None)
    mixed('mixed-mode-mixed', 'quickDeclaration', 'not the string', mode='mixed')
    mixed('mixed-recovery', 'quickRegion', 'declares descendantRecovery in an archive declaring coarseMode',
          a=ideal(X, recovery=True))
    mixed('mixed-ideal-border-dropped', ('borderAudit', 'borderDisplacement'), b=ideal(squares(2, 4)))
    moved = [[[p[0], p[1], 0.25] if p == Q else p for p in f] for f in Y]
    mixed('mixed-ideal-border-moved', 'interfaceSegments', b=ideal(moved))
    # The border contract binds an ideal tile; the attack declares it quick.
    case('ideal-nested', ideal(LEFT + RIGHT), ('borderAudit', 'borderDisplacement'), children=below('inner.glb'),
         mode=None, files=[('inner.glb', ideal(inner))])
    case('quick-attack-undeclared-archive', quick(LEFT + RIGHT, [], length=0), 'quickDeclaration',
         'tileset.json does not declare', children=below('inner.glb'), mode=None,
         files=[('inner.glb', quick(inner, [], length=0))])
    case('quick-attack-inner-undeclared', quick(top, skirt), 'quickDeclaration', 'does not declare coarse',
         children=below('inner.glb'), files=[('inner.glb', ideal(inner))])
    case('quick-tileset-mode-mixed', quick(top, skirt), 'quickDeclaration', 'not the string', mode='mixed')
    case('quick-tileset-mode-number', quick(top, skirt), 'quickDeclaration', 'not the string', mode=1)
    # quickDeclaration
    case('quick-n-above-faces', quick(top, skirt, n=len(top + skirt) + 1), 'quickDeclaration', 'exceeds')
    case('quick-n-zero', quick(top, skirt, n=0), 'quickDeclaration', 'not {mode')
    case('quick-mode-ideal', quick(top, skirt, mode='ideal'), 'quickDeclaration', 'not {mode')
    case('quick-unknown-field', quick(top, skirt, extra=1), 'quickDeclaration', 'not {mode')
    # Native refuses a repeated key in any payload JSON at decode (content integrity) before
    # any family reads it; the oracle, whose parser keeps the last value, refuses it here.
    case('quick-repeated-field', quick(top, skirt, repeat='mode'), ('quickDeclaration', 'invalid JSON'),
         ('not {mode', 'duplicate decoded JSON key'))
    case('quick-on-leaf', quick(top, skirt), 'quickDeclaration', 'leaf tile',
         left=declare(payload(LEFT, leaf=True), dict(mode='quick', surfaceTriangles=len(LEFT), skirtLength=0),
                      stage=None))
    case('quick-references-disagree', ['coarse.glb', 'surface.glb'], 'quickDeclaration', 'payloads disagree',
         files=[('coarse.glb', quick(top, skirt)), ('surface.glb', quick(top, [], length=0))])
    # quickSkirt
    case('quick-skirt-beyond-2g', quick(top, hang(top, 2.5), length=2.5), 'quickSkirt', 'exceeds 2 G')
    case('quick-bottom-beyond-l', quick(top, hang(top, deeper=(4, 1, 0))), 'quickSkirt', 'farther than')
    case('quick-skirt-zero-length', quick(top, skirt, length=0), 'quickSkirt', 'skirtLength 0')
    case('quick-skirt-on-surface', quick(top, skirt + [[[4, 0, 0], [0, 0, 0], [0, 1, 0]]]), 'quickSkirt',
         'every corner on the surface')
    case('quick-skirt-no-surface-corner', quick(top, skirt + [[down(p) for p in top[0]]]), 'quickSkirt',
         'no surface corner')
    case('quick-skirt-interior-edge', quick(top, skirt + [[[4, 1, 0], [0, 0, 0], down([0, 0, 0])]]), 'quickSkirt',
         'not an open surface edge')
    case('quick-skirt-along', quick(top, skirt + [[[0, 0, 0], [4, 0, 0], down([0, 0, 0])]]), 'quickSkirt',
         'not reversed')
    around = [[[0, 0, 0], [4, 0, 0], P], [[4, 0, 0], [4, 1, 0], P], [[4, 1, 0], [0, 1, 0], P], [[0, 1, 0], [0, 0, 0], P]]
    case('quick-connector-interior', quick(around, hang(around) + [[P, down([0, 0, 0]), down([4, 0, 0])]]),
         'quickSkirt', 'surface corner is on no open surface edge')
    case('quick-fan-run-six', quick(whole, fan(strip_loop(8), 6)), 'quickSkirt', 'within 4 open edges',
         leaves=(squares(0, 4), squares(4, 8)))
    lost = fan(strip_loop(8), 4)
    lost[0][2] = [-3, -3, -3]
    far_case('quick-beyond-absolute-slack', 0.6, 'quickSkirt', 'farther than')
    case('quick-bottom-near-nothing', quick(whole, lost), 'quickSkirt', 'farther than',
         leaves=(squares(0, 4), squares(4, 8)))
    # quickRegion
    case('quick-ideal-parent', ideal(LEFT + RIGHT), 'quickRegion', 'is not quick', children=below('inner.glb'),
         files=[('inner.glb', quick(inner, hang(inner)))])
    ideal_link = copy.deepcopy(link)
    case('quick-region-external', ideal(LEFT + RIGHT), 'quickRegion', 'is not quick', children=below(None, ideal_link),
         files=[('inner.glb', quick(inner, hang(inner))), ('inner.json', external)])
    implicit('quick-region-implicit', ideal(squares(0, 4)), 'quickRegion', 'is not quick')
    case('quick-recovery-root', quick(top, skirt, recovery=True), 'quickRegion',
         'declares descendantRecovery in an archive declaring coarseMode')
    case('quick-recovery-parent', ideal(LEFT + RIGHT, recovery=True), 'quickRegion',
         'declares descendantRecovery in an archive declaring coarseMode',
         children=below('inner.glb'), files=[('inner.glb', quick(inner, hang(inner)))])
    # The cap applies to surface and skirt together.
    case('quick-faces-past-cap', quick(top, (skirt * 1024)[:8192 - len(top) + 1]), 'triangleCap', '8193')
    return cases


QUICK = ('quickTiles', 'quickSkirtFaces', 'quickUncoveredBorderEdges')


def reported(census):
    """The quick census as a report states it: counts absent at zero, the uncovered edges
    whenever a quick tile is present."""
    out = {k: census[k] for k in QUICK[:2] if census.get(k)}
    if census.get('quickTiles'):
        out[QUICK[2]] = census[QUICK[2]]
    return out


def run(root, binary=None):
    from oracle import audit, Failure
    root = Path(root)
    results, oracles, natives = [], {}, {}
    for c in generate(root):
        folder = root / c['name']
        result = None
        try:
            result = audit(folder, root / c['source'], scratch=root, work_limit=20_000_000)
            assert c['check'] is None, (c['name'], 'passed')
            oracle = 'pass'
        except Failure as e:
            want = c['check'][0] if isinstance(c['check'], tuple) else c['check']
            reason = c['reason'][0] if isinstance(c['reason'], tuple) else c['reason'] or ''
            assert e.check == want and reason in e.detail, (c['name'], e.check, e.detail)
            oracle = e.check
        if result is not None:
            oracles[c['name']] = result
            census = {k: result[k] for k in QUICK if k in result}
            assert census == (c['census'] or {}), (c['name'], census)
        native = 'not run'
        if binary:
            archive = folder.with_suffix('.3tz')
            packed = subprocess.run([str(binary), 'convert', '-i', str(folder), '-o', str(archive), '--force', '--json'],
                                    capture_output=True, timeout=30)
            assert packed.returncode == 0, (c['name'], packed.stderr[-2000:])
            checked = subprocess.run([str(binary), 'validate', str(archive), '--json', '--expect-profile', 'hlod'],
                                     capture_output=True, timeout=60)
            report = json.loads(checked.stdout)
            if c['check']:
                message = report['error']['message']
                want = c['check'][1] if isinstance(c['check'], tuple) else c['check']
                assert checked.returncode == 3, (c['name'], report)
                reason = c['reason'][1] if isinstance(c['reason'], tuple) else c['reason'] or ''
                assert message.startswith(want) and reason in message, (c['name'], message)
                native = message.split(':')[0]
            else:
                assert checked.returncode == 0 and report['ok'], (c['name'], report)
                interface = report['interfaceCensus']
                # Census fields agree with the oracle's, field by field.
                assert {k: interface[k] for k in QUICK if k in interface} == reported(census), (
                    c['name'], interface, census)
                listed = {'quickDeclaration', 'quickSkirt', 'quickRegion'} & set(report['checks'])
                assert listed == (set() if c['name'] == 'ideal-only' else
                                  {'quickDeclaration', 'quickSkirt', 'quickRegion'}), (c['name'], listed)
                # The ideal side: the checks run and the interface census (the archive's
                # bytes, sizes and scaled limits differ with the skirt).
                natives[c['name']] = dict(checks=report['checks'], interfaceCensus=interface)
                native = 'pass'
        results.append(dict(name=c['name'], oracle=oracle, native=native))
    # Removing the quick sibling's skirt leaves the ideal side unchanged.
    for reports in (oracles, natives) if binary else (oracles,):
        a, b = (unskirted(reports[n]) for n in ('mixed-valid', 'mixed-skirt-removed'))
        assert a == b, ('mixed-skirt-removed', a, b)
    return results


def unskirted(value):
    """A report less the quick census and its timings (fields named ``...Seconds``)."""
    if isinstance(value, dict):
        return {k: unskirted(v) for k, v in value.items() if k not in QUICK and not k.endswith('Seconds')}
    if isinstance(value, list):
        return [unskirted(v) for v in value]
    return value


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('outputdir', type=Path)
    parser.add_argument('--binary', type=Path)
    args = parser.parse_args()
    print(json.dumps(run(args.outputdir, args.binary), indent=2))
