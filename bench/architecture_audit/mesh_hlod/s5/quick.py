"""Quick coarse tiles, checked independently.

The root ``tileset.json`` declares ``asset.extras.rustyTiles.coarseMode``: ``"quick"``
(``mesh --coarseMode quick``) binds every coarse content tile (content with content below) to
quick; ``"ideal"`` (ideal mode's fallback: a cell whose ideal build failed, and every cell
above it) admits quick tiles in an upward-closed region holding at least one. A quick payload declares
``asset.extras.rustyTiles.coarse`` {mode "quick", surfaceTriangles n, skirtLength L}: its
decoded faces in scene order are ``[0, n)`` surface and ``[n, total)`` skirt. A quick tile
has no border contract: the census skips its border arcs and seam owner, and the S1b audit
join passes over it. Only its surface faces enter the census store, so every later family
(folds, fold recount, drops, crossings, representatives, winding, surface error) reads its
surface alone. The cap, identity and texture checks keep reading every face.

- ``quickDeclaration``: the tileset's ``coarseMode`` is the string "quick" or "ideal"; a
  payload declares ``coarse`` only under it; the declaration's exact shape (no repeated
  field), ``1 <= n <=`` the payload's faces, no declaration on a leaf (a content tile with no
  content below), one declaration for every payload of a tile; under "quick" every coarse
  content tile is quick, under "ideal" at least one is.
- ``quickSkirt``: ``L <= 2 G (1 + 2^-20) + 4 ulp32(M)``; ``L > 0`` when skirt faces exist;
  every skirt face has one or two surface corners; two are an open surface edge (one surface
  face with three distinct keys uses it) which the skirt face runs in reverse; one is a
  vertex of an open surface edge; every other (bottom) corner lies within
  ``L (1 + 2^-20) + 4 ulp32(M)`` of an open surface vertex at most four open edges from one
  of the face's surface corners, exactly, in the payload's decoded frame. M is the largest
  |coordinate| of the tile's face corners in that frame, ``ulp32(m) = 2^(floor(log2 m) - 23)``
  (``2^-149`` below ``2^-126``). Keys are the placed (root-frame) f32 keys of the census
  store, as native's are its common-frame canonical keys.
- ``quickRegion``: the nearest content ancestor of a quick tile is quick (the quick tiles are
  upward-closed), and no payload of an archive declaring ``coarseMode`` declares
  ``descendantRecovery``: no producer writes both.

``quickUncoveredBorderEdges`` (report-only): open surface edges of quick tiles whose two
corners are border keys (held by a leaf outside the tile) and that no skirt face runs in
reverse.
"""
import collections
import json
import math
from fractions import Fraction
import struct

SLACK = 1 + Fraction(1, 2 ** 20)
STEPS = 4
SHAPE = 'coarse is not {mode: "quick", surfaceTriangles: unsigned integer >= 1, skirtLength: finite number >= 0}'


def ulp32(m):
    """The f32 spacing at magnitude m: 2^(floor(log2 m) - 23), 2^-149 below 2^-126."""
    if not m >= 2.0 ** -126:
        return Fraction(1, 2 ** 149)
    _, e = math.frexp(m)  # m = f * 2^e, 1/2 <= f < 1: floor(log2 m) = e - 1
    return Fraction(2) ** (e - 24)


class Pairs(dict):
    """A JSON object that remembers whether a key repeated (the last value is kept)."""
    repeated = False


def pairs(items):
    out = Pairs(items)
    out.repeated = len(out) != len(items)
    return out


def archive_mode(doc, require):
    """The root tileset's `rustyTiles.coarseMode`: None, 'quick' or 'ideal'."""
    extras = doc.get('asset', {}).get('extras', {})
    rusty = extras.get('rustyTiles', {}) if isinstance(extras, dict) else {}
    if not isinstance(rusty, dict) or 'coarseMode' not in rusty:
        return None
    mode = rusty['coarseMode']
    require(isinstance(mode, str) and mode in ('quick', 'ideal'), 'quickDeclaration',
            'tileset.json coarseMode is not the string "quick" or "ideal"')
    return mode


def declared(data, require):
    """(n, L) of a payload's quick declaration, or None."""
    if data[:4] != b'glTF':
        return None
    length = int.from_bytes(data[12:16], 'little')
    value = json.loads(data[20:20 + length], object_pairs_hook=pairs)
    for name in ('asset', 'extras', 'rustyTiles', 'coarse'):
        value = value.get(name) if isinstance(value, dict) else None
    if value is None:
        return None
    ok = isinstance(value, dict) and not value.repeated and set(value) == {'mode', 'surfaceTriangles', 'skirtLength'}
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


def content_below(t):
    return any(c['contents'] or content_below(c) for c in t['children'])


def declarations(tiles, archive, require, mode):
    """Tile id -> (n, L) for every quick tile; refuses declarations outside a declared
    ``coarseMode``, recovery in a declared archive, leaf declarations, disagreeing payloads,
    the region rule, an undeclared coarse tile under "quick" and no quick tile under "ideal"."""
    import recovery
    if mode:
        for t in tiles:
            require(not any(recovery.marker(archive.read(u), require) for u in t['contents']), 'quickRegion',
                    f'tile {t["id"]} declares descendantRecovery in an archive declaring coarseMode: '
                    'no producer writes both')
    out = {}
    for t in tiles:
        found = [declared(archive.read(u), require) for u in t['contents']]
        if not any(found):
            continue
        require(mode, 'quickDeclaration',
                'a payload declares coarse but tileset.json does not declare rustyTiles.coarseMode')
        require(content_below(t), 'quickDeclaration', f'leaf tile {t["id"]} declares a quick coarse tile')
        require(None not in found and len(set(found)) == 1, 'quickDeclaration', f'tile {t["id"]}: payloads disagree')
        out[int(t['id'])] = found[0]
    for t in tiles:
        if int(t['id']) not in out:
            continue
        a = t['parent']
        while a is not None and not a['contents']:
            a = a['parent']
        if a is None:
            continue
        require(int(a['id']) in out, 'quickRegion',
                f'quick tile {t["id"]}: its nearest content ancestor {a["id"]} is not quick')
    if mode == 'quick':
        for t in tiles:
            if t['contents'] and content_below(t):
                require(int(t['id']) in out, 'quickDeclaration',
                        f'tileset.json declares coarseMode "quick" but coarse tile {t["id"]} does not declare coarse')
    if mode == 'ideal':
        require(out, 'quickDeclaration', 'tileset.json declares coarseMode "ideal" but no coarse tile is quick: '
                'it declares a fallback that did not occur')
    return out


def key(p):
    """The f32 key of a point, -0 as 0 (native `canonical`)."""
    f = struct.unpack('<3f', struct.pack('<3f', *p))
    return struct.unpack('<3I', struct.pack('<3f', *(0.0 if x == 0 else x for x in f)))


def skirt(local, placed, n, length, require):
    """One payload's skirt faces against its surface: keys from the placed faces, distances
    in the decoded frame before placement. Returns (skirt faces, M, covered edges)."""
    require(n <= len(local), 'quickDeclaration', f'surfaceTriangles {n} exceeds the payload\'s {len(local)} triangles')
    extent = max((abs(v) for f in local for p in f['xyz'] for v in p), default=0.0)
    hanging = list(zip(local[n:], placed[n:]))
    if not hanging:
        return 0, extent, set()
    require(length > 0, 'quickSkirt', f'{len(hanging)} skirt faces with skirtLength 0')
    position, uses, direction = {}, collections.Counter(), {}
    for f, g in zip(local[:n], placed[:n]):
        ks = [key(p) for p in g['xyz']]
        for k, p in zip(ks, f['xyz']):
            position.setdefault(k, p)
        if len(set(ks)) == 3:
            for j in range(3):
                uses[frozenset((ks[j], ks[(j + 1) % 3]))] += 1
                direction[ks[j], ks[(j + 1) % 3]] = True
    adjacency = collections.defaultdict(set)
    for edge, count in uses.items():
        if count == 1:
            a, b = tuple(edge)
            adjacency[a].add(b)
            adjacency[b].add(a)
    reach = Fraction(length) * SLACK + 4 * ulp32(extent)
    covered = set()
    for i, (f, g) in enumerate(hanging):
        index = n + i
        ks = [key(p) for p in g['xyz']]
        on = [k in position for k in ks]
        tops = [k for k, o in zip(ks, on) if o]
        require(len(tops) != 0, 'quickSkirt', f'skirt face {index} has no surface corner')
        require(len(tops) != 3, 'quickSkirt', f'skirt face {index} has every corner on the surface')
        if len(tops) == 2:
            j = next(j for j in range(3) if on[j] and on[(j + 1) % 3])
            u, v = ks[j], ks[(j + 1) % 3]
            require(u != v and uses.get(frozenset((u, v))) == 1, 'quickSkirt',
                    f'skirt face {index}: its two surface corners are not an open surface edge')
            require((v, u) in direction, 'quickSkirt',
                    f'skirt face {index} runs along its open surface edge in the surface\'s direction, not reversed')
            covered.add(frozenset((u, v)))
        else:
            require(tops[0] in adjacency, 'quickSkirt',
                    f'skirt face {index}: its surface corner is on no open surface edge')
        near, ring = set(tops), set(tops)
        for _ in range(STEPS):
            ring = {w for k in ring for w in adjacency.get(k, ()) if w not in near}
            near |= ring
        for p, o in zip(f['xyz'], on):
            if o:
                continue
            ok = any(sum((Fraction(a) - Fraction(b)) ** 2 for a, b in zip(p, position[k])) <= reach * reach
                     for k in near)
            require(ok, 'quickSkirt', f'skirt face {index} has a bottom corner farther than skirtLength {length} '
                    f'(plus slack) from every open surface vertex within {STEPS} open edges of its surface corners')
    return len(hanging), extent, covered


def bound(t, require):
    """``L <= 2 G (1 + 2^-20) + 4 ulp32(M)``, M over every payload of the tile."""
    _, length = t['quick']
    g = t['g']
    require(Fraction(length) <= 2 * Fraction(g) * SLACK + 4 * ulp32(t['quickExtent']), 'quickSkirt',
            f'tile {t["id"]}: skirtLength {length} exceeds 2 G = {2 * g}')


def uncovered(store, tiles):
    """Open surface edges of quick tiles between two border keys (held by a leaf outside the
    tile) that no skirt face runs in reverse."""
    holders = collections.defaultdict(set)
    for t in tiles:
        if t['contents'] and not content_below(t):
            for f in store.faces(int(t['id'])):
                ks = [key(p) for p in f['xyz']]
                if len(set(ks)) == 3:
                    for k in ks:
                        holders[k].add(t['lo'])
    count = 0
    for t in tiles:
        if 'quick' not in t:
            continue
        uses = collections.Counter()
        for f in store.faces(int(t['id'])):
            ks = [key(p) for p in f['xyz']]
            if len(set(ks)) == 3:
                for j in range(3):
                    uses[frozenset((ks[j], ks[(j + 1) % 3]))] += 1

        def border(k):
            return any(not t['lo'] <= lo < t['hi'] for lo in holders.get(k, ()))
        count += sum(1 for edge, c in uses.items()
                     if c == 1 and edge not in t['covered'] and all(border(k) for k in edge))
    return count
