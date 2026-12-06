//! The quick coarse reduction (`--coarseMode quick`): a cell's children merged and reduced
//! to a triangle target with no border contract, no topology guards and no ladder. S2 and
//! certification measure the result like any build, so its G is honest; the border is a
//! subset of the children's border vertices, and skirts (`super::super::skirt`) cover the
//! gaps beside neighbours.
//!
//! Reduction, in order until the output fits the target:
//! 1. whole-cell meshopt (absolute error, `Permissive`) with every connected component's
//!    largest face locked (its anchor), so no part can vanish;
//! 2. speck stand-ins: components under S faces (S = 8, 32, 128, 512) become one original
//!    face per occupied voxel, the voxel doubling until they fit a quarter of the target;
//!    the rest is anchored and reduced to the remainder (at S = 512, unlocked);
//! 3. whole-cell meshopt with nothing locked;
//! 4. vertex clustering with the anchors locked, then without them.
//!
//! Zero-area components (every face's corners collinear) have no anchor and no area to
//! reduce: in step 1 they pass through unchanged, so a line stays a line and S2 finds it.
//! From step 2 on they are specks: kept whole while the specks fit their quarter of the
//! target, else one face per voxel, so that they cannot crowd out the rest.
use super::{merge_with, Built, Merged};
use crate::mesh_large::hlod::store::{StoppingBound, TileGeometry, TileKey};
use crate::JobError;
use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

/// The speck sizes tried in step 2, smallest first, and their paths.
const SPECK_SIZES: [(usize, Path); 4] = [
    (8, Path::Specks8),
    (32, Path::Specks32),
    (128, Path::Specks128),
    (512, Path::Specks512),
];

/// How a quick cell was reduced (reported in the run report's quick diagnostics).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Path {
    /// The merged children fit the target unreduced.
    #[default]
    Input,
    /// Step 1: every component anchored.
    Anchored,
    /// Step 2 at each speck size; at the largest, the rest unlocked if it had to be.
    Specks8,
    Specks32,
    Specks128,
    Specks512,
    Specks512Unlocked,
    /// Step 3.
    Unlocked,
    /// Step 4, with the anchors kept, then without.
    Clustered,
    ClusteredUnlocked,
}
impl Path {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Input => "input",
            Self::Anchored => "anchored",
            Self::Specks8 => "specks8",
            Self::Specks32 => "specks32",
            Self::Specks128 => "specks128",
            Self::Specks512 => "specks512",
            Self::Specks512Unlocked => "specks512Unlocked",
            Self::Unlocked => "unlocked",
            Self::Clustered => "clustered",
            Self::ClusteredUnlocked => "clusteredUnlocked",
        }
    }
}

/// What the reduction saw and did, coordinate-free (reported per tile).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Facts {
    pub path: Path,
    /// Connected components of the merged children, and of them those of zero area only.
    pub components: u64,
    pub zero_area_components: u64,
}

/// The merged children's faces once each (a reversed twin or a repeat is one face), split
/// into connected components by shared vertex.
struct Components {
    faces: Vec<[u32; 3]>,
    /// Per face: its component.
    of: Vec<usize>,
    /// Per component: its face count, whether every face has zero area, and its largest
    /// face (the anchor).
    info: Vec<Component>,
}
#[derive(Clone, Copy)]
struct Component {
    faces: usize,
    zero_area: bool,
    anchor: [u32; 3],
    anchor_area: f64,
}

/// Whether the three points are collinear (or coincide), exactly: every axis-plane
/// projection has zero orientation.
fn zero_area(p: [[f32; 3]; 3]) -> bool {
    let orient = |a: usize, b: usize| {
        let q = |i: usize| robust::Coord {
            x: f64::from(p[i][a]),
            y: f64::from(p[i][b]),
        };
        robust::orient2d(q(0), q(1), q(2))
    };
    orient(0, 1) == 0. && orient(1, 2) == 0. && orient(2, 0) == 0.
}

fn area2(p: [[f32; 3]; 3]) -> f64 {
    let p = p.map(|v| v.map(f64::from));
    let u = [p[1][0] - p[0][0], p[1][1] - p[0][1], p[1][2] - p[0][2]];
    let w = [p[2][0] - p[0][0], p[2][1] - p[0][1], p[2][2] - p[0][2]];
    let c = [
        u[1] * w[2] - u[2] * w[1],
        u[2] * w[0] - u[0] * w[2],
        u[0] * w[1] - u[1] * w[0],
    ];
    c[0] * c[0] + c[1] * c[1] + c[2] * c[2]
}

fn find(parent: &mut [usize], mut a: usize) -> usize {
    while parent[a] != a {
        parent[a] = parent[parent[a]];
        a = parent[a];
    }
    a
}

/// Union-find roots of `triangles`' vertices (`n` of them), joined along faces.
fn roots(n: usize, triangles: &[[u32; 3]]) -> Vec<usize> {
    let mut parent: Vec<usize> = (0..n).collect();
    for t in triangles {
        for k in 1..3 {
            let (a, b) = (
                find(&mut parent, t[0] as usize),
                find(&mut parent, t[k] as usize),
            );
            if a != b {
                parent[a.max(b)] = a.min(b);
            }
        }
    }
    parent
}

fn components(merged: &Merged) -> Components {
    let mut seen: HashSet<[u32; 3]> = HashSet::default();
    let faces: Vec<[u32; 3]> = merged
        .triangles
        .iter()
        .copied()
        .filter(|t| {
            let mut k = *t;
            k.sort_unstable();
            seen.insert(k)
        })
        .collect();
    drop(seen);
    let mut parent = roots(merged.positions.len(), &faces);
    // Components numbered in first-face order.
    let mut number: HashMap<usize, usize> = HashMap::default();
    let mut info: Vec<Component> = Vec::new();
    let mut of = Vec::with_capacity(faces.len());
    for t in &faces {
        let root = find(&mut parent, t[0] as usize);
        let next = info.len();
        let c = *number.entry(root).or_insert(next);
        if c == next {
            info.push(Component {
                faces: 0,
                zero_area: true,
                anchor: *t,
                anchor_area: -1.,
            });
        }
        let p = t.map(|v| merged.positions[v as usize]);
        let e = &mut info[c];
        e.faces += 1;
        e.zero_area &= zero_area(p);
        let a = area2(p);
        if a > e.anchor_area {
            e.anchor_area = a;
            e.anchor = *t;
        }
        of.push(c);
    }
    Components { faces, of, info }
}

/// meshopt over `faces` (indices into `positions`) to `target` triangles, absolute error,
/// `Permissive`, with the vertices `lock` marks (one byte per position, or none) locked.
fn simplify(
    positions: &[[f32; 3]],
    faces: &[[u32; 3]],
    lock: Option<&[u8]>,
    target: usize,
) -> (Vec<[u32; 3]>, f64) {
    let indices: Vec<u32> = faces.iter().flatten().copied().collect();
    if indices.is_empty() {
        return (Vec::new(), 0.);
    }
    let mut destination = vec![0u32; indices.len()];
    let mut error = 0f32;
    let options = meshopt::SimplifyOptions::ErrorAbsolute | meshopt::SimplifyOptions::Permissive;
    // SAFETY: `indices` and `destination` hold `indices.len()` u32 (the output is at most
    // the input), `positions` holds tightly packed f32x3 (stride 12), every index is below
    // `positions.len()`, and `lock` (when given) holds one byte per position; there are no
    // attributes.
    let count = unsafe {
        meshopt::ffi::meshopt_simplifyWithAttributes(
            destination.as_mut_ptr(),
            indices.as_ptr(),
            indices.len(),
            positions.as_ptr().cast::<f32>(),
            positions.len(),
            12,
            std::ptr::null(),
            0,
            std::ptr::null(),
            0,
            lock.map_or(std::ptr::null(), <[u8]>::as_ptr),
            target.saturating_mul(3).min(indices.len()),
            f32::MAX,
            options.bits(),
            &mut error,
        )
    };
    destination.truncate(count);
    (destination.as_chunks::<3>().0.to_vec(), f64::from(error))
}

/// Vertex clustering of `faces` to at most `target` triangles where it can.
fn cluster(
    positions: &[[f32; 3]],
    faces: &[[u32; 3]],
    lock: Option<&[u8]>,
    target: usize,
) -> Vec<[u32; 3]> {
    let indices: Vec<u32> = faces.iter().flatten().copied().collect();
    if indices.is_empty() {
        return Vec::new();
    }
    let mut destination = vec![0u32; indices.len()];
    let mut relative = 0f32;
    // SAFETY: as in `simplify`.
    let count = unsafe {
        meshopt::ffi::meshopt_simplifySloppy(
            destination.as_mut_ptr(),
            indices.as_ptr(),
            indices.len(),
            positions.as_ptr().cast::<f32>(),
            positions.len(),
            12,
            lock.map_or(std::ptr::null(), <[u8]>::as_ptr),
            target.saturating_mul(3).min(indices.len()),
            f32::MAX,
            &mut relative,
        )
    };
    destination.truncate(count);
    // Clustering collapses faces onto fewer corners: every face with a repeated vertex is
    // dropped, point faces from the input included. Points survive only steps 1 and 2
    // (passed through, or stood in for); on this last path a lost point is measured into G
    // like any lost part.
    destination
        .as_chunks::<3>()
        .0
        .iter()
        .copied()
        .filter(|t| t[0] != t[1] && t[1] != t[2] && t[0] != t[2])
        .collect()
}

/// One byte per position: the corners of the anchors of the components `keep` selects.
fn anchors(merged: &Merged, c: &Components, keep: impl Fn(&Component) -> bool) -> Vec<u8> {
    let mut lock = vec![0u8; merged.positions.len()];
    for e in c.info.iter().filter(|e| !e.zero_area && keep(e)) {
        for &v in &e.anchor {
            lock[v as usize] = 1;
        }
    }
    lock
}

/// Step 1 (and step 2's remainder): the faces of the non-zero-area components `select`
/// keeps, reduced with their anchors locked (or with nothing locked), to `target`.
fn anchored(
    merged: &Merged,
    c: &Components,
    select: impl Fn(&Component) -> bool + Copy,
    locked: bool,
    target: usize,
) -> (Vec<[u32; 3]>, f64) {
    let faces: Vec<[u32; 3]> = c
        .faces
        .iter()
        .zip(&c.of)
        .filter(|(_, k)| {
            let e = &c.info[**k];
            !e.zero_area && select(e)
        })
        .map(|(t, _)| *t)
        .collect();
    let lock = locked.then(|| anchors(merged, c, select));
    simplify(&merged.positions, &faces, lock.as_deref(), target)
}

/// The faces of zero-area components, unchanged.
fn lines(c: &Components) -> Vec<[u32; 3]> {
    c.faces
        .iter()
        .zip(&c.of)
        .filter(|(_, k)| c.info[**k].zero_area)
        .map(|(t, _)| *t)
        .collect()
}

/// Speck stand-ins: of `specks`, one original face per occupied voxel (its largest face,
/// the first on a tie), the voxel doubling from 1/1024 of the specks' extent until at most
/// `budget` remain. Sorted.
fn stand_ins(merged: &Merged, specks: &[[u32; 3]], budget: usize) -> Vec<[u32; 3]> {
    if specks.len() <= budget {
        return specks.to_vec();
    }
    let centroid = |t: &[u32; 3]| -> [f64; 3] {
        std::array::from_fn(|k| {
            t.iter()
                .map(|&v| f64::from(merged.positions[v as usize][k]))
                .sum::<f64>()
                / 3.
        })
    };
    let (mut lo, mut hi) = ([f64::MAX; 3], [f64::MIN; 3]);
    for t in specks {
        let c = centroid(t);
        for k in 0..3 {
            lo[k] = lo[k].min(c[k]);
            hi[k] = hi[k].max(c[k]);
        }
    }
    let extent = (0..3).map(|k| hi[k] - lo[k]).fold(0., f64::max).max(1e-6);
    let mut h = extent / 1024.;
    loop {
        let mut best: HashMap<[u64; 3], ([u32; 3], f64)> = HashMap::default();
        for t in specks {
            let c = centroid(t);
            // Voxel indices as the bits of exact non-negative integers (c >= lo, h > 0).
            let key: [u64; 3] = std::array::from_fn(|k| ((c[k] - lo[k]) / h).floor().to_bits());
            let a = area2(t.map(|v| merged.positions[v as usize]));
            let e = best.entry(key).or_insert((*t, -1.));
            if a > e.1 {
                *e = (*t, a);
            }
        }
        if best.len() <= budget {
            let mut v: Vec<[u32; 3]> = best.into_values().map(|(t, _)| t).collect();
            v.sort_unstable();
            return v;
        }
        h *= 2.;
    }
}

/// Step 2 at speck size `size`: stand-ins for the components under `size` faces and the
/// zero-area ones, and the rest anchored (or, with `unlocked`, reduced with nothing
/// locked) to what remains of `target`.
fn specks(
    merged: &Merged,
    c: &Components,
    size: usize,
    unlocked: bool,
    target: usize,
) -> (Vec<[u32; 3]>, f64) {
    let small: Vec<[u32; 3]> = c
        .faces
        .iter()
        .zip(&c.of)
        .filter(|(_, k)| {
            let e = &c.info[**k];
            e.zero_area || e.faces < size
        })
        .map(|(t, _)| *t)
        .collect();
    // Zero-area components join the specks: unbudgeted, enough of them would leave no
    // room for the rest and push the cell to an unlocked reduction, which loses every
    // small part. Within the quarter budget they are all kept.
    let kept = stand_ins(merged, &small, (target / 4).max(1));
    let rest = target.saturating_sub(kept.len());
    let (mut out, error) = anchored(merged, c, |e| e.faces >= size, !unlocked, rest);
    out.extend(kept);
    (out, error)
}

/// The quick reduction of `children` (skirts already stripped) to `target` triangles, and
/// at most `cap`. `None` when even clustering without anchors cannot reach the cap.
pub(crate) fn reduce(
    tile: TileKey,
    children: &[TileGeometry],
    target: usize,
    cap: usize,
    check: &(dyn Fn() -> Result<(), JobError> + Sync),
) -> Result<Option<(Built, Facts)>, JobError> {
    check()?;
    let _cpu = crate::mesh_large::hlod::cpu_profile::start(
        crate::mesh_large::hlod::cpu_profile::Stage::Simplify,
        children.iter().map(|c| c.triangles.len()).sum(),
    );
    // Faces whose corners weld onto one or two points stay: a point component is
    // published as the same degenerate face the leaves publish, so it costs no G.
    let merged = merge_with(children, true);
    let children_error = children
        .iter()
        .map(|c| c.geometric_error)
        .fold(0., f64::max);
    let input = merged.triangles.len();
    let c = components(&merged);
    let mut facts = Facts {
        path: Path::Input,
        components: c.info.len() as u64,
        zero_area_components: c.info.iter().filter(|e| e.zero_area).count() as u64,
    };
    let (output, error, stopping) = if input <= target {
        (merged.triangles.clone(), 0., StoppingBound::Input)
    } else {
        let (output, error, path) = ladder(&merged, &c, target, cap, check)?;
        facts.path = path;
        (output, error, StoppingBound::TriangleBudget)
    };
    drop(c);
    if output.is_empty() || output.len() > cap {
        return Ok(None);
    }
    let mut built = assemble(
        tile,
        &merged,
        &output,
        error,
        children_error,
        input,
        stopping,
    )?;
    dropped(&merged, &output, &mut built);
    Ok(Some((built, facts)))
}

/// The children's components (faces joined by shared vertices, which `merge` welds by
/// canonical key, as the validators recount them) that the output holds no vertex of: their
/// count and diameter in the receipts, and their faces for S2 to measure into G.
fn dropped(merged: &Merged, output: &[[u32; 3]], built: &mut Built) {
    // Faces with three distinct vertices only, as the validators recount drops: a lost
    // point face is measured by S2 like any source face, but is not a component.
    let faces: Vec<[u32; 3]> = merged
        .triangles
        .iter()
        .copied()
        .filter(|t| t[0] != t[1] && t[1] != t[2] && t[0] != t[2])
        .collect();
    let mut parent = roots(merged.positions.len(), &faces);
    let mut kept = vec![false; merged.positions.len()];
    for &v in output.iter().flatten() {
        let r = find(&mut parent, v as usize);
        kept[r] = true;
    }
    let mut bounds: HashMap<usize, ([f64; 3], [f64; 3])> = HashMap::default();
    let change = &mut built.change;
    for t in &faces {
        let r = find(&mut parent, t[0] as usize);
        if kept[r] {
            continue;
        }
        let p = t.map(|v| merged.positions[v as usize]);
        change.dropped.push(p);
        let b = bounds.entry(r).or_insert(([f64::MAX; 3], [f64::MIN; 3]));
        for q in p {
            for a in 0..3 {
                b.0[a] = b.0[a].min(f64::from(q[a]));
                b.1[a] = b.1[a].max(f64::from(q[a]));
            }
        }
    }
    let diameter = bounds
        .values()
        .map(|(lo, hi)| (0..3).map(|a| (hi[a] - lo[a]).powi(2)).sum::<f64>().sqrt())
        .fold(0., f64::max);
    let count = bounds.len() as u64;
    for receipt in [&mut change.receipt, &mut built.topology] {
        receipt.dropped_components = count;
        receipt.max_dropped_component_diameter = diameter;
    }
}

fn ladder(
    merged: &Merged,
    c: &Components,
    target: usize,
    cap: usize,
    check: &(dyn Fn() -> Result<(), JobError> + Sync),
) -> Result<(Vec<[u32; 3]>, f64, Path), JobError> {
    let fits = |o: &[[u32; 3]]| !o.is_empty() && o.len() <= target;
    // 1. Every component anchored; lines pass through.
    let lines = lines(c);
    let (mut out, error) = anchored(
        merged,
        c,
        |_| true,
        true,
        target.saturating_sub(lines.len()),
    );
    out.extend(lines);
    if fits(&out) {
        return Ok((out, error, Path::Anchored));
    }
    // 2. Speck stand-ins at growing sizes; at the largest, the rest unlocked.
    let mut last = None;
    for (i, &(size, mut path)) in SPECK_SIZES.iter().enumerate() {
        check()?;
        let mut attempt = specks(merged, c, size, false, target);
        if !fits(&attempt.0) && i + 1 == SPECK_SIZES.len() {
            attempt = specks(merged, c, size, true, target);
            path = Path::Specks512Unlocked;
        }
        if fits(&attempt.0) {
            return Ok((attempt.0, attempt.1, path));
        }
        last = Some((attempt, path));
    }
    if let Some(((out, error), path)) = last {
        if !out.is_empty() && out.len() <= cap {
            return Ok((out, error, path));
        }
    }
    // 3. Whole cell, nothing locked.
    check()?;
    let (out, error) = simplify(&merged.positions, &c.faces, None, target);
    if !out.is_empty() && out.len() <= cap {
        return Ok((out, error, Path::Unlocked));
    }
    // 4. Clustering, anchors kept, then not.
    check()?;
    let lock = anchors(merged, c, |_| true);
    let out = cluster(&merged.positions, &c.faces, Some(&lock), cap);
    if !out.is_empty() && out.len() <= cap {
        return Ok((out, f64::NAN, Path::Clustered));
    }
    let out = cluster(&merged.positions, &c.faces, None, cap);
    Ok((out, f64::NAN, Path::ClusteredUnlocked))
}

/// The output compacted to the vertices it uses, in first-use order, as a contract-free
/// build: no interface, and the last-resort stage that licenses any closure, opening or
/// drop (measured into G by S2). Every vertex is locked, so it publishes at its
/// leaf-canonical decode: the parent's canonical keys are its children's, which the drop
/// recount compares, and its skirts' re-encode cannot move it.
fn assemble(
    tile: TileKey,
    merged: &Merged,
    output: &[[u32; 3]],
    simplifier_error: f64,
    children_error: f64,
    input: usize,
    stopping: StoppingBound,
) -> Result<Built, JobError> {
    let too_many = || {
        JobError::new(
            crate::JobErrorKind::InvalidState,
            "quick tile vertices or input exceed u32",
        )
    };
    let mut remap = vec![u32::MAX; merged.keys.len()];
    let mut geometry = TileGeometry {
        key: tile,
        ells: Vec::new(),
        positions: Vec::new(),
        triangles: Vec::with_capacity(output.len()),
        representative: vec![0; output.len()],
        primitives: vec![merged.representative[0]],
        interface: Vec::new(),
        geometric_error: 0.,
        published_error: 0.,
        surface_error: 0.,
        decoded_override: Vec::new(),
        texture: Default::default(),
        quick: true,
        lease: None,
    };
    for t in output {
        let mut out = [0u32; 3];
        for (o, &v) in out.iter_mut().zip(t) {
            let slot = &mut remap[v as usize];
            if *slot == u32::MAX {
                *slot = u32::try_from(geometry.positions.len()).map_err(|_| too_many())?;
                geometry.ells.push(merged.ells[v as usize]);
                geometry.positions.push(merged.positions[v as usize]);
            }
            *o = *slot;
        }
        geometry.triangles.push(out);
    }
    let vertices = geometry.positions.len();
    Ok(Built {
        locked: vec![true; vertices],
        generated: Vec::new(),
        stopping,
        // Clustering reports a relative error; S2 measures the published G either way.
        simplifier_error: if simplifier_error.is_finite() {
            simplifier_error
        } else {
            0.
        },
        children_error,
        input_triangles: u32::try_from(input).map_err(|_| too_many())?,
        protected_faces: 0,
        retries: 0,
        last_resort: true,
        staged: false,
        rejection: None,
        primary: false,
        p1: false,
        last_resort_stage: 3,
        relief_stuck: 0,
        interface_vertices: 0,
        interface_segments: 0,
        reoriented: 0,
        search: Default::default(),
        topology: Default::default(),
        change: Default::default(),
        controls: Default::default(),
        geometry,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh_large::hlod::store::SourcePrimitive;

    const KEY: TileKey = TileKey {
        first: 0,
        end: 1,
        depth: 0,
        leaf_begin: 0,
        leaf_end: 1,
    };

    fn child(positions: Vec<[f32; 3]>, triangles: Vec<[u32; 3]>) -> TileGeometry {
        TileGeometry {
            key: KEY,
            ells: vec![0; positions.len()],
            positions,
            representative: vec![0; triangles.len()],
            triangles,
            primitives: vec![SourcePrimitive {
                node: 0,
                mesh: 0,
                primitive: 0,
                expanded_ordinal: 0,
                material: u32::MAX,
            }],
            interface: Vec::new(),
            geometric_error: 0.,
            published_error: 0.,
            surface_error: 0.,
            decoded_override: Vec::new(),
            texture: Default::default(),
            quick: false,
            lease: None,
        }
    }

    /// An n x n grid sheet of unit cells (2 n^2 faces), bumpy so it does not collapse to
    /// two triangles, at x offset `x0`.
    fn sheet(n: u32, x0: f32) -> TileGeometry {
        let mut positions = Vec::new();
        for i in 0..=n {
            for j in 0..=n {
                let h = ((i * 7 + j * 13) % 5) as f32 * 0.1;
                positions.push([x0 + i as f32, h, j as f32]);
            }
        }
        let mut triangles = Vec::new();
        for i in 0..n {
            for j in 0..n {
                let v = i * (n + 1) + j;
                triangles.push([v, v + 1, v + n + 1]);
                triangles.push([v + 1, v + n + 2, v + n + 1]);
            }
        }
        child(positions, triangles)
    }

    /// `count` separate small triangles (each its own component) on a row beside the sheet.
    fn specks(count: u32) -> TileGeometry {
        let mut positions = Vec::new();
        let mut triangles = Vec::new();
        for k in 0..count {
            let x = 200. + (k % 100) as f32 * 2.;
            let z = (k / 100) as f32 * 2.;
            let v = positions.len() as u32;
            positions.extend([[x, 0., z], [x + 0.5, 0., z], [x, 0., z + 0.5]]);
            triangles.push([v, v + 1, v + 2]);
        }
        child(positions, triangles)
    }

    fn ok() -> Result<(), JobError> {
        Ok(())
    }

    #[test]
    fn every_component_keeps_its_anchor_face() {
        let children = [sheet(30, 0.), specks(20)];
        let (built, facts) = reduce(KEY, &children, 400, 500, &ok).unwrap().unwrap();
        assert_eq!(facts.path, Path::Anchored);
        assert_eq!(facts.components, 21);
        assert!(built.geometry.triangles.len() <= 400);
        // Every speck survives: nothing is dropped.
        assert_eq!(built.topology.dropped_components, 0);
        assert!(built.change.dropped.is_empty());
        assert!(built.locked.iter().all(|l| *l));
    }

    #[test]
    fn too_many_specks_become_one_face_per_voxel_and_the_rest_are_declared_drops() {
        let children = [sheet(30, 0.), specks(3000)];
        let (built, facts) = reduce(KEY, &children, 1000, 1100, &ok).unwrap().unwrap();
        assert_eq!(facts.path, Path::Specks8);
        let faces = built.geometry.triangles.len();
        assert!(faces <= 1000, "{faces}");
        // Each speck is one face: kept as a stand-in or dropped whole, and every dropped
        // face is handed to S2.
        let kept_specks = built
            .geometry
            .triangles
            .iter()
            .filter(|t| built.geometry.positions[t[0] as usize][0] >= 200.)
            .count() as u64;
        assert!(kept_specks > 0 && kept_specks <= 250, "{kept_specks}");
        assert_eq!(built.topology.dropped_components, 3000 - kept_specks);
        assert_eq!(built.change.dropped.len() as u64, 3000 - kept_specks);
        assert_eq!(built.change.receipt.dropped_components, 3000 - kept_specks);
    }

    #[test]
    fn a_zero_area_component_passes_through_as_a_line() {
        // Three collinear faces on distinct points (a line), far from the sheet.
        let line = child(
            vec![
                [500., 0., 0.],
                [501., 0., 0.],
                [502., 0., 0.],
                [503., 0., 0.],
            ],
            vec![[0, 1, 2], [1, 2, 3], [0, 2, 3]],
        );
        let children = [sheet(20, 0.), line];
        let (built, facts) = reduce(KEY, &children, 200, 300, &ok).unwrap().unwrap();
        assert_eq!(facts.path, Path::Anchored);
        assert_eq!(facts.zero_area_components, 1);
        let g = &built.geometry;
        let on_line = g
            .triangles
            .iter()
            .filter(|t| t.iter().all(|&v| g.positions[v as usize][0] >= 500.))
            .count();
        assert_eq!(on_line, 3);
        assert_eq!(built.topology.dropped_components, 0);
    }

    /// `count` zero-area components (two collinear faces each) on a row beside the sheet.
    fn lines(count: u32) -> TileGeometry {
        let mut positions = Vec::new();
        let mut triangles = Vec::new();
        for k in 0..count {
            let x = 200. + (k % 100) as f32 * 2.;
            let z = 100. + (k / 100) as f32 * 2.;
            let v = positions.len() as u32;
            positions.extend([
                [x, 0., z],
                [x + 0.25, 0., z],
                [x + 0.5, 0., z],
                [x + 1., 0., z],
            ]);
            triangles.extend([[v, v + 1, v + 2], [v + 1, v + 2, v + 3]]);
        }
        child(positions, triangles)
    }

    /// Zero-area components beyond the target do not push the cell past the speck step
    /// (where nothing is anchored and every small part can vanish): they join the speck
    /// stand-ins, and every component lost is declared and measured.
    #[test]
    fn too_many_zero_area_components_become_stand_ins_not_an_unlocked_cell() {
        let children = [sheet(30, 0.), specks(40), lines(1500)];
        let (built, facts) = reduce(KEY, &children, 1000, 1100, &ok).unwrap().unwrap();
        assert_eq!(facts.zero_area_components, 1500);
        assert!(
            matches!(
                facts.path,
                Path::Specks8 | Path::Specks32 | Path::Specks128 | Path::Specks512
            ),
            "{:?}",
            facts.path
        );
        // Every ordinary speck (40 single faces, beside the lines) keeps a stand-in or is
        // declared; the sheet keeps its anchor.
        let g = &built.geometry;
        assert!(g.triangles.len() <= 1000);
        assert!(g
            .triangles
            .iter()
            .any(|t| g.positions[t[0] as usize][0] < 200.));
        let lost = built.topology.dropped_components;
        assert_eq!(built.change.receipt.dropped_components, lost);
        assert!(lost > 0 && lost < 1540, "{lost}");
    }

    /// Clustering (step 4) keeps no face with a repeated vertex, a point face of the input
    /// included: points reach a quick tile through steps 1 and 2 only.
    #[test]
    fn clustering_drops_point_faces() {
        let mut tile = sheet(20, 0.);
        let p = tile.positions.len() as u32;
        tile.positions.push([500., 0., 0.]);
        tile.triangles.push([p, p, p]);
        let out = cluster(&tile.positions, &tile.triangles, None, 100);
        assert!(!out.is_empty() && out.len() <= 100);
        assert!(out
            .iter()
            .all(|t| t[0] != t[1] && t[1] != t[2] && t[0] != t[2]));
        assert!(out.iter().all(|t| !t.contains(&p)));
    }

    #[test]
    fn collinear_and_coincident_corners_have_zero_area_exactly() {
        assert!(zero_area([[0., 0., 0.], [1., 1., 1.], [3., 3., 3.]]));
        assert!(zero_area([[1., 2., 3.]; 3]));
        assert!(!zero_area([[0., 0., 0.], [1., 0., 0.], [0., 1e-30, 0.]]));
        assert!(!zero_area([
            [0.1, 0.2, 0.3],
            [0.4, 0.5, 0.6],
            [0.7, 0.8, 0.900_001]
        ]));
    }
}
