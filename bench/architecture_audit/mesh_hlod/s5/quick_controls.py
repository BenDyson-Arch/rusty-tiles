#!/usr/bin/env python3
"""Quick coarse tile controls (`mesh --coarseMode quick`): oracle and native verdicts.

Literal archives; no producer imports. Two leaves tile a 4 x 1 floor, their shared border
bending out to P = (2.25, 0.5, 0) between (2, 0, 0) and (2, 1, 0); the quick parent reduces
them to two faces over the floor's corners (every quick vertex is a leaf key) and declares `coarse` {mode quick, surfaceTriangles 2, skirtLength 0.5} with
`lastResort` {stage 3, foldFaces 0}, as the producer does. Its skirt hangs 0.5 below each
open surface edge: a face on the reversed edge and its first corner's bottom, and a
connector to the second corner's bottom (eight faces).

- quick-valid: both validators pass, and native `interfaceCensus.quickTiles` and
  `quickSkirtFaces` equal the oracle's, with the three quick checks listed.
- quick-skirt-removed: the surface alone (n = 2 faces, L = 0): still valid.
- quick-skirt-along: a further skirt face running along a surface edge's own direction:
  valid, since folds are recounted on the surface alone (counted with the skirt, that edge
  would be a fold against the declared foldFaces 0).
- quick-nested: a quick root over a quick tile and a leaf: valid. The inner tile's surface
  (the left leaf's rectangle) drops P, a shared border vertex 0.25 from its chord, more
  than G/8: it is admitted only because a quick tile is exempt from the border contract.
- ideal-nested: the same archive with the inner payload undeclared (its surface alone) is
  refused by the border contract (native borderDisplacement; the oracle, without the
  audit sidecar, borderAudit).
- ideal-only: an ideal root copying the leaves: valid, and neither report names quick.
- Refused as quickDeclaration: n above the payload's faces, n = 0, mode "ideal", an
  unknown field, a leaf declaring it, and two references of one tile disagreeing.
- Refused as quickSkirt: L above 2 G, a bottom corner 0.75 below its top (beyond L), a
  skirt face whose corners are all surface vertices, and skirt faces with L = 0.
- Refused as quickRegion: an ideal root over a quick tile.
- Refused as triangleCap: a quick payload whose surface and skirt together exceed 8,192.

Both the oracle and, with --binary, native validation must agree.
"""
import argparse
import json
from pathlib import Path
import struct
import subprocess

import controls
from exact_controls import payload, tile

G = 1.0
L = 0.5


def square(i):
    return [[[i, 0, 0], [i + 1, 0, 0], [i + 1, 1, 0]], [[i, 0, 0], [i + 1, 1, 0], [i, 1, 0]]]


P = [2.25, 0.5, 0]
LEFT = square(0) + [[[1, 0, 0], [2, 0, 0], P], [[1, 0, 0], P, [2, 1, 0]], [[1, 0, 0], [2, 1, 0], [1, 1, 0]]]
RIGHT = [[[2, 0, 0], [3, 0, 0], P], [[3, 0, 0], [3, 1, 0], P], [[3, 1, 0], [2, 1, 0], P]] + square(3)


def surface(x0, x1):
    return [[[x0, 0, 0], [x1, 0, 0], [x1, 1, 0]], [[x0, 0, 0], [x1, 1, 0], [x0, 1, 0]]]


def hang(faces, length=L, deeper=None):
    """A skirt under the faces' open edges: [b, a, a'] and the connector [b, a', b'], with
    x' = x - (0, 0, length); `deeper` hangs one corner's bottom 1.5 times as far."""
    uses = {}
    for f in faces:
        for j in range(3):
            a, b = tuple(f[j]), tuple(f[(j + 1) % 3])
            uses[frozenset((a, b))] = uses.get(frozenset((a, b)), 0) + 1
    out = []
    for f in faces:
        for j in range(3):
            a, b = tuple(f[j]), tuple(f[(j + 1) % 3])
            if uses[frozenset((a, b))] != 1:
                continue

            def down(p):
                return [p[0], p[1], p[2] - length * (1.5 if deeper == p else 1)]
            out.append([list(b), list(a), down(a)])
            out.append([list(b), down(a), down(b)])
    return out


def declare(data, coarse=None, stage=3):
    length = int.from_bytes(data[12:16], 'little')
    doc, binary = json.loads(data[20:20 + length]), data[28 + length:]
    extras = {}
    if stage is not None:
        extras['lastResort'] = {'stage': stage, 'foldFaces': 0}
    if coarse is not None:
        extras['coarse'] = coarse
    if extras:
        doc['asset'].setdefault('extras', {})['rustyTiles'] = extras
    text = json.dumps(doc, separators=(',', ':')).encode()
    text += b' ' * (-len(text) % 4)
    return (b'glTF' + struct.pack('<III', 2, 28 + len(text) + len(binary), len(text)) + b'JSON' + text
            + struct.pack('<I', len(binary)) + b'BIN\0' + binary)


def quick(faces, skirt, n=None, length=L, **fields):
    coarse = dict(mode='quick', surfaceTriangles=len(faces) if n is None else n, skirtLength=length)
    coarse.update(fields)
    return declare(payload(faces + skirt, leaf=False), coarse)


def source(path, faces):
    path.write_text(json.dumps({'triangles': {f'0,0,0,{i}': dict(
        xyz=t, vertices=[i * 3 + k for k in range(3)], expanded_ordinal=0, material_index=0,
        material=controls.MATERIALS[0], normals=controls.NORMALS, uvs=controls.UVS)
        for i, t in enumerate(faces)}}, separators=(',', ':')) + '\n')


def generate(root):
    root = Path(root)
    root.mkdir(parents=True, exist_ok=True)
    cases = []
    top = surface(0, 4)
    skirt = hang(top)

    def case(name, coarse, check=None, reason=None, g=G, left=None, children=None, files=()):
        folder = root / name
        folder.mkdir(exist_ok=True)
        (folder / 'left.glb').write_bytes(left or payload(LEFT, leaf=True))
        (folder / 'right.glb').write_bytes(payload(RIGHT, leaf=True, first=len(LEFT)))
        for member, data in files:
            (folder / member).write_bytes(data)
        root_tile = tile(None, children or [tile('left.glb'), tile('right.glb')])
        if isinstance(coarse, bytes):
            (folder / 'coarse.glb').write_bytes(coarse)
            root_tile['content'] = {'uri': 'coarse.glb'}
        else:
            root_tile['contents'] = [{'uri': u} for u in coarse]
        root_tile['geometricError'] = g
        (folder / 'tileset.json').write_text(json.dumps(dict(asset={'version': '1.1'}, geometricError=g,
                                                             root=root_tile), separators=(',', ':')))
        source(root / (name + '-source.json'), LEFT + RIGHT)
        cases.append(dict(name=name, check=check, reason=reason, source=name + '-source.json'))

    case('quick-valid', quick(top, skirt))
    case('quick-skirt-removed', quick(top, [], length=0))
    case('quick-skirt-along', quick(top, skirt + [[[0, 0, 0], [4, 0, 0], [0, 0, -L]]]))
    inner = surface(0, 2)

    def below(uri):
        # A quick tile over the left leaf, at the root's G.
        return [dict(tile(uri, [tile('left.glb')]), geometricError=G), tile('right.glb')]
    case('quick-nested', quick(top, skirt), children=below('inner.glb'),
        files=[('inner.glb', quick(inner, hang(inner)))])
    case('ideal-nested', quick(top, skirt), ('borderAudit', 'borderDisplacement'), children=below('inner.glb'),
         files=[('inner.glb', declare(payload(inner, leaf=False), stage=None))])
    case('ideal-only', declare(payload(LEFT + RIGHT, leaf=False), stage=None))
    # quickDeclaration
    case('quick-n-above-faces', quick(top, skirt, n=len(top + skirt) + 1), 'quickDeclaration', 'exceeds')
    case('quick-n-zero', quick(top, skirt, n=0), 'quickDeclaration', 'not {mode')
    case('quick-mode-ideal', quick(top, skirt, mode='ideal'), 'quickDeclaration', 'not {mode')
    case('quick-unknown-field', quick(top, skirt, extra=1), 'quickDeclaration', 'not {mode')
    case('quick-on-leaf', quick(top, skirt), 'quickDeclaration', 'leaf tile',
         left=declare(payload(LEFT, leaf=True), dict(mode='quick', surfaceTriangles=len(LEFT), skirtLength=0),
                      stage=None))
    case('quick-references-disagree', ['coarse.glb', 'surface.glb'], 'quickDeclaration', 'payloads disagree',
         files=[('coarse.glb', quick(top, skirt)), ('surface.glb', quick(top, [], length=0))])
    # quickSkirt
    case('quick-skirt-beyond-2g', quick(top, hang(top, 2.5), length=2.5), 'quickSkirt', 'exceeds 2 G')
    case('quick-bottom-beyond-l', quick(top, hang(top, deeper=(4, 1, 0))), 'quickSkirt', 'farther than')
    case('quick-skirt-on-surface', quick(top, skirt + [[[4, 0, 0], [0, 0, 0], [0, 1, 0]]]), 'quickSkirt',
         'every corner on the surface')
    case('quick-skirt-zero-length', quick(top, skirt, length=0), 'quickSkirt', 'skirtLength 0')
    # quickRegion
    case('quick-ideal-parent', declare(payload(LEFT + RIGHT, leaf=False), stage=None), 'quickRegion',
         'nearest content ancestor', children=below('inner.glb'),
         files=[('inner.glb', quick(inner, hang(inner)))])
    # The cap applies to surface and skirt together.
    case('quick-faces-past-cap', quick(top, (skirt * 1024)[:8192 - len(top) + 1]), 'triangleCap', '8193')
    return cases


def run(root, binary=None):
    from oracle import audit, Failure
    root = Path(root)
    results = []
    for c in generate(root):
        folder = root / c['name']
        result = None
        try:
            result = audit(folder, root / c['source'], scratch=root, work_limit=20_000_000)
            assert c['check'] is None, (c['name'], 'passed')
            oracle = 'pass'
        except Failure as e:
            want = c['check'][0] if isinstance(c['check'], tuple) else c['check']
            assert e.check == want and (c.get('reason') or '') in e.detail, (c['name'], e.check, e.detail)
            oracle = e.check
        if result is not None:
            census = {k: result[k] for k in ('quickTiles', 'quickSkirtFaces') if k in result}
            expected = {'quick-valid': dict(quickTiles=1, quickSkirtFaces=8),
                        'quick-skirt-removed': dict(quickTiles=1, quickSkirtFaces=0),
                        'quick-skirt-along': dict(quickTiles=1, quickSkirtFaces=9),
                        'quick-nested': dict(quickTiles=2, quickSkirtFaces=16)}.get(c['name'], {})
            assert census == expected, (c['name'], census)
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
                assert message.startswith(want) and (c.get('reason') or '') in message, (c['name'], message)
                native = message.split(':')[0]
            else:
                assert checked.returncode == 0 and report['ok'], (c['name'], report)
                interface = report['interfaceCensus']
                # Census fields agree with the oracle's, field by field; zero is absent in both.
                assert {k: interface[k] for k in ('quickTiles', 'quickSkirtFaces') if k in interface} == {
                    k: v for k, v in census.items() if v}, (c['name'], interface, census)
                listed = {'quickDeclaration', 'quickSkirt', 'quickRegion'} & set(report['checks'])
                assert listed == (set() if c['name'] == 'ideal-only' else
                                  {'quickDeclaration', 'quickSkirt', 'quickRegion'}), (c['name'], listed)
                native = 'pass'
        results.append(dict(name=c['name'], oracle=oracle, native=native))
    return results


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('outputdir', type=Path)
    parser.add_argument('--binary', type=Path)
    args = parser.parse_args()
    print(json.dumps(run(args.outputdir, args.binary), indent=2))
