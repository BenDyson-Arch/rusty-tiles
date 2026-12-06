//! Skirts for quick coarse tiles (`--coarseMode quick`). A quick tile's border runs through
//! a subset of its children's border vertices, not the exact contract chord its neighbours
//! share, so neighbouring tiles can leave a gap. Two displayed neighbours each lie within
//! their own G of the source, so their borders are at most G_A + G_B <= 2 max(G_A, G_B)
//! apart; a skirt 2 G long under the larger-G tile's border spans that gap.
//!
//! Skirts hang only under open surface edges whose two corners are the cell's shared border
//! points (its contract interface), never under the data's own holes. Each corner hangs
//! along the negated sum of its incident surface faces' normals (area-weighted), or along
//! -Y where that sum vanishes. Along a chain of border edges, every edge gets one triangle
//! to the bottom corner of its run of [`FAN`] edges, and runs join through a connector at
//! their shared top vertex: n + ceil(n / FAN) faces for n edges.
//!
//! Every bottom corner is a point of its top vertex's leaf lattice, at most 2 G from it
//! (shortened, or skipped, where snapping would exceed that), distinct from the top and
//! from every surface vertex. Skirt faces follow the surface faces; they are never
//! measured, certified, merged into a parent or counted as surface.
use super::{
    interfaces::{key, Key},
    store::TileGeometry,
};
use crate::{mesh_large::leaves::geometry::LatticePlan, JobError, JobErrorKind};
use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

/// Border edges per fan run.
pub(crate) const FAN: usize = 4;
/// Attempts when a snapped bottom lands beyond 2 G: each aims 3% shorter, so the snap's
/// overshoot (at most a lattice step) is cleared within a few.
const SHORTEN: usize = 8;
const SHORTER: f64 = 0.97;

/// The skirt hung under a tile: its faces follow the surface's, and `pairs` are its
/// (top, bottom) vertices.
#[derive(Debug, Default)]
pub(crate) struct Skirt {
    pub faces: usize,
    pub pairs: Vec<(u32, u32)>,
}

type V3 = [f64; 3];
fn sub(a: V3, b: V3) -> V3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn cross(a: V3, b: V3) -> V3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
fn norm(a: V3) -> f64 {
    (a[0] * a[0] + a[1] * a[1] + a[2] * a[2]).sqrt()
}
fn distinct(t: &[u32; 3]) -> bool {
    t[0] != t[1] && t[1] != t[2] && t[0] != t[2]
}

/// The distance between two f32 points, in f64: what validators recompute.
pub(crate) fn distance(a: [f32; 3], b: [f32; 3]) -> f64 {
    norm(sub(a.map(f64::from), b.map(f64::from)))
}

/// The faces a skirt under `tile`'s open surface edges with both corners in `border` needs
/// (`n` edges in runs of [`FAN`]), so the reduction can leave room for it.
pub(crate) fn need(tile: &TileGeometry, border: &HashSet<Key>) -> usize {
    let mut uses: HashMap<(u32, u32), u32> = HashMap::default();
    // Faces with three distinct vertices only, as validators count open edges (a point or
    // partly collapsed face passed through from the leaves bounds nothing).
    for t in tile.triangles.iter().filter(|t| distinct(t)) {
        for k in 0..3 {
            let (a, b) = (t[k], t[(k + 1) % 3]);
            *uses.entry((a.min(b), a.max(b))).or_default() += 1;
        }
    }
    let on_border = |v: u32| border.contains(&key(tile.positions[v as usize]));
    let n = uses
        .iter()
        .filter(|(&(a, b), &u)| u == 1 && a != b && on_border(a) && on_border(b))
        .count();
    n + n.div_ceil(FAN)
}

/// Hang a skirt of length up to `2 g` under `tile`'s open surface edges whose corners are
/// in `border`, using at most `room` faces. Appends vertices (with their top's `ells`),
/// faces and representatives to `tile`.
pub(crate) fn hang(
    tile: &mut TileGeometry,
    border: &HashSet<Key>,
    g: f64,
    room: usize,
    lattice: &LatticePlan,
) -> Result<Skirt, JobError> {
    let reach = 2. * g;
    let mut skirt = Skirt::default();
    if !(reach > 0. && reach.is_finite()) || border.is_empty() {
        return Ok(skirt);
    }
    let surface = tile.triangles.len();
    let mut uses: HashMap<(u32, u32), u32> = HashMap::default();
    // Faces with three distinct vertices only, as validators count open edges (a point or
    // partly collapsed face passed through from the leaves bounds nothing).
    for t in tile.triangles.iter().filter(|t| distinct(t)) {
        for k in 0..3 {
            let (a, b) = (t[k], t[(k + 1) % 3]);
            *uses.entry((a.min(b), a.max(b))).or_default() += 1;
        }
    }
    let on_border = |v: u32| border.contains(&key(tile.positions[v as usize]));
    // Directed open border edges (a -> b as the surface face uses it) and their faces.
    let mut edges: Vec<(u32, u32, usize)> = Vec::new();
    // Over the faces `uses` counted (three distinct vertices), keeping each face's index.
    for (i, t) in tile
        .triangles
        .iter()
        .enumerate()
        .filter(|(_, t)| distinct(t))
    {
        for k in 0..3 {
            let (a, b) = (t[k], t[(k + 1) % 3]);
            if uses[&(a.min(b), a.max(b))] == 1 && on_border(a) && on_border(b) {
                edges.push((a, b, i));
            }
        }
    }
    if edges.is_empty() {
        return Ok(skirt);
    }
    // Per top vertex: the area-weighted normal sum of its incident surface faces.
    let mut normal: HashMap<u32, V3> = HashMap::default();
    for &(a, b, _) in &edges {
        normal.insert(a, [0.; 3]);
        normal.insert(b, [0.; 3]);
    }
    for t in &tile.triangles {
        if !t.iter().any(|v| normal.contains_key(v)) {
            continue;
        }
        let p = t.map(|v| tile.positions[v as usize].map(f64::from));
        let n = cross(sub(p[1], p[0]), sub(p[2], p[0]));
        for v in t {
            if let Some(s) = normal.get_mut(v) {
                for a in 0..3 {
                    s[a] += n[a];
                }
            }
        }
    }
    let surface_keys: HashSet<Key> = tile.positions.iter().map(|p| key(*p)).collect();
    // A bottom per top vertex: on its leaf lattice, within 2 G, distinct from the surface.
    let mut bottoms: HashMap<u32, Option<[f32; 3]>> = HashMap::default();
    let mut tops: Vec<u32> = normal.keys().copied().collect();
    tops.sort_unstable();
    for v in tops {
        let top = tile.positions[v as usize];
        let s = normal[&v];
        let length = norm(s);
        let down = if length > 0. && length.is_finite() {
            s.map(|x| -x / length)
        } else {
            [0., -1., 0.]
        };
        let mut along = reach;
        let mut found = None;
        for _ in 0..SHORTEN {
            let p: [f32; 3] = std::array::from_fn(|a| (f64::from(top[a]) + down[a] * along) as f32);
            let q = lattice.canonical(p, tile.ells[v as usize])?;
            if key(q) == key(top) {
                break;
            }
            let d = distance(q, top);
            if d <= reach {
                if !surface_keys.contains(&key(q)) {
                    found = Some(q);
                }
                break;
            }
            // Snapping rounds to the nearest lattice point: aiming short by the overshoot
            // alone lands on the same point again.
            along *= SHORTER;
        }
        bottoms.insert(v, found);
    }
    edges.retain(|&(a, b, _)| bottoms[&a].is_some() && bottoms[&b].is_some());
    // Chains: every edge once, from chain starts (no incoming edge) first, then loops.
    let mut outgoing: HashMap<u32, Vec<usize>> = HashMap::default();
    let mut incoming: HashSet<u32> = HashSet::default();
    for (e, &(a, b, _)) in edges.iter().enumerate() {
        outgoing.entry(a).or_default().push(e);
        incoming.insert(b);
    }
    let mut used = vec![false; edges.len()];
    let mut chains: Vec<Vec<usize>> = Vec::new();
    let starts: Vec<usize> = (0..edges.len())
        .filter(|&e| !incoming.contains(&edges[e].0))
        .chain(0..edges.len())
        .collect();
    for start in starts {
        if used[start] {
            continue;
        }
        let mut chain = Vec::new();
        let mut e = start;
        loop {
            used[e] = true;
            chain.push(e);
            let Some(next) = outgoing
                .get(&edges[e].1)
                .and_then(|out| out.iter().copied().find(|&n| !used[n]))
            else {
                break;
            };
            e = next;
        }
        chains.push(chain);
    }
    // Fans.
    let mut room = room;
    let mut lower: HashMap<u32, u32> = HashMap::default();
    for chain in &chains {
        // As much of the chain as the room holds (whole runs plus a last partial one).
        let mut n = chain.len();
        while n > 0 && n + n.div_ceil(FAN) > room {
            n -= 1;
        }
        if n == 0 {
            continue;
        }
        room -= n + n.div_ceil(FAN);
        let chain = &chain[..n];
        let mut down = |v: u32, tile: &mut TileGeometry| -> Result<u32, JobError> {
            if let Some(&w) = lower.get(&v) {
                return Ok(w);
            }
            let w = u32::try_from(tile.positions.len()).map_err(|_| {
                JobError::new(JobErrorKind::InvalidState, "skirt vertices exceed u32")
            })?;
            let q = bottoms[&v].unwrap_or(tile.positions[v as usize]);
            tile.positions.push(q);
            tile.ells.push(tile.ells[v as usize]);
            lower.insert(v, w);
            skirt.pairs.push((v, w));
            Ok(w)
        };
        let mut run_bottom = down(edges[chain[0]].0, tile)?;
        for (k, &e) in chain.iter().enumerate() {
            let (a, b, face) = edges[e];
            let r = tile.representative[face];
            // The surface uses a -> b; the skirt uses b -> a, then hangs.
            tile.triangles.push([b, a, run_bottom]);
            tile.representative.push(r);
            if (k + 1) % FAN == 0 || k + 1 == n {
                let next = down(b, tile)?;
                tile.triangles.push([b, run_bottom, next]);
                tile.representative.push(r);
                run_bottom = next;
            }
        }
    }
    skirt.faces = tile.triangles.len() - surface;
    Ok(skirt)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A flat strip of `n` unit squares along +X at y = 0 (normals +Y), every vertex on the
    /// border.
    fn strip(n: u32) -> (TileGeometry, HashSet<Key>) {
        let mut positions = Vec::new();
        for i in 0..=n {
            positions.push([i as f32, 0., 0.]);
            positions.push([i as f32, 0., 1.]);
        }
        let mut triangles = Vec::new();
        for i in 0..n {
            let (a, b, c, d) = (2 * i, 2 * i + 1, 2 * i + 2, 2 * i + 3);
            triangles.push([a, b, c]);
            triangles.push([c, b, d]);
        }
        let border = positions.iter().map(|p| key(*p)).collect();
        let tile = TileGeometry {
            key: crate::mesh_large::hlod::store::TileKey {
                first: 0,
                end: 1,
                depth: 0,
                leaf_begin: 0,
                leaf_end: 1,
            },
            ells: vec![0; positions.len()],
            positions,
            representative: vec![0; triangles.len()],
            triangles,
            primitives: Vec::new(),
            interface: Vec::new(),
            geometric_error: 0.,
            published_error: 0.,
            surface_error: 0.,
            decoded_override: Vec::new(),
            texture: Default::default(),
            quick: false,
            lease: None,
        };
        (tile, border)
    }

    #[test]
    fn a_fan_skirt_has_one_face_per_edge_and_one_connector_per_run() {
        let (mut tile, border) = strip(8);
        let lattice = LatticePlan::float_for_tests();
        let skirt = hang(&mut tile, &border, 0.25, usize::MAX, &lattice).expect("skirt");
        // The strip's open border: 8 + 8 long edges and 2 ends, all on the border, in one loop.
        let edges: usize = 18;
        assert_eq!(skirt.faces, edges + edges.div_ceil(FAN));
        for &(top, bottom) in &skirt.pairs {
            let d = distance(
                tile.positions[top as usize],
                tile.positions[bottom as usize],
            );
            assert!(d > 0. && d <= 0.5, "{d}");
            // Flat ground (normal +Y): the skirt hangs straight down.
            assert!(tile.positions[bottom as usize][1] < 0.);
        }
    }

    /// A partly collapsed face [a, a, b] passed through from the leaves, whose corners are
    /// shared border points, bounds nothing: `need` and `hang` skip it (they once indexed
    /// its edge a -> b in a count of distinct faces only, and panicked).
    #[test]
    fn a_collapsed_face_on_the_border_hangs_no_skirt() {
        let (mut tile, border) = strip(4);
        let (plain, _) = strip(4);
        // Corners 0 and 4 are on the strip's open border (and on `border`), and no face
        // with three distinct vertices has the edge between them.
        tile.triangles.push([0, 0, 4]);
        tile.representative.push(0);
        let lattice = LatticePlan::float_for_tests();
        assert_eq!(need(&tile, &border), need(&plain, &border));
        let n = tile.triangles.len();
        let skirt = hang(&mut tile, &border, 0.25, usize::MAX, &lattice).expect("skirt");
        let mut reference = plain;
        let m = reference.triangles.len();
        let expected = hang(&mut reference, &border, 0.25, usize::MAX, &lattice).expect("skirt");
        // The same skirt as without the collapsed face, face for face.
        assert!(skirt.faces > 0);
        assert_eq!(tile.triangles[n..], reference.triangles[m..]);
        assert_eq!(skirt.faces, expected.faces);
    }

    /// A chain longer than the room hangs as many whole runs as fit, then a partial one.
    #[test]
    fn a_chain_past_the_room_hangs_what_fits() {
        let (mut tile, border) = strip(8);
        let lattice = LatticePlan::float_for_tests();
        let n = tile.triangles.len();
        let skirt = hang(&mut tile, &border, 0.25, 7, &lattice).expect("skirt");
        // 5 edges (one run of 4 and one of 1) take 5 + 2 = 7 faces.
        assert_eq!(skirt.faces, 7);
        assert_eq!(tile.triangles.len(), n + 7);
    }

    #[test]
    fn no_skirt_without_border_points_room_or_length() {
        let (mut tile, border) = strip(2);
        let lattice = LatticePlan::float_for_tests();
        let n = tile.triangles.len();
        assert_eq!(
            hang(&mut tile, &HashSet::default(), 1., 99, &lattice)
                .expect("skirt")
                .faces,
            0
        );
        assert_eq!(
            hang(&mut tile, &border, 0., 99, &lattice)
                .expect("skirt")
                .faces,
            0
        );
        assert_eq!(
            hang(&mut tile, &border, 1., 1, &lattice)
                .expect("skirt")
                .faces,
            0
        );
        assert_eq!(tile.triangles.len(), n);
    }
}
