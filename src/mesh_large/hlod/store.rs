//! The S1 → S2/S3 handoff: tile identity, final decoded geometry, representative source
//! primitives and the construction, certified and published errors. Also the resident form in
//! which a finished tile waits for its parent; it is leased against the run's memory
//! budget and dropped (lease released) as soon as the parent is built.
pub(crate) mod spill;
use super::interfaces::InterfaceRow;
use crate::mesh_large::{records::Bounds, resources::Lease};
use serde::{Deserialize, Serialize};

/// One tile of the frozen ownership tree: its source rank range, tile depth and DFS leaf
/// interval. `[first, end)` is also the descendant source range S2 samples against.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct TileKey {
    pub first: u64,
    pub end: u64,
    pub depth: u32,
    pub leaf_begin: u32,
    pub leaf_end: u32,
}

impl TileKey {
    /// The archive-stage member name (`delivery::ProxyRow` checks this form).
    pub(crate) fn uri(&self) -> String {
        format!("proxies/f{}-d{}.glb", self.first, self.depth)
    }
}

/// A source primitive (D4): the identity row a coarse triangle's single `source_primitive`
/// feature ID points at. Leaves carry their own exact rows; coarse triangles carry a
/// representative, not ancestry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub(crate) struct SourcePrimitive {
    pub node: u32,
    pub mesh: u32,
    pub primitive: u32,
    pub expanded_ordinal: u64,
    /// Source material ID; `u32::MAX` means none.
    pub material: u32,
}

/// What stopped a parent's reduction (D1 reports the binding constraint).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StoppingBound {
    /// The merged children already fit the cap; the parent is their union.
    Input,
    /// Reduced to the triangle cap (the budget-led target).
    TriangleBudget,
}

/// A finished tile held for its parent: welded vertices with their leaf-canonical decode,
/// triangles over them, one representative source primitive per triangle and the outer
/// interface rows the parent must filter.
#[derive(Debug)]
pub(crate) struct TileGeometry {
    pub key: TileKey,
    /// Per vertex: the finest minimum incident leaf depth among the source vertices welded
    /// into it; its position is a point of that depth's lattice.
    pub ells: Vec<u8>,
    /// Leaf-canonical decode per vertex, unique within the tile (the weld key): what every
    /// leaf holding the vertex publishes.
    pub positions: Vec<[f32; 3]>,
    pub triangles: Vec<[u32; 3]>,
    /// Per triangle: index into `primitives`.
    pub representative: Vec<u32>,
    pub primitives: Vec<SourcePrimitive>,
    /// Outer interface of this tile, one row per shared vertex/edge (`leaf` arbitrary).
    pub interface: Vec<InterfaceRow>,
    /// Geometric error of this tile (leaves: their encoding error): what construction uses.
    pub geometric_error: f64,
    /// Published G (D5 amendment A3): at least the geometric error, the texture term and
    /// every child's published G. Leaves publish their geometric error.
    pub published_error: f64,
    /// Two-sided bound to the original captured range. Leaves use their outward
    /// corresponding-corner displacement.
    pub surface_error: f64,
    /// Empty when the GLB decodes to the construction positions (always true
    /// for leaves). Coarse overrides come from the encoder's GLB readback.
    pub decoded_override: Vec<[f32; 3]>,
    /// Texture-term sums of the published payload.
    pub texture: super::texture_error::Sums,
    /// A quick coarse tile (`--coarseMode quick`, or ideal mode's fallback): its parent
    /// builds quick too, since an ideal build cannot stand over a quick border.
    pub quick: bool,
    /// Admission of this resident record against the stage ledger.
    pub lease: Option<Lease>,
}

/// Proven resident bound per triangle of a held tile (capacities equal lengths after
/// `shrink_to_fit`): at most three vertices per triangle (`u8` depth and `[f32; 3]`
/// canonical position and an optional second decoded position each), the triangle (`[u32; 3]`), its representative (`u32`), at most one
/// `SourcePrimitive` row per triangle, and at most one merged interface row per distinct
/// point and segment it holds (three each per triangle). Rows are merged per item, and a
/// required item is a point or segment of the tile's own triangles.
pub(crate) const HELD_BYTES_PER_TRIANGLE: u64 = 3 * (1 + 12 + 12)
    + 12
    + 4
    + std::mem::size_of::<SourcePrimitive>() as u64
    + 6 * std::mem::size_of::<InterfaceRow>() as u64;
/// Fixed part of a held tile: the record and its vector headers.
const HELD_FIXED_BYTES: u64 = std::mem::size_of::<TileGeometry>() as u64;

impl TileGeometry {
    pub(super) fn delivered_positions(&self) -> &[[f32; 3]] {
        if self.decoded_override.is_empty() {
            &self.positions
        } else {
            &self.decoded_override
        }
    }
    /// The proven bound on a held tile of `triangles` triangles.
    pub(crate) fn charge(triangles: u64) -> u64 {
        triangles
            .saturating_mul(HELD_BYTES_PER_TRIANGLE)
            .saturating_add(HELD_FIXED_BYTES)
    }

    /// The tile's actual footprint: every vector's capacity times its element size.
    pub(crate) fn bytes(&self) -> u64 {
        fn heap<T>(v: &Vec<T>) -> u64 {
            (v.capacity() * std::mem::size_of::<T>()) as u64
        }
        HELD_FIXED_BYTES
            + heap(&self.ells)
            + heap(&self.positions)
            + heap(&self.decoded_override)
            + heap(&self.triangles)
            + heap(&self.representative)
            + heap(&self.primitives)
            + heap(&self.interface)
    }

    /// Refuse a footprint above the admitted bound (the bound is a claim, not a hope).
    pub(crate) fn check_charge(&self) -> Result<u64, crate::JobError> {
        let bytes = self.bytes();
        let bound = Self::charge(self.triangles.len() as u64);
        if bytes > bound {
            return Err(crate::JobError::new(
                crate::JobErrorKind::InvalidState,
                format!(
                    "held tile f{}-d{} occupies {bytes} bytes, above its admitted {bound}",
                    self.key.first, self.key.depth
                ),
            ));
        }
        Ok(bytes)
    }
}

/// Admission per source triangle of reading one leaf (`read_leaf`, which sizes every vector
/// for its worst case up front so none regrows). Its phases, per triangle:
/// - weld: the vertex and triangle vectors (51 bytes), the representative rows and the weld
///   index (`3n` entries of 16 bytes and a control byte in at most `48n/7` buckets, < 117);
/// - representatives: rows, their sorted copy and the indices (index released);
/// - rows: the held layout with the interface reserved at six items (the held bound);
/// - shrinking the interface: the held bound plus its old reservation (6 × 36 bytes).
///
/// The shrink is the peak (the weld's 168 bytes and the representatives' two rows and an
/// index stay below the held bound plus 216, the held bound already holding 271 bytes and a
/// row per triangle): the held bound plus 216 bytes.
pub(crate) const LEAF_READ_BYTES_PER_TRIANGLE: u64 =
    HELD_BYTES_PER_TRIANGLE + 6 * std::mem::size_of::<InterfaceRow>() as u64;
/// Fixed part of reading one leaf: the record and small-table minimums of its hash maps.
pub(crate) const LEAF_READ_FIXED_BYTES: u64 = HELD_FIXED_BYTES + 4096;

/// The handoff of one coarse tile to the error (S2) and appearance (S3) stages: its final
/// decoded geometry (positions exactly as published; S3 charts must leave them fixed),
/// which vertices are outer interface (never moved or removed by any later stage),
/// representative identities and the errors S1 knows.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CoarseTile<'a> {
    pub key: TileKey,
    /// S2 can retain an original rank stream only before a weld changes its positions.
    pub source_is_original: bool,
    /// Indexed, final decoded (published) positions.
    pub decoded: &'a [[f32; 3]],
    pub triangles: &'a [[u32; 3]],
    pub locked: &'a [bool],
    pub representative: &'a [u32],
    pub primitives: &'a [SourcePrimitive],
    /// Decoded bounds of `decoded`.
    pub bounds: Bounds,
    /// Largest published error among the children.
    pub children_error: f64,
    /// meshopt's absolute error estimate of the reduction (0 for an unreduced union). A
    /// lower bound: staged and protected reductions report their largest step, measured
    /// against the previous step, and carrier merges add none. Published G is S2's.
    pub simplifier_error: f64,
    /// Largest move of any vertex from its leaf-canonical decode by the coarse lattice.
    pub encode_displacement: f64,
    pub stopping: StoppingBound,
}

/// Working S2 error used for geometry and appearance construction.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TileError {
    pub geometric_error: f64,
}

/// A quick coarse tile's facts, coordinate-free: how it was reduced, what it dropped, how
/// far S2 found it from the source each way, and its skirt.
#[derive(Clone, Copy, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QuickRow {
    /// Why the tile is quick: `mode` (quick mode), `child` (over a quick child) or
    /// `fallback` (its ideal build failed).
    pub reason: &'static str,
    pub path: &'static str,
    pub components: u64,
    pub zero_area_components: u64,
    pub dropped_components: u64,
    pub max_dropped_component_diameter: f64,
    /// S2's largest distance from a dropped component's samples to the tile.
    pub dropped_component_to_proxy: f64,
    pub source_to_proxy: f64,
    pub proxy_to_source: f64,
    /// The cell's shared border points (its contract interface), none without a contract.
    pub border_points: u64,
    pub surface_triangles: u32,
    pub skirt_faces: u32,
    pub skirt_length: f64,
}

/// The persisted handoff row of one coarse tile (`proxies.jsonl`, postorder). Delivery
/// reads `uri`, `sha256`, `bytes`, `first`, `end`, `depth`, `geometricError` and
/// `primitives`; the rest is the S1 record S2/S3 extend.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HlodRow {
    pub schema_version: u32,
    pub uri: String,
    pub sha256: String,
    pub bytes: u64,
    pub first: u64,
    pub end: u64,
    /// The published cell: its own, or the top of the single-child chain above it.
    pub depth: u32,
    /// The cell it was built and encoded for (its lattice depth).
    pub encoded_depth: u32,
    pub leaf_begin: u32,
    pub leaf_end: u32,
    /// The published G (D5 amendment A3): `texture.error`.
    pub geometric_error: f64,
    /// S2 plus construction floors, before the final-surface and texture policies.
    pub construction_error: f64,
    pub texture: super::texture_error::Published,
    pub certificate: super::certify::Certificate,
    pub error_policy: &'static str,
    pub measurement: super::error::Summary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root_competition: Option<super::root_competition::Receipt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery: Option<super::recovery::Recovery>,
    /// The tile's budgeted nearest searches (`error::NEAREST_STEPS`), exhaustions included.
    pub nearest_search: super::error::SearchStats,
    #[serde(skip)]
    pub error_cpu_seconds: f64,
    #[serde(skip)]
    pub certification_cpu_seconds: f64,
    #[serde(skip)]
    pub error_cpu: super::error::CpuReport,
    pub children_error: f64,
    pub simplifier_error: f64,
    pub encode_displacement: f64,
    /// Rows of the `source_primitive` property table (representatives).
    pub primitives: u32,
    pub gltf_primitives: u32,
    pub triangles: u32,
    pub input_triangles: u32,
    pub stopping_bound: StoppingBound,
    pub protected_faces: u32,
    pub retries: u32,
    #[serde(skip)]
    pub last_resort: bool,
    /// How a retry published it, and its refused proposals by check (`LastResortRecord`).
    #[serde(skip)]
    pub retry: Option<(super::geometry::Retry, [u32; 3])>,
    /// What P1 did for this cell, if it ran (`P1Record`).
    #[serde(skip)]
    pub p1: Option<super::geometry::p1::Report>,
    /// The last-resort stage that built it (1-3) and its declared fold faces.
    #[serde(skip_serializing_if = "is_zero")]
    pub last_resort_stage: u8,
    #[serde(skip_serializing_if = "is_zero")]
    pub fold_faces: u64,
    /// Declared (`asset.extras.rustyTiles.lastResort`): a last resort, or stage 0 over
    /// admitted folds below.
    #[serde(skip_serializing_if = "is_zero")]
    pub declared_folds: bool,
    /// Holds folds a last resort admitted, here or below (its parent may keep them).
    #[serde(skip)]
    pub carries_folds: bool,
    /// Border vertices N3 snapped from an A1 relief hand-over.
    #[serde(skip_serializing_if = "is_zero")]
    pub relief_stuck: u32,
    /// The widest fold's layer separation, against the children (A3, reported).
    #[serde(skip_serializing_if = "is_zero")]
    pub fold_separation: f64,
    pub interface_vertices: u32,
    pub interface_segments: u32,
    /// Simplified faces that landed exactly on an opposite-facing source face (a collapse
    /// across a fold), turned to the source's orientation or dropped beside their twin.
    pub reoriented_faces: u32,
    pub quantized: bool,
    pub bounds: BoundsRow,
    pub appearance: super::appearance::TileAppearance,
    pub terminal_locks: u64,
    pub audit_record: Option<super::audit::Index>,
    /// Sidecar-only links; omitted from the deterministic manifest and client archive.
    #[serde(skip)]
    pub topology_attempts: u32,
    #[serde(skip)]
    pub published_topology_attempt: Option<super::audit::Index>,
    /// A quick coarse tile's facts (`--coarseMode quick`); none for an ideal tile.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quick: Option<QuickRow>,
    pub border_scale: f64,
    pub border_epsilon: f64,
    /// Border relief (A1): the build contract's floor on G and its largest ladder step.
    #[serde(skip_serializing_if = "is_zero")]
    pub relief_floor: f64,
    #[serde(skip_serializing_if = "is_zero")]
    pub relief_step: u32,
    pub topology: super::geometry::TopologyReceipt,
    pub attempted_topology: super::geometry::TopologyReceipt,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub(crate) struct BoundsRow {
    pub min: [f64; 3],
    pub max: [f64; 3],
}

impl From<Bounds> for BoundsRow {
    fn from(b: Bounds) -> Self {
        Self {
            min: b.min.map(f64::from),
            max: b.max.map(f64::from),
        }
    }
}

fn is_zero<T: Default + PartialEq>(n: &T) -> bool {
    *n == T::default()
}
