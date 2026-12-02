"""Quick coarse tiles (`mesh --coarseMode quick`), checked independently.

A quick payload declares ``asset.extras.rustyTiles.coarse`` {mode "quick",
surfaceTriangles n, skirtLength L}: its decoded faces in scene order are ``[0, n)``
surface and ``[n, total)`` skirt. A quick tile has no border contract: the census skips
its border arcs and seam owner, and the S1b audit join passes over it. Only its surface
faces enter the census store, so every later family (folds, fold recount, drops,
crossings, representatives, winding, surface error) reads its surface alone. The cap,
identity and texture checks keep reading every face.

- ``quickDeclaration``: the declaration's exact shape, ``1 <= n <=`` the payload's faces,
  no declaration on a leaf, one declaration for every payload of a tile.
- ``quickSkirt``: ``L <= 2 G (1 + 2^-20)``; ``L > 0`` when skirt faces exist; every skirt
  face has a corner that no surface face uses (a bottom corner); every bottom corner lies
  within ``L (1 + 2^-20)`` of a vertex of an open surface edge (an edge one surface face
  with three distinct published f32 corners uses), exactly, in the payload's decoded frame.
- ``quickRegion``: the nearest content ancestor of a quick tile is quick, or declares
  ``descendantRecovery``.
"""
import collections
import json
import math
from fractions import Fraction
import struct

SLACK = 1 + Fraction(1, 2 ** 20)
SHAPE = 'coarse is not {mode: "quick", surfaceTriangles: unsigned integer >= 1, skirtLength: finite number >= 0}'


def declared(data, require):
    """(n, L) of a payload's quick declaration, or None."""
    if data[:4] != b'glTF':
        return None
    length = int.from_bytes(data[12:16], 'little')
    value = json.loads(data[20:20 + length])
    for name in ('asset', 'extras', 'rustyTiles', 'coarse'):
        value = value.get(name) if isinstance(value, dict) else None
    if value is None:
        return None
    ok = isinstance(value, dict) and set(value) == {'mode', 'surfaceTriangles', 'skirtLength'}
    if ok:
        n, skirt = value['surfaceTriangles'], value['skirtLength']
        ok = (value['mode'] == 'quick' and type(n) is int and 1 <= n < 2 ** 64
              and type(skirt) in (int, float))
        if ok:
            try:
                ok = math.isfinite(float(skirt)) and skirt >= 0
            except OverflowError:
                ok = False
    require(ok, 'quickDeclaration', SHAPE)
    return value['surfaceTriangles'], float(value['skirtLength'])


def declarations(tiles, archive, require):
    """Tile id -> (n, L) for every quick tile; refuses leaf declarations, disagreeing
    payloads, a skirt longer than 2 G and the region rule."""
    out = {}
    for t in tiles:
        found = [declared(archive.read(u), require) for u in t['contents']]
        if not any(found):
            continue
        require(bool(t['children']), 'quickDeclaration', f'leaf tile {t["id"]} declares a quick coarse tile')
        require(None not in found and len(set(found)) == 1, 'quickDeclaration', f'tile {t["id"]}: payloads disagree')
        n, skirt = found[0]
        require(Fraction(skirt) <= 2 * Fraction(t['g']) * SLACK, 'quickSkirt',
                f'tile {t["id"]}: skirtLength {skirt} exceeds 2 G = {2 * t["g"]}')
        out[int(t['id'])] = found[0]
    import recovery
    for t in tiles:
        if int(t['id']) not in out:
            continue
        a = t['parent']
        while a is not None and not a['contents']:
            a = a['parent']
        if a is None or int(a['id']) in out:
            continue
        require(any(recovery.marker(archive.read(u), require) for u in a['contents']), 'quickRegion',
                f'quick tile {t["id"]}: its nearest content ancestor {a["id"]} is neither quick nor declares '
                'descendantRecovery')
    return out


def key(p):
    return struct.unpack('<3I', struct.pack('<3f', *(0.0 if x == 0 else x for x in p)))


def skirt(faces, n, length, require):
    """One payload's skirt faces against its surface, before placement (decoded frame)."""
    require(n <= len(faces), 'quickDeclaration', f'surfaceTriangles {n} exceeds the payload\'s {len(faces)} triangles')
    hanging = faces[n:]
    if not hanging:
        return 0
    require(length > 0, 'quickSkirt', f'{len(hanging)} skirt faces with skirtLength 0')
    position, uses = {}, collections.Counter()
    for f in faces[:n]:
        ks = [key(p) for p in f['xyz']]
        for k, p in zip(ks, f['xyz']):
            position.setdefault(k, p)
        if len(set(ks)) == 3:
            for j in range(3):
                uses[frozenset((ks[j], ks[(j + 1) % 3]))] += 1
    reach = Fraction(length) * SLACK
    # Cells twice the reach: a vertex within reach is in a neighbouring cell whatever the
    # float division rounds; the decision itself is exact.
    cell = 2 * float(reach)
    grid = collections.defaultdict(list)
    for edge, count in uses.items():
        if count == 1:
            for k in edge:
                grid[tuple(math.floor(v / cell) for v in position[k])].append(position[k])
    for i, f in enumerate(hanging):
        bottoms = [p for p in f['xyz'] if key(p) not in position]
        require(bool(bottoms), 'quickSkirt', f'skirt face {n + i} has every corner on the surface')
        for p in bottoms:
            at = [math.floor(v / cell) for v in p]
            near = any(sum((Fraction(a) - Fraction(b)) ** 2 for a, b in zip(p, q)) <= reach * reach
                       for d in ((x, y, z) for x in (-1, 0, 1) for y in (-1, 0, 1) for z in (-1, 0, 1))
                       for q in grid.get(tuple(c + e for c, e in zip(at, d)), ()))
            require(near, 'quickSkirt', f'skirt face {n + i} has a bottom corner farther than skirtLength {length} '
                    'from every open surface edge')
    return len(hanging)
