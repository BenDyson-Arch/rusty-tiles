//! HLOD S1 acceptance: real runs on small analytic fixtures, checked on DECODED published
//! bytes by an independent census (its own GLB decoder; interfaces derived from the decoded
//! leaves alone, never from producer records), plus the controls that must fail.
mod border_census;
use super::{error::Schedule, CoarseMode, Mutation, Settings};
use crate::{
    content_integrity::meshopt::{self as codec, Mode},
    mesh_large::{
        config::Profile,
        delivery::{mesh_leaves_to_3tz, MeshTilesetRequest},
        leaves::{
            geometry::LatticePlan,
            producer::{mesh_to_leaf_payloads, LeafOutputRequest, LeafProfile},
        },
        records::Bounds,
        TilerJobs, TilerRequest,
    },
    validate::{inspect, ValidationRequest},
    JobErrorKind, RunControl,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs,
    io::Read,
    num::NonZeroUsize,
    path::{Path, PathBuf},
};

// ---------------------------------------------------------------------------------------
// Fixtures (IEEE + - * / only, so inputs are identical on every platform).

#[derive(Clone)]
struct Mesh {
    positions: Vec<[f32; 3]>,
    indices: Vec<u32>,
    color: [f64; 4],
}

fn write_gltf(dir: &Path, meshes: &[Mesh]) -> PathBuf {
    write_gltf_scaled(dir, meshes, &[])
}

/// `write_gltf` with a node scale per mesh (`[1; 3]` where `scales` is shorter).
fn write_gltf_scaled(dir: &Path, meshes: &[Mesh], scales: &[[f32; 3]]) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let mut bin = Vec::new();
    let (mut views, mut accessors, mut gltf_meshes, mut nodes, mut materials) =
        (vec![], vec![], vec![], vec![], vec![]);
    for (i, m) in meshes.iter().enumerate() {
        let start = bin.len();
        let mut lo = [f32::INFINITY; 3];
        let mut hi = [f32::NEG_INFINITY; 3];
        for p in &m.positions {
            for a in 0..3 {
                bin.extend(p[a].to_le_bytes());
                lo[a] = lo[a].min(p[a]);
                hi[a] = hi[a].max(p[a]);
            }
        }
        views.push(json!({"buffer":0,"byteOffset":start,"byteLength":bin.len()-start}));
        accessors.push(json!({"bufferView":views.len()-1,"componentType":5126,"count":m.positions.len(),"type":"VEC3","min":lo,"max":hi}));
        let start = bin.len();
        for v in &m.indices {
            bin.extend(v.to_le_bytes());
        }
        views.push(json!({"buffer":0,"byteOffset":start,"byteLength":bin.len()-start}));
        accessors.push(json!({"bufferView":views.len()-1,"componentType":5125,"count":m.indices.len(),"type":"SCALAR"}));
        gltf_meshes.push(json!({"primitives":[{"attributes":{"POSITION":accessors.len()-2},"indices":accessors.len()-1,"material":i}]}));
        nodes.push(json!({"mesh":i,"scale":scales.get(i).copied().unwrap_or([1.; 3])}));
        materials
            .push(json!({"pbrMetallicRoughness":{"baseColorFactor":m.color,"metallicFactor":0.0}}));
    }
    fs::write(dir.join("scene.bin"), &bin).unwrap();
    let doc = json!({"asset":{"version":"2.0"},"scene":0,"scenes":[{"nodes":(0..meshes.len()).collect::<Vec<_>>()}],
        "nodes":nodes,"meshes":gltf_meshes,"materials":materials,
        "buffers":[{"uri":"scene.bin","byteLength":bin.len()}],"bufferViews":views,"accessors":accessors});
    let path = dir.join("scene.gltf");
    fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
    path
}

/// A smooth bump surface: rational, so exact on every platform.
fn bump(x: f32, z: f32) -> f32 {
    let (u, v) = ((x - 50.) / 30., (z - 50.) / 30.);
    4. / (1. + u * u + v * v) + 0.01 * x
}

/// A grid of `cells_x × cells_z` quads over `[x0, x1] × [z0, z1]` at height `y(x, z)`.
fn grid(
    cells: (usize, usize),
    x: (f32, f32),
    z: (f32, f32),
    y: &dyn Fn(f32, f32) -> f32,
    color: [f64; 4],
) -> Mesh {
    let (nx, nz) = cells;
    let mut m = Mesh {
        positions: vec![],
        indices: vec![],
        color,
    };
    for i in 0..=nx {
        for j in 0..=nz {
            let px = x.0 + (x.1 - x.0) * i as f32 / nx as f32;
            let pz = z.0 + (z.1 - z.0) * j as f32 / nz as f32;
            m.positions.push([px, y(px, pz), pz]);
        }
    }
    let w = nz + 1;
    for i in 0..nx {
        for j in 0..nz {
            let v = |a: usize, c: usize| (a * w + c) as u32;
            m.indices.extend([v(i, j), v(i, j + 1), v(i + 1, j)]);
            m.indices
                .extend([v(i + 1, j), v(i, j + 1), v(i + 1, j + 1)]);
        }
    }
    m
}

/// A bumpy sheet in two primitives (materials) meeting along a welded seam.
fn sheet() -> Vec<Mesh> {
    vec![
        grid((30, 60), (0., 50.), (0., 100.), &bump, [0.6, 0.5, 0.4, 1.]),
        grid(
            (30, 60),
            (50., 100.),
            (0., 100.),
            &bump,
            [0.3, 0.6, 0.3, 1.],
        ),
    ]
}

/// The T-junction line: off every coarse tile lattice (50 + 2^-9), so a border vertex
/// snapped to a coarse lattice would leave it.
const T_LINE: f32 = 50. + 1. / 512.;

/// T-junctions: the right half is twice as fine, so along x = `T_LINE` every other right
/// vertex lies on a left edge without being one of its vertices.
fn t_junction() -> Vec<Mesh> {
    // Curved across the line but straight along it, so the T-junctions are exact.
    let ridge = |x: f32, _: f32| {
        let u = (x - 50.) / 30.;
        4. / (1. + u * u) + 0.01 * x
    };
    vec![
        grid(
            (20, 40),
            (0., T_LINE),
            (0., 100.),
            &ridge,
            [0.6, 0.5, 0.4, 1.],
        ),
        grid(
            (40, 80),
            (T_LINE, 100.),
            (0., 100.),
            &ridge,
            [0.3, 0.6, 0.3, 1.],
        ),
    ]
}

/// A nonmanifold "book": three sheets share the spine line x = 50, y = 0, so every spine
/// edge has three incident triangles, in leaves that differ.
fn book() -> Vec<Mesh> {
    let flat = |_: f32, _: f32| 0.;
    let left = grid((25, 50), (0., 50.), (0., 100.), &flat, [0.6, 0.5, 0.4, 1.]);
    let right = grid(
        (25, 50),
        (50., 100.),
        (0., 100.),
        &flat,
        [0.3, 0.6, 0.3, 1.],
    );
    // The vertical page: x = 50, y in [0, 40]; built as a grid in (y, z) then swapped.
    let mut page = grid((20, 50), (0., 40.), (0., 100.), &flat, [0.5, 0.5, 0.6, 1.]);
    for p in &mut page.positions {
        *p = [50., p[0], p[2]];
    }
    vec![left, right, page]
}

fn collinear() -> Vec<Mesh> {
    let flat = |_: f32, _: f32| 2.;
    vec![
        grid(
            (1, 40),
            (0., T_LINE),
            (0., 100.),
            &flat,
            [0.6, 0.5, 0.4, 1.],
        ),
        grid(
            (30, 400),
            (T_LINE, 100.),
            (0., 100.),
            &flat,
            [0.3, 0.6, 0.3, 1.],
        ),
    ]
}

fn back_to_back() -> Vec<Mesh> {
    let top = grid(
        (40, 80),
        (0., 100.),
        (0., 100.),
        &|x, z| bump(x, z) + 1e-3 * (x / 100.),
        [0.6, 0.5, 0.4, 1.],
    );
    let mut bottom = grid((40, 80), (0., 100.), (0., 100.), &bump, [0.3, 0.6, 0.3, 1.]);
    for t in bottom.indices.chunks_mut(3) {
        t.swap(1, 2);
    }
    vec![top, bottom]
}

/// Thin islands: long 4 cm wide strips hovering over a sheet, crossing every cell, plus
/// single-triangle specks.
fn thin_islands() -> Vec<Mesh> {
    let mut out = vec![grid(
        (30, 30),
        (0., 100.),
        (0., 100.),
        &bump,
        [0.6, 0.5, 0.4, 1.],
    )];
    for k in 0..4 {
        let z0 = 12. + 25. * k as f32;
        let high = move |x: f32, _: f32| 6. + 0.02 * x;
        out.push(grid(
            (200, 1),
            (0., 100.),
            (z0, z0 + 0.04),
            &high,
            [0.9, 0.2, 0.2, 1.],
        ));
    }
    let mut specks = Mesh {
        positions: vec![],
        indices: vec![],
        color: [0.2, 0.2, 0.9, 1.],
    };
    for k in 0..40u32 {
        let (x, z) = (2.5 * k as f32 + 0.5, 97.5 - 2.4 * k as f32);
        let base = specks.positions.len() as u32;
        specks
            .positions
            .extend([[x, 8., z], [x + 0.01, 8., z], [x, 8., z + 0.01]]);
        specks.indices.extend([base, base + 1, base + 2]);
    }
    out.push(specks);
    out
}

/// A dense micro-cluster (synthetic run depths > 21, packed leaves) in a sparse frame.
fn cluster() -> Vec<Mesh> {
    let mut dense = Mesh {
        positions: vec![],
        indices: vec![],
        color: [0.4, 0.4, 0.8, 1.],
    };
    // Enough for synthetic depth 23 at 512 faces/leaf; the former 120x120 grid
    // spent most of its time on decoded degenerates and oversized test audit admission.
    let n = 48usize;
    for i in 0..=n {
        for j in 0..=n {
            let (x, z) = (i as f32 * 5e-7, j as f32 * 5e-7);
            dense.positions.push([x, 1e-7 * ((i * j) % 7) as f32, z]);
        }
    }
    for i in 0..n {
        for j in 0..n {
            let v = |a: usize, c: usize| (a * (n + 1) + c) as u32;
            dense.indices.extend([v(i, j), v(i, j + 1), v(i + 1, j)]);
            dense
                .indices
                .extend([v(i + 1, j), v(i, j + 1), v(i + 1, j + 1)]);
        }
    }
    let frame = Mesh {
        positions: vec![
            [-500., -1., -500.],
            [500., -1., -500.],
            [-500., 1., 500.],
            [500., 2., 500.],
        ],
        indices: vec![0, 2, 1, 1, 2, 3],
        color: [0.5, 0.5, 0.5, 1.],
    };
    vec![dense, frame]
}

/// A dense bumpy patch filling one octant of the root cube, and a few specks in each other
/// octant: the sparse siblings pack into shared leaves.
fn packed() -> Vec<Mesh> {
    let mut out = vec![grid(
        (24, 24),
        (0., 48.),
        (0., 48.),
        &|x, z| bump(x, z) * 0.2,
        [0.6, 0.5, 0.4, 1.],
    )];
    let mut specks = Mesh {
        positions: vec![],
        indices: vec![],
        color: [0.2, 0.2, 0.9, 1.],
    };
    for (k, (x, y, z)) in [
        (75., 2., 10.),
        (10., 2., 75.),
        (75., 2., 75.),
        (10., 70., 10.),
        (75., 70., 10.),
        (10., 70., 75.),
        (75., 70., 75.),
        (90., 95., 90.),
    ]
    .into_iter()
    .enumerate()
    {
        for j in 0..(3 + k as u32) {
            let base = specks.positions.len() as u32;
            let o = j as f32 * 1.5;
            specks
                .positions
                .extend([[x + o, y, z], [x + o + 1., y, z], [x + o, y + 0.5, z + 1.]]);
            specks.indices.extend([base, base + 1, base + 2]);
        }
    }
    out.push(specks);
    out
}

// ---------------------------------------------------------------------------------------
// Independent decoding of published bytes.

struct Decoded {
    faces: Vec<[[f32; 3]; 3]>,
    /// Feature ID of set 0 per face (u32::MAX when the corners disagree).
    features: Vec<u32>,
    table_rows: usize,
}

fn decode(bytes: &[u8]) -> Decoded {
    let u = |i: usize| u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap()) as usize;
    assert_eq!(&bytes[..4], b"glTF");
    let jl = u(12);
    let doc: Value = serde_json::from_slice(&bytes[20..20 + jl]).unwrap();
    let bin = &bytes[28 + jl..28 + jl + u(20 + jl)];
    let view = |i: usize| -> Vec<u8> {
        let v = &doc["bufferViews"][i];
        match v["extensions"].get("EXT_meshopt_compression") {
            Some(e) => {
                // #370: NONE is the default filter and is never written.
                assert!(
                    e.get("filter").is_none_or(|f| f == "OCTAHEDRAL"),
                    "meshopt filter written: {e}"
                );
                let s = e["byteOffset"].as_u64().unwrap_or(0) as usize;
                let mode = match e["mode"].as_str().unwrap() {
                    "ATTRIBUTES" => Mode::Attributes,
                    "TRIANGLES" => Mode::Triangles,
                    _ => Mode::Indices,
                };
                let mut out = codec::decode(
                    &bin[s..s + e["byteLength"].as_u64().unwrap() as usize],
                    e["count"].as_u64().unwrap() as usize,
                    e["byteStride"].as_u64().unwrap() as usize,
                    mode,
                )
                .unwrap();
                if e["filter"] == "OCTAHEDRAL" {
                    out.clear(); // Normals are not needed here.
                }
                out
            }
            None => {
                let s = v["byteOffset"].as_u64().unwrap_or(0) as usize;
                bin[s..s + v["byteLength"].as_u64().unwrap() as usize].to_vec()
            }
        }
    };
    let elements = |a: usize| -> (Vec<Vec<u8>>, u64) {
        let acc = &doc["accessors"][a];
        let n = acc["count"].as_u64().unwrap() as usize;
        let ct = acc["componentType"].as_u64().unwrap();
        let size = match ct {
            5120 | 5121 => 1,
            5122 | 5123 => 2,
            _ => 4,
        };
        let width = match acc["type"].as_str().unwrap() {
            "SCALAR" => 1,
            "VEC2" => 2,
            "VEC3" => 3,
            _ => 4,
        };
        let vi = acc["bufferView"].as_u64().unwrap() as usize;
        let data = view(vi);
        let stride = doc["bufferViews"][vi]["byteStride"]
            .as_u64()
            .map_or(size * width, |s| s as usize);
        let offset = acc["byteOffset"].as_u64().unwrap_or(0) as usize;
        (
            (0..n)
                .map(|i| data[offset + i * stride..offset + i * stride + size * width].to_vec())
                .collect(),
            ct,
        )
    };
    let scalar = |e: &[u8], ct: u64| -> u32 {
        match ct {
            5121 => u32::from(e[0]),
            5123 => u32::from(u16::from_le_bytes([e[0], e[1]])),
            5125 => u32::from_le_bytes(e[..4].try_into().unwrap()),
            _ => f32::from_le_bytes(e[..4].try_into().unwrap()) as u32,
        }
    };
    let mut out = Decoded {
        faces: vec![],
        features: vec![],
        table_rows: 0,
    };
    for root in doc["scenes"][0]["nodes"].as_array().unwrap() {
        let node = &doc["nodes"][root.as_u64().unwrap() as usize];
        let read = |key: &str, default: f32| -> Vec<f32> {
            node.get(key).map_or(vec![default; 3], |v| {
                v.as_array()
                    .unwrap()
                    .iter()
                    .map(|x| x.as_f64().unwrap() as f32)
                    .collect()
            })
        };
        let (t, s) = (read("translation", 0.), read("scale", 1.));
        for prim in doc["meshes"][node["mesh"].as_u64().unwrap() as usize]["primitives"]
            .as_array()
            .unwrap()
        {
            let (pos, ct) = elements(prim["attributes"]["POSITION"].as_u64().unwrap() as usize);
            // Client order: u * s + t in f32, unfused.
            let points: Vec<[f32; 3]> = pos
                .iter()
                .map(|e| {
                    std::array::from_fn(|a| {
                        let raw = if ct == 5123 {
                            f32::from(u16::from_le_bytes([e[2 * a], e[2 * a + 1]]))
                        } else {
                            f32::from_le_bytes(e[4 * a..4 * a + 4].try_into().unwrap())
                        };
                        let p = raw * s[a] + t[a];
                        if p == 0. {
                            0.
                        } else {
                            p
                        }
                    })
                })
                .collect();
            let feature: Vec<u32> =
                prim["attributes"]
                    .get("_FEATURE_ID_0")
                    .map_or(vec![u32::MAX; points.len()], |a| {
                        let (e, ct) = elements(a.as_u64().unwrap() as usize);
                        e.iter().map(|b| scalar(b, ct)).collect()
                    });
            let index: Vec<usize> = match prim.get("indices") {
                Some(i) => {
                    let (e, ct) = elements(i.as_u64().unwrap() as usize);
                    e.iter().map(|b| scalar(b, ct) as usize).collect()
                }
                None => (0..points.len()).collect(),
            };
            for c in index.chunks(3) {
                out.faces.push([points[c[0]], points[c[1]], points[c[2]]]);
                let f = feature[c[0]];
                out.features
                    .push(if feature[c[1]] == f && feature[c[2]] == f {
                        f
                    } else {
                        u32::MAX
                    });
            }
        }
    }
    out.table_rows = doc["extensions"]["EXT_structural_metadata"]["propertyTables"][0]["count"]
        .as_u64()
        .unwrap_or(0) as usize;
    out
}

// ---------------------------------------------------------------------------------------
// The census.

type Point = [u32; 3];
fn bits(p: [f32; 3]) -> Point {
    p.map(f32::to_bits)
}
fn seg(a: Point, b: Point) -> (Point, Point) {
    if a <= b {
        (a, b)
    } else {
        (b, a)
    }
}
fn degenerate(f: &[Point; 3]) -> bool {
    f[0] == f[1] || f[1] == f[2] || f[0] == f[2]
}

struct Tile {
    uri: String,
    depth: u32,
    begin: usize,
    end: usize,
    faces: Vec<[Point; 3]>,
    leaf: bool,
    /// A2: a tile admits declared folds: from stage 2, or declared over such a tile.
    folds: bool,
    declared: bool,
}

#[derive(Debug, Default)]
struct Census {
    /// A2 last-resort tiles, and those whose declared fold faces differ from their recount.
    last_resort_tiles: usize,
    fold_declaration_mismatches: usize,
    /// Tiles a retry published, each with its record (`last_resort_records`).
    retried_tiles: usize,
    leaves: usize,
    coarse: usize,
    max_depth: u32,
    shared_edges: usize,
    shared_vertices: usize,
    /// Shared edges with three or more incident decoded triangles.
    nonmanifold_edges: usize,
    checked_segments: usize,
    contracted_source_segments: usize,
    contracted_source_vertices: usize,
    certificate_failures: usize,
    certificate_winding_failures: usize,
    unsupported_same_direction_edges: usize,
    coincident_coarse_face_groups: usize,
    duplicate_coarse_faces: usize,
    reversed_twin_face_groups: usize,
    unsupported_coincident_face_groups: usize,
    max_same_depth_gap_m: f64,
    max_mixed_depth_gap_m: f64,
    missing_segments: usize,
    missing_vertices: usize,
    mixed_pairs: usize,
    same_depth_pairs: usize,
    max_coarse_triangles: usize,
    invalid_features: usize,
    packed_leaves: usize,
    /// Open-border points of one leaf strictly inside an open-border segment of another.
    overlaps: usize,
    missing_overlap_items: usize,
    /// Decoded open-border vertices of coarse tiles at no decoded vertex of their leaves.
    moved_border_vertices: usize,
    max_border_move_m: f64,
    /// Perpendicular displacement: (tile, interface point) pairs measured, where the point is
    /// shared with or lies on a leaf outside the tile.
    perpendicular_checked: usize,
    /// Pairs whose point lies farther from the tile's decoded edges than from its own inside
    /// leaf's (or beyond `PERPENDICULAR_RADIUS`).
    perpendicular_displaced: usize,
    /// Largest such excess, metres (`PERPENDICULAR_RADIUS` when nothing was within reach).
    max_perpendicular_excess_m: f64,
    /// Pairs of tiles on one root-to-leaf path with identical decoded content.
    duplicate_chain_tiles: usize,
    /// Coarse faces whose corners are exactly those of a descendant leaf face in reverse,
    /// with no descendant face of their own orientation (S5's source-orientation check).
    reversed_coarse_faces: usize,
}

/// Search radius of the perpendicular census, metres: a point farther than this from every
/// decoded edge of a tile counts as displaced by (at least) this much.
const PERPENDICULAR_RADIUS: f64 = 0.05;

/// Segments indexed for point queries within a radius, in bounded memory whatever their
/// length mix: each segment sits in the grid level whose power-of-two cell covers it and its
/// padding (at most two cells per axis, so at most eight entries), and a point meets every
/// segment within reach in its own cell of each level.
struct SegmentIndex {
    segments: Vec<([f64; 3], [f64; 3])>,
    levels: BTreeMap<i32, HashMap<[i64; 3], Vec<usize>>>,
}

impl SegmentIndex {
    /// `radius` is the query reach; every segment is also padded by a millionth of its
    /// extent, so points collinear within rounding are met.
    fn new(segments: Vec<([f64; 3], [f64; 3])>, radius: f64) -> Self {
        let mut levels: BTreeMap<i32, HashMap<[i64; 3], Vec<usize>>> = BTreeMap::new();
        for (k, (a, b)) in segments.iter().enumerate() {
            let span = (0..3).map(|i| (b[i] - a[i]).abs()).fold(0., f64::max);
            let pad = radius + 1e-6 * span;
            let extent = (span + 2. * pad).max(f64::MIN_POSITIVE);
            let level = extent.log2().ceil() as i32;
            let size = 2f64.powi(level);
            let lo: [i64; 3] =
                std::array::from_fn(|i| ((a[i].min(b[i]) - pad) / size).floor() as i64);
            let hi: [i64; 3] =
                std::array::from_fn(|i| ((a[i].max(b[i]) + pad) / size).floor() as i64);
            assert!(
                (0..3).all(|i| hi[i] - lo[i] <= 1),
                "segment index cell bound"
            );
            let grid = levels.entry(level).or_default();
            for x in lo[0]..=hi[0] {
                for y in lo[1]..=hi[1] {
                    for z in lo[2]..=hi[2] {
                        grid.entry([x, y, z]).or_default().push(k);
                    }
                }
            }
        }
        Self { segments, levels }
    }

    /// Every segment whose padded cell holds `p` (a superset of those within reach).
    fn near(&self, p: [f64; 3]) -> impl Iterator<Item = usize> + '_ {
        self.levels.iter().flat_map(move |(level, grid)| {
            let size = 2f64.powi(*level);
            let cell = p.map(|v| (v / size).floor() as i64);
            grid.get(&cell).into_iter().flatten().copied()
        })
    }

    /// Grid entries held: at most eight per segment.
    fn entries(&self) -> usize {
        self.levels
            .values()
            .flat_map(|g| g.values())
            .map(Vec::len)
            .sum()
    }
}

/// Decoded edges of one tile, for point-to-edge distance within a radius.
struct EdgeIndex {
    index: SegmentIndex,
    radius: f64,
}

impl EdgeIndex {
    fn new(faces: &[[Point; 3]], radius: f64) -> Self {
        let f = |p: Point| p.map(|b| f64::from(f32::from_bits(b)));
        let mut unique: Vec<(Point, Point)> = faces
            .iter()
            .filter(|t| !degenerate(t))
            .flat_map(|t| (0..3).map(move |k| seg(t[k], t[(k + 1) % 3])))
            .collect();
        unique.sort_unstable();
        unique.dedup();
        let segments = unique.iter().map(|(a, b)| (f(*a), f(*b))).collect();
        Self {
            index: SegmentIndex::new(segments, radius),
            radius,
        }
    }

    /// Distance from `p` to the nearest edge, if one is within the radius.
    fn distance(&self, p: [f64; 3]) -> Option<f64> {
        let best = self
            .index
            .near(p)
            .map(|k| {
                let (a, b) = self.index.segments[k];
                point_segment(p, a, b)
            })
            .fold(f64::INFINITY, f64::min);
        (best <= self.radius).then_some(best)
    }
}

fn point_segment(p: [f64; 3], a: [f64; 3], b: [f64; 3]) -> f64 {
    let d: [f64; 3] = std::array::from_fn(|i| b[i] - a[i]);
    let l2: f64 = d.iter().map(|v| v * v).sum();
    let t = if l2 > 0. {
        ((0..3).map(|i| (p[i] - a[i]) * d[i]).sum::<f64>() / l2).clamp(0., 1.)
    } else {
        0.
    };
    (0..3)
        .map(|i| (p[i] - a[i] - t * d[i]).powi(2))
        .sum::<f64>()
        .sqrt()
}

fn rows(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn load(dir: &Path) -> Vec<Tile> {
    let leaf_rows = rows(&dir.join("leaves.jsonl"));
    let firsts: Vec<(u64, u64)> = leaf_rows
        .iter()
        .map(|r| (r["first"].as_u64().unwrap(), r["end"].as_u64().unwrap()))
        .collect();
    let mut tiles = Vec::new();
    let mut add = |r: &Value, leaf: bool| {
        let (first, end) = (r["first"].as_u64().unwrap(), r["end"].as_u64().unwrap());
        let begin = firsts.iter().position(|f| f.0 == first).unwrap();
        let stop = firsts.iter().position(|f| f.1 == end).unwrap() + 1;
        let bytes = fs::read(dir.join(r["uri"].as_str().unwrap())).unwrap();
        let decoded = decode(&bytes);
        tiles.push((
            Tile {
                uri: r["uri"].as_str().unwrap().to_owned(),
                depth: r["depth"].as_u64().unwrap() as u32,
                begin,
                end: stop,
                faces: decoded.faces.iter().map(|f| f.map(bits)).collect(),
                leaf,
                folds: r["lastResortStage"].as_u64().unwrap_or(0) >= 2,
                declared: r["declaredFolds"] == true,
            },
            decoded,
        ));
    };
    for r in &leaf_rows {
        add(r, true);
    }
    for r in rows(&dir.join("proxies.jsonl")) {
        add(&r, false);
    }
    let staged: Vec<(usize, usize, u32)> = tiles
        .iter()
        .filter(|(t, _)| t.folds)
        .map(|(t, _)| (t.begin, t.end, t.depth))
        .collect();
    for (t, _) in &mut tiles {
        t.folds |= t.declared
            && staged
                .iter()
                .any(|&(b, e, d)| d > t.depth && t.begin <= b && e <= t.end);
    }
    tiles
        .into_iter()
        .map(|(mut t, d)| {
            if !t.leaf {
                // Coarse feature IDs: one per triangle, inside the table.
                let bad = d
                    .features
                    .iter()
                    .filter(|f| **f == u32::MAX || **f as usize >= d.table_rows)
                    .count();
                if bad > 0 {
                    t.uri = format!("{}#invalid-features={bad}", t.uri);
                }
            }
            t
        })
        .collect()
}

/// Interfaces come from the decoded leaves alone: decoded edges and points shared by
/// different leaves (nondegenerate faces). Every tile must hold, at identical decoded
/// coordinates, each shared segment/point one of its leaves shares with a leaf outside it.
/// Pairs are all disjoint (independently refinable) tile pairs over a shared interface.
fn census(dir: &Path) -> Census {
    let tiles = load(dir);
    // A2 declarations against an independent recount of the decoded faces.
    let (mut last_resort_tiles, mut fold_declaration_mismatches) = (0, 0);
    for r in rows(&dir.join("proxies.jsonl")) {
        if r["declaredFolds"] != true {
            continue;
        }
        let stage = r["lastResortStage"].as_u64().unwrap_or(0);
        last_resort_tiles += 1;
        let t = tiles
            .iter()
            .find(|t| t.uri == r["uri"].as_str().unwrap())
            .unwrap();
        let faces: Vec<[Point; 3]> = t.faces.iter().copied().filter(|f| !degenerate(f)).collect();
        let mut groups: HashMap<[Point; 3], usize> = HashMap::new();
        let mut directed: HashMap<(Point, Point), usize> = HashMap::new();
        for f in &faces {
            let mut k = *f;
            k.sort_unstable();
            *groups.entry(k).or_default() += 1;
            for j in 0..3 {
                *directed.entry((f[j], f[(j + 1) % 3])).or_default() += 1;
            }
        }
        let recount = faces
            .iter()
            .filter(|f| {
                let mut k = **f;
                k.sort_unstable();
                groups[&k] > 1 || (0..3).any(|j| directed[&(f[j], f[(j + 1) % 3])] > 1)
            })
            .count() as u64;
        assert!(stage <= 3);
        fold_declaration_mismatches += usize::from(r["foldFaces"].as_u64().unwrap_or(0) != recount);
    }
    let retried_tiles = last_resort_records(dir).len();
    let leaves: Vec<&Tile> = tiles.iter().filter(|t| t.leaf).collect();
    let mut c = Census {
        last_resort_tiles,
        fold_declaration_mismatches,
        retried_tiles,
        leaves: leaves.len(),
        coarse: tiles.len() - leaves.len(),
        packed_leaves: rows(&dir.join("leaves.jsonl"))
            .iter()
            .filter(|r| r["packed"] == true)
            .count(),
        ..Default::default()
    };
    let mut edge_leaves: HashMap<(Point, Point), BTreeSet<usize>> = HashMap::new();
    let mut edge_faces: HashMap<(Point, Point), usize> = HashMap::new();
    let mut point_leaves: HashMap<Point, BTreeSet<usize>> = HashMap::new();
    for (i, leaf) in leaves.iter().enumerate() {
        assert_eq!((leaf.begin, leaf.end), (i, i + 1));
        for f in leaf.faces.iter().filter(|f| !degenerate(f)) {
            for k in 0..3 {
                let e = seg(f[k], f[(k + 1) % 3]);
                edge_leaves.entry(e).or_default().insert(i);
                *edge_faces.entry(e).or_default() += 1;
                point_leaves.entry(f[k]).or_default().insert(i);
            }
        }
    }
    edge_leaves.retain(|_, l| l.len() > 1);
    point_leaves.retain(|_, l| l.len() > 1);
    c.shared_edges = edge_leaves.len();
    c.shared_vertices = point_leaves.len();
    c.nonmanifold_edges = edge_leaves.keys().filter(|e| edge_faces[*e] > 2).count();
    for t in &tiles {
        c.max_depth = c.max_depth.max(t.depth);
        if t.uri.contains("#invalid-features") {
            c.invalid_features += 1;
        }
        if !t.leaf {
            c.max_coarse_triangles = c.max_coarse_triangles.max(t.faces.len());
        }
        let mut edges = HashSet::new();
        let mut points = HashSet::new();
        for f in &t.faces {
            for k in 0..3 {
                edges.insert(seg(f[k], f[(k + 1) % 3]));
                points.insert(f[k]);
            }
        }
        let crosses = |l: &BTreeSet<usize>| {
            l.iter().any(|x| (t.begin..t.end).contains(x))
                && l.iter().any(|x| !(t.begin..t.end).contains(x))
        };
        for (e, l) in &edge_leaves {
            if crosses(l) {
                c.checked_segments += 1;
                if !edges.contains(e) {
                    c.missing_segments += 1;
                }
            }
        }
        for (p, l) in &point_leaves {
            if crosses(l) && !points.contains(p) {
                c.missing_vertices += 1;
            }
        }
    }
    // Overlaps (T-junctions, collinear partial overlaps): an open-border point of leaf Y
    // strictly inside an open-border segment of leaf X. A tile holding X but not Y keeps
    // the segment; one holding Y but not X keeps the point.
    let open = |faces: &[[Point; 3]]| -> Vec<(Point, Point)> {
        let mut count: HashMap<(Point, Point), usize> = HashMap::new();
        for f in faces.iter().filter(|f| !degenerate(f)) {
            for k in 0..3 {
                *count.entry(seg(f[k], f[(k + 1) % 3])).or_default() += 1;
            }
        }
        count
            .into_iter()
            .filter(|(_, n)| *n != 2)
            .map(|(e, _)| e)
            .collect()
    };
    let f = |p: Point| p.map(|b| f64::from(f32::from_bits(b)));
    let mut open_segments: Vec<(usize, Point, Point)> = Vec::new();
    let mut open_points: Vec<(usize, Point)> = Vec::new();
    for (i, leaf) in leaves.iter().enumerate() {
        let edges = open(&leaf.faces);
        let mut points: Vec<Point> = edges.iter().flat_map(|(a, b)| [*a, *b]).collect();
        points.sort_unstable();
        points.dedup();
        open_points.extend(points.into_iter().map(|p| (i, p)));
        open_segments.extend(edges.into_iter().map(|(a, b)| (i, a, b)));
    }
    let lengths: Vec<f64> = open_segments
        .iter()
        .map(|(_, a, b)| {
            let (a, b) = (f(*a), f(*b));
            (0..3).map(|i| (a[i] - b[i]).powi(2)).sum::<f64>().sqrt()
        })
        .collect();
    let grid = SegmentIndex::new(
        open_segments
            .iter()
            .map(|(_, a, b)| (f(*a), f(*b)))
            .collect(),
        0.,
    );
    let mut overlap_items: Vec<(usize, usize, Point, Point)> = Vec::new();
    // (host leaf, guest leaf, guest point, its perpendicular distance from the host segment)
    let mut overlap_points: Vec<(usize, usize, [f64; 3], f64)> = Vec::new();
    for (y, p) in &open_points {
        let q = f(*p);
        for k in grid.near(q) {
            let (x, a, b) = open_segments[k];
            if x == *y || *p == a || *p == b {
                continue;
            }
            let (pa, pb) = (f(a), f(b));
            let d: [f64; 3] = std::array::from_fn(|i| pb[i] - pa[i]);
            let l2: f64 = d.iter().map(|v| v * v).sum();
            let t = (0..3).map(|i| (q[i] - pa[i]) * d[i]).sum::<f64>() / l2;
            let perp2: f64 = (0..3).map(|i| (q[i] - pa[i] - t * d[i]).powi(2)).sum();
            if t > 0. && t < 1. && perp2 <= (1e-7 * lengths[k]).powi(2) {
                c.overlaps += 1;
                overlap_items.push((x, *y, a, b));
                overlap_items.push((*y, x, *p, *p));
                overlap_points.push((x, *y, q, perp2.sqrt()));
            }
        }
    }
    for t in tiles.iter() {
        let inside = |l: usize| (t.begin..t.end).contains(&l);
        let mut edges = HashSet::new();
        let mut points = HashSet::new();
        for face in &t.faces {
            for k in 0..3 {
                edges.insert(seg(face[k], face[(k + 1) % 3]));
                points.insert(face[k]);
            }
        }
        for (own, other, a, b) in &overlap_items {
            if inside(*own) && !inside(*other) {
                let kept = if a == b {
                    points.contains(a)
                } else {
                    edges.contains(&(*a, *b))
                };
                c.missing_overlap_items += usize::from(!kept);
            }
        }
        if !t.leaf {
            // No decoded open-border vertex of a coarse tile may leave the decoded vertices
            // of its own leaves: that is a perpendicular (or any) border displacement.
            let leaf_points: HashSet<Point> = leaves[t.begin..t.end]
                .iter()
                .flat_map(|l| l.faces.iter().flatten().copied())
                .collect();
            let mut moved: Vec<Point> = open(&t.faces)
                .into_iter()
                .flat_map(|(a, b)| [a, b])
                .filter(|p| !leaf_points.contains(p))
                .collect();
            moved.sort_unstable();
            moved.dedup();
            for p in &moved {
                let q = f(*p);
                let nearest = leaf_points
                    .iter()
                    .map(|l| {
                        let l = f(*l);
                        (0..3).map(|i| (l[i] - q[i]).powi(2)).sum::<f64>().sqrt()
                    })
                    .fold(f64::INFINITY, f64::min);
                c.max_border_move_m = c.max_border_move_m.max(nearest);
            }
            c.moved_border_vertices += moved.len();
        }
    }
    // Perpendicular displacement, the crack itself: every interface point between a tile's
    // leaves and the rest (a decoded point shared across the interval, or a T-junction point
    // on either side) must lie on the tile's decoded edges no farther than it lies from its
    // own inside leaf's, at leaf resolution (zero for shared and own points; the leaves'
    // own T-junction offset for a neighbour's point on a host segment). So any two disjoint
    // tiles meet wherever their leaves do, measured across the border, not along it.
    for t in tiles.iter() {
        let inside = |l: usize| (t.begin..t.end).contains(&l);
        let mut queries: Vec<([f64; 3], f64)> = point_leaves
            .iter()
            .filter(|(_, l)| l.iter().any(|x| inside(*x)) && l.iter().any(|x| !inside(*x)))
            .map(|(p, _)| (f(*p), 0.))
            .collect();
        for (host, guest, q, perp) in &overlap_points {
            match (inside(*host), inside(*guest)) {
                (true, false) => queries.push((*q, *perp)),
                (false, true) => queries.push((*q, 0.)),
                _ => {}
            }
        }
        if queries.is_empty() {
            continue;
        }
        let index = EdgeIndex::new(&t.faces, PERPENDICULAR_RADIUS);
        for (q, baseline) in queries {
            c.perpendicular_checked += 1;
            let excess = index
                .distance(q)
                .map_or(PERPENDICULAR_RADIUS, |d| (d - baseline).max(0.));
            if excess > 1e-9 {
                c.perpendicular_displaced += 1;
                c.max_perpendicular_excess_m = c.max_perpendicular_excess_m.max(excess);
            }
        }
    }
    // Every tile containing each leaf (its ancestors and itself).
    let mut chains: Vec<Vec<usize>> = vec![Vec::new(); leaves.len()];
    for (i, t) in tiles.iter().enumerate() {
        for chain in &mut chains[t.begin..t.end] {
            chain.push(i);
        }
    }
    // No two tiles on one root-to-leaf path carry the same content (a pass-through chain
    // publishes its single child once): compared as decoded triangle sets.
    let contents: Vec<Vec<[Point; 3]>> = tiles
        .iter()
        .map(|t| {
            let mut faces = t.faces.clone();
            faces.sort_unstable();
            faces
        })
        .collect();
    let mut duplicates = BTreeSet::new();
    for chain in &chains {
        for (i, &x) in chain.iter().enumerate() {
            for &y in &chain[i + 1..] {
                if contents[x] == contents[y] {
                    duplicates.insert((x.min(y), x.max(y)));
                }
            }
        }
    }
    c.duplicate_chain_tiles = duplicates.len();
    // Source orientation: each oriented leaf face (rotated to its least corner) by leaf.
    let rotate = |f: [Point; 3]| {
        let k = (0..3).min_by_key(|&k| f[k]).unwrap();
        [f[k], f[(k + 1) % 3], f[(k + 2) % 3]]
    };
    let mut oriented: HashMap<[Point; 3], Vec<usize>> = HashMap::new();
    for (i, leaf) in leaves.iter().enumerate() {
        for f in leaf.faces.iter().filter(|f| !degenerate(f)) {
            oriented.entry(rotate(*f)).or_default().push(i);
        }
    }
    for t in tiles.iter().filter(|t| !t.leaf) {
        let within = |key: &[Point; 3]| {
            oriented
                .get(key)
                .is_some_and(|l| l.iter().any(|&i| (t.begin..t.end).contains(&i)))
        };
        for f in t.faces.iter().filter(|f| !degenerate(f)) {
            if !t.folds && !within(&rotate(*f)) && within(&rotate([f[0], f[2], f[1]])) {
                c.reversed_coarse_faces += 1;
            }
        }
    }
    let mut adjacent: BTreeSet<(usize, usize)> = BTreeSet::new();
    for l in edge_leaves.values().chain(point_leaves.values()) {
        let l: Vec<usize> = l.iter().copied().collect();
        for a in 0..l.len() {
            for b in a + 1..l.len() {
                adjacent.insert((l[a], l[b]));
            }
        }
    }
    let mut pairs = BTreeSet::new();
    for (a, b) in adjacent {
        for &x in &chains[a] {
            for &y in &chains[b] {
                let (tx, ty) = (&tiles[x], &tiles[y]);
                if tx.end <= ty.begin || ty.end <= tx.begin {
                    pairs.insert((x.min(y), x.max(y)));
                }
            }
        }
    }
    for (x, y) in pairs {
        if tiles[x].depth == tiles[y].depth {
            c.same_depth_pairs += 1;
        } else {
            c.mixed_pairs += 1;
        }
    }
    border_census::check(
        dir,
        &tiles,
        &edge_leaves,
        &point_leaves,
        &edge_faces,
        &mut c,
    );
    c
}

// ---------------------------------------------------------------------------------------
// Runs.

struct Run {
    leaf_triangles: u64,
    cap: usize,
    jobs: usize,
    mutation: Mutation,
    budget: Option<u64>,
    profile: LeafProfile,
    /// S2's schedule: reduced unless a test exercises S2's measurement itself.
    sampling: Schedule,
    nearest_steps: u64,
    coarse: CoarseMode,
}

/// S2's reduced sampling for tests that do not exercise its measurement. Production (and
/// every delivery outside library tests) uses `Schedule::PRODUCTION`: 200,000 per depth,
/// 2,048 per tile.
const TEST_SAMPLING: Schedule = Schedule {
    per_depth: 4096,
    per_tile: 64,
};
/// S2's nearest-search budget for those tests (production: `error::NEAREST_STEPS`). Its
/// controls (every source sliver vertex, every proxy vertex and edge) do not scale with the
/// schedule; a small budget keeps adversarial geometry cheap and only raises G.
const TEST_NEAREST_STEPS: u64 = 64;

/// Stage settings of the public-pipeline tests (reduced S2 work, see `TEST_SAMPLING`).
pub(crate) fn test_settings(cap: usize) -> Settings {
    Settings {
        cap,
        sampling: TEST_SAMPLING,
        nearest_steps: TEST_NEAREST_STEPS,
        ..Settings::default()
    }
}

/// A run with S2's production schedule and budget, for tests of its measurement.
fn s2_run() -> Run {
    Run {
        sampling: Schedule::PRODUCTION,
        nearest_steps: super::error::NEAREST_STEPS,
        ..Run::default()
    }
}

/// Omission controls need the production search budget: the cheap test search can
/// itself stall the collinear root. Area sampling remains cheap unless explicitly set.
fn production_nearest_run() -> Run {
    Run {
        nearest_steps: super::error::NEAREST_STEPS,
        ..Run::default()
    }
}

impl Default for Run {
    fn default() -> Self {
        Self {
            leaf_triangles: 256,
            cap: 300,
            jobs: 2,
            mutation: Mutation::None,
            budget: None,
            profile: LeafProfile::Balanced,
            sampling: TEST_SAMPLING,
            nearest_steps: TEST_NEAREST_STEPS,
            coarse: CoarseMode::Ideal,
        }
    }
}

fn stage(input: &Path, out: &Path, run: &Run) -> Result<PathBuf, crate::JobFailure> {
    let scratch = out.with_extension("scratch");
    fs::create_dir_all(&scratch).unwrap();
    let mut request = LeafOutputRequest::new(input, out, run.profile)
        .with_jobs(NonZeroUsize::new(run.jobs).unwrap())
        .with_scratch_dir(&scratch)
        .with_leaf_triangles(run.leaf_triangles)
        .with_hlod_settings(Settings {
            audit_dir: Some(std::sync::Arc::new(out.with_extension("hlod-audit"))),
            cap: run.cap,
            coarse: run.coarse,
            mutation: run.mutation,
            nearest_steps: run.nearest_steps,
            sampling: run.sampling,
        });
    if let Some(budget) = run.budget {
        request = request.with_memory_budget(budget);
    }
    let result = mesh_to_leaf_payloads(request, &RunControl::default()).map(|r| r.output);
    assert_eq!(
        fs::read_dir(&scratch).unwrap().count(),
        0,
        "scratch is cleaned up"
    );
    result
}

/// Return coverage truth separately from the legacy archive validator. Breadth probes
/// collect every failing case before asserting, so their log contains all 28 receipts.
fn omission_receipt(name: &str, dir: &Path) -> bool {
    let manifest: Value =
        serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    let h = &manifest["hlod"];
    eprintln!(
        "OMISSION {name}: tiles={} omitted={} sources={} by_depth={}",
        h["tiles"], h["omittedProxies"], h["omissionSources"], h["omittedByDepth"]
    );
    assert!(h["tiles"].as_u64().unwrap() > 0, "{name}: {h}");
    let omitted = h["omittedProxies"].as_u64().unwrap();
    let sources = h["omissionSources"].as_u64().unwrap();
    let depths: Vec<u64> = serde_json::from_value(h["omittedByDepth"].clone()).unwrap();
    assert!(!depths.is_empty(), "{name}: {h}");
    assert_eq!(depths.iter().sum::<u64>(), omitted, "{name}: {h}");
    omitted == 0 && sources == 0 && depths.iter().all(|&n| n == 0)
}

fn assert_directed_census(name: &str, c: &Census, cap: usize) {
    eprintln!("D11 {name}: {c:?}");
    assert!(c.coarse >= 3, "{name}: {c:?}");
    assert_eq!(c.unsupported_same_direction_edges, 0, "{name}: {c:?}");
    assert_eq!(c.unsupported_coincident_face_groups, 0, "{name}: {c:?}");
    assert_eq!(c.reversed_coarse_faces, 0, "{name}: {c:?}");
    assert_eq!(c.duplicate_chain_tiles, 0, "{name}: {c:?}");
    assert_eq!(c.certificate_winding_failures, 0, "{name}: {c:?}");
    assert_eq!(c.certificate_failures, 0, "{name}: {c:?}");
    assert_eq!(c.missing_segments + c.missing_vertices, 0, "{name}: {c:?}");
    assert_eq!(c.max_same_depth_gap_m, 0., "{name}: {c:?}");
    assert!(c.max_coarse_triangles <= cap, "{name}: {c:?}");
    assert_eq!(c.fold_declaration_mismatches, 0, "{name}: {c:?}");
}

fn files(dir: &Path, sub: &str) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let path = dir.join(sub);
    if path.is_file() {
        out.insert(sub.to_owned(), fs::read(&path).unwrap());
        return out;
    }
    for entry in fs::read_dir(&path).unwrap() {
        let entry = entry.unwrap();
        out.insert(
            format!("{sub}/{}", entry.file_name().to_string_lossy()),
            fs::read(entry.path()).unwrap(),
        );
    }
    out
}

/// Publication semantics are deterministic; streaming audit byte addresses and hashes
/// reflect worker completion order. Only those external-evidence handles are normalized.
fn published(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = files(dir, "leaves");
    for sub in ["proxies", "leaves.jsonl", "proxies.jsonl", "manifest.json"] {
        out.extend(files(dir, sub));
    }
    for (name, bytes) in &mut out {
        if name == "proxies.jsonl" {
            let normalized: Vec<u8> = rows(&dir.join(name))
                .into_iter()
                .flat_map(|mut r| {
                    r.as_object_mut().unwrap().remove("auditRecord");
                    let mut line = serde_json::to_vec(&r).unwrap();
                    line.push(b'\n');
                    line
                })
                .collect();
            *bytes = normalized;
        } else if name == "manifest.json" {
            let mut manifest: Value = serde_json::from_slice(bytes).unwrap();
            manifest["hlod"].as_object_mut().unwrap().remove("audit");
            *bytes = serde_json::to_vec(&manifest).unwrap();
        }
    }
    out
}

/// Compare every audit fact, including per-operation locations and attempt multiplicity,
/// independent of physical line order and byte-address links. Dedicated receipt tests
/// verify those links against each run's own file.
fn audit_semantics(dir: &Path) -> Vec<Vec<u8>> {
    let resources: Value =
        serde_json::from_slice(&fs::read(dir.join("resources.json")).unwrap()).unwrap();
    let path = resources["hlod"]["diagnostics"]["audit"]["path"]
        .as_str()
        .unwrap();
    let mut records: Vec<_> = rows(Path::new(path))
        .into_iter()
        .map(|mut row| {
            let object = row.as_object_mut().unwrap();
            object.remove("publishedTopologyAttempt");
            object.remove("constructionTopology");
            if let Some(tile) = object.get_mut("tile") {
                tile.as_object_mut().unwrap().remove("auditRecord");
            }
            serde_json::to_vec(&row).unwrap()
        })
        .collect();
    records.sort_unstable();
    records
}

fn archive(dir: &Path, output: &Path) {
    mesh_leaves_to_3tz(MeshTilesetRequest::new(dir, output), &RunControl::default()).unwrap();
    let checked = inspect(ValidationRequest::new(output)).unwrap();
    assert!(
        checked
            .checks
            .iter()
            .any(|c| c == "decodedContentContainment"),
        "{:?}",
        checked.not_inspected
    );
    check_errors(&expand_archive(output).0);
}

/// The full acceptance on one fixture: zero missing decoded segments/points at every
/// tile, the cap, valid representatives, and a
/// validated archive.
fn accept(name: &str, source: &[Mesh], run: Run) -> Census {
    accept_with(name, source, run, false).0
}

/// `accept` for a fixture with or without source T-junctions or unwelded seams. Exact seams
/// lock only shared points and segments, so where the source has such defects the census
/// may find gaps along them: they are reported (the census's overlap and perpendicular
/// counts beside the manifest's source-defect counts), not asserted away. Returns the census
/// and the manifest's incidence report.
fn accept_with(name: &str, source: &[Mesh], run: Run, defects: bool) -> (Census, Value) {
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), source);
    let dir = stage(&input, &work.path().join("hlod"), &run).unwrap();
    let census = census(&dir);
    eprintln!("{name}: {census:?}");
    assert!(
        census.coarse >= 3,
        "{name}: fixture must build coarse levels"
    );
    assert_eq!(census.missing_segments, 0, "{name}: {census:?}");
    assert_eq!(census.missing_vertices, 0, "{name}: {census:?}");
    assert_eq!(census.certificate_failures, 0, "{name}: {census:?}");
    assert_eq!(census.certificate_winding_failures, 0, "{name}: {census:?}");
    assert_eq!(census.max_same_depth_gap_m, 0., "{name}: {census:?}");
    assert_eq!(census.invalid_features, 0, "{name}: {census:?}");
    assert_eq!(census.moved_border_vertices, 0, "{name}: {census:?}");
    assert!(census.perpendicular_checked > 0, "{name}: {census:?}");
    if !defects {
        assert_eq!(census.missing_overlap_items, 0, "{name}: {census:?}");
        assert_eq!(census.certificate_failures, 0, "{name}: {census:?}");
        assert_eq!(census.certificate_winding_failures, 0, "{name}: {census:?}");
        assert_eq!(census.max_same_depth_gap_m, 0., "{name}: {census:?}");
    }
    assert_eq!(census.duplicate_chain_tiles, 0, "{name}: {census:?}");
    assert_eq!(census.reversed_coarse_faces, 0, "{name}: {census:?}");
    assert_eq!(
        census.unsupported_same_direction_edges, 0,
        "{name}: {census:?}"
    );
    assert_eq!(
        census.unsupported_coincident_face_groups, 0,
        "{name}: {census:?}"
    );
    assert!(census.max_coarse_triangles <= run.cap, "{name}: {census:?}");
    assert!(
        census.mixed_pairs > 0 && census.same_depth_pairs > 0,
        "{name}: {census:?}"
    );
    // Every row's monotone error, cap and reduction record.
    let leaf_error: f64 = rows(&dir.join("leaves.jsonl"))
        .iter()
        .map(|r| r["geometryError"].as_f64().unwrap())
        .fold(0., f64::max);
    for row in rows(&dir.join("proxies.jsonl")) {
        let g = row["geometricError"].as_f64().unwrap();
        assert!(g.is_finite() && g >= 0.);
        assert!(row["triangles"].as_u64().unwrap() as usize <= run.cap);
        assert!(row["childrenError"].as_f64().unwrap() <= g);
        if row["depth"].as_u64().unwrap() == 0 {
            assert!(g >= leaf_error);
        }
    }
    archive(&dir, &work.path().join("out.3tz"));
    let manifest: Value =
        serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    (census, manifest["hlod"]["incidence"].clone())
}

/// A fixture's source defects: reported by the producer (combinatorially) and the census
/// (geometrically), with the largest gap the census measured.
fn reported(name: &str, census: &Census, incidence: &Value) {
    eprintln!(
        "{name}: source open edges {} (with shared endpoints {}); census overlaps {}, \
         unkept overlap items {}, perpendicular displaced {} (max {} m)",
        incidence["sourceOpenEdges"],
        incidence["sourceOpenEdgesWithSharedEndpoints"],
        census.overlaps,
        census.missing_overlap_items,
        census.perpendicular_displaced,
        census.max_perpendicular_excess_m
    );
    assert!(census.overlaps > 0, "{name}: {census:?}");
    assert!(
        incidence["sourceOpenEdgesWithSharedEndpoints"]
            .as_u64()
            .unwrap()
            > 0,
        "{name}: {incidence}"
    );
}

// ---------------------------------------------------------------------------------------
// Tests.

#[test]
fn canonical_decode_is_every_leaf_decode_and_survives_coarse_encoding() {
    let bounds = Bounds {
        min: [-1000.; 3],
        max: [1000.; 3],
    };
    let extents: Vec<f64> = (0..12).map(|d| 2000. / f64::from(1u32 << d)).collect();
    for profile in [Profile::Balanced, Profile::Fast, Profile::Lossless] {
        let lattice = LatticePlan::new(profile, bounds, &extents).unwrap();
        // Within a few metres, so even depth-9 leaves (3.9 m extent) hold them.
        let points: Vec<[f32; 3]> = (0..300)
            .map(|i| {
                let t = i as f32;
                [
                    123.4567 + (t * 0.0123457).fract(),
                    -5.678 + (t * 0.731).fract() * 0.9,
                    -78.9012 + (t * 0.0198765).fract(),
                ]
            })
            .collect();
        for ell in [2u8, 5, 9] {
            let ells = vec![ell; points.len()];
            let canonical: Vec<[f32; 3]> = points
                .iter()
                .map(|p| lattice.canonical(*p, ell).unwrap())
                .collect();
            // Every leaf depth at or below the vertex's minimum leaf depth decodes it so.
            for depth in u32::from(ell)..10 {
                let leaf = lattice.encode(&points, &ells, depth).unwrap();
                assert_eq!(
                    leaf.decoded.iter().map(|p| bits(*p)).collect::<Vec<_>>(),
                    canonical.iter().map(|p| bits(*p)).collect::<Vec<_>>(),
                    "{profile:?} ell {ell} leaf depth {depth}"
                );
            }
            // Locked coarse vertices decode exactly there at every coarse depth.
            let locked: Vec<bool> = (0..points.len()).map(|i| i % 3 == 0).collect();
            for depth in 0..=u32::from(ell) {
                let coarse = lattice
                    .encode_coarse(&canonical, &ells, &locked, depth)
                    .unwrap();
                for (i, p) in coarse.decoded.iter().enumerate() {
                    if locked[i] {
                        assert_eq!(bits(*p), bits(canonical[i]));
                    }
                }
            }
        }
    }
}

#[test]
fn sheet_is_crack_free_at_every_depth_mix_with_exact_leaves() {
    let census = accept("sheet", &sheet(), Run::default());
    assert!(census.shared_edges > 100, "{census:?}");
}

/// Leaves are H8's, byte for byte, whatever the coarse stage does: a different triangle cap
/// (so different coarse tiles) leaves every leaf member and manifest row unchanged.
#[test]
fn leaves_do_not_depend_on_the_coarse_stage() {
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &sheet());
    let a = stage(&input, &work.path().join("a"), &Run::default()).unwrap();
    let b = stage(
        &input,
        &work.path().join("b"),
        &Run {
            cap: 2000,
            ..Run::default()
        },
    )
    .unwrap();
    assert!(files(&a, "proxies") != files(&b, "proxies"));
    let mut leaves_a = files(&a, "leaves");
    leaves_a.extend(files(&a, "leaves.jsonl"));
    let mut leaves_b = files(&b, "leaves");
    leaves_b.extend(files(&b, "leaves.jsonl"));
    assert!(leaves_a == leaves_b, "leaves differ between coarse caps");
}

/// The client-order decoder HLOD checks its own bytes with (`decode`) reads every leaf's
/// meshopt streams and its 64-bit provenance columns exactly: the decoded `source_triangle`
/// rows name every source triangle exactly once.
#[test]
fn decoder_reads_leaf_provenance_columns_exactly() {
    let work = tempfile::tempdir().unwrap();
    let source = sheet();
    let input = write_gltf(&work.path().join("src"), &source);
    let dir = stage(&input, &work.path().join("hlod"), &Run::default()).unwrap();
    let mut seen = BTreeMap::<(u64, u64, u64), BTreeSet<u64>>::new();
    let mut faces = 0usize;
    for (uri, bytes) in files(&dir, "leaves") {
        let decoded = super::decode::decode(&bytes).unwrap();
        for face in &decoded.faces {
            let (id, table) = face.feature(&decoded.tables, "source_triangle").unwrap();
            let t = &decoded.tables[table];
            assert_eq!(t.components["triangle_index"], "UINT64", "{uri}");
            let column = |name: &str| t.columns[name][id as usize];
            let primitive = (
                column("node_index"),
                column("mesh_index"),
                column("primitive_index"),
            );
            assert!(seen
                .entry(primitive)
                .or_default()
                .insert(column("triangle_index")));
            faces += 1;
        }
    }
    let expected: Vec<usize> = source.iter().map(|m| m.indices.len() / 3).collect();
    assert_eq!(faces, expected.iter().sum::<usize>());
    assert_eq!(seen.len(), expected.len());
    for (triangles, count) in seen.values().zip(&expected) {
        assert!(triangles.iter().copied().eq(0..*count as u64));
    }
}

/// Owner decision (exact seams): a source T-junction is not a shared edge. Along the line the
/// right side has extra vertices on the left side's edges; only the coinciding vertices are
/// locked. The defect is reported by the producer (open source edges whose endpoints meet
/// other geometry) and its gap measured by the census, not hidden.
#[test]
fn t_junction_cracks_are_reported_not_hidden() {
    let (census, incidence) = accept_with("t-junction", &t_junction(), Run::default(), true);
    reported("t-junction", &census, &incidence);
}

/// Three- and four-cell corners: sheets of different, non-nested resolutions meet along two
/// border lines (both off every coarse lattice) and at their common corner, so T-junction
/// runs end at a point shared by three or four meshes. Flat along both borders (exactly
/// collinear once decoded), curved inside.
fn corners(four: bool) -> Vec<Mesh> {
    let c = T_LINE;
    let height = move |x: f32, z: f32| {
        let w = |v: f32| (std::f32::consts::PI * (v - c) / 50.).sin().powi(2);
        2. + 3. * w(x) * w(z)
    };
    let colour = [0.5, 0.5, 0.5, 1.];
    if four {
        vec![
            grid((10, 10), (0., c), (0., c), &height, colour),
            grid((20, 20), (c, 100.), (0., c), &height, colour),
            grid((15, 15), (0., c), (c, 100.), &height, colour),
            grid((40, 40), (c, 100.), (c, 100.), &height, colour),
        ]
    } else {
        vec![
            grid((10, 20), (0., c), (0., 100.), &height, colour),
            grid((25, 12), (c, 100.), (0., c), &height, colour),
            grid((16, 30), (c, 100.), (c, 100.), &height, colour),
        ]
    }
}

#[test]
fn three_and_four_cell_corners_report_their_t_junctions() {
    for (name, four) in [("three-cell corner", false), ("four-cell corner", true)] {
        let (census, incidence) = accept_with(name, &corners(four), Run::default(), true);
        reported(name, &census, &incidence);
    }
}

/// A long collinear run: many short slivers laid end to end along one line in one leaf,
/// one long border segment of a neighbouring sheet along the same line, and the run's
/// joints all T-junctions on it.
#[test]
fn long_collinear_runs_report_their_t_junctions() {
    let c = T_LINE;
    let flat = |_: f32, _: f32| 2.;
    let source = vec![
        grid((1, 40), (0., c), (0., 100.), &flat, [0.6, 0.5, 0.4, 1.]),
        grid((30, 400), (c, 100.), (0., 100.), &flat, [0.3, 0.6, 0.3, 1.]),
    ];
    let (census, incidence) = accept_with("collinear run", &source, Run::default(), true);
    reported("collinear run", &census, &incidence);
}

/// Round 4: 64 separate ribbons (16,384 triangles) and 65 long diagonal slivers that never
/// come near them. The slivers are long against every region they cross; testing them
/// against every ribbon point (as an aggregate once did) locked all 16,512 ribbon vertices
/// and refused the parent at the cap. The exact join locks nothing here.
fn ribbons(n: usize) -> Mesh {
    let mut ribbons = Mesh {
        positions: vec![],
        indices: vec![],
        color: [0.6, 0.6, 0.6, 1.],
    };
    for i in 0..=n {
        for j in 0..=n {
            ribbons.positions.push([
                -90. + 80. * i as f32 / n as f32,
                0.,
                10. + 80. * j as f32 / n as f32,
            ]);
        }
    }
    for i in 0..n {
        for j in (0..n).step_by(2) {
            let a = (i * (n + 1) + j) as u32;
            let b = a + n as u32 + 1;
            ribbons.indices.extend([a, a + 1, b, b, a + 1, b + 1]);
        }
    }
    ribbons
}

#[test]
fn distant_long_slivers_lock_nothing_and_never_refuse() {
    let ribbons = ribbons(128);
    let mut slivers = Mesh {
        positions: vec![],
        indices: vec![],
        color: [0.8, 0.3, 0.3, 1.],
    };
    for k in 0..65i32 {
        let off = (k - 32) as f32 * 0.02;
        let base = slivers.positions.len() as u32;
        slivers.positions.extend([
            [-100., 0., -100. + off],
            [100., 0., 100. + off],
            [100., 0., 100. + off + 0.005],
        ]);
        slivers.indices.extend([base, base + 1, base + 2]);
    }
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &[ribbons, slivers]);
    let run = Run {
        leaf_triangles: crate::mesh_large::config::CONSUMER_TABLE_ROWS,
        cap: super::TRIANGLE_CAP,
        jobs: 4,
        ..Run::default()
    };
    let dir =
        stage(&input, &work.path().join("hlod"), &run).unwrap_or_else(|f| panic!("{}", f.error));
    let manifest: Value =
        serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    let incidence = &manifest["hlod"]["incidence"];
    // Exact seams: rows only for coincident items, at most one per item.
    assert!(
        incidence["rows"].as_u64().unwrap() <= incidence["items"].as_u64().unwrap(),
        "{incidence}"
    );
    let census = census(&dir);
    assert_eq!(
        census.missing_segments + census.missing_vertices + census.certificate_failures,
        0,
        "{census:?}"
    );
}

/// The owner's former fallback case: 2,048 random chord slivers spanning two ribbon blocks.
/// Exact seams do no geometric matching, so the chords cost the pass only their items (at
/// most six per triangle) and lock nothing they do not share. Never refused, crack-free, and
/// identical (counters included) at one and four jobs.
/// 2,048 random chord slivers spanning two ribbon blocks, written under `dir`.
fn chords_input(dir: &Path) -> PathBuf {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 11) as f32 / (1u64 << 53) as f32
    };
    let mut chords = Mesh {
        positions: vec![],
        indices: vec![],
        color: [0.8, 0.3, 0.3, 1.],
    };
    for _ in 0..2048 {
        let mut p = || [-90. + 180. * next(), -2. + 4. * next(), 10. + 80. * next()];
        let (a, b) = (p(), p());
        let base = chords.positions.len() as u32;
        chords.positions.extend([a, b, [b[0], b[1], b[2] + 0.005]]);
        chords.indices.extend([base, base + 1, base + 2]);
    }
    let left = ribbons(128);
    let mut right = left.clone();
    for p in &mut right.positions {
        p[0] += 100.;
    }
    write_gltf(dir, &[left, right, chords])
}

#[test]
fn random_chords_cost_linear_work_and_never_refuse() {
    let work = tempfile::tempdir().unwrap();
    let input = chords_input(&work.path().join("src"));
    let run = |jobs: usize, name: &str| {
        let run = Run {
            leaf_triangles: crate::mesh_large::config::CONSUMER_TABLE_ROWS,
            cap: super::TRIANGLE_CAP,
            jobs,
            ..Run::default()
        };
        stage(&input, &work.path().join(name), &run).unwrap_or_else(|f| panic!("{}", f.error))
    };
    let one = run(1, "one");
    let four = run(4, "four");
    let manifest = |dir: &Path| -> Value {
        serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap()
    };
    let m1 = manifest(&one);
    let incidence = &m1["hlod"]["incidence"];
    eprintln!("CHORDS {incidence}");
    let triangles = 2 * 128 * 64 * 2 + 2048;
    assert!(
        incidence["items"].as_u64().unwrap() <= 6 * triangles,
        "{incidence}"
    );
    assert!(
        incidence["rows"].as_u64().unwrap() <= incidence["items"].as_u64().unwrap(),
        "{incidence}"
    );
    assert_eq!(audit_semantics(&one), audit_semantics(&four));
    assert_eq!(published(&one), published(&four));
    let census = census(&one);
    assert_eq!(
        census.missing_segments + census.missing_vertices + census.certificate_failures,
        0,
        "{census:?}"
    );
}

/// Round 4: what one parent job allocates (meshopt's temporary arrays included, routed
/// through the counting allocator) stays within the job's charge, on adversarial children:
/// a fully locked disconnected soup (every vertex distinct, refused at the cap), grids whose
/// required border segments are not point-locked (protected retries), and grids with no
/// interface (free simplification); and the encode and decode check of a cap-sized tile
/// within the job's encode allowance.
#[test]
fn parent_jobs_allocate_within_their_charge() {
    use super::{encode, geometry, interfaces::key, interfaces::InterfaceRow, store::*};
    let bounds = Bounds {
        min: [-100.; 3],
        max: [100.; 3],
    };
    let lattice = LatticePlan::new(Profile::Balanced, bounds, &[255., 127., 63.]).unwrap();
    let cap = super::TRIANGLE_CAP;
    let n = 8192usize;
    let parent = TileKey {
        first: 0,
        end: 8 * n as u64,
        depth: 1,
        leaf_begin: 1,
        leaf_end: 9,
    };
    let outer = |slot: usize, a: [f32; 3], b: [f32; 3]| {
        InterfaceRow::new(
            slot as u32 + 1,
            key(a).min(key(b)),
            key(a).max(key(b)),
            0,
            slot as u32 + 1,
        )
    };
    let primitive = |t: usize| SourcePrimitive {
        node: 0,
        mesh: 0,
        primitive: t as u32,
        expanded_ordinal: t as u64,
        material: u32::MAX,
    };
    let child = |slot: usize, kind: u8| -> TileGeometry {
        let origin = [
            -90. + 90. * (slot & 1) as f32,
            -90. + 90. * ((slot >> 1) & 1) as f32,
            -90. + 90. * ((slot >> 2) & 1) as f32,
        ];
        let mut tile = TileGeometry {
            key: TileKey {
                first: (slot * n) as u64,
                end: ((slot + 1) * n) as u64,
                depth: 2,
                leaf_begin: slot as u32 + 1,
                leaf_end: slot as u32 + 2,
            },
            ells: Vec::new(),
            positions: Vec::new(),
            triangles: Vec::new(),
            representative: Vec::new(),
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
        let at = |x: f32, z: f32, y: f32| {
            lattice
                .canonical([origin[0] + x, origin[1] + y, origin[2] + z], 2)
                .unwrap()
        };
        if kind == 0 || kind == 3 {
            // Disconnected soup, every segment required; point-locked too (kind 0, refused
            // at the cap), or not (kind 3: simplification deletes segments and retries).
            for t in 0..n {
                let (x, z) = ((t % 64) as f32 * 1.25, (t / 64) as f32 * 0.6);
                let c = [at(x, z, 0.), at(x + 1., z, 0.1), at(x, z + 0.5, 0.2)];
                let base = tile.positions.len() as u32;
                tile.positions.extend(c);
                tile.ells.extend([2; 3]);
                tile.triangles.push([base, base + 1, base + 2]);
                for k in 0..3 {
                    if kind == 0 {
                        tile.interface.push(outer(slot, c[k], c[k]));
                    }
                    tile.interface.push(outer(slot, c[k], c[(k + 1) % 3]));
                }
            }
        } else {
            // A 64 x 64 grid of quads (8,192 triangles), gently curved.
            let w = 65;
            for i in 0..w {
                for j in 0..w {
                    let (x, z) = (i as f32 * 1.25, j as f32 * 1.25);
                    tile.positions
                        .push(at(x, z, 0.02 * ((x * 0.3).sin() + (z * 0.2).cos())));
                    tile.ells.push(2);
                }
            }
            for i in 0..w - 1 {
                for j in 0..w - 1 {
                    let v = |a: usize, b: usize| (a * w + b) as u32;
                    tile.triangles.push([v(i, j), v(i, j + 1), v(i + 1, j)]);
                    tile.triangles
                        .push([v(i + 1, j), v(i, j + 1), v(i + 1, j + 1)]);
                }
            }
            if kind == 1 {
                // Required border segments without point locks: simplification deletes some
                // and the job protects and retries.
                for i in 0..w - 1 {
                    for (a, b) in [
                        ((i, 0), (i + 1, 0)),
                        ((i, w - 1), (i + 1, w - 1)),
                        ((0, i), (0, i + 1)),
                        ((w - 1, i), (w - 1, i + 1)),
                    ] {
                        let p = |(x, z): (usize, usize)| tile.positions[x * w + z];
                        tile.interface.push(outer(slot, p(a), p(b)));
                    }
                }
            }
        }
        tile.primitives = (0..tile.triangles.len()).map(primitive).collect();
        tile.representative = (0..tile.triangles.len() as u32).collect();
        tile.interface.sort_unstable_by_key(|r| (r.a, r.b));
        tile.interface.dedup_by_key(|r| (r.a, r.b));
        tile
    };
    let merged = (8 * n) as u64;
    let charge = merged * super::JOB_BYTES_PER_TRIANGLE;
    let mut grid = None;
    for kind in [0u8, 1, 3, 2] {
        let children: Vec<TileGeometry> = (0..8).map(|slot| child(slot, kind)).collect();
        let outer = || {
            let mut interface = children
                .iter()
                .flat_map(|c| c.interface.iter())
                .filter(|r| r.outer(parent.leaf_begin, parent.leaf_end))
                .copied()
                .collect();
            super::interfaces::merge_rows(&mut interface);
            interface
        };
        // Point holders are contract metadata, charged with the contract
        // (`borders::contract_workspace_bytes`), not by the job.
        let holders = super::borders::holders_from_rows(&outer());
        let (built, peak) = crate::test_alloc::peak(|| {
            let interface = outer();
            geometry::build_parent(
                parent,
                &children,
                &[cap],
                &super::borders::Contract {
                    depth: parent.depth,
                    holders,
                    interface,
                    certificates: Vec::new(),
                    terminal_vertices: Vec::new(),
                    scale: 0.,
                    relief_floor: 0.,
                },
                &|_| Ok(None),
                &crate::mesh_large::leaves::geometry::LatticePlan::float_for_tests(),
                &mut |_| Ok(true),
                &|| Ok(()),
                true,
                true,
                true,
            )
        });
        eprintln!(
            "JOB kind {kind}: peak {peak} bytes = {:.0} per merged triangle (charge {})",
            peak as f64 / merged as f64,
            super::JOB_BYTES_PER_TRIANGLE
        );
        assert!(peak as u64 <= charge, "kind {kind}: {peak} > {charge}");
        match (kind, built) {
            // Its whole interface cannot fit the cap: omitted (nothing published or held),
            // never refused.
            (0, built) => assert!(built.unwrap().built.is_none()),
            (2, built) => grid = Some(built.unwrap().built.unwrap()),
            // The retries ran (and fitted, or ran out and omitted it).
            (_, Ok(b)) => assert!(b.built.is_none_or(|b| b.retries > 0), "kind {kind}"),
            (_, Err(e)) => panic!("kind {kind}: {e}"),
        }
    }

    let built = grid.unwrap();
    let (checked, peak) = crate::test_alloc::peak(|| {
        let g = &built.geometry;
        let fixed: Vec<bool> = encode::open_border(&g.triangles, g.positions.len())
            .iter()
            .zip(&built.locked)
            .map(|(b, l)| *b || *l)
            .collect();
        let positions = lattice.encode_coarse(&g.positions, &g.ells, &fixed, g.key.depth)?;
        let encoded = encode::encode(
            g,
            &built.locked,
            positions,
            &plain_appearance(g),
            encode::Declarations::default(),
            Mutation::None,
        )?;
        encode::check(g, &built.locked, &encoded)
    });
    checked.unwrap();
    eprintln!(
        "JOB encode+check peak {peak} (allowance {})",
        super::JOB_ENCODE_BYTES
    );
    assert!(peak as u64 <= super::JOB_ENCODE_BYTES, "{peak}");
}

/// The reviewer's encoder probe: steps 2^-7, 2^-8, 2^-9; a depth-1 coarse tile whose border
/// runs along x = 50 + 2^-9 with locked endpoints and an unmatched midpoint. Snapped to the
/// depth-1 lattice the midpoint would decode at x = 50 (a 2^-9 m gap); on the open border
/// it must keep its leaf-canonical decode, and the pre-publication check verifies that.
#[test]
fn border_midpoint_keeps_its_canonical_decode_regression() {
    use super::{encode, interfaces::InterfaceRow, store::*};
    let bounds = Bounds {
        min: [-100.; 3],
        max: [100.; 3],
    };
    let lattice = LatticePlan::new(Profile::Balanced, bounds, &[255., 127., 63.]).unwrap();
    assert_eq!(lattice.steps(), &[0.0078125, 0.00390625, 0.001953125]);
    let x = T_LINE;
    let (a, b, m, c) = ([x, 0., 0.], [x, 0., 10.], [x, 0., 5.], [55., 0., 5.]);
    // Without the border rule the coarse lattice moves the midpoint off the line.
    let snapped = lattice
        .encode_coarse(&[a, b, m, c], &[2; 4], &[true, true, false, false], 1)
        .unwrap();
    assert_eq!(snapped.decoded[2][0], 50., "probe must be sensitive");
    let key = super::interfaces::key;
    let row = |p: [f32; 3]| InterfaceRow::new(0, key(p), key(p), 0, 1);
    let tile = TileGeometry {
        key: TileKey {
            first: 0,
            end: 2,
            depth: 1,
            leaf_begin: 0,
            leaf_end: 1,
        },
        ells: vec![2; 4],
        positions: vec![a, b, m, c],
        triangles: vec![[0, 2, 3], [2, 1, 3]],
        representative: vec![0, 0],
        primitives: vec![SourcePrimitive {
            node: 0,
            mesh: 0,
            primitive: 0,
            expanded_ordinal: 0,
            material: u32::MAX,
        }],
        interface: vec![row(a), row(b)],
        geometric_error: 0.,
        published_error: 0.,
        surface_error: 0.,
        decoded_override: Vec::new(),
        texture: Default::default(),
        quick: false,
        lease: None,
    };
    let locked = [true, true, false, false];
    let appearance = plain_appearance(&tile);
    let fixed: Vec<bool> = encode::open_border(&tile.triangles, tile.positions.len())
        .iter()
        .zip(&locked)
        .map(|(b, l)| *b || *l)
        .collect();
    let positions = lattice
        .encode_coarse(&tile.positions, &tile.ells, &fixed, tile.key.depth)
        .unwrap();
    let encoded = encode::encode(
        &tile,
        &locked,
        positions,
        &appearance,
        encode::Declarations::default(),
        Mutation::None,
    )
    .unwrap();
    encode::check(&tile, &locked, &encoded).unwrap();
    let decoded = decode(&encoded.glb);
    let mut seen = 0;
    for face in &decoded.faces {
        for p in face {
            if p[2] == 5. && p[0] != 55. {
                assert_eq!(p[0], x, "border midpoint decoded off the line");
                seen += 1;
            }
        }
    }
    assert_eq!(seen, 2);
}

/// The coarse weld keys on every corner attribute: two faces meeting at a position with
/// different UVs (a chart seam) and two vertices at one position with different normals stay
/// separate vertices. A weld keyed on position and feature ID alone (the mutant) would merge
/// them, and the weld's own record check refuses it.
#[test]
fn coarse_weld_keeps_uv_and_normal_seams() {
    use super::{encode, store::*};
    let bounds = Bounds {
        min: [-100.; 3],
        max: [100.; 3],
    };
    let lattice = LatticePlan::new(Profile::Balanced, bounds, &[255., 127., 63.]).unwrap();
    let positions = vec![
        [0., 0., 0.],
        [1., 0., 0.],
        [0., 1., 0.],
        [1., 1., 0.],
        [1., 0., 0.],
    ];
    let tile = TileGeometry {
        key: TileKey {
            first: 0,
            end: 1,
            depth: 1,
            leaf_begin: 0,
            leaf_end: 1,
        },
        ells: vec![2; 5],
        positions,
        triangles: vec![[0, 1, 2], [4, 3, 2]],
        representative: vec![0, 0],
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
    };
    let mut appearance = plain_appearance(&tile);
    // Vertex 2 has a different UV in each face; vertices 1 and 4 share a position only.
    appearance.groups[0].uvs = Some(vec![
        [[0., 0.], [1., 0.], [0., 1.]],
        [[1., 0.], [1., 1.], [0.5, 1.]],
    ]);
    // Faces [0, 1, 2] and [4, 3, 2]: vertex 4 carries a different normal.
    appearance.normals = Some(vec![
        [[0., 0., 1.], [0., 0., 1.], [0., 0., 1.]],
        [[0., 1., 0.], [0., 0., 1.], [0., 0., 1.]],
    ]);
    let locked = [false; 5];
    let encoded_positions = || {
        lattice
            .encode_coarse(&tile.positions, &tile.ells, &locked, tile.key.depth)
            .unwrap()
    };
    let encoded = encode::encode(
        &tile,
        &locked,
        encoded_positions(),
        &appearance,
        encode::Declarations::default(),
        Mutation::None,
    )
    .unwrap();
    encode::check(&tile, &locked, &encoded).unwrap();
    let jl = u32::from_le_bytes(encoded.glb[12..16].try_into().unwrap()) as usize;
    let doc: Value = serde_json::from_slice(&encoded.glb[20..20 + jl]).unwrap();
    let p = &doc["meshes"][0]["primitives"][0];
    assert!(p["attributes"].get("TEXCOORD_0").is_some() && p["attributes"].get("NORMAL").is_some());
    let vertices =
        &doc["accessors"][p["attributes"]["POSITION"].as_u64().unwrap() as usize]["count"];
    assert_eq!(vertices, 6, "a seam corner was welded");
    let mutant = encode::encode(
        &tile,
        &locked,
        encoded_positions(),
        &appearance,
        encode::Declarations::default(),
        Mutation::WeldPositionsOnly,
    );
    let message = mutant
        .err()
        .expect("the mutant weld must be refused")
        .to_string();
    assert!(
        message.contains("merged corners whose attributes differ"),
        "{message}"
    );
}

/// A small sheet in one corner of a large frame: every cell above it holds one occupied
/// child, a pass-through chain. Each such cell publishes no content (the child stands for
/// it), so no two tiles on a root-to-leaf path are the same, the census stays crack-free,
/// and the public archive delivers the sparse coarse rows as content-less tiles.
#[test]
fn single_child_chains_publish_their_content_once() {
    let source = vec![
        grid(
            (24, 24),
            (0., 3.),
            (0., 3.),
            &|x, z| 0.05 * (x * z).sin(),
            [0.6, 0.5, 0.4, 1.],
        ),
        Mesh {
            positions: vec![[4000., 0., 4000.], [4001., 0., 4000.], [4000., 0., 4001.]],
            indices: vec![0, 2, 1],
            color: [0.5, 0.5, 0.5, 1.],
        },
    ];
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &source);
    let run = s2_run();
    let dir = stage(&input, &work.path().join("hlod"), &run).unwrap();
    let census = census(&dir);
    assert_eq!(census.duplicate_chain_tiles, 0, "{census:?}");
    assert_eq!(census.reversed_coarse_faces, 0, "{census:?}");
    assert_eq!(
        census.missing_segments + census.missing_vertices + census.certificate_failures,
        0,
        "{census:?}"
    );
    let manifest: Value =
        serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    let passed = manifest["hlod"]["passThrough"].as_u64().unwrap();
    assert!(passed >= 3, "{}", manifest["hlod"]);
    assert!(census.coarse >= 1, "{census:?}");
    // S2 measures each encoded tile once: seeds and depth schedules follow its encoded
    // depth, not the top of the chain it is published at.
    let proxies = rows(&dir.join("proxies.jsonl"));
    assert!(proxies.iter().any(|r| r["encodedDepth"] != r["depth"]));
    let mut samples = [0u64; 32];
    for row in &proxies {
        let depth = row["encodedDepth"].as_u64().unwrap() as usize;
        let measurement = &row["measurement"];
        samples[depth] += measurement["areaSamplesPerDirection"].as_u64().unwrap();
        let key = super::store::TileKey {
            first: row["first"].as_u64().unwrap(),
            end: row["end"].as_u64().unwrap(),
            depth: depth as u32,
            leaf_begin: 0,
            leaf_end: 0,
        };
        assert_eq!(
            measurement["seed"].as_u64().unwrap(),
            super::error::seed(key)
        );
    }
    for (depth, n) in samples.iter().enumerate().filter(|(_, n)| **n > 0) {
        assert!(*n >= super::error::MIN_DEPTH);
        let summary = &manifest["hlod"]["errorMeasurement"]["byDepth"][depth];
        assert_eq!(summary["sourceAreaSamples"].as_u64(), Some(*n));
    }
    let archive = work.path().join("chain.3tz");
    let result = public(&input, &archive, None, 2).unwrap();
    assert!(result.diagnostics.hlod.tiles >= 1);
    // The chain cells are spliced out of the explicit hierarchy: no content-less tile below
    // content (Cesium would drop the coarse tile there before its replacements load), and
    // the coarse tile's children are its deeper renderable replacements.
    let shape = refinement_shape(&archive);
    assert_eq!(
        shape.empty_below_content + shape.error_inversions,
        0,
        "{shape:?}"
    );
    assert!(shape.skipped_levels > 0, "{shape:?}");
}

/// A chain whose border with the rest of the scene simplifies differently one level down:
/// a sheet straddling the root's x split, its shared column wavy in y. Below the split each
/// half is a single-child chain, and where two chain depths' border contracts differ the
/// cell cannot collapse onto its child: it builds its own tile over its single coarse child.
/// That child's published depth is final when the cell closes, so every coarse row of the
/// tree is written and the archive validates.
#[test]
fn chain_cells_that_cannot_collapse_publish_their_coarse_child() {
    let pin = |p: [f32; 3]| Mesh {
        positions: vec![p, [p[0] + 1., p[1], p[2]], [p[0], p[1], p[2] + 1.]],
        indices: vec![0, 2, 1],
        color: [0.5, 0.5, 0.5, 1.],
    };
    let source = vec![
        grid(
            (48, 24),
            (2045., 2051.),
            (0., 3.),
            &|_, z| (z * 8.).sin(),
            [0.6, 0.5, 0.4, 1.],
        ),
        pin([0., 0., 0.]),
        pin([4095., 4096., 4095.]),
    ];
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &source);
    let dir = stage(&input, &work.path().join("hlod"), &Run::default()).unwrap();
    let proxies = rows(&dir.join("proxies.jsonl"));
    let mut depths: HashMap<(u64, u64), Vec<u64>> = HashMap::new();
    for r in &proxies {
        let range = (r["first"].as_u64().unwrap(), r["end"].as_u64().unwrap());
        depths
            .entry(range)
            .or_default()
            .push(r["depth"].as_u64().unwrap());
    }
    // Chain cells published over the same ranks as their coarse child: not collapsed.
    let stacked = depths.values().filter(|d| d.len() > 1).count();
    assert!(stacked >= 1, "{depths:?}");
    let census = census(&dir);
    assert_eq!(census.duplicate_chain_tiles, 0, "{census:?}");
    assert_eq!(census.reversed_coarse_faces, 0, "{census:?}");
    assert_eq!(
        census.missing_segments + census.missing_vertices + census.certificate_failures,
        0,
        "{census:?}"
    );
    let archive = work.path().join("chain.3tz");
    let result = public(&input, &archive, None, 2).unwrap();
    assert_eq!(result.diagnostics.hlod.tiles, proxies.len() as u64);
    let checked = inspect(ValidationRequest::new(&archive)).unwrap();
    assert!(checked.checks.iter().any(|c| c == "interfaceSegments"));
    check_errors(&expand_archive(&archive).0);
    let shape = refinement_shape(&archive);
    assert_eq!(
        shape.empty_below_content + shape.error_inversions,
        0,
        "{shape:?}"
    );
}

/// Where the layout cannot skip a cell (implicit trees and document roots, forced here by
/// tight fragment caps), a chain cell repeats its coarse tile instead of publishing empty;
/// under the default caps every chain cell is spliced out and nothing repeats.
#[test]
fn chain_cells_repeat_coarse_content_where_they_cannot_be_spliced() {
    use crate::mesh_large::delivery::{self, plan::Limits};
    use sha2::{Digest, Sha256};
    let source = vec![
        grid(
            (24, 24),
            (0., 3.),
            (0., 3.),
            &|x, z| 0.05 * (x * z).sin(),
            [0.6, 0.5, 0.4, 1.],
        ),
        Mesh {
            positions: vec![[4000., 0., 4000.], [4001., 0., 4000.], [4000., 0., 4001.]],
            indices: vec![0, 2, 1],
            color: [0.5, 0.5, 0.5, 1.],
        },
    ];
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &source);
    let dir = stage(&input, &work.path().join("hlod"), &Run::default()).unwrap();
    let repeats = |archive: &Path| {
        let mut zip = zip::ZipArchive::new(fs::File::open(archive).unwrap()).unwrap();
        let mut seen: HashMap<Vec<u8>, usize> = HashMap::new();
        for i in 0..zip.len() {
            let mut bytes = Vec::new();
            zip.by_index(i).unwrap().read_to_end(&mut bytes).unwrap();
            if bytes.starts_with(b"glTF") {
                *seen.entry(Sha256::digest(&bytes).to_vec()).or_default() += 1;
            }
        }
        seen.values().filter(|n| **n > 1).count()
    };
    let publish = |name: &str, limits: Limits| {
        let output = work.path().join(name);
        let mut file = fs::File::create(&output).unwrap();
        let (report, _) = delivery::publish_with_limits(
            &MeshTilesetRequest::new(&dir, &output),
            limits,
            &mut file,
            work.path(),
        )
        .unwrap();
        drop(file);
        let checked = inspect(ValidationRequest::new(&output)).unwrap();
        assert!(checked
            .checks
            .iter()
            .any(|c| c == "decodedContentContainment"));
        check_errors(&expand_archive(&output).0);
        (output, report)
    };
    let (spliced, report) = publish("spliced.3tz", delivery::plan::LIMITS);
    assert_eq!(repeats(&spliced), 0, "{report:?}");
    assert_eq!(report.implicit_roots, 0, "{report:?}");
    assert_eq!(refinement_shape(&spliced).empty_below_content, 0);
    let tight = Limits {
        objects: 3,
        records: 6,
        levels: 2,
    };
    let (repeated, report) = publish("repeated.3tz", tight);
    assert!(report.implicit_roots + report.documents > 1, "{report:?}");
    assert!(repeats(&repeated) > 0, "{report:?}");
    let shape = refinement_shape(&repeated);
    assert_eq!(
        shape.empty_below_content + shape.error_inversions,
        0,
        "{shape:?}"
    );
}

/// The published hierarchy's refinement structure, over every document of an archive.
#[derive(Debug, Default)]
struct RefinementShape {
    tiles: usize,
    /// Tiles without content (neither geometry nor a document link nor implicit tiling)
    /// below a tile with content.
    empty_below_content: usize,
    /// Explicit parent/child pairs more than one octree level apart (spliced chains).
    skipped_levels: usize,
    /// Child geometric error above its parent's.
    error_inversions: usize,
}

fn refinement_shape(archive: &Path) -> RefinementShape {
    let mut zip = zip::ZipArchive::new(fs::File::open(archive).unwrap()).unwrap();
    let mut docs: HashMap<String, Value> = HashMap::new();
    for i in 0..zip.len() {
        let mut member = zip.by_index(i).unwrap();
        let name = member.name().to_owned();
        if name.ends_with(".json") {
            let mut bytes = Vec::new();
            member.read_to_end(&mut bytes).unwrap();
            if let Ok(doc) = serde_json::from_slice::<Value>(&bytes) {
                docs.insert(name, doc);
            }
        }
    }
    fn visit(
        tile: &Value,
        docs: &HashMap<String, Value>,
        above: bool,
        parent: Option<(u64, f64)>,
        shape: &mut RefinementShape,
    ) {
        shape.tiles += 1;
        let uris: Vec<&str> = tile["content"]["uri"]
            .as_str()
            .into_iter()
            .chain(
                tile["contents"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|c| c["uri"].as_str()),
            )
            .collect();
        let link = uris.iter().find(|u| u.ends_with(".json"));
        let geometry = uris.iter().any(|u| !u.ends_with(".json"));
        let implicit = tile.get("implicitTiling").is_some();
        let error = tile["geometricError"].as_f64().unwrap();
        let depth = tile["extras"]["depth"].as_u64();
        if let Some((parent_depth, parent_error)) = parent {
            if depth.is_some_and(|d| d > parent_depth + 1) {
                shape.skipped_levels += 1;
            }
            shape.error_inversions += usize::from(error > parent_error);
        }
        if above && !geometry && link.is_none() && !implicit {
            shape.empty_below_content += 1;
        }
        let here = depth.map(|d| (d, error));
        if let Some(uri) = link {
            let doc = &docs[*uri];
            visit(&doc["root"], docs, above || geometry, parent, shape);
        }
        for child in tile["children"].as_array().into_iter().flatten() {
            visit(child, docs, above || geometry, here, shape);
        }
    }
    let mut shape = RefinementShape::default();
    visit(
        &docs["tileset.json"]["root"],
        &docs,
        false,
        None,
        &mut shape,
    );
    shape
}

/// The adversarial interface inputs (sub-lattice micro geometry meeting long frame edges, a
/// duplicated triangle soup with every point and segment shared) run within a small
/// declared budget: the walk's leases stay within its ledger, and the overlap join's tests
/// and rows stay within their by-design bounds.
#[test]
fn adversarial_interfaces_stay_within_a_small_budget() {
    let mut soup = Mesh {
        positions: vec![],
        indices: vec![],
        color: [0.7, 0.7, 0.7, 1.],
    };
    for i in 0..40u32 {
        for j in 0..40u32 {
            let (x, z) = (i as f32 * 1.5, j as f32 * 1.5);
            let base = soup.positions.len() as u32;
            soup.positions
                .extend([[x, 0., z], [x + 1., 0., z], [x, 0., z + 1.]]);
            soup.indices.extend([base, base + 1, base + 2]);
        }
    }
    let cases = [
        ("cluster", cluster(), 512),
        ("soup", vec![soup.clone(), soup], 256),
    ];
    for (name, source, leaf_triangles) in cases {
        let work = tempfile::tempdir().unwrap();
        let input = write_gltf(&work.path().join("src"), &source);
        let dir = stage(
            &input,
            &work.path().join("hlod"),
            &Run {
                leaf_triangles,
                cap: super::TRIANGLE_CAP,
                budget: Some(2 << 30),
                ..Run::default()
            },
        )
        .unwrap_or_else(|f| panic!("{name}: {}", f.error));
        let resources: Value =
            serde_json::from_slice(&fs::read(dir.join("resources.json")).unwrap()).unwrap();
        let d = &resources["hlod"]["diagnostics"];
        let (peak, ledger) = (
            d["lease_peak_bytes"].as_u64().unwrap(),
            d["ledger_bytes"].as_u64().unwrap(),
        );
        assert!(peak <= ledger, "{name}: {d}");
        let manifest: Value =
            serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
        let inc = &manifest["hlod"]["incidence"];
        eprintln!("ADVERSARIAL {name}: {inc}");
        assert!(
            inc["rows"].as_u64().unwrap() <= inc["items"].as_u64().unwrap(),
            "{name}: {inc}"
        );
        let census = census(&dir);
        assert_eq!(
            census.missing_segments + census.missing_vertices + census.certificate_failures,
            0,
            "{name}: {census:?}"
        );
    }
}

/// The round-2 dense fixture: 2,100 long slivers packed in one block plus a connected
/// grid (9,300 triangles, two leaves). Their long open edges crowd one region far past the
/// exact leaf size; the join splits them apart instead of refusing.
#[test]
fn dense_sliver_borders_are_not_refused() {
    let mut slivers = Mesh {
        positions: vec![],
        indices: vec![],
        color: [0.8, 0.4, 0.4, 1.],
    };
    for i in 0..2100u32 {
        let (x, y) = (2. + (i % 50) as f32 * 0.2, 1. + (i / 50) as f32 * 0.2);
        let base = slivers.positions.len() as u32;
        slivers
            .positions
            .extend([[x, y, 2.], [x + 0.05, y, 2.], [x + 0.02, y, 12.]]);
        slivers.indices.extend([base, base + 1, base + 2]);
    }
    let source = vec![
        grid((60, 60), (20., 80.), (0., 60.), &bump, [0.4, 0.6, 0.4, 1.]),
        slivers,
    ];
    let run = Run {
        leaf_triangles: crate::mesh_large::config::CONSUMER_TABLE_ROWS,
        cap: super::TRIANGLE_CAP,
        ..Run::default()
    };
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &source);
    let dir =
        stage(&input, &work.path().join("hlod"), &run).unwrap_or_else(|f| panic!("{}", f.error));
    let manifest: Value =
        serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    let incidence = &manifest["hlod"]["incidence"];
    assert!(
        incidence["rows"].as_u64().unwrap() <= incidence["items"].as_u64().unwrap(),
        "{incidence}"
    );
    let census = census(&dir);
    assert!(census.leaves >= 2, "{census:?}");
    assert_eq!(
        census.missing_segments
            + census.missing_vertices
            + census.missing_overlap_items
            + census.perpendicular_displaced
            + census.duplicate_chain_tiles
            + census.reversed_coarse_faces,
        0,
        "{census:?}"
    );
}

/// Many leaves share one point (a fan of thin triangles about a common apex): its item
/// group holds one item per leaf, within the stage's charged bound, and stays crack-free.
#[test]
fn a_point_shared_by_every_leaf_is_charged_and_crack_free() {
    let mut fan = Mesh {
        positions: vec![[50., 1., 50.]],
        indices: vec![],
        color: [0.6, 0.6, 0.6, 1.],
    };
    let n = 1200u32;
    for i in 0..=n {
        let a = std::f32::consts::TAU * i as f32 / n as f32;
        fan.positions
            .push([50. + 40. * a.cos(), 0., 50. + 40. * a.sin()]);
    }
    for i in 0..n {
        fan.indices.extend([0, i + 2, i + 1]);
    }
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &[fan]);
    let dir = stage(
        &input,
        &work.path().join("hlod"),
        &Run {
            leaf_triangles: 8,
            budget: Some(1 << 30),
            ..Run::default()
        },
    )
    .unwrap_or_else(|f| panic!("{}", f.error));
    let census = census(&dir);
    assert!(census.leaves >= 100, "{census:?}");
    assert_eq!(
        census.missing_segments + census.missing_vertices + census.certificate_failures,
        0,
        "{census:?}"
    );
}

/// The census's segment index holds at most eight entries per segment whatever the length
/// mix (a uniform grid sized to short segments explodes on long ones).
#[test]
fn segment_index_is_bounded_for_mixed_lengths() {
    let mut segments = Vec::new();
    for i in 0..2000 {
        let x = i as f64 * 5e-7;
        segments.push(([x, 0., 0.], [x + 5e-7, 0., 0.]));
    }
    segments.push(([-500., -1., -500.], [500., 2., 500.]));
    let n = segments.len();
    let index = SegmentIndex::new(segments, 0.);
    assert!(index.entries() <= 8 * n, "{}", index.entries());
    assert!(index.near([1e-4, 0., 0.]).count() >= 1);
}

/// The adversarial held tile: 8,192 disconnected triangles whose every point and segment
/// is shared (a duplicate in another leaf), each with its own source primitive. Its actual
/// footprint at exact capacity stays within the proven bound the walk admits.
#[test]
fn adversarial_held_tile_fits_its_admitted_charge() {
    use super::{interfaces::InterfaceRow, store::*};
    let n = 8192usize;
    let mut tile = TileGeometry {
        key: TileKey {
            first: 0,
            end: n as u64,
            depth: 3,
            leaf_begin: 0,
            leaf_end: 1,
        },
        ells: Vec::with_capacity(3 * n),
        positions: Vec::with_capacity(3 * n),
        triangles: Vec::with_capacity(n),
        representative: Vec::with_capacity(n),
        primitives: Vec::with_capacity(n),
        interface: Vec::with_capacity(6 * n),
        geometric_error: 0.,
        published_error: 0.,
        surface_error: 0.,
        decoded_override: Vec::new(),
        texture: Default::default(),
        quick: false,
        lease: None,
    };
    for t in 0..n {
        let base = tile.positions.len() as u32;
        let corners = [0f32, 1., 2.].map(|k| [t as f32, k, 0.]);
        tile.positions.extend(corners);
        tile.ells.extend([3; 3]);
        tile.triangles.push([base, base + 1, base + 2]);
        tile.representative.push(t as u32);
        tile.primitives.push(SourcePrimitive {
            node: 0,
            mesh: 0,
            primitive: t as u32,
            expanded_ordinal: t as u64,
            material: 0,
        });
        let k = corners.map(super::interfaces::key);
        for i in 0..3 {
            let (p, q) = (k[i], k[(i + 1) % 3]);
            for (a, b) in [(p, p), (p.min(q), p.max(q))] {
                tile.interface.push(InterfaceRow::new(0, a, b, 0, 1));
            }
        }
    }
    let bytes = tile.bytes();
    assert!(bytes >= 2_220_032, "{bytes}");
    assert!(
        bytes <= TileGeometry::charge(n as u64),
        "{bytes} > {}",
        TileGeometry::charge(n as u64)
    );
    tile.check_charge().unwrap();
}

/// A duplicated triangle soup: every point and segment shared across leaves, the worst
/// case for held interface rows, runs within its admitted charges and stays crack-free.
#[test]
fn duplicated_soup_is_admitted_and_crack_free() {
    let mut soup = Mesh {
        positions: vec![],
        indices: vec![],
        color: [0.7, 0.7, 0.7, 1.],
    };
    for i in 0..60u32 {
        for j in 0..60u32 {
            let (x, z) = (i as f32 * 1.5, j as f32 * 1.5);
            let base = soup.positions.len() as u32;
            let y = bump(x, z);
            soup.positions
                .extend([[x, y, z], [x + 1., y, z], [x, y, z + 1.]]);
            soup.indices.extend([base, base + 1, base + 2]);
        }
    }
    let source = [soup.clone(), soup];
    // Every coarse tile is the union of its children here (cap above the input), so the
    // held charges of the leaves (every point and segment held twice) are what is exercised.
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &source);
    let dir = stage(
        &input,
        &work.path().join("union"),
        &Run {
            cap: 8192,
            ..Run::default()
        },
    )
    .unwrap();
    let census = census(&dir);
    assert!(census.coarse >= 3, "{census:?}");
    assert_eq!(
        census.missing_segments + census.missing_vertices + census.moved_border_vertices,
        0,
        "{census:?}"
    );
    // Each isolated triangle has diameter sqrt(2), larger than the existing G floor, so
    // no strategy before the last resort drops one, and no tight-cap ancestor fits. A2's
    // clustering stage builds every one: it drops whole border-free triangles smallest
    // first, declared and covered by G as coarse drops, and keeps both copies of the
    // duplicated ones as declared fold faces.
    let dir = stage(&input, &work.path().join("capped"), &Run::default()).unwrap();
    assert!(omission_receipt("capped soup", &dir));
    let manifest: Value =
        serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    let dropped: u64 = manifest["hlod"]["bordersByDepth"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["topology"]["droppedComponents"].as_u64().unwrap())
        .sum();
    assert!(dropped > 0);
    let n3 = last_resort_tiles(&dir);
    assert!(
        !n3.is_empty() && n3.iter().all(|t| t.2 == 3 && t.3 > 0),
        "{n3:?}"
    );
    assert_eq!(super::tests::census(&dir).fold_declaration_mismatches, 0);
    // Sol round 8: nothing compounds; every job merges at most eight capped children.
    assert_bounded_jobs(&dir, 300);
    for row in rows(&dir.join("proxies.jsonl")) {
        assert!(row["triangles"].as_u64().unwrap() <= 300, "{row}");
    }
    cover(&dir);
    let capped = super::tests::census(&dir);
    assert_eq!(
        capped.missing_segments + capped.missing_vertices + capped.reversed_coarse_faces,
        0,
        "{capped:?}"
    );
}

#[test]
fn nonmanifold_shared_edges_keep_every_owner_pair() {
    let census = accept("book", &book(), Run::default());
    assert!(census.nonmanifold_edges > 0, "{census:?}");
}

#[test]
fn thin_islands_crossing_cells_keep_their_interfaces() {
    accept("thin islands", &thin_islands(), Run::default());
}

#[test]
fn packed_leaves_and_synthetic_depths_are_crack_free() {
    let (census, incidence) = accept_with(
        "cluster",
        &cluster(),
        // Its sub-lattice micro geometry decodes onto many exactly collinear lattice
        // points, all kept by the overlap rule: it runs at the production cap.
        Run {
            leaf_triangles: 512,
            cap: super::TRIANGLE_CAP,
            ..Run::default()
        },
        true,
    );
    // Leaf quantization creates collinear partial overlaps here. D11 does not
    // tolerance-match those source defects; keep their complete census visible.
    reported("cluster", &census, &incidence);
    assert!(census.max_depth > 21, "{census:?}");
    let census = accept(
        "packed",
        &packed(),
        Run {
            leaf_triangles: 200,
            ..Run::default()
        },
    );
    assert!(census.packed_leaves > 0, "{census:?}");
}

#[test]
fn float_profiles_are_crack_free() {
    accept(
        "sheet lossless",
        &sheet(),
        Run {
            profile: LeafProfile::Lossless,
            ..Run::default()
        },
    );
}

/// S5 round 5: a thin two-sided plate (an up-facing sheet a millimetre above a down-facing
/// one, joined along one edge: a fold) simplifies across the fold, where a collapsed face
/// can land on an opposite-facing source face. Every coarse face keeps its source
/// orientation (the census's exact reversal check, independent of the producer's).
#[test]
fn back_to_back_sheets_keep_their_source_orientation() {
    let census = accept("back-to-back plate", &back_to_back(), Run::default());
    assert_eq!(census.reversed_coarse_faces, 0, "{census:?}");
}

/// Mirrored nodes (negative-determinant scale) face where their leaves face at every depth:
/// capture reverses their corners once, and coarse tiles inherit them. Every coarse face of
/// a bumpy sheet points to the side its leaves' faces point to on average, and mirroring the
/// sheet turns that side over.
#[test]
fn mirrored_nodes_keep_their_orientation_in_coarse_tiles() {
    let normal = |f: &[Point; 3]| {
        let p = f.map(|v| v.map(|b| f64::from(f32::from_bits(b))));
        let (u, w): ([f64; 3], [f64; 3]) = (
            std::array::from_fn(|i| p[1][i] - p[0][i]),
            std::array::from_fn(|i| p[2][i] - p[0][i]),
        );
        [
            u[1] * w[2] - u[2] * w[1],
            u[2] * w[0] - u[0] * w[2],
            u[0] * w[1] - u[1] * w[0],
        ]
    };
    let dot = |a: [f64; 3], b: [f64; 3]| (0..3).map(|i| a[i] * b[i]).sum::<f64>();
    let mut sides = Vec::new();
    for mirrored in [false, true] {
        let work = tempfile::tempdir().unwrap();
        let mut meshes = sheet();
        let mut scales = Vec::new();
        if mirrored {
            for m in &mut meshes {
                for p in &mut m.positions {
                    p[0] = -p[0];
                }
                scales.push([-1., 1., 1.]);
            }
        }
        let input = write_gltf_scaled(&work.path().join("src"), &meshes, &scales);
        let dir = stage(&input, &work.path().join("hlod"), &Run::default()).unwrap();
        let census = census(&dir);
        assert_eq!(
            census.missing_segments + census.reversed_coarse_faces,
            0,
            "{census:?}"
        );
        let tiles = load(&dir);
        let mut side = [0f64; 3];
        for f in tiles.iter().filter(|t| t.leaf).flat_map(|t| &t.faces) {
            let n = normal(f);
            side = std::array::from_fn(|i| side[i] + n[i]);
        }
        let coarse: Vec<&[Point; 3]> = tiles
            .iter()
            .filter(|t| !t.leaf)
            .flat_map(|t| &t.faces)
            .filter(|f| !degenerate(f))
            .collect();
        assert!(!coarse.is_empty());
        let against = coarse.iter().filter(|f| dot(normal(f), side) <= 0.).count();
        assert_eq!(
            against,
            0,
            "mirrored {mirrored}: {against} of {}",
            coarse.len()
        );
        sides.push(side);
    }
    assert!(dot(sides[0], sides[1]) < 0., "{sides:?}");
}

/// Control: a moved interface vertex that bypasses the producer's check is found by the
/// independent census; a dropped segment is refused before publication.
#[test]
fn moved_or_dropped_segments_fail() {
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &sheet());
    let dir = stage(
        &input,
        &work.path().join("moved"),
        &Run {
            mutation: Mutation::MoveVertexUnchecked,
            ..Run::default()
        },
    )
    .unwrap();
    let census = census(&dir);
    assert!(
        census.missing_segments > 0
            && census.missing_vertices > 0
            && census.perpendicular_displaced > 0,
        "{census:?}"
    );
    let failure = stage(
        &input,
        &work.path().join("dropped"),
        &Run {
            mutation: Mutation::DropSegment,
            ..Run::default()
        },
    )
    .unwrap_err();
    assert_eq!(failure.error.kind(), JobErrorKind::InvalidState);
    assert!(
        failure.error.to_string().contains("lost interface"),
        "{}",
        failure.error
    );
    assert!(!work.path().join("dropped").exists());
}

/// The coarsest published cover: each leaf's shallowest published tile. Its tiles' leaf
/// ranges must cover every leaf exactly once (no gap, no double coverage); returns their
/// count and bytes (what a first view of the whole model loads).
fn cover(dir: &Path) -> (usize, u64) {
    let tiles = load(dir);
    let leaves = tiles.iter().filter(|t| t.leaf).count();
    let mut chosen: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for i in 0..leaves {
        let t = tiles
            .iter()
            .filter(|t| t.begin <= i && i < t.end)
            .min_by_key(|t| t.depth)
            .unwrap();
        chosen.insert(t.uri.clone(), (t.begin, t.end));
    }
    let mut ranges: Vec<(usize, usize)> = chosen.values().copied().collect();
    ranges.sort_unstable();
    let mut next = 0;
    for (begin, end) in &ranges {
        assert_eq!(*begin, next, "cover gap or double coverage: {ranges:?}");
        next = *end;
    }
    assert_eq!(next, leaves);
    let bytes = chosen
        .keys()
        .map(|u| fs::metadata(dir.join(u)).unwrap().len())
        .sum();
    (chosen.len(), bytes)
}

/// Bounded jobs: every parent job merges at most eight capped children.
fn assert_bounded_jobs(dir: &Path, cap: u64) {
    let manifest: Value =
        serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    let leaf_cap = rows(&dir.join("leaves.jsonl"))
        .iter()
        .map(|r| r["end"].as_u64().unwrap() - r["first"].as_u64().unwrap())
        .max()
        .unwrap();
    let input = manifest["hlod"]["maxJobInputTriangles"].as_u64().unwrap();
    let bound = 8 * leaf_cap.max(cap);
    assert!(input > 0 && input <= bound, "{input} > {bound}");
}

/// Round 8 (owner): an exact interface that cannot fit the cap omits that cell's coarse tile
/// and, by upward propagation, every ancestor's: omitted cells publish no content and hold
/// nothing, so no job merges more than eight capped children and no content-less cell has a
/// content ancestor (Cesium's empty traversal never meets one below content). The capped
/// tiles below the omitted cap cover every leaf exactly once; the first view loads them.
/// D11 without relief: border relief (A1) fits this sheet's interfaces at cap 12.
#[test]
fn a_parent_whose_interface_cannot_fit_is_omitted_not_refused() {
    use crate::mesh_large::delivery::{self, plan::Limits};
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &sheet());
    let dir = stage(
        &input,
        &work.path().join("capped"),
        &Run {
            cap: 12,
            mutation: Mutation::NoReliefNoRecovery,
            ..Run::default()
        },
    )
    .unwrap_or_else(|f| panic!("{}", f.error));
    let manifest: Value =
        serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    let hlod = &manifest["hlod"];
    let omitted = hlod["omittedProxies"].as_u64().unwrap();
    assert!(omitted > 0, "{hlod}");
    let by_depth: Vec<u64> = serde_json::from_value(hlod["omittedByDepth"].clone()).unwrap();
    assert_eq!(by_depth.iter().sum::<u64>(), omitted);
    // Omission reaches the root.
    assert_eq!(by_depth[0], 1, "{hlod}");
    let sources = hlod["omissionSources"].as_u64().unwrap();
    assert!(sources > 0 && sources <= omitted, "{hlod}");
    assert_bounded_jobs(&dir, 12);
    for row in rows(&dir.join("proxies.jsonl")) {
        assert!(row["triangles"].as_u64().unwrap() <= 12, "{row}");
    }
    let census = census(&dir);
    assert_eq!(
        census.missing_segments + census.missing_vertices + census.reversed_coarse_faces,
        0,
        "{census:?}"
    );
    for (name, limits) in [
        ("default.3tz", delivery::plan::LIMITS),
        (
            "tight.3tz",
            Limits {
                objects: 3,
                records: 6,
                levels: 2,
            },
        ),
    ] {
        let output = work.path().join(name);
        let mut file = fs::File::create(&output).unwrap();
        let (report, _) = delivery::publish_with_limits(
            &MeshTilesetRequest::new(&dir, &output),
            limits,
            &mut file,
            work.path(),
        )
        .unwrap();
        drop(file);
        inspect(ValidationRequest::new(&output)).unwrap();
        let shape = refinement_shape(&output);
        assert_eq!(
            shape.empty_below_content + shape.error_inversions,
            0,
            "{name}: {shape:?} {report:?}"
        );
    }
    let (tiles, bytes) = cover(&dir);
    eprintln!(
        "OMITTED {omitted} ({sources} sources) by depth {by_depth:?}; the first view loads \
         {tiles} capped tiles ({bytes} bytes), each leaf covered once"
    );
}

/// One tile of an archive expanded into one explicit hierarchy (`implicit::expand_tileset`:
/// external documents followed, implicit subtrees with their tile metadata), in the
/// archive's frame.
struct Sim {
    center: [f64; 3],
    half: [f64; 3],
    error: f64,
    content: bool,
    parent: Option<usize>,
    children: Vec<usize>,
    /// The leaf tiles (no children) at or below it.
    leaves: Vec<usize>,
}

/// The expanded tiles of `archive` (index 0 the root) and the tileset's geometric error.
fn expand_archive(archive: &Path) -> (Vec<Sim>, f64) {
    let mut zip = zip::ZipArchive::new(fs::File::open(archive).unwrap()).unwrap();
    let mut members: HashMap<String, Vec<u8>> = HashMap::new();
    for i in 0..zip.len() {
        let mut member = zip.by_index(i).unwrap();
        let mut bytes = Vec::new();
        member.read_to_end(&mut bytes).unwrap();
        members.insert(member.name().to_owned(), bytes);
    }
    let manifest: Value = serde_json::from_slice(&members["tileset.json"]).unwrap();
    let expanded = crate::implicit::expand_tileset(&manifest, |name| {
        members
            .get(name)
            .cloned()
            .ok_or_else(|| crate::Error::Message(format!("missing member {name}")))
    })
    .unwrap();
    fn build(v: &Value, parent: Option<usize>, offset: [f64; 3], out: &mut Vec<Sim>) -> usize {
        let mut offset = offset;
        if let Some(t) = v["transform"].as_array() {
            let t: Vec<f64> = t.iter().map(|x| x.as_f64().unwrap()).collect();
            if parent.is_some() {
                // Below the root, transforms are translations only.
                for (i, want) in [1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0.]
                    .iter()
                    .enumerate()
                {
                    assert_eq!(t[i], *want, "{t:?}");
                }
            }
            for a in 0..3 {
                offset[a] += t[12 + a];
            }
        }
        let b: Vec<f64> = v["boundingVolume"]["box"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_f64().unwrap())
            .collect();
        let center = std::array::from_fn(|a| b[a] + offset[a]);
        let half = std::array::from_fn(|a| b[3 + a].abs() + b[6 + a].abs() + b[9 + a].abs());
        let content =
            v.get("content").is_some() || v["contents"].as_array().is_some_and(|c| !c.is_empty());
        let id = out.len();
        out.push(Sim {
            center,
            half,
            error: v["geometricError"].as_f64().unwrap(),
            content,
            parent,
            children: Vec::new(),
            leaves: Vec::new(),
        });
        for c in v["children"].as_array().into_iter().flatten() {
            let child = build(c, Some(id), offset, out);
            out[id].children.push(child);
        }
        id
    }
    let mut tiles = Vec::new();
    build(&expanded["root"], None, [0.; 3], &mut tiles);
    for i in (0..tiles.len()).rev() {
        if tiles[i].children.is_empty() {
            assert!(tiles[i].content, "an empty leaf tile");
            tiles[i].leaves = vec![i];
        } else {
            let leaves: Vec<usize> = tiles[i]
                .children
                .iter()
                .flat_map(|&c| tiles[c].leaves.clone())
                .collect();
            tiles[i].leaves = leaves;
        }
    }
    (tiles, manifest["geometricError"].as_f64().unwrap())
}

/// Round 9 invariant over a written tileset: every content-less tile's geometric error is at
/// least `EMPTY_PARENT_SCALE` times its box diagonal (it refines whenever it is visible),
/// and no tile's error exceeds its parent's. Returns the content-less tiles.
fn check_errors(tiles: &[Sim]) -> usize {
    let scale = crate::mesh_large::delivery::plan::EMPTY_PARENT_SCALE;
    let mut empty = 0;
    for t in tiles {
        if !t.content {
            empty += 1;
            let diagonal = 2. * t.half.iter().map(|h| h * h).sum::<f64>().sqrt();
            assert!(
                t.error >= scale * diagonal * (1. - 1e-9),
                "content-less tile error {} below {scale} x diagonal {diagonal}",
                t.error
            );
        }
        if let Some(p) = t.parent {
            assert!(tiles[p].error >= t.error, "error above its parent's");
        }
    }
    empty
}

/// A camera sweep over `tiles`, as CesiumJS 1.146's base traversal selects them with every
/// tile loaded and visible (`Cesium3DTilesetBaseTraversal`): the root is skipped unless the
/// tileset's error projects past the maximum screen-space error (16 px at 1080 px, 60°
/// vertical field of view); a tile refines (its children are traversed) iff it has children,
/// its parent refines and its own error projects past the maximum; a tile that stops refining
/// is drawn iff it has content (an empty tile that stops draws nothing). Returns (frames in
/// which the tileset is drawn, of them frames with a leaf drawn by no selected tile, frames
/// with a leaf drawn twice).
fn traverse(tiles: &[Sim], tileset_error: f64) -> (usize, usize, usize) {
    let sse = |t: &Sim, error: f64, cam: [f64; 3]| {
        if error == 0. {
            return 0.;
        }
        let d = (0..3)
            .map(|a| ((cam[a] - t.center[a]).abs() - t.half[a]).max(0.).powi(2))
            .sum::<f64>()
            .sqrt()
            .max(1e-7);
        error * 1080. / (d * 2. * (std::f64::consts::PI / 6.).tan())
    };
    let root = &tiles[0];
    let extent = 2. * root.half.iter().copied().fold(0., f64::max);
    let leaves: Vec<usize> = root.leaves.clone();
    let (mut drawn, mut holes, mut doubles) = (0, 0, 0);
    for lateral in [-0.5, -0.25, 0., 0.25, 0.5] {
        for k in 0..=60 {
            let d = extent * 0.05 * 1.15f64.powi(k);
            let cam = [
                root.center[0] + lateral * extent,
                root.center[1],
                root.center[2] + root.half[2] + d,
            ];
            if sse(root, tileset_error, cam) <= 16. {
                continue;
            }
            drawn += 1;
            let mut covered: HashMap<usize, usize> = HashMap::new();
            let mut stack = vec![0usize];
            while let Some(i) = stack.pop() {
                let t = &tiles[i];
                if !t.children.is_empty() && sse(t, t.error, cam) > 16. {
                    stack.extend(&t.children);
                } else if t.content {
                    for &l in &t.leaves {
                        *covered.entry(l).or_default() += 1;
                    }
                }
            }
            holes += usize::from(leaves.iter().any(|l| !covered.contains_key(l)));
            doubles += usize::from(covered.values().any(|n| *n > 1));
        }
    }
    (drawn, holes, doubles)
}

/// Content-less tiles inside implicit subtrees of `archive` (available tiles without
/// content), read from the subtree files themselves.
fn implicit_empty_tiles(archive: &Path) -> usize {
    let mut zip = zip::ZipArchive::new(fs::File::open(archive).unwrap()).unwrap();
    let mut members: HashMap<String, Vec<u8>> = HashMap::new();
    for i in 0..zip.len() {
        let mut member = zip.by_index(i).unwrap();
        let mut bytes = Vec::new();
        member.read_to_end(&mut bytes).unwrap();
        members.insert(member.name().to_owned(), bytes);
    }
    let mut empty = 0;
    for (name, bytes) in &members {
        if !name.ends_with(".json") {
            continue;
        }
        let Ok(doc) = serde_json::from_slice::<Value>(bytes) else {
            continue;
        };
        let mut stack = vec![doc["root"].clone()];
        while let Some(tile) = stack.pop() {
            if let Some(tiling) = tile.get("implicitTiling") {
                let uri = tiling["subtrees"]["uri"]
                    .as_str()
                    .unwrap()
                    .replace("{level}", "0")
                    .replace("{x}", "0")
                    .replace("{y}", "0")
                    .replace("{z}", "0");
                let levels = tiling["subtreeLevels"].as_u64().unwrap() as u32;
                let (available, contents) =
                    crate::mesh_large::delivery::tests::subtree_availability(
                        &members[&uri],
                        levels,
                    );
                empty += available.len() - contents.len();
            }
            stack.extend(tile["children"].as_array().into_iter().flatten().cloned());
        }
    }
    empty
}

/// Round 9 (P1): omitted cells are content-less and have no content ancestor, so they must
/// refine whenever they are visible; with their children's (sub-millimetre) error Cesium
/// stopped at them and drew nothing (the cap-12 sheet was invisible at every distance, the
/// cap-30 sheet had holes). Every content-less tile now takes the empty-parent error, in
/// explicit output, inside implicit subtrees and as a document's root: over a camera sweep
/// the traversal draws every leaf exactly once in every frame, and the published content-less
/// tiles are exactly the omitted cells reported. D11 without relief: relief (A1) builds every
/// cell of the cap-30 sheet.
#[test]
fn omitted_cells_refine_whenever_they_are_visible() {
    use crate::mesh_large::delivery::{self, plan::Limits};
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &sheet());
    let tight = Limits {
        objects: 3,
        records: 6,
        levels: 2,
    };
    let mut implicit_empty = 0;
    for cap in [12, 30] {
        let dir = stage(
            &input,
            &work.path().join(format!("cap{cap}")),
            &Run {
                cap,
                mutation: Mutation::NoReliefNoRecovery,
                ..Run::default()
            },
        )
        .unwrap_or_else(|f| panic!("{}", f.error));
        let manifest: Value =
            serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
        let omitted = manifest["hlod"]["omittedProxies"].as_u64().unwrap() as usize;
        assert!(omitted > 0, "cap {cap}: {}", manifest["hlod"]);
        for (name, limits) in [("default", delivery::plan::LIMITS), ("tight", tight)] {
            let output = work.path().join(format!("cap{cap}-{name}.3tz"));
            let mut file = fs::File::create(&output).unwrap();
            let (report, _) = delivery::publish_with_limits(
                &MeshTilesetRequest::new(&dir, &output),
                limits,
                &mut file,
                work.path(),
            )
            .unwrap();
            drop(file);
            inspect(ValidationRequest::new(&output)).unwrap();
            let (tiles, tileset_error) = expand_archive(&output);
            let empty = check_errors(&tiles);
            assert_eq!(empty, omitted, "cap {cap} {name}: {report:?}");
            let (drawn, holes, doubles) = traverse(&tiles, tileset_error);
            eprintln!(
                "TRAVERSAL cap {cap} {name}: {} tiles, {empty} content-less, {drawn} frames \
                 drawn, {holes} with holes, {doubles} with double draws; {report:?}",
                tiles.len()
            );
            assert!(drawn > 0);
            assert_eq!((holes, doubles), (0, 0), "cap {cap} {name}");
            if name == "tight" {
                implicit_empty += implicit_empty_tiles(&output);
            }
        }
    }
    // The tight caps put omitted cells inside implicit subtrees, where the same rule applies.
    assert!(implicit_empty > 0);
}

/// Output is identical for any job count, any admitted budget and spilled sorts.
#[test]
fn output_is_identical_across_jobs_and_budgets() {
    assert_output_identity(&thin_islands(), TEST_NEAREST_STEPS, false);
}

fn assert_output_identity(source: &[Mesh], nearest_steps: u64, require_contraction: bool) {
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), source);
    let one = stage(
        &input,
        &work.path().join("one"),
        &Run {
            jobs: 1,
            nearest_steps,
            ..Run::default()
        },
    )
    .unwrap();
    let many = stage(
        &input,
        &work.path().join("many"),
        &Run {
            jobs: 4,
            budget: Some(64 << 30),
            nearest_steps,
            ..Run::default()
        },
    )
    .unwrap();
    assert!(published(&one) == published(&many));
    assert!(audit_semantics(&one) == audit_semantics(&many));
    let spilled = stage(
        &input,
        &work.path().join("spilled"),
        &Run {
            jobs: 2,
            mutation: Mutation::ForceSpill,
            nearest_steps,
            ..Run::default()
        },
    )
    .unwrap();
    let resources: Value =
        serde_json::from_slice(&fs::read(spilled.join("resources.json")).unwrap()).unwrap();
    assert!(
        resources["hlod"]["diagnostics"]["held_spill"]["tiles"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert!(published(&one) == published(&spilled));
    assert!(audit_semantics(&one) == audit_semantics(&spilled));
    if require_contraction {
        for (name, dir) in [("one", &one), ("many", &many), ("spilled", &spilled)] {
            assert!(omission_receipt(name, dir), "{name}: omitted coverage");
        }
        let c = census(&one);
        assert_directed_census("determinism", &c, Run::default().cap);
        assert!(c.contracted_source_segments > 0, "{c:?}");
    }
    let mut reference = None;
    for (label, stage) in [("one", &one), ("many", &many), ("spilled", &spilled)] {
        let output = work.path().join(format!("{label}.3tz"));
        mesh_leaves_to_3tz(
            MeshTilesetRequest::new(stage, &output),
            &RunControl::default(),
        )
        .unwrap();
        let bytes = fs::read(output).unwrap();
        if let Some(expected) = &reference {
            assert!(&bytes == expected, "archive differs for {label}");
        } else {
            reference = Some(bytes);
        }
    }
}

fn public(
    input: &Path,
    output: &Path,
    budget: Option<u64>,
    jobs: usize,
) -> Result<crate::TilerResult, crate::JobFailure> {
    let mut request = TilerRequest::new(input, output)
        .with_jobs(TilerJobs::Maximum(NonZeroUsize::new(jobs).unwrap()))
        .with_test_leaf_triangles(256)
        .with_hlod_settings(test_settings(300))
        .with_test_spill(
            crate::spill::SortConfig {
                run_bytes: 1 << 16,
                fan_in: 4,
                buffer_bytes: 1 << 12,
                jobs: 1,
                writers: 0,
            },
            1 << 14,
        );
    if let Some(budget) = budget {
        request = request.with_memory_budget(budget);
    }
    crate::mesh_large::mesh_to_tileset(request, &RunControl::default())
}

/// D8 through the public operation: the reported minimum budget is admitted and gives the
/// same archive; one byte less is a resource refusal before the binding stage allocates;
/// untextured input reserves no texture workspace; spilled sorts give the same bytes.
#[test]
fn budget_equality_admits_and_one_below_refuses() {
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &sheet());
    let first = public(&input, &work.path().join("a.3tz"), Some(64 << 30), 3).unwrap();
    let memory = first.diagnostics.memory.clone();
    assert_eq!(memory.budget.resolved_bytes, 64 << 30);
    assert_eq!(
        first.diagnostics.leaf_delivery.page_bytes, 0,
        "no texture workspace"
    );
    assert_eq!(first.diagnostics.leaf_delivery.cache_bytes, 0);
    assert_eq!(memory.hlod.texture_workspace_bytes, 0);
    let hlod = first.diagnostics.hlod.clone();
    let public_summary = serde_json::to_value(&hlod).unwrap();
    assert_eq!(public_summary["omitted_proxies"], 0);
    assert_eq!(public_summary["omission_sources"], 0);
    let depths = public_summary["omitted_by_depth"].as_array().unwrap();
    assert!(!depths.is_empty());
    assert!(depths.iter().all(|count| count == 0));
    assert_eq!(depths.len(), hlod.borders_by_depth.len());
    assert!(hlod.tiles >= 3 && hlod.lease_peak_bytes <= memory.hlod.ledger_bytes);
    let minimum = memory.minimum_bytes;
    let exact = public(&input, &work.path().join("b.3tz"), Some(minimum), 3).unwrap();
    assert_eq!(exact.diagnostics.memory.minimum_bytes, minimum);
    assert!(
        fs::read(work.path().join("a.3tz")).unwrap()
            == fs::read(work.path().join("b.3tz")).unwrap()
    );
    let below = public(&input, &work.path().join("c.3tz"), Some(minimum - 1), 3).unwrap_err();
    assert_eq!(
        below.error.kind(),
        JobErrorKind::ResourceLimit,
        "{}",
        below.error
    );
    assert!(!work.path().join("c.3tz").exists());
    // Zero is refused.
    let zero = public(&input, &work.path().join("e.3tz"), Some(0), 1).unwrap_err();
    assert_eq!(zero.error.kind(), JobErrorKind::InvalidRequest);
    // The public archive's coarse members are the HLOD members.
    let mut zip = zip::ZipArchive::new(fs::File::open(work.path().join("a.3tz")).unwrap()).unwrap();
    let mut coarse = 0;
    for i in 0..zip.len() {
        let mut bytes = Vec::new();
        zip.by_index(i).unwrap().read_to_end(&mut bytes).unwrap();
        coarse += usize::from(bytes.windows(25).any(|w| w == b"rusty_tiles_large_hlod_v1"));
    }
    assert_eq!(coarse as u64, hlod.tiles);
}

/// S6: the public operation's default path is HLOD, with nothing selected. A plain request
/// (only smaller leaves, so the fixture has coarse levels) resolves the automatic budget,
/// runs the HLOD phases and publishes a validated archive whose coarse members carry only
/// the representative `source_primitive` table (D4): no `proxy_source`, vanish or fill
/// records, no certificate fields, and monotone errors with content-less cells refining.
#[test]
fn default_public_path_publishes_hlod_coarse_tiles_without_h17_records() {
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &sheet());
    let output = work.path().join("default.3tz");
    let result = crate::mesh_large::mesh_to_tileset(
        TilerRequest::new(&input, &output).with_test_leaf_triangles(256),
        &RunControl::default(),
    )
    .unwrap();
    let d = &result.diagnostics;
    assert_ne!(
        d.memory.budget.source,
        crate::mesh_large::BudgetSource::Explicit
    );
    assert!(d.hlod.tiles >= 3, "{:?}", d.hlod.tiles);
    assert!(d.phase_seconds.hlod_geometry > 0.);
    let checked = inspect(ValidationRequest::new(&output)).unwrap();
    assert!(checked
        .checks
        .iter()
        .any(|c| c == "decodedContentContainment"));
    check_errors(&expand_archive(&output).0);
    let mut zip = zip::ZipArchive::new(fs::File::open(&output).unwrap()).unwrap();
    let (mut coarse, mut leaves) = (0u64, 0u64);
    for i in 0..zip.len() {
        let mut member = zip.by_index(i).unwrap();
        let name = member.name().to_owned();
        let mut bytes = Vec::new();
        member.read_to_end(&mut bytes).unwrap();
        for retired in [&b"proxy_source"[..], b"lod_vanished", b"lod_filled"] {
            assert!(
                !bytes.windows(retired.len()).any(|w| w == retired),
                "{name} holds {}",
                String::from_utf8_lossy(retired)
            );
        }
        if name == "tileset.json" {
            let root: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                root["asset"]["extras"]["rustyTiles"]["surfaceErrorPolicy"],
                super::certify::POLICY
            );
        } else {
            assert!(
                !bytes.windows(6).any(|w| w == b"certif"),
                "{name} carries a certificate record"
            );
        }
        if !name.ends_with(".glb") {
            continue;
        }
        let decoded = super::decode::decode(&bytes).unwrap();
        let classes: Vec<_> = decoded.tables.iter().map(|t| t.class.as_str()).collect();
        if classes.contains(&"source_triangle") {
            leaves += 1;
        } else {
            assert_eq!(classes, ["source_primitive"], "{name}");
            assert!(decoded.faces.iter().all(|f| f.uniform_features), "{name}");
            // Indexed, with bit-identical corners welded.
            let jl = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
            let doc: Value = serde_json::from_slice(&bytes[20..20 + jl]).unwrap();
            let mut vertices = 0;
            for p in doc["meshes"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|m| m["primitives"].as_array().unwrap())
            {
                assert!(p.get("indices").is_some(), "{name}");
                vertices += doc["accessors"]
                    [p["attributes"]["POSITION"].as_u64().unwrap() as usize]["count"]
                    .as_u64()
                    .unwrap();
            }
            assert!(vertices < 3 * decoded.faces.len() as u64, "{name}");
            coarse += 1;
        }
    }
    assert_eq!(coarse, d.hlod.tiles);
    assert_eq!(leaves, result.report.leaves);
}

/// Cancellation inside the HLOD stage leaves no output and no scratch.
#[test]
fn cancellation_during_hlod_cleans_up() {
    struct CancelOn(std::sync::OnceLock<crate::CancellationHandle>);
    impl crate::Observer for CancelOn {
        fn observe(&self, event: &crate::RunEvent<'_>) -> Result<(), crate::JobError> {
            if let crate::RunEvent::Progress {
                phase: "hlod_geometry",
                done,
                ..
            } = event
            {
                if *done >= 1 {
                    self.0.get().unwrap().cancel();
                }
            }
            Ok(())
        }
    }
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &sheet());
    let scratch = work.path().join("scratch");
    fs::create_dir_all(&scratch).unwrap();
    let observer = std::sync::Arc::new(CancelOn(std::sync::OnceLock::new()));
    let control = RunControl::new(Some(observer.clone()));
    observer.0.set(control.cancellation_handle()).ok().unwrap();
    let output = work.path().join("cancelled.3tz");
    let failure = crate::mesh_large::mesh_to_tileset(
        TilerRequest::new(&input, &output)
            .with_test_leaf_triangles(256)
            .with_hlod_settings(test_settings(300))
            .with_scratch_dir(&scratch),
        &control,
    )
    .unwrap_err();
    assert_eq!(
        failure.error.kind(),
        JobErrorKind::Cancelled,
        "{}",
        failure.error
    );
    assert!(!output.exists());
    assert_eq!(fs::read_dir(&scratch).unwrap().count(), 0);
    assert!(failure.retained_paths.is_empty());
}

/// Evidence lane, not CI: the production-settings HLOD stage (8,192-triangle leaves and
/// coarse cap, balanced, two jobs, optional `RT_HLOD_EVIDENCE_BUDGET`) of
/// `RT_HLOD_EVIDENCE_INPUT`, written under `RT_HLOD_EVIDENCE_DIR`, censused on its decoded bytes. Writes `census.json` with every
/// member's SHA-256 so the CLI archive's members can be matched to the censused bytes.
#[test]
#[ignore = "evidence lane: needs RT_HLOD_EVIDENCE_INPUT and RT_HLOD_EVIDENCE_DIR"]
fn evidence_census() {
    let input = PathBuf::from(std::env::var("RT_HLOD_EVIDENCE_INPUT").unwrap());
    let out = PathBuf::from(std::env::var("RT_HLOD_EVIDENCE_DIR").unwrap());
    fs::create_dir_all(&out).unwrap();
    let started = std::time::Instant::now();
    let dir = stage(
        &input,
        &out.join("stage"),
        &Run {
            leaf_triangles: crate::mesh_large::config::CONSUMER_TABLE_ROWS,
            cap: super::TRIANGLE_CAP,
            jobs: 2,
            sampling: Schedule::PRODUCTION,
            nearest_steps: super::error::NEAREST_STEPS,
            budget: std::env::var("RT_HLOD_EVIDENCE_BUDGET")
                .ok()
                .map(|b| crate::mesh_large::resources::parse_memory_budget(&b).unwrap()),
            ..Run::default()
        },
    )
    .unwrap();
    let stage_seconds = started.elapsed().as_secs_f64();
    let census = census(&dir);
    let members: BTreeMap<String, String> = rows(&dir.join("leaves.jsonl"))
        .into_iter()
        .chain(rows(&dir.join("proxies.jsonl")))
        .map(|r| {
            (
                r["uri"].as_str().unwrap().to_owned(),
                r["sha256"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    let manifest: Value =
        serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    let resources: Value =
        serde_json::from_slice(&fs::read(dir.join("resources.json")).unwrap()).unwrap();
    let record = json!({
        "input": input, "stageSeconds": stage_seconds,
        "census": format!("{census:?}"),
        "leaves": census.leaves, "coarse": census.coarse, "maxDepth": census.max_depth,
        "sharedSegments": census.shared_edges, "sharedPoints": census.shared_vertices,
        "nonmanifoldSegments": census.nonmanifold_edges, "checkedSegments": census.checked_segments,
        "contractedSourceSegments": census.contracted_source_segments,
        "contractedSourceVertices": census.contracted_source_vertices,
        "certificateFailures": census.certificate_failures,
        "certificateWindingFailures": census.certificate_winding_failures,
        "unsupportedSameDirectionEdges": census.unsupported_same_direction_edges,
        "coincidentCoarseFaceGroups": census.coincident_coarse_face_groups,
        "duplicateCoarseFaces": census.duplicate_coarse_faces,
        "reversedTwinFaceGroups": census.reversed_twin_face_groups,
        "unsupportedCoincidentFaceGroups": census.unsupported_coincident_face_groups,
        "maxSameDepthGapM": census.max_same_depth_gap_m,
        "maxMixedDepthGapM": census.max_mixed_depth_gap_m,
        "missingSegments": census.missing_segments, "missingPoints": census.missing_vertices,
        "mixedPairs": census.mixed_pairs, "sameDepthPairs": census.same_depth_pairs,
        "maxCoarseTriangles": census.max_coarse_triangles, "invalidFeatures": census.invalid_features,
        "overlaps": census.overlaps, "missingOverlapItems": census.missing_overlap_items,
        "movedBorderVertices": census.moved_border_vertices, "maxBorderMoveM": census.max_border_move_m,
        "perpendicularChecked": census.perpendicular_checked,
        "perpendicularDisplaced": census.perpendicular_displaced,
        "maxPerpendicularExcessM": census.max_perpendicular_excess_m,
        "duplicateChainTiles": census.duplicate_chain_tiles,
        "reversedCoarseFaces": census.reversed_coarse_faces,
        "hlod": manifest["hlod"], "resources": resources["hlod"], "members": members,
    });
    fs::write(
        out.join("census.json"),
        serde_json::to_vec_pretty(&record).unwrap(),
    )
    .unwrap();
    eprintln!("{census:?}");
    assert_eq!(
        census.missing_segments
            + census.missing_vertices
            + census.moved_border_vertices
            + census.duplicate_chain_tiles
            + census.reversed_coarse_faces
            + census.certificate_failures,
        0
    );
    assert_eq!(census.max_same_depth_gap_m, 0.);
    assert_eq!(census.certificate_winding_failures, 0);
    assert_eq!(census.unsupported_same_direction_edges, 0);
    assert_eq!(census.unsupported_coincident_face_groups, 0);
    // Exact seams: source T-junctions and unwelded seams are reported (the census's
    // overlap and perpendicular counts above, the manifest's source-defect counts), not
    // asserted; omitted coarse tiles are reported by `omittedProxies`.
}

/// One flat untextured group holding every face of `tile` (S1's default material).
fn plain_appearance(tile: &super::store::TileGeometry) -> super::appearance::Appearance {
    super::appearance::Appearance {
        groups: vec![super::appearance::Group {
            class: 0,
            faces: (0..tile.triangles.len()).collect(),
            material: json!({"pbrMetallicRoughness":{"metallicFactor":0.0,"roughnessFactor":1.0}}),
            uvs: None,
            tangents: None,
            colors: None,
            pages: Vec::new(),
        }],
        normals: None,
        facts: Default::default(),
        timing: Default::default(),
    }
}

// ---------------------------------------------------------------------------------------
// S2: sampled two-sided source error.

/// A source index of `captured` admitted through a walk-style scratch ledger (S2 writes no
/// scratch it has not admitted).
fn with_source_index<R>(
    captured: &crate::mesh_large::full::FullCaptured,
    f: impl FnOnce(&super::source_index::SourceIndex) -> R,
) -> R {
    use super::{scratch::ScratchLedger, source_index};
    let admit = |_: u64| Ok(());
    let ledger = ScratchLedger::new(&captured.scratch, captured.scratch.live_bytes(), &admit);
    let need = source_index::scratch_need(captured.triangles.len()).unwrap();
    let lease = ledger
        .admit(source_index::SourceIndex::COMPONENT, need)
        .unwrap();
    let before = captured.scratch.live_bytes();
    let index = source_index::SourceIndex::build(captured, &lease, &|| Ok(())).unwrap();
    assert_eq!(index.stored_bytes(), captured.scratch.live_bytes() - before);
    assert!(index.stored_bytes() <= need);
    ledger.check().unwrap();
    f(&index)
}

fn capture_hlod(input: &Path, leaf_triangles: u64) -> crate::mesh_large::full::FullCaptured {
    use crate::mesh_large::{
        config::{Jobs, TreeConfig},
        full,
    };
    let mut config = TreeConfig::new(Profile::Balanced).with_leaf_triangles(leaf_triangles);
    config.jobs = Jobs::Fixed(NonZeroUsize::new(1).unwrap());
    full::capture(input, &config, &mut || Ok(())).unwrap()
}

#[test]
fn measured_positions_must_match_decoded_glb_bits() {
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &sheet());
    let failure = stage(
        &input,
        &work.path().join("wrong-measurement"),
        &Run {
            mutation: Mutation::WrongMeasuredPosition,
            ..Run::default()
        },
    )
    .unwrap_err();
    assert!(
        failure
            .error
            .to_string()
            .contains("measured positions differ from decoded GLB bits"),
        "{}",
        failure.error
    );
}

/// Disk/index nearest against exhaustive triangle arithmetic, including clipped ranges
/// through block boundaries, deterministic source-order ties and original donor rows; the
/// budgeted production search agrees with it on this ordinary source, unexhausted.
#[test]
fn source_index_matches_exhaustive_with_range_clipping_and_ties() {
    use super::{
        error::Nearest,
        source_index::{bary, closest, distance2, mark_controls, Hit, Surface, Triangle, BLOCK},
    };
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &thin_islands());
    let captured = capture_hlod(&input, 256);
    let source: Vec<_> = captured
        .triangles
        .reader()
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let mut ordered = Vec::new();
    for (block, rows) in source.chunks(BLOCK).enumerate() {
        let mut triangles: Vec<_> = rows
            .iter()
            .enumerate()
            .map(|(i, row)| {
                let mut t = Triangle::new(row.triangle.positions, (block * BLOCK + i) as u64);
                t.order = (row.triangle.source, row.expanded_ordinal);
                t.material = row.material;
                t
            })
            .collect();
        mark_controls(&mut triangles);
        ordered.extend(Surface::new(triangles).unwrap().triangles);
    }
    with_source_index(&captured, |index| {
        // This repetitive source also exercises actual compressed storage.
        let n = captured.triangles.len();
        assert!(index.stored_bytes() < (88 * n) / 2);
        let mut random = 0x7159ac23u32;
        for (first, end) in [
            (0, source.len()),
            (0, BLOCK),
            (17, 300),
            (250, 520),
            (source.len() - 13, source.len()),
        ] {
            let key = super::store::TileKey {
                first: first as u64,
                end: end as u64,
                depth: 1,
                leaf_begin: 0,
                leaf_end: 1,
            };
            let mut query = index.query(&captured, key).unwrap();
            let mut paged = index.paged_query(&captured, key).unwrap();
            let mut budgeted = index.query(&captured, key).unwrap();
            let mut nearest = Nearest::new();
            let streamed: Vec<_> = query.surface().unwrap().map(Result::unwrap).collect();
            let expected: Vec<_> = ordered
                .iter()
                .copied()
                .filter(|t| (first as u64..end as u64).contains(&t.rank))
                .map(|mut t| {
                    let block = t.rank / BLOCK as u64 * BLOCK as u64;
                    if key.first > block || key.end < block + BLOCK as u64 {
                        t.controls = 7;
                    }
                    t
                })
                .collect();
            assert_eq!(streamed, expected);
            if first == 0 && end == BLOCK {
                let area = source[..BLOCK]
                    .iter()
                    .map(|row| Triangle::new(row.triangle.positions, 0).area())
                    .sum::<f64>();
                assert_eq!(query.area().unwrap().to_bits(), area.to_bits());
            }
            for _ in 0..40 {
                let mut unit = || {
                    random ^= random << 13;
                    random ^= random >> 17;
                    random ^= random << 5;
                    random as f64 / u32::MAX as f64
                };
                let p = [unit() * 110., unit() * 12., unit() * 110.];
                let actual = query.nearest(p).unwrap();
                let mut expected = Hit::empty();
                for (i, t) in source[first..end].iter().enumerate() {
                    let points = Triangle::new(t.triangle.positions, 0).positions();
                    let w = closest(p, points);
                    let d = distance2(p, bary(points, w));
                    let rank = (first + i) as u64;
                    let order = (t.triangle.source, t.expanded_ordinal);
                    if d < expected.distance2
                        || (d == expected.distance2
                            && (order, rank) < (expected.order, expected.rank))
                    {
                        expected.rank = rank;
                        expected.bary = w;
                        expected.distance2 = d;
                        expected.order = order;
                    }
                }
                let disk = paged.nearest(p).unwrap();
                assert_eq!(disk.rank, expected.rank);
                assert_eq!(disk.distance2, expected.distance2);
                assert_eq!(actual.rank, expected.rank);
                assert!((actual.distance2 - expected.distance2).abs() < 1e-10);
                let bounded = nearest.source(&mut budgeted, p).unwrap();
                assert_eq!(bounded.rank, expected.rank);
                assert!((bounded.distance2 - expected.distance2).abs() < 1e-10);
                let t = query.triangle(actual).unwrap();
                let expected_triangle = source[actual.rank as usize];
                assert_eq!(t, expected_triangle);
                assert_eq!(t.corners, expected_triangle.corners);
                assert_eq!(t.flags, expected_triangle.flags);
                assert_eq!(t.material, expected_triangle.material);
                assert!(actual.bary.iter().all(|v| v.is_finite() && *v >= 0.));
            }
            assert_eq!(nearest.stats.exhausted, 0, "{:?}", nearest.stats);
        }
    });
    captured.close().unwrap();
}

/// The source index writes no scratch it has not admitted: under-admitted, its first write
/// is refused (a resource limit) rather than worked around.
#[test]
fn source_index_refuses_scratch_past_its_admission() {
    use super::{scratch::ScratchLedger, source_index::SourceIndex};
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &sheet());
    let captured = capture_hlod(&input, 256);
    let admit = |_: u64| Ok(());
    let ledger = ScratchLedger::new(&captured.scratch, captured.scratch.live_bytes(), &admit);
    let lease = ledger.admit(SourceIndex::COMPONENT, 4096).unwrap();
    let before = captured.scratch.live_bytes();
    let error = SourceIndex::build(&captured, &lease, &|| Ok(()))
        .err()
        .unwrap();
    assert_eq!(error.kind(), JobErrorKind::ResourceLimit, "{error}");
    assert!(captured.scratch.live_bytes() <= before + 4096);
    drop(lease);
    captured.close().unwrap();
}

/// The review's adversary (round 3 of #278): R distinct parallel oblique triangles whose
/// boxes all contain every query, while every nearest distance is positive. Exact search
/// tests every triangle per query, warm hints included (32 queries at R = 32,768 took
/// 1,048,607 `closest` calls). S2's budgeted search stays at O(B + depth) per query
/// whatever R, on the resident proxy path and on the paged source path, returns a finite
/// distance no smaller than the exact one (conservative for G) and counts its exhaustions.
#[test]
fn nearest_searches_are_bounded_on_oblique_adversaries() {
    use super::{
        error::{Nearest, NEAREST_STEPS},
        source_index::{Hit, Surface, Triangle, BLOCK, CLOSEST_CALLS},
    };
    let oblique = |r: u64| -> Vec<[[f32; 3]; 3]> {
        (0..r)
            .map(|i| {
                let d = i as f32 / 100_000.;
                [[3. + d, -1., -1.], [-1., 3. + d, -1.], [-1., -1., 3. + d]]
            })
            .collect()
    };
    let calls = |f: &mut dyn FnMut()| {
        CLOSEST_CALLS.with(|c| c.set(0));
        f();
        CLOSEST_CALLS.with(|c| c.get())
    };
    let queries: Vec<[f64; 3]> = (0..32).map(|j| [j as f64 / 1000., 0., 0.]).collect();
    let q = queries.len() as u64;
    // Resident surface (the decoded coarse tile of source-to-proxy samples).
    for r in [32_768u64, 131_072] {
        let surface = Surface::new(
            oblique(r)
                .into_iter()
                .enumerate()
                .map(|(i, t)| Triangle::new(t, i as u64))
                .collect(),
        )
        .unwrap();
        let key = super::store::TileKey {
            first: 0,
            end: u64::MAX,
            depth: 0,
            leaf_begin: 0,
            leaf_end: 0,
        };
        let mut exact = Vec::new();
        let exact_calls = calls(&mut || {
            let mut hint = None;
            for p in &queries {
                exact.push(surface.nearest_hint(*p, key, &mut hint));
            }
        });
        assert_eq!(exact_calls, q * r + q - 1, "the probe's Θ(Q·R)");
        let mut nearest = Nearest::new();
        let mut found: Vec<Hit> = Vec::new();
        let used = calls(&mut || {
            let mut hint = None;
            for p in &queries {
                found.push(nearest.surface(&surface, *p, &mut hint));
            }
        });
        // One hint test plus the budget per query (no cold seed after the first).
        assert!(used <= q * (NEAREST_STEPS + 1) + 64, "R={r}: {used} calls");
        assert_eq!(nearest.stats.searches, q);
        assert!(nearest.stats.exhausted > 0, "{:?}", nearest.stats);
        for (a, e) in found.iter().zip(&exact) {
            assert!(a.distance2.is_finite() && a.distance2 >= e.distance2);
        }
        eprintln!(
            "OBLIQUE resident R={r} Q={q}: exact {exact_calls} closest calls, bounded {used} \
             ({:?})",
            nearest.stats
        );
    }
    // Paged source index (the proxy-to-source samples and representatives).
    let r = 32_768u64;
    let mesh = Mesh {
        positions: oblique(r).into_iter().flatten().collect(),
        indices: (0..3 * r as u32).collect(),
        color: [0.5, 0.5, 0.5, 1.],
    };
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &[mesh]);
    let captured = capture_hlod(&input, 8192);
    let n = captured.triangles.len();
    assert_eq!(n, r);
    with_source_index(&captured, |index| {
        let key = super::store::TileKey {
            first: 0,
            end: n,
            depth: 0,
            leaf_begin: 0,
            leaf_end: 1,
        };
        let mut exact = Vec::new();
        let exact_calls = calls(&mut || {
            let mut query = index.query(&captured, key).unwrap();
            for p in &queries {
                exact.push(query.nearest(*p).unwrap());
            }
        });
        assert!(exact_calls >= q * r, "{exact_calls}");
        let mut nearest = Nearest::new();
        let mut found = Vec::new();
        let used = calls(&mut || {
            let mut query = index.query(&captured, key).unwrap();
            for p in &queries {
                found.push(nearest.source(&mut query, *p).unwrap());
            }
        });
        // Per query: the hint, the budget, and at most one cold seed's block.
        assert!(
            used <= q * (NEAREST_STEPS + 1) + BLOCK as u64,
            "{used} calls"
        );
        assert!(nearest.stats.exhausted > 0, "{:?}", nearest.stats);
        for (a, e) in found.iter().zip(&exact) {
            assert!(a.distance2.is_finite() && a.distance2 >= e.distance2);
        }
        eprintln!(
            "OBLIQUE paged R={r} Q={q}: exact {exact_calls} closest calls, bounded {used} ({:?})",
            nearest.stats
        );
    });
    captured.close().unwrap();
}

/// D1 omission: omitted cells hold no content, so S2 measures, samples and stores nothing
/// for them. At cap 12 every coarse tile of the sheet is omitted (nothing is measured); at
/// cap 30 some are published above omitted-free subtrees, each measured once, its G at
/// least every published descendant's, and delivery floors the content-less cells above.
#[test]
fn omitted_cells_are_not_measured_and_errors_stay_monotone() {
    use crate::mesh_large::delivery::{self, plan::LIMITS};
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &sheet());
    for cap in [12, 30] {
        // D11's ladder alone: border relief (A1) builds some of these cells.
        let dir = stage(
            &input,
            &work.path().join(format!("cap{cap}")),
            &Run {
                cap,
                mutation: Mutation::NoReliefNoRecovery,
                ..Run::default()
            },
        )
        .unwrap_or_else(|f| panic!("{}", f.error));
        let manifest: Value =
            serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
        let hlod = &manifest["hlod"];
        assert!(hlod["omittedProxies"].as_u64().unwrap() > 0, "{hlod}");
        let proxies = rows(&dir.join("proxies.jsonl"));
        assert_eq!(proxies.is_empty(), cap == 12, "{hlod}");
        let measurement = &hlod["errorMeasurement"];
        let measured: u64 = measurement["byDepth"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["tiles"].as_u64().unwrap())
            .sum();
        assert_eq!(measured, proxies.len() as u64, "one measurement per row");
        assert_eq!(hlod["tiles"].as_u64(), Some(measured));
        let searches: u64 = proxies
            .iter()
            .map(|r| r["nearestSearch"]["searches"].as_u64().unwrap())
            .sum();
        assert_eq!(searches > 0, cap == 30);
        assert_eq!(measurement["nearest"]["searches"].as_u64(), Some(searches));
        for row in &proxies {
            let g = row["geometricError"].as_f64().unwrap();
            let m = &row["measurement"];
            assert!(g >= 1.05 * m["sampledMax"].as_f64().unwrap());
            assert!(g >= row["childrenError"].as_f64().unwrap());
            // Published descendants (deeper, inside its source range) never exceed it.
            let (first, end) = (row["first"].as_u64().unwrap(), row["end"].as_u64().unwrap());
            for other in &proxies {
                let (f, e) = (
                    other["first"].as_u64().unwrap(),
                    other["end"].as_u64().unwrap(),
                );
                if other["depth"].as_u64() > row["depth"].as_u64() && first <= f && e <= end {
                    assert!(other["geometricError"].as_f64().unwrap() <= g);
                }
            }
        }
        let output = work.path().join(format!("cap{cap}.3tz"));
        let mut file = fs::File::create(&output).unwrap();
        delivery::publish_with_limits(
            &MeshTilesetRequest::new(&dir, &output),
            LIMITS,
            &mut file,
            work.path(),
        )
        .unwrap();
        drop(file);
        inspect(ValidationRequest::new(&output)).unwrap();
        let shape = refinement_shape(&output);
        assert_eq!(
            shape.empty_below_content + shape.error_inversions,
            0,
            "{shape:?}"
        );
        // The total alone cannot authorize omissions at other depths. Move one reported
        // omission while preserving the sum; the intact stage must now be refused.
        let mut damaged_manifest = manifest.clone();
        let counts = damaged_manifest["hlod"]["omittedByDepth"]
            .as_array_mut()
            .unwrap();
        let from = counts.iter().position(|v| v.as_u64().unwrap() > 0).unwrap();
        let to = (from + 1) % counts.len();
        counts[from] = json!(counts[from].as_u64().unwrap() - 1);
        counts[to] = json!(counts[to].as_u64().unwrap() + 1);
        fs::write(
            dir.join("manifest.json"),
            serde_json::to_vec(&damaged_manifest).unwrap(),
        )
        .unwrap();
        let output = work.path().join(format!("bad-omissions-{cap}.3tz"));
        let failure = mesh_leaves_to_3tz(
            MeshTilesetRequest::new(&dir, &output),
            &RunControl::default(),
        )
        .unwrap_err();
        assert!(
            failure.error.to_string().contains("omission counts differ"),
            "{}",
            failure.error
        );
        assert!(!output.exists());
    }
}

#[test]
fn delivery_refuses_understated_or_incomplete_surface_certificates_and_sampling() {
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &sheet());
    let dir = stage(
        &input,
        &work.path().join("stage"),
        &Run {
            leaf_triangles: 1024,
            cap: 1500,
            ..s2_run()
        },
    )
    .unwrap();
    let original = rows(&dir.join("proxies.jsonl"));
    for mutation in 0..16 {
        let mut damaged = original.clone();
        let row = damaged.last_mut().unwrap();
        match mutation {
            0 => row["geometricError"] = json!(0.),
            1 => row["measurement"]["sourceToProxy"]["area"]["samples"] = json!(1),
            2 => row["measurement"]["q"] = json!(12345.),
            3 => row["measurement"]["margin"] = json!(0.),
            4 => {
                row.as_object_mut().unwrap().remove("errorPolicy");
                row.as_object_mut().unwrap().remove("measurement");
            }
            6 => {
                row.as_object_mut().unwrap().remove("encodedDepth");
            }
            7 => row["encodedDepth"] = json!(31),
            8 => row["encodedDepth"] = json!(row["encodedDepth"].as_u64().unwrap() + 1),
            // Every row's share looks complete against an inflated depth schedule, but the
            // published rows (nothing omitted) do not cover it.
            9 => {
                for row in &mut damaged {
                    let m = &mut row["measurement"];
                    m["depthSourceTriangles"] =
                        json!(m["depthSourceTriangles"].as_u64().unwrap() * 1000);
                }
            }
            // S2 review r9: a missing whole depth (or the entire coarse stream) must
            // not silently become a frontier when the producer reported no omissions.
            10 => damaged.retain(|r| r["depth"].as_u64().unwrap() != 0),
            11 => damaged.clear(),
            12 => {
                row.as_object_mut().unwrap().remove("certificate");
            }
            13 => row["certificate"]["referenceTriangles"] = json!(1),
            14 => {
                row["certificate"]["toProxy"] = json!(row["geometricError"].as_f64().unwrap() + 1.)
            }
            15 => row["certificate"]["inherited"] = json!(1.),
            _ => {
                for row in damaged
                    .iter_mut()
                    .filter(|r| r["encodedDepth"].as_u64().unwrap() > 0)
                {
                    let m = &mut row["measurement"];
                    m["areaSamplesPerDirection"] = json!(2048);
                    m["sourceToProxy"]["area"]["samples"] = json!(2048);
                    m["proxyToSource"]["area"]["samples"] = json!(2048);
                    let maximum = m["sampledMax"].as_f64().unwrap();
                    let margin = maximum * 0.05;
                    m["margin"] = json!(margin);
                    row["geometricError"] =
                        json!(row["geometricError"].as_f64().unwrap().max(maximum * 1.05));
                }
            }
        };
        if mutation == 5 {
            let mut maximum = 0f64;
            for row in &mut damaged {
                maximum = maximum.max(row["geometricError"].as_f64().unwrap());
                row["geometricError"] = json!(maximum);
            }
        }
        let data = damaged
            .iter()
            .map(|r| format!("{}\n", serde_json::to_string(r).unwrap()))
            .collect::<String>();
        fs::write(dir.join("proxies.jsonl"), data).unwrap();
        let output = work.path().join(format!("bad-{mutation}.3tz"));
        let failure = mesh_leaves_to_3tz(
            MeshTilesetRequest::new(&dir, &output),
            &RunControl::default(),
        )
        .unwrap_err();
        let message = failure.error.to_string();
        match mutation {
            5 => assert!(message.contains("invalid S2 sample counts"), "{message}"),
            9 => assert!(message.contains("source triangles scheduled"), "{message}"),
            10 | 11 => assert!(message.contains("omission counts differ"), "{message}"),
            12..=15 => assert!(message.contains("decoded-surface certificate"), "{message}"),
            _ => {}
        }
        assert!(!output.exists());
    }
}

/// Review regression (S3 donor choice): two parallel sheets 0.01 m apart baked at 0.1 m
/// spacing, points alternating between them. Every point takes its own sheet's nearest
/// triangle, and the resident local surface returns exactly S2's paged search hits.
#[test]
fn bake_donors_are_exact_across_close_parallel_sheets() {
    use super::bake::{resolve, Queries, Searcher};
    use super::source_index::SourceIndex;
    use crate::mesh_large::{
        config::{Profile, TreeConfig},
        full,
    };
    let work = tempfile::tempdir().unwrap();
    let flat = |_: f32, _: f32| 0.;
    let lifted = |_: f32, _: f32| 0.01;
    let sheets = vec![
        grid((10, 10), (0., 1.), (0., 1.), &flat, [0.9, 0.1, 0.1, 1.]),
        grid((10, 10), (0., 1.), (0., 1.), &lifted, [0.1, 0.1, 0.9, 1.]),
    ];
    let input = write_gltf(&work.path().join("src"), &sheets);
    let mut config = TreeConfig::new(Profile::Balanced).with_leaf_triangles(256);
    config.jobs = crate::mesh_large::config::Jobs::Fixed(NonZeroUsize::new(1).unwrap());
    let captured = full::capture(&input, &config, &mut || Ok(())).unwrap();
    let key = super::store::TileKey {
        first: 0,
        end: captured.scan.triangles,
        depth: 0,
        leaf_begin: 0,
        leaf_end: 1,
    };
    let mut points = Vec::new();
    for row in 0..10 {
        for col in 0..10 {
            let (x, z) = (0.05 + 0.1 * col as f32, 0.05 + 0.1 * row as f32);
            let y = if (row + col) % 2 == 0 { 0. } else { 0.01 };
            points.push([x, y, z]);
        }
    }
    let run = |index: &SourceIndex, local: bool| {
        let mut query = index.query(&captured, key).unwrap();
        let mut searcher = if local {
            Searcher::new(&mut query).unwrap()
        } else {
            Searcher::paged(&mut query)
        };
        let mut q = [Queries::new(0, points.clone(), false)];
        resolve(&mut searcher, &mut q, &|| Ok(())).unwrap();
        let [q] = q;
        q.hits
    };
    let (paged, local) =
        with_source_index(&captured, |index| (run(index, false), run(index, true)));
    for (i, (a, b)) in paged.iter().zip(&local).enumerate() {
        assert_eq!(
            (a.rank, a.material, a.d2.to_bits(), a.uv),
            (b.rank, b.material, b.d2.to_bits(), b.uv),
            "point {i}"
        );
        let on_b = points[i][1] > 0.;
        assert_eq!(
            b.material,
            u32::from(on_b),
            "point {i} took the other sheet's donor"
        );
        assert!(b.d2 < 1e-12, "point {i} lies on its donor");
    }
}

/// Review round 3 probe 3: 32,768 distinct oblique parallel triangles whose boxes all
/// contain every query (exact search is Θ(R) per query, warm hints included). The bake's
/// budgeted best-first search stays within its fixed per-texel budget, deterministically.
#[test]
fn donor_search_is_bounded_on_oblique_adversaries() {
    use super::source_index::{Budget, Frontier, Hit, Surface, Triangle};
    let r = 32_768u64;
    let triangles: Vec<Triangle> = (0..r)
        .map(|i| {
            let d = i as f32 / 100_000.;
            Triangle::new(
                [[3. + d, -1., -1.], [-1., 3. + d, -1.], [-1., -1., 3. + d]],
                i,
            )
        })
        .collect();
    let surface = Surface::new(triangles).unwrap();
    let key = super::store::TileKey {
        first: 0,
        end: r,
        depth: 0,
        leaf_begin: 0,
        leaf_end: 1,
    };
    let budget_steps = 256;
    let mut frontier = Frontier::new();
    let run = |frontier: &mut Frontier| {
        let mut hint = None;
        (0..32)
            .map(|j| {
                let mut budget = Budget::new(budget_steps);
                let hit: Hit = surface.nearest_budget_hint(
                    [j as f64 / 1000., 0., 0.],
                    key,
                    &mut hint,
                    &mut budget,
                    frontier,
                );
                // The budget, plus a cold search's greedy seed (depth + one leaf).
                assert!(
                    budget.steps <= budget_steps + 64,
                    "query {j}: {} steps",
                    budget.steps
                );
                assert!(hit.distance2.is_finite());
                (hit.rank, budget.exhausted)
            })
            .collect::<Vec<_>>()
    };
    let first = run(&mut frontier);
    assert!(
        first.iter().all(|q| q.1),
        "the adversary exhausts the budget"
    );
    assert_eq!(first, run(&mut frontier), "deterministic");
}

/// Review round 4 defect 2: a cold search (no candidate yet) whose budget runs out before
/// it reaches any triangle (here B = 2 against a paged hierarchy many levels deep; the
/// review's adversary was 4,096 overlapping 256-triangle blocks against B = 4096) still
/// returns a finite donor: its greedy seed. Budgets bound improvement, never existence;
/// seeded and exhausted searches are counted, and an ample budget stays exact.
#[test]
fn cold_donor_search_always_has_a_finite_witness() {
    use super::source_index::{Budget, Frontier, Hit, Surface, Triangle};
    use crate::mesh_large::{
        config::{Profile, TreeConfig},
        full,
    };
    let work = tempfile::tempdir().unwrap();
    let wave = |x: f32, z: f32| 0.05 * (7. * x).sin() * (5. * z).cos();
    let input = write_gltf(
        &work.path().join("src"),
        &[grid(
            (64, 64),
            (0., 1.),
            (0., 1.),
            &wave,
            [0.5, 0.5, 0.5, 1.],
        )],
    );
    let mut config = TreeConfig::new(Profile::Balanced).with_leaf_triangles(256);
    config.jobs = crate::mesh_large::config::Jobs::Fixed(NonZeroUsize::new(1).unwrap());
    let captured = full::capture(&input, &config, &mut || Ok(())).unwrap();
    let key = super::store::TileKey {
        first: 0,
        end: captured.scan.triangles,
        depth: 0,
        leaf_begin: 0,
        leaf_end: 1,
    };
    with_source_index(&captured, |index| {
        cold_witness_checks(index, &captured, key)
    });
    // The resident surface: a budget of one step still yields the seed.
    let r = 4096u64;
    let triangles: Vec<Triangle> = (0..r)
        .map(|i| {
            let d = i as f32 / 100_000.;
            Triangle::new(
                [[3. + d, -1., -1.], [-1., 3. + d, -1.], [-1., -1., 3. + d]],
                i,
            )
        })
        .collect();
    let surface = Surface::new(triangles).unwrap();
    let key = super::store::TileKey {
        first: 0,
        end: r,
        depth: 0,
        leaf_begin: 0,
        leaf_end: 1,
    };
    let mut budget = Budget::new(1);
    let hit: Hit = surface.nearest_budget_hint(
        [0.5, 0., 0.],
        key,
        &mut None,
        &mut budget,
        &mut Frontier::new(),
    );
    assert!(hit.distance2.is_finite());
    assert!(budget.seeded && budget.exhausted);
}

fn cold_witness_checks(
    index: &super::source_index::SourceIndex,
    captured: &crate::mesh_large::full::FullCaptured,
    key: super::store::TileKey,
) {
    use super::bake::Searcher;
    let points: Vec<[f64; 3]> = (0..16)
        .map(|i| [0.03 + 0.06 * i as f64, 0.2, 0.97 - 0.05 * i as f64])
        .collect();
    for p in &points {
        let exact = index.query(captured, key).unwrap().nearest(*p).unwrap();
        let cold = |steps: u64| {
            let mut query = index.query(captured, key).unwrap();
            let mut searcher = Searcher::paged_with_budget(&mut query, steps);
            let hit = searcher.search(*p).unwrap();
            (hit, searcher.exhausted, searcher.seeded)
        };
        let (starved, exhausted, seeded) = cold(2);
        assert!(starved.distance2.is_finite(), "{p:?}: no finite witness");
        assert_eq!((exhausted, seeded), (1, 1));
        assert!(starved.distance2 >= exact.distance2);
        let again = cold(2).0;
        assert_eq!(
            (again.rank, again.distance2.to_bits()),
            (starved.rank, starved.distance2.to_bits()),
            "deterministic"
        );
        let (ample, exhausted, seeded) = cold(1 << 20);
        assert_eq!(
            (ample.rank, ample.distance2.to_bits()),
            (exact.rank, exact.distance2.to_bits())
        );
        assert_eq!((exhausted, seeded), (0, 1));
    }
}

/// Evidence lane, not CI: S2's cost on the adversarial chords input (every box overlaps
/// almost every query) at production settings (8,192-triangle leaves and cap, one job),
/// for each budget in `RT_HLOD_EVIDENCE_STEPS` (comma-separated, default `4096,1024,256`)
/// and both schedules. Writes `chords-s2.json` under `RT_HLOD_EVIDENCE_DIR`: S2 CPU,
/// searches, steps and exhaustions by encoded depth, and G by depth.
#[test]
#[ignore = "evidence lane: needs RT_HLOD_EVIDENCE_DIR"]
fn evidence_chords_s2_cost() {
    let out = PathBuf::from(std::env::var("RT_HLOD_EVIDENCE_DIR").unwrap());
    fs::create_dir_all(&out).unwrap();
    let input = chords_input(&out.join("src"));
    let budgets: Vec<u64> = std::env::var("RT_HLOD_EVIDENCE_STEPS")
        .unwrap_or_else(|_| "4096,1024,256".into())
        .split(',')
        .map(|b| b.parse().unwrap())
        .collect();
    let mut records = Vec::new();
    for (label, sampling) in [
        ("production", Schedule::PRODUCTION),
        ("test", TEST_SAMPLING),
    ] {
        for &steps in &budgets {
            let output = out.join(format!("chords-{label}-{steps}.3tz"));
            let started = std::time::Instant::now();
            let result = crate::mesh_large::mesh_to_tileset(
                TilerRequest::new(&input, &output)
                    .with_jobs(TilerJobs::Maximum(NonZeroUsize::new(1).unwrap()))
                    .with_test_leaf_triangles(crate::mesh_large::config::CONSUMER_TABLE_ROWS)
                    .with_hlod_settings(Settings {
                        nearest_steps: steps,
                        sampling,
                        ..Settings::default()
                    }),
                &RunControl::default(),
            )
            .unwrap_or_else(|f| panic!("{}", f.error));
            let wall = started.elapsed().as_secs_f64();
            let h = result.diagnostics.hlod;
            let m = &h.error_measurement;
            let depths: Vec<Value> = m
                .by_depth
                .iter()
                .enumerate()
                .filter(|(_, d)| d.tiles > 0)
                .map(|(i, d)| {
                    json!({
                        "encodedDepth": i, "tiles": d.tiles, "g": d.geometric_error,
                        "sampledMax": d.sampled_max,
                        "s2CpuSeconds": h.error_cpu_by_depth.get(i).copied().unwrap_or(0.),
                        "searches": d.nearest.searches, "steps": d.nearest.steps,
                        "exhausted": d.nearest.exhausted, "maxSteps": d.nearest.max_steps,
                        "sourceAreaSamples": d.source_area_samples,
                        "sourceControls": d.source_controls, "proxyControls": d.proxy_controls,
                    })
                })
                .collect();
            let record = json!({
                "schedule": label, "nearestSteps": steps, "wallSeconds": wall,
                "stageCpuSeconds": h.cpu_seconds, "s2CpuSeconds": h.error_cpu_seconds,
                "s2Cpu": h.error_cpu, "nearest": m.nearest, "byDepth": depths,
            });
            eprintln!("CHORDS-S2 {record}");
            records.push(record);
            fs::remove_file(&output).ok();
        }
    }
    fs::write(
        out.join("chords-s2.json"),
        serde_json::to_vec_pretty(&records).unwrap(),
    )
    .unwrap();
}

/// S2's whole measurement (representatives, both directed passes and their controls) on
/// an adversarial source through the real stage, at production's nearest budget: every
/// search stays within its budget plus one seed, some exhaust, and G still covers the
/// sampled error and the children's.
#[test]
fn s2_measurement_is_bounded_on_an_oblique_source() {
    use super::{error::NEAREST_STEPS, source_index::BLOCK};
    let r = 1024u32;
    let mesh = Mesh {
        positions: (0..r)
            .flat_map(|i| {
                let d = i as f32 / 10_000.;
                [[3. + d, -1., -1.], [-1., 3. + d, -1.], [-1., -1., 3. + d]]
            })
            .collect(),
        indices: (0..3 * r).collect(),
        color: [0.5, 0.5, 0.5, 1.],
    };
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &[mesh]);
    let dir = stage(
        &input,
        &work.path().join("oblique"),
        // Disjoint triangles do not simplify: a cap above the whole source keeps parents.
        &Run {
            cap: 2048,
            nearest_steps: NEAREST_STEPS,
            ..Run::default()
        },
    )
    .unwrap_or_else(|f| panic!("{}", f.error));
    let proxies = rows(&dir.join("proxies.jsonl"));
    assert!(!proxies.is_empty());
    let bound = NEAREST_STEPS + BLOCK as u64 + 64;
    let mut exhausted = 0;
    for row in &proxies {
        let s = &row["nearestSearch"];
        let (searches, steps) = (
            s["searches"].as_u64().unwrap(),
            s["steps"].as_u64().unwrap(),
        );
        assert!(s["maxSteps"].as_u64().unwrap() <= bound, "{s}");
        assert!(steps <= searches * bound, "{s}");
        exhausted += s["exhausted"].as_u64().unwrap();
        let g = row["geometricError"].as_f64().unwrap();
        assert!(g >= 1.05 * row["measurement"]["sampledMax"].as_f64().unwrap());
        assert!(g >= row["childrenError"].as_f64().unwrap());
    }
    assert!(exhausted > 0, "the adversary exhausts some searches");
}

/// Inject a memory-backed volume instead of allocating a large tmpfs. Both memory
/// exhaustion and free-space exhaustion must refuse before any HLOD/audit write.
#[test]
fn tmpfs_exhaustion_is_admitted_before_border_or_frontier_writes() {
    use crate::{
        mesh_large::{
            config::{Jobs, TreeConfig},
            resources::MemoryBudget,
        },
        spill::{FileIo, Scratch, Volume},
    };
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &sheet());
    let mut captured = capture_hlod(&input, 256);
    let mut config = TreeConfig::new(Profile::Balanced).with_leaf_triangles(256);
    config.jobs = Jobs::Fixed(NonZeroUsize::new(1).unwrap());
    let settings = test_settings(300);
    let generous = MemoryBudget::resolve(Some(8 << 30)).unwrap();
    let disk_min = super::plan(&captured, &config, &generous, &settings, None)
        .unwrap()
        .minimum_bytes;
    let need = super::memory_backed_need(&captured, &config, settings.cap, false).unwrap();
    let volume = |available_bytes| Volume {
        available_bytes,
        memory_backed: true,
        classification: crate::spill::Classification::Detected,
        mount_by_prefix: false,
        allocation_unit_bytes: 4096,
    };
    let empty = work.path().join("tmpfs");
    fs::create_dir(&empty).unwrap();
    assert!(
        Scratch::create_with(Some(&empty), need, std::sync::Arc::new(FileIo), |_| Ok(
            volume(need - 1)
        ))
        .is_err()
    );
    assert_eq!(fs::read_dir(&empty).unwrap().count(), 0);
    let ram = Scratch::create_with(Some(&empty), 0, std::sync::Arc::new(FileIo), |_| {
        Ok(volume(u64::MAX))
    })
    .unwrap();
    let _disk = std::mem::replace(&mut captured.scratch, ram);
    assert!(captured.scratch.memory_backed());
    let bytes_before = captured.scratch.live_bytes();
    // The capture's original scratch may itself be tmpfs on this host.
    let exact = disk_min + if _disk.memory_backed() { 0 } else { need };
    let denied = super::plan(
        &captured,
        &config,
        &MemoryBudget::resolve(Some(exact - 1)).unwrap(),
        &settings,
        None,
    )
    .unwrap_err();
    assert_eq!(denied.kind(), JobErrorKind::ResourceLimit);
    assert!(denied.to_string().contains("memory-backed scratch"));
    let allowed = super::plan(
        &captured,
        &config,
        &MemoryBudget::resolve(Some(exact)).unwrap(),
        &settings,
        None,
    )
    .unwrap();
    assert_eq!(allowed.minimum_bytes, exact);
    assert_eq!(captured.scratch.live_bytes(), bytes_before);
}

/// The review's three contraction controls: inspect delivered directed incidences before
/// the separately maintained validator's original-point rule. A bit mask cannot see folds.
#[test]
fn contracted_borders_do_not_fold_collinear_book_or_sheet_surfaces() {
    for (name, source, profile) in [
        ("collinear", collinear(), LeafProfile::Balanced),
        ("book", book(), LeafProfile::Balanced),
        ("sheet", sheet(), LeafProfile::Lossless),
    ] {
        let work = tempfile::tempdir().unwrap();
        let input = write_gltf(&work.path().join("src"), &source);
        let dir = stage(
            &input,
            &work.path().join("hlod"),
            &Run {
                profile,
                ..production_nearest_run()
            },
        )
        .unwrap();
        assert!(omission_receipt(name, &dir), "{name}: omitted coverage");
        let census = census(&dir);
        assert_directed_census(name, &census, Run::default().cap);
        let mut errors = BTreeMap::<u64, f64>::new();
        for row in rows(&dir.join("proxies.jsonl")) {
            let g = row["geometricError"].as_f64().unwrap();
            // Quality follows logical publication depth. A reused single-child
            // payload may retain a deeper encoded depth for its S2 schedule.
            let depth = row["depth"].as_u64().unwrap();
            let maximum = errors.entry(depth).or_default();
            *maximum = maximum.max(g);
        }
        eprintln!("R1 {name} G: {errors:?}");
        // CPU work compares the complete archive and producer facts with the frozen
        // source. This optional evidence capture does not change the staged geometry.
        if let Some(root) = std::env::var_os("RT_HLOD_FIXTURE_IDENTITY_DIR") {
            use sha2::{Digest, Sha256};
            let evidence = Path::new(&root).join(name);
            fs::create_dir(&evidence).unwrap();
            mesh_leaves_to_3tz(
                MeshTilesetRequest::new(&dir, evidence.join("out.3tz")),
                &RunControl::default(),
            )
            .unwrap();
            let hashes: BTreeMap<_, _> = published(&dir)
                .into_iter()
                .map(|(name, bytes)| (name, format!("{:x}", Sha256::digest(bytes))))
                .collect();
            fs::write(
                evidence.join("published.json"),
                serde_json::to_vec(&hashes).unwrap(),
            )
            .unwrap();
            fs::write(
                evidence.join("audit.json"),
                serde_json::to_vec(&audit_semantics(&dir)).unwrap(),
            )
            .unwrap();
        }
        if name == "collinear" {
            for (d, baseline) in [5.26, 4.78, 3.45, 2.06].into_iter().enumerate() {
                assert!(
                    errors.get(&(d as u64)).is_some_and(|g| *g <= baseline),
                    "{errors:?}"
                );
            }
        }
    }
}

/// These controls are independently filterable: legacy S5 archive validation must not
/// prevent the production-nearest omission and directed-incidence assertions from running.
fn d11_coverage_control(name: &str, source: &[Mesh], scale: f32) {
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf_scaled(
        &work.path().join("src"),
        source,
        &vec![[scale; 3]; source.len()],
    );
    let run = production_nearest_run();
    let dir = stage(&input, &work.path().join("hlod"), &run).unwrap();
    assert!(omission_receipt(name, &dir), "{name}: omitted coverage");
    assert_directed_census(name, &census(&dir), run.cap);
}

#[test]
fn d11_back_to_back_has_zero_omissions_and_no_folds() {
    d11_coverage_control("back-to-back x1", &back_to_back(), 1.);
}

#[test]
fn d11_back_to_back_scaled_40_has_zero_omissions_and_no_folds() {
    d11_coverage_control("back-to-back x40", &back_to_back(), 40.);
}

#[test]
fn d11_t_junction_has_zero_omissions_and_no_folds() {
    d11_coverage_control("t-junction x1", &t_junction(), 1.);
}

#[test]
fn d11_book_scaled_40_has_zero_omissions_and_no_folds() {
    d11_coverage_control("book x40", &book(), 40.);
}

fn reversed(mut m: Mesh) -> Mesh {
    for t in m.indices.chunks_mut(3) {
        t.swap(1, 2);
    }
    m
}

/// Review r3 fixtures. Spiky bumps a few cells inside the open boundaries z = 0 and
/// x = 100: local peaks behind a boundary that simplification retreats.
fn spiky(x: f32, z: f32) -> f32 {
    spikes(bump(x, z), x, z)
}

/// The spikes alone, added to `y`.
fn spikes(mut y: f32, x: f32, z: f32) -> f32 {
    for k in 0..9 {
        let x0 = 5. + 11. * k as f32;
        let (u, v) = ((x - x0) / 1.5, (z - 3.) / 1.5);
        y += 1.5 / (1. + u * u + v * v);
        let (u, v) = ((x - 97.) / 1.5, (z - x0) / 1.5);
        y += 1.5 / (1. + u * u + v * v);
    }
    y
}

/// A fine sheet whose outer rows are a sawtooth, so simplification moves its boundary.
fn jagged_sheet() -> Vec<Mesh> {
    let mut m = grid(
        (80, 80),
        (0., 100.),
        (0., 100.),
        &spiky,
        [0.6, 0.5, 0.4, 1.],
    );
    let mut keep = Vec::new();
    for (q, t) in m.indices.chunks(6).enumerate() {
        let (i, j) = (q / 80, q % 80);
        if !(j < 2 && (i % 3 != 0) || i >= 78 && (j % 4 == 1)) {
            keep.extend_from_slice(t);
        }
    }
    m.indices = keep;
    vec![m]
}

/// Many one- and two-cell holes, several next to the cell lattice.
fn holey_cell(i: usize, j: usize) -> bool {
    (i % 7 == 3 && j % 9 == 4)
        || (i == 30 && j.is_multiple_of(5))
        || (i % 11 == 5 && j % 13 == 6 && j > 0)
}

/// A 60×120 sheet at height `y` whose `hole` quads are holes: the whole 1.67×0.83 m quad,
/// or with `width` a centred `width`-square hole ringed by eight triangles.
fn holey(
    y: &dyn Fn(f32, f32) -> f32,
    hole: &dyn Fn(usize, usize) -> bool,
    width: Option<f32>,
) -> Vec<Mesh> {
    let mut m = grid((60, 120), (0., 100.), (0., 100.), y, [0.6, 0.5, 0.4, 1.]);
    let quads: Vec<[u32; 6]> = m.indices.chunks(6).map(|t| t.try_into().unwrap()).collect();
    let mut keep = Vec::new();
    for (q, t) in quads.into_iter().enumerate() {
        if !hole(q / 120, q % 120) {
            keep.extend(t);
            continue;
        }
        let Some(w) = width else { continue };
        // Corners in the grid's winding order, and the hole's in the same order.
        let [a, b, d, _, _, c] = t;
        let (p, r) = (m.positions[a as usize], m.positions[c as usize]);
        let n = m.positions.len() as u32;
        for (u, v) in [(-1., -1.), (-1., 1.), (1., 1.), (1., -1.)] {
            let x = (p[0] + r[0]) / 2. + u * w / 2.;
            let z = (p[2] + r[2]) / 2. + v * w / 2.;
            m.positions.push([x, y(x, z), z]);
        }
        let outer = [a, b, c, d];
        for k in 0..4 {
            let (inner, next) = (n + k as u32, n + (k as u32 + 1) % 4);
            keep.extend([outer[k], outer[(k + 1) % 4], next, outer[k], next, inner]);
        }
    }
    m.indices = keep;
    vec![m]
}

/// Back-to-back plates with different tessellations, 0.1 mm apart.
fn back_to_back_mismatched() -> Vec<Mesh> {
    let top = grid(
        (37, 71),
        (0., 100.),
        (0., 100.),
        &|x, z| bump(x, z) + 1e-4,
        [0.6, 0.5, 0.4, 1.],
    );
    let bottom = reversed(grid(
        (40, 80),
        (0., 100.),
        (0., 100.),
        &bump,
        [0.3, 0.6, 0.3, 1.],
    ));
    vec![top, bottom]
}

/// Three stacked sheets 1 mm apart, the middle one reversed.
fn triple_stack() -> Vec<Mesh> {
    let a = grid((40, 80), (0., 100.), (0., 100.), &bump, [0.6, 0.5, 0.4, 1.]);
    let b = reversed(grid(
        (40, 80),
        (0., 100.),
        (0., 100.),
        &|x, z| bump(x, z) + 1e-3,
        [0.3, 0.6, 0.3, 1.],
    ));
    let c = grid(
        (40, 80),
        (0., 100.),
        (0., 100.),
        &|x, z| bump(x, z) + 2e-3,
        [0.3, 0.3, 0.6, 1.],
    );
    vec![a, b, c]
}

/// Four sheets on one spine: the book plus a downward page.
fn fin() -> Vec<Mesh> {
    let mut out = book();
    let mut page = grid(
        (20, 50),
        (-40., 0.),
        (0., 100.),
        &|_, _| 0.,
        [0.5, 0.6, 0.5, 1.],
    );
    for p in &mut page.positions {
        *p = [50., p[0], p[2]];
    }
    out.push(page);
    out
}

/// A closed cube surface, one outward primitive per face, side 100.
fn closed_box() -> Vec<Mesh> {
    let n = 24;
    let mut out = Vec::new();
    for face in 0..6 {
        let mut g = grid(
            (n, n),
            (0., 100.),
            (0., 100.),
            &|_, _| 0.,
            [0.2 + 0.1 * face as f64, 0.5, 0.5, 1.],
        );
        for p in &mut g.positions {
            let (u, v) = (p[0], p[2]);
            *p = match face {
                0 => [u, 0., v],
                1 => [u, 100., v],
                2 => [u, v, 0.],
                3 => [u, v, 100.],
                4 => [0., u, v],
                _ => [100., u, v],
            };
        }
        if matches!(face, 1 | 2 | 4) {
            g = reversed(g);
        }
        out.push(g);
    }
    out
}

/// About 50 holes per depth-1 cell cannot all stay open under the 300 cap (Euler:
/// V - 2 + 2h > cap), and closing one loses at least its inradius (0.42 m) against the
/// source on any domain, far above E (0.049 m at depth 1): every strategy before the last
/// resort fails there (two of the four depth-1 cells at x1, all four at x3, and the root).
/// D1/D11 amendment A2 builds them instead of omitting: the contract fits, so the last
/// resort's clustering closes holes within its measured G, declared. Zero omissions at
/// every scale, with the census, validator and refinement shape intact; x40 rounds every
/// coordinate, which changes which strategy fits a marginal cell, not the outcome.
#[test]
fn d11_holey_sheet_builds_every_cell_with_the_last_resort() {
    for scale in [1., 32., 0.25, 40.] {
        let name = format!("holey x{scale}");
        let work = tempfile::tempdir().unwrap();
        let input = write_gltf_scaled(
            &work.path().join("src"),
            &holey(&spiky, &holey_cell, None),
            &[[scale; 3]],
        );
        let run = production_nearest_run();
        let dir = stage(&input, &work.path().join("hlod"), &run).unwrap();
        assert!(omission_receipt(&name, &dir), "{name}");
        let c = census(&dir);
        assert!(c.last_resort_tiles > 0, "{name}: {c:?}");
        assert!(c.retried_tiles > 0, "{name}: {c:?}");
        assert_directed_census(&name, &c, run.cap);
        published_and_valid(&name, &dir, work.path());
    }
}

/// Publish a staged HLOD, validate it with the HLOD profile, and require no content-less
/// tile below content and no error inversion.
fn published_and_valid(name: &str, dir: &Path, work: &Path) {
    use crate::{mesh_large::delivery, validate::ExpectedProfile};
    let output = work.join("published.3tz");
    let mut file = fs::File::create(&output).unwrap();
    delivery::publish_with_limits(
        &MeshTilesetRequest::new(dir, &output),
        delivery::plan::LIMITS,
        &mut file,
        work,
    )
    .unwrap();
    drop(file);
    let plain =
        inspect(ValidationRequest::new(&output).expect_profile(ExpectedProfile::Hlod)).unwrap();
    // The opt-in self-intersection census (#420) reports and changes nothing else.
    let counted = inspect(
        ValidationRequest::new(&output)
            .expect_profile(ExpectedProfile::Hlod)
            .coarse_crossings(),
    )
    .unwrap();
    let census = |r: &crate::validate::ValidationReport| r.interface_census.clone().unwrap();
    let (mut with, without) = (census(&counted), census(&plain));
    assert!(without.coarse_crossings.is_none(), "{name}");
    let crossings = with.coarse_crossings.take().unwrap();
    assert_eq!(crossings.incomplete_tiles, 0, "{name}: {crossings:?}");
    assert_eq!(with, without, "{name}");
    assert_eq!(
        (counted.ok, &counted.warnings, &counted.checks),
        (plain.ok, &plain.warnings, &plain.checks),
        "{name}"
    );
    let shape = refinement_shape(&output);
    assert_eq!(
        shape.empty_below_content + shape.error_inversions,
        0,
        "{name}: {shape:?}"
    );
}

/// The positive control for the local closure domain: the holey layout as 2 cm holes on
/// a tilted plane, in a central block at least 20 m from the same spikes. The cap does not
/// force closures here (keeping every hole also fits, which is all a whole-component
/// closure domain admits), so this proves closures are admitted, not needed: each loses
/// about 1 cm on its own hole's domain, inside E at every coarse depth, although the
/// spikes keep the rest of the cell far above E. Zero omissions and no folds at every
/// scale. A power-of-two scale is exact in f32 and reproduces the x1 proposals (21
/// closures); x40 rounds every coordinate, and meshopt then breaks ties differently (4
/// closures, as at x3 and x10).
#[test]
fn d11_pinhole_sheet_admits_local_closures_with_zero_omissions_and_no_folds() {
    let pinholes = holey(
        &|x, z| spikes(0.01 * x, x, z),
        &|i, j| holey_cell(i, j) && (20..=40).contains(&i) && (42..=78).contains(&j),
        Some(0.02),
    );
    let mut closures = Vec::new();
    for scale in [1., 40., 0.25] {
        let name = format!("pinhole x{scale}");
        let work = tempfile::tempdir().unwrap();
        let input = write_gltf_scaled(&work.path().join("src"), &pinholes, &[[scale; 3]]);
        let run = production_nearest_run();
        let dir = stage(&input, &work.path().join("hlod"), &run).unwrap();
        assert!(omission_receipt(&name, &dir), "{name}: omitted coverage");
        assert_directed_census(&name, &census(&dir), run.cap);
        let manifest: Value =
            serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
        let closed: u64 = manifest["hlod"]["bordersByDepth"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["topology"]["closedHoles"].as_u64().unwrap())
            .sum();
        eprintln!("PINHOLE {name}: {closed} closed holes");
        assert!(closed > 0, "{name}: no closure was admitted");
        closures.push(closed);
    }
    assert_eq!(
        closures[0], closures[2],
        "x0.25 is an exact rescaling of x1"
    );
}

#[test]
fn d11_back_to_back_mismatched_has_zero_omissions_and_no_folds() {
    for scale in [1., 40., 0.25] {
        d11_coverage_control(
            &format!("back-to-back mismatched x{scale}"),
            &back_to_back_mismatched(),
            scale,
        );
    }
}

/// Review r2's exact seven fixtures and four node scales, plus review r3's further
/// fixtures at three scales. Always production nearest; set
/// RT_HLOD_OMISSION_FULL_SAMPLING=1 for production area sampling as well.
#[test]
fn omission_breadth_production_nearest() {
    let mut run = production_nearest_run();
    match std::env::var_os("RT_HLOD_OMISSION_FULL_SAMPLING") {
        None => {}
        Some(value) if value == "1" => run.sampling = Schedule::PRODUCTION,
        Some(_) => panic!("RT_HLOD_OMISSION_FULL_SAMPLING must be unset or 1"),
    }
    eprintln!(
        "OMISSION settings: nearest_steps={} sampling={:?}",
        run.nearest_steps, run.sampling
    );
    type Fixture = (&'static str, fn() -> Vec<Mesh>);
    let fixtures: [Fixture; 7] = [
        ("sheet", sheet),
        ("book", book),
        ("collinear", collinear),
        ("back-to-back", back_to_back),
        ("thin islands", thin_islands),
        ("cluster", cluster),
        ("t-junction", t_junction),
    ];
    let review_r3: [Fixture; 5] = [
        ("jagged", jagged_sheet),
        ("back-to-back mismatched", back_to_back_mismatched),
        ("triple-stack", triple_stack),
        ("fin", fin),
        ("box", closed_box),
    ];
    let cases = [1f32, 4., 40., 0.25]
        .into_iter()
        .flat_map(|scale| fixtures.map(|f| (f, scale)))
        .chain(
            [1f32, 40., 0.25]
                .into_iter()
                .flat_map(|scale| review_r3.map(|f| (f, scale))),
        );
    let mut failures = Vec::new();
    let mut checked = 0;
    for ((name, fixture), scale) in cases {
        let name = format!("{name} x{scale}");
        let work = tempfile::tempdir().unwrap();
        let source = fixture();
        let input = write_gltf_scaled(
            &work.path().join("src"),
            &source,
            &vec![[scale; 3]; source.len()],
        );
        match stage(&input, &work.path().join("hlod"), &run) {
            Ok(dir) => {
                if !omission_receipt(&name, &dir) {
                    failures.push(name);
                }
            }
            Err(error) => {
                eprintln!("OMISSION {name}: stage failed {error:?}");
                failures.push(name);
            }
        }
        checked += 1;
    }
    eprintln!(
        "OMISSION summary: checked={checked} failed={}",
        failures.len()
    );
    assert_eq!(checked, 43);
    assert!(failures.is_empty(), "coverage failures: {failures:?}");
}

#[test]
fn contraction_output_is_identical_across_jobs_and_budgets() {
    for (name, source) in [("collinear", collinear()), ("book", book())] {
        eprintln!("CONTRACTION DETERMINISM {name}");
        assert_output_identity(&source, super::error::NEAREST_STEPS, true);
    }
}

/// A vertical planar quad grid from `origin` along `along` (`bays` columns) and `floors`
/// rows of `floor` metres: the synthetic city's wall panels.
fn wall(origin: [f32; 3], along: [f32; 2], bays: usize, floors: usize, floor: f32) -> Mesh {
    let mut m = Mesh {
        positions: vec![],
        indices: vec![],
        color: [0.7, 0.6, 0.5, 1.],
    };
    for i in 0..=bays {
        for j in 0..=floors {
            let u = i as f32 / bays as f32;
            m.positions.push([
                origin[0] + u * along[0],
                origin[1] + j as f32 * floor,
                origin[2] + u * along[1],
            ]);
        }
    }
    let w = floors + 1;
    for i in 0..bays {
        for j in 0..floors {
            let v = |a: usize, c: usize| (a * w + c) as u32;
            m.indices.extend([
                v(i, j),
                v(i + 1, j),
                v(i, j + 1),
                v(i + 1, j),
                v(i + 1, j + 1),
                v(i, j + 1),
            ]);
        }
    }
    m
}

/// Six rotated planar wall grids (the synthetic city's panels) cut by the octree planes
/// into staircase borders whose collinear runs S1b contracts. Where a run vertex's face
/// has its two other corners on the border, moving it leaves a face of interface points
/// only, which the proposal guard refuses: before face retention and endpoint choice this
/// omitted three cells with `contraction_stalled`. Contraction still runs elsewhere.
#[test]
fn staircase_walls_contract_their_borders_without_omission() {
    // Rational rotation (IEEE + - * / only): tan(theta / 2) = 3/16.
    let t = 3. / 16.;
    let (c, s) = ((1. - t * t) / (1. + t * t), 2. * t / (1. + t * t));
    let mut source: Vec<Mesh> = (0..6)
        .map(|k| {
            let x = 40. + 7. * k as f32;
            wall([x, 0., 50. - 20. * s], [40. * c, 40. * s], 12, 12, 3.2)
        })
        .collect();
    source.push(grid(
        (2, 2),
        (0., 100.),
        (0., 100.),
        &|_, _| -1.,
        [0.4, 0.5, 0.3, 1.],
    ));
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &source);
    let run = Run::default();
    let dir = stage(&input, &work.path().join("hlod"), &run).unwrap();
    assert!(omission_receipt("staircase walls", &dir));
    assert_directed_census("staircase walls", &census(&dir), run.cap);
    let manifest: Value =
        serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    let contracted: u64 = manifest["hlod"]["bordersByDepth"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["topology"]["contractedVertices"].as_u64().unwrap())
        .sum();
    assert!(contracted > 0, "{}", manifest["hlod"]["bordersByDepth"]);
}

/// An open-bottom box (four walls and a roof, welded at its edges) standing on `y = 0`:
/// a synthetic city building, one component.
fn building(x: f32, z: f32, half: f32, height: f32) -> Mesh {
    let mut positions = Vec::new();
    for y in [0., height] {
        for (dx, dz) in [(-half, -half), (half, -half), (half, half), (-half, half)] {
            positions.push([x + dx, y, z + dz]);
        }
    }
    let mut indices = Vec::new();
    for k in 0..4u32 {
        let (a, b) = (k, (k + 1) % 4);
        indices.extend([a, b, b + 4, a, b + 4, a + 4]);
    }
    indices.extend([4, 6, 5, 4, 7, 6]);
    Mesh {
        positions,
        indices,
        color: [0.7, 0.6, 0.5, 1.],
    }
}

/// A terrain sheet with `n` x `n` buildings of growing size on it, none touching it.
fn city(n: usize) -> Vec<Mesh> {
    let mut source = vec![grid(
        (8, 8),
        (0., 100.),
        (0., 100.),
        &|_, _| -0.5,
        [0.4, 0.5, 0.3, 1.],
    )];
    for i in 0..n {
        for j in 0..n {
            let step = 100. / n as f32;
            let k = (i * n + j) as f32;
            let half = 0.5 + 1.5 * k / (n * n) as f32;
            source.push(building(
                step * (i as f32 + 0.5),
                step * (j as f32 + 0.5),
                half.min(0.4 * step),
                2. + 4. * half,
            ));
        }
    }
    source
}

/// A city of open-bottom boxes on a terrain sheet: no box may go below its cell's G floor
/// and each costs about ten triangles under the guards, so at the test cap the coarse
/// cells, and the root, could not fit (all omitted before D11 coarse drops). Now border-free
/// buildings go smallest first, each payload declares its drops, published G covers
/// every dropped key, and the archive validates. Removing construction drop controls
/// still leaves a certified surface. An undeclared drop is refused.
#[test]
fn a_city_too_dense_for_the_cap_keeps_its_root_through_coarse_drops() {
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &city(12));
    let dir = stage(&input, &work.path().join("hlod"), &Run::default()).unwrap();
    assert!(omission_receipt("city", &dir));
    let manifest: Value =
        serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    let coarse: u64 = manifest["hlod"]["bordersByDepth"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["topology"]["coarseDroppedComponents"].as_u64())
        .sum();
    assert!(coarse > 0, "{}", manifest["hlod"]["bordersByDepth"]);
    let archive = work.path().join("city.3tz");
    public(&input, &archive, None, 2).unwrap();
    let checked = inspect(ValidationRequest::new(&archive)).unwrap();
    let census = checked.interface_census.unwrap();
    assert!(census.dropped_components > 0, "{census:?}");
    assert_eq!(census.omitted_cells, 0, "{census:?}");
    for mutation in [Mutation::UnderstateDropError, Mutation::UndeclaredDrop] {
        let output = work.path().join(format!("{mutation:?}.3tz"));
        let request = TilerRequest::new(&input, &output)
            .with_jobs(TilerJobs::Maximum(NonZeroUsize::new(2).unwrap()))
            .with_test_leaf_triangles(256)
            .with_hlod_settings(Settings {
                mutation,
                ..test_settings(300)
            });
        crate::mesh_large::mesh_to_tileset(request, &RunControl::default()).unwrap();
        let result = inspect(ValidationRequest::new(&output));
        if mutation == Mutation::UnderstateDropError {
            let census = result.unwrap().interface_census.unwrap();
            assert!(census.dropped_components > 0 && census.surface_error_extent_tiles > 0);
        } else {
            let message = result.unwrap_err().to_string();
            assert!(message.contains("coarseDrops"), "{message}");
        }
    }
}

/// Review r2 P1-1: below max(E, child G) meshopt drops whatever collapses first, here a
/// 6 m sliver beside a kept 4.7 m tetrahedron (leaf child, G 0). Drops at or above the
/// children's G must go smallest first, so the tetrahedron may not stay.
#[test]
fn ordinary_drops_under_pressure_go_smallest_first() {
    use super::{borders::Contract, store::*};
    let (mut positions, mut triangles) = (Vec::new(), Vec::new());
    let n = 24u32;
    for y in 0..=n {
        for x in 0..=n {
            let (fx, fy) = (x as f32, y as f32);
            positions.push([fx, fy, 3. * (fx * 0.7).sin() * (fy * 0.6).cos()]);
        }
    }
    for y in 0..n {
        for x in 0..n {
            let a = y * (n + 1) + x;
            triangles.extend([[a, a + 1, a + n + 2], [a, a + n + 2, a + n + 1]]);
        }
    }
    let s = positions.len() as u32;
    positions.extend([
        [0., 0., 50.],
        [6., 0., 50.],
        [6., 0.002, 50.],
        [0., 0.002, 50.],
    ]);
    triangles.extend([[s, s + 1, s + 2], [s, s + 2, s + 3]]);
    let t = positions.len() as u32;
    positions.extend([
        [40., 40., 0.],
        [43., 40., 0.],
        [41.5, 42.6, 0.],
        [41.5, 41., 2.5],
    ]);
    triangles.extend([
        [t, t + 2, t + 1],
        [t, t + 1, t + 3],
        [t + 1, t + 2, t + 3],
        [t + 2, t, t + 3],
    ]);
    let faces = triangles.len();
    let key = |depth| TileKey {
        first: 0,
        end: 1,
        depth,
        leaf_begin: 0,
        leaf_end: 1,
    };
    let child = TileGeometry {
        key: key(3),
        ells: vec![4; positions.len()],
        positions: positions.clone(),
        triangles,
        representative: vec![0; faces],
        primitives: vec![SourcePrimitive {
            node: 0,
            mesh: 0,
            primitive: 0,
            expanded_ordinal: 0,
            material: u32::MAX,
        }],
        interface: vec![],
        geometric_error: 0.,
        published_error: 0.,
        surface_error: 0.,
        decoded_override: Vec::new(),
        texture: Default::default(),
        quick: false,
        lease: None,
    };
    let contract = Contract {
        depth: 2,
        scale: 10.,
        relief_floor: 0.,
        certificates: vec![],
        terminal_vertices: vec![],
        interface: vec![],
        holders: vec![],
    };
    for cap in [faces - 20, faces - 60, faces - 150] {
        let b = super::geometry::build_parent(
            key(2),
            std::slice::from_ref(&child),
            &[cap, cap],
            &contract,
            &|_| Ok(None),
            &crate::mesh_large::leaves::geometry::LatticePlan::float_for_tests(),
            &mut |_| Ok(true),
            &|| Ok(()),
            true,
            true,
            true,
        )
        .unwrap()
        .built
        .unwrap();
        let used: HashSet<[u32; 3]> = b
            .geometry
            .triangles
            .iter()
            .flatten()
            .map(|&v| b.geometry.positions[v as usize].map(f32::to_bits))
            .collect();
        let kept = |v: u32| used.contains(&positions[v as usize].map(f32::to_bits));
        let sliver = (s..s + 4).any(kept);
        let tetra = (t..t + 4).any(kept);
        assert!(
            sliver || !tetra,
            "cap {cap}: sliver dropped, smaller tetrahedron kept"
        );
    }
}

/// Review r2 P1-1 end to end: slivers beside smaller closed tetrahedra over a bumpy sheet
/// bake at the test cap with ordinary drops, and the archive validates.
#[test]
fn a_sliver_city_bakes_to_an_archive_that_validates() {
    let mut source = vec![grid(
        (40, 40),
        (0., 100.),
        (0., 100.),
        &|x, z| 0.012 * (0.3 * x).sin() * (0.25 * z).cos(),
        [0.4, 0.5, 0.3, 1.],
    )];
    for i in 0..4 {
        for j in 0..4 {
            let l = [0.04f32, 0.04, 0.03, 0.045][(i + j) % 4];
            let (x, z) = (5. + 25. * i as f32, 5. + 25. * j as f32);
            source.push(Mesh {
                positions: vec![
                    [x, 10., z],
                    [x + l, 10., z],
                    [x + l, 10., z + 0.001],
                    [x, 10., z + 0.001],
                ],
                indices: vec![0, 1, 2, 0, 2, 3],
                color: [0.7, 0.6, 0.5, 1.],
            });
            let (s, tz) = (0.6 * l, z + 1.);
            source.push(Mesh {
                positions: vec![
                    [x, 10., tz],
                    [x + s, 10., tz],
                    [x + 0.5 * s, 10., tz + 0.87 * s],
                    [x + 0.5 * s, 10. + 0.8 * s, tz + 0.3 * s],
                ],
                indices: vec![0, 2, 1, 0, 1, 3, 1, 2, 3, 2, 0, 3],
                color: [0.7, 0.6, 0.5, 1.],
            });
        }
    }
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &source);
    let archive = work.path().join("slivers.3tz");
    public(&input, &archive, None, 2).unwrap();
    let census = inspect(ValidationRequest::new(&archive))
        .unwrap()
        .interface_census
        .unwrap();
    assert!(census.dropped_components > 0, "{census:?}");
}

/// Review r3 P2-1: with no border component, meshopt may keep only a smaller island than
/// one it dropped; the drop order would empty the tile. The attempt fails instead, and
/// a later strategy publishes a nonempty tile or the cell is omitted.
#[test]
fn a_drop_order_that_would_empty_the_tile_fails_the_attempt() {
    use super::{borders::Contract, store::*};
    let positions = vec![
        [0., 0., 50.],
        [6., 0., 50.],
        [6., 0.002, 50.],
        [0., 0.002, 50.],
        [40., 40., 0.],
        [43., 40., 0.],
        [41.5, 42.6, 0.],
        [41.5, 41., 2.5],
    ];
    let triangles = vec![
        [0, 1, 2],
        [0, 2, 3],
        [4, 6, 5],
        [4, 5, 7],
        [5, 6, 7],
        [6, 4, 7],
    ];
    let key = |depth| TileKey {
        first: 0,
        end: 1,
        depth,
        leaf_begin: 0,
        leaf_end: 1,
    };
    let child = TileGeometry {
        key: key(3),
        ells: vec![4; positions.len()],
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
        interface: vec![],
        geometric_error: 0.,
        published_error: 0.,
        surface_error: 0.,
        decoded_override: Vec::new(),
        texture: Default::default(),
        quick: false,
        lease: None,
    };
    let contract = Contract {
        depth: 2,
        scale: 10.,
        relief_floor: 0.,
        certificates: vec![],
        terminal_vertices: vec![],
        interface: vec![],
        holders: vec![],
    };
    for cap in [2, 3, 4, 5] {
        let outcome = super::geometry::build_parent(
            key(2),
            std::slice::from_ref(&child),
            &[cap, cap],
            &contract,
            &|_| Ok(None),
            &crate::mesh_large::leaves::geometry::LatticePlan::float_for_tests(),
            &mut |_| Ok(true),
            &|| Ok(()),
            true,
            true,
            true,
        )
        .unwrap();
        if let Some(b) = outcome.built {
            assert!(!b.geometry.triangles.is_empty(), "cap {cap}: empty tile");
        }
    }
}

/// Review r3 P2-1 end to end: two small bumpy blobs and a longer sliver, no border at
/// the root. The bake succeeds and the archive validates.
#[test]
fn islands_without_a_border_bake_to_an_archive_that_validates() {
    let mut source: Vec<Mesh> = [(10f32, 10f32), (90., 90.)]
        .into_iter()
        .map(|(x, z)| {
            grid(
                (11, 11),
                (x, x + 0.025),
                (z, z + 0.025),
                &|x, z| 0.004 * (400. * x).sin() * (500. * z).cos(),
                [0.4, 0.5, 0.3, 1.],
            )
        })
        .collect();
    let (x, z, l) = (50f32, 50f32, 0.046f32);
    source.push(Mesh {
        positions: vec![
            [x, 10., z],
            [x + l, 10., z],
            [x + l, 10., z + 0.001],
            [x, 10., z + 0.001],
        ],
        indices: vec![0, 1, 2, 0, 2, 3],
        color: [0.7, 0.6, 0.5, 1.],
    });
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &source);
    let archive = work.path().join("islands.3tz");
    public(&input, &archive, None, 2).unwrap();
    inspect(ValidationRequest::new(&archive)).unwrap();
}

/// The synthetic city's building (bench/scale_gates/generate.py `add_building`): four
/// planar wall grids of `bays` x `floors` 3.2 m quads around a rotated rectangle, and a
/// one-quad roof welded to the walls at its corners only (T-junctions along the top).
/// `reverse` runs every wall the other way round.
fn generated_building(
    centre: [f32; 2],
    half: [f32; 2],
    rotation: f32,
    bays: [usize; 2],
    floors: usize,
    reverse: bool,
) -> Vec<Mesh> {
    let (c, s) = (
        (1. - rotation * rotation) / (1. + rotation * rotation),
        2. * rotation / (1. + rotation * rotation),
    );
    let at = |dx: f32, dz: f32| {
        [
            centre[0] + c * dx - s * dz,
            -0.5,
            centre[1] + s * dx + c * dz,
        ]
    };
    let mut corners = [
        at(-half[0], -half[1]),
        at(half[0], -half[1]),
        at(half[0], half[1]),
        at(-half[0], half[1]),
    ];
    if reverse {
        corners.reverse();
    }
    let mut out = Vec::new();
    for k in 0..4 {
        let (a, b) = (corners[k], corners[(k + 1) % 4]);
        out.push(wall(
            a,
            [b[0] - a[0], b[2] - a[2]],
            bays[k % 2],
            floors,
            3.2,
        ));
    }
    let top = floors as f32 * 3.2 - 0.5;
    let mut roof = Mesh {
        positions: corners.iter().map(|p| [p[0], top, p[2]]).collect(),
        indices: vec![0, 2, 1, 0, 3, 2],
        color: [0.5, 0.5, 0.5, 1.],
    };
    if reverse {
        roof.indices = vec![0, 1, 2, 0, 2, 3];
    }
    out.push(roof);
    out
}

/// A synthetic-city block (`layout` seeds the generator's shapes): `n` x `n` buildings
/// of 1-24 floors and 4-15 m half sides on 40 m lots, one rational rotation for all, walls
/// run either way round, on a flat terrain sheet.
fn city_block(layout: u64) -> Vec<Mesh> {
    let mut rng = layout
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(12345);
    let mut next = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        (rng >> 11) as f64 / (1u64 << 53) as f64
    };
    let n = 3 + (next() * 4.) as usize;
    let extent = 40. * n as f32;
    let rotation =
        [3. / 16., -3. / 16., 5. / 32., -5. / 32., 1. / 8., -1. / 8.][(next() * 6.) as usize];
    let reverse = next() < 0.5;
    let mut source = vec![grid(
        (8, 8),
        (0., extent),
        (0., extent),
        &|_, _| 0.,
        [0.4, 0.5, 0.3, 1.],
    )];
    for i in 0..n {
        for j in 0..n {
            let centre = [
                20. + 40. * i as f32 + (next() * 6.) as f32,
                20. + 40. * j as f32 + (next() * 6.) as f32,
            ];
            let half = [4. + (next() * 11.) as f32, 4. + (next() * 11.) as f32];
            let bays = [
                ((half[0] / 2.) as usize).max(1),
                ((half[1] / 2.) as usize).max(1),
            ];
            let floors = 1 + (next() * 24.) as usize;
            source.extend(generated_building(
                centre, half, rotation, bays, floors, reverse,
            ));
        }
    }
    source
}

/// Fix 2 end-to-end controls, each omitting a coarse tile before it:
/// - layout 26 (rotation -3/16, walls run forward): a border contraction stalled on a
///   rebuilt patch;
/// - layout 77 (rotation -5/32, walls run the other way): a reduction merged the anchored
///   paths of a boundary touching the interface (a wall top and its one-quad roof edge).
///
/// Cap reduction: layout 2 fits only with coarse drops ahead of whole-support protection,
/// layout 113 only with its wall panels rebuilt from their boundary. All validate.
#[test]
fn city_blocks_contract_and_reduce_without_omission() {
    use crate::{mesh_large::delivery, validate::ExpectedProfile};
    for layout in [26, 77, 2, 113] {
        let work = tempfile::tempdir().unwrap();
        let input = write_gltf(&work.path().join("src"), &city_block(layout));
        let dir = stage(&input, &work.path().join("hlod"), &Run::default()).unwrap();
        assert!(omission_receipt(&format!("city block {layout}"), &dir));
        let output = work.path().join("out.3tz");
        let mut file = fs::File::create(&output).unwrap();
        delivery::publish_with_limits(
            &MeshTilesetRequest::new(&dir, &output),
            delivery::plan::LIMITS,
            &mut file,
            work.path(),
        )
        .unwrap();
        inspect(ValidationRequest::new(&output).expect_profile(ExpectedProfile::Hlod)).unwrap();
    }
}

/// Review r1 P1: the fix 2 last resorts run only once develop's strategies failed, so
/// blocks develop builds without omission keep non-root payloads unchanged. The
/// owner-approved root competition is the sole exception (tested independently).
#[test]
fn city_blocks_develop_builds_are_unchanged_by_the_last_resorts() {
    for layout in [1, 13, 93, 111, 159] {
        let work = tempfile::tempdir().unwrap();
        let input = write_gltf(&work.path().join("src"), &city_block(layout));
        let [a, b] = [Mutation::None, Mutation::Develop].map(|mutation| {
            let out = work.path().join(format!("{mutation:?}/hlod"));
            published(
                &stage(
                    &input,
                    &out,
                    &Run {
                        mutation,
                        ..Run::default()
                    },
                )
                .unwrap(),
            )
        });
        let roots: HashSet<String> = String::from_utf8(a["proxies.jsonl"].clone())
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter(|r| r.get("rootCompetition").is_some())
            .map(|r| r["uri"].as_str().unwrap().to_owned())
            .collect();
        for (name, bytes) in &a {
            if name.ends_with(".glb") && !roots.contains(name) {
                assert_eq!(Some(bytes), b.get(name), "city block {layout}: {name}");
            }
        }
    }
}

/// Border relief (D11 amendment A1) control: a planar 160 x 160 grid, every vertex moved
/// by at most 0.05 of a cell in the plane. The octree planes fall on grid lines, so every
/// shared border is a noisy straight line far below D11's tolerance (E_d/16 = 0.0024 cells
/// at depth 2; the Walem case). At cap 150 an interior depth-2 cell's border has 160
/// points: no disk fits the cap, so D11 omits it and, upwards, the root. Relief certifies
/// straight chords at about 0.08 cells and every cell builds.
fn noisy_sheet() -> Vec<Mesh> {
    let n = 160;
    let mut rng = 0x2545_f491_4f6c_dd1du64;
    let mut jitter = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        ((rng >> 11) as f64 / (1u64 << 53) as f64 - 0.5) as f32 * 0.1
    };
    let mut sheet = grid(
        (n, n),
        (0., n as f32),
        (0., n as f32),
        &|_, _| 0.,
        [0.5, 0.5, 0.4, 1.],
    );
    for p in &mut sheet.positions {
        p[0] += jitter();
        p[2] += jitter();
    }
    vec![sheet]
}

fn relief_run(mutation: Mutation) -> Run {
    Run {
        cap: 150,
        mutation,
        ..Run::default()
    }
}

fn relief_receipts(dir: &Path) -> (u64, u64) {
    let manifest: Value =
        serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    let depths = manifest["hlod"]["bordersByDepth"].as_array().unwrap();
    let sum = |k: &str| {
        depths
            .iter()
            .map(|d| d[k].as_u64().unwrap_or(0))
            .sum::<u64>()
    };
    (sum("reliefCells"), sum("relievedSegments"))
}

#[test]
fn border_relief_builds_noisy_border_cells_that_d11_omits() {
    use crate::{mesh_large::delivery, validate::ExpectedProfile};
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &noisy_sheet());
    let d11 = stage(
        &input,
        &work.path().join("d11"),
        &relief_run(Mutation::NoRelief),
    )
    .unwrap();
    assert!(!omission_receipt("noisy sheet, D11 alone", &d11));
    assert_eq!(relief_receipts(&d11), (0, 0));
    let dir = stage(
        &input,
        &work.path().join("relief"),
        &relief_run(Mutation::None),
    )
    .unwrap();
    assert!(omission_receipt("noisy sheet, relief", &dir));
    let (cells, segments) = relief_receipts(&dir);
    assert!(
        cells > 0 && segments > 0,
        "{cells} cells, {segments} segments"
    );
    let output = work.path().join("out.3tz");
    let mut file = fs::File::create(&output).unwrap();
    delivery::publish_with_limits(
        &MeshTilesetRequest::new(&dir, &output),
        delivery::plan::LIMITS,
        &mut file,
        work.path(),
    )
    .unwrap();
    inspect(ValidationRequest::new(&output).expect_profile(ExpectedProfile::Hlod)).unwrap();
    // G below the relief floor: a relieved chord's displacement exceeds G/8.
    let unfloored = stage(
        &input,
        &work.path().join("unfloored"),
        &relief_run(Mutation::UnflooredRelief),
    )
    .unwrap();
    let output = work.path().join("unfloored.3tz");
    let mut file = fs::File::create(&output).unwrap();
    delivery::publish_with_limits(
        &MeshTilesetRequest::new(&unfloored, &output),
        delivery::plan::LIMITS,
        &mut file,
        work.path(),
    )
    .unwrap();
    let error = inspect(ValidationRequest::new(&output).expect_profile(ExpectedProfile::Hlod))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("borderDisplacement") || error.contains("mixedDepthBorderGap"),
        "{error}"
    );
}

/// Relief steps come from the global border pass, so both owners of a relieved arc derive
/// the same chords whatever the job order, budget or spill.
#[test]
fn border_relief_is_identical_across_jobs_budgets_and_spill() {
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &noisy_sheet());
    let run = |name: &str, jobs: usize, budget: Option<u64>, mutation: Mutation| {
        stage(
            &input,
            &work.path().join(name),
            &Run {
                jobs,
                budget,
                ..relief_run(mutation)
            },
        )
        .unwrap()
    };
    let one = run("one", 1, None, Mutation::None);
    let many = run("many", 4, Some(64 << 30), Mutation::None);
    let spilled = run("spilled", 2, None, Mutation::ForceSpill);
    assert!(relief_receipts(&one).0 > 0);
    assert!(published(&one) == published(&many));
    assert!(audit_semantics(&one) == audit_semantics(&many));
    assert!(published(&one) == published(&spilled));
    assert!(audit_semantics(&one) == audit_semantics(&spilled));
}

/// Layout 95: a wall tile touches a roof chain at a corner only; without that point it
/// closed its T-junction top onto the roof edge, and the root folded both one way.
#[test]
fn city_block_point_contacts_on_shared_chains_stay_in_contracts() {
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &city_block(95));
    let dir = stage(&input, &work.path().join("hlod"), &Run::default()).unwrap();
    assert_eq!(census(&dir).unsupported_same_direction_edges, 0);
    let archive = work.path().join("out.3tz");
    public(&input, &archive, None, 2).unwrap();
    inspect(
        ValidationRequest::new(&archive).expect_profile(crate::validate::ExpectedProfile::Hlod),
    )
    .unwrap();
}

/// Photogrammetry-like fold (Walem): a noisy 40 m sheet folded back over itself 2 cm
/// apart. Every reduction of a coarse cell collapses the two layers onto each other
/// (twin faces, acute books) and the fold guard refuses it; staged reduction with
/// `layers` noisy sheets folded back and forth over one another, `gap` apart along y,
/// on an `n`-cell grid 40 units wide; `amp` scales a hashed noise salted by `seed`.
fn folded_sheet(n: u32, layers: u32, gap: f32, amp: f32, seed: u32) -> Mesh {
    let w = layers * n + 1;
    let h = |i: u32, j: u32| {
        (i.wrapping_mul(73856093) ^ j.wrapping_mul(19349663) ^ seed.wrapping_mul(83492791)) % 1000
    };
    let mut sheet = Mesh {
        positions: vec![],
        indices: vec![],
        color: [0.5, 0.5, 0.5, 1.],
    };
    for i in 0..=n {
        for j in 0..=layers * n {
            let layer = j.saturating_sub(1) / n;
            let local = j - layer * n;
            let z = if layer.is_multiple_of(2) {
                local
            } else {
                n - local
            };
            let y = layer as f32 * gap + h(i, j) as f32 * amp;
            sheet
                .positions
                .push([i as f32 * 40. / n as f32, y, z as f32 * 40. / n as f32]);
        }
    }
    for i in 0..n {
        for j in 0..layers * n {
            let v = |a: u32, c: u32| a * w + c;
            sheet.indices.extend([v(i, j), v(i, j + 1), v(i + 1, j)]);
            sheet
                .indices
                .extend([v(i + 1, j), v(i, j + 1), v(i + 1, j + 1)]);
        }
    }
    sheet
}

/// carrier merging fits it (`geometry::Resort::Staged`).
#[test]
fn a_noisy_folded_sheet_builds_every_coarse_tile() {
    let sheet = folded_sheet(72, 2, 0.02, 0.0003, 0);
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &[sheet]);
    let dir = stage(&input, &work.path().join("hlod"), &Run::default()).unwrap();
    assert!(omission_receipt("noisy folded sheet", &dir));
    assert_directed_census("noisy folded sheet", &census(&dir), Run::default().cap);
    published_and_valid("noisy folded sheet", &dir, work.path());
}

/// Stage without the audit sidecar (exact-repeat reuse is off while it records every
/// attempt): every published byte, and the reuse the walk counted.
fn stage_unaudited(
    input: &Path,
    out: &Path,
    jobs: usize,
    mutation: Mutation,
) -> (BTreeMap<String, Vec<u8>>, super::RepeatReuse) {
    let run = Run::default();
    let scratch = out.with_extension("scratch");
    fs::create_dir_all(&scratch).unwrap();
    let request = LeafOutputRequest::new(input, out, run.profile)
        .with_jobs(NonZeroUsize::new(jobs).unwrap())
        .with_scratch_dir(&scratch)
        .with_leaf_triangles(run.leaf_triangles)
        .with_hlod_settings(Settings {
            audit_dir: None,
            cap: run.cap,
            coarse: run.coarse,
            mutation,
            nearest_steps: run.nearest_steps,
            sampling: run.sampling,
        });
    let result = mesh_to_leaf_payloads(request, &RunControl::default()).unwrap();
    assert_eq!(
        fs::read_dir(&scratch).unwrap().count(),
        0,
        "scratch is cleaned up"
    );
    let resources: Value =
        serde_json::from_slice(&fs::read(result.output.join("resources.json")).unwrap()).unwrap();
    let reuse = &resources["hlod"]["diagnostics"]["repeat_reuse"];
    let count = |field: &str| reuse[field].as_u64().unwrap();
    (
        published(&result.output),
        super::RepeatReuse {
            contractions: count("contractions"),
            replayed_calls: count("replayed_calls"),
            round_zero_calls: count("round_zero_calls"),
        },
    )
}

/// Exact-repeat reuse (`geometry::build_parent`): `Fix2` replaying the primary build's proposal
/// calls, remesh round 0 repeating the full-cap calls, and a later build repeating an earlier
/// failed contraction. Every published byte equals a run that recomputes all of them, at one
/// and at four jobs. These fixtures reach the first two; none fails the primary contraction
/// and `Fix2` both, which the third needs, so it has a geometry-level control
/// (`a_repeated_failed_contraction_is_reused_with_the_same_outcome`).
#[test]
fn exact_repeat_reuse_publishes_identical_bytes() {
    let work = tempfile::tempdir().unwrap();
    let mut fixtures: Vec<(String, Vec<Mesh>)> = vec![
        (
            "folded 72x2".into(),
            vec![folded_sheet(72, 2, 0.02, 0.0003, 0)],
        ),
        (
            "folded 72x3".into(),
            vec![folded_sheet(72, 3, 0.02, 0.0001, 4)],
        ),
        (
            "folded 48x5".into(),
            vec![folded_sheet(48, 5, 0.02, 0.001, 7)],
        ),
    ];
    for layout in [26, 77, 2, 113] {
        fixtures.push((format!("city block {layout}"), city_block(layout)));
    }
    let mut total = super::RepeatReuse::default();
    for (i, (name, meshes)) in fixtures.iter().enumerate() {
        let input = write_gltf(&work.path().join(format!("src{i}")), meshes);
        let (reference, none) = stage_unaudited(
            &input,
            &work.path().join(format!("{i}-reference")),
            1,
            Mutation::NoRepeatReuse,
        );
        assert_eq!(
            none.contractions + none.replayed_calls + none.round_zero_calls,
            0
        );
        for jobs in [1, 4] {
            let (bytes, reuse) = stage_unaudited(
                &input,
                &work.path().join(format!("{i}-{jobs}")),
                jobs,
                Mutation::None,
            );
            assert_eq!(
                reference.keys().collect::<Vec<_>>(),
                bytes.keys().collect::<Vec<_>>(),
                "{name}"
            );
            for (member, b) in &bytes {
                assert!(
                    reference[member] == *b,
                    "{name}, {jobs} jobs: {member} differs"
                );
            }
            eprintln!("{name}, {jobs} jobs: {reuse:?}");
            if jobs == 1 {
                total.contractions += reuse.contractions;
                total.replayed_calls += reuse.replayed_calls;
                total.round_zero_calls += reuse.round_zero_calls;
            }
        }
    }
    eprintln!("total reuse: {total:?}");
    assert!(total.replayed_calls > 0, "{total:?}");
    assert!(total.round_zero_calls > 0, "{total:?}");
}

/// Every tile a retry published, from the stage manifest, checked against the payload
/// declarations and the stage's count: `(first, depth, stage, resort)`. A record's stage
/// follows from its build, and a primary build that refused no proposal was refused for
/// its contraction or had no proposal.
fn last_resort_records(dir: &Path) -> Vec<(u64, u64, u64, String)> {
    let manifest: Value =
        serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    let resources: Value =
        serde_json::from_slice(&fs::read(dir.join("resources.json")).unwrap()).unwrap();
    let diagnostics = &resources["hlod"]["diagnostics"];
    let records = manifest["hlod"]["lastResortRecords"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        diagnostics["last_resort_records"].as_array().unwrap(),
        &records
    );
    assert_eq!(
        records.len() as u64,
        diagnostics["last_resort_tiles"].as_u64().unwrap()
    );
    let out: Vec<_> = records
        .iter()
        .map(|r| {
            let (stage, resort) = (r["stage"].as_u64().unwrap(), r["resort"].as_str().unwrap());
            let expected: &[u64] = match resort {
                "fix2" | "staged" => &[0],
                // P1: its default pass (0) or with N1's seam-owner licence (1).
                "p1" => &[0, 1],
                "n1" => &[1],
                "n2" => &[2],
                "n3" | "n3Recovery" | "rootCandidate" => &[3],
                other => panic!("unknown resort {other}"),
            };
            assert!(expected.contains(&stage), "{r}");
            let refused: u64 = ["refusedDecode", "refusedTopology", "refusedControls"]
                .iter()
                .map(|k| r[k].as_u64().unwrap())
                .sum();
            match r["reason"].as_str().unwrap() {
                "contractionStalled" | "noProposal" => assert_eq!(refused, 0, "{r}"),
                // The primary build published; it may have refused proposals before.
                "rootCompetition" => assert_eq!(resort, "rootCandidate", "{r}"),
                "proposalsRefused" => assert!(refused > 0, "{r}"),
                other => panic!("unknown reason {other}"),
            }
            (
                r["first"].as_u64().unwrap(),
                r["depth"].as_u64().unwrap(),
                stage,
                resort.to_string(),
            )
        })
        .collect();
    for (first, depth, stage, _) in last_resort_tiles(dir).into_iter().filter(|t| t.2 > 0) {
        assert!(
            out.iter().any(|r| (r.0, r.1, r.2) == (first, depth, stage)),
            "declared last resort f{first}-d{depth} stage {stage} has no record"
        );
    }
    out
}

/// The A2 last-resort tiles of a staged run: `(first, depth, stage, fold faces)`.
fn last_resort_tiles(dir: &Path) -> Vec<(u64, u64, u64, u64)> {
    rows(&dir.join("proxies.jsonl"))
        .iter()
        .filter_map(|r| {
            Some((
                r["first"].as_u64()?,
                r["depth"].as_u64()?,
                r["lastResortStage"].as_u64()?,
                r["foldFaces"].as_u64().unwrap_or(0),
            ))
        })
        .collect()
}

/// A folded-sheet run on develop's strategies only and on the full build: the coarse cells
/// develop publishes, and the full run's staged directory. Without `relief`, both runs use
/// D11's ladder alone (A1 off).
fn last_resort_case(
    name: &str,
    sheet: Mesh,
    work: &Path,
    relief: bool,
) -> (HashSet<(u64, u64)>, PathBuf) {
    let input = write_gltf(&work.join("src"), &[sheet]);
    let (reference, full) = if relief {
        (Mutation::Develop, Mutation::None)
    } else {
        (Mutation::DevelopNoRelief, Mutation::NoRelief)
    };
    let develop = stage(
        &input,
        &work.join("develop"),
        &Run {
            mutation: reference,
            ..Run::default()
        },
    )
    .unwrap();
    let built: HashSet<(u64, u64)> = rows(&develop.join("proxies.jsonl"))
        .iter()
        .map(|r| (r["first"].as_u64().unwrap(), r["depth"].as_u64().unwrap()))
        .collect();
    let dir = stage(
        &input,
        &work.join("hlod"),
        &Run {
            mutation: full,
            ..Run::default()
        },
    )
    .unwrap();
    let c = census(&dir);
    assert_directed_census(name, &c, Run::default().cap);
    published_and_valid(name, &dir, work);
    (built, dir)
}

/// D1/D11 amendment A2, stage N1. On three noisy sheets folded onto one another, a
/// depth-1 cell fits only once it may create new faces and edges on the shared points
/// of the seam segments it owns, or (P1) once a Steiner vertex replaces the border vertex
/// whose removal needs them; no fold is admitted. Develop omits it. On D11's ladder
/// alone (relief off) the cells still omitted are border-bound: their contracts leave the
/// cap no room. With border relief (A1) those borders relax, and the root builds too.
#[test]
fn n1_builds_a_seam_bound_cell_on_the_segments_it_owns() {
    let work = tempfile::tempdir().unwrap();
    let name = "N1 folded sheets";
    let sheet = folded_sheet(96, 3, 0., 0.0001, 23);
    let (develop, dir) = last_resort_case(name, sheet.clone(), &work.path().join("d11"), false);
    // Develop omits them; P1 (its default or seam-owner pass) or N1 builds them now.
    let seam_bound: Vec<_> = last_resort_records(&dir)
        .into_iter()
        .filter(|r| !develop.contains(&(r.0, r.1)))
        .collect();
    assert!(
        !seam_bound.is_empty(),
        "{name}: {:?}",
        last_resort_records(&dir)
    );
    // Some of them are seam-bound cells P1 or N1 builds without a fold (stage at most 1);
    // the others are ancestors that only inherited the omission.
    assert!(
        seam_bound
            .iter()
            .any(|r| r.3 == "n1" || (r.3 == "p1" && r.2 <= 1)),
        "{name}: {seam_bound:?}"
    );
    let (_, relieved) = last_resort_case(name, sheet, &work.path().join("relief"), true);
    assert!(
        rows(&relieved.join("proxies.jsonl"))
            .iter()
            .any(|r| r["depth"] == 0),
        "{name}: the root builds with relief"
    );
}

/// An egg crate: exact zeros on a lattice, so saddle vertices lie on split planes.
fn egg_crate(k: u32) -> Mesh {
    let amp = [8., 16., 32., 64.][(k % 4) as usize];
    let w: f32 = [8., 4., 16., 8.][(k / 4 % 4) as usize];
    let s = |t: f32| {
        if (t / w).fract() == 0. {
            0.
        } else {
            (std::f32::consts::PI * t / w).sin()
        }
    };
    let n = 64u32;
    let mut mesh = Mesh {
        positions: vec![],
        indices: vec![],
        color: [0.5, 0.5, 0.5, 1.],
    };
    for i in 0..=n {
        for j in 0..=n {
            let (x, z) = (i as f32, j as f32);
            mesh.positions.push([x, amp * s(x) * s(z), z]);
        }
    }
    for i in 0..n {
        for j in 0..n {
            let v = |a: u32, c: u32| a * (n + 1) + c;
            mesh.indices.extend([v(i, j), v(i, j + 1), v(i + 1, j)]);
            mesh.indices
                .extend([v(i + 1, j), v(i, j + 1), v(i + 1, j + 1)]);
        }
    }
    mesh
}

/// #308 review r1 P1: the producer's seam owner on real contracts. For every built tile its
/// own `folds::Policy` is rebuilt from the audited contract. Per depth, every shared point
/// has at most one least and one greatest claimer, exactly one where a tile of that depth
/// holds the leaf; no segment between points two tiles hold is owned by both; and every
/// claim is the claim of the tile containing it one depth up. The archive validates. The
/// cases are the reviewer's: contract-local arc intervals gave egg 5 18 doubly owned
/// segments, city 2 346, city 3 208, city 6 188, city 7 90.
///
/// Every point's holders are also recomputed from the decoded leaf payloads: the least and
/// greatest DFS leaf whose faces hold it (#308 review 2 P3: holders were only checked
/// against themselves). Border relief (A1) is active throughout; the noisy sheet at cap
/// 150 relieves its borders, so relieved contracts are censused too.
#[test]
fn every_seam_segment_has_one_owner_per_depth_on_real_contracts() {
    use super::borders::Holders;
    use super::geometry::folds::Policy;
    type Tile = (u32, u32, u32, Vec<Holders>, HashSet<[u32; 3]>);
    let mut relieved = 0;
    for (name, meshes, run) in [
        ("egg 2", vec![egg_crate(2)], Run::default()),
        ("egg 5", vec![egg_crate(5)], Run::default()),
        ("egg 6", vec![egg_crate(6)], Run::default()),
        ("city 2", city_block(2), Run::default()),
        ("city 3", city_block(3), Run::default()),
        ("city 6", city_block(6), Run::default()),
        ("city 7", city_block(7), Run::default()),
        (
            "sheet 7",
            vec![folded_sheet(48, 5, 0.02, 0.001, 7)],
            Run::default(),
        ),
        ("noisy relief", noisy_sheet(), relief_run(Mutation::None)),
    ] {
        let work = tempfile::tempdir().unwrap();
        let input = write_gltf(&work.path().join("src"), &meshes);
        let dir = stage(&input, &work.path().join("hlod"), &run).unwrap();
        let manifest: Value =
            serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
        relieved += manifest["hlod"]["bordersByDepth"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|d| d["relievedSegments"].as_u64())
            .sum::<u64>();
        let audit = work.path().join("hlod.hlod-audit").join("borders.jsonl");
        let key =
            |x: &Value| -> [u32; 3] { std::array::from_fn(|i| x[i].as_u64().unwrap() as u32) };
        let mut tiles: Vec<Tile> = Vec::new();
        for line in fs::read_to_string(&audit).unwrap().lines() {
            let v: Value = serde_json::from_str(line).unwrap();
            if v["kind"] != "tile" {
                continue;
            }
            let c = &v["contract"];
            let holders = c["holders"]
                .as_array()
                .unwrap()
                .iter()
                .map(|h| Holders {
                    key: key(&h["key"]),
                    lo: h["lo"].as_u64().unwrap() as u32,
                    hi: h["hi"].as_u64().unwrap() as u32,
                })
                .collect();
            let points = c["interface"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|r| r["a"] == r["b"])
                .map(|r| key(&r["a"]))
                .collect();
            tiles.push((
                c["depth"].as_u64().unwrap() as u32,
                v["tile"]["leafBegin"].as_u64().unwrap() as u32,
                v["tile"]["leafEnd"].as_u64().unwrap() as u32,
                holders,
                points,
            ));
        }
        assert!(!tiles.is_empty(), "{name}");
        let policies: Vec<Policy> = tiles
            .iter()
            .map(|t| Policy::last_resort(1, t.1, t.2, &t.3))
            .collect();
        // Every tile reports the same holders for a point.
        let mut global: HashMap<[u32; 3], (u32, u32)> = HashMap::new();
        for t in &tiles {
            for h in &t.3 {
                let seen = *global.entry(h.key).or_insert((h.lo, h.hi));
                assert_eq!(seen, (h.lo, h.hi), "{name}: holders of {:?}", h.key);
            }
        }
        // And they are the leaves': the least and greatest DFS leaf whose decoded faces
        // hold the point.
        let mut held_by: HashMap<[u32; 3], (u32, u32)> = HashMap::new();
        for (leaf, r) in rows(&dir.join("leaves.jsonl")).iter().enumerate() {
            let bytes = fs::read(dir.join(r["uri"].as_str().unwrap())).unwrap();
            for face in super::decode::decode(&bytes).unwrap().faces {
                for p in face.p {
                    let leaf = leaf as u32;
                    let e = held_by
                        .entry(super::interfaces::key(p))
                        .or_insert((leaf, leaf));
                    *e = (e.0.min(leaf), e.1.max(leaf));
                }
            }
        }
        for (p, holders) in &global {
            assert_eq!(
                held_by.get(p),
                Some(holders),
                "{name}: holders of {p:?} differ from the decoded leaves"
            );
        }
        let depths: std::collections::BTreeSet<u32> = tiles.iter().map(|t| t.0).collect();
        let (mut segments, mut points) = (0, 0);
        for &d in &depths {
            let at: Vec<usize> = (0..tiles.len()).filter(|&i| tiles[i].0 == d).collect();
            let mut held: HashMap<[u32; 3], Vec<usize>> = HashMap::new();
            for &i in &at {
                for p in &tiles[i].4 {
                    held.entry(*p).or_default().push(i);
                }
            }
            for (p, holders) in &held {
                let (lo, hi) = global[p];
                for (leaf, claims) in [
                    (lo, &policies.iter().map(|q| &q.least).collect::<Vec<_>>()),
                    (
                        hi,
                        &policies.iter().map(|q| &q.greatest).collect::<Vec<_>>(),
                    ),
                ] {
                    let claimers: Vec<usize> = at
                        .iter()
                        .copied()
                        .filter(|&i| claims[i].contains(p))
                        .collect();
                    let expected: Vec<usize> = at
                        .iter()
                        .copied()
                        .filter(|&i| (tiles[i].1..tiles[i].2).contains(&leaf))
                        .collect();
                    assert_eq!(
                        claimers, expected,
                        "{name}: depth {d} point {p:?} leaf {leaf}"
                    );
                }
                points += 1;
                for (x, &i) in holders.iter().enumerate() {
                    for &j in &holders[x + 1..] {
                        for q in tiles[i].4.intersection(&tiles[j].4) {
                            if q != p {
                                segments += 1;
                                assert!(
                                    !(policies[i].owns_segment(*p, *q)
                                        && policies[j].owns_segment(*p, *q)),
                                    "{name}: depth {d} segment {p:?} {q:?} owned twice"
                                );
                            }
                        }
                    }
                }
            }
        }
        // Lineage: a claim at depth d+1 is the claim of the depth-d tile containing it.
        for (i, t) in tiles.iter().enumerate() {
            let Some(up) = tiles
                .iter()
                .position(|u| u.0 + 1 == t.0 && u.1 <= t.1 && t.2 <= u.2)
            else {
                continue;
            };
            for p in &policies[i].least {
                if tiles[up].4.contains(p) {
                    assert!(policies[up].least.contains(p), "{name}: lineage {p:?}");
                }
            }
            for p in &policies[i].greatest {
                if tiles[up].4.contains(p) {
                    assert!(policies[up].greatest.contains(p), "{name}: lineage {p:?}");
                }
            }
        }
        eprintln!(
            "{name}: {} tiles, {points} shared points, {segments} shared segments, {} holders \
             checked against the decoded leaves",
            tiles.len(),
            global.len()
        );
        published_and_valid(name, &dir, work.path());
    }
    assert!(relieved > 0, "no case relieved a border");
}

/// A2 stage N2: three sheets 2 cm apart fold onto one another under every reduction of
/// two depth-1 cells. Develop omits them (and the root); N2 admits the folds, declares
/// them, and every cell builds. The validator recounts the declaration from the decoded
/// payload: one fold face too many in it, or no declaration at all, is refused. All on
/// D11's ladder: with border relief (A1) these cells build without a last resort.
#[test]
fn n2_admits_declared_folds_and_the_validator_recounts_them() {
    use crate::{mesh_large::delivery, validate::ExpectedProfile};
    let work = tempfile::tempdir().unwrap();
    let name = "N2 folded sheets";
    let sheet = folded_sheet(72, 3, 0.02, 0.0001, 4);
    let (develop, dir) = last_resort_case(name, sheet.clone(), work.path(), false);
    assert!(omission_receipt(name, &dir));
    let n2: Vec<_> = last_resort_tiles(&dir)
        .into_iter()
        .filter(|t| t.2 == 2)
        .collect();
    assert!(
        !n2.is_empty() && n2.iter().all(|t| t.3 > 0),
        "{name}: {n2:?}"
    );
    assert!(n2.iter().all(|t| !develop.contains(&(t.0, t.1))), "{name}");
    let input = write_gltf(&work.path().join("src2"), &[sheet]);
    for (mutation, refusal) in [
        (Mutation::MiscountFolds, "lastResort"),
        (Mutation::UndeclaredFolds, "interfaceWinding"),
    ] {
        let dir = stage(
            &input,
            &work.path().join(format!("{mutation:?}")),
            &Run {
                mutation,
                ..Run::default()
            },
        )
        .unwrap();
        let output = work.path().join(format!("{mutation:?}.3tz"));
        let mut file = fs::File::create(&output).unwrap();
        delivery::publish_with_limits(
            &MeshTilesetRequest::new(&dir, &output),
            delivery::plan::LIMITS,
            &mut file,
            work.path(),
        )
        .unwrap();
        drop(file);
        let error = inspect(ValidationRequest::new(&output).expect_profile(ExpectedProfile::Hlod))
            .unwrap_err()
            .to_string();
        assert!(error.contains(refusal), "{mutation:?}: {error}");
    }
}

/// A2 stage N3: five sheets 2 cm apart. A depth-1 cell with a shared border cannot fit by
/// reduction even with folds admitted; clustering with every border point and touching
/// boundary fixed does. Develop omits it.
#[test]
fn n3_clusters_a_border_heavy_fold_cell_to_the_cap() {
    let work = tempfile::tempdir().unwrap();
    let name = "N3 folded sheets";
    let (develop, dir) =
        last_resort_case(name, folded_sheet(48, 5, 0.02, 0.001, 7), work.path(), true);
    let rows = rows(&dir.join("proxies.jsonl"));
    let n3: Vec<_> = rows
        .iter()
        .filter(|r| r["lastResortStage"] == 3 && r["depth"].as_u64().unwrap() > 0)
        .collect();
    assert!(!n3.is_empty(), "{name}: {:?}", last_resort_tiles(&dir));
    for r in n3 {
        assert!(r["interfaceSegments"].as_u64().unwrap() > 0, "{r}");
        let key = (r["first"].as_u64().unwrap(), r["depth"].as_u64().unwrap());
        assert!(!develop.contains(&key), "{name}: {key:?}");
    }
}

/// Archived tex3/Walem capture metadata from review r2; no full Walem bake.
#[test]
fn coarse_mask_charge_restores_five_automatic_workers_at_four_gib() {
    use crate::mesh_large::{config::Jobs, resources::MemoryBudget};
    let extra = super::chart_workspace(super::appearance::MAX_PAGE_EDGE, super::TRIANGLE_CAP);
    for requested in [None, Some(4 << 30)] {
        let budget = MemoryBudget::resolve_with(requested, Some(10 << 30)).unwrap();
        for (name, fixed) in [("tex3", 396_150_356), ("walem-scale", 402_663_442)] {
            let available = budget.ceiling(Some(10 << 30)) - fixed - 21_108_288 - 22_373_720;
            let job = 693_607_796 + extra;
            assert_eq!(
                super::worker_admission(available, job, Jobs::Auto, 8),
                (5, "memory")
            );
            // Sensitive control: the reviewed overcharge admits only four.
            assert_eq!(
                super::worker_admission(available, 693_607_796 + 188_498_304, Jobs::Auto, 8),
                (4, "memory")
            );
            println!("{name} requested={requested:?} extra={extra} job={job} available={available} auto=5");
        }
    }
}

/// Paired production-construction control: all leaves and non-root payloads stay
/// byte-identical, while the root decision may improve construction G or replace an own-build omission.
fn root_pair(layout: u64, jobs: usize, evidence: Option<&Path>) {
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &city_block(layout));
    let dirs = [Mutation::NoRootCompetition, Mutation::None].map(|mutation| {
        stage(
            &input,
            &work.path().join(format!("{mutation:?}")),
            &Run {
                mutation,
                jobs,
                budget: Some(4 << 30),
                ..Run::default()
            },
        )
        .unwrap()
    });
    let [a, b] = dirs.each_ref().map(|d| rows(&d.join("proxies.jsonl")));
    assert_eq!(files(&dirs[0], "leaves"), files(&dirs[1], "leaves"));
    for old in &a {
        let new = b
            .iter()
            .find(|r| r["uri"] == old["uri"])
            .expect("no lost root");
        if new.get("rootCompetition").is_some() {
            assert!(
                new["constructionError"].as_f64().unwrap()
                    <= old["constructionError"].as_f64().unwrap()
            );
            let r = &new["rootCompetition"];
            assert_eq!(r["baselineG"], old["constructionError"]);
            if r["accepted"] == true {
                assert!(
                    new["constructionError"].as_f64().unwrap()
                        <= 0.99 * old["constructionError"].as_f64().unwrap()
                );
            }
            if r["accepted"] != true {
                assert_eq!(old["sha256"], new["sha256"]);
            }
        } else {
            assert_eq!(old["sha256"], new["sha256"]);
            assert_eq!(old["geometricError"], new["geometricError"]);
        }
    }
    for new in &b {
        if !a.iter().any(|r| r["uri"] == new["uri"]) {
            assert_eq!(new["rootCompetition"]["accepted"], true);
            assert!(new["rootCompetition"]["baselineG"].is_null());
        }
    }
    published_and_valid(&format!("root city {layout}"), &dirs[1], work.path());
    if let Some(e) = evidence {
        fs::create_dir_all(e).unwrap();
        for (side, dir) in ["baseline", "candidate"].into_iter().zip(&dirs) {
            fs::copy(
                dir.join("proxies.jsonl"),
                e.join(format!("{layout}-{side}.jsonl")),
            )
            .unwrap();
        }
    }
}

#[test]
fn root_competition_preserves_non_roots_and_validates() {
    for layout in [1, 26, 77, 95] {
        root_pair(layout, 3, None);
    }
}

#[test]
#[ignore = "200-layout paired acceptance sweep"]
fn root_competition_city_sweep() {
    let evidence = std::env::var_os("RT_ROOT_CITY_EVIDENCE").map(PathBuf::from);
    for layout in 0..200 {
        root_pair(layout, 3, evidence.as_deref());
    }
}

/// The bounded natural search found no own-root recovery: N3 is already part of
/// incumbent construction. These are the closest actual refusals, not injected
/// failures: a challenger that fails prepare, and a propagated descendant omission. P1 is
/// off: it builds both cells before the ladder (`every_ladder_build_publishes_with_its_record`
/// covers the candidate's record).
#[test]
fn root_competition_preserves_natural_guard_and_descendant_refusals() {
    for (name, source) in [
        ("prepare", vec![egg_crate(6)]),
        ("descendant", city_block(199)),
    ] {
        let work = tempfile::tempdir().unwrap();
        let input = write_gltf(&work.path().join("src"), &source);
        // Without P1, which now builds these cells before the ladder reaches N3.
        let dirs = [Mutation::NoP1NoRootCompetition, Mutation::NoP1].map(|mutation| {
            stage(
                &input,
                &work.path().join(format!("{mutation:?}")),
                &Run {
                    mutation,
                    budget: Some(4 << 30),
                    ..Run::default()
                },
            )
            .unwrap()
        });
        for sub in ["leaves", "proxies"] {
            assert_eq!(files(&dirs[0], sub), files(&dirs[1], sub));
        }
        let rr = rows(&dirs[1].join("proxies.jsonl"));
        let baseline = rows(&dirs[0].join("proxies.jsonl"));
        assert_eq!(baseline.len(), rr.len());
        for old in &baseline {
            let new = rr.iter().find(|r| r["uri"] == old["uri"]).unwrap();
            assert_eq!(old["geometricError"], new["geometricError"]);
        }
        if name == "prepare" {
            let root = rr
                .iter()
                .find(|r| r.get("rootCompetition").is_some())
                .unwrap();
            assert_eq!(root["rootCompetition"]["reason"], "prepare_refused");
            assert_eq!(root["rootCompetition"]["accepted"], false);
            assert_eq!(
                root["constructionError"],
                root["rootCompetition"]["baselineG"]
            );
        } else {
            // Root recovery v2: the propagated omission no longer costs the root, which
            // declares version 2 over the published frontier.
            let root = rr.iter().find(|r| r["depth"] == 0).unwrap();
            assert_eq!(root["recovery"]["version"], 2, "{root}");
            let manifest: Value =
                serde_json::from_slice(&fs::read(dirs[1].join("manifest.json")).unwrap()).unwrap();
            let h = &manifest["hlod"];
            assert!(h["omissionSources"].as_u64().unwrap() > 0);
            assert!(h["omittedProxies"].as_u64().unwrap() > h["omissionSources"].as_u64().unwrap());
            println!(
                "natural {name}: omitted={} sources={}",
                h["omittedProxies"], h["omissionSources"]
            );
        }
        for (side, dir) in dirs.iter().enumerate() {
            published_and_valid(&format!("natural {name} {side}"), dir, work.path());
        }
    }
}

#[test]
fn root_competition_natural_own_root_refusal_remains_omitted() {
    // Closest natural case found: only the root fails, but the full-cap N3
    // challenger fails too. This is not positive evidence of natural recovery.
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(
        &work.path().join("src"),
        &[folded_sheet(48, 3, 0., 0.0001, 23)],
    );
    for mutation in [Mutation::NoRootCompetition, Mutation::None] {
        let dir = stage(
            &input,
            &work.path().join(format!("{mutation:?}")),
            &Run {
                mutation,
                leaf_triangles: 4096,
                budget: Some(4 << 30),
                ..Run::default()
            },
        )
        .unwrap();
        assert!(rows(&dir.join("leaves.jsonl")).len() > 1);
        assert!(rows(&dir.join("proxies.jsonl")).is_empty());
        let manifest: Value =
            serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
        let h = &manifest["hlod"];
        assert_eq!(h["omittedProxies"], 1);
        assert_eq!(h["omissionSources"], 1);
        assert_eq!(h["omittedByDepth"], json!([1, 0]));
        published_and_valid("natural own-root refusal", &dir, work.path());
    }
}

#[test]
fn root_competition_fills_a_forced_own_build_omission_and_is_job_invariant() {
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &city_block(1));
    let dirs = [1, 3].map(|jobs| {
        stage(
            &input,
            &work.path().join(format!("jobs-{jobs}")),
            &Run {
                jobs,
                mutation: Mutation::OmitRootBaseline,
                budget: Some(4 << 30),
                ..Run::default()
            },
        )
        .unwrap()
    });
    let rr = rows(&dirs[0].join("proxies.jsonl"));
    let root = rr
        .iter()
        .find(|r| r.get("rootCompetition").is_some())
        .expect("candidate supplied root");
    assert_eq!(root["rootCompetition"]["accepted"], true);
    assert!(root["rootCompetition"]["baselineG"].is_null());
    assert!(root["geometricError"].as_f64().unwrap() >= root["childrenError"].as_f64().unwrap());
    // The candidate is recorded as the build that published the root.
    let depth = root["depth"].as_u64().unwrap();
    assert!(
        last_resort_records(&dirs[0])
            .iter()
            .any(|r| (r.1, r.2, r.3.as_str()) == (depth, 3, "rootCandidate")),
        "{:?}",
        last_resort_records(&dirs[0])
    );
    assert_eq!(published(&dirs[0]), published(&dirs[1]));
    published_and_valid("recovered root", &dirs[0], work.path());
}

/// Each build of the ladder publishes with its own record. Refusing every proposal of the
/// first k builds (as S2's controls would) makes the next build publish: P1, fix 2,
/// staged reduction, N1, N2, N3. Its record names that build and stage, gives the primary
/// build's refusal as the reason, and counts the refused primary proposals by check.
#[test]
fn every_ladder_build_publishes_with_its_record() {
    let work = tempfile::tempdir().unwrap();
    let source = grid((16, 16), (0., 100.), (0., 100.), &bump, [0.4, 0.5, 0.3, 1.]);
    let input = write_gltf(&work.path().join("src"), &[source]);
    for (k, resorts, want) in [
        (1u8, &["p1"][..], &[0u64, 1][..]),
        (2, &["fix2"][..], &[0][..]),
        (3, &["staged"][..], &[0][..]),
        (4, &["n1"][..], &[1][..]),
        (5, &["n2"][..], &[2][..]),
        (6, &["n3", "n3Recovery"][..], &[3][..]),
    ] {
        let dir = stage(
            &input,
            &work.path().join(format!("refuse-{k}")),
            &Run {
                leaf_triangles: 64,
                cap: 100,
                mutation: Mutation::RefuseBuilds(k),
                budget: Some(4 << 30),
                ..s2_run()
            },
        )
        .unwrap();
        let census = census(&dir);
        assert!(census.retried_tiles > 0, "k={k}: {census:?}");
        let manifest: Value =
            serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
        let records = manifest["hlod"]["lastResortRecords"].as_array().unwrap();
        let forced: Vec<_> = records
            .iter()
            .filter(|r| resorts.contains(&r["resort"].as_str().unwrap()))
            .collect();
        assert!(!forced.is_empty(), "k={k}: {records:?}");
        for r in &forced {
            assert!(want.contains(&r["stage"].as_u64().unwrap()), "k={k}: {r}");
            assert_eq!(r["reason"], "proposalsRefused", "k={k}: {r}");
            assert!(r["refusedControls"].as_u64().unwrap() > 0, "k={k}: {r}");
            assert_eq!(r["refusedDecode"], 0, "k={k}: {r}");
            assert_eq!(r["refusedTopology"], 0, "k={k}: {r}");
        }
        // P1's own record: its proposal built the cell (k = 1) or assessment refused it,
        // within its work limit.
        let resources: Value =
            serde_json::from_slice(&fs::read(dir.join("resources.json")).unwrap()).unwrap();
        let p1 = resources["hlod"]["diagnostics"]["p1_records"]
            .as_array()
            .unwrap();
        let outcome = if k == 1 { "built" } else { "refused" };
        assert!(p1.iter().any(|r| r["outcome"] == outcome), "k={k}: {p1:?}");
        for r in p1 {
            let limit = r["workLimit"].as_u64().unwrap();
            assert_ne!(r["outcome"], "exhausted", "k={k}: {r}");
            assert!(r["work"][0].as_u64().unwrap() <= limit, "k={k}: {r}");
            assert!(r["passes"].as_u64().unwrap() <= 2, "k={k}: {r}");
        }
        if k == 6 {
            published_and_valid("refused ladder", &dir, work.path());
        }
    }
}

/// N1 runs where P1 could not try its seam-owner licence to the end: P1's workspace estimate
/// refuses the cell, or its first pass spends the work budget. With the primary build, fix 2
/// and the staged reduction refused, N1 publishes the same cells as when P1's proposal is
/// refused after its first pass (`RefuseBuilds(4)`), not N2.
#[test]
fn n1_builds_where_p1_does_not_complete() {
    let work = tempfile::tempdir().unwrap();
    let source = grid((16, 16), (0., 100.), (0., 100.), &bump, [0.4, 0.5, 0.3, 1.]);
    let input = write_gltf(&work.path().join("src"), &[source]);
    let run = |mutation: Mutation, name: &str| {
        let dir = stage(
            &input,
            &work.path().join(name),
            &Run {
                leaf_triangles: 64,
                cap: 100,
                mutation,
                budget: Some(4 << 30),
                ..s2_run()
            },
        )
        .unwrap();
        let manifest: Value =
            serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
        let resources: Value =
            serde_json::from_slice(&fs::read(dir.join("resources.json")).unwrap()).unwrap();
        let mut resorts: Vec<(String, u64)> = manifest["hlod"]["lastResortRecords"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r["resort"].as_str().unwrap().to_owned(),
                    r["stage"].as_u64().unwrap(),
                )
            })
            .collect();
        resorts.sort();
        let p1: Vec<String> = resources["hlod"]["diagnostics"]["p1_records"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["outcome"].as_str().unwrap().to_owned())
            .collect();
        (resorts, p1)
    };
    let (reference, _) = run(Mutation::RefuseBuilds(4), "refuse-4");
    assert!(
        reference.iter().any(|(r, s)| r == "n1" && *s == 1),
        "{reference:?}"
    );
    for (mutation, outcome, name) in [
        (Mutation::P1Unfit, "skipped", "unfit"),
        (Mutation::P1Exhausted, "exhausted", "exhausted"),
    ] {
        let (resorts, p1) = run(mutation, name);
        assert_eq!(resorts, reference, "{name}");
        assert!(
            !p1.is_empty() && p1.iter().all(|o| o == outcome),
            "{name}: {p1:?}"
        );
    }
}

/// Inject one depth-1 construction failure; recovery must use its complete leaves,
/// preserve all other payloads, measure the root normally and validate final delivery.
#[test]
fn descendant_recovery_is_complete_measured_and_job_and_spill_invariant() {
    let work = tempfile::tempdir().unwrap();
    let source = grid((16, 16), (0., 100.), (0., 100.), &bump, [0.4, 0.5, 0.3, 1.]);
    let input = write_gltf(&work.path().join("src"), &[source]);
    let variants = [
        (1, Mutation::OmitRecoveryInputNoRecovery),
        (1, Mutation::OmitRecoveryInput),
        (3, Mutation::OmitRecoveryInput),
        (3, Mutation::OmitRecoveryInputSpill),
        (3, Mutation::RefuseRecoveryRoot),
    ];
    let dirs: Vec<_> = variants
        .into_iter()
        .enumerate()
        .map(|(i, (jobs, mutation))| {
            stage(
                &input,
                &work.path().join(format!("run-{i}")),
                &Run {
                    leaf_triangles: 64,
                    cap: 100,
                    jobs,
                    mutation,
                    budget: Some(4 << 30),
                    ..s2_run()
                },
            )
            .unwrap()
        })
        .collect();
    let baseline = rows(&dirs[0].join("proxies.jsonl"));
    assert!(baseline.iter().all(|r| r["depth"] != 0));
    for dir in &dirs[1..4] {
        let candidate = rows(&dir.join("proxies.jsonl"));
        let root = candidate
            .iter()
            .find(|r| r["depth"] == 0)
            .expect("root recovered");
        assert!(root["recovery"]["frontier"].as_array().unwrap().len() <= 8);
        assert_eq!(root["recovery"]["omitted"].as_array().unwrap().len(), 1);
        assert!(
            root["geometricError"].as_f64().unwrap() >= root["childrenError"].as_f64().unwrap()
        );
        assert!(
            root["measurement"]["areaSamplesPerDirection"]
                .as_u64()
                .unwrap()
                >= 2048
        );
        for old in &baseline {
            let new = candidate.iter().find(|r| r["uri"] == old["uri"]).unwrap();
            assert_eq!(old["sha256"], new["sha256"]);
            assert_eq!(old["geometricError"], new["geometricError"]);
        }
        assert_eq!(files(&dirs[0], "leaves"), files(dir, "leaves"));
        published_and_valid("descendant recovery", dir, work.path());
    }
    assert_eq!(published(&dirs[1]), published(&dirs[2]));
    assert_eq!(published(&dirs[1]), published(&dirs[3]));
    let (mut original, mut refused_output) = (published(&dirs[0]), published(&dirs[4]));
    // The failed attempt changes input-work and query counters, not publication.
    original.remove("manifest.json");
    refused_output.remove("manifest.json");
    assert_eq!(original, refused_output);
    let manifest = |dir: &Path| -> Value {
        serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap()
    };
    let (before, refused) = (manifest(&dirs[0]), manifest(&dirs[4]));
    for count in ["omittedProxies", "omissionSources", "omittedByDepth"] {
        assert_eq!(before["hlod"][count], refused["hlod"][count], "{count}");
    }
    assert!(refused["hlod"]["recovery"].is_null());
    assert!(refused["hlod"]["maxJobInputTriangles"].as_u64().unwrap() <= 8 * 100);
    assert!(
        refused["hlod"]["errorMeasurement"]["nearest"]["searches"]
            .as_u64()
            .unwrap()
            > before["hlod"]["errorMeasurement"]["nearest"]["searches"]
                .as_u64()
                .unwrap()
    );
    published_and_valid("refused descendant recovery", &dirs[4], work.path());
}

/// #338: the coarse stage's decode charge follows the largest encoded image at its actual
/// length, even when a different image has the most texels, with no fixed 32 MiB term.
#[test]
fn coarse_decode_charge_follows_the_largest_encoded_image() {
    let info = |width, height, encoded_bytes| crate::gltf_source::source::ImageInfo {
        mime_type: "image/png",
        extension: "png",
        width,
        height,
        encoded_bytes,
    };
    let (base, chain) = super::source_decode_bytes(&[info(512, 256, 1), info(64, 64, 1)]);
    assert_eq!(chain, super::bake::chain_bytes(512, 256));
    // The chain reader is each job's; the decode transient is the stage's one slot.
    assert_eq!(base, 512 * 256 * 16 + 1 + chain);
    for encoded in [100, 32 << 20, (32 << 20) + 1, 1 << 30] {
        // The small image carries the largest encoded length; texels still come from the
        // large one.
        let (decode, same_chain) =
            super::source_decode_bytes(&[info(512, 256, 7), info(64, 64, encoded)]);
        assert_eq!(same_chain, chain);
        assert_eq!(decode, base - 1 + encoded, "{encoded}");
    }
}

/// A snap-boundary adversary. A coarse sheet meets a patch sixteen times denser along a
/// seam, so leaves of different depths share corners and those snap at the shallower leaf's
/// step. Every coordinate is a multiple of 2^-7, so corners sit on half lattice steps (ties)
/// and on leaf box faces. A copy far from the origin adds f32 rounding of canonical values.
fn snap_sheet() -> Vec<Mesh> {
    let ridge = |x: f32, z: f32| (x * 8.).round() / 128. + (z * 4.).floor() / 64.;
    let colour = [0.5, 0.5, 0.5, 1.];
    vec![
        grid((16, 16), (0., 64.), (0., 64.), &ridge, colour),
        grid((256, 256), (64., 80.), (0., 16.), &ridge, colour),
        grid((32, 32), (4096., 4160.), (0., 64.), &ridge, colour),
    ]
}

/// A named mesh fixture with its leaf size and an optional subset and weld.
type Fixture = (
    &'static str,
    Vec<Mesh>,
    u64,
    Option<crate::mesh_large::MeshSubset>,
    Option<crate::mesh_large::MeshWeld>,
);

/// [`sheet`] as a triangle soup: each triangle with its own three vertices, jittered by up
/// to 2 mm, so a weld of 1 cm merges them back (to each class's lowest-index position).
fn soup_sheet() -> Vec<Mesh> {
    sheet()
        .into_iter()
        .map(|m| {
            let mut out = Mesh {
                positions: Vec::new(),
                indices: Vec::new(),
                color: m.color,
            };
            for (i, &v) in m.indices.iter().enumerate() {
                let p = m.positions[v as usize];
                let jitter = |k: usize| ((i * 7 + k * 13) % 5) as f32 * 0.0005 - 0.001;
                out.indices.push(out.positions.len() as u32);
                out.positions
                    .push([p[0] + jitter(0), p[1] + jitter(1), p[2] + jitter(2)]);
            }
            out
        })
        .collect()
}

/// Triangles of [`sheet`].
fn sheet_triangles() -> u64 {
    sheet().iter().map(|m| m.indices.len() as u64 / 3).sum()
}

/// The incidence pass sorts only the items another leaf may hold. Its rows, open-edge
/// endpoints and counts equal sorting every item, for 1, 2, 3 and 8 item workers, on every
/// mesh fixture (seams, T-junctions, books, collinear and coincident sheets, packed leaves
/// and synthetic depths, mixed densities) and the snap-boundary sheet, in snapped and float
/// profiles. On the larger fixtures the filter sorts fewer items than every one.
#[test]
fn incidence_filter_matches_sorting_every_item() {
    use crate::mesh_large::{
        config::{Jobs, TreeConfig},
        full,
        hlod::interfaces::{self, SORTED_ITEMS, SORT_EVERY_ITEM},
        phases::StepProgress,
    };
    let bbox = crate::mesh_large::MeshSubset::bbox(&[10., -80., 70., -20.]).unwrap();
    let weld = crate::mesh_large::MeshWeld::new(0.01).unwrap();
    let fixtures: Vec<Fixture> = vec![
        ("sheet", sheet(), 64, None, None),
        // A few large leaves: fewer chunks than 64 workers.
        ("sheet_large_leaves", sheet(), 1024, None, None),
        ("t_junction", t_junction(), 16, None, None),
        ("book", book(), 16, None, None),
        ("collinear", collinear(), 16, None, None),
        ("back_to_back", back_to_back(), 16, None, None),
        ("thin_islands", thin_islands(), 64, None, None),
        ("cluster", cluster(), 64, None, None),
        ("packed", packed(), 16, None, None),
        ("jagged_sheet", jagged_sheet(), 64, None, None),
        (
            "back_to_back_mismatched",
            back_to_back_mismatched(),
            16,
            None,
            None,
        ),
        ("triple_stack", triple_stack(), 16, None, None),
        ("fin", fin(), 16, None, None),
        ("closed_box", closed_box(), 16, None, None),
        ("noisy_sheet", noisy_sheet(), 64, None, None),
        ("snap_sheet", snap_sheet(), 64, None, None),
        // A subset bake: only the triangles whose centroid lies in the box are kept.
        ("sheet_bbox", sheet(), 64, Some(bbox), None),
        // A welded bake: positions within the epsilon are merged before capture.
        ("soup_sheet_weld", soup_sheet(), 64, None, Some(weld)),
    ];
    let work = tempfile::tempdir().unwrap();
    let mut fewer_chunks_than_workers = false;
    for (name, meshes, leaf_triangles, subset, weld) in fixtures {
        let input = write_gltf(&work.path().join(name), &meshes);
        for profile in [Profile::Balanced, Profile::Quality] {
            let mut config = TreeConfig::new(profile).with_leaf_triangles(leaf_triangles);
            config.jobs = Jobs::Fixed(NonZeroUsize::new(1).unwrap());
            config.subset = subset.clone();
            config.weld = weld;
            let captured = full::capture(&input, &config, &mut || Ok(())).unwrap();
            // The options took effect: a strict subset, a weld that moved positions.
            if let Some(report) = &captured.report.subset {
                assert!(
                    captured.triangles.len() < sheet_triangles(),
                    "{name}: {report:?}"
                );
            }
            if let Some(report) = &captured.report.weld {
                assert!(
                    report.merged_vertices + report.moved_vertices > 0,
                    "{name}: {report:?}"
                );
            }
            let pass = |workers: usize, every: bool| {
                SORT_EVERY_ITEM.with(|e| e.set(every));
                let (rows, stats, ends) = interfaces::build(
                    &captured.scratch,
                    interfaces::Sorters::uniform(config.sorter(1)),
                    &captured.tree.nodes,
                    &captured.triangles,
                    &captured.corner_depths,
                    &captured.lattice,
                    &captured.leaf_index,
                    workers,
                    &|_| Ok(()),
                    StepProgress::silent(),
                )
                .unwrap();
                SORT_EVERY_ITEM.with(|e| e.set(false));
                let rows: Vec<_> = rows.map(Result::unwrap).collect();
                let ends: Vec<_> = ends.reader().unwrap().map(Result::unwrap).collect();
                let sorted = SORTED_ITEMS.with(std::cell::Cell::get);
                ((rows, serde_json::to_value(stats).unwrap(), ends), sorted)
            };
            let (every, all) = pass(1, true);
            assert_eq!(all, every.1["items"].as_u64().unwrap(), "{name}");
            let mut fewest = u64::MAX;
            // 64 workers: more than the chunks of the smaller fixtures.
            for workers in [1, 2, 3, 8, 64] {
                let (filtered, sorted) = pass(workers, false);
                assert!(filtered == every, "{name} {profile:?} at {workers} workers");
                fewest = fewest.min(sorted);
            }
            if matches!(
                name,
                "sheet" | "snap_sheet" | "noisy_sheet" | "jagged_sheet"
            ) {
                assert!(fewest < all, "{name} {profile:?}: {fewest} of {all} sorted");
            }
            // Chunks never outnumber leaves: 64 workers exceed this fixture's chunks.
            fewer_chunks_than_workers |= captured.tree.stats.leaves < 64;
        }
    }
    assert!(fewer_chunks_than_workers);
}

/// A failure in a later wave is reported for the first failing leaf in DFS order, whatever
/// order the workers met the failures in. Every leaf from the start of the second wave on
/// fails: that first leaf after a delay, every later one at once, so a later leaf of the
/// same wave fails first in time.
#[test]
fn incidence_reports_the_first_failing_leaf_in_order() {
    use crate::mesh_large::{
        config::{Jobs, TreeConfig},
        full,
        hlod::interfaces::{self, FAIL_LEAVES},
        phases::StepProgress,
        records::NodeKind,
    };
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("sheet"), &sheet());
    let mut config = TreeConfig::new(Profile::Balanced).with_leaf_triangles(16);
    config.jobs = Jobs::Fixed(NonZeroUsize::new(1).unwrap());
    let captured = full::capture(&input, &config, &mut || Ok(())).unwrap();
    let sizes: Vec<u64> = captured
        .tree
        .nodes
        .reader()
        .unwrap()
        .map(Result::unwrap)
        .filter(|n| n.kind == NodeKind::Leaf)
        .map(|n| n.end - n.first)
        .collect();
    let leaves = u32::try_from(sizes.len()).unwrap();
    for workers in [1, 2, 4] {
        let waves = interfaces::wave_starts(&sizes, workers);
        assert!(waves.len() > 2, "{workers} workers: {waves:?}");
        let first = u32::try_from(waves[1]).unwrap();
        FAIL_LEAVES.with(|f| {
            *f.borrow_mut() = (first..leaves)
                .map(|leaf| {
                    let delay = if leaf == first { 200 } else { 0 };
                    (leaf, std::time::Duration::from_millis(delay))
                })
                .collect();
        });
        let error = interfaces::build(
            &captured.scratch,
            interfaces::Sorters::uniform(config.sorter(1)),
            &captured.tree.nodes,
            &captured.triangles,
            &captured.corner_depths,
            &captured.lattice,
            &captured.leaf_index,
            workers,
            &|_| Ok(()),
            StepProgress::silent(),
        )
        .err()
        .expect("injected failures");
        FAIL_LEAVES.with(|f| f.borrow_mut().clear());
        assert!(
            error
                .to_string()
                .contains(&format!("injected failure at leaf {first}")),
            "{workers} workers: {error}"
        );
    }
}

/// Tile-592 class: a real simplification leaves the nearest delivered surface
/// too far from an interior point of an original edge. Price that point against
/// every triangle of the packaged root, separately from the producer.
#[test]
fn published_root_covers_an_original_edge_in_the_delivered_glb() {
    let work = tempfile::tempdir().unwrap();
    let mut mesh = grid((12, 12), (0., 12.), (0., 12.), &|_, _| 0., [1.; 4]);
    for (i, p) in mesh.positions.iter_mut().enumerate() {
        let (x, z) = (i / 13, i % 13);
        let height = ((79 * x + 53 * z + 19 * x * z + 333) % 61) as f32;
        let horizontal = |k: usize| {
            if k < 7 {
                k as f32 / 128.
            } else {
                1. + (k - 7) as f32 * 2.
            }
        };
        *p = [
            horizontal(x),
            height / if x < 8 && z < 8 { 64. } else { 1024. },
            horizontal(z),
        ];
    }
    // The diagonal joins (1,7) and (2,6). All input coordinates are dyadic.
    let (a, b) = (20, 32);
    assert!(mesh
        .indices
        .as_chunks::<3>()
        .0
        .iter()
        .any(|face| face.contains(&a) && face.contains(&b)));
    let edge = [mesh.positions[a as usize], mesh.positions[b as usize]];
    let input = write_gltf(&work.path().join("input"), &[mesh]);
    let dir = stage(
        &input,
        &work.path().join("stage"),
        &Run {
            cap: 44,
            leaf_triangles: 32,
            jobs: 2,
            profile: LeafProfile::Quality,
            ..production_nearest_run()
        },
    )
    .unwrap();
    let output = work.path().join("out.3tz");
    mesh_leaves_to_3tz(
        MeshTilesetRequest::new(&dir, &output),
        &RunControl::default(),
    )
    .unwrap();
    let row = rows(&dir.join("proxies.jsonl"))
        .into_iter()
        .find(|r| r["depth"] == 0)
        .unwrap();
    assert_eq!(
        (row["first"].as_u64(), row["end"].as_u64()),
        (Some(0), Some(288))
    );
    let faces = decode(&fs::read(dir.join(row["uri"].as_str().unwrap())).unwrap()).faces;
    let record = work.path().join("witness.json");
    fs::write(
        &record,
        serde_json::to_vec(&json!({
            "sha256":row["sha256"], "edge":edge, "fraction":[7,16], "decoded":faces,
        }))
        .unwrap(),
    )
    .unwrap();
    let result = std::process::Command::new("python3")
        .arg(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("bench/architecture_audit/mesh_hlod/s5/published_edge_witness.py"),
        )
        .arg(output)
        .arg(record)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

/// Every internal cell's row may queue for postorder writing (a built cell waits for its
/// siblings, D): the stage charges each row's bound. Its strings fit their allowance at the
/// largest keys, and the bound stays a few kilobytes.
#[test]
fn a_queued_row_is_charged_within_its_bound() {
    let key = super::store::TileKey {
        first: u64::MAX,
        end: u64::MAX,
        depth: u32::MAX,
        leaf_begin: 0,
        leaf_end: 0,
    };
    assert!(key.uri().len() <= 64, "{}", key.uri());
    let bound = super::queued_row_bytes();
    assert!(bound < 8 << 10, "{bound}");
    assert_eq!(
        super::queued_rows_bytes(1000),
        1000 * bound
            + (256 * std::mem::size_of::<super::store::TileKey>()
                + 2 * super::recovery::FRONTIER * std::mem::size_of::<super::recovery::Input>())
                as u64
    );
}

/// D keeps no vertex on a chord that has an owner under another parent cell earlier in the
/// walk (it may already be final, and waiting to rebuild it would stall the walk); it keeps
/// those on chords shared only with its siblings and later cells. The walk's result is the
/// same for any number of workers.
#[test]
fn a_stalled_cell_keeps_no_vertex_on_a_chord_with_an_earlier_owner_elsewhere() {
    let work = tempfile::tempdir().unwrap();
    let source = grid(
        (64, 64),
        (0., 100.),
        (0., 100.),
        &|_, _| 0.,
        [0.4, 0.5, 0.3, 1.],
    );
    let input = write_gltf(&work.path().join("src"), &[source]);
    // The last depth-1 cell's first child (source rank 6,144 of 8,192): it borders the
    // depth-1 cells before it, and its siblings.
    let run = |jobs| Run {
        leaf_triangles: 64,
        cap: 100,
        jobs,
        mutation: Mutation::KeepAt(2, true, 6144),
        budget: Some(4 << 30),
        ..s2_run()
    };
    let diagnostics = |dir: &Path| -> Value {
        let resources: Value =
            serde_json::from_slice(&fs::read(dir.join("resources.json")).unwrap()).unwrap();
        resources["hlod"]["diagnostics"].clone()
    };
    let many = stage(&input, &work.path().join("many"), &run(4)).unwrap();
    let d = diagnostics(&many);
    assert!(d["kept_vertices"].as_u64().unwrap() > 0, "{d}");
    assert!(d["keep_refused_earlier"].as_u64().unwrap() > 0, "{d}");
    assert_eq!(d["keep_outcomes"], json!({"built": 1}), "{d}");
    assert_eq!(
        d["keep_records"][0]["refusedEarlier"], d["keep_refused_earlier"],
        "{d}"
    );
    assert_eq!(d["omitted_proxies"], 0, "{d}");
    published_and_valid("refused earlier chords", &many, work.path());
    let one = stage(&input, &work.path().join("one"), &run(1)).unwrap();
    assert!(published(&one) == published(&many));
    assert!(audit_semantics(&one) == audit_semantics(&many));
}

/// D: a cell whose whole ladder fails keeps the border vertices P1 could not remove,
/// splitting the chords it shares; the co-owners of those chords build again with the same
/// pieces, so the archive validates with exact seams. Without keeping them the same cell is
/// omitted.
#[test]
fn a_stalled_cell_keeps_its_border_vertices() {
    let work = tempfile::tempdir().unwrap();
    // A flat sheet: cell seams run along grid lines, so the shared chords remove the
    // collinear border points between their ends.
    let source = grid(
        (32, 32),
        (0., 100.),
        (0., 100.),
        &|_, _| 0.,
        [0.4, 0.5, 0.3, 1.],
    );
    let input = write_gltf(&work.path().join("src"), &[source]);
    let run = |keep| Run {
        leaf_triangles: 64,
        cap: 100,
        mutation: Mutation::KeepAt(1, keep, 0),
        budget: Some(4 << 30),
        ..s2_run()
    };
    let diagnostics = |dir: &Path| -> Value {
        let resources: Value =
            serde_json::from_slice(&fs::read(dir.join("resources.json")).unwrap()).unwrap();
        resources["hlod"]["diagnostics"].clone()
    };
    let dir = stage(&input, &work.path().join("keep"), &run(true)).unwrap();
    let d = diagnostics(&dir);
    assert!(d["kept_vertices"].as_u64().unwrap() > 0, "{d}");
    assert!(d["rebuilt_cells"].as_u64().unwrap() > 0, "{d}");
    assert!(d["keep_peak_waiting"].as_u64().unwrap() > 0, "{d}");
    assert!(d["keep_peak_held_triangles"].as_u64().unwrap() > 0, "{d}");
    // The stalled cell is its depth's first in the walk: no chord it splits has an
    // earlier owner.
    assert_eq!(d["keep_refused_earlier"], 0, "{d}");
    assert_eq!(d["keep_outcomes"], json!({"built": 1}), "{d}");
    assert_eq!(d["keep_records"][0]["kept"], d["kept_vertices"], "{d}");
    assert_eq!(d["omitted_proxies"], 0, "{d}");
    published_and_valid("kept border vertices", &dir, work.path());
    let control = stage(&input, &work.path().join("omit"), &run(false)).unwrap();
    let c = diagnostics(&control);
    assert_eq!(c["kept_vertices"], 0, "{c}");
    assert!(c["omitted_proxies"].as_u64().unwrap() > 0, "{c}");
}

#[test]
#[ignore]
fn explore_leaf_sided_chords() {
    let work = tempfile::tempdir().unwrap();
    let source = vec![
        grid(
            (64, 64),
            (0., 50.),
            (0., 100.),
            &|_, _| 0.,
            [0.4, 0.5, 0.3, 1.],
        ),
        grid(
            (1, 64),
            (50., 100.),
            (0., 100.),
            &|_, _| 0.,
            [0.4, 0.5, 0.3, 1.],
        ),
    ];
    let input = write_gltf(&work.path().join("src"), &source);
    for depth in [1u32, 2, 3] {
        for rank in (0..8320u64).step_by(520) {
            let run = Run {
                leaf_triangles: 64,
                cap: 100,
                mutation: Mutation::KeepAt(depth, true, rank),
                budget: Some(4 << 30),
                ..s2_run()
            };
            let dir = work.path().join(format!("d{depth}-r{rank}"));
            let Ok(out) = stage(&input, &dir, &run) else {
                println!("d{depth} r{rank}: stage error");
                continue;
            };
            let r: Value =
                serde_json::from_slice(&fs::read(out.join("resources.json")).unwrap()).unwrap();
            let d = &r["hlod"]["diagnostics"];
            println!(
                "d{depth} r{rank}: records {} omitted {}",
                d["keep_records"], d["omitted_proxies"]
            );
        }
    }
}

/// Root recovery v2: a stalled depth-2 cell (D off) is omitted, and its omission no
/// longer costs the root. Every omitted cell passes up a contract-free stand-in within the
/// cap, the root builds over them and declares version 2 over the whole published frontier,
/// the archive validates, and the output is the same with 1 and 4 workers.
#[test]
fn root_recovery_v2_recovers_the_root_over_stand_ins() {
    let work = tempfile::tempdir().unwrap();
    let source = grid(
        (64, 64),
        (0., 100.),
        (0., 100.),
        &|_, _| 0.,
        [0.4, 0.5, 0.3, 1.],
    );
    let input = write_gltf(&work.path().join("src"), &[source]);
    let run = |jobs| Run {
        leaf_triangles: 64,
        cap: 100,
        jobs,
        mutation: Mutation::KeepAt(2, false, 0),
        budget: Some(4 << 30),
        ..s2_run()
    };
    let on = stage(&input, &work.path().join("j4"), &run(4)).unwrap();
    let one = stage(&input, &work.path().join("j1"), &run(1)).unwrap();
    assert!(published(&on) == published(&one));
    let root = rows(&on.join("proxies.jsonl"))
        .into_iter()
        .find(|r| r["depth"] == 0)
        .expect("v2 builds the root");
    let recovery = &root["recovery"];
    assert_eq!(recovery["version"], 2, "{root}");
    let frontier = recovery["frontier"].as_array().unwrap();
    assert!(
        frontier.len() > 8,
        "a frontier v1 could not take: {recovery}"
    );
    let resources: Value =
        serde_json::from_slice(&fs::read(on.join("resources.json")).unwrap()).unwrap();
    let stand_ins = resources["hlod"]["diagnostics"]["recovery_v2_stand_ins"]
        .as_array()
        .unwrap()
        .clone();
    assert!(!stand_ins.is_empty());
    for s in &stand_ins {
        let triangles = s[3].as_u64().unwrap();
        assert!(triangles > 0 && triangles <= 100, "{s}");
    }
    published_and_valid("root recovery v2", &on, work.path());
}

/// Root recovery v2's frontier children keep their ownership identity however the
/// planner fits the root's document: with a stall at each coarse depth, the archive
/// validates under the production limits and under limits small enough that the root's
/// children leave its document (an implicit root's header would carry no identity).
#[test]
fn a_recovered_roots_frontier_keeps_its_identity_in_any_layout() {
    use crate::{mesh_large::delivery, validate::ExpectedProfile};
    let work = tempfile::tempdir().unwrap();
    let source = grid(
        (64, 64),
        (0., 100.),
        (0., 100.),
        &|_, _| 0.,
        [0.4, 0.5, 0.3, 1.],
    );
    let input = write_gltf(&work.path().join("src"), &[source]);
    for depth in 1..=3 {
        let run = Run {
            leaf_triangles: 64,
            cap: 100,
            mutation: Mutation::KeepAt(depth, false, 0),
            budget: Some(4 << 30),
            ..s2_run()
        };
        let on = stage(&input, &work.path().join(format!("d{depth}")), &run).unwrap();
        let root = rows(&on.join("proxies.jsonl"))
            .into_iter()
            .find(|r| r["depth"] == 0)
            .unwrap();
        assert_eq!(root["recovery"]["version"], 2, "depth {depth}: {root}");
        for (name, limits) in [
            ("production", delivery::plan::LIMITS),
            (
                "small",
                delivery::plan::Limits {
                    objects: 6,
                    records: 24,
                    levels: 3,
                },
            ),
        ] {
            let output = work.path().join(format!("d{depth}-{name}.3tz"));
            let mut file = fs::File::create(&output).unwrap();
            delivery::publish_with_limits(
                &MeshTilesetRequest::new(&on, &output),
                limits,
                &mut file,
                work.path(),
            )
            .unwrap();
            drop(file);
            inspect(ValidationRequest::new(&output).expect_profile(ExpectedProfile::Hlod))
                .unwrap_or_else(|e| panic!("depth {depth} {name}: {e}"));
        }
    }
}

/// Root recovery v2's declaration bound: a root whose scaffold would exceed its bound (here
/// 0) stays omitted, as without recovery, and the stage completes and validates.
#[test]
fn a_root_past_its_declaration_bound_stays_omitted() {
    let work = tempfile::tempdir().unwrap();
    let source = grid(
        (64, 64),
        (0., 100.),
        (0., 100.),
        &|_, _| 0.,
        [0.4, 0.5, 0.3, 1.],
    );
    let input = write_gltf(&work.path().join("src"), &[source]);
    let dir = stage(
        &input,
        &work.path().join("bound"),
        &Run {
            leaf_triangles: 64,
            cap: 100,
            mutation: Mutation::StallPastScaffoldBound(2),
            budget: Some(4 << 30),
            ..s2_run()
        },
    )
    .unwrap();
    let rows = rows(&dir.join("proxies.jsonl"));
    assert!(
        rows.iter().all(|r| r["depth"] != 0),
        "the root stays omitted"
    );
    let manifest: Value =
        serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["hlod"]["omittedByDepth"][0], 1, "{manifest}");
    published_and_valid("declaration bound", &dir, work.path());
}

/// Root recovery v2 over folded sheets: N3's stand-ins admit folds (the layers collapse
/// onto each other). No published tile below declares them, so a tile keeping them
/// declares a fold stage of its own (at least 2) and the validator recounts them. A stall
/// at each depth and cap: the root is recovered and the archive validates.
#[test]
fn stand_ins_over_folded_sheets_declare_the_folds_they_pass_up() {
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(
        &work.path().join("src"),
        &[folded_sheet(48, 5, 0.02, 0.001, 7)],
    );
    let mut folded = 0;
    for (depth, cap) in [(1, 300), (2, 300), (3, 300), (1, 1200), (2, 1200)] {
        let dir = stage(
            &input,
            &work.path().join(format!("d{depth}-{cap}")),
            &Run {
                cap,
                mutation: Mutation::KeepAt(depth, false, 0),
                ..Run::default()
            },
        )
        .unwrap();
        let resources: Value =
            serde_json::from_slice(&fs::read(dir.join("resources.json")).unwrap()).unwrap();
        let stand_ins = resources["hlod"]["diagnostics"]["recovery_v2_stand_ins"].clone();
        folded += stand_ins
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s[4].as_u64().unwrap() > 0)
            .count();
        let root = rows(&dir.join("proxies.jsonl"))
            .into_iter()
            .find(|r| r["depth"] == 0)
            .unwrap_or_else(|| panic!("depth {depth} cap {cap}: no root, {stand_ins}"));
        assert_eq!(root["recovery"]["version"], 2, "{root}");
        published_and_valid(
            &format!("folded stand-ins d{depth}-{cap}"),
            &dir,
            work.path(),
        );
    }
    assert!(
        folded > 0,
        "the fixture must pass folds up through a stand-in"
    );
}

/// A tile over a fold-carrying stand-in declares its folds at stage 2 or above (no
/// published tile below declares them); without stand-in folds, or holding none, its
/// built stage stands.
#[test]
fn folds_from_a_stand_in_are_declared_as_admitted_here() {
    use super::declared_stage;
    assert_eq!(declared_stage(0, true, 5), 2);
    assert_eq!(declared_stage(1, true, 5), 2);
    assert_eq!(declared_stage(3, true, 5), 3);
    assert_eq!(declared_stage(0, true, 0), 0);
    assert_eq!(declared_stage(0, false, 5), 0);
    assert_eq!(declared_stage(1, false, 5), 1);
}

/// The JSON chunk of a GLB.
fn glb_json(glb: &[u8]) -> Value {
    let length = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
    serde_json::from_slice(&glb[20..20 + length]).unwrap()
}

/// `--coarseMode quick`: leaves are byte for byte the ideal bake's; every coarse tile
/// declares itself quick, its surface faces first, and a skirt (its other faces) whose
/// bottom corners lie within the declared length, at most 2 G, of a surface vertex on the
/// surface's open border, under the cap. Ideal tiles declare nothing.
#[test]
fn quick_mode_declares_skirted_coarse_tiles_over_the_same_leaves() {
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &sheet());
    let ideal = stage(&input, &work.path().join("ideal"), &Run::default()).unwrap();
    let quick = stage(
        &input,
        &work.path().join("quick"),
        &Run {
            coarse: CoarseMode::Quick,
            ..Run::default()
        },
    )
    .unwrap();
    assert!(files(&ideal, "leaves") == files(&quick, "leaves"));
    for r in rows(&ideal.join("proxies.jsonl")) {
        let glb = fs::read(ideal.join(r["uri"].as_str().unwrap())).unwrap();
        assert!(glb_json(&glb)["asset"]["extras"]["rustyTiles"]["coarse"].is_null());
        assert!(r["quick"].is_null());
    }
    let quick_rows = rows(&quick.join("proxies.jsonl"));
    assert!(!quick_rows.is_empty());
    let mut skirted = 0;
    for r in &quick_rows {
        let uri = r["uri"].as_str().unwrap();
        let glb = fs::read(quick.join(uri)).unwrap();
        let declared = glb_json(&glb)["asset"]["extras"]["rustyTiles"]["coarse"].clone();
        assert_eq!(declared["mode"], "quick", "{uri}");
        let n = declared["surfaceTriangles"].as_u64().unwrap() as usize;
        let length = declared["skirtLength"].as_f64().unwrap();
        let g = r["constructionError"].as_f64().unwrap();
        assert!((0. ..=2. * g).contains(&length), "{uri}: {length} {g}");
        assert_eq!(r["quick"]["surfaceTriangles"].as_u64(), Some(n as u64));
        // Built without a contract, a quick tile reports the empty one.
        assert_eq!(r["borderEpsilon"], 0., "{uri}");
        assert_eq!(r["terminalLocks"], 0, "{uri}");
        let faces = super::decode::decode(&glb).unwrap().faces;
        assert!(
            n <= faces.len() && faces.len() <= Run::default().cap,
            "{uri}"
        );
        if faces.len() == n {
            assert_eq!(length, 0., "{uri}");
            continue;
        }
        skirted += 1;
        let key = |p: [f32; 3]| p.map(f32::to_bits);
        let mut uses = BTreeMap::<([u32; 3], [u32; 3]), u32>::new();
        for f in &faces[..n] {
            for k in 0..3 {
                let (a, b) = (key(f.p[k]), key(f.p[(k + 1) % 3]));
                *uses.entry((a.min(b), a.max(b))).or_default() += 1;
            }
        }
        let open: Vec<[f32; 3]> = faces[..n]
            .iter()
            .flat_map(|f| f.p)
            .filter(|p| {
                uses.iter()
                    .any(|((a, b), u)| *u == 1 && (*a == key(*p) || *b == key(*p)))
            })
            .collect();
        let surface: BTreeSet<[u32; 3]> = faces[..n].iter().flat_map(|f| f.p.map(key)).collect();
        for f in &faces[n..] {
            assert!(f.p.iter().any(|p| !surface.contains(&key(*p))), "{uri}");
            for p in f.p.iter().filter(|p| !surface.contains(&key(**p))) {
                let near = open
                    .iter()
                    .map(|q| super::skirt::distance(*p, *q))
                    .fold(f64::INFINITY, f64::min);
                assert!(near <= length, "{uri}: {near} > {length}");
            }
        }
    }
    assert!(skirted > 0);
    // Both bakes publish and validate (the quick class for the quick one).
    for (name, dir) in [("ideal", &ideal), ("quick", &quick)] {
        let at = work.path().join(format!("publish-{name}"));
        fs::create_dir_all(&at).unwrap();
        published_and_valid(name, dir, &at);
        // The archive binds its payloads' quick declarations (`rustyTiles.coarseMode`).
        let mut zip =
            zip::ZipArchive::new(fs::File::open(at.join("published.3tz")).unwrap()).unwrap();
        let mut text = String::new();
        std::io::Read::read_to_string(&mut zip.by_name("tileset.json").unwrap(), &mut text)
            .unwrap();
        let tileset: Value = serde_json::from_str(&text).unwrap();
        let declared = &tileset["asset"]["extras"]["rustyTiles"]["coarseMode"];
        if name == "quick" {
            assert_eq!(declared, "quick");
        } else {
            assert!(declared.is_null());
        }
    }
}

/// Quick cells read no border contract: where every contract exceeds its row bound, the
/// cells still build, hang their skirts from their children's shared points, and publish
/// (publication resolves each tile's contract and falls back to an empty one for a quick
/// tile).
#[test]
fn quick_cells_need_no_bounded_contract() {
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &sheet());
    let run = Run {
        coarse: CoarseMode::Quick,
        mutation: Mutation::UnboundedContracts,
        ..Run::default()
    };
    let dir =
        stage(&input, &work.path().join("quick"), &run).unwrap_or_else(|f| panic!("{}", f.error));
    let rows = rows(&dir.join("proxies.jsonl"));
    assert!(rows
        .iter()
        .any(|r| r["quick"]["skirtFaces"].as_u64() > Some(0)));
    assert!(rows
        .iter()
        .filter(|r| r["depth"] != 0)
        .all(|r| r["quick"]["borderPoints"].as_u64() > Some(0)));
    published_and_valid("quick without contracts", &dir, work.path());
}

/// A point component (a source face whose corners coincide) far from the rest: the quick
/// tiles over it keep the same degenerate face the leaf publishes, so its distance does
/// not set their G (S2 still measures it), and the archive validates.
#[test]
fn a_far_point_component_does_not_set_quick_g() {
    let work = tempfile::tempdir().unwrap();
    let mut source = sheet();
    // Three faces of one point each, 40 m above the sheet's far corner.
    source.push(Mesh {
        positions: vec![[95., 40., 95.]; 9],
        indices: (0..9).collect(),
        color: [0.5, 0.5, 0.5, 1.],
    });
    let input = write_gltf(&work.path().join("src"), &source);
    let dir = stage(
        &input,
        &work.path().join("quick"),
        &Run {
            coarse: CoarseMode::Quick,
            ..Run::default()
        },
    )
    .unwrap_or_else(|f| panic!("{}", f.error));
    let worst = rows(&dir.join("proxies.jsonl"))
        .iter()
        .map(|r| r["constructionError"].as_f64().unwrap())
        .fold(0., f64::max);
    assert!(worst < 20., "a coarse tile's G reaches the point: {worst}");
    published_and_valid("far point", &dir, work.path());
}

/// Ideal mode falls back to quick: where the ideal build omits cells (the sheet at cap 30
/// on D11's ladder alone), those cells and every cell above them publish quick tiles; the
/// rest stay ideal and byte-identical to the build without fallback, and nothing is
/// omitted. The archive declares `coarseMode: "ideal"`; without a fallback nothing.
#[test]
fn ideal_mode_falls_back_to_quick_above_failed_cells() {
    let work = tempfile::tempdir().unwrap();
    let input = write_gltf(&work.path().join("src"), &sheet());
    let run = |name: &str, mutation| {
        stage(
            &input,
            &work.path().join(name),
            &Run {
                cap: 30,
                mutation,
                ..Run::default()
            },
        )
        .unwrap_or_else(|f| panic!("{}", f.error))
    };
    let omitting = run("omitting", Mutation::NoReliefNoRecovery);
    let fallback = run("fallback", Mutation::NoRelief);
    let manifest = |dir: &Path| -> Value {
        serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap()
    };
    let (m0, m1) = (manifest(&omitting), manifest(&fallback));
    assert!(m0["hlod"]["omittedProxies"].as_u64().unwrap() > 0);
    assert!(m0["hlod"].get("coarseMode").is_none());
    assert_eq!(m1["hlod"]["omittedProxies"], 0);
    assert_eq!(m1["hlod"]["coarseMode"], "ideal");
    let r0 = rows(&omitting.join("proxies.jsonl"));
    let r1 = rows(&fallback.join("proxies.jsonl"));
    let quick: BTreeSet<(u64, u64)> = r1
        .iter()
        .filter(|r| !r["quick"].is_null())
        .map(|r| (r["first"].as_u64().unwrap(), r["depth"].as_u64().unwrap()))
        .collect();
    assert!(r1.iter().any(|r| r["quick"]["reason"] == "fallback"));
    assert!(r1
        .iter()
        .all(|r| r["quick"].is_null() || r["quick"]["reason"] != "mode"));
    // Every ideal tile of the fallback bake is the omitting bake's tile at that cell.
    for r in r1.iter().filter(|r| r["quick"].is_null()) {
        let same = r0
            .iter()
            .find(|o| o["uri"] == r["uri"])
            .unwrap_or_else(|| panic!("{} only in the fallback bake", r["uri"]));
        assert_eq!(same["sha256"], r["sha256"], "{}", r["uri"]);
    }
    // Upward closed: a quick tile's parent cell (the smallest enclosing published cell) is quick.
    for r in r1.iter().filter(|r| !r["quick"].is_null()) {
        let (first, end, depth) = (
            r["first"].as_u64().unwrap(),
            r["end"].as_u64().unwrap(),
            r["depth"].as_u64().unwrap(),
        );
        if let Some(parent) = r1
            .iter()
            .filter(|p| {
                p["depth"].as_u64().unwrap() < depth
                    && p["first"].as_u64().unwrap() <= first
                    && end <= p["end"].as_u64().unwrap()
            })
            .max_by_key(|p| p["depth"].as_u64().unwrap())
        {
            assert!(
                !parent["quick"].is_null(),
                "{} under ideal {}",
                r["uri"],
                parent["uri"]
            );
        }
    }
    assert!(!quick.is_empty());
}
