"""D11 scalable borders and S1b audit receipts, re-derived from source and archive.

Source canonical incidence (``spatial.Store``: source manifest plus verified
leaves) defines each coarse tile's shared border: leaf edges and points with an
owner leaf inside its interval and one outside. Retained exact vertices split it
into arcs; every arc is delivered as exactly one chord whose directions are
witnessed by every source edge it replaces. A contracted vertex is placed on its
chord at its original edge ordinal; displacements and gaps are exact Fractions.

The S1b audit sidecar (``borders.jsonl``, schema 1) is an index only: payload
SHA-256 joins a record to its archive tile, and its logical depth, certificates
and receipts are claims. Depth labels are first validated against every relation
the tree proves (cell siblings equal, strictly deeper below a labelled cell).
Then, from geometry: E_d from the captured source extent, same-depth equality and
mixed-depth gaps at every shared source breakpoint, terminal contacts (a leaf not
proven deeper than the tile forces an exact contact), each certificate's hinted
chain re-walked through source incidence, epsilon against the exact arc
displacement, complete one-to-one arc coverage, and topology re-derived from the
parent job's decoded input: dropped components and their measured proxy distance,
closures and openings per boundary cluster (cycle rank) with measured loss, the
G contributions, contractedVertices and the complete omission frontier.

Topology losses are sampled witnesses under D2, like G itself: exact distances
(a complete box-hierarchy nearest search with exact Fractions) at S1b's fixed
controls and this checker's own deterministic barycentric level-8 grid on every
affected face. They are lower bounds on a continuous maximum, never upper bounds.
D11's border certificate is different: exact over the piecewise-linear arc.

Not proven here: the history-dependent receipt counters listed in the result's
``uninspected``, a continuous source map behind licensed coincident faces, losses
between samples, and S2's sampled two-sided error.
"""
import collections
import hashlib
import json
import math
import struct
import time
from fractions import Fraction

from spatial import f32_point, WorkLimit, MAX_QUERY_CANDIDATES


def _key(a, b):
    return (a, b) if a < b else (b, a)


def _along(mask, x, y):
    """Mask bit 0 means lower id to higher; returned bit 0 means x -> y."""
    return mask & 3 if x < y else ((mask & 1) << 1) | ((mask >> 1) & 1)


def _fractions(p):
    return tuple(Fraction(v) for v in p)


def _lerp(a, b, i, m):
    t = Fraction(i, m)
    return tuple(x + (y - x) * t for x, y in zip(a, b))


def _distance2(p, q):
    return sum((x - y) ** 2 for x, y in zip(p, q))


# ---------------------------------------------------------------------------
# Per-tile arcs (called from Store.census, before any sidecar is read).

def prepare(store):
    store.db.executescript('''
      CREATE TABLE IF NOT EXISTS border_arcs(tile INTEGER,a INTEGER,b INTEGER,m INTEGER,
        path TEXT,d2 TEXT,PRIMARY KEY(tile,a,b)) WITHOUT ROWID;
      CREATE TABLE IF NOT EXISTS border_images(point INTEGER,tile INTEGER,lower INTEGER,
        upper INTEGER,i INTEGER,m INTEGER,PRIMARY KEY(point,tile)) WITHOUT ROWID;
    ''')


def tile_border(store, tile, vertices, directed, require, stats):
    """Arcs of one rendered coarse tile; refuses lost junctions, chords or directions.

    ``vertices`` holds the tile's rendered corner tuples and ``directed`` counts
    its nondegenerate directed edges by corner tuples."""
    started = time.process_time()
    try:
        return _tile_border(store, tile, vertices, directed, require, stats)
    finally:
        stats['arcCpuSeconds'] += time.process_time() - started


def _tile_border(store, tile, vertices, directed, require, stats):
    tid, lo, hi = int(tile['id']), tile['lo'], tile['hi']
    edges, points = {}, set()
    for kind, a, b in store.db.execute(
            'SELECT kind,a,b FROM requirements WHERE tile=? AND kind<2', (tid,)).fetchall():
        store.work.charge()
        if kind == 0:
            points.add(a)
        else:
            edges[a, b] = 0
    if not edges and not points:
        return {}
    for a, b in edges:
        store.work.charge()
        nf, nr = store.db.execute(
            'SELECT coalesce(sum(nf),0),coalesce(sum(nr),0) FROM canonical_edges '
            'WHERE a=? AND b=? AND leaf>=? AND leaf<?', (a, b, lo, hi)).fetchone()
        edges[a, b] = int(nf > 0) | int(nr > 0) << 1
    adjacent = collections.defaultdict(list)
    for a, b in edges:
        adjacent[a].append(b)
        adjacent[b].append(a)
    cache = {}

    def xyz(p):
        if p not in cache:
            cache[p] = store.canonical_xyz(p)
        return cache[p]

    def retained(p):
        return xyz(p) in vertices

    for p in points | set(adjacent):
        store.work.charge()
        require(len(adjacent.get(p, ())) == 2 or retained(p), 'interfacePoints',
                f'tile {tid}: decoded ancestor lost an exact border junction or point contact {xyz(p)}')
    visited, chords, contracted = set(), set(), {}
    arcs, images = [], []
    for start in sorted(adjacent):
        if not retained(start):
            continue
        for first in adjacent[start]:
            if _key(start, first) in visited:
                continue
            path, at, nxt = [start], start, first
            while True:
                store.work.charge()
                edge = _key(at, nxt)
                if edge in visited:
                    raise ValueError('border arc revisits an edge')
                visited.add(edge)
                path.append(nxt)
                if retained(nxt):
                    break
                around = adjacent[nxt]
                at, nxt = nxt, around[1] if around[0] == at else around[0]
            m = len(path) - 1
            a, b = path[0], path[-1]
            require(a != b, 'interfaceSegments',
                    f'tile {tid}: a closed shared leaf arc keeps one decoded vertex')
            chord = _key(a, b)
            require(chord not in chords, 'interfaceSegments',
                    f'tile {tid}: two shared leaf arcs share one decoded chord')
            chords.add(chord)
            along, against = directed.get((xyz(a), xyz(b)), 0), directed.get((xyz(b), xyz(a)), 0)
            require(along + against > 0, 'interfaceSegments',
                    f'tile {tid}: decoded ancestor lacks the chord of an exact shared leaf arc {xyz(a)} -> {xyz(b)}')
            allowed = 3
            for x, y in zip(path, path[1:]):
                allowed &= _along(edges[_key(x, y)], x, y)
            actual = int(along > 0) | int(against > 0) << 1
            require(not actual & ~allowed, 'interfaceWinding',
                    f'tile {tid}: chord direction {actual} is not witnessed along its source arc ({allowed})')
            A, B = _fractions(xyz(a)), _fractions(xyz(b))
            d2 = Fraction(0)
            lower, upper = chord
            for i in range(1, m):
                store.work.charge()
                d2 = max(d2, _distance2(_fractions(xyz(path[i])), _lerp(A, B, i, m)))
                images.append((path[i], tid, lower, upper, i if a == lower else m - i, m))
            contracted[chord] = path if a == lower else path[::-1]
            arcs.append((tid, lower, upper, m, json.dumps(path if a == lower else path[::-1]),
                         f'{d2.numerator}/{d2.denominator}'))
            if m > 1:
                stats['contractedBorderArcs'] += 1
                stats['contractedBorderVertices'] += m - 1
    require(len(visited) == len(edges), 'interfaceSegments',
            f'tile {tid}: decoded ancestor retains no vertex of a closed shared leaf arc')
    for p in points | set(adjacent):
        if retained(p):
            images.append((p, tid, None, None, 0, 0))
    store.db.executemany('INSERT INTO border_arcs VALUES (?,?,?,?,?,?)', arcs)
    store.db.executemany('INSERT INTO border_images VALUES (?,?,?,?,?,?)', images)
    stats['borderArcs'] += len(arcs)
    return contracted


def _wedge(a, b, c, e):
    """Exact sign of |d|^2 (u.w) - (u.d)(w.d), d = b - a, u = c - a, w = e - a: the
    wings towards c and e (perpendicular to the edge) form an acute wedge (> 0), a
    right angle (0) or an obtuse one (< 0). With c = e it is |d x u|^2."""
    a, b, c, e = (_fractions(p) for p in (a, b, c, e))
    d = [b[k] - a[k] for k in range(3)]
    u = [c[k] - a[k] for k in range(3)]
    w = [e[k] - a[k] for k in range(3)]
    dot = lambda x, y: sum(x[k] * y[k] for k in range(3))
    value = dot(d, d) * dot(u, w) - dot(u, d) * dot(w, d)
    return (value > 0) - (value < 0)


def _distinct_sides(a, b, faces):
    """Same-direction faces on a -> b lie on distinct sides: every pair forms a right
    or obtuse wedge and none is collinear with the edge (exact)."""
    thirds = [f[(j + 2) % 3] for f in faces for j in range(3) if (f[j], f[(j + 1) % 3]) == (a, b)]
    return all(_wedge(a, b, c, c) > 0 and all(_wedge(a, b, c, e) <= 0 for e in thirds[i + 1:])
               for i, c in enumerate(thirds))


def _twins(store):
    """Coincident verified source faces: canonical corner set -> leaves (one entry
    per face), the corner -> sets index and connected twin regions (sets sharing a
    corner). Built once from the source manifest's canonical incidence."""
    if not hasattr(store, 'twin_sets'):
        sets = collections.defaultdict(list)
        for leaf, a, b, c in store.db.execute(
                'SELECT s.leaf,x.canonical,y.canonical,z.canonical FROM source_corners c '
                'JOIN source s ON s.id=c.source JOIN canonical_map x ON x.point=c.a '
                'JOIN canonical_map y ON y.point=c.b JOIN canonical_map z ON z.point=c.c'):
            store.work.charge()
            if len({a, b, c}) == 3:
                sets[tuple(sorted((a, b, c)))].append(leaf)
        sets = {k: v for k, v in sets.items() if len(v) > 1}
        corners = collections.defaultdict(list)
        region = _UnionFind()
        for k in sets:
            for v in k:
                corners[v].append(k)
                region.join(('v', v), ('s', k))
        store.twin_sets, store.twin_corners, store.twin_region = sets, corners, region
    return store.twin_sets, store.twin_corners, store.twin_region


def _edge_faces(store):
    """Verified source faces on every canonical edge some direction of which has
    two or more faces: directed edge (x, y) -> [(third corner, leaf)]."""
    if not hasattr(store, 'edge_faces'):
        multi = {(a, b) for a, b in store.db.execute(
            'SELECT a,b FROM canonical_edges GROUP BY a,b HAVING sum(nf)>=2 OR sum(nr)>=2')}
        index = collections.defaultdict(list)
        if multi:
            for leaf, a, b, c in store.db.execute(
                    'SELECT s.leaf,x.canonical,y.canonical,z.canonical FROM source_corners c '
                    'JOIN source s ON s.id=c.source JOIN canonical_map x ON x.point=c.a '
                    'JOIN canonical_map y ON y.point=c.b JOIN canonical_map z ON z.point=c.c'):
                store.work.charge()
                corners = (a, b, c)
                if len(set(corners)) < 3:
                    continue
                for k in range(3):
                    x, y, z = corners[k], corners[(k + 1) % 3], corners[(k + 2) % 3]
                    if _key(x, y) in multi:
                        index[x, y].append((z, leaf))
        store.edge_faces = index
    return store.edge_faces


def _routed(left, right, compatible, work):
    """Whether `left[i]` faces of each third-corner group route to distinct source
    faces, `right[j]` per group, along `compatible[i][j]`: breadth-first augmenting
    paths over groups, one unit per path, each search charged by its group pairs."""
    flow = [[0] * len(right) for _ in left]
    used, sent = [0] * len(right), [0] * len(left)
    for _ in range(sum(left)):
        work.charge(len(left) * len(right) + len(left) + len(right))
        from_left, from_right = [None] * len(right), [None] * len(left)
        queue = collections.deque(i for i in range(len(left)) if sent[i] < left[i])
        seen = set(queue)
        end = None
        while queue and end is None:
            i = queue.popleft()
            for j in range(len(right)):
                if not compatible[i][j] or from_left[j] is not None:
                    continue
                from_left[j] = i
                if used[j] < right[j]:
                    end = j
                    break
                for k in range(len(left)):
                    if flow[k][j] and k not in seen:
                        seen.add(k)
                        from_right[k] = j
                        queue.append(k)
        if end is None:
            return False
        j = end
        used[j] += 1
        while True:
            i = from_left[j]
            flow[i][j] += 1
            if from_right[i] is None:
                sent[i] += 1
                break
            flow[i][from_right[i]] -= 1
            j = from_right[i]
    return True


def _corresponds(store, lo, hi, p, q, path, thirds):
    """Every coarse face on p -> q (``thirds``: their third corners, counted) matched,
    one to one, to a source face of leaves [lo, hi) running the same way on every
    source edge of ``path`` (canonical ids from p's to q's), with its third corner on
    the same side of the coarse edge (exact acute wedge), or the same third corner."""
    index = _edge_faces(store)
    for x, y in zip(path, path[1:]):
        # Grouped by exact third corner; each compatibility sign computed once.
        source = collections.Counter(z for z, leaf in index.get((x, y), ()) if lo <= leaf < hi)
        left, right = list(thirds.items()), [(store.canonical_xyz(z), n) for z, n in source.items()]
        store.work.charge(len(left) * len(right) * 64 + 1)
        # On an uncontracted edge the same third corner is the same source face,
        # whatever its wedge: a page collinear with the edge has no acute wedge even
        # with itself (#442). On a contracted arc a shared apex is not the same face.
        single = len(path) == 2
        compatible = [[(single and c == z) or _wedge(p, q, c, z) > 0 for z, _ in right]
                      for c, _ in left]
        if not _routed([n for _, n in left], [n for _, n in right], compatible, store.work):
            return False
    return True


def folds(store, tile, directed, arcs, require, faces=()):
    """Directed incidences are counted, never reduced to a mask (S1b review 1).

    A coarse edge used n >= 2 times in one direction needs each of those faces
    matched to its own descendant source face (same direction, same side of the
    edge by exact wedge sign) on every source edge it stands for (itself, or each
    edge of its contracted arc); a count of unrelated pages is not enough. Otherwise it must keep the other direction and those
    faces must lie on distinct sides (exact wedge sign): a simplified book spine's
    perpendicular pages or a collapsed plate's opposite sheets. A fold, duplicate or
    leaning flap is refused, balanced or not. Coincident coarse faces (n on one
    corner set, either orientation) need, at every corner, a descendant coincident
    source set of at least n faces, all in one connected twin region.

    An edge no leaf below holds, and not one of this tile's own chords, may be a
    descendant's delivered chord kept inside the tile (two siblings contract their
    shared arc; their parent holds both sides). It is left to ``chords_inside``."""
    tid, lo, hi = int(tile['id']), tile['lo'], tile['hi']
    ids = {}

    def canonical(p):
        if p not in ids:
            row = store.db.execute('SELECT id FROM canonical_points WHERE xyz=?',
                                   (struct.pack('<3d', *(0.0 if x == 0 else x for x in p)),)).fetchone()
            ids[p] = row[0] if row else None
        return ids[p]

    def thirds(p, q):
        return collections.Counter(f[(j + 2) % 3] for f in faces for j in range(3) if (f[j], f[(j + 1) % 3]) == (p, q))

    def corresponds(p, q):
        a, b = canonical(p), canonical(q)
        if a is None or b is None:
            return False
        path = arcs.get(_key(a, b), [a, b])
        if path[0] != a:
            path = path[::-1]
        return _corresponds(store, lo, hi, p, q, path, thirds(p, q))

    def held(a, b):
        """Whether a leaf in [lo, hi) holds the edge, either way."""
        store.work.charge()
        x, y = _key(a, b)
        return store.db.execute('SELECT 1 FROM canonical_edges WHERE a=? AND b=? AND leaf>=? AND leaf<? LIMIT 1',
                                (x, y, lo, hi)).fetchone() is not None
    for (p, q), n in directed.items():
        store.work.charge()
        if n < 2 or corresponds(p, q):
            continue
        store.work.charge(n * n)
        if directed.get((q, p), 0) > 0 and _distinct_sides(p, q, faces):
            continue
        a, b = canonical(p), canonical(q)
        if tile.get('children') and a is not None and b is not None and _key(a, b) not in arcs and not held(a, b):
            store.__dict__.setdefault('chords_inside', []).append(
                (tid, lo, hi, p, q, a, b, thirds(p, q), directed.get((p, q), 0), directed.get((q, p), 0)))
            continue
        require(False, 'interfaceWinding',
                f'tile {tid}: coarse edge {p} -> {q} used {n} times one way, overlapping without '
                'that descendant source multiplicity')
    corners = collections.Counter(tuple(sorted(f)) for f in faces)
    if not any(n > 1 for n in corners.values()):
        return
    sets, index, region = _twins(store)
    for c, n in corners.items():
        if n < 2:
            continue
        regions = None
        for p in c:
            v = canonical(p)
            here = set()
            for k in index.get(v, ()) if v is not None else ():
                store.work.charge()
                if sum(lo <= leaf < hi for leaf in sets[k]) >= n:
                    here.add(region(('s', k)))
            regions = here if regions is None else regions & here
        require(bool(regions), 'interfaceWinding',
                f'tile {tid}: {n} coincident coarse faces {c} without a coincident source set of that '
                'multiplicity at every corner, in one twin region')


def chords_inside(store, tiles, require):
    """The edges ``folds`` left pending, after every tile's arcs are derived. Each must be
    the chord of a contracted arc that some descendant tile delivers, and stands for
    that arc as the tile's own chords do: its faces on it correspond, one to one, to
    source faces of the tile's leaves on every edge of every such arc."""
    pending = store.__dict__.pop('chords_inside', [])
    if not pending:
        return
    parent = {int(t['id']): (int(t['parent']['id']) if t.get('parent') is not None else None) for t in tiles}

    def below(u, tid):
        u = parent.get(u)
        while u is not None:
            store.work.charge()
            if u == tid:
                return True
            u = parent.get(u)
        return False
    for tid, lo, hi, p, q, a, b, thirds, n, back in pending:
        lower, upper = _key(a, b)
        backed = False
        for u, path in store.db.execute('SELECT tile,path FROM border_arcs WHERE a=? AND b=? ORDER BY tile',
                                        (lower, upper)).fetchall():
            store.work.charge()
            if not below(u, tid):
                continue
            path = json.loads(path)
            if path[0] != a:
                path = path[::-1]
            backed = _corresponds(store, lo, hi, p, q, path, thirds)
            if not backed:
                break
        require(backed, 'interfaceWinding',
                f'tile {tid}: coarse edge {p} -> {q} used {n}/{back} times, overlapping without '
                'that descendant source multiplicity')


class _UnionFind:
    def __init__(self):
        self.parent = {}

    def __call__(self, p):
        self.parent.setdefault(p, p)
        while self.parent[p] != p:
            self.parent[p] = self.parent[self.parent[p]]
            p = self.parent[p]
        return p

    def join(self, a, b):
        a, b = self(a), self(b)
        if a != b:
            self.parent[max(a, b)] = min(a, b)


class _Near:
    """Exact membership, or a point within ``reach`` per axis (codec tolerance)."""
    def __init__(self, points, reach):
        self.points, self.reach = points, reach
        self.cell = [max(x, 1e-9) for x in reach]
        self.grid = collections.defaultdict(list)
        if any(reach):
            for p in points:
                self.grid[self._cell(p)].append(p)

    def _cell(self, p):
        return tuple(int(math.floor(p[k] / self.cell[k])) for k in range(3))

    def find(self, p):
        q = self.nearest(p)
        return None if q is None else 'exact' if q == p else 'tolerance'

    def nearest(self, p):
        """The point itself, or one within ``reach``, or None."""
        if p in self.points:
            return p
        if not any(self.reach):
            return None
        c = self._cell(p)
        for dx in (-1, 0, 1):
            for dy in (-1, 0, 1):
                for dz in (-1, 0, 1):
                    for q in self.grid.get((c[0] + dx, c[1] + dy, c[2] + dz), ()):
                        if all(abs(p[k] - q[k]) <= self.reach[k] for k in range(3)):
                            return q
        return None


def _boundary(faces):
    """One-sided edges of nondegenerate faces, grouped into connected components."""
    count = collections.Counter()
    for f in faces:
        if len(set(f)) < 3:
            continue
        for k in range(3):
            count[_key(f[k], f[(k + 1) % 3])] += 1
    edges = [e for e, n in count.items() if n == 1]
    root = _UnionFind()
    for a, b in edges:
        root.join(a, b)
    loops = collections.defaultdict(lambda: (set(), []))
    for a, b in edges:
        loops[root(a)][0].update((a, b))
        loops[root(a)][1].append((a, b))
    return list(loops.values())


SAMPLE_LEVEL = 8


def _samples(f):
    """Loss witnesses on one triangle: S1b's fixed controls (quarter grid and
    centroid) plus this checker's own deterministic stratified grid (barycentric
    level 8: 45 points including corners and edge midpoints). Sampled witnesses
    under D2, never a continuous bound."""
    out = set()
    for level in (4, SAMPLE_LEVEL):
        for a in range(level + 1):
            for b in range(level + 1 - a):
                out.add(tuple((f[0][k] * a + f[1][k] * b + f[2][k] * (level - a - b)) / level for k in range(3)))
    out.add(tuple(sum(p[k] for p in f) / 3 for k in range(3)))
    return sorted(out)


def _closest_float(p, f):
    """Float closest point and feature (Ericson); witness selection only."""
    a, b, c = f
    sub = lambda x, y: [x[k] - y[k] for k in range(3)]
    dot = lambda x, y: sum(x[k] * y[k] for k in range(3))
    at = lambda base, u, s: tuple(base[k] + u[k] * s for k in range(3))
    ab, ac, ap = sub(b, a), sub(c, a), sub(p, a)
    d1, d2 = dot(ab, ap), dot(ac, ap)
    if d1 <= 0 and d2 <= 0:
        return a, ('v', 0)
    bp = sub(p, b)
    d3, d4 = dot(ab, bp), dot(ac, bp)
    if d3 >= 0 and d4 <= d3:
        return b, ('v', 1)
    vc = d1 * d4 - d3 * d2
    if vc <= 0 and d1 >= 0 and d3 <= 0 and d1 != d3:
        return at(a, ab, d1 / (d1 - d3)), ('e', 0)
    cp = sub(p, c)
    d5, d6 = dot(ab, cp), dot(ac, cp)
    if d6 >= 0 and d5 <= d6:
        return c, ('v', 2)
    vb = d5 * d2 - d1 * d6
    if vb <= 0 and d2 >= 0 and d6 <= 0 and d2 != d6:
        return at(a, ac, d2 / (d2 - d6)), ('e', 2)
    va = d3 * d6 - d5 * d4
    if va <= 0 and d4 - d3 >= 0 and d5 - d6 >= 0 and (d4 - d3) + (d5 - d6) != 0:
        return at(b, sub(c, b), (d4 - d3) / ((d4 - d3) + (d5 - d6))), ('e', 1)
    denom = va + vb + vc
    if denom == 0:
        return a, ('v', 0)
    v, w = vb / denom, vc / denom
    return tuple(a[k] + ab[k] * v + ac[k] * w for k in range(3)), ('f',)


def _closest_exact(p, f):
    """Exact closest point of triangle f to p (Fractions) and its feature:
    ('v', i), ('e', i) for edge f[i]-f[i+1], or ('f',) (Ericson's regions). A
    collinear face (three distinct keys, zero area) is its three segments."""
    try:
        return _closest_regions(p, f)
    except ZeroDivisionError:
        best = None
        for i in range(3):
            a, b = _fractions(f[i]), _fractions(f[(i + 1) % 3])
            q = _fractions(p)
            d = [b[k] - a[k] for k in range(3)]
            dd = sum(x * x for x in d)
            t = 0 if dd == 0 else min(max(sum((q[k] - a[k]) * d[k] for k in range(3)) / dd, 0), 1)
            point = tuple(a[k] + d[k] * t for k in range(3))
            feature = ('v', i) if t == 0 else ('v', (i + 1) % 3) if t == 1 else ('e', i)
            d2 = _distance2(q, point)
            if best is None or d2 < best[0]:
                best = (d2, point, feature)
        return best[1], best[2]


def _closest_regions(p, f):
    p, a, b, c = (_fractions(x) for x in (p, f[0], f[1], f[2]))
    sub = lambda x, y: [x[k] - y[k] for k in range(3)]
    dot = lambda x, y: sum(x[k] * y[k] for k in range(3))
    at = lambda base, u, s: tuple(base[k] + u[k] * s for k in range(3))
    ab, ac, ap = sub(b, a), sub(c, a), sub(p, a)
    d1, d2 = dot(ab, ap), dot(ac, ap)
    if d1 <= 0 and d2 <= 0:
        return a, ('v', 0)
    bp = sub(p, b)
    d3, d4 = dot(ab, bp), dot(ac, bp)
    if d3 >= 0 and d4 <= d3:
        return b, ('v', 1)
    vc = d1 * d4 - d3 * d2
    if vc <= 0 and d1 >= 0 and d3 <= 0:
        return at(a, ab, d1 / (d1 - d3)), ('e', 0)
    cp = sub(p, c)
    d5, d6 = dot(ab, cp), dot(ac, cp)
    if d6 >= 0 and d5 <= d6:
        return c, ('v', 2)
    vb = d5 * d2 - d1 * d6
    if vb <= 0 and d2 >= 0 and d6 <= 0:
        return at(a, ac, d2 / (d2 - d6)), ('e', 2)
    va = d3 * d6 - d5 * d4
    if va <= 0 and d4 - d3 >= 0 and d5 - d6 >= 0:
        return at(b, sub(c, b), (d4 - d3) / ((d4 - d3) + (d5 - d6))), ('e', 1)
    denom = va + vb + vc
    v, w = vb / denom, vc / denom
    return tuple(a[k] + ab[k] * v + ac[k] * w for k in range(3)), ('f',)


class _Mesh:
    """A tile-sized face set with complete exact nearest-face queries.

    An axis-aligned box hierarchy is searched best-first. A box's float distance,
    shrunk by a relative 2^-48, is a certified lower bound; a branch is pruned only
    when that bound exceeds the exact (Fraction) best, so a remote point, a sliver
    or a near-tie never loses its true nearest face."""
    def __init__(self, faces):
        self.faces = [f for f in faces if len(set(f)) == 3]
        count = collections.Counter(_key(f[k], f[(k + 1) % 3]) for f in self.faces for k in range(3))
        self.open = {e for e, n in count.items() if n == 1}
        self.open_points = {p for e in self.open for p in e}
        self.nodes = []
        if self.faces:
            self._build(list(range(len(self.faces))))

    def _box(self, items):
        lo = [min(q[k] for i in items for q in self.faces[i]) for k in range(3)]
        hi = [max(q[k] for i in items for q in self.faces[i]) for k in range(3)]
        return lo, hi

    def _build(self, items):
        lo, hi = self._box(items)
        index = len(self.nodes)
        self.nodes.append([lo, hi, None, None, None])
        if len(items) <= 4:
            self.nodes[index][4] = items
            return index
        axis = max(range(3), key=lambda k: hi[k] - lo[k])
        items.sort(key=lambda i: sum(q[axis] for q in self.faces[i]))
        half = len(items) // 2
        left = self._build(items[:half])
        right = self._build(items[half:])
        self.nodes[index][2], self.nodes[index][3] = left, right
        return index

    @staticmethod
    def _lower(p, lo, hi):
        d = sum(max(lo[k] - p[k], 0.0, p[k] - hi[k]) ** 2 for k in range(3))
        return d * (1 - 2.0 ** -48)

    def nearest(self, p, work=None, exact=True):
        """(squared distance, closest point, feature, face) of the nearest face:
        exact, or a float estimate (exact=False) for choosing witnesses only."""
        import heapq
        if not self.nodes:
            return None
        best = None
        heap = [(self._lower(p, self.nodes[0][0], self.nodes[0][1]), 0)]
        while heap:
            bound, index = heapq.heappop(heap)
            if best is not None and bound > float(best[0]) * (1 + 2.0 ** -50) * (1 if exact else 1.001):
                break
            lo, hi, left, right, items = self.nodes[index]
            if items is not None:
                for i in items:
                    if work is not None:
                        work.charge()
                    if exact:
                        q, feature = _closest_exact(p, self.faces[i])
                        d2 = _distance2(_fractions(p), q)
                    else:
                        q, feature = _closest_float(p, self.faces[i])
                        d2 = sum((p[k] - q[k]) ** 2 for k in range(3))
                    if best is None or d2 < best[0]:
                        best = (d2, q, feature, self.faces[i])
                continue
            for child in (left, right):
                heapq.heappush(heap, (self._lower(p, self.nodes[child][0], self.nodes[child][1]), child))
        return best

    def distance(self, p, work=None):
        return math.sqrt(self.distance2(p, work))

    def distance2(self, p, work=None):
        """Exact squared distance to the nearest face (inf without faces)."""
        found = self.nearest(p, work)
        return math.inf if found is None else found[0]

    def within(self, p, m2, work=None):
        """Whether some face is at an exact squared distance <= m2 from p. The
        float search only proposes the face; its exact distance decides."""
        from oracle import distance2
        found = self.nearest(p, work, exact=False)
        if work is not None:
            work.charge()
        return found is not None and distance2(p, found[3]) <= m2

    def project(self, p, work=None):
        found = self.nearest(p, work, exact=False)
        return p if found is None else tuple(float(x) for x in found[1])

    def over_boundary(self, p, work=None):
        """Whether p's nearest point is on a one-sided edge or vertex (float: it
        selects witnesses, whose distances are then measured exactly)."""
        found = self.nearest(p, work, exact=False)
        if found is None:
            return False
        _, _, feature, f = found
        if feature[0] == 'v':
            return f[feature[1]] in self.open_points
        if feature[0] == 'e':
            i = feature[1]
            return _key(f[i], f[(i + 1) % 3]) in self.open
        return False

    def near(self, boxes):
        """Faces meeting any of the given (lo, hi) boxes."""
        out = []
        for f in self.faces:
            lo = [min(q[k] for q in f) for k in range(3)]
            hi = [max(q[k] for q in f) for k in range(3)]
            if any(all(lo[k] <= bh[k] and hi[k] >= bl[k] for k in range(3)) for bl, bh in boxes):
                out.append(f)
        return out


def _suppressed(edges, shared):
    """Boundary graph with unshared degree-two vertices suppressed: paths between
    anchors (shared, or degree other than two) keyed by endpoints; a loop through
    one anchor or none is keyed by its own vertices, so distinct loops never match."""
    adjacency = collections.defaultdict(list)
    for x, y in edges:
        adjacency[x].append(y)
        adjacency[y].append(x)
    anchor = {v for v, around in adjacency.items() if len(around) != 2 or v in shared}
    seen, out = set(), []
    for start in sorted(anchor):
        for first in adjacency[start]:
            if _key(start, first) in seen:
                continue
            path, at, nxt = [start], start, first
            while True:
                seen.add(_key(at, nxt))
                path.append(nxt)
                if nxt in anchor:
                    break
                around = adjacency[nxt]
                at, nxt = nxt, around[1] if around[0] == at else around[0]
            a, b = path[0], path[-1]
            out.append(('loop', a, frozenset(path[1:-1])) if a == b else _key(a, b))
    for x, y in edges:
        if _key(x, y) not in seen:
            # A cycle with no anchor at all.
            loop, at, nxt = {x}, x, y
            seen.add(_key(x, y))
            while nxt != x:
                loop.add(nxt)
                around = adjacency[nxt]
                at, nxt = nxt, around[1] if around[0] == at else around[0]
                seen.add(_key(at, nxt))
            out.append(('cycle', frozenset(loop)))
    return out


def _rank(keys):
    """Cycle rank (edges - vertices + components) of a suppressed multigraph."""
    root = _UnionFind()
    vertices, edges = set(), 0
    for k in keys:
        if k[0] in ('loop', 'cycle'):
            v = k if k[0] == 'cycle' else ('anchor', k[1])
            vertices.add(v)
            root(v)
            edges += 1
        else:
            a, b = ('anchor', k[0]), ('anchor', k[1])
            vertices |= {a, b}
            root.join(a, b)
            edges += 1
    components = len({root(v) for v in vertices})
    return edges - len(vertices) + components


def _cycle_changes(before, after):
    """Cycles removed from and added to the common boundary graph (S1b's rule)."""
    shared = {p for e in before for p in e} & {p for e in after for p in e}
    a, b = collections.Counter(_suppressed(before, shared)), collections.Counter(_suppressed(after, shared))
    common = list((a & b).elements())
    rank = _rank(common)
    return _rank(list(a.elements())) - rank, _rank(list(b.elements())) - rank


def _margin(p):
    """Slack for proposing candidate faces by float distance (never a decision)."""
    return 1e-12 * (1 + max(abs(x) for x in p))


class _Domain:
    """Changed faces (geometry, mapped corners) reachable from faces touching a
    cluster's seed vertices, crossing only passable vertices (never an unchanged
    interior). The vertex-to-face index is built once per tile, and a flood
    expands each vertex's faces at most once, so it costs O(faces + incidences)
    charged work units even around a high-valence fan centre."""
    def __init__(self, changed, work):
        self.changed, self.work = changed, work
        self.by_point = collections.defaultdict(list)
        work.charge(3 * len(changed) + 1)
        for i, (_, m) in enumerate(changed):
            for p in m:
                self.by_point[p].append(i)

    def reach(self, seeds, passable):
        work, changed, by_point = self.work, self.changed, self.by_point
        reached, expanded, todo = set(), set(), []

        def expand(p):
            if p in expanded:
                return
            expanded.add(p)
            faces = by_point.get(p, ())
            work.charge(len(faces) + 1)
            for j in faces:
                if j not in reached:
                    reached.add(j)
                    todo.append(j)
        for p in seeds:
            expand(p)
        while todo:
            i = todo.pop()
            work.charge(3)
            for p in changed[i][1]:
                if p in passable:
                    expand(p)
        work.charge(len(reached))
        return [changed[i][0] for i in sorted(reached)]


def _cycle_centroids(components):
    """Vertex centroids of a fundamental cycle basis of boundary components. Start points
    and adjacency follow sorted point order, as in S1b's producer, so the basis is one
    canonical basis rather than an artefact of set order."""
    out = []
    for points, edges in components:
        edges = sorted(edges)
        adjacency = collections.defaultdict(list)
        for a, b in edges:
            adjacency[a].append(b)
            adjacency[b].append(a)
        parent, depth, order = {}, {}, []
        for start in sorted(points):
            if start in parent:
                continue
            parent[start], depth[start] = None, 0
            stack = [start]
            while stack:
                v = stack.pop()
                order.append(v)
                for w in adjacency[v]:
                    if w not in parent:
                        parent[w], depth[w] = v, depth[v] + 1
                        stack.append(w)
        tree = {_key(v, parent[v]) for v in parent if parent[v] is not None}
        for a, b in edges:
            if _key(a, b) in tree:
                continue
            path_a, path_b = [a], [b]
            while path_a[-1] != path_b[-1]:
                if depth[path_a[-1]] >= depth[path_b[-1]]:
                    path_a.append(parent[path_a[-1]])
                else:
                    path_b.append(parent[path_b[-1]])
            cycle = path_a + path_b[-2::-1]
            out.append(tuple(sum(p[k] for p in cycle) / len(cycle) for k in range(3)))
    return out


# ---------------------------------------------------------------------------
# Sidecar comparison.

def _bits(key):
    return struct.pack('<3f', *(struct.unpack('<f', struct.pack('<I', int(v)))[0] for v in key))


class Audit:
    def __init__(self, store, tiles, leaves, archive, require, extent, cap=8192):
        self.store, self.tiles, self.leaves = store, tiles, leaves
        self.archive, self.require, self.extent = archive, require, extent
        self.ids = {}
        self.stats = collections.Counter()
        self.cap = cap

    def canonical(self, key):
        packed = _bits(key)
        if packed not in self.ids:
            row = self.store.db.execute('SELECT id FROM canonical_points WHERE key=?', (packed,)).fetchone()
            self.ids[packed] = row[0] if row else None
        return self.ids[packed]

    def scale(self, depth):
        return self.extent / 1024. * 2.0 ** -depth

    # -- joins ---------------------------------------------------------------
    def join(self, rows):
        require = self.require
        by_sha, omitted = {}, []
        for r in rows:
            require(r.get('schemaVersion') == 1, 'borderAudit', 'unknown audit schema')
            depths = ([r['tile'].get('depth'), r.get('contract', {}).get('depth')] if r.get('kind') == 'tile'
                      else [r.get('key', {}).get('depth')] if r.get('kind') == 'omitted' else [])
            # Logical build depths are integers of the bounded octree (not bool).
            require(all(type(d) is int and 0 <= d <= 63 for d in depths), 'borderDepth',
                    f'audit record has a logical depth outside the integers 0..63: {depths}')
            if r.get('kind') == 'tile':
                sha = r['tile']['sha256']
                require(sha not in by_sha, 'borderAudit', f'two audit records for payload {sha}')
                by_sha[sha] = r
            elif r.get('kind') in ('topologyAttempt', 'topologyConstruction'):
                # Additive location hints (audit v1): operations are re-derived from
                # the delivered surfaces and source, never read from these.
                self.stats[r['kind'] + 'Hints'] += 1
            else:
                require(r.get('kind') == 'omitted', 'borderAudit', f'unknown audit record kind {r.get("kind")!r}')
                omitted.append(r)
        used = set()
        self.records = {}
        # A quick tile (quick.py) has no border contract: no record is required, and its
        # contract is never read. When one names its (single) payload it is bound to the tile
        # as an ideal tile's is and gives only the tile's logical depth (`depths`), which
        # proves how deep the leaves under a quick region are beside ideal tiles.
        self.depth_records = {}
        quick = {hashlib.sha256(self.archive.read(u)).hexdigest() for t in self.tiles if 'quick' in t
                 for u in t['contents']}

        def bind(t, r):
            row = r['tile']
            require((row['leafBegin'], row['leafEnd']) == (t['lo'], t['hi']), 'borderAudit',
                    f'tile {t["id"]}: audit leaf interval {row["leafBegin"]}..{row["leafEnd"]} != {t["lo"]}..{t["hi"]}')
            require(row['geometricError'] == t['g'], 'borderAudit',
                    f'tile {t["id"]}: audit G {row["geometricError"]} != published {t["g"]}')
            require(row['depth'] == r['contract']['depth'], 'borderAudit', f'tile {t["id"]}: contract depth')
        for t in self.tiles:
            if not t['children'] or not t['contents']:
                continue
            if 'quick' in t:
                r = by_sha.get(hashlib.sha256(self.archive.read(t['contents'][0])).hexdigest())
                if len(t['contents']) == 1 and r is not None:
                    bind(t, r)
                    self.depth_records[int(t['id'])] = r
                continue
            require(len(t['contents']) == 1, 'oracleDomain', f'tile {t["id"]}: D11 audit needs one coarse payload')
            sha = hashlib.sha256(self.archive.read(t['contents'][0])).hexdigest()
            r = by_sha.get(sha)
            require(r is not None, 'borderAudit', f'tile {t["id"]}: no audit record for its payload')
            bind(t, r)
            self.records[int(t['id'])] = r
            used.add(sha)
        require(used == set(by_sha) - quick, 'borderAudit',
                f'{len(set(by_sha) - quick - used)} audit records name no delivered coarse payload')
        return omitted

    # -- per tile ------------------------------------------------------------
    def tile(self, t, r):
        require, store = self.require, self.store
        tid = int(t['id'])
        contract, row = r['contract'], r['tile']
        depth = contract['depth']
        e = self.scale(depth)
        require(contract['scale'] == e, 'borderScale',
                f'tile {tid}: audit scale {contract["scale"]} != source E_{depth} = {e}')
        require(t['g'] >= e, 'borderScale', f'tile {tid}: G {t["g"]} below E_{depth} = {e}')
        # Terminal claims are needed by the pairwise rules, which run before any
        # certificate is trusted or compared.
        claims = set()
        for key in contract['terminalVertices']:
            claims.add(self.canonical(key))
        for c in contract['certificates']:
            if c.get('terminalLock'):
                claims.update(self.canonical(k) for k in c['endpoints'])
        self.terminal_claims[tid] = claims
        for c in contract['certificates']:
            step = c.get('step', 0)
            require(type(step) is int and 0 <= step <= 8, 'borderReliefStep',
                    f'tile {tid}: relief step {step!r} outside the ladder 0..8')
        return depth, e

    def certify(self, t, r, e):
        """Interface items and certificates against the re-derived arcs."""
        require, store = self.require, self.store
        tid = int(t['id'])
        contract = r['contract']
        depth = contract['depth']
        arcs = {}
        for a, b, m, path, d2 in store.db.execute(
                'SELECT a,b,m,path,d2 FROM border_arcs WHERE tile=?', (tid,)).fetchall():
            arcs[a, b] = (m, json.loads(path), Fraction(d2))
        retained = {p for (p,) in store.db.execute(
            'SELECT point FROM border_images WHERE tile=? AND lower IS NULL', (tid,))}
        adjacent = collections.defaultdict(list)
        for m, path, _ in arcs.values():
            for x, y in zip(path, path[1:]):
                adjacent[x].append(y)
                adjacent[y].append(x)
        # Interface items: delivered chords and retained border points.
        items = set()
        for row_ in contract['interface']:
            a, b = self.canonical(row_['a']), self.canonical(row_['b'])
            require(a is not None and b is not None, 'borderCertificate',
                    f'tile {tid}: interface item is not a source canonical key')
            items.add(_key(a, b))
        expected = set(arcs) | {(p, p) for p in retained}
        require(items == expected, 'borderCertificate',
                f'tile {tid}: interface items differ from re-derived chords/points '
                f'({len(items - expected)} extra, {len(expected - items)} missing)')
        chains, covered = {}, set()
        epsilon_max = 0.0
        for c in contract['certificates']:
            self.stats['certificates'] += 1
            a, b = (self.canonical(k) for k in c['endpoints'])
            require(a is not None and b is not None, 'borderCertificate', f'tile {tid}: endpoint is no source key')
            eps = c['epsilon']
            require(type(eps) in (int, float) and math.isfinite(eps) and eps >= 0, 'borderCertificate',
                    f'tile {tid}: invalid epsilon {eps!r}')
            step = c.get('step', 0)
            require(Fraction(eps) * 16 <= Fraction(e) * 2 ** step, 'borderCertificate',
                    f'tile {tid}: epsilon {eps} above E_{depth}/16 x 2^{step} = {e / 16 * 2 ** step}')
            # A1 floor: an exact deeper neighbour (a leaf) meets a relieved chord at its
            # whole certified displacement, so G covers 8 x it. A collapsed chain's next
            # member holds the same chord, its finer displacement: 8 x (eps + eps).
            if step > 0:
                factor = 16 if r['tile'].get('encodedDepth', depth) > depth else 8
                require(Fraction(eps) * factor <= Fraction(t['g']), 'borderReliefFloor',
                        f'tile {tid}: G {t["g"]} below {factor} x its relieved certificate {eps}')
            epsilon_max = max(epsilon_max, eps)
            if a == b:
                # A point-only contact: a claim, re-derived from incidence above.
                require(a in retained, 'borderCertificate',
                        f'tile {tid}: point certificate is no retained border point')
                continue
            chord = _key(a, b)
            require(chord in arcs and chord not in covered, 'borderCertificate',
                    f'tile {tid}: certificate names no re-derived arc, or one arc twice')
            covered.add(chord)
            m, path, d2 = arcs[chord]
            require(d2 <= Fraction(eps) ** 2, 'borderCertificate',
                    f'tile {tid}: arc displacement {math.sqrt(d2)} exceeds certified epsilon {eps}')
            if c['terminalLock']:
                require(m == 1, 'terminalBorderLock', f'tile {tid}: a terminal-locked arc is contracted')
            # Re-walk the hinted chain through source incidence.
            origin = self.canonical(c['origin'])
            first_edge = tuple(self.canonical(k) for k in c['chain'])
            hint = (origin, _key(*first_edge))
            if hint not in chains:
                chains[hint] = self.walk(tid, origin, first_edge, adjacent)
            walk = chains[hint]
            lo_, hi_ = c['first'], c['end']
            require(isinstance(lo_, int) and isinstance(hi_, int) and 0 <= lo_ < hi_ < len(walk),
                    'borderCertificate', f'tile {tid}: hinted ordinals {lo_}..{hi_} outside the source chain')
            sub = walk[lo_:hi_ + 1]
            require((sub[0], sub[-1]) in ((a, b),), 'borderCertificate',
                    f'tile {tid}: certificate endpoints are not the hinted ordinals')
            require(sub == path or sub == path[::-1], 'borderCertificate',
                    f'tile {tid}: certified source subarc differs from the delivered arc')
        require(covered == set(arcs), 'borderCertificate',
                f'tile {tid}: {len(set(arcs) - covered)} delivered arcs without a certificate')
        for key in contract['terminalVertices']:
            p = self.canonical(key)
            require(p in retained, 'terminalBorderLock', f'tile {tid}: claimed terminal vertex is not exact')
        self.stats['maxEpsilon'] = max(self.stats['maxEpsilon'], epsilon_max)
        return retained

    def walk(self, tid, origin, first_edge, adjacent):
        require = self.require
        require(origin in first_edge, 'borderCertificate', f'tile {tid}: chain origin is not on its first edge')
        at = origin
        nxt = first_edge[1] if first_edge[0] == origin else first_edge[0]
        require(nxt in adjacent.get(at, ()), 'borderCertificate', f'tile {tid}: hinted edge is not on the border')
        walk, seen = [at], set()
        while True:
            self.store.work.charge()
            edge = _key(at, nxt)
            if edge in seen:
                break
            seen.add(edge)
            walk.append(nxt)
            if nxt == origin or len(adjacent[nxt]) != 2:
                break
            around = adjacent[nxt]
            at, nxt = nxt, around[1] if around[0] == at else around[0]
            if len(walk) > MAX_QUERY_CANDIDATES:
                raise WorkLimit('hinted border chain length limit')
        return walk

    # -- depth relations -------------------------------------------------------
    def cell_parent(self, t):
        p = t['parent']
        while p is not None and p['external']:
            p = p['parent']
        return p

    def depths(self, omitted):
        """Logical depth labels (coarse records, quick tiles' records and omitted records), validated against every
        relation the delivered tree proves before any is used: cell siblings share
        one depth, and a labelled cell is strictly deeper than its labelled cell
        ancestors (a repeated chain payload excepted). Returns exact depths (labels,
        and leaves with a labelled sibling) and proven lower bounds for the rest."""
        from recovery import ownership_view
        tiles = ownership_view(self.tiles)
        require = self.require
        labels, source = {}, {}
        for t in tiles:
            tid = int(t['id'])
            record = self.records.get(tid) or self.depth_records.get(tid)
            if record is not None:
                labels[tid], source[tid] = record['contract']['depth'], id(record)
        # Omitted cells with one leaf interval form a chain: shallower cells first.
        claimed = collections.defaultdict(list)
        for r in omitted:
            claimed[r['key']['leafBegin'], r['key']['leafEnd']].append(r['key']['depth'])
        cells = collections.defaultdict(list)
        for t in tiles:
            if not t['contents'] and not t['external']:
                cells[t['lo'], t['hi']].append(int(t['id']))
        for key, ids in cells.items():
            for tid, depth in zip(ids, sorted(claimed.get(key, ()))):
                labels[tid], source[tid] = depth, ('omitted', tid)
        exact, lower = dict(labels), {}
        for t in tiles:
            tid = int(t['id'])
            parent, steps = self.cell_parent(t), 1
            while parent is not None and int(parent['id']) not in labels:
                parent, steps = self.cell_parent(parent), steps + 1
            if parent is not None and tid in labels:
                pid = int(parent['id'])
                require(labels[pid] < labels[tid] or source[pid] == source[tid], 'borderDepth',
                        f'tile {tid}: logical depth {labels[tid]} is not below cell ancestor {pid} '
                        f'({labels[pid]})')
            if tid not in labels:
                lower[tid] = labels[int(parent['id'])] + steps if parent is not None else 0
        for t in tiles:
            children = [int(c['id']) for c in self.cell_children(t)]
            found = {labels[c] for c in children if c in labels}
            require(len(found) <= 1, 'borderDepth',
                    f'cell children of tile {t["id"]} claim distinct logical depths {sorted(found)}')
            for c in children:
                if found and c not in labels:
                    exact[c] = next(iter(found))
                    lower[c] = exact[c]
        self.stats['depthLabels'] = len(labels)
        return exact, lower

    def cell_children(self, t):
        out, pending = [], list(t['children'])
        while pending:
            c = pending.pop()
            if c['external']:
                pending.extend(c['children'])
            else:
                out.append(c)
        return out

    # -- pairwise and terminal rules -------------------------------------------
    def pairs(self, exact, lower):
        require, store = self.require, self.store
        by_id = {int(t['id']): t for t in self.tiles}
        leaf_tile = {t['lo']: t for t in self.leaves}
        position = {}

        def image(point, lower_, upper, i, m):
            if lower_ is None:
                return _fractions(store.canonical_xyz(point))
            if (lower_, upper) not in position:
                position[lower_, upper] = (_fractions(store.canonical_xyz(lower_)),
                                           _fractions(store.canonical_xyz(upper)))
            a, b = position[lower_, upper]
            return _lerp(a, b, i, m)

        def ancestor(a, t):
            while t is not None:
                if t is a:
                    return True
                t = t['parent']
            return False

        self.unclaimed, self.locks = {}, []
        current, group = None, []
        rows = store.db.execute('SELECT point,tile,lower,upper,i,m FROM border_images ORDER BY point,tile')
        for row in list(rows) + [(None,) * 6]:
            store.work.charge()
            if row[0] != current:
                if group:
                    self.vertex(current, group, by_id, leaf_tile, exact, lower, image, ancestor)
                current, group = row[0], []
            if row[0] is not None:
                group.append(row)
        self.stats['position'] = len(position)
        # Terminal locks after every pairwise gap; claims after every lock.
        require(not self.locks, 'terminalBorderLock', self.locks[0] if self.locks else '')
        for tile, point in self.unclaimed.items():
            require(False, 'terminalBorderLock',
                    f'tile {tile}: proven terminal contact {store.canonical_xyz(point)} missing from its audit claims')

    def vertex(self, point, group, by_id, leaf_tile, exact, lower, image, ancestor):
        require, store = self.require, self.store
        coarse = [(by_id[tile], lower_, upper, i, m) for _, tile, lower_, upper, i, m in group]
        for x in range(len(coarse)):
            tx, lx, ux, ix, mx = coarse[x]
            for y in range(x + 1, len(coarse)):
                store.work.charge()
                ty, ly, uy, iy, my = coarse[y]
                if not (tx['hi'] <= ty['lo'] or ty['hi'] <= tx['lo']):
                    continue
                dx, dy = exact[int(tx['id'])], exact[int(ty['id'])]
                same = (lx, ux, Fraction(ix, mx) if mx else 0) == (ly, uy, Fraction(iy, my) if my else 0)
                if dx == dy:
                    self.stats['sameDepthPairs'] += 1
                    require(same or image(point, lx, ux, ix, mx) == image(point, ly, uy, iy, my),
                            'sameDepthBorderGap',
                            f'tiles {tx["id"]} and {ty["id"]} at depth {dx} disagree at a shared source vertex')
                    continue
                self.stats['mixedDepthPairs'] += 1
                if same:
                    continue
                (tc, dc), (tf, df) = sorted(((tx, dx), (ty, dy)), key=lambda v: v[1])
                gap2 = _distance2(image(point, lx, ux, ix, mx), image(point, ly, uy, iy, my))
                # Relief (A1) raises the bound to the coarser tile's floor, 8 x its own plus
                # finer certified displacement. An unrelieved coarser tile keeps E/8 beside
                # a relieved deeper chord: steps fall by at most one per level.
                record = self.records.get(int(tc['id']))
                floor = Fraction(record['tile'].get('reliefFloor', 0)) if record else Fraction(0)
                limit = min(max(Fraction(self.scale(dc)), floor), Fraction(tc['g'])) / 8
                self.stats['maxMixedGapOverE'] = max(self.stats['maxMixedGapOverE'],
                                                     math.sqrt(gap2) / (self.scale(dc) / 8))
                require(gap2 <= limit * limit, 'mixedDepthBorderGap',
                        f'tiles {tc["id"]} (depth {dc}) and {tf["id"]} (depth {df}): gap {math.sqrt(gap2)} '
                        f'above min(max(E, relief floor), G)/8 = {float(limit)}')
        # Terminal contacts: a leaf no deeper than a coarse owner locks it exactly.
        owners = [l for (l,) in store.db.execute('SELECT leaf FROM canonical_owners WHERE point=?', (point,))]
        for t, lower_, *_ in coarse:
            d = exact[int(t['id'])]
            for l in owners:
                store.work.charge()
                if t['lo'] <= l < t['hi']:
                    continue
                leaf = leaf_tile[l]
                lid = int(leaf['id'])
                cell = self.cell_parent(leaf)
                if lid in exact:
                    terminal = exact[lid] <= d
                elif cell is not None and ancestor(cell, t):
                    terminal = True
                elif lower.get(lid, 0) > d:
                    terminal = False
                else:
                    # Unresolved: the leaf may be no deeper than the tile, so its
                    # contact must be exact; a contraction here is never accepted.
                    self.stats['terminalContactsUnresolvedExact'] += 1
                    if lower_ is not None:
                        self.locks.append(f'tile {t["id"]} contracts a border vertex shared with leaf {leaf["id"]}, '
                                          f'whose depth (at least {lower.get(lid, 0)}) is not proven deeper than {d}')
                    continue
                if terminal:
                    self.stats['terminalContacts'] += 1
                    if lower_ is not None:
                        self.locks.append(f'tile {t["id"]} contracts a border vertex shared with no-deeper leaf {leaf["id"]}')
                    if point not in self.terminal_claims.get(int(t['id']), set()):
                        self.unclaimed.setdefault(int(t['id']), point)

    # -- topology receipts -----------------------------------------------------
    def topology(self, t, r, e, retained):
        require, store = self.require, self.store
        tid = int(t['id'])
        published, attempted = r['tile']['topology'], r['tile']['attemptedTopology']
        children = self.cell_children(t)
        while len(children) == 1 and self.records.get(int(children[0]['id'])) is r:
            children = self.cell_children(children[0])
        # D5 amendment A3: topology receipts are construction accounting, in S2's
        # geometric G (the sidecar row's texture.geometricError); the published G may only
        # be larger. Honesty checks below keep the published G.
        def construction(c):
            record = self.records.get(int(c['id']))
            return record['tile'].get('texture', {}).get('geometricError', c['g']) if record else c['g']
        child_g = max((construction(c) for c in children if c['contents']), default=0.0)
        floor = max(e, child_g)
        g = construction(t)
        require(g <= t['g'], 'topologyReceipt', f'tile {tid}: construction G {g} above the published {t["g"]}')
        for kind, count, local, increase, final in (
                ('closedHoles', 'closedHoles', ('holePatchToSource', 'holeBoundaryToPatch'), 'holeGIncrease', 'closedHoleFinalG'),
                ('openedHoles', 'openedHoles', ('openedHoleToProxy', 'openedHoleBoundaryToSource'), 'openedHoleGIncrease', 'openedHoleFinalG'),
                ('droppedComponents', 'droppedComponents', ('droppedComponentToProxy',), 'droppedComponentGIncrease', 'droppedComponentFinalG')):
            n = published[count]
            require(isinstance(n, int) and 0 <= n <= attempted[count], 'topologyReceipt',
                    f'tile {tid}: published {count} {n} exceeds attempted {attempted[count]}')
            values = [published[k] for k in local] + [published[increase], published[final]]
            require(all(type(v) in (int, float) and math.isfinite(v) and v >= 0 for v in values),
                    'topologyReceipt', f'tile {tid}: invalid {kind} distances')
            require(published[final] == (g if n else 0.0), 'topologyReceipt',
                    f'tile {tid}: {final} {published[final]} is not the published G {g} of its {n} {kind}')
            if not n:
                require(all(published[k] == 0 for k in local) and published[increase] == 0, 'topologyReceipt',
                        f'tile {tid}: {kind} distances without a published operation')
                continue
            require(g >= floor + published[increase] * (1 - 1e-12) - 1e-300, 'topologyReceipt',
                    f'tile {tid}: G {g} omits its {increase} {published[increase]} above floor {floor}')
            if kind == 'droppedComponents':
                expected = max(1.05 * published['droppedComponentToProxy'] - floor, 0.0)
                require(abs(published[increase] - expected) <= 1e-12 * max(1.0, expected), 'topologyReceipt',
                        f'tile {tid}: {increase} {published[increase]} != 1.05 x proxy distance - floor = {expected}')
            else:
                # Admitted closures and openings fit E with S2's 5% margin.
                for k in local:
                    require(1.05 * published[k] <= e * (1 + 1e-12), 'topologyReceipt',
                            f'tile {tid}: published {k} {published[k]} above E/1.05')
                require(published[increase] == 0, 'topologyReceipt',
                        f'tile {tid}: an admitted {kind} contributes {published[increase]} to G')
        self.components(t, children, e, child_g, retained, published)

    def components(self, t, children, e, child_g, retained, published):
        """Independent dropped-component, closure and opening replay of one parent job.

        The job input is the union of the cell children's decoded payloads, welded by
        f32 key. Lossy coarse interiors may be re-quantized, so an input vertex
        survives at an output vertex within both payloads' codec tolerances (`slack`
        widens every comparison with a producer distance by the same amount)."""
        require, store = self.require, self.store
        tid = int(t['id'])
        border = {f32_point(store.canonical_xyz(p)) for (p,) in store.db.execute(
            'SELECT point FROM border_images WHERE tile=?', (tid,))}
        contracted = {f32_point(store.canonical_xyz(p)) for (p,) in store.db.execute(
            'SELECT point FROM border_images WHERE tile=? AND lower IS NOT NULL', (tid,))}
        tolerance = [0.0] * 3

        def faces(tile):
            out = []
            for f in store.faces(int(tile['id'])):
                store.work.charge()
                for k in range(3):
                    tolerance[k] = max(tolerance[k], f.get('positionTolerance', [0, 0, 0])[k])
                out.append([f32_point(p) for p in f['xyz']])
            return out

        source = [f for c in children if c['contents'] for f in faces(c)]
        output = faces(t)
        reach = [2 * x for x in tolerance]
        slack = 2 * math.sqrt(sum(x * x for x in reach))
        # contractedVertices: the job's input vertices this tile contracts onto chords.
        derived = len({p for f in source for p in f} & contracted)
        require(published['contractedVertices'] == derived, 'topologyReceipt',
                f'tile {tid}: audit contractedVertices {published["contractedVertices"]}, '
                f're-derived {derived} input vertices on contracted arcs')
        root = _UnionFind()
        for f in source:
            for p in f[1:]:
                root.join(f[0], p)
        groups = collections.defaultdict(set)
        faces_of = collections.defaultdict(list)
        for p in list(root.parent):
            groups[root(p)].add(p)
        for f in source:
            faces_of[root(f[0])].append(f)
        out_points = _Near({p for f in output for p in f}, reach)
        mesh = _Mesh(output)
        dropped, ambiguous, lost = 0, False, set()
        coarse = [0, 0]  # surely and possibly at or above the floor (D11 coarse drops)
        floor = max(e, child_g)
        loss = diameter_max = 0.0
        for key, members in groups.items():
            store.work.charge(len(members))
            hits = [out_points.find(p) for p in members]
            if any(hits):
                ambiguous |= not any(h == 'exact' for h in hits)
                continue
            dropped += 1
            lost.add(key)
            require(not members & border, 'droppedComponent',
                    f'tile {tid}: a dropped input component touches a delivered border')
            lo = [min(p[k] for p in members) for k in range(3)]
            hi = [max(p[k] for p in members) for k in range(3)]
            diameter = math.sqrt(sum((hi[k] - lo[k]) ** 2 for k in range(3)))
            diameter_max = max(diameter_max, diameter)
            # D11 coarse drops (2026-10-28): a drop may exceed the floor only under cap
            # pressure (checked below, independently of the receipt); its loss below
            # still bounds G.
            coarse[0] += diameter >= floor + slack
            coarse[1] += diameter >= floor - slack
            # Its loss: S1b's fixed controls on every face, exactly to the delivered proxy.
            for f in faces_of[key]:
                for q in _samples(f):
                    store.work.charge(len(output))
                    loss = max(loss, mesh.distance(q, store.work))
        self.stats['droppedComponents'] += dropped
        self.stats['maxDroppedLossOverE'] = max(self.stats['maxDroppedLossOverE'], loss / e)
        if dropped:
            require(published['droppedComponentToProxy'] >= loss - slack, 'topologyReceipt',
                    f'tile {tid}: audit droppedComponentToProxy {published["droppedComponentToProxy"]} '
                    f'under the measured {loss}')
            require(t['g'] >= max(floor, 1.05 * (loss - slack)) * (1 - 1e-12), 'droppedComponent',
                    f'tile {tid}: G {t["g"]} omits the measured drop loss {loss} (x1.05, floor {floor})')
            require(abs(published['maxDroppedComponentDiameter'] - diameter_max) <= slack + 1e-12 * diameter_max,
                    'topologyReceipt', f'tile {tid}: audit maxDroppedComponentDiameter '
                    f'{published["maxDroppedComponentDiameter"]} != re-derived {diameter_max}')
        merged = sum(1 for f in source if len({tuple(p) for p in f}) == 3)
        require(not coarse[0] or merged > 8192, 'droppedComponent',
                f'tile {tid}: {coarse[0]} dropped components at or above max(E, child G) {floor} '
                f'though the {merged} merged child faces fit the 8192 cap')
        counted = published.get('coarseDroppedComponents', 0)
        require(coarse[0] <= counted <= coarse[1], 'droppedComponent',
                f'tile {tid}: {coarse[0]} to {coarse[1]} dropped components at or above max(E, child G) '
                f'{floor}, audit counts {counted} coarse drops')
        if dropped != published['droppedComponents']:
            require(ambiguous and dropped < published['droppedComponents'], 'topologyReceipt',
                    f'tile {tid}: {dropped} dropped components re-derived, audit reports {published["droppedComponents"]}')
            self.stats['droppedComponentsWithinTolerance'] += published['droppedComponents'] - dropped
        self.holes(t, source, output, border, published, e, reach, slack, lambda p: root(p) in lost)

    def holes(self, t, source, output, border, published, e, reach, slack, dropped):
        """Every boundary change between the job's input and output, per cluster.

        Input boundary edges and output boundary edges (output vertices mapped to
        input keys within codec tolerance) are clustered by shared vertices. Removed
        and added cycles are counted separately on the common boundary graph after
        suppressing unshared degree-two vertices (S1b's own definition), so a
        closure and an opening never cancel. A cluster whose boundary edges changed
        at all is measured: coarse samples lying over the old boundary against
        source (and every removed cycle's centroid projected onto the output), and
        input samples lying over the new boundary against the delivered proxy (and
        every added cycle's centroid projected onto the input). Where cycles were
        removed or added the loss must fit E; a pure boundary simplification must
        fit G (D2). The receipt may report more operations, never fewer."""
        require, store = self.require, self.store
        tid = int(t['id'])
        input_mesh, output_mesh = _Mesh(source), _Mesh(output)
        inputs = _Near({p for f in source for p in f}, reach)
        to_input = lambda p: inputs.nearest(p) or p
        input_points = {p for f in source for p in f}
        out_points = _Near({p for f in output for p in f}, reach)
        # Faces present on one side only, by corner set in input keys (with
        # multiplicity): (geometry, mapped corners) of each changed face.
        source_sets = collections.Counter(tuple(sorted(f)) for f in input_mesh.faces)
        mapped = [(f, tuple(to_input(p) for p in f)) for f in output_mesh.faces]
        output_sets = collections.Counter(tuple(sorted(m)) for _, m in mapped)
        changed_out, seen = [], collections.Counter()
        for f, m in mapped:
            k = tuple(sorted(m))
            seen[k] += 1
            if seen[k] > source_sets[k]:
                changed_out.append((f, m))
        changed_in, seen = [], collections.Counter()
        for f in input_mesh.faces:
            k = tuple(sorted(f))
            seen[k] += 1
            if seen[k] > output_sets[k]:
                changed_in.append((f, f))
        closures, openings = _Domain(changed_out, store.work), _Domain(changed_in, store.work)
        before = {e_ for e_ in input_mesh.open if not dropped(e_[0])}
        after = set()
        for x, y in output_mesh.open:
            x, y = to_input(x), to_input(y)
            if x != y:
                after.add(_key(x, y))
        cluster = _UnionFind()
        for x, y in before | after:
            cluster.join(x, y)
        groups = collections.defaultdict(lambda: (set(), set()))
        for e_ in before:
            groups[cluster(e_[0])][0].add(e_)
        for e_ in after:
            groups[cluster(e_[0])][1].add(e_)
        closed = opened = 0
        losses = dict(closure=0.0, opening=0.0, rim=0.0)
        for ins, outs in groups.values():
            if ins == outs:
                continue
            removed, added = _cycle_changes(ins, outs)
            closed += removed
            opened += added
            points = {p for e_ in ins | outs for p in e_}
            if points & border:
                require(not removed, 'holeClosure',
                        f'tile {tid}: a boundary cycle touching a delivered border was closed')
                require(not added, 'holeOpening', f'tile {tid}: an opened boundary touches a delivered border')
            # Edges on the tile's own shared border change by certified contraction
            # (exact above); only the rest of a cluster's change is measured here.
            on_border = lambda e_: e_[0] in border and e_[1] in border
            lost, new = {e_ for e_ in ins - outs if not on_border(e_)}, {e_ for e_ in outs - ins if not on_border(e_)}
            if not (removed or added or lost or new):
                continue
            # A2: a declared N3 tile may close or open any border-free hole within G.
            n3 = getattr(store, 'last_resort', {}).get(int(t['id']), (0, 0, 0))[0] >= 3
            limit, label = (e, 'E') if (removed or added) and not n3 else (t['g'], 'G')
            self.stats['changedBoundaryClusters'] += 1
            self.stats['topologyClusters'] += bool(removed or added)
            boxes = lambda edges: [([min(x[k], y[k]) - math.dist(x, y) for k in range(3)],
                                    [max(x[k], y[k]) + math.dist(x, y) for k in range(3)]) for x, y in edges]
            # The conservative changed-face domain (hlod-s1b-borders.md): changed
            # faces reachable from the cluster's boundary vertices through boundary,
            # new or lost vertices only. Every grid control on it is measured.
            cluster_points = {p for e_ in ins | outs for p in e_}
            witnesses = []
            if removed:
                witnesses += [output_mesh.project(c, store.work)
                              for c in _cycle_centroids([(set(p for e_ in ins for p in e_), list(ins))])]
            new_points = {q for f in changed_out for q in f[1] if q not in input_points}
            for f in closures.reach(cluster_points, cluster_points | new_points):
                witnesses += _samples(f)
            require(bool(witnesses) or not removed, 'holeClosure',
                    f'tile {tid}: a closure has no measurable patch')
            loss = self.measured(witnesses, lambda q, m: self.source_within(t, q, m),
                                 lambda q: self.source_distance2(t, q))
            key = 'closure' if removed else 'coverage'
            self.stats[f'max{key.title()}LossOverE'] = max(self.stats[f'max{key.title()}LossOverE'], loss / e)
            if removed:
                losses['closure'] = max(losses['closure'], loss)
            require(loss <= limit * (1 + 1e-9) + slack, 'holeClosure',
                    f'tile {tid}: changed coarse surface at an old boundary is {loss} from source, above {label} = {limit}')
            # Lost surface at the new boundary, against the delivered proxy.
            witnesses = []
            if added:
                witnesses += [input_mesh.project(c, store.work)
                              for c in _cycle_centroids([(set(p for e_ in outs for p in e_), list(outs))])]
            lost_points = {q for f in changed_in for q in f[1] if not out_points.find(q)}
            for f in openings.reach(cluster_points, cluster_points | lost_points):
                witnesses += _samples(f)
            require(bool(witnesses) or not added, 'holeOpening',
                    f'tile {tid}: an opening has no measurable lost surface')

            loss = self.measured(witnesses, lambda q, m2: output_mesh.within(q, m2, store.work),
                                 lambda q: output_mesh.distance2(q, store.work))
            if added:
                losses['opening'] = max(losses['opening'], loss)
                for x, y in new:
                    m = tuple((x[k] + y[k]) / 2 for k in range(3))
                    losses['rim'] = max(losses['rim'], self.source_distance(t, m))
                require(losses['rim'] <= e * (1 + 1e-9) + slack, 'holeOpening',
                        f'tile {tid}: opened hole rim is {losses["rim"]} from source, above E = {e}')
            self.stats['maxLostSurfaceOverE'] = max(self.stats['maxLostSurfaceOverE'], loss / e)
            require(loss <= limit * (1 + 1e-9) + slack, 'holeOpening',
                    f'tile {tid}: surface lost at a new boundary is {loss} from the proxy, above {label} = {limit}')
        self.stats['closedHoles'] += closed
        self.stats['openedHoles'] += opened
        self.stats['maxOpeningRimOverE'] = max(self.stats['maxOpeningRimOverE'], losses['rim'] / e)
        require(published['closedHoles'] >= closed and published['openedHoles'] >= opened, 'topologyReceipt',
                f'tile {tid}: re-derived {closed} closed / {opened} opened holes, audit reports '
                f'{published["closedHoles"]} / {published["openedHoles"]}')
        require((published['closedHoles'] == 0 or closed) and (published['openedHoles'] == 0 or opened),
                'topologyReceipt', f'tile {tid}: audit reports holes the delivered boundaries do not show')
        if published['closedHoles']:
            require(published['holePatchToSource'] >= losses['closure'] - slack, 'topologyReceipt',
                    f'tile {tid}: audit holePatchToSource {published["holePatchToSource"]} under the measured {losses["closure"]}')
        if published['openedHoles']:
            require(published['openedHoleToProxy'] >= losses['opening'] - slack, 'topologyReceipt',
                    f'tile {tid}: audit openedHoleToProxy {published["openedHoleToProxy"]} under the measured {losses["opening"]}')
            require(published['openedHoleBoundaryToSource'] >= losses['rim'] - slack, 'topologyReceipt',
                    f'tile {tid}: audit openedHoleBoundaryToSource {published["openedHoleBoundaryToSource"]} under the measured {losses["rim"]}')

    def measured(self, points, within, exact2):
        """Exact maximum loss over every control. Squared distances stay exact
        (Fractions). A control is skipped only when `within` exhibits one target
        face at an exact squared distance no greater than the running maximum: the
        nearest distance is at most that, so the control cannot raise it. Float
        arithmetic only proposes the face; it never decides (review r4)."""
        best = Fraction(0)
        for q in points:
            self.store.work.charge()
            if best > 0 and within(q, best):
                self.stats['controlsBoundedBelowMax'] += 1
                continue
            self.stats['controlsMeasuredExactly'] += 1
            best = max(best, exact2(q))
        return math.sqrt(best)

    def source_within(self, t, p, m2):
        """Whether some verified descendant source face is at an exact squared
        distance <= m2 from p. A box query and float closest points only propose
        candidate faces; each candidate's exact distance decides."""
        from oracle import distance2
        reach = math.sqrt(m2) * (1 + 1e-6) + _margin(p)
        rows = self.store.db.execute(
            'SELECT leaf,data FROM source_box JOIN source USING(id) '
            'WHERE x0<=? AND x1>=? AND y0<=? AND y1>=? AND z0<=? AND z1>=?',
            tuple(v for k in range(3) for v in (p[k] + reach, p[k] - reach)))
        for leaf, data in rows:
            self.store.work.charge()
            if not t['lo'] <= leaf < t['hi']:
                continue
            f = json.loads(data)['xyz']
            q, _ = _closest_float(p, f)
            if math.sqrt(sum((p[k] - q[k]) ** 2 for k in range(3))) <= reach:
                self.store.work.charge()
                if distance2(p, f) <= m2:
                    return True
        return False

    def source_distance(self, t, p):
        return math.sqrt(self.source_distance2(t, p))

    def source_distance2(self, t, p):
        from oracle import distance2
        _, want = self.store.nearest(p, t['lo'], t['hi'], distance2)
        return distance2(p, want['xyz'])

    # -- omission --------------------------------------------------------------
    def omission(self, omitted):
        from recovery import ownership_view
        require = self.require
        cells = collections.Counter()
        sources = collections.Counter()
        frontier = collections.defaultdict(collections.Counter)
        for t in ownership_view(self.tiles):
            if t['contents'] or t['external']:
                continue
            key = (t['lo'], t['hi'])
            cells[key] += 1
            rendered = [c for c in self.cell_children(t) if c['contents']]
            children = self.cell_children(t)
            sources[key] += all(c['contents'] for c in children)
            frontier[key].update((c['lo'], c['hi']) for c in rendered)
        claimed = collections.Counter()
        claimed_sources = collections.Counter()
        claimed_frontier = collections.defaultdict(collections.Counter)
        for r in omitted:
            k = r['key']
            key = (k['leafBegin'], k['leafEnd'])
            claimed[key] += 1
            reason = r['reason']
            require(reason in ('contract_lower_bound', 'contraction_stalled', 'remesh_stalled', 'descendant_omission'), 'omissionReport',
                    f'unknown omission reason {reason!r}')
            require(r['source'] == (reason != 'descendant_omission'), 'omissionReport',
                    f'omission source flag disagrees with reason {reason}')
            claimed_sources[key] += r['source']
            claimed_frontier[key].update((f['leafBegin'], f['leafEnd']) for f in r['frontier'])
        require(claimed == cells, 'omissionReport',
                f'audit omitted cells {sorted(claimed.items())} != archive {sorted(cells.items())}')
        require(claimed_sources == sources, 'omissionReport', 'audit omission sources differ from the archive')
        # The complete frontier, with multiplicity: every rendered cell child of the
        # omitted cells on one leaf interval (a chain reports it once, below).
        for key in cells:
            require(claimed_frontier[key] == frontier[key], 'omissionReport',
                    f'omitted cells over leaves {key}: audit frontier {sorted(claimed_frontier[key].elements())} '
                    f'!= rendered cell children {sorted(frontier[key].elements())}')
        self.stats['omittedCells'] = sum(cells.values())


def inspect(store, tiles, leaves, archive, require, audit_path=None, extent=None, census=None, cap=8192):
    """D11 audit after the census. Without a sidecar, contraction is refused."""
    census = census or {}
    started = time.process_time()
    if audit_path is None:
        require(not census.get('contractedBorderArcs'), 'borderAudit',
                'contracted borders cannot be certified without the S1b audit sidecar')
        return dict(audited=False, uninspected=['D11 certificates, E/G inequalities, logical-depth gaps, '
                    'terminal locks and topology receipts need the S1b audit sidecar'])
    data = open(audit_path, 'rb').read()
    rows = [json.loads(line) for line in data.splitlines() if line.strip()]
    audit = Audit(store, tiles, leaves, archive, require, extent, cap)
    omitted = audit.join(rows)
    audit.terminal_claims = {}
    contexts = {}
    for t in tiles:
        r = audit.records.get(int(t['id']))
        if r is None:
            continue
        depth, e = audit.tile(t, r)
        # A repeated chain payload is checked once, below its deepest repeat.
        contexts[id(r)] = (t, r, e)
    # Geometry first: D11 gaps and terminal contacts from images alone, then the
    # producer's certificates, then topology receipts and omission records.
    exact, lower = audit.depths(omitted)
    audit.pairs(exact, lower)
    for t, r, e in contexts.values():
        retained = audit.certify(t, r, e)
        audit.topology(t, r, e, retained)
    audit.omission(omitted)
    # A1: every declared relief step against an independent source re-derivation.
    import relief

    def arcs_of(tid, c):
        a, b = (audit.canonical(k) for k in c['endpoints'])
        row = store.db.execute('SELECT path FROM border_arcs WHERE tile=? AND a=? AND b=?',
                               (tid, *_key(a, b))).fetchone()
        return json.loads(row[0])
    relief_inspected = relief.inspect(store, tiles, leaves, audit.records, omitted, arcs_of, cap, extent,
                                      require, audit.stats)
    stats = dict(audit.stats)
    stats['uninspected'] = [
        'history-dependent receipt counters (reconstructedFaces, duplicateFaces, remeshedVertices, remeshRounds, '
        'constrainedRemeshes, rejectedRemeshRounds, rejectedHoleClosures, rejectedHoleOpenings) and every '
        'attemptedTopology distance: rejected proposals leave no delivered geometry',
        'holeBoundaryToPatch beyond the E/1.05 receipt bound; closure loss is measured patch-to-source',
        'topologyAttempt/topologyConstruction location hints: operations are re-derived, never read',
        'a contact with a leaf whose logical depth the tree does not fix is required exact, not claimed',
        'coincident coarse faces are licensed per corner and twin region, not by a continuous source map',
        'topology losses (drops, closures, openings, boundary changes) are sampled witnesses under D2: exact '
        'distances at S1b\'s quarter-grid controls and this checker\'s barycentric level-8 grid on every affected '
        'face, never a continuous maximum (a loss between samples is not bounded)']
    if not relief_inspected:
        stats['uninspected'].append('border relief steps (A1): a link placeholder, or depth labels that do not '
                                    'fit one frozen tree, so cells cannot be rebuilt')
    stats.update(auditCpuSeconds=time.process_time() - started, audited=True, sidecarSha256=hashlib.sha256(data).hexdigest(), sidecarBytes=len(data),
                 records=len(audit.records), omittedRecords=len(omitted), extent=extent)
    return stats


def compare(result, report):
    """Compare a producer report's audit receipt and per-depth summaries."""
    hlod = report.get('diagnostics', report).get('hlod', report)
    receipt = hlod.get('audit') or {}
    differences = {}
    if receipt.get('sha256') != result['sidecarSha256'] or receipt.get('bytes') != result['sidecarBytes']:
        differences['audit'] = dict(reported=receipt, derived=dict(sha256=result['sidecarSha256'],
                                                                  bytes=result['sidecarBytes']))
    return dict(ok=not differences, differences=differences)
