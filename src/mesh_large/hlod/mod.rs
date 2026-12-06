//! 0.4 HLOD (decision record `docs/architecture/hlod-040-decision.md`, D11/S1b):
//! classic octree HLOD geometry over the frozen ownership tree.
//!
//! Leaves remain byte-identical. Capped immediate children are reconstructed against
//! common depth-wise border contracts, then simplified to at most 8,192 triangles.
//! Source-parameter certificates give identical same-depth edges and mixed-depth gaps
//! bounded by the coarse geometric error / 8. Terminal leaf contacts remain exact.
//! Impossible capped parents publish no content. A complete bounded descendant frontier
//! may recover the ownership root under its declared delivery relation.
//!
//! The stage streams: one spillable incidence pass, then a preorder walk that holds only
//! the tiles waiting for their parent, admitted against the run's declared memory budget
//! (D8) and released as each parent completes. Parents are built by up to `jobs` workers;
//! each is a pure function of its children, so output is identical for any job count or
//! budget. It writes `proxies/` and `proxies.jsonl` (postorder) for H16 delivery. Coarse
//! appearance (S3, [`appearance`]) is fresh content-sized charts
//! baked from the captured source; the error is measured against the source in both
//! directions by S2 (`error`). Omitted cells publish no content or measurement;
//! topology trials may query source geometry, but no appearance work runs for them.
pub(crate) mod appearance;
#[cfg(test)]
mod appearance_tests;
mod audit;
pub(crate) mod bake;
mod borders;
pub(crate) mod certify;
mod charts;
mod cpu_profile;
pub(crate) mod decode;
mod encode;
pub(crate) mod error;
pub(crate) mod forecast;
mod geometry;
pub(crate) mod interfaces;
pub(crate) mod recovery;
mod root_competition;
pub(crate) mod scratch;
pub(crate) mod skirt;
pub(crate) mod source_index;
pub(crate) mod sparse;
pub(crate) mod store;
#[cfg(test)]
mod tests;
pub(crate) mod texture_error;
pub(crate) mod utilisation;
#[cfg(test)]
pub(crate) use tests::test_settings;

pub(crate) use encode::Mutation;

use self::{
    interfaces::{IncidenceStats, InterfaceRow},
    store::{CoarseTile, HlodRow, SourcePrimitive, StoppingBound, TileGeometry, TileKey},
};
use super::{
    capture_sort::{self, SortPlan},
    config::{self, TreeConfig},
    full::FullCaptured,
    phases::{Phase, Phases, Step, StepProgress},
    records::{NodeKind, NodeRecord},
    resources::{self, Ledger, MemoryBudget},
};
use crate::{JobError, JobErrorKind};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::{BufRead, BufWriter, Write},
    path::Path,
    sync::mpsc,
};

/// S3's coarse appearance policy (recorded in the stage manifest).
pub(crate) const APPEARANCE_POLICY: &str = "hlod-s3-fresh-charts: content-sized pages, mask-packed charts isolated through COARSE_ISLAND_ISOLATED_LEVELS mips, at max(1.25 G/16, 1e-5 m), \
     1024 cap, never finer than the source's texel spacing, nearest captured-source bake; per-vertex COLOR_0 or flat factors untextured";

/// Hard published triangle cap of every coarse tile (D1).
pub(crate) const TRIANGLE_CAP: usize = 8192;
/// Runtime, allocator slack and output-writer reserve of the stage. Includes the
/// bounded recovery metadata: <= 8 held descriptors per ready slot and one <= 64 KiB
/// relation. Geometry itself remains separately leased, including returned frontiers.
const STAGE_RESERVE: u64 = 256 << 20;
/// Charged workspace per merged input triangle of one parent job (`m` merged triangles,
/// at most `3m` vertices; held children and the returned output have separate leases).
/// A hash table of `k` entries of `T` bytes uses at most `16k/7` buckets of `T + 1` bytes.
/// Bytes per merged triangle simultaneously live during a protected retry's meshopt call:
/// - merged vertices (key 12, depth 1, position 12, doubled capacity), triangles (12),
///   representatives (24), interface rows (at most six of 36), exact-capacity reference
///   clone (111) and contracted faces (12): `186 + 216 + 111 + 12 = 525`;
/// - cached fold source: `m` faces (44 bytes), `3m` edges (32), `3m` boundary keys (12),
///   including hash-table slack: under 419. Boundary insertion grows by DISTINCT keys;
/// - lock/protection flags (4), keep/rest lists (24), kept vertices (`3m` u32 keys: 34.3),
///   previous and reduced output (24);
/// - `simplify` arrays: dense local map (12), global vertex list (24), indices (12),
///   positions (36), locks (3), destination (12): 99;
/// - meshoptimizer's temporary arrays: per vertex about 100 bytes (adjacency offsets,
///   remap/hash table, wedge, kind, loops, positions, quadric, collapse remap and lock),
///   per index 24 (adjacency edge, collapse, order): 372;
/// - outer opening pins, at most `3m` reference keys: under 89.2.
///
/// These terms total under 1,591. Required interface sets and lost-item repair sets are
/// explicitly released before meshopt. When checking missing items, the cached source,
/// two copies of the required sets (under 522), lost-item vectors (108), base (525),
/// output (12), flags (4) and opening pins (89.2) total under 1,680. Source rehash
/// buckets precede its incidence arrays. Fold checking's sorted incidence array (168)
/// replaces the smaller face-group array; it remains below that query peak.
/// The cached source is explicitly released BEFORE topology comparison/support work,
/// and never escapes the proposal. Contraction retains its original Source through
/// sequential reconstruction attempts, but releases construction indexes before final
/// Source/topology checks. Boundary comparison prunes identical connected union graphs
/// and walks flat adjacency. Complete-parent direct, CDT and recovery controls count
/// those overlapping lifetimes. Contract certificate/terminal storage and construction
/// have a separate explicit allowance below, never borrowed from geometry or S2 space.
/// The 1,700 coefficient is geometry workspace; the complete-parent controls report
/// both it and the combined live contract cost, with meshopt allocations counted.
const JOB_BYTES_PER_TRIANGLE: u64 = 1700;
/// Memory of one finished row queued for postorder writing (`walk`): its `Finished` entry
/// with the boxed row or omission parts it owns (a P1 record, whose stuck list is cleared,
/// a topology receipt, at most `INPUTS²` frontier keys), its map node and its two strings
/// (a payload path under 64 bytes and a SHA-256 hex digest). A row waits for every earlier
/// tile, and a built cell for its siblings (D), so up to every internal cell's row can
/// queue: the stage charges that many (`queued_rows_bytes`). The recovered root's
/// declaration (at most `OMITTED` cells) is charged once beside them.
fn queued_row_bytes() -> u64 {
    use std::mem::size_of;
    (size_of::<Finished>()
        + size_of::<HlodRow>()
        + size_of::<geometry::p1::Report>()
        + size_of::<geometry::TopologyReceipt>()
        + recovery::INPUTS * recovery::INPUTS * size_of::<TileKey>()
        + 64
        + 64
        + 64) as u64
}

/// Every internal cell's queued row (`queued_row_bytes`) and one root declaration: at most
/// `OMITTED` scaffold cells and `FRONTIER` frontier tiles (root recovery v2), and the
/// recovered root's frontier as its job receives it. The omitted cells' frontiers while the
/// walk holds them are leased with the frontier labels (`recovery::LabelUnion`).
fn queued_rows_bytes(internal: u64) -> u64 {
    use std::mem::size_of;
    internal.saturating_mul(queued_row_bytes()).saturating_add(
        (recovery::OMITTED * size_of::<TileKey>()
            + 2 * recovery::FRONTIER * size_of::<recovery::Input>()) as u64,
    )
}
/// Encoded GLB, compression scratch and decoded check copy of one coarse tile.
const JOB_ENCODE_BYTES: u64 = 16 << 20;

/// A tile only a retry of `geometry::build_parent` published: fix 2, staged reduction or a
/// last-resort stage. Stages 1-3 are also declared in their payloads (`DeclaredTile`);
/// fix 2 and staged tiles (stage 0) have only this record.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LastResortRecord {
    /// The cell's first node and published depth (as `DeclaredTile`).
    pub first: u64,
    pub depth: u32,
    /// The last-resort stage that built it (1-3), 0 for fix 2 and staged reduction.
    pub stage: u8,
    /// The build that published it: `p1`, `fix2`, `staged`, `n1`, `n2`, `n3`, `n3Recovery`,
    /// or `rootCandidate` (the root competition's full-cap N3 candidate).
    pub resort: &'static str,
    /// Why the primary build's tile is not published: `contractionStalled` (its border
    /// contraction could not reach the contract), `proposalsRefused` (assessment refused
    /// every proposal), `noProposal` (no proposal fit the cap or the guards) or
    /// `rootCompetition` (it was built, and the root candidate measured a lower G). When
    /// the root candidate replaces a root a retry built, the primary build's reason stays.
    pub reason: &'static str,
    /// The primary build's proposals that assessment refused, by check: decoded positions
    /// (fold or interface guard), unlicensed topology change, S2 controls.
    pub refused_decode: u32,
    pub refused_topology: u32,
    pub refused_controls: u32,
}

/// What P1 did in one cell where it ran, built or omitted (`geometry::p1::Report`): its
/// outcome, work units per pass against the limit, and Steiner rescues made and refused.
/// Deterministic, so runs compare exactly.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct P1Record {
    /// The cell's first node and cell depth.
    pub first: u64,
    pub depth: u32,
    #[serde(flatten)]
    pub(crate) report: geometry::p1::Report,
}

/// D: a cell whose whole ladder failed ran keep rounds (`KEEP_ROUNDS`). Deterministic, so
/// runs compare exactly.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeepRecord {
    /// The cell's first node and cell depth.
    pub first: u64,
    pub depth: u32,
    /// How the rounds ended: `built`; `noStuck` (P1 left no stuck vertex: it proposed
    /// nothing or a refused proposal); `noNewSite` (every stuck vertex left was refused:
    /// see the counts); `contractOverCap`; `assessmentRefused` (P1 proposed with the kept
    /// vertices and assessment refused it); `roundsExhausted`.
    pub outcome: &'static str,
    pub rounds: u32,
    /// Vertices kept, and stuck vertices refused: on a chord with an earlier owner or a leaf
    /// owner under another parent (`Borders::unordered_owner_elsewhere`), by
    /// `Borders::locate`, or past the split tolerance.
    pub kept: u64,
    pub refused_earlier: u64,
    pub refused_leaf: u64,
    pub refused_located: u64,
    pub refused_tolerance: u64,
}

/// A tile declaring `asset.extras.rustyTiles.lastResort` (D1/D11 amendment A2).
#[derive(Clone, Debug, Default, Serialize)]
pub struct DeclaredTile {
    /// The cell's first node and depth (its payload is `proxies/f{first}-d{depth}.glb`).
    pub first: u64,
    pub depth: u32,
    /// The last-resort stage that built it, 0 for a tile keeping admitted folds from below.
    pub stage: u8,
    /// Declared fold faces, recounted by the validators.
    pub fold_faces: u64,
    /// The widest fold's layer separation against its children, in metres (reported).
    pub fold_separation: f64,
    /// Border vertices snapped from an A1 relief hand-over (0 without one).
    pub relief_stuck: u32,
    pub geometric_error: f64,
    pub children_error: f64,
}

/// One parent job's admission for `merged` input triangles: its workspace, encode allowance,
/// S2's source query, measurement and nearest-search workspace, and a cap-sized output.
fn job_charge(merged: u64, settings: &Settings, certificate_bytes: u64) -> u64 {
    merged
        .saturating_mul(JOB_BYTES_PER_TRIANGLE)
        .saturating_add(borders::contract_workspace_bytes(
            (settings.cap as u64).saturating_mul(6),
        ))
        .saturating_add(JOB_ENCODE_BYTES)
        .saturating_add(certificate_bytes)
        .saturating_add(source_index::QUERY_BYTES)
        .saturating_add(error::WORK_BYTES)
        .saturating_add(error::search_bytes(settings.nearest_steps))
        .saturating_add(TileGeometry::charge(settings.cap as u64))
        .saturating_add(root_competition::retained_bytes(settings.cap as u64))
}

fn state(message: impl Into<String>) -> JobError {
    JobError::new(JobErrorKind::InvalidState, message.into())
}
fn resource(message: impl Into<String>) -> JobError {
    JobError::new(JobErrorKind::ResourceLimit, message.into())
}

/// How coarse tiles are built (`mesh --coarseMode`). Leaves are the same in both modes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CoarseMode {
    /// Exact coarse seams: every coarse tile keeps its children's shared border contract
    /// (D11), at the cost of a construction ladder that can omit cells.
    #[default]
    Ideal,
    /// Every coarse tile is its children's surface reduced to the cap with no border
    /// contract, skirted on its shared borders (`geometry::quick`, `skirt`); its G is
    /// measured and certified as for ideal tiles.
    Quick,
}
impl std::str::FromStr for CoarseMode {
    type Err = JobError;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "ideal" => Ok(Self::Ideal),
            "quick" => Ok(Self::Quick),
            _ => Err(JobError::new(
                JobErrorKind::InvalidRequest,
                "coarseMode must be ideal or quick",
            )),
        }
    }
}

/// Stage settings; production uses [`Settings::default`].
#[derive(Clone, Debug)]
pub(crate) struct Settings {
    pub audit_dir: Option<std::sync::Arc<std::path::PathBuf>>,
    pub cap: usize,
    pub coarse: CoarseMode,
    pub mutation: Mutation,
    /// S2's per-query nearest-search budget (`error::NEAREST_STEPS`).
    pub nearest_steps: u64,
    /// S2's sampling schedule; delivery admits only production's outside library tests.
    pub sampling: error::Schedule,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            audit_dir: std::env::var_os("RT_HLOD_AUDIT_DIR").map(|p| std::sync::Arc::new(p.into())),
            ..Self::production()
        }
    }
}

impl Settings {
    /// Production settings without the audit sidecar (no environment read): `mesh-inspect`
    /// builds no tile, so it has nothing to audit.
    pub(crate) fn production() -> Self {
        Self {
            audit_dir: None,
            cap: TRIANGLE_CAP,
            coarse: CoarseMode::Ideal,
            mutation: Mutation::None,
            nearest_steps: error::NEAREST_STEPS,
            sampling: error::Schedule::PRODUCTION,
        }
    }
}

/// D8 admission of the HLOD stage, resolved after capture and before any leaf is built.
#[derive(Clone, Debug, Serialize)]
pub struct HlodMemoryPlan {
    pub budget_bytes: u64,
    /// The budget, capped by detected headroom, less memory-backed scratch.
    pub ceiling_bytes: u64,
    /// Captured metadata, decoded JSON, runtime reserve and stream buffers.
    pub fixed_bytes: u64,
    /// The incidence pass's two live sorters (before the walk), as planned.
    pub incidence_bytes: u64,
    /// The incidence pass's item and endpoint sorts, planned under the budget (D8): the
    /// floor's fan-in, runs grown toward one pass and run writers, within the ledger the
    /// walk has not yet taken. The row sort, whose stream the walk reads, keeps the floor.
    pub incidence_sort: SortPlan,
    /// Workers generating the incidence pass's items: as many as the capture workers that
    /// the ledger holds beside the floor's sorters, at least one.
    pub incidence_jobs: usize,
    /// The sequential walk's worst child window: 8 held tiles per open level.
    pub window_bytes: u64,
    /// One parent job: its workspace plus its output.
    pub job_bytes: u64,
    /// Transient certified-surface workspace inside one admitted parent job.
    pub certificate_workspace_bytes: u64,
    /// The least ceiling admitting the stage; refused below it.
    pub minimum_bytes: u64,
    /// The walk's lease ledger (`ceiling - fixed`).
    pub ledger_bytes: u64,
    /// Coarse texture/chart/mip/codec workspace of one parent job (zero without images).
    pub texture_workspace_bytes: u64,
    /// The vertex-colour path's query state of one job (zero without COLOR_0).
    pub color_workspace_bytes: u64,
    /// Shared decoded source-chain cache (zero without images).
    pub image_cache_bytes: u64,
    /// The stage's one source-image decode slot: the largest image's decode transient and
    /// the chain built from it. Chain loads take turns in it, so it is reserved once for the
    /// stage instead of in every job (zero without images).
    pub decode_bytes: u64,
    /// Index of the sparse source chains the leaf stage cut for the coarse stage
    /// ([`sparse`]); with them the stage decodes no source image and holds no image cache
    /// or decode slot (zero without them).
    pub sparse_index_bytes: u64,
    /// Encoder workspace ceiling of one coarse page.
    pub page_bytes: u64,
    /// Encoded page bytes one coarse tile may publish (admitted twice: pages and GLB).
    pub tile_page_bytes: u64,
    pub jobs: u64,
    pub jobs_limited_by: &'static str,
}

/// The appearance part of one parent job and the image cache bounds.
struct AppearancePlan {
    texture: u64,
    /// The stage's decode slot ([`HlodMemoryPlan::decode_bytes`]).
    decode: u64,
    color: u64,
    page: u64,
    tile_pages: u64,
    cache_floor: u64,
    cache_total: u64,
}

/// Charged bytes per page texel of the bake: its covered-texel record and raster owner
/// flag. Points, hits, frames and sample requests are per chunk ([`CHUNK_BYTES`]).
const QUERY_BYTES_PER_TEXEL: u64 = 24;
/// One bake chunk's points, hits, source frames, requests and levels of detail.
const CHUNK_BYTES: u64 = bake::CHUNK as u64 * 160;

/// Production worker selection, separate from host detection so archived capture
/// ownership can exercise auto admission without launching workers or a corpus bake.
fn worker_admission(
    available: u64,
    job: u64,
    jobs: config::Jobs,
    cores: u64,
) -> (u64, &'static str) {
    let requested = match jobs {
        config::Jobs::Auto => cores,
        config::Jobs::Fixed(n) => n.get() as u64,
    };
    let fit = (available / job.max(1)).max(1);
    if fit < requested.min(cores) {
        (fit, "memory")
    } else if requested < cores {
        (requested, "request")
    } else {
        (cores, "cores")
    }
}

fn chart_workspace(edge: u32, cap: usize) -> u64 {
    charts::workspace_bytes(
        edge,
        appearance::TILE_TEXELS.max(appearance::FACE_TEXELS * cap as u64),
        cap as u64,
    )
}

/// The stage's decode slot ([`HlodMemoryPlan::decode_bytes`]), with the largest chain alone
/// (the image cache's floor): 16 bytes per texel of the largest image (decoder output, RGBA
/// and chain build copy), the largest encoded image at its actual length (a different image
/// when that is larger), and the largest chain.
fn source_decode_bytes(images: &[crate::gltf_source::source::ImageInfo]) -> (u64, u64) {
    let largest = images
        .iter()
        .map(|i| (u64::from(i.width), u64::from(i.height)))
        .max_by_key(|(w, h)| w * h)
        .unwrap_or((0, 0));
    let largest_chain = bake::chain_bytes(largest.0 as u32, largest.1 as u32);
    let largest_encoded = images.iter().map(|i| i.encoded_bytes).max().unwrap_or(0);
    let decode = (largest.0 * largest.1)
        .saturating_mul(16)
        .saturating_add(largest_encoded)
        .saturating_add(largest_chain);
    (decode, largest_chain)
}

fn appearance_plan(
    captured: &FullCaptured,
    profile: config::Profile,
    cap: usize,
    sparse: bool,
) -> Result<AppearancePlan, JobError> {
    let layout = captured.triangles.layout().0;
    let colors = layout & super::attributes::COLOR != 0;
    // Vertex-colour queries: at most three per coarse triangle (the source query's own
    // bounded cache is charged with S2's measurement).
    let color = if colors {
        (cap as u64).saturating_mul(3 * QUERY_BYTES_PER_TEXEL)
    } else {
        0
    };
    if captured.image_info.is_empty() {
        return Ok(AppearancePlan {
            texture: 0,
            decode: 0,
            color,
            page: 0,
            tile_pages: 0,
            cache_floor: 0,
            cache_total: 0,
        });
    }
    let edge = appearance::MAX_PAGE_EDGE;
    let texels = u64::from(edge) * u64::from(edge);
    let slots = captured
        .materials
        .iter()
        .map(|m| m.bindings().count() as u64)
        .max()
        .unwrap_or(0)
        .max(1);
    let page = appearance::page_charge([edge, edge], slots, profile)?;
    let (decode, largest_chain) = source_decode_bytes(&captured.image_info);
    // One group's page workspace at a time, plus the tile's delivered pages and the GLB
    // being assembled from them (each at most `tile_pages`).
    let tile_pages =
        appearance::tile_page_bytes(slots, captured.materials.len() as u64, cap as u64);
    let texture = texels
        .saturating_mul(QUERY_BYTES_PER_TEXEL)
        .saturating_add(CHUNK_BYTES)
        .saturating_add(chart_workspace(edge, cap))
        .saturating_add(tile_pages.saturating_mul(2))
        .saturating_add(page)
        // The chain reader a worker holds while sampling; the decode itself is the stage's
        // one slot, not every job's.
        .saturating_add(if sparse {
            sparse::READER_BYTES
        } else {
            bake::CHAIN_READER_BYTES
        });
    // Sampling the leaf stage's sparse chains decodes and caches no source image.
    if sparse {
        return Ok(AppearancePlan {
            texture,
            decode: 0,
            color,
            page,
            tile_pages,
            cache_floor: 0,
            cache_total: 0,
        });
    }
    let cache_total = super::image_tiles::bound(captured, false);
    Ok(AppearancePlan {
        texture,
        decode,
        color,
        page,
        tile_pages,
        cache_floor: largest_chain.min(cache_total),
        cache_total,
    })
}

/// Plan the stage for `captured` under `budget`; refuses when one job cannot fit.
/// `sparse_index` is the index of the leaf stage's sparse chains, when the coarse stage
/// samples them instead of decoding its sources.
pub(crate) fn plan(
    captured: &FullCaptured,
    config: &TreeConfig,
    budget: &MemoryBudget,
    settings: &Settings,
    sparse_index: Option<u64>,
) -> Result<HlodMemoryPlan, JobError> {
    let cap = settings.cap;
    let leaf_cap = config.leaf_triangles();
    let held = TileGeometry::charge(leaf_cap.max(cap as u64));

    // Held children of the open path, plus the read transient of the one leaf being read
    // (its lease shrinks to the held footprint once read).
    let read = leaf_cap
        .saturating_mul(store::LEAF_READ_BYTES_PER_TRIANGLE)
        .saturating_add(store::LEAF_READ_FIXED_BYTES);
    let window = held
        .saturating_mul(8)
        .saturating_add(read.saturating_sub(held));
    // S3's donor search (its resolve state and a local surface) and appearance workspace
    // ride on S1/S2's job.
    let appearance = appearance_plan(captured, config.profile, cap, sparse_index.is_some())?;
    let max_children = leaf_cap.max(cap as u64).saturating_mul(8);
    let certificate_workspace_bytes =
        certify::workspace(max_children, cap, captured.triangles.len());
    let job = job_charge(max_children, settings, certificate_workspace_bytes)
        .saturating_add(held.saturating_mul(8))
        .saturating_add(bake::RESOLVE_BYTES)
        .saturating_add(bake::LOCAL_BYTES)
        .saturating_add(appearance.texture)
        .saturating_add(appearance.color);
    let sorter = config.sorter(1);
    let leaves = captured.tree.stats.leaves;
    let incidence_need = |sorters, workers| {
        interfaces::memory_need(sorters, leaf_cap, leaves, workers)
            .max(borders::memory_need(sorter))
    };
    // The floor: what the stage's minimum is computed with (one item worker).
    let incidence = incidence_need(interfaces::Sorters::uniform(sorter), 1);
    let buffer = config.sort.buffer_bytes as u64;
    // Five sequence readers plus the interface stream's merge buffers.
    let streams = buffer
        .saturating_mul(5)
        .saturating_add((config.sort.fan_in as u64 + 1).saturating_mul(buffer));
    // Captured metadata, the source document and the leaves' occupancy masks.
    let fixed = captured
        .resident_bytes()
        .saturating_add(STAGE_RESERVE)
        .saturating_add(queued_rows_bytes(captured.tree.stats.internal))
        .saturating_add(captured.images.len() as u64 * super::image_tiles::IMAGE_METADATA_BYTES)
        .saturating_add(source_index::build_bytes(captured.triangles.len()))
        .saturating_add(borders::WALK_CACHE_BYTES)
        .saturating_add(sparse_index.unwrap_or(0))
        // Publication resolves one contract while admitted worker jobs remain live.
        .saturating_add(borders::contract_workspace_bytes(
            (settings.cap as u64).saturating_mul(6),
        ))
        .saturating_add(streams);
    let root = error::root_bytes(1, settings.nearest_steps);
    let minimum = fixed.saturating_add(
        incidence.max(
            window
                .saturating_add(job)
                // The root's job also holds one measurement batch.
                .saturating_add(root)
                .saturating_add(appearance.cache_floor)
                .saturating_add(appearance.decode),
        ),
    );
    // Memory-backed scratch charges the image tiles only when the plan's cache cannot
    // hold every chain (nothing spills otherwise), so such a run plans as on develop.
    let plan_with = |image_tiles: bool| -> Result<HlodMemoryPlan, JobError> {
        let mut tmpfs = if captured.scratch.memory_backed() {
            memory_backed_need(captured, config, settings.cap, image_tiles)?
        } else {
            0
        };
        if let Some(path) = &settings.audit_dir {
            if audit::memory_backed(path)? {
                tmpfs = tmpfs.saturating_add(audit::admitted_bound(
                    audit::bound(
                        captured
                            .triangles
                            .len()
                            .saturating_mul(6)
                            .saturating_mul(u64::from(captured.tree.stats.height)),
                        captured.tree.stats.nodes,
                        captured
                            .triangles
                            .len()
                            .checked_mul(u64::from(captured.tree.stats.height))
                            .ok_or_else(|| resource("audit triangle-depth bound overflows"))?,
                    )
                    .ok_or_else(|| resource("audit memory bound overflows"))?,
                    true,
                ));
            }
        }
        let ceiling = budget
            .ceiling(config::available_memory())
            .saturating_sub(tmpfs);
        if ceiling < minimum {
            return Err(resource(format!(
                "HLOD stage needs at least {minimum} bytes (fixed {fixed}, incidence {incidence}, \
             child window {window}, one parent job {job}, the root's measurement batch \
             {root}) but the memory budget allows \
             {ceiling} (budget {}, memory-backed scratch {tmpfs})",
                budget.resolved_bytes
            )));
        }
        let ledger = ceiling - fixed;
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get()) as u64;
        // D8: the incidence pass runs before the walk takes any lease, so its item and
        // endpoint sorts may grow into the whole ledger. Their fan-in stays the floor's, at
        // which every staged scratch bound only shrinks as runs grow (`interfaces`), so no
        // free-space admission refuses what the floor would admit.
        let blocked = if captured.scratch.memory_backed() {
            Some("memory_backed_scratch")
        } else if config::available_memory().is_none() {
            Some("unknown_memory")
        } else {
            None
        };
        #[cfg(test)]
        let blocked = blocked.or((!config.test_sort_plan).then_some("floor"));
        let workers = match config.jobs {
            config::Jobs::Auto => cores,
            config::Jobs::Fixed(n) => (n.get() as u64).min(cores),
        };
        // Item workers: as many as the ledger holds at the floor's sorters, at least one.
        let incidence_jobs = (1..=workers.max(1))
            .rev()
            .find(|&w| incidence_need(interfaces::Sorters::uniform(sorter), w) <= ledger)
            .unwrap_or(1);
        let (_, incidence_sort) = capture_sort::plan(
            config.sort,
            &interfaces::sort_loads(captured.triangles.len()),
            blocked,
            usize::try_from(workers.saturating_sub(1)).unwrap_or(0),
            &[config.sort.fan_in],
            |shared| {
                let items = crate::spill::SortConfig {
                    run_bytes: (shared.run_bytes / 2).max(1),
                    jobs: 1,
                    ..shared
                };
                incidence_need(
                    interfaces::Sorters {
                        items,
                        rows: sorter,
                    },
                    incidence_jobs,
                ) <= ledger
            },
        );
        let incidence_bytes = incidence_need(
            interfaces::Sorters {
                items: incidence_sort.sorter(1),
                rows: sorter,
            },
            incidence_jobs,
        );
        // The decode slot is carved out of the ledger once; jobs share what remains.
        let shared = (ledger - window).saturating_sub(appearance.decode);
        let (jobs, limited_by) = worker_admission(
            shared.saturating_sub(appearance.cache_floor),
            job,
            config.jobs,
            cores,
        );
        // The cache takes what the admitted jobs leave, up to every chain, at least its floor.
        let image_cache = if appearance.cache_floor == 0 {
            0
        } else {
            appearance.cache_total.min(
                shared
                    .saturating_sub(jobs.saturating_mul(job))
                    .max(appearance.cache_floor),
            )
        };
        Ok(HlodMemoryPlan {
            budget_bytes: budget.resolved_bytes,
            ceiling_bytes: ceiling,
            fixed_bytes: fixed,
            incidence_bytes,
            incidence_sort,
            // At most `workers`, itself at most the platform's core count.
            incidence_jobs: usize::try_from(incidence_jobs)
                .map_err(|_| resource("incidence worker count overflow"))?,
            window_bytes: window,
            job_bytes: job,
            certificate_workspace_bytes,
            minimum_bytes: minimum.saturating_add(tmpfs),
            ledger_bytes: ledger,
            texture_workspace_bytes: appearance.texture,
            color_workspace_bytes: appearance.color,
            image_cache_bytes: image_cache,
            decode_bytes: appearance.decode,
            sparse_index_bytes: sparse_index.unwrap_or(0),
            page_bytes: appearance.page,
            tile_page_bytes: appearance.tile_pages,
            jobs,
            jobs_limited_by: limited_by,
        })
    };
    let plan = plan_with(false)?;
    if !captured.scratch.memory_backed() || plan.image_cache_bytes >= appearance.cache_total {
        return Ok(plan);
    }
    plan_with(true)
}

/// What the stage records in the leaf manifest (deterministic for a given input).
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HlodReport {
    pub schema_version: u32,
    pub method: &'static str,
    pub error_policy: &'static str,
    pub appearance: &'static str,
    pub triangle_cap: u64,
    /// `quick` when every coarse tile is quick (`--coarseMode quick`), `ideal` when ideal
    /// mode published quick tiles (fallbacks and the cells above them), absent otherwise.
    /// Delivery declares it in `tileset.json` (`rustyTiles.coarseMode`), which binds the
    /// payloads' quick declarations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coarse_mode: Option<&'static str>,
    pub tiles: u64,
    pub triangles: u64,
    pub max_triangles: u64,
    pub input_triangles: u64,
    pub stopped_by_input: u64,
    pub stopped_by_triangle_budget: u64,
    pub tiles_with_protected_faces: u64,
    pub protected_faces: u64,
    pub retries: u64,
    #[serde(skip)]
    pub last_resort_tiles: u64,
    #[serde(skip)]
    pub last_resort_stages: [u64; 3],
    #[serde(skip)]
    pub fold_faces: u64,
    #[serde(skip)]
    pub declared_tiles: Vec<DeclaredTile>,
    #[serde(skip)]
    pub quick: Option<QuickDiagnostics>,
    /// Every tile only a retry published, in walk order (`LastResortRecord`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub last_resort_records: Vec<LastResortRecord>,
    /// Every cell where P1 ran, in walk order (`P1Record`); reported in the diagnostics.
    #[serde(skip)]
    pub p1_records: Vec<P1Record>,
    /// D: border vertices cells kept (splitting their chords), and cells built again with
    /// their chords' final splits; reported in the diagnostics.
    #[serde(skip)]
    pub kept_vertices: u64,
    #[serde(skip)]
    pub rebuilt_cells: u64,
    /// D: the most built cells waiting for their chords' co-owners at once, and the most
    /// triangles they held at once; reported in the diagnostics.
    #[serde(skip)]
    pub keep_peak_waiting: u64,
    #[serde(skip)]
    pub keep_peak_held_triangles: u64,
    /// Root recovery v2: every stand-in attempt (`StandInAttempt`); in the diagnostics.
    #[serde(skip)]
    pub recovery_v2_stand_ins: Vec<StandInAttempt>,
    /// D: stuck vertices it did not keep because their chord has an owner under another
    /// parent cell that comes earlier in the walk (`Borders::unordered_owner_elsewhere`).
    #[serde(skip)]
    pub keep_refused_earlier: u64,
    /// D: every cell's keep rounds (`KeepRecord`); reported in the diagnostics.
    #[serde(skip)]
    pub keep_records: Vec<KeepRecord>,
    /// D: cells built again that were omitted then, and kept sites the final split of their
    /// chord dropped; reported in the diagnostics.
    #[serde(skip)]
    pub rebuilt_omitted: u64,
    #[serde(skip)]
    pub keep_dropped_at_settle: u64,
    /// Content-less cells (omitted coarse tiles), by cell depth, and of them the sources:
    /// cells whose exact interface (or topology plain simplification cannot reduce) needs
    /// more triangles than the cap. Includes propagation and pass-through cells. A declared
    /// recovery may splice these construction omissions out of the delivery tree; they
    /// remain in this receipt and the audit sidecar.
    pub omitted_proxies: u64,
    pub omission_sources: u64,
    pub omitted_by_depth: Vec<u64>,
    /// The largest merged input of any parent job (at most eight capped children).
    pub max_job_input_triangles: u64,
    /// Simplified faces kept on their source orientation (`geometry::orient`).
    pub reoriented_faces: u64,
    pub interface_segments: u64,
    pub interface_vertices: u64,
    pub borders_by_depth: Vec<borders::DepthReceipt>,
    pub audit: Option<audit::Summary>,
    pub quantized_tiles: u64,
    pub float_tiles: u64,
    pub bytes: u64,
    /// Internal cells with a single child that fits the cap: the parent would be that
    /// child again, so the cell publishes no content and the child stands for it.
    pub pass_through: u64,
    pub max_error_by_depth: Vec<f64>,
    pub incidence: IncidenceStats,
    pub error_measurement: error::ErrorReport,
    #[serde(skip)]
    pub error_cpu_seconds: f64,
    #[serde(skip)]
    pub error_cpu: error::CpuReport,
    #[serde(skip)]
    pub error_cpu_by_depth: Vec<f64>,
    #[serde(skip)]
    pub certification_cpu_by_depth: Vec<f64>,
    #[serde(skip)]
    pub root_competition_cpu_seconds: f64,
    #[serde(skip)]
    pub root_competition_timing: root_competition::Timing,
    /// Coarse appearance per tile depth (S3).
    pub appearance_by_depth: Vec<DepthAppearance>,
    /// D5 amendment A3: published G raised above geometric G.
    pub texture_error: TextureReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery: Option<recovery::Recovery>,
}

/// D5 amendment A3 counts: tiles whose published G the texture term set, those raised
/// only to stay at or above a child's published G, and the largest G'/G.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TextureReport {
    pub rule: texture_error::Rule,
    pub refinable: u64,
    pub raised_by_texture: u64,
    pub raised_by_children: u64,
    pub max_raise: f64,
    pub root_raised: bool,
}

/// Coarse appearance of one tile depth: page texels, achieved against requested spacing
/// (`max(1.25·G/16, 1e-5 m)`) and cap hits.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DepthAppearance {
    pub depth: u32,
    pub tiles: u64,
    pub textured_tiles: u64,
    pub vertex_color_tiles: u64,
    pub pages: u64,
    pub layout_texels: u64,
    pub page_texels: u64,
    pub covered_texels: u64,
    /// Exact nearest searches of the bake (the rest kept a recent donor).
    pub searches: u64,
    pub donor_reads: u64,
    pub capped_tiles: u64,
    /// Tiles whose page density the source's own texel spacing set (not `1.25·G/16`).
    pub source_limited_tiles: u64,
    pub escalated_pages: u64,
    /// Pages delivered as the exact level-0 PNG.
    pub png_pages: u64,
    /// Donor searches that ran out of budget (best candidate so far used).
    pub donor_budget_exhausted: u64,
    /// Donor searches that began from their greedy seed (no candidate yet).
    pub donor_seeded: u64,
    /// Most steps one donor search took.
    pub donor_search_steps_max: u64,
    pub requested_spacing_min: f64,
    pub requested_spacing_max: f64,
    pub achieved_spacing_min: f64,
    pub achieved_spacing_max: f64,
    /// Mean of achieved / requested spacing over textured tiles (1 when uncapped).
    pub mean_spacing_ratio: f64,
}

/// Quick coarse tiles (`--coarseMode quick`), coordinate-free, in the run report.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QuickDiagnostics {
    pub tiles: u64,
    /// Tiles by reduction path (`geometry::quick::Path`).
    pub paths: BTreeMap<&'static str, u64>,
    /// Tiles by why they are quick: `mode`, `child` (over a quick child) or `fallback`.
    pub reasons: BTreeMap<&'static str, u64>,
    /// Ideal mode's fallbacks (cells whose ideal build failed) at each depth.
    pub fallbacks_by_depth: Vec<u64>,
    pub surface_triangles: u64,
    pub skirt_faces: u64,
    /// Quick tiles with no point shared outside their cell (the root), so no skirt.
    pub tiles_without_border: u64,
    pub dropped_components: u64,
    /// The largest construction G of a quick tile at each depth.
    pub g_max_by_depth: Vec<f64>,
    /// The tiles whose G rose most above their children's, largest first (at most
    /// `QUICK_RISES`): what each lost and where S2 found the distance.
    pub largest_rises: Vec<QuickRise>,
}
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QuickRise {
    pub depth: u32,
    pub children_error: f64,
    pub geometric_error: f64,
    pub input_triangles: u32,
    #[serde(flatten)]
    pub tile: store::QuickRow,
}
const QUICK_RISES: usize = 16;
impl QuickDiagnostics {
    fn add(&mut self, row: &HlodRow, q: &store::QuickRow) {
        self.tiles += 1;
        *self.paths.entry(q.path).or_default() += 1;
        *self.reasons.entry(q.reason).or_default() += 1;
        if q.reason == "fallback" {
            let d = row.encoded_depth as usize;
            if self.fallbacks_by_depth.len() <= d {
                self.fallbacks_by_depth.resize(d + 1, 0);
            }
            self.fallbacks_by_depth[d] += 1;
        }
        self.surface_triangles += u64::from(q.surface_triangles);
        self.skirt_faces += u64::from(q.skirt_faces);
        self.tiles_without_border += u64::from(q.border_points == 0);
        self.dropped_components += q.dropped_components;
        let d = row.encoded_depth as usize;
        if self.g_max_by_depth.len() <= d {
            self.g_max_by_depth.resize(d + 1, 0.);
        }
        self.g_max_by_depth[d] = self.g_max_by_depth[d].max(row.construction_error);
        let rise = |r: &QuickRise| r.geometric_error - r.children_error;
        let new = QuickRise {
            depth: row.encoded_depth,
            children_error: row.children_error,
            geometric_error: row.construction_error,
            input_triangles: row.input_triangles,
            tile: *q,
        };
        let at = self
            .largest_rises
            .partition_point(|r| rise(r) >= rise(&new));
        if at < QUICK_RISES {
            self.largest_rises.insert(at, new);
            self.largest_rises.truncate(QUICK_RISES);
        }
    }
}

/// Run facts of the stage outside the deterministic manifest.
#[derive(Clone, Debug, Default, Serialize)]
pub struct HlodDiagnostics {
    pub audit: Option<audit::FileReceipt>,
    /// Quick coarse tiles; none in ideal mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) quick: Option<QuickDiagnostics>,
    pub(crate) borders_by_depth: Vec<borders::DepthReceipt>,
    /// Published content-less cells and the cap failures that originated them.
    pub omitted_proxies: u64,
    pub omission_sources: u64,
    /// One entry per captured tree depth, including depths with no omissions.
    pub omitted_by_depth: Vec<u64>,
    pub tiles: u64,
    /// Tiles only the last-resort build fit (`geometry::build_parent`).
    pub last_resort_tiles: u64,
    /// Of them, tiles stages N1, N2 and N3 built (D1/D11 amendment A2), and the fold
    /// faces they declare.
    pub last_resort_stages: [u64; 3],
    pub fold_faces: u64,
    /// Every tile declaring `lastResort` (stage 0: it keeps admitted folds from below).
    pub declared_tiles: Vec<DeclaredTile>,
    /// Every tile only a retry published, declared or not (`last_resort_tiles` of them).
    pub last_resort_records: Vec<LastResortRecord>,
    /// Every cell where P1 ran, built or omitted (`P1Record`).
    pub p1_records: Vec<P1Record>,
    /// Root recovery v2 (research): every stand-in attempt (first, depth, input
    /// triangles, stand-in triangles or 0).
    pub recovery_v2_stand_ins: Vec<StandInAttempt>,
    /// D: border vertices kept, and cells built again with their chords' final splits.
    pub kept_vertices: u64,
    pub rebuilt_cells: u64,
    /// D: the most cells waiting for their chords' co-owners at once, and the most
    /// triangles (outputs and children) they held at once.
    pub keep_peak_waiting: u64,
    pub keep_peak_held_triangles: u64,
    /// D: stuck vertices not kept because their chord has an earlier owner elsewhere.
    pub keep_refused_earlier: u64,
    /// D: every cell's keep rounds (`KeepRecord`), and their count by outcome.
    pub keep_records: Vec<KeepRecord>,
    pub keep_outcomes: BTreeMap<&'static str, u64>,
    /// D: cells built again that were omitted then (a sibling's split pushed them over the
    /// cap or stalled P1), and kept sites the final split of their chord dropped.
    pub rebuilt_omitted: u64,
    pub keep_dropped_at_settle: u64,
    pub jobs: u64,
    /// Whole-process user+system CPU seconds of the stage (incidence, walk, encoding).
    pub cpu_seconds: Option<f64>,
    pub incidence_cpu_seconds: Option<f64>,
    /// Source-index construction plus summed worker-thread measurement/identity CPU.
    pub error_cpu_seconds: Option<f64>,
    pub error_cpu: error::CpuReport,
    /// Summed worker S2 CPU seconds by encoded depth (index construction excluded).
    pub error_cpu_by_depth: Vec<f64>,
    /// Worker CPU seconds preparing the reference and certifying both decoded directions.
    /// Indexed by encoded depth, absent without a thread CPU clock.
    pub certification_cpu_by_depth: Option<Vec<f64>>,
    pub root_competition_cpu_seconds: f64,
    pub root_competition_timing: root_competition::Timing,
    pub error_measurement: error::ErrorReport,
    pub wall_seconds: f64,
    pub incidence_scratch_peak_bytes: u64,
    /// The incidence pass's staged scratch declarations (its declared bound is their
    /// largest) against which that peak is checked as the pass returns.
    pub incidence_scratch: interfaces::ScratchPhases,
    /// The largest admission of each walk scratch component (`scratch::ScratchLedger`: S2's
    /// source index, S3 pages and charts, ...).
    pub scratch_components: std::collections::BTreeMap<&'static str, u64>,
    /// Peak combined file lengths of the append-only source index, after compression.
    pub source_index_stored_bytes: u64,
    /// The stage's scratch peak from the incidence pass's start to the walk's end, and its
    /// bound: the incidence pass's own, or the walk's base plus its largest simultaneous
    /// admission, whichever is larger.
    pub stage_scratch_peak_bytes: u64,
    pub stage_scratch_bound_bytes: u64,
    /// Exact repeats the coarse ladder skipped (`RepeatReuse`).
    pub repeat_reuse: RepeatReuse,
    /// Highest simultaneously leased bytes of the walk's ledger.
    pub lease_peak_bytes: u64,
    pub held_spill: store::spill::Stats,
    pub ledger_bytes: u64,
    /// Summed worker seconds of coarse charts, source queries, sampling and page encoding.
    pub appearance_seconds: appearance::Timing,
    pub image_cache: bake::CacheStats,
    /// Sparse chain tiles the coarse jobs decoded (zero when they sampled decoded sources).
    pub sparse_tile_decodes: u64,
    /// The manifest's per-depth appearance summary, repeated for the run report.
    pub appearance_by_depth: Vec<DepthAppearance>,
    /// D5 amendment A3 counts, repeated for the run report.
    pub(crate) texture_error: TextureReport,
    /// The coarse walk's worker use by cell depth: busy and idle worker seconds and the
    /// slowest cell's share of each depth's wall time (#343).
    pub walk_utilisation: utilisation::WalkUtilisation,
}

pub(crate) struct HlodInput<'a> {
    pub stage: &'a Path,
    pub captured: &'a FullCaptured,
    pub config: &'a TreeConfig,
    pub plan: &'a HlodMemoryPlan,
    pub settings: &'a Settings,
    pub phases: &'a Phases<'a>,
    /// The leaf stage's sparse source chains, exactly when the plan was made with them.
    pub sparse: Option<&'a sparse::Chains>,
}

/// One closed frame (a parent whose subtree has been read), in postorder.
#[derive(Clone)]
struct Closed {
    id: u64,
    seq: u64,
    key: TileKey,
    children: Vec<u64>,
    /// The cell's only child is a leaf (which cannot stand for it): the parent is reduced
    /// to half its input, so it is a genuinely coarser level, not a copy of the leaf.
    single_leaf: bool,
    ownership_root: bool,
    recover: bool,
    /// Root recovery v2: an omitted cell that only builds its stand-in (no own build).
    stand_in_only: bool,
    /// Root recovery v2: the published frontier below the recovered root (its relation),
    /// or a stand-in-only cell's own built children.
    frontier: Vec<recovery::Input>,
    /// Root recovery v2: each stand-in child's surviving frontier labels, by its key.
    stand_in_labels: Vec<(TileKey, Vec<(recovery::Canon, recovery::Label)>)>,
    /// Root recovery v2: the walk's union of frontier labels, for the recovered root's
    /// drop count.
    label_union: Option<std::sync::Arc<recovery::LabelUnion>>,
    /// Root recovery v2 was given up for this walk (its labels outgrew the budget): an
    /// omitted cell builds no stand-in.
    v2_off: bool,
    /// Root recovery v2: a stand-in among its inputs holds fold faces (N3 admits them). The
    /// cell keeps them as input (`folds_below`) and, holding any, declares a fold stage of
    /// its own (at least 2): no published tile below declares them.
    stand_in_folds: bool,
    /// The root's S2 runs in fixed batches, at most this many at once (the walk leases
    /// their extra queries); 0 for every other cell.
    s2_width: usize,
    /// A child holds folds a last resort admitted (A2): the guard licenses them as input,
    /// so this tile may keep them and then declares them (stage 0 if it is no last resort).
    folds_below: bool,
}

/// What an unconsumed child of the walk is.
#[derive(Clone, Copy)]
enum Child {
    /// A leaf (it always publishes at its own cell).
    Leaf,
    /// A coarse tile and its row's sequence number.
    Coarse(u64),
}

/// A coarse row's published depth: its own cell's, or the top of the pass-through chain
/// above it (final once its parent cell has a second child, closes without passing it
/// through, or the walk ends).
#[derive(Clone)]
struct Publish {
    depth: u32,
    done: bool,
    /// Depths of the pass-through cells above it (content-less too if it is omitted).
    chain: Vec<u32>,
}

/// Push the completed child `id` into `frame`. A cell that has begun a second child is no
/// pass-through, so its coarse children's published depths are final (known as soon as the
/// second child starts, so no row waits on a sibling's subtree).
fn adopt(
    frame: &mut Frame,
    id: u64,
    kinds: &HashMap<u64, Child>,
    publish: &mut HashMap<u64, Publish>,
) {
    frame.children.push(id);
    settle(frame, kinds, publish);
}

fn settle(frame: &Frame, kinds: &HashMap<u64, Child>, publish: &mut HashMap<u64, Publish>) {
    if frame.started >= 2 {
        for c in &frame.children {
            if let Some(Child::Coarse(seq)) = kinds.get(c) {
                if let Some(p) = publish.get_mut(seq) {
                    p.done = true;
                }
            }
        }
    }
}

struct Frame {
    id: u64,
    node: NodeRecord,
    leaf_begin: u32,
    children: Vec<u64>,
    /// Direct children begun (in preorder), complete or not.
    started: usize,
}

/// A finished parent: its built geometry, or the complete bounded frontier retained
/// after omission. An empty vector means that recovery input is unavailable.
type Done = Result<(Vec<TileGeometry>, Finished, appearance::Timing, Kept), JobError>;

/// D (keep a stuck border vertex): what a cell's build kept and holds for the walk. `sites`:
/// the border vertices its keep-and-retry rounds kept (empty unless its whole ladder failed
/// and P1 then built with them); `local`: the splits its build read, its own chords' among
/// them; `children`: its inputs, held until its siblings that share its chords have built,
/// in case one's kept vertex splits a shared chord and the cell must build again.
#[derive(Default)]
pub(crate) struct Kept {
    pub sites: Vec<borders::Site>,
    pub local: borders::Overlay,
    pub children: Vec<TileGeometry>,
    /// Stuck vertices not kept: their chord has an earlier owner under another parent.
    pub refused_earlier: u64,
    /// Its keep rounds, when they ran.
    pub record: Option<KeepRecord>,
    /// Root recovery v2: an omitted source cell's published frontier (its children).
    pub frontier: Vec<recovery::Input>,
    /// Root recovery v2: its frontier labels (`recovery::Labels`), and its stand-in attempt.
    pub labels: Option<recovery::Labels>,
    pub stand_in: Option<StandInAttempt>,
}

/// Keep-and-retry rounds of a cell whose whole ladder failed (D): each keeps the border
/// vertices P1's last pass left and runs P1 again.
const KEEP_ROUNDS: usize = 4;
type HeldDone = Result<(Vec<store::spill::Held>, Finished, appearance::Timing, Kept), JobError>;

/// Children a built cell holds for a possible second build (D) sit in `ready` under its
/// walk id with this bit set, so the spill manager may move them to disk like any input.
const HOLD: u64 = 1 << 63;
/// A built cell's own output while it waits for its sibling co-owners (D) sits in `ready`
/// under its walk id with this bit set, spillable like its held children.
const WAIT: u64 = 1 << 62;

/// The walk's D state (`Kept`). A cell's first build may keep stuck border vertices (its
/// sites), but none on a chord with an owner under another parent that comes earlier in the
/// walk, or a leaf owner there (`Borders::unordered_owner_elsewhere`). So a chord's final
/// splits are known once
/// the owners in its earliest parent have built:
/// - a built cell waits only for its siblings sharing its chords (its parent waits for
///   them anyway), and builds again when its chords' final splits differ from those it
///   built with;
/// - a cell builds only once its co-owners under other parents that come before it are
///   final, so its first build reads their splits.
///
/// Every wait points to the same parent or earlier in the walk, so none outlasts the
/// walk's own order.
#[derive(Default)]
struct KeepWalk {
    /// Border nodes whose first build is done, or that never build: pass-through cells
    /// and cells omitted for an omitted child.
    resolved: std::collections::HashSet<u64>,
    /// Every kept site of a resolved cell, by depth.
    sites: BTreeMap<u32, std::collections::BTreeSet<borders::Site>>,
    /// Final splits, every depth: later builds read their chords' splits and the finer
    /// displacement of relieved chords here.
    overlay: borders::Overlay,
    /// Cells by walk id, from their spawn until their result is final.
    spawned: HashMap<u64, Closed>,
    /// Built cells waiting for their sibling co-owners, by walk id.
    waiting: BTreeMap<u64, Waiting>,
    /// Cells to build again with their final splits (no keep rounds), and those building.
    rebuilds: Vec<u64>,
    rebuilding: std::collections::HashSet<u64>,
    /// Results now final, in the order they became so, for the walk to publish.
    released: Vec<(
        u64,
        u64,
        Vec<store::spill::Held>,
        Finished,
        appearance::Timing,
    )>,
    /// Report: vertices kept, and cells built again.
    kept_vertices: u64,
    rebuilt: u64,
    /// Report: the most cells waiting at once, and the most triangles they held at once
    /// (their own outputs and their children, resident or spilled).
    peak_waiting: u64,
    peak_held_triangles: u64,
    /// Report: stuck vertices on a chord with an earlier owner elsewhere.
    refused_earlier: u64,
    /// Cells whose result is final (their chords' splits with it), by node: a cell builds
    /// once every co-owner under another parent that comes before it is here.
    final_nodes: std::collections::HashSet<u64>,
    /// Those earlier co-owners, by walk id, from a cell's close until it builds.
    earlier: HashMap<u64, Vec<u64>>,
    /// Report: every first build's keep rounds (`KeepRecord`), by walk id for postorder.
    records: Vec<KeepRecord>,
    /// Report: cells built again with their chords' final splits that were omitted then,
    /// and sites a cell kept that the final split of their chord dropped (tolerance).
    rebuilt_omitted: u64,
    dropped_at_settle: std::collections::BTreeSet<borders::Site>,
}

impl KeepWalk {
    /// Records the waiting cells' current hold in the report's peaks.
    fn note_holds(&mut self, ready: &HashMap<u64, Vec<store::spill::Held>>) {
        let triangles: u64 = self
            .waiting
            .keys()
            .flat_map(|id| [HOLD | id, WAIT | id])
            .filter_map(|k| ready.get(&k))
            .flatten()
            .map(store::spill::Held::triangles)
            .sum();
        self.peak_waiting = self.peak_waiting.max(self.waiting.len() as u64);
        self.peak_held_triangles = self.peak_held_triangles.max(triangles);
    }
}

/// A built cell waiting for its sibling co-owners (`KeepWalk`).
struct Waiting {
    node: u64,
    co_owners: Vec<u64>,
    /// The splits its build read, its own chords' among them.
    local: borders::Overlay,
    row: Finished,
    timing: appearance::Timing,
}

/// D: decide every waiting cell whose sibling co-owners have all resolved: its chords' final splits
/// (from every site on them, `Borders::split`) join the overlay; when they are the splits
/// its build used, its result is final (released) and its held children dropped, else it
/// builds again with them.
fn settle_keep(
    k: &mut KeepWalk,
    borders: &borders::Borders,
    ready: &mut HashMap<u64, Vec<store::spill::Held>>,
) -> Result<(), JobError> {
    let due: Vec<u64> = k
        .waiting
        .iter()
        .filter(|(_, w)| w.co_owners.iter().all(|n| k.resolved.contains(n)))
        .map(|(&id, _)| id)
        .collect();
    for id in due {
        let w = k
            .waiting
            .remove(&id)
            .ok_or_else(|| state("a settled cell is not waiting"))?;
        let closed = k
            .spawned
            .get(&id)
            .ok_or_else(|| state("a waiting cell was never spawned"))?;
        let depth = closed.key.depth;
        let own: std::collections::BTreeSet<u64> =
            borders.own_segments(closed.key)?.into_iter().collect();
        let mine: std::collections::BTreeSet<borders::Site> = k
            .sites
            .get(&depth)
            .map(|s| {
                s.iter()
                    .filter(|x| own.contains(&x.segment))
                    .copied()
                    .collect()
            })
            .unwrap_or_default();
        let (splits, dropped) = if mine.is_empty() {
            (borders::Overlay::default(), Vec::new())
        } else {
            borders.split(
                &BTreeMap::from([(depth, mine)]),
                borders::Overlay::default(),
            )?
        };
        // Its own chords' final splits against those it built with.
        let same = own
            .iter()
            .all(|&s| splits.split_of(depth, s) == w.local.split_of(depth, s));
        k.overlay.merge(&splits);
        k.dropped_at_settle
            .extend(dropped.into_iter().map(|(_, site)| site));
        let geometry = ready.remove(&(WAIT | id)).unwrap_or_default();
        if same {
            ready.remove(&(HOLD | id));
            let seq = closed.seq;
            k.spawned.remove(&id);
            k.final_nodes.insert(w.node);
            k.released.push((id, seq, geometry, w.row, w.timing));
        } else {
            k.rebuilds.push(id);
            k.rebuilding.insert(id);
            k.rebuilt += 1;
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum OmissionReason {
    ContractLowerBound,
    ContractionStalled,
    RemeshStalled,
    DescendantOmission,
}
impl OmissionReason {
    fn source(self) -> bool {
        !matches!(self, Self::DescendantOmission)
    }
}

/// A parent's outcome in postorder.
enum Finished {
    Row(Box<HlodRow>),
    /// Omitted at its cell depth: it could not keep its interface within the cap (`source`),
    /// or a child was omitted (propagated until a declared root recovery succeeds).
    Omitted {
        key: TileKey,
        reason: OmissionReason,
        frontier: Vec<TileKey>,
        topology: Box<geometry::TopologyReceipt>,
        topology_attempts: u32,
        construction_topology: Option<audit::Index>,
        root_search: Option<(error::SearchStats, f64, root_competition::Timing)>,
        p1: Option<Box<geometry::p1::Report>>,
    },
}

/// Build, check and write every coarse tile; writes `proxies/` and `proxies.jsonl`.
pub(crate) fn produce(
    input: HlodInput<'_>,
    check: &(dyn Fn() -> Result<(), JobError> + Sync),
) -> Result<(HlodReport, HlodDiagnostics), JobError> {
    let started = std::time::Instant::now();
    let cpu_started = resources::process_cpu_seconds();
    let captured = input.captured;
    let settings = &input.settings;
    let mut report = HlodReport {
        schema_version: 1,
        method: "octree-hlod",
        error_policy: certify::POLICY,
        appearance: APPEARANCE_POLICY,
        triangle_cap: settings.cap as u64,
        coarse_mode: None,
        omitted_by_depth: vec![0; captured.tree.stats.height as usize],
        borders_by_depth: (0..captured.tree.stats.height)
            .map(|depth| borders::DepthReceipt {
                depth,
                ..Default::default()
            })
            .collect(),
        error_measurement: error::ErrorReport::new(settings.nearest_steps, settings.sampling),
        texture_error: TextureReport {
            rule: texture_error::Rule::new(input.config.profile.texture_px_per_texel()),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut diagnostics = HlodDiagnostics {
        jobs: input.plan.jobs,
        ledger_bytes: input.plan.ledger_bytes,
        omitted_by_depth: report.omitted_by_depth.clone(),
        borders_by_depth: report.borders_by_depth.clone(),
        ..Default::default()
    };
    let proxies_dir = input.stage.join("proxies");
    crate::storage_meter::create_dir_all(&proxies_dir)
        .map_err(|e| JobError::io("create coarse tile folder", &proxies_dir, e))?;
    let rows_path = input.stage.join("proxies.jsonl");
    if captured.tree.stats.internal == 0 {
        crate::storage_meter::write(&rows_path, b"")
            .map_err(|e| JobError::io("write coarse rows", &rows_path, e))?;
        diagnostics.wall_seconds = started.elapsed().as_secs_f64();
        return Ok((report, diagnostics));
    }
    // The incidence pass is capture's declared `hlod_incidence` scratch stage. Its total
    // is the retained triangles (records) it reads, as its first step's.
    let incidence_total = captured.triangles.len();
    input
        .phases
        .progress(Phase::HlodIncidence, 0, Some(incidence_total))?;
    let incidence_started = std::time::Instant::now();
    captured.scratch.begin_stage();
    let admit = |bound: u64| admit_scratch(captured, input.config, settings.cap, bound);
    // The pass's steps and sort checkpoints are its cancellation checks.
    let incidence_check = || check();
    let incidence_progress = StepProgress::new(&incidence_check, input.phases.emitter())
        .merging_as(Step::IncidenceMerge);
    let (rows, stats, source_open_ends) = interfaces::build(
        &captured.scratch,
        interfaces::Sorters {
            items: input.plan.incidence_sort.sorter(1),
            rows: input.config.sorter(1),
        },
        &captured.tree.nodes,
        &captured.triangles,
        &captured.corner_depths,
        &captured.lattice,
        &captured.leaf_index,
        input.plan.incidence_jobs,
        &admit,
        &incidence_progress,
    )?;
    // The pass checks its own bytes as it returns, before any downstream stage writes: its
    // phases are over, only its row stream remains (consumed by the walk).
    diagnostics.incidence_scratch = stats.scratch;
    diagnostics.incidence_scratch_peak_bytes = captured.scratch.stage_peak_bytes();
    let bound = stats.scratch.declared();
    if diagnostics.incidence_scratch_peak_bytes > bound {
        return Err(resource(format!(
            "HLOD incidence scratch {} bytes exceeded its declared bound {bound}",
            diagnostics.incidence_scratch_peak_bytes
        )));
    }
    report.incidence = stats;
    diagnostics.incidence_cpu_seconds = resources::process_cpu_seconds()
        .zip(cpu_started)
        .map(|(b, a)| b - a);
    input
        .phases
        .progress(Phase::HlodIncidence, incidence_total, Some(incidence_total))?;
    input.phases.finished_with(
        Phase::HlodIncidence,
        incidence_started.elapsed().as_secs_f64(),
        serde_json::json!({
            "triangles": incidence_total,
            "items": report.incidence.items,
            "rows": report.incidence.rows,
            "scratch_peak_bytes": diagnostics.incidence_scratch_peak_bytes,
            "scratch_bound_bytes": bound,
            "scratch": diagnostics.incidence_scratch,
        }),
    )?;
    let walk_started = std::time::Instant::now();
    // The walk's scratch: the incidence row stream (at most its walk phase) beside every
    // component a downstream slice admits before allocating: S2's source index, admitted
    // before its first write and held through the walk.
    let ledger = scratch::ScratchLedger::new(
        &captured.scratch,
        diagnostics.incidence_scratch.walk,
        &admit,
    );
    let border_check = || check();
    let border_progress =
        StepProgress::new(&border_check, input.phases.emitter()).merging_as(Step::BordersMerge);
    // The borders admit their own scratch: the build, then once the graph is built,
    // everything they will hold through the walk (`Borders::build`).
    let (borders, border_lease) = borders::Borders::build(
        &captured.scratch,
        input.config.sorter(1),
        &captured.tree.nodes,
        rows,
        source_open_ends.reader()?,
        interfaces::faces(
            &captured.triangles,
            &captured.corner_depths,
            &captured.lattice,
        )?,
        captured.triangles.len(),
        (
            captured.tree.stats.per_depth[0].maximum_extent,
            settings.mutation.relief_cap(settings.cap),
            borders::ScratchCounts {
                rows: stats.rows,
                points: stats.shared_points,
                segments: stats.shared_segments,
                nodes: captured.tree.stats.nodes,
                leaves: captured.tree.stats.leaves,
                height: captured.tree.stats.height - 1,
            },
        ),
        &ledger,
        &border_progress,
    )?;
    drop(source_open_ends);
    report.borders_by_depth = (0..captured.tree.stats.height)
        .map(|depth| {
            let relief = borders.relief(depth);
            borders::DepthReceipt {
                depth,
                scale: borders.scale(depth),
                relief_cells: relief.cells,
                relieved_segments: relief.segments,
                max_relief_step: relief.max_step,
                ..Default::default()
            }
        })
        .collect();
    let index_start = resources::process_cpu_seconds();
    let index_lease = ledger.admit(
        source_index::SourceIndex::COMPONENT,
        source_index::scratch_need(captured.triangles.len())
            .ok_or_else(|| resource("source index scratch overflows"))?,
    )?;
    let source = source_index::SourceIndex::build(captured, &index_lease, check)?;
    let sampling = error::SamplingPlan::new(captured, settings.sampling, &|first, end, depth| {
        borders.can_collapse(first, end, depth)
    })?;
    let index_cpu = resources::process_cpu_seconds()
        .zip(index_start)
        .map(|(b, a)| b - a);
    // S3: what every appearance job samples: the leaf stage's sparse chains, or the shared
    // decoded source-chain cache.
    if input.sparse.is_some() != (input.plan.sparse_index_bytes > 0) {
        return Err(state("coarse plan and sparse chains disagree"));
    }
    let cache = match input.sparse {
        Some(_) => None,
        None => Some(bake::ImageCache::new(
            input.plan.image_cache_bytes,
            super::image_tiles::bound(captured, false),
        )),
    };
    let image_spill = match cache.as_ref().map_or(0, bake::ImageCache::spill_bound) {
        0 => 0,
        b => b.saturating_add(super::image_tiles::file_rounding(captured)),
    };
    let image_lease = ledger.admit("image_tiles", image_spill)?;
    let sources = match (input.sparse, &cache) {
        (Some(chains), _) => appearance::Sources::Sparse(chains),
        (None, Some(cache)) => appearance::Sources::Chains(cache),
        (None, None) => return Err(state("coarse stage without sources")),
    };
    let layout = captured.triangles.layout().0;
    let services = appearance::Services {
        captured,
        sources,
        profile: input.config.profile,
        max_edge: settings.mutation.max_page_edge(),
        page_memory: input.plan.page_bytes,
        tile_page_bytes: input.plan.tile_page_bytes,
        colors: layout & super::attributes::COLOR != 0,
        normals: layout & super::attributes::NORMAL != 0,
        check,
    };
    let audit_bound = borders
        .audit_bound(
            captured
                .triangles
                .len()
                .checked_mul(u64::from(captured.tree.stats.height))
                .ok_or_else(|| resource("audit triangle-depth bound overflows"))?,
        )
        .ok_or_else(|| resource("audit bound overflows"))?;
    let audit_bound = if let Some(path) = &settings.audit_dir {
        audit::admitted_bound(audit_bound, audit::memory_backed(path)?)
    } else {
        audit_bound
    };
    let audit_lease = settings
        .audit_dir
        .as_ref()
        .map(|_| ledger.admit_external("s1b-audit", audit_bound))
        .transpose()?;
    let audit = settings
        .audit_dir
        .as_ref()
        .zip(audit_lease.as_ref())
        .map(|(path, lease)| audit::Writer::new(path, audit_bound, lease))
        .transpose()?;
    let repeats = RepeatCounter::default();
    let job = Job {
        input: &input,
        services: &services,
        source: &source,
        borders: &borders,
        sampling: &sampling,
        check,
        repeats: &repeats,
        certification: certify::Progress::new(check, input.phases.emitter()),
    };
    let result = walk(
        &job,
        borders.leaf_rows(),
        &rows_path,
        &mut report,
        audit.as_ref(),
        &ledger,
    );
    diagnostics.repeat_reuse = repeats.receipt();
    diagnostics.error_cpu_seconds = index_cpu.map(|s| s + report.error_cpu_seconds);
    diagnostics.root_competition_cpu_seconds = report.root_competition_cpu_seconds;
    diagnostics.root_competition_timing = report.root_competition_timing;
    diagnostics.error_cpu = report.error_cpu;
    diagnostics.error_cpu_by_depth = report.error_cpu_by_depth.clone();
    diagnostics.certification_cpu_by_depth =
        error::thread_cpu().map(|_| report.certification_cpu_by_depth.clone());
    diagnostics.error_cpu.index = index_cpu.unwrap_or(0.);
    let (lease_peak, timings, held_spill, walk_utilisation) = result?;
    job.certification.finish()?;
    diagnostics.held_spill = held_spill;
    diagnostics.walk_utilisation = walk_utilisation;
    diagnostics.appearance_seconds = timings;
    diagnostics.image_cache = cache
        .as_ref()
        .map(bake::ImageCache::stats)
        .unwrap_or_default();
    diagnostics.sparse_tile_decodes = input.sparse.map_or(0, sparse::Chains::decodes);
    image_lease.charge(diagnostics.image_cache.scratch_bytes)?;
    diagnostics.audit = audit.as_ref().map(audit::Writer::finish).transpose()?;
    report.audit = diagnostics.audit.as_ref().map(audit::Summary::from);
    drop(audit);
    drop(audit_lease);
    ledger.check()?;
    diagnostics.source_index_stored_bytes = source.stored_bytes();
    drop(source);
    drop(index_lease);
    drop(borders);
    drop(border_lease);
    diagnostics.scratch_components = ledger.components();
    diagnostics.stage_scratch_peak_bytes = captured.scratch.stage_peak_bytes();
    let stage_bound = diagnostics
        .incidence_scratch
        .declared()
        .max(ledger.peak_bound());
    diagnostics.stage_scratch_bound_bytes = stage_bound;
    if diagnostics.stage_scratch_peak_bytes > stage_bound {
        return Err(resource(format!(
            "HLOD stage scratch {} bytes exceeded its declared bound {stage_bound} \
             (incidence {:?}, components {:?})",
            diagnostics.stage_scratch_peak_bytes,
            diagnostics.incidence_scratch,
            diagnostics.scratch_components
        )));
    }
    let geometry_seconds = walk_started.elapsed().as_secs_f64();
    diagnostics.error_measurement = report.error_measurement.clone();
    diagnostics.tiles = report.tiles;
    diagnostics.last_resort_tiles = report.last_resort_tiles;
    diagnostics.last_resort_stages = report.last_resort_stages;
    diagnostics.fold_faces = report.fold_faces;
    diagnostics.declared_tiles = report.declared_tiles.clone();
    diagnostics.last_resort_records = report.last_resort_records.clone();
    diagnostics.p1_records = report.p1_records.clone();
    diagnostics.quick = report.quick.clone();
    report.coarse_mode = match settings.coarse {
        CoarseMode::Quick => Some("quick"),
        CoarseMode::Ideal => report.quick.as_ref().map(|_| "ideal"),
    };
    diagnostics.kept_vertices = report.kept_vertices;
    diagnostics.rebuilt_cells = report.rebuilt_cells;
    diagnostics.keep_peak_waiting = report.keep_peak_waiting;
    diagnostics.keep_peak_held_triangles = report.keep_peak_held_triangles;
    diagnostics.keep_refused_earlier = report.keep_refused_earlier;
    diagnostics.keep_records = report.keep_records.clone();
    diagnostics.rebuilt_omitted = report.rebuilt_omitted;
    diagnostics.keep_dropped_at_settle = report.keep_dropped_at_settle;
    for r in &report.keep_records {
        *diagnostics.keep_outcomes.entry(r.outcome).or_default() += 1;
    }
    diagnostics.omitted_proxies = report.omitted_proxies;
    diagnostics.omission_sources = report.omission_sources;
    diagnostics.omitted_by_depth = report.omitted_by_depth.clone();
    diagnostics.borders_by_depth = report.borders_by_depth.clone();
    diagnostics.appearance_by_depth = report.appearance_by_depth.clone();
    diagnostics.texture_error = report.texture_error.clone();
    diagnostics.lease_peak_bytes = lease_peak;
    diagnostics.cpu_seconds = resources::process_cpu_seconds()
        .zip(cpu_started)
        .map(|(b, a)| b - a);
    diagnostics.wall_seconds = started.elapsed().as_secs_f64();
    let rr2 = report.recovery_v2_stand_ins.clone();
    diagnostics.recovery_v2_stand_ins = rr2.clone();
    let mut facts = serde_json::json!({
            "tiles": diagnostics.tiles,
            "jobs": diagnostics.jobs,
            "omitted_proxies": diagnostics.omitted_proxies,
            "omitted_by_depth": diagnostics.omitted_by_depth,
            "last_resort_tiles": diagnostics.last_resort_tiles,
            "last_resort_stages": diagnostics.last_resort_stages,
            "last_resort_records": diagnostics.last_resort_records,
            "p1_records": diagnostics.p1_records,
            "recovery_v2_stand_ins": rr2,
            "kept_vertices": diagnostics.kept_vertices,
            "rebuilt_cells": diagnostics.rebuilt_cells,
            "keep_peak_waiting": diagnostics.keep_peak_waiting,
            "keep_peak_held_triangles": diagnostics.keep_peak_held_triangles,
            "keep_refused_earlier": diagnostics.keep_refused_earlier,
            "keep_records": diagnostics.keep_records,
            "keep_outcomes": diagnostics.keep_outcomes,
            "rebuilt_omitted": diagnostics.rebuilt_omitted,
            "keep_dropped_at_settle": diagnostics.keep_dropped_at_settle,
            "fold_faces": diagnostics.fold_faces,
            "scratch_peak_bytes": diagnostics.stage_scratch_peak_bytes,
            "scratch_bound_bytes": diagnostics.stage_scratch_bound_bytes,
            "lease_peak_bytes": diagnostics.lease_peak_bytes,
            "walk_utilisation": diagnostics.walk_utilisation,
    });
    if let Some(quick) = &diagnostics.quick {
        facts["quick"] = serde_json::json!(quick);
    }
    input
        .phases
        .finished_with(Phase::HlodGeometry, geometry_seconds, facts)?;
    cpu_profile::dump();
    Ok((report, diagnostics))
}

/// Leaf `geometryError` values and texture sums in leaf order, from the published leaf rows.
struct LeafErrors {
    lines: std::io::Lines<std::io::BufReader<fs::File>>,
    path: std::path::PathBuf,
}

impl LeafErrors {
    fn next(&mut self, first: u64) -> Result<(f64, f64, texture_error::Sums), JobError> {
        let line = self
            .lines
            .next()
            .ok_or_else(|| state("leaf rows end before the tree's leaves"))?
            .map_err(|e| JobError::io("read leaf rows", &self.path, e))?;
        let row: Value = serde_json::from_str(&line).map_err(|e| state(e.to_string()))?;
        if row["first"].as_u64() != Some(first) {
            return Err(state("leaf rows differ from the tree's leaf order"));
        }
        let error = row["geometryError"]
            .as_f64()
            .filter(|e| e.is_finite() && *e >= 0.)
            .ok_or_else(|| state("leaf row without a finite geometryError"))?;
        let texture = serde_json::from_value::<texture_error::Sums>(row["texture"].clone())
            .ok()
            .filter(|t| t.area.is_finite() && t.texels.is_finite())
            .ok_or_else(|| state("leaf row without texture sums"))?;
        let construction = row
            .get("constructionGeometryError")
            .map_or(Ok(error), |value| {
                value
                    .as_f64()
                    .filter(|e| e.is_finite() && *e >= 0.)
                    .ok_or_else(|| state("invalid leaf constructionGeometryError"))
            })?;
        Ok((construction, error, texture))
    }
}

/// The rank-ordered streams the walk reads leaves from.
struct LeafStreams<'a> {
    triangles: crate::spill::SequenceReader<'a, super::attributes::FullTriangle>,
    depths: crate::spill::SequenceReader<'a, super::full::CornerDepth>,
    rows: std::iter::Peekable<crate::spill::SequenceReader<'a, InterfaceRow>>,
}

fn read_leaf(
    node: &NodeRecord,
    leaf: u32,
    captured: &FullCaptured,
    streams: &mut LeafStreams<'_>,
    (construction, error, texture): (f64, f64, texture_error::Sums),
    check: &(dyn Fn() -> Result<(), JobError> + Sync),
) -> Result<TileGeometry, JobError> {
    let LeafStreams {
        triangles,
        depths,
        rows,
    } = streams;
    let count = usize::try_from(node.triangles()).map_err(|_| resource("leaf count overflow"))?;
    // Every vector is sized for its proven worst case up front, so nothing regrows; see
    // `store::LEAF_READ_BYTES_PER_TRIANGLE` for the resulting peak.
    let mut tile = TileGeometry {
        key: TileKey {
            first: node.first,
            end: node.end,
            depth: node.depth(),
            leaf_begin: leaf,
            leaf_end: leaf + 1,
        },
        ells: Vec::with_capacity(3 * count),
        positions: Vec::with_capacity(3 * count),
        triangles: Vec::with_capacity(count),
        representative: Vec::new(),
        primitives: Vec::new(),
        interface: Vec::new(),
        geometric_error: construction,
        published_error: error,
        surface_error: error,
        decoded_override: Vec::new(),
        texture,
        quick: false,
        lease: None,
    };
    let mut reps = Vec::with_capacity(count);
    {
        let mut index: HashMap<interfaces::Key, u32> = HashMap::with_capacity(3 * count);
        for i in 0..count {
            if i.is_multiple_of(4096) {
                check()?;
            }
            let t = triangles
                .next()
                .transpose()?
                .ok_or_else(|| state("truncated leaf triangles"))?;
            let ell = depths
                .next()
                .transpose()?
                .ok_or_else(|| state("truncated leaf corner depths"))?
                .depths;
            // Share vertices at equal decoded positions. Retain repeated-corner triples
            // so a child reference includes every decoded segment and point.
            let mut corners = [[0f32; 3]; 3];
            for k in 0..3 {
                corners[k] = captured
                    .lattice
                    .canonical(t.triangle.positions[k], ell[k])?;
            }
            let mut local = [0u32; 3];
            for k in 0..3 {
                let next = tile.positions.len() as u32;
                let id = *index.entry(interfaces::key(corners[k])).or_insert(next);
                if id == next {
                    tile.ells.push(ell[k]);
                    tile.positions.push(corners[k]);
                } else {
                    let e = &mut tile.ells[id as usize];
                    *e = (*e).max(ell[k]);
                }
                local[k] = id;
            }
            tile.triangles.push(local);
            let s = t.triangle.source;
            reps.push(SourcePrimitive {
                node: s.node,
                mesh: s.mesh,
                primitive: s.primitive,
                expanded_ordinal: t.expanded_ordinal,
                material: t.material,
            });
        }
    }
    tile.ells.shrink_to_fit();
    tile.positions.shrink_to_fit();
    let mut table = reps.clone();
    table.sort_unstable();
    table.dedup();
    table.shrink_to_fit();
    tile.representative = reps
        .iter()
        .map(|r| table.binary_search(r).unwrap() as u32)
        .collect();
    drop(reps);
    tile.primitives = table;
    // Rows arrive sorted by (leaf, item, interval): merge each item as it streams. Every
    // item is a point or segment of the leaf's own surface (at most six per triangle).
    let items = 6 * count;
    tile.interface.reserve_exact(items);
    while let Some(row) = rows.next_if(|r| matches!(r, Ok(r) if r.leaf == leaf)) {
        let row = row?;
        if let Some(last) = tile.interface.last_mut().filter(|l| l.item() == row.item()) {
            last.absorb(&row);
        } else if tile.interface.len() == items {
            return Err(state(
                "more interface items than the leaf has points and segments",
            ));
        } else {
            tile.interface.push(row);
        }
    }
    if let Some(Err(_)) = rows.peek() {
        return Err(rows.next().unwrap().unwrap_err().into());
    }
    if let Some(Ok(row)) = rows.peek() {
        if row.leaf < leaf {
            return Err(state("interface rows out of leaf order"));
        }
    }
    shrink(&mut tile);
    Ok(tile)
}

/// Release spare capacity so the held charge is the tile's true footprint.
fn shrink(tile: &mut TileGeometry) {
    tile.ells.shrink_to_fit();
    tile.positions.shrink_to_fit();
    tile.triangles.shrink_to_fit();
    tile.representative.shrink_to_fit();
    tile.primitives.shrink_to_fit();
    tile.interface.shrink_to_fit();
}

/// Memory-backed scratch charged to memory by the HLOD plan: capture's declared need, raised
/// to the incidence pass's worst case beside capture's retained files and S2's source index
/// (staged admission cannot take memory nobody charged).
fn memory_backed_need(
    captured: &FullCaptured,
    config: &TreeConfig,
    cap: usize,
    image_tiles: bool,
) -> Result<u64, JobError> {
    let images = if image_tiles {
        super::image_tiles::bound(captured, false)
            .saturating_add(super::image_tiles::file_rounding(captured))
    } else {
        0
    };
    let need = &captured.report.scratch;
    let n = captured.triangles.len();
    interfaces::memory_backed_need(n, config.sorter(1))
        .and_then(|b| b.checked_add(need.stages.leaf_plans))
        // S2's source index, admitted at the walk's start beside the incidence rows.
        .and_then(|b| b.checked_add(source_index::scratch_need(n)?))
        .and_then(|b| {
            b.checked_add(borders::scratch_need(
                borders::ScratchCounts {
                    rows: n.checked_mul(6)?,
                    points: n.checked_mul(3)?,
                    segments: n.checked_mul(3)?,
                    nodes: captured.tree.stats.nodes,
                    leaves: captured.tree.stats.leaves,
                    height: captured.tree.stats.height - 1,
                },
                config.sorter(1),
            )?)
        })
        .and_then(|b| b.checked_add(held_spill_bound(captured, config, cap)?))
        .and_then(|b| b.checked_add(images))
        .map(|b| b.max(need.need_bytes))
        .ok_or_else(|| resource("HLOD memory-backed scratch need overflows"))
}

fn held_spill_bound(captured: &FullCaptured, config: &TreeConfig, cap: usize) -> Option<u64> {
    store::spill::bound(
        captured.triangles.len(),
        captured.tree.stats.nodes,
        config.leaf_triangles(),
        cap as u64,
        captured.tree.stats.height,
        captured.scratch.allocation_unit_bytes(),
    )
}

/// Staged admission of one incidence phase declared at `bound` bytes (live files included):
/// free space for what is not yet written plus per-file rounding (capture's live files and
/// the phase's chunk files), as capture admits its own stages. Memory-backed scratch was
/// charged to memory at capture for its declared need, so a phase past that need is refused
/// rather than taken from memory nobody charged.
fn admit_scratch(
    captured: &FullCaptured,
    config: &TreeConfig,
    cap: usize,
    bound: u64,
) -> Result<(), JobError> {
    let charged = if captured.scratch.memory_backed() {
        memory_backed_need(captured, config, cap, false)?
    } else {
        0
    };
    admit_charged_scratch(captured, charged, bound, crate::spill::PreflightStage::Lod)
}

/// [`admit_scratch`] against an explicit memory charge for memory-backed scratch (the
/// bake's is the HLOD stage's need; `mesh-inspect` charges its own).
fn admit_charged_scratch(
    captured: &FullCaptured,
    charged: u64,
    bound: u64,
    stage: crate::spill::PreflightStage,
) -> Result<(), JobError> {
    let need = &captured.report.scratch;
    let scratch = &captured.scratch;
    if scratch.memory_backed() && bound > charged {
        return Err(resource(format!(
            "HLOD incidence needs {bound} bytes of memory-backed scratch, past the \
             {charged} charged to memory"
        )));
    }
    let files = bound.div_ceil((crate::spill::CHUNK_BYTES / 2) as u64);
    let total = config::file_rounding(scratch.allocation_unit_bytes(), files)
        .and_then(|r| r.checked_add(need.file_rounding_bytes))
        .and_then(|r| r.checked_add(bound))
        .ok_or_else(|| resource("HLOD incidence scratch admission overflows"))?;
    crate::spill::preflight(
        scratch.path(),
        total.saturating_sub(scratch.live_bytes()),
        crate::spill::SpaceRole::Scratch,
        stage,
    )?;
    Ok(())
}

/// What every parent job of the walk shares.
struct Job<'j, 'a> {
    input: &'j HlodInput<'a>,
    /// S3's appearance services: the image cache, profile and page bounds.
    services: &'j appearance::Services<'j>,
    /// S2's source index: bounded queries of each tile's descendant source range.
    source: &'j source_index::SourceIndex,
    borders: &'j borders::Borders,
    sampling: &'j error::SamplingPlan,
    check: &'j (dyn Fn() -> Result<(), JobError> + Sync),
    /// Exact repeats the walk skipped (`geometry::Reused`), for the diagnostics.
    repeats: &'j RepeatCounter,
    certification: certify::Progress<'j>,
}

/// `RepeatReuse` summed over worker threads.
#[derive(Default)]
struct RepeatCounter([std::sync::atomic::AtomicU64; 3]);

impl RepeatCounter {
    fn add(&self, r: &geometry::Reused) {
        use std::sync::atomic::Ordering::Relaxed;
        self.0[0].fetch_add(r.contractions, Relaxed);
        self.0[1].fetch_add(r.calls, Relaxed);
        self.0[2].fetch_add(r.rounds, Relaxed);
    }
    fn receipt(&self) -> RepeatReuse {
        use std::sync::atomic::Ordering::Relaxed;
        RepeatReuse {
            contractions: self.0[0].load(Relaxed),
            replayed_calls: self.0[1].load(Relaxed),
            round_zero_calls: self.0[2].load(Relaxed),
        }
    }
}

/// Exact repeats the coarse ladder skipped (`geometry::build_parent`): builds that reused an
/// earlier build's failed contraction, `Fix2` proposal calls replayed from the primary
/// build's, and remesh round 0 calls reused from the full-cap calls. Output is unchanged.
#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct RepeatReuse {
    /// Builds (`Staged`, `N1`, `N2`, or `N3Recovery` after `N3`) that returned an earlier
    /// build's failed border contraction, with its receipt, instead of contracting again.
    pub contractions: u64,
    /// `Fix2` proposal calls replayed from the primary build's failed calls (its contraction
    /// was direct, so `Fix2`'s equals it), up to the first call that set the
    /// touching-refusal flag.
    pub replayed_calls: u64,
    /// Remesh round 0 calls that repeated the build's full-cap calls, because cleanup and the
    /// constrained remesh left the contracted mesh and the opening pins unchanged.
    pub round_zero_calls: u64,
}

struct Prepared {
    retained: Option<certify::Comparison>,
    positions: super::leaves::geometry::CoarsePositions,
    error: store::TileError,
    measurement: error::Summary,
    error_cpu: error::CpuReport,
    error_cpu_seconds: f64,
}

/// Final decode, topology eligibility, D4 and S2, before any appearance work.
fn prepare(
    job: &Job<'_, '_>,
    built: &mut geometry::Built,
    contract: &borders::Contract,
    query: &mut source_index::SourceQuery<'_>,
    nearest: &mut error::Nearest,
) -> Result<Option<Prepared>, JobError> {
    let (captured, check) = (job.input.captured, job.check);
    let cpu_start = error::thread_cpu();
    // Keep S1's open-border vertices at their leaf-canonical decode. Prepare the final
    // positions once: representatives and measurement both consume this publication.
    let border = encode::open_border(&built.geometry.triangles, built.geometry.positions.len());
    let mut fixed: Vec<bool> = built
        .locked
        .iter()
        .zip(&border)
        .map(|(l, b)| *l || *b)
        .collect();
    // P1's Steiner vertices keep the canonical point P1 checked.
    for &g in &built.generated {
        if let Some(f) = fixed.get_mut(g as usize) {
            *f = true;
        }
    }
    let mut positions = captured.lattice.encode_coarse(
        &built.geometry.positions,
        &built.geometry.ells,
        &fixed,
        built.geometry.key.depth,
    )?;
    // Coarse snapping can collapse an otherwise valid thin surface onto itself.
    // Preserve its existing canonical points in that case; do not delete a twin
    // after decoding or hide the resulting fold by changing winding.
    let policy = geometry::folds::Policy::last_resort(
        built.last_resort_stage,
        built.geometry.key.leaf_begin,
        built.geometry.key.leaf_end,
        &contract.holders,
    );
    // A decode is valid when the fold guard accepts it and P1's Steiner faces stay
    // embedded on the delivered positions.
    let valid = |decoded: &[[f32; 3]]| {
        geometry::folds::decode_valid_with(
            &built.geometry.positions,
            decoded,
            &built.geometry.triangles,
            &built.geometry.interface,
            &policy,
        ) && geometry::embedding::generated_embedded(
            decoded,
            &built.geometry.triangles,
            &built.generated,
        )
    };
    if !valid(&positions.decoded) {
        positions = captured.lattice.encode_coarse(
            &built.geometry.positions,
            &built.geometry.ells,
            &vec![true; fixed.len()],
            built.geometry.key.depth,
        )?;
        if !valid(&positions.decoded) {
            built.rejection = Some(geometry::Rejection::Decode);
            return Ok(None);
        }
    }
    // A consistent but dishonest S2: dropped surface goes unmeasured.
    #[cfg(test)]
    if job.input.settings.mutation == Mutation::UnderstateDropError {
        built.change.dropped.clear();
    }
    // N3 licenses any border-free closure or opening (A2): measured into G, not bounded
    // by E.
    let licensed = if built.last_resort_stage >= 3 {
        f64::INFINITY
    } else {
        contract.scale
    };
    // The root measures in fixed batches from fresh queries (`error::RootBatches`).
    let key = built.geometry.key;
    let fresh = || job.source.query(job.input.captured, key);
    let root_batches = nearest
        .root_width
        .map(|w| (w, &fresh as &(dyn Fn() -> Result<_, JobError> + Sync)));
    let mut root = root_batches.map(|batches| geometry::measurement::Root {
        batches,
        steps: nearest.steps(),
        searches: Default::default(),
    });
    let assessed = geometry::measurement::assess(
        &mut built.change,
        &positions.decoded,
        &built.geometry.triangles,
        (licensed, contract.scale.max(built.children_error)),
        &mut |p, position| {
            let hit = nearest.source(query, p)?;
            if !position {
                return Ok((p, hit.distance2.sqrt()));
            }
            let t = query
                .triangle(hit)?
                .triangle
                .positions
                .map(|p| p.map(f64::from));
            Ok((source_index::bary(t, hit.bary), hit.distance2.sqrt()))
        },
        root.as_mut(),
        check,
    );
    // The root's searches count on every path, refusal and error included.
    if let Some(root) = &mut root {
        nearest.stats.add(std::mem::take(&mut root.searches));
    }
    let Some(controls) = assessed? else {
        built.rejection = Some(geometry::Rejection::Topology);
        return Ok(None);
    };
    built.controls = controls;
    // D4 identity on the final decoded centroid, in the descendant source range (bounded
    // nearest search). Charting/encoding must preserve these positions and rows in S3.
    let mut representatives = Vec::with_capacity(built.geometry.triangles.len());
    let mut centroid_checks = Vec::with_capacity(built.geometry.triangles.len());
    let centroid = |t: &[u32; 3]| -> source_index::V3 {
        std::array::from_fn(|a| {
            t.iter()
                .map(|&v| f64::from(positions.decoded[v as usize][a]))
                .sum::<f64>()
                / 3.
        })
    };
    match &mut root {
        None => {
            for (i, t) in built.geometry.triangles.iter().enumerate() {
                if i % 256 == 0 {
                    check()?;
                }
                let hit = nearest.source(query, centroid(t))?;
                representatives.push(query.primitive(hit));
                centroid_checks.push(error::Centroid {
                    rank: hit.rank,
                    distance: hit.distance2.sqrt(),
                });
            }
        }
        Some(root) => {
            let found = root.each(
                built.geometry.triangles.iter().map(centroid),
                true,
                &|q, n, _, p| {
                    let q = geometry::measurement::batch_query(q)?;
                    let hit = n.source(q, p)?;
                    Ok((q.primitive(hit), hit.rank, hit.distance2.sqrt()))
                },
                check,
                &mut |(primitive, rank, distance)| {
                    representatives.push(primitive);
                    centroid_checks.push(error::Centroid { rank, distance });
                    geometry::measurement::Step::Go
                },
            );
            nearest.stats.add(std::mem::take(&mut root.searches));
            found?;
        }
    }
    let mut table = representatives.clone();
    table.sort_unstable();
    table.dedup();
    built.geometry.representative = representatives
        .iter()
        .map(|p| table.binary_search(p).unwrap() as u32)
        .collect();
    built.geometry.primitives = table;
    let identity_cpu = error::thread_cpu().zip(cpu_start).map(|(b, a)| b - a);
    let tile = &built.geometry;
    // The error is measured on the final decoded positions before the appearance bake,
    // which needs G for its texel spacing. Charting never moves a position, and the encoded
    // bytes are checked below to decode to exactly these position bits, so this is S2's
    // measurement of the published tile.
    let count = job.sampling.count(tile.key)?;
    let cpu_start = error::thread_cpu();
    let error::Measured {
        mut error,
        summary: measurement,
        cpu: mut error_cpu,
        original: retained,
    } = error::measure(
        &CoarseTile {
            key: tile.key,
            source_is_original: captured.original_positions.is_none(),
            decoded: &positions.decoded,
            triangles: &tile.triangles,
            locked: &built.locked,
            representative: &tile.representative,
            primitives: &tile.primitives,
            bounds: positions.bounds,
            children_error: built.children_error,
            simplifier_error: built.simplifier_error,
            encode_displacement: positions.displacement,
            stopping: built.stopping,
        },
        query,
        nearest,
        error::Plan {
            count,
            batches: root_batches,
        },
        &centroid_checks,
        &mut built.controls,
        check,
    )?;
    // Check the actual final S2 patch samples too, including codec displacement and
    // centroid controls. A rejected closure gets a bounded boundary-preserving retry.
    built.change.receipt.opened_hole_to_proxy = built
        .change
        .receipt
        .opened_hole_to_proxy
        .max(built.controls.opening_source_max);
    built.change.receipt.opened_hole_boundary_to_source = built
        .change
        .receipt
        .opened_hole_boundary_to_source
        .max(built.controls.opening_proxy_max);
    // N3 licenses any border-free closure or opening; S2's G covers it (A2).
    if built.last_resort_stage < 3 && !built.controls.eligible(contract.scale) {
        built.rejection = Some(geometry::Rejection::Controls);
        return Ok(None);
    }
    built.change.receipt.hole_patch_to_source = built
        .change
        .receipt
        .hole_patch_to_source
        .max(built.controls.closure_max);
    // A1: relieved chords' certified gaps stay within G/8 of every finer neighbour.
    error.geometric_error = error.geometric_error.max(contract.scale).max(
        job.input
            .settings
            .mutation
            .relief_floor(contract.relief_floor),
    );
    built.change.receipt.published(error.geometric_error);
    built.topology = built.change.receipt;
    error_cpu.representatives = identity_cpu.unwrap_or(0.);
    let error_cpu_seconds = error::thread_cpu()
        .zip(cpu_start)
        .zip(identity_cpu)
        .map_or(0., |((b, a), i)| b - a + i);
    Ok(Some(Prepared {
        retained,
        positions,
        error,
        measurement,
        error_cpu,
        error_cpu_seconds,
    }))
}

/// The cell `Mutation::KeepAt(depth, _, rank)` stalls: the one at that depth holding that
/// source rank.
#[cfg(test)]
fn keep_at(closed: &Closed, depth: u32, rank: u64) -> bool {
    closed.key.depth == depth && closed.key.first <= rank && rank < closed.key.end
}

/// Whether P1 runs for `closed` (in tests, `KeepAt`'s cell stalls in its first build).
fn p1_run(mutation: Mutation, closed: &Closed, keep: bool) -> geometry::p1::Run {
    #[cfg(test)]
    if let Some((d, rank)) = mutation.stalled_at() {
        if keep && keep_at(closed, d, rank) {
            return geometry::p1::Run::Stalled;
        }
    }
    let _ = (closed, keep);
    mutation.p1()
}

/// A parent's triangle target before the hard cap: half its only leaf child, or, at the
/// first four depths, three quarters of the cap (D11 scale-gate budget: payload room for
/// appearance); a failed target still gets the hard-cap attempt.
fn keep_target(closed: &Closed, children: &[TileGeometry], cap: usize) -> usize {
    if closed.single_leaf {
        children[0].triangles.len().div_ceil(2).min(cap)
    } else if closed.key.depth <= 3 {
        (cap * 3 / 4).max(1)
    } else {
        cap
    }
}

/// Root recovery v2: one stand-in attempt, as `[first, depth, input triangles, stand-in
/// triangles, stand-in fold faces]` (triangles 0 when N3 could not reach the cap).
#[derive(Clone, Copy, Debug, Serialize)]
pub struct StandInAttempt(u64, u32, u64, u64, u64);

/// Root recovery v2: an omitted cell's unpublished, contract-free stand-in
/// (`geometry::free_stand_in`). Its errors are its inputs' largest, so a parent's children
/// error covers the frontier below it; its texture sums theirs.
fn v2_stand_in(
    job: &Job<'_, '_>,
    closed: &Closed,
    children: &[TileGeometry],
) -> Result<(Option<TileGeometry>, StandInAttempt), JobError> {
    let key = closed.key;
    let inputs: u64 = children.iter().map(|c| c.triangles.len() as u64).sum();
    let cap = job.input.settings.cap;
    let built = geometry::free_stand_in(key, children, cap, true, job.check)?;
    let s = built.map(|b| {
        let mut s = b.geometry;
        s.key = key;
        s.interface = Vec::new();
        let most = |f: fn(&TileGeometry) -> f64| children.iter().map(f).fold(0., f64::max);
        s.geometric_error = most(|c| c.geometric_error);
        s.published_error = most(|c| c.published_error);
        s.surface_error = most(|c| c.surface_error);
        s.texture = texture_error::Sums {
            area: children.iter().map(|c| c.texture.area).sum(),
            texels: children.iter().map(|c| c.texture.texels).sum(),
        };
        s
    });
    let attempt = StandInAttempt(
        key.first,
        key.depth,
        inputs,
        s.as_ref().map_or(0, |s| s.triangles.len() as u64),
        s.as_ref().map_or(0, |s| {
            geometry::folds::fold_faces(&s.positions, &s.triangles)
        }),
    );
    Ok((s, attempt))
}

/// Root recovery v2: a root whose declaration would exceed a validator bound stays
/// omitted, with its published frontier recorded as any descendant omission's is.
fn unrecovered_root(
    job: &Job<'_, '_>,
    closed: &Closed,
    children: &[TileGeometry],
    kept: Kept,
) -> Done {
    // Its built children (not its omitted children's stand-ins), at their published depth.
    let frontier = children
        .iter()
        .filter(|c| !closed.stand_in_labels.iter().any(|(k, _)| *k == c.key))
        .map(|c| {
            Ok(TileKey {
                depth: job.borders.publication_depth(c.key)?,
                ..c.key
            })
        })
        .collect::<Result<_, JobError>>()?;
    let omitted = Finished::Omitted {
        key: closed.key,
        reason: OmissionReason::DescendantOmission,
        frontier,
        topology: Default::default(),
        topology_attempts: 0,
        construction_topology: None,
        root_search: None,
        p1: None,
    };
    Ok((Vec::new(), omitted, appearance::Timing::default(), kept))
}

/// The fold stage a tile declares (A2). Root recovery v2: folds kept from a stand-in have no
/// declared stage below (the stand-in is never published), so a tile holding fold faces
/// over one declares them as admitted here (at least stage 2).
fn declared_stage(built: u8, stand_in_folds: bool, fold_faces: u64) -> u8 {
    if stand_in_folds && fold_faces > 0 {
        built.max(2)
    } else {
        built
    }
}

/// Root recovery v2: a job's frontier labels, with its stand-in's surviving ones.
fn stand_in_labels(
    children: &[TileGeometry],
    stand_ins: &[(TileKey, Vec<(recovery::Canon, recovery::Label)>)],
    s: Option<&TileGeometry>,
) -> recovery::Labels {
    let (at, mut labels) = recovery::label_inputs(children, stand_ins);
    if let Some(s) = s {
        let mut seen = std::collections::HashSet::new();
        for &p in &s.positions {
            let k = recovery::canon(p);
            if seen.insert(k) {
                for &l in at.get(&k).into_iter().flatten() {
                    labels.stand_in.push((k, l));
                }
            }
        }
    }
    labels
}

/// The contract of a quick cell: no interface, at the cell's published scale.
fn free_contract(job: &Job<'_, '_>, key: TileKey) -> Result<borders::Contract, JobError> {
    Ok(borders::Contract {
        depth: key.depth,
        interface: Vec::new(),
        certificates: Vec::new(),
        terminal_vertices: Vec::new(),
        holders: Vec::new(),
        scale: job.borders.scale(job.borders.publication_depth(key)?),
        relief_floor: 0.,
    })
}

/// The least a quick surface keeps, in quarters of the cap, when it is reduced again to
/// leave its skirt room: past it the skirt hangs from part of the border. The chosen
/// trade-off (surface detail over full coverage): on the 10M city a quarter-cap floor
/// skirts every edge but raises d3's G from 9.3 to 51 m.
const QUICK_SURFACE_FLOOR: usize = 3;

/// A quick cell's build, measured, with its facts.
struct QuickTile {
    built: geometry::Built,
    prepared: Prepared,
    contract: borders::Contract,
    facts: QuickBuilt,
}

/// A quick tile's facts beyond its build (`QuickRow`).
struct QuickBuilt {
    facts: geometry::quick::Facts,
    border_points: u64,
    dropped_component_to_proxy: f64,
    surface: usize,
    surface_triangles: u32,
    skirt_faces: u32,
    /// Bottom corners, after every surface vertex.
    skirt_bottoms: usize,
    skirt_length: f64,
}

/// `--coarseMode quick`: the cell's children reduced with no border contract
/// (`geometry::quick`), measured by S2 like any build against a contract with no interface
/// at the cell's scale, then skirted under its shared border (`skirt`) and re-encoded with
/// every vertex at its leaf-canonical decode. `None` (an omission) when the reduction cannot
/// reach the cap or the decode is refused.
fn quick_build(
    job: &Job<'_, '_>,
    closed: &Closed,
    children: &[TileGeometry],
    query: &mut source_index::SourceQuery<'_>,
    nearest: &mut error::Nearest,
) -> Result<Option<QuickTile>, JobError> {
    let cap = job.input.settings.cap;
    // The cell's shared points: its children's interface points that a leaf outside the
    // cell also holds (what validators test as border keys).
    let (begin, end) = (closed.key.leaf_begin, closed.key.leaf_end);
    // A shared segment's endpoints are shared points too.
    let mut shared: Vec<InterfaceRow> = children
        .iter()
        .flat_map(|c| &c.interface)
        .filter(|r| r.outer(begin, end))
        .flat_map(|r| [r.a, r.b].map(|k| InterfaceRow::new(r.leaf, k, k, r.lo, r.hi)))
        .collect();
    // One row per point (its `leaf` is one of its holders, unused here).
    interfaces::merge_rows(&mut shared);
    let border: rustc_hash::FxHashSet<interfaces::Key> = shared.iter().map(|r| r.a).collect();
    // The surface leaves room for its skirt: a tenth of the cap, or what its border needs
    // (reduced again, at most twice, before S2 measures it).
    let mut target = cap - cap / 10;
    let Some((mut built, mut facts)) =
        geometry::quick::reduce(closed.key, children, target, cap, job.check)?
    else {
        return Ok(None);
    };
    for _ in 0..2 {
        let need = skirt::need(&built.geometry, &border);
        let surface = built.geometry.triangles.len();
        if surface + need <= cap || target <= QUICK_SURFACE_FLOOR * cap / 4 {
            break;
        }
        target = cap
            .saturating_sub(need + need / 8)
            .max(QUICK_SURFACE_FLOOR * cap / 4)
            .min(target - 1);
        match geometry::quick::reduce(closed.key, children, target, cap, job.check)? {
            Some((b, f)) => (built, facts) = (b, f),
            None => break,
        }
    }
    let free = free_contract(job, closed.key)?;
    let before = std::mem::take(&mut nearest.stats);
    let prepared = prepare(job, &mut built, &free, query, nearest);
    built.search = std::mem::replace(&mut nearest.stats, before);
    nearest.stats.add(built.search);
    let Some(mut prepared) = prepared? else {
        return Ok(None);
    };
    let surface = built.geometry.triangles.len();
    // The tile's own outer interface: the shared points among its vertices, for its parent.
    let vertices: rustc_hash::FxHashSet<interfaces::Key> = built
        .geometry
        .positions
        .iter()
        .map(|p| interfaces::key(*p))
        .collect();
    shared.retain(|r| vertices.contains(&r.a));
    built.geometry.interface = shared;
    let g = prepared.error.geometric_error;
    let skirt = skirt::hang(
        &mut built.geometry,
        &border,
        g,
        cap - surface,
        &job.input.captured.lattice,
    )?;
    let (mut skirt_faces, mut skirt_bottoms, mut skirt_length) =
        (skirt.faces, skirt.pairs.len(), 0f64);
    if skirt.faces > 0 {
        // Every vertex, the skirt's bottoms among them, at its leaf-canonical point.
        let tile = &built.geometry;
        let vertices = tile.positions.len();
        built.locked.resize(vertices, true);
        let positions = job.input.captured.lattice.encode_coarse(
            &tile.positions,
            &tile.ells,
            &built.locked,
            tile.key.depth,
        )?;
        let decoded = &positions.decoded;
        for &(top, bottom) in &skirt.pairs {
            skirt_length = skirt_length.max(skirt::distance(
                decoded[top as usize],
                decoded[bottom as usize],
            ));
        }
        if decoded == &tile.positions && skirt_length <= 2. * g {
            prepared.positions = positions;
        } else {
            // A skirt that would not decode where it was placed is not published.
            let vertices = vertices - skirt.pairs.len();
            let tile = &mut built.geometry;
            tile.triangles.truncate(surface);
            tile.representative.truncate(surface);
            tile.positions.truncate(vertices);
            tile.ells.truncate(vertices);
            built.locked.truncate(vertices);
            (skirt_faces, skirt_bottoms, skirt_length) = (0, 0, 0.);
        }
    }
    let count = |n: usize| u32::try_from(n).map_err(|_| state("quick tile faces exceed u32"));
    let quick = QuickBuilt {
        facts,
        border_points: border.len() as u64,
        dropped_component_to_proxy: built.change.receipt.dropped_component_to_proxy,
        surface,
        surface_triangles: count(surface)?,
        skirt_faces: count(skirt_faces)?,
        skirt_bottoms,
        skirt_length,
    };
    Ok(Some(QuickTile {
        built,
        prepared,
        contract: free,
        facts: quick,
    }))
}

/// One parent: geometry, error, appearance, encoding, the pre-publication check and its
/// member. Topology eligibility may query source geometry for a rejected proposal.
/// An omitted parent runs no appearance work and publishes no S2 measurement.
///
/// `overlay`: the splits (D) the cell builds with (the walk's final ones for its depth, or
/// none of its depth in its first build); `keep`: whether a failed ladder may keep stuck
/// border vertices (its first build only).
fn build_tile(
    job: &Job<'_, '_>,
    closed: &Closed,
    children: Vec<TileGeometry>,
    audit: Option<&audit::Writer<'_>>,
    overlay: &borders::Overlay,
    keep: bool,
) -> Done {
    let (captured, settings, check) = (job.input.captured, &job.input.settings, job.check);
    // `--coarseMode quick` builds every coarse cell quick (it has no root recovery).
    // Why the cell builds quick, if it does: quick mode builds every coarse cell quick; in
    // ideal mode a cell over a quick child does (an ideal build cannot stand over a quick
    // border), and a cell whose ideal build fails falls back to quick (below).
    let mut quick_reason = if settings.coarse == CoarseMode::Quick {
        Some("mode")
    } else if children.iter().any(|c| c.quick) {
        Some("child")
    } else {
        None
    };
    let mut quick = quick_reason.is_some();
    // The splits a build reads (its own chords' among them), compared at settle.
    let mut kept = Kept {
        local: overlay.clone(),
        ..Kept::default()
    };
    // A quick cell reads no contract: its skirt hangs from its children's shared points.
    let mut contract = if quick {
        None
    } else {
        job.borders
            .contract_with(
                closed.key,
                settings.mutation.contract_rows(settings.cap),
                overlay,
            )?
            .filter(|c| c.minimum_triangles() <= settings.cap)
    };
    if closed.stand_in_only {
        // Root recovery v2: a cell with an omitted child builds only its stand-in.
        let (s, attempt) = v2_stand_in(job, closed, &children)?;
        kept.stand_in = Some(attempt);
        kept.labels = Some(stand_in_labels(
            &children,
            &closed.stand_in_labels,
            s.as_ref(),
        ));
        let omitted = Finished::Omitted {
            key: closed.key,
            reason: OmissionReason::DescendantOmission,
            frontier: closed.frontier.iter().map(|c| c.key).collect(),
            topology: Default::default(),
            topology_attempts: 0,
            construction_topology: None,
            root_search: None,
            p1: None,
        };
        return Ok((
            s.into_iter().collect(),
            omitted,
            appearance::Timing::default(),
            kept,
        ));
    }
    // Root recovery v2: the recovered root's frontier labels by point, for its drop count.
    let root_labels = closed.label_union.as_ref().map(|u| {
        (
            u,
            recovery::label_inputs(&children, &closed.stand_in_labels),
        )
    });
    let recovery = if closed.recover {
        match recovery::declare_v2(job, closed.key, closed.frontier.clone())? {
            Some(r) => Some(r),
            // Past a declaration bound: the root stays omitted, as without recovery.
            None => return unrecovered_root(job, closed, &children, kept),
        }
    } else {
        None
    };
    let mut prepared = None;
    let mut topology_attempts = 0;
    // The primary build's proposals refused, by reason: decode, topology, controls
    // (`Rejection`). Its calls are never reused, so these counts do not depend on reuse.
    let mut refused = [0u32; 3];
    let mut published_topology_attempt = None;
    let mut query = job.source.query(captured, closed.key)?;
    let mut nearest = error::Nearest::with_steps(settings.nearest_steps);
    if closed.s2_width > 0 {
        nearest.root_width = Some(closed.s2_width);
    }
    let mut quick_built = None;
    let mut outcome = if quick {
        let mut outcome = geometry::Outcome {
            p1: None,
            built: None,
            contraction_failed: false,
            attempted_topology: Default::default(),
            construction_dropped: Vec::new(),
            relief: None,
            reused: Default::default(),
            retry: None,
        };
        if let Some(q) = quick_build(job, closed, &children, &mut query, &mut nearest)? {
            outcome.built = Some(q.built);
            prepared = Some(q.prepared);
            contract = Some(q.contract);
            quick_built = Some(q.facts);
        }
        outcome
    } else if let Some(contract) = &contract {
        let half = keep_target(closed, &children, settings.cap);
        let outcome = geometry::build_parent(
            closed.key,
            &children,
            &[half, settings.cap],
            contract,
            &|k| job.borders.mapping_with(closed.key.depth, k, overlay),
            &captured.lattice,
            &mut |built| {
                if settings.mutation == Mutation::DropSegment {
                    let tile = &mut built.geometry;
                    let locked: Vec<bool> = built.locked.clone();
                    if let Some(t) = tile
                        .triangles
                        .iter()
                        .position(|t| t.iter().filter(|v| locked[**v as usize]).count() >= 2)
                    {
                        tile.triangles.remove(t);
                        tile.representative.remove(t);
                    }
                }
                // Keep the last accepted measurement: the coarse-drop bisection may
                // try smaller prefixes after its fitting one. This proposal's own search
                // statistics go with it, so a reused call can replay them (`Reused`);
                // their accumulation is a sum and a max, so the split changes nothing.
                #[cfg(test)]
                let refuse_below = match settings.mutation {
                    Mutation::RefuseBuilds(k) => Some(k),
                    Mutation::P1Unfit | Mutation::P1Exhausted => Some(4),
                    m => m
                        .stalled_at()
                        .filter(|&(d, rank)| keep_at(closed, d, rank))
                        .map(|_| u8::MAX),
                };
                #[cfg(test)]
                if let Some(k) = refuse_below {
                    let rank = match (
                        built.primary,
                        built.p1,
                        built.staged,
                        built.last_resort_stage,
                    ) {
                        (true, ..) => 0,
                        (_, true, ..) => 1,
                        (_, _, false, 0) => 2,
                        (_, _, true, 0) => 3,
                        (.., stage) => 3 + stage,
                    };
                    if rank < k {
                        built.rejection = Some(geometry::Rejection::Controls);
                        refused[2] += u32::from(built.primary);
                        return Ok(false);
                    }
                }
                let before = std::mem::take(&mut nearest.stats);
                let candidate = prepare(job, built, contract, &mut query, &mut nearest);
                built.search = std::mem::replace(&mut nearest.stats, before);
                nearest.stats.add(built.search);
                let candidate = candidate?;
                let accepted = candidate.is_some();
                if let Some(reason) = built.rejection.filter(|_| built.primary && !accepted) {
                    refused[reason as usize] += 1;
                }
                if accepted {
                    prepared = candidate;
                }
                if let Some(audit) = audit {
                    topology_attempts += 1;
                    // The staged build's rejected proposals revisit the earlier builds'
                    // strategies: counted, not recorded again.
                    if accepted || !built.staged {
                        let index = audit.topology_attempt(built, topology_attempts, accepted)?;
                        if accepted {
                            published_topology_attempt = Some(index);
                        }
                    }
                }
                Ok(accepted)
            },
            check,
            settings.mutation.last_resorts(),
            // Reused calls write no audit records: reuse only without the audit sidecar.
            settings.mutation.reuse() && audit.is_none(),
            p1_run(settings.mutation, closed, keep),
        )?;
        // Replayed calls' S2 searches, as if they had run (read only after this point).
        nearest.stats.add(outcome.reused.search);
        job.repeats.add(&outcome.reused);
        outcome
    } else {
        geometry::Outcome {
            p1: None,
            built: None,
            contraction_failed: false,
            attempted_topology: Default::default(),
            construction_dropped: Vec::new(),
            relief: None,
            reused: Default::default(),
            retry: None,
        }
    };
    // D: a cell whose whole ladder failed keeps the border vertices P1 could not remove,
    // splitting its chords there, for up to `KEEP_ROUNDS` rounds of P1 alone.
    if keep
        && !quick
        && outcome.built.is_none()
        && !closed.recover
        && settings.mutation.keep_stuck()
    {
        if let Some(base) = &contract {
            let (key, depth, cap) = (closed.key, closed.key.depth, settings.cap);
            let caps = [keep_target(closed, &children, cap), cap];
            let mut stuck = outcome
                .p1
                .as_ref()
                .map(|r| r.stuck.clone())
                .unwrap_or_default();
            let mut sites: std::collections::BTreeSet<borders::Site> = Default::default();
            let mut refused_earlier: std::collections::BTreeSet<borders::Site> = Default::default();
            let mut refused_located: std::collections::BTreeSet<interfaces::Key> =
                Default::default();
            let mut refused_tolerance: std::collections::BTreeSet<borders::Site> =
                Default::default();
            let mut refused_leaf: std::collections::BTreeSet<borders::Site> = Default::default();
            let (mut ended, mut rounds) = ("roundsExhausted", 0u32);
            let mut found = None;
            for _ in 0..KEEP_ROUNDS {
                rounds += 1;
                let before = sites.len();
                for (k, site) in job.borders.locate(key, &stuck)? {
                    match site {
                        Ok(site) => {
                            match job.borders.unordered_owner_elsewhere(key, site.segment)? {
                                Some(borders::Unordered::Earlier) => {
                                    refused_earlier.insert(site);
                                }
                                Some(borders::Unordered::Leaf) => {
                                    refused_leaf.insert(site);
                                }
                                None => {
                                    sites.insert(site);
                                }
                            }
                        }
                        Err(_) => {
                            refused_located.insert(k);
                        }
                    }
                }
                if sites.len() == before {
                    ended = if stuck.is_empty() {
                        "noStuck"
                    } else {
                        "noNewSite"
                    };
                    break;
                }
                let wanted = BTreeMap::from([(depth, sites.clone())]);
                let (trial, dropped) = job.borders.split(&wanted, overlay.clone())?;
                for (_, site) in dropped {
                    sites.remove(&site);
                    refused_tolerance.insert(site);
                }
                let Some(c) = job
                    .borders
                    .contract_with(key, 6 * cap, &trial)?
                    .filter(|c| c.minimum_triangles() <= cap)
                else {
                    ended = "contractOverCap";
                    break;
                };
                let (proposal, mut report) = geometry::p1_on(
                    key,
                    &children,
                    &caps,
                    &c,
                    &|k| job.borders.mapping_with(depth, k, &trial),
                    &captured.lattice,
                    check,
                )?;
                let mut candidate = None;
                let built = match proposal {
                    Some(mut built) => {
                        let before = std::mem::take(&mut nearest.stats);
                        let prepared = prepare(job, &mut built, &c, &mut query, &mut nearest);
                        built.search = std::mem::replace(&mut nearest.stats, before);
                        nearest.stats.add(built.search);
                        candidate = prepared?;
                        report.outcome = if candidate.is_some() {
                            "built"
                        } else {
                            "refused"
                        };
                        candidate.is_some().then_some(built)
                    }
                    None => None,
                };
                if let Some(b) = built {
                    ended = "built";
                    found = Some((c, trial, b, report, candidate));
                    break;
                }
                if report.outcome == "refused" {
                    // A refused proposal leaves no stuck vertex: the next round would end.
                    ended = "assessmentRefused";
                    break;
                }
                stuck = report.stuck;
            }
            let _ = base;
            kept.refused_earlier = refused_earlier.len() as u64;
            kept.record = Some(KeepRecord {
                first: key.first,
                depth,
                outcome: ended,
                rounds,
                kept: if found.is_some() {
                    sites.len() as u64
                } else {
                    0
                },
                refused_earlier: refused_earlier.len() as u64,
                refused_leaf: refused_leaf.len() as u64,
                refused_located: refused_located.len() as u64,
                refused_tolerance: refused_tolerance.len() as u64,
            });
            if let Some((c, trial, b, report, candidate)) = found {
                outcome.attempted_topology.add(b.topology);
                if let Some(audit) = audit {
                    topology_attempts += 1;
                    published_topology_attempt =
                        Some(audit.topology_attempt(&b, topology_attempts, true)?);
                }
                outcome.retry = Some(geometry::Retry {
                    resort: "p1",
                    primary_contraction_failed: outcome.contraction_failed,
                    root_competition: false,
                });
                outcome.built = Some(b);
                outcome.p1 = Some(report);
                prepared = candidate;
                contract = Some(c);
                kept.sites = sites.into_iter().collect();
                kept.local = trial;
            }
        }
    }
    #[cfg(test)]
    if settings.mutation.omit_recovery_input() && closed.key.first == 0 && closed.key.depth == 1 {
        outcome.built = None;
        prepared = None;
        published_topology_attempt = None;
    }
    let mut root_competition = if (closed.ownership_root
        || job.borders.publication_depth(closed.key)? == 0)
        && !quick
        && !closed.single_leaf
        && settings.mutation.root_competition()
    {
        if let Some(contract) = &contract {
            #[cfg(test)]
            if settings.mutation == Mutation::OmitRootBaseline {
                outcome.built = None;
                prepared = None;
                published_topology_attempt = None;
            }
            Some(root_competition::select(
                job,
                closed.key,
                &children,
                contract,
                &mut outcome,
                &mut prepared,
                &mut query,
                &mut nearest,
                audit,
                &mut topology_attempts,
                &mut published_topology_attempt,
            )?)
        } else {
            None
        }
    } else {
        None
    };
    #[cfg(test)]
    if closed.recover && settings.mutation == Mutation::RefuseRecoveryRoot {
        outcome.built = None;
    }
    // Ideal mode: a cell whose ideal build published nothing builds quick instead.
    if outcome.built.is_none()
        && !quick
        && !closed.recover
        && !closed.stand_in_only
        && settings.mutation.fallback()
    {
        if let Some(q) = quick_build(job, closed, &children, &mut query, &mut nearest)? {
            outcome.built = Some(q.built);
            prepared = Some(q.prepared);
            contract = Some(q.contract);
            quick_built = Some(q.facts);
            (quick, quick_reason) = (true, Some("fallback"));
        }
    }
    let Some(mut built) = outcome.built else {
        // Construction failed: retain only a complete bounded descendant frontier.
        let construction_topology = audit
            .filter(|_| !outcome.construction_dropped.is_empty())
            .map(|a| a.construction(closed.key, &outcome.construction_dropped))
            .transpose()?;
        let omitted = Finished::Omitted {
            key: closed.key,
            // A refused recovery leaves the original ownership omission in place.
            // Its source is still below this root; the attempted bypass does not
            // change that relation or expose deeper inputs as direct children.
            reason: if closed.recover {
                OmissionReason::DescendantOmission
            } else if outcome.contraction_failed {
                OmissionReason::ContractionStalled
            } else if contract.is_some() {
                OmissionReason::RemeshStalled
            } else {
                OmissionReason::ContractLowerBound
            },
            frontier: children
                .iter()
                .filter(|c| {
                    recovery.as_ref().is_none_or(|r| {
                        !r.omitted
                            .iter()
                            .any(|k| k.first <= c.key.first && c.key.end <= k.end)
                    })
                })
                .map(|c| {
                    Ok(TileKey {
                        depth: job.borders.publication_depth(c.key)?,
                        ..c.key
                    })
                })
                .collect::<Result<_, JobError>>()?,
            topology: Box::new(outcome.attempted_topology),
            p1: outcome.p1.map(|mut r| {
                r.stuck = Vec::new();
                Box::new(r)
            }),
            topology_attempts,
            root_search: root_competition
                .as_ref()
                .map(|r| (nearest.stats, r.cpu_seconds, r.timing)),
            construction_topology,
        };
        // The root has no parent to pass a stand-in to.
        let root = closed.ownership_root || job.borders.publication_depth(closed.key)? == 0;
        if settings.mutation.recovery_v2()
            && settings.coarse == CoarseMode::Ideal
            && !closed.recover
            && !closed.v2_off
            && !root
        {
            // Root recovery v2: pass up the stand-in and the published frontier.
            kept.frontier = children
                .iter()
                .map(|c| {
                    Ok(recovery::Input {
                        key: TileKey {
                            depth: job.borders.publication_depth(c.key)?,
                            ..c.key
                        },
                        triangles: c.triangles.len() as u32,
                    })
                })
                .collect::<Result<_, JobError>>()?;
            let (s, attempt) = v2_stand_in(job, closed, &children)?;
            kept.stand_in = Some(attempt);
            kept.labels = Some(stand_in_labels(&children, &[], s.as_ref()));
            return Ok((
                s.into_iter().collect(),
                omitted,
                appearance::Timing::default(),
                kept,
            ));
        }
        // No stand-in (recovery off, or the recovered root itself failed): nothing to pass up.
        return Ok((Vec::new(), omitted, appearance::Timing::default(), kept));
    };
    // A3: how far apart the layers of its folds lie, against its children (reported).
    // Quick tiles keep their reduction's folds unseparated (measured into G by S2).
    let fold_separation = if !quick && (built.last_resort_stage >= 2 || closed.folds_below) {
        let reference: Vec<_> = children
            .iter()
            .flat_map(|c| {
                c.triangles.iter().map(|t| {
                    let p = t.map(|v| c.positions[v as usize]);
                    (p[0], p[1], p[2])
                })
            })
            .collect();
        geometry::folds::fold_separation(
            &built.geometry.positions,
            &built.geometry.triangles,
            &reference,
            4. * built
                .children_error
                .max(contract.as_ref().map_or(0., |c| c.scale)),
        )
    } else {
        0.
    };
    // D5 amendment A3: the children's published G and texture sums.
    let child_texture: Vec<(f64, texture_error::Sums)> = children
        .iter()
        .map(|c| (c.published_error, c.texture))
        .collect();
    let Prepared {
        retained,
        positions,
        error,
        measurement,
        error_cpu,
        error_cpu_seconds,
    } = prepared.ok_or_else(|| state("accepted geometry has no final decoded measurement"))?;

    let reference_start = error::thread_cpu();
    let comparison =
        certify::Comparison::new(closed.key, captured, retained, &children, job.check)?;
    let reference_cpu = error::elapsed(reference_start);
    // Held for the walk (D), in case a co-owner's kept vertex splits one of its chords.
    kept.children = children;
    built.change = Default::default();
    built.controls = Default::default();
    let tile = &built.geometry;
    let contract = contract.as_ref().expect("built tile has contract");
    // S3: fresh charts and a cheap source bake on the final decoded positions, through
    // the same bounded source query.
    let appearance_start = error::thread_cpu();
    let appearance = appearance::build(
        job.services,
        &mut query,
        &appearance::TileView {
            decoded: &positions.decoded,
            triangles: &tile.triangles,
            materials: tile
                .representative
                .iter()
                .map(|r| tile.primitives[*r as usize].material)
                .collect(),
            geometric_error: error.geometric_error,
        },
    )?;
    if let Some(root) = &mut root_competition {
        root.timing.appearance = error::thread_cpu()
            .zip(appearance_start)
            .map_or(0., |(b, a)| b - a);
    }
    // Root recovery v2: drops count against the delivered frontier, as the validator
    // recounts them, not against the stand-ins the root was built from.
    let declared = match &root_labels {
        Some((union, (at, labels))) => {
            let mut union = recovery::LabelUnion::clone(union);
            union.add(labels);
            union.dropped(at, positions.decoded.iter().map(|&p| recovery::canon(p)))
        }
        None => built.topology.dropped_components,
    };
    #[cfg(test)]
    let declared = if settings.mutation == Mutation::UndeclaredDrop
        && built.topology.coarse_dropped_components > 0
    {
        0
    } else {
        declared
    };
    // A quick tile's surface (its skirt follows): what is certified, recounted and merged.
    let surface = quick_built
        .as_ref()
        .map_or(tile.triangles.len(), |q| q.surface);
    let fold_faces = geometry::folds::fold_faces(&positions.decoded, &tile.triangles[..surface]);
    // A2: a last resort declares its stage; a tile over admitted folds that kept some
    // declares them as stage 0.
    let stage = declared_stage(built.last_resort_stage, closed.stand_in_folds, fold_faces);
    let carries_folds = fold_faces > 0 && (stage >= 2 || closed.folds_below);
    let last_resort = (stage > 0 || carries_folds).then_some((stage, fold_faces));
    #[cfg(test)]
    let last_resort = match settings.mutation {
        Mutation::MiscountFolds => last_resort.map(|(s, f)| (s, f + 1)),
        Mutation::UndeclaredFolds => None,
        _ => last_resort,
    };
    let encoded = encode::encode(
        tile,
        &built.locked,
        positions,
        &appearance,
        encode::Declarations {
            dropped: declared,
            last_resort,
            recovery: recovery.is_some(),
            quick: quick_built
                .as_ref()
                .map(|q| (q.surface_triangles, q.skirt_length)),
        },
        settings.mutation,
    )?;
    drop(appearance.groups);
    let delivered = encode::check(tile, &built.locked, &encoded);
    #[cfg(test)]
    let delivered = if settings.mutation == Mutation::MoveVertexUnchecked {
        // Exercise the independent archive validator with a corrupted payload.
        decode::decode(&encoded.glb)?;
        Ok(encoded.decoded.clone())
    } else {
        delivered
    };
    let delivered = delivered?;
    if !error.geometric_error.is_finite() || error.geometric_error < built.children_error {
        return Err(state("coarse error is nonfinite or below its children's"));
    }
    // A3: publish G' from the published bytes; geometric G made every decision above.
    let px_per_texel = job.services.profile.texture_px_per_texel();
    #[cfg(test)]
    let px_per_texel =
        px_per_texel.filter(|_| settings.mutation != Mutation::UnderstateTextureError);
    let (certificate, cover_cpu) = comparison.certify(
        &delivered,
        &tile.triangles[..surface],
        error.geometric_error,
        &|done| job.certification.tick(done),
    )?;
    let certification_cpu_seconds = reference_cpu + cover_cpu;
    let texture = texture_error::publish(
        texture_error::Rule::new(px_per_texel),
        error.geometric_error.max(certificate.bound()),
        decode::texture_sums(&encoded.glb)?,
        child_texture,
    );
    if !texture.error.is_finite() {
        return Err(state("textured coarse tile publishes no UV area"));
    }
    let uri = tile.key.uri();
    let path = job.input.stage.join(&uri);
    let mut file = crate::storage_meter::create(&path)
        .map_err(|e| JobError::io("create coarse tile", &path, e))?;
    file.write_all(&encoded.glb)
        .and_then(|_| file.sync_all())
        .map_err(|e| JobError::io("write coarse tile", &path, e))?;
    let row = HlodRow {
        schema_version: 1,
        uri,
        sha256: Sha256::digest(&encoded.glb)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
        bytes: encoded.glb.len() as u64,
        first: tile.key.first,
        end: tile.key.end,
        depth: tile.key.depth,
        encoded_depth: tile.key.depth,
        leaf_begin: tile.key.leaf_begin,
        leaf_end: tile.key.leaf_end,
        geometric_error: texture.error,
        construction_error: error.geometric_error,
        texture,
        certificate,
        error_policy: certify::POLICY,
        measurement,
        root_competition,
        recovery,
        nearest_search: nearest.stats,
        certification_cpu_seconds,
        error_cpu_seconds,
        error_cpu,
        children_error: built.children_error,
        simplifier_error: built.simplifier_error,
        encode_displacement: encoded.displacement,
        primitives: u32::try_from(tile.primitives.len())
            .map_err(|_| state("coarse primitives exceed u32"))?,
        gltf_primitives: u32::try_from(encoded.gltf_primitives)
            .map_err(|_| state("coarse glTF primitives exceed u32"))?,
        triangles: tile.triangles.len() as u32,
        input_triangles: built.input_triangles,
        stopping_bound: built.stopping,
        protected_faces: built.protected_faces,
        retries: built.retries,
        last_resort: built.last_resort,
        last_resort_stage: stage,
        retry: outcome
            .retry
            .filter(|_| built.last_resort)
            .map(|r| (r, refused)),
        p1: outcome.p1.map(|mut r| {
            r.stuck = Vec::new();
            r
        }),
        fold_faces: if last_resort.is_some() { fold_faces } else { 0 },
        declared_folds: last_resort.is_some(),
        carries_folds,
        fold_separation: if last_resort.is_some() {
            fold_separation
        } else {
            0.
        },
        relief_stuck: built.relief_stuck,
        interface_vertices: built.interface_vertices,
        interface_segments: built.interface_segments,
        reoriented_faces: built.reoriented,
        quantized: encoded.quantized,
        bounds: encoded.bounds.into(),
        appearance: appearance.facts,
        border_scale: contract.scale,
        border_epsilon: contract
            .certificates
            .iter()
            .map(|c| c.epsilon)
            .fold(0., f64::max),
        relief_floor: contract.relief_floor,
        relief_step: contract
            .certificates
            .iter()
            .map(|c| c.step)
            .max()
            .unwrap_or(0),
        topology: built.topology,
        attempted_topology: outcome.attempted_topology,
        terminal_locks: contract.terminal_locks(),
        audit_record: None,
        topology_attempts,
        published_topology_attempt,
        quick: quick_built.as_ref().map(|q| store::QuickRow {
            reason: quick_reason.unwrap_or("mode"),
            path: q.facts.path.name(),
            components: q.facts.components,
            zero_area_components: q.facts.zero_area_components,
            dropped_components: built.topology.dropped_components,
            max_dropped_component_diameter: built.topology.max_dropped_component_diameter,
            dropped_component_to_proxy: q.dropped_component_to_proxy,
            source_to_proxy: measurement
                .source_to_proxy
                .area
                .max
                .max(measurement.source_to_proxy.controls.max),
            proxy_to_source: measurement
                .proxy_to_source
                .area
                .max
                .max(measurement.proxy_to_source.controls.max),
            border_points: q.border_points,
            surface_triangles: q.surface_triangles,
            skirt_faces: q.skirt_faces,
            skirt_length: q.skirt_length,
        }),
    };
    let mut geometry = built.geometry;
    geometry.geometric_error = error.geometric_error;
    geometry.published_error = texture.error;
    geometry.surface_error = certificate.bound();
    let mut delivered = delivered;
    if let Some(q) = &quick_built {
        // The parent merges the surface only: the skirt's faces and bottom corners (which
        // follow every surface vertex) are the payload's alone.
        let vertices = geometry.positions.len() - q.skirt_bottoms;
        geometry.triangles.truncate(q.surface);
        geometry.representative.truncate(q.surface);
        geometry.positions.truncate(vertices);
        geometry.ells.truncate(vertices);
        delivered.truncate(vertices);
    }
    if delivered != geometry.positions {
        geometry.decoded_override = delivered;
    }
    geometry.texture = texture.sums;
    shrink(&mut geometry);
    Ok((
        vec![geometry],
        Finished::Row(Box::new(row)),
        appearance.timing,
        kept,
    ))
}

fn tally(report: &mut HlodReport, row: &HlodRow) {
    if let Some(q) = &row.quick {
        report.quick.get_or_insert_default().add(row, q);
    }
    if let Some(root) = &row.root_competition {
        report.root_competition_cpu_seconds += root.cpu_seconds;
        report.root_competition_timing.add(root.timing);
    }
    let borders = &mut report.borders_by_depth[row.depth as usize];
    borders.tiles += 1;
    borders.segments += u64::from(row.interface_segments);
    borders.terminal_locks += row.terminal_locks;
    borders.max_epsilon = borders.max_epsilon.max(row.border_epsilon);
    borders.max_relief_floor = borders.max_relief_floor.max(row.relief_floor);
    borders.topology.add(row.topology);
    borders.attempted_topology.add(row.attempted_topology);
    report.error_cpu_seconds += row.error_cpu_seconds;
    report.error_cpu.add(row.error_cpu);
    report.error_measurement.nearest.add(row.nearest_search);
    report.tiles += 1;
    report.triangles += u64::from(row.triangles);
    report.max_triangles = report.max_triangles.max(u64::from(row.triangles));
    report.input_triangles += u64::from(row.input_triangles);
    match row.stopping_bound {
        StoppingBound::Input => report.stopped_by_input += 1,
        StoppingBound::TriangleBudget => report.stopped_by_triangle_budget += 1,
    }
    report.tiles_with_protected_faces += u64::from(row.protected_faces > 0);
    report.protected_faces += u64::from(row.protected_faces);
    report.retries += u64::from(row.retries);
    report.last_resort_tiles += u64::from(row.last_resort);
    if let Some(p1) = row.p1.clone() {
        report.p1_records.push(P1Record {
            first: row.first,
            depth: row.encoded_depth,
            report: p1,
        });
    }
    if let Some((retry, refused)) = row.retry {
        report.last_resort_records.push(LastResortRecord {
            first: row.first,
            depth: row.depth,
            stage: row.last_resort_stage,
            resort: retry.resort,
            reason: if retry.root_competition {
                "rootCompetition"
            } else if retry.primary_contraction_failed {
                "contractionStalled"
            } else if refused == [0; 3] {
                "noProposal"
            } else {
                "proposalsRefused"
            },
            refused_decode: refused[0],
            refused_topology: refused[1],
            refused_controls: refused[2],
        });
    }
    if row.last_resort_stage > 0 {
        report.last_resort_stages[row.last_resort_stage as usize - 1] += 1;
    }
    report.fold_faces += row.fold_faces;
    if row.declared_folds {
        report.declared_tiles.push(DeclaredTile {
            first: row.first,
            depth: row.depth,
            stage: row.last_resort_stage,
            fold_faces: row.fold_faces,
            fold_separation: row.fold_separation,
            relief_stuck: row.relief_stuck,
            geometric_error: row.geometric_error,
            children_error: row.children_error,
        });
    }
    report.reoriented_faces += u64::from(row.reoriented_faces);

    report.interface_segments += u64::from(row.interface_segments);
    report.interface_vertices += u64::from(row.interface_vertices);
    if row.quantized {
        report.quantized_tiles += 1;
    } else {
        report.float_tiles += 1;
    }
    report.bytes += row.bytes;
    // S2's summaries are keyed by encoded depth (seeds and schedules); a tile published at
    // the top of its pass-through chain keeps them.
    let encoded = row.encoded_depth as usize;
    let by_depth = &mut report.error_measurement.by_depth;
    if by_depth.len() <= encoded {
        by_depth.resize_with(encoded + 1, Default::default);
    }
    by_depth[encoded].add(row.measurement, row.construction_error, row.nearest_search);
    let t = &mut report.texture_error;
    t.refinable += u64::from(row.texture.refinable);
    t.raised_by_texture += u64::from(row.texture.by_texture());
    t.raised_by_children += u64::from(row.texture.by_children());
    if row.texture.error > row.texture.geometric_error {
        t.max_raise = t
            .max_raise
            .max(row.texture.error / row.texture.geometric_error);
        t.root_raised |= row.depth == 0;
    }
    let cpu = &mut report.error_cpu_by_depth;
    if cpu.len() <= encoded {
        cpu.resize(encoded + 1, 0.);
    }
    cpu[encoded] += row.error_cpu_seconds;
    let cert_cpu = &mut report.certification_cpu_by_depth;
    if cert_cpu.len() <= encoded {
        cert_cpu.resize(encoded + 1, 0.);
    }
    cert_cpu[encoded] += row.certification_cpu_seconds;
    if row.depth == 0 {
        report.error_measurement.root = Some(row.measurement);
    }
    let depth = row.depth as usize;
    if report.max_error_by_depth.len() <= depth {
        report.max_error_by_depth.resize(depth + 1, 0.);
    }
    report.max_error_by_depth[depth] = report.max_error_by_depth[depth].max(row.geometric_error);
    let a = &row.appearance;
    if report.appearance_by_depth.len() <= depth {
        let start = report.appearance_by_depth.len();
        report
            .appearance_by_depth
            .extend((start..=depth).map(|d| DepthAppearance {
                depth: d as u32,
                ..Default::default()
            }));
    }
    let d = &mut report.appearance_by_depth[depth];
    let first = d.tiles == 0;
    d.tiles += 1;
    d.vertex_color_tiles += u64::from(a.vertex_color_groups > 0);
    d.pages += u64::from(a.pages);
    d.layout_texels += a.layout_texels;
    d.page_texels += a.page_texels;
    d.covered_texels += a.covered_texels;
    d.searches += a.searches;
    d.donor_reads += a.donor_reads;
    d.escalated_pages += u64::from(a.escalated_pages);
    d.png_pages += u64::from(a.png_pages);
    d.donor_budget_exhausted += a.donor_budget_exhausted;
    d.donor_seeded += a.donor_seeded;
    d.donor_search_steps_max = d.donor_search_steps_max.max(a.donor_search_steps_max);
    if first {
        d.requested_spacing_min = a.requested_spacing;
        d.requested_spacing_max = a.requested_spacing;
    }
    d.requested_spacing_min = d.requested_spacing_min.min(a.requested_spacing);
    d.requested_spacing_max = d.requested_spacing_max.max(a.requested_spacing);
    if a.textured_groups > 0 {
        if d.textured_tiles == 0 {
            d.achieved_spacing_min = a.achieved_spacing;
            d.achieved_spacing_max = a.achieved_spacing;
        }
        let n = d.textured_tiles as f64;
        d.mean_spacing_ratio =
            (d.mean_spacing_ratio * n + a.achieved_spacing / a.requested_spacing) / (n + 1.);
        d.textured_tiles += 1;
        d.capped_tiles += u64::from(a.capped);
        d.source_limited_tiles += u64::from(a.source_limited);
        d.achieved_spacing_min = d.achieved_spacing_min.min(a.achieved_spacing);
        d.achieved_spacing_max = d.achieved_spacing_max.max(a.achieved_spacing);
    }
}

/// The preorder walk; returns the ledger's lease peak and the summed appearance timing.
fn walk(
    job: &Job<'_, '_>,
    rows: &crate::spill::Sequence<InterfaceRow>,
    rows_path: &Path,
    report: &mut HlodReport,
    audit: Option<&audit::Writer<'_>>,
    scratch_ledger: &scratch::ScratchLedger<'_>,
) -> Result<
    (
        u64,
        appearance::Timing,
        store::spill::Stats,
        utilisation::WalkUtilisation,
    ),
    JobError,
> {
    let (input, check) = (job.input, job.check);
    let captured = input.captured;
    let plan = input.plan;
    let settings = input.settings;
    // The decode slot stays outside the walk's leases: chain loads hold it in turn.
    let ledger = Ledger::new(plan.ledger_bytes.saturating_sub(plan.decode_bytes));
    let job_bytes = plan.job_bytes;
    // The most a job merges: eight capped built inputs, including a recovery frontier.
    let job_inputs = input
        .config
        .leaf_triangles()
        .max(settings.cap as u64)
        .saturating_mul(8);
    let job_peak = std::cell::Cell::new(0u64);
    let timings = std::cell::RefCell::new(appearance::Timing::default());
    let jobs = usize::try_from(plan.jobs.max(1)).map_err(|_| resource("jobs overflow"))?;
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(jobs)
        .thread_name(|i| format!("rt-hlod-{i}"))
        .build()
        .map_err(|e| resource(format!("HLOD worker pool: {e}")))?;
    let leaf_rows_path = input.stage.join("leaves.jsonl");
    let mut leaf_errors = LeafErrors {
        lines: std::io::BufReader::new(
            fs::File::open(&leaf_rows_path)
                .map_err(|e| JobError::io("read leaf rows", &leaf_rows_path, e))?,
        )
        .lines(),
        path: leaf_rows_path.clone(),
    };
    let file = crate::storage_meter::create(rows_path)
        .map_err(|e| JobError::io("create coarse rows", rows_path, e))?;
    let mut writer = BufWriter::new(file);
    let mut nodes = captured.tree.nodes.reader()?;
    let mut streams = LeafStreams {
        triangles: captured.triangles.reader()?,
        depths: captured.corner_depths.reader()?,
        rows: rows.reader()?.peekable(),
    };
    let spill = std::cell::RefCell::new(store::spill::Manager::new(
        &captured.scratch,
        scratch_ledger,
        held_spill_bound(captured, input.config, settings.cap)
            .ok_or_else(|| resource("held spill bound overflows"))?,
    ));
    let ready_limit = store::spill::limit(captured.tree.stats.height);
    let total = captured.tree.stats.internal;
    input.phases.progress(Phase::HlodGeometry, 0, Some(total))?;
    let mut passed = 0u64;
    // Each built cell's interval on its worker, for the walk's worker use (#343).
    let mut spans: Vec<utilisation::CellSpan> = Vec::new();
    let pool_started = std::time::Instant::now();
    let keep = std::cell::RefCell::new(KeepWalk::default());
    // Root recovery v2: every stand-in attempt, in arrival order (sorted after the walk).
    let attempts = std::cell::RefCell::new(Vec::<StandInAttempt>::new());
    let outcome = pool.in_place_scope(|scope| -> Result<(), JobError> {
        type Message = (u64, u64, HeldDone, Option<utilisation::CellSpan>);
        let (sender, receiver) = mpsc::channel::<Message>();
        let mut stack: Vec<Frame> = Vec::new();
        // Finished children: one built tile, a complete frontier, or unavailable input.
        let mut ready: HashMap<u64, Vec<store::spill::Held>> = HashMap::new();
        let omitted_ids = std::cell::RefCell::new(std::collections::HashSet::<u64>::new());
        // Root recovery v2: each omitted cell's published frontier, by walk id.
        let frontier_of = std::cell::RefCell::new(HashMap::<u64, Vec<recovery::Input>>::new());
        // Root recovery v2: the frontier labels' union, and each stand-in's surviving labels.
        let label_union = std::cell::RefCell::new(recovery::LabelUnion::default());
        let label_leases =
            std::cell::RefCell::new(Vec::<crate::mesh_large::resources::Lease>::new());
        let label_charged = std::cell::Cell::new(0u64);
        let v2_off = std::cell::Cell::new(false);
        // The root's extra S2 batches' memory (`Closed::s2_width`), held to the walk's end.
        let root_lease = std::cell::RefCell::new(None::<crate::mesh_large::resources::Lease>);
        // Root recovery v2: omitted cells whose stand-in holds fold faces.
        let si_folds = std::cell::RefCell::new(std::collections::HashSet::<u64>::new());
        let si_labels =
            std::cell::RefCell::new(HashMap::<u64, Vec<(recovery::Canon, recovery::Label)>>::new());
        // Finished tiles holding admitted folds (A2), by walk id.
        let carriers = std::cell::RefCell::new(std::collections::HashSet::<u64>::new());
        let mut pending: Vec<Closed> = Vec::new();
        let mut finished_rows: BTreeMap<u64, Finished> = BTreeMap::new();
        let (mut next_id, mut next_seq, mut written, mut inflight) = (0u64, 0u64, 0u64, 0usize);
        let mut leaf = 0u32;
        let stage = input.stage;
        // Spawn every pending parent whose children are ready, in postorder, while workers
        // and the ledger admit its job.
        // One parent job on a worker: `overlay` holds the splits it builds with, and `keep`
        // whether a failed ladder may keep stuck border vertices (a first build only).
        let launch = |closed: Closed,
                      children: Vec<TileGeometry>,
                      overlay: borders::Overlay,
                      keep: bool,
                      job_lease: crate::mesh_large::resources::Lease,
                      inflight: &mut usize| {
            let sender = sender.clone();
            *inflight += 1;
            scope.spawn(move |_| {
                let (id, seq) = (closed.id, closed.seq);
                let (depth, start) = (closed.key.depth, std::time::Instant::now());
                let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut built = build_tile(job, &closed, children, audit, &overlay, keep)?;
                    // Reloaded inputs remain charged if failure returns the frontier, or
                    // when they are held for a second build (D). Resident inputs already own
                    // their leases. A successful output takes only its own part of the
                    // existing job admission.
                    let mut lease = job_lease;
                    for tile in built.0.iter_mut().chain(built.3.children.iter_mut()) {
                        let held = tile.check_charge()?;
                        if tile.lease.is_none() {
                            tile.lease = Some(lease.split(held).ok_or_else(|| {
                                state("returned frontier exceeds its job admission")
                            })?);
                        }
                    }
                    Ok(built)
                }))
                .unwrap_or_else(|_| Err(state("HLOD worker panicked")));
                let done = done.map(|(tiles, row, timing, kept)| {
                    (
                        tiles
                            .into_iter()
                            .map(store::spill::Held::Resident)
                            .collect(),
                        row,
                        timing,
                        kept,
                    )
                });
                let span = utilisation::CellSpan {
                    depth,
                    start,
                    end: std::time::Instant::now(),
                };
                let _ = sender.send((id, seq, done, Some(span)));
            });
        };
        let spawn = |pending: &mut Vec<Closed>,
                     ready: &mut HashMap<u64, Vec<store::spill::Held>>,
                     inflight: &mut usize|
         -> Result<(), JobError> {
            // D: cells building again with their chords' final splits go first.
            while *inflight < jobs {
                let Some(&id) = keep.borrow().rebuilds.first() else {
                    break;
                };
                // A root built again holds its measurement batch again (its extra width
                // stays leased in `root_lease`).
                let admit = if keep
                    .borrow()
                    .spawned
                    .get(&id)
                    .is_some_and(|c| c.s2_width > 0)
                {
                    job_bytes.saturating_add(error::root_bytes(1, settings.nearest_steps))
                } else {
                    job_bytes
                };
                let job_lease = loop {
                    if let Some(lease) = ledger.try_lease(admit, 0) {
                        break Some(lease);
                    }
                    if !spill.borrow_mut().spill_one(ready)? {
                        break None;
                    }
                };
                let Some(job_lease) = job_lease else {
                    return Ok(());
                };
                let (closed, overlay) = {
                    let mut k = keep.borrow_mut();
                    k.rebuilds.remove(0);
                    let closed = k
                        .spawned
                        .get(&id)
                        .cloned()
                        .ok_or_else(|| state("a cell to build again was never spawned"))?;
                    (closed, k.overlay.clone())
                };
                let children: Vec<TileGeometry> = ready
                    .remove(&(HOLD | id))
                    .unwrap_or_default()
                    .into_iter()
                    .map(|g| g.load())
                    .collect::<Result<_, JobError>>()?;
                launch(closed, children, overlay, false, job_lease, inflight);
            }
            let mut i = 0;
            while i < pending.len() && *inflight < jobs {
                if !pending[i].children.iter().all(|c| ready.contains_key(c)) {
                    i += 1;
                    continue;
                }
                let has_omission = pending[i]
                    .children
                    .iter()
                    .any(|c| omitted_ids.borrow().contains(c));
                // Quick mode has no root recovery: a recovered root is an ideal build,
                // which cannot stand over quick children. An omitted quick cell's
                // ancestors are omitted.
                let root = settings.mutation.recovery()
                    && settings.coarse == CoarseMode::Ideal
                    && (pending[i].ownership_root
                        || job.borders.publication_depth(pending[i].key)? == 0);
                // Root recovery v2: with every omitted child's stand-in ready, the cell
                // builds its own stand-in (or, at the root, the recovered root) over the
                // published frontier below it, in rank order.
                let v2 = settings.mutation.recovery_v2()
                    && settings.coarse == CoarseMode::Ideal
                    && !v2_off.get();
                let v2_frontier = if has_omission
                    && v2
                    && pending[i].children.iter().all(|c| !ready[c].is_empty())
                {
                    let (mut keys, mut local, mut whole) = (Vec::new(), Vec::new(), true);
                    for c in &pending[i].children {
                        if omitted_ids.borrow().contains(c) {
                            match frontier_of.borrow().get(c) {
                                Some(f) => keys.extend(f.iter().cloned()),
                                None => whole = false,
                            }
                        } else {
                            for g in &ready[c] {
                                let input = recovery::Input {
                                    key: TileKey {
                                        depth: job.borders.publication_depth(g.key())?,
                                        ..g.key()
                                    },
                                    triangles: u32::try_from(g.triangles()).unwrap_or(u32::MAX),
                                };
                                local.push(input.clone());
                                keys.push(input);
                            }
                        }
                    }
                    (whole && keys.len() <= recovery::FRONTIER).then_some((keys, local))
                } else {
                    None
                };
                if has_omission && v2_frontier.is_none() {
                    for c in &pending[i].children {
                        frontier_of.borrow_mut().remove(c);
                        si_labels.borrow_mut().remove(c);
                    }
                    let closed = pending.remove(i);
                    // Root recovery v2 found no stand-in for some child: the omission
                    // propagates and nothing is retained.
                    let retained = Vec::new();
                    let mut frontier = Vec::new();
                    for c in &closed.children {
                        let was_omitted = omitted_ids.borrow_mut().remove(c);
                        for geometry in ready.remove(c).unwrap() {
                            if !was_omitted {
                                frontier.push(TileKey {
                                    depth: job.borders.publication_depth(geometry.key())?,
                                    ..geometry.key()
                                });
                            }
                        }
                    }
                    if closed
                        .children
                        .iter()
                        .any(|c| carriers.borrow().contains(c))
                    {
                        carriers.borrow_mut().insert(closed.id);
                    }
                    omitted_ids.borrow_mut().insert(closed.id);
                    *inflight += 1;
                    let omitted = Finished::Omitted {
                        key: closed.key,
                        reason: OmissionReason::DescendantOmission,
                        frontier,
                        topology: Default::default(),
                        topology_attempts: 0,
                        construction_topology: None,
                        root_search: None,
                        p1: None,
                    };
                    keep.borrow_mut().spawned.insert(closed.id, closed.clone());
                    let _ = sender.send((
                        closed.id,
                        closed.seq,
                        Ok((
                            retained,
                            omitted,
                            appearance::Timing::default(),
                            Kept::default(),
                        )),
                        None,
                    ));
                    continue;
                }
                // D: a cell builds once its chords' co-owners under other parents that come
                // before it are final, so it reads their splits (`Borders::co_owner_groups`).
                // A stand-in has no chords (v2).
                if v2_frontier.is_none() || root {
                    let id = pending[i].id;
                    let mut k = keep.borrow_mut();
                    if let std::collections::hash_map::Entry::Vacant(e) = k.earlier.entry(id) {
                        e.insert(job.borders.co_owner_groups(pending[i].key)?.1);
                    }
                    if !k.earlier[&id].iter().all(|n| k.final_nodes.contains(n)) {
                        i += 1;
                        continue;
                    }
                    k.earlier.remove(&id);
                }
                let merged: u64 = pending[i]
                    .children
                    .iter()
                    .flat_map(|c| ready[c].iter())
                    .map(|g| g.triangles())
                    .sum();
                if merged > job_inputs {
                    return Err(state(format!(
                        "a parent job merges {merged} triangles, past its planned {job_inputs}"
                    )));
                }
                job_peak.set(job_peak.get().max(merged));
                // The root measures in fixed batches (`error::ROOT_BATCH`): its job also
                // holds one batch's source query, search frontier and window buffers
                // (`error::root_bytes`), planned in the stage minimum.
                let root_s2 = pending[i].ownership_root
                    || job.borders.publication_depth(pending[i].key)? == 0;
                let admit = if root_s2 {
                    job_bytes.saturating_add(error::root_bytes(1, settings.nearest_steps))
                } else {
                    job_bytes
                };
                let job_lease = loop {
                    if let Some(lease) = ledger.try_lease(admit, 0) {
                        break Some(lease);
                    }
                    if !spill.borrow_mut().spill_one(ready)? {
                        break None;
                    }
                };
                let Some(job_lease) = job_lease else {
                    break;
                };
                let mut closed = pending.remove(i);
                closed.recover = has_omission;
                closed.v2_off = v2_off.get();
                // The root runs as many batches at once as the workers and the ledger
                // admit, each with its own query and frontier. The results do not depend
                // on it.
                if root_s2 {
                    debug_assert!(root_lease.borrow().is_none(), "one root per walk");
                    let one = error::root_bytes(1, settings.nearest_steps);
                    let mut width = jobs.max(1);
                    while width > 1 {
                        let extra = error::root_bytes(width, settings.nearest_steps) - one;
                        if let Some(lease) = ledger.try_lease(extra, 0) {
                            *root_lease.borrow_mut() = Some(lease);
                            break;
                        }
                        width -= 1;
                    }
                    closed.s2_width = width;
                }
                closed.stand_in_folds = closed
                    .children
                    .iter()
                    .any(|c| si_folds.borrow().contains(c));
                if let Some((keys, local)) = v2_frontier {
                    for c in &closed.children {
                        frontier_of.borrow_mut().remove(c);
                        if let Some(list) = si_labels.borrow_mut().remove(c) {
                            let key = ready[c][0].key();
                            closed.stand_in_labels.push((key, list));
                        }
                    }
                    if root {
                        closed.label_union =
                            Some(std::sync::Arc::new(label_union.borrow().clone()));
                    }
                    if root {
                        closed.frontier = keys;
                    } else {
                        closed.recover = false;
                        closed.stand_in_only = true;
                        closed.frontier = local;
                        frontier_of.borrow_mut().insert(closed.id, keys);
                    }
                }
                for c in &closed.children {
                    omitted_ids.borrow_mut().remove(c);
                }
                closed.folds_below = closed.stand_in_folds
                    || closed
                        .children
                        .iter()
                        .any(|c| carriers.borrow().contains(c));
                if closed.folds_below {
                    carriers.borrow_mut().insert(closed.id);
                }
                let children: Vec<TileGeometry> = closed
                    .children
                    .iter()
                    .flat_map(|c| ready.remove(c).unwrap())
                    .map(|g| g.load())
                    .collect::<Result<_, JobError>>()?;
                keep.borrow_mut().spawned.insert(closed.id, closed.clone());
                // Its own depth's splits here are final: they come from cells that built
                // before it, under other parents (`Borders::co_owner_groups`).
                let view = keep.borrow().overlay.clone();
                launch(closed, children, view, true, job_lease, inflight);
            }
            Ok(())
        };
        // Publish a final result: the walk's bookkeeping, its geometry for the parent and
        // its row for postorder writing.
        let finish = |id: u64,
                      seq: u64,
                      geometry: Vec<store::spill::Held>,
                      row: Finished,
                      timing: appearance::Timing,
                      ready: &mut HashMap<u64, Vec<store::spill::Held>>,
                      finished_rows: &mut BTreeMap<u64, Finished>|
         -> Result<(), JobError> {
            match &row {
                Finished::Row(r) => {
                    if r.carries_folds {
                        carriers.borrow_mut().insert(id);
                    } else {
                        carriers.borrow_mut().remove(&id);
                    }
                }
                Finished::Omitted { .. } => {
                    omitted_ids.borrow_mut().insert(id);
                }
            }
            {
                let mut t = timings.borrow_mut();
                t.surface += timing.surface;
                t.charts += timing.charts;
                t.query += timing.query;
                t.sample += timing.sample;
                t.encode += timing.encode;
            }
            ready.insert(id, geometry);
            #[cfg(test)]
            if settings.mutation.force_spill() {
                while spill.borrow_mut().spill_one(ready)? {}
            }
            finished_rows.insert(seq, row);
            Ok(())
        };
        // D: settle the waiting cells whose co-owners have all resolved, and publish what
        // became final.
        let drain = |ready: &mut HashMap<u64, Vec<store::spill::Held>>,
                     finished_rows: &mut BTreeMap<u64, Finished>|
         -> Result<(), JobError> {
            let released = {
                let mut k = keep.borrow_mut();
                settle_keep(&mut k, job.borders, ready)?;
                std::mem::take(&mut k.released)
            };
            for (id, seq, geometry, row, timing) in released {
                finish(id, seq, geometry, row, timing, ready, finished_rows)?;
            }
            Ok(())
        };
        let mut receive = |pending: &mut Vec<Closed>,
                           ready: &mut HashMap<u64, Vec<store::spill::Held>>,
                           inflight: &mut usize,
                           finished_rows: &mut BTreeMap<u64, Finished>|
         -> Result<(), JobError> {
            if *inflight == 0 {
                return Err(resource(
                    "HLOD stage cannot admit its next tile within the memory budget",
                ));
            }
            let (id, seq, done, span) = receiver
                .recv()
                .map_err(|_| state("HLOD worker ended without a result"))?;
            *inflight -= 1;
            spans.extend(span);
            let (geometry, row, timing, mut kept) = done?;
            if let Some(attempt) = kept.stand_in.take() {
                if attempt.4 > 0 {
                    si_folds.borrow_mut().insert(id);
                }
                attempts.borrow_mut().push(attempt);
            }
            if let Some(labels) = kept.labels.take().filter(|_| !v2_off.get()) {
                label_union.borrow_mut().add(&labels);
                if matches!(row, Finished::Omitted { .. }) {
                    si_labels.borrow_mut().insert(id, labels.stand_in);
                }
                // Charge the labels as they grow: the walk's union, the recovered root's
                // snapshot, its job's working copy and `dropped`'s class sets (5x), the
                // stand-ins' lists, and the omitted cells' published frontiers.
                let held: u64 = si_labels
                    .borrow()
                    .values()
                    .map(|l| (l.len() * 20 * 16 / 7) as u64)
                    .sum();
                let frontiers: u64 = frontier_of
                    .borrow()
                    .values()
                    .map(|f| (f.len() * std::mem::size_of::<recovery::Input>() * 16 / 7) as u64)
                    .sum();
                let need = 5 * label_union.borrow().bytes() + held + frontiers;
                let charged = label_charged.get();
                if need > charged {
                    let lease = loop {
                        if let Some(lease) = ledger.try_lease(need - charged, 0) {
                            break Some(lease);
                        }
                        if !spill.borrow_mut().spill_one(ready)? {
                            break None;
                        }
                    };
                    match lease {
                        Some(lease) => {
                            label_leases.borrow_mut().push(lease);
                            label_charged.set(need);
                        }
                        None => {
                            // Past the budget: give root recovery up for this walk. Every
                            // later omission propagates, as without it, and the root stays
                            // omitted; the labels' memory is released.
                            v2_off.set(true);
                            *label_union.borrow_mut() = recovery::LabelUnion::default();
                            si_labels.borrow_mut().clear();
                            frontier_of.borrow_mut().clear();
                            label_leases.borrow_mut().clear();
                            label_charged.set(0);
                        }
                    }
                }
            }
            if matches!(row, Finished::Omitted { .. }) && !kept.frontier.is_empty() && !v2_off.get()
            {
                frontier_of
                    .borrow_mut()
                    .insert(id, std::mem::take(&mut kept.frontier));
            }
            {
                let mut k = keep.borrow_mut();
                if k.rebuilding.remove(&id) {
                    // A second build is final; the inputs it held go with it.
                    let closed = k
                        .spawned
                        .remove(&id)
                        .ok_or_else(|| state("a rebuilt cell was never spawned"))?;
                    k.final_nodes.insert(job.borders.node_id(closed.key)?);
                    k.rebuilt_omitted += u64::from(matches!(row, Finished::Omitted { .. }));
                    k.released.push((id, seq, geometry, row, timing));
                } else {
                    // A first build: the cell resolves for its chords' co-owners.
                    let closed = k
                        .spawned
                        .get(&id)
                        .cloned()
                        .ok_or_else(|| state("a finished cell was never spawned"))?;
                    let node = job.borders.node_id(closed.key)?;
                    k.resolved.insert(node);
                    k.kept_vertices += kept.sites.len() as u64;
                    k.refused_earlier += kept.refused_earlier;
                    k.records.extend(kept.record.clone());
                    if !kept.sites.is_empty() {
                        k.sites
                            .entry(closed.key.depth)
                            .or_default()
                            .extend(kept.sites.iter().copied());
                    }
                    match row {
                        Finished::Omitted { .. } => {
                            k.spawned.remove(&id);
                            k.final_nodes.insert(node);
                            k.released.push((id, seq, geometry, row, timing));
                        }
                        Finished::Row(_) => {
                            // It waits only for its siblings (its parent waits for them too).
                            let co_owners = job.borders.co_owner_groups(closed.key)?.0;
                            if !kept.children.is_empty() {
                                ready.insert(
                                    HOLD | id,
                                    kept.children
                                        .into_iter()
                                        .map(store::spill::Held::Resident)
                                        .collect(),
                                );
                            }
                            ready.insert(WAIT | id, geometry);
                            k.waiting.insert(
                                id,
                                Waiting {
                                    node,
                                    co_owners,
                                    local: kept.local,
                                    row,
                                    timing,
                                },
                            );
                            k.note_holds(ready);
                        }
                    }
                }
            }
            drain(ready, finished_rows)?;
            spawn(pending, ready, inflight)
        };
        // Write finished rows in postorder once their published depth is final.
        let mut flush = |finished_rows: &mut BTreeMap<u64, Finished>,
                         publish: &mut HashMap<u64, Publish>,
                         written: &mut u64|
         -> Result<(), JobError> {
            while publish.get(written).is_some_and(|p| p.done)
                && finished_rows.contains_key(written)
            {
                let finished = finished_rows.remove(written).unwrap();
                let Publish { depth, chain, .. } = publish.remove(written).unwrap();
                let mut row = match finished {
                    Finished::Row(row) => *row,
                    Finished::Omitted {
                        key,
                        reason,
                        frontier,
                        topology,
                        topology_attempts,
                        construction_topology,
                        root_search,
                        p1,
                    } => {
                        if let Some(report_p1) = p1 {
                            report.p1_records.push(P1Record {
                                first: key.first,
                                depth: key.depth,
                                report: *report_p1,
                            });
                        }
                        if let Some((search, cpu, timing)) = root_search {
                            report.root_competition_timing.add(timing);
                            report.error_measurement.nearest.add(search);
                            report.root_competition_cpu_seconds += cpu;
                        }
                        let source = reason.source();
                        report.borders_by_depth[key.depth as usize]
                            .attempted_topology
                            .add(*topology);
                        report.borders_by_depth[key.depth as usize].frontier_tiles +=
                            frontier.len() as u64;
                        // The cell and every pass-through cell above it publish no content.
                        report.omission_sources += u64::from(source);
                        for d in std::iter::once(key.depth).chain(chain) {
                            if let Some(audit) = audit {
                                audit.omitted(
                                    TileKey { depth: d, ..key },
                                    if d == key.depth {
                                        reason
                                    } else {
                                        OmissionReason::DescendantOmission
                                    },
                                    if d == key.depth { &frontier } else { &[] },
                                    if d == key.depth {
                                        *topology
                                    } else {
                                        Default::default()
                                    },
                                    if d == key.depth { topology_attempts } else { 0 },
                                    if d == key.depth {
                                        construction_topology
                                    } else {
                                        None
                                    },
                                )?;
                            }
                            report.omitted_proxies += 1;
                            let d = d as usize;
                            report.omitted_by_depth[d] += 1;
                            report.borders_by_depth[d].omitted_cells += 1;
                            report.borders_by_depth[d].omission_sources +=
                                u64::from(source && d == key.depth as usize);
                        }
                        *written += 1;
                        continue;
                    }
                };
                if depth != row.depth {
                    // Published at the top of its single-child chain: the member is named
                    // for that cell.
                    let key = TileKey {
                        first: row.first,
                        end: row.end,
                        depth,
                        leaf_begin: row.leaf_begin,
                        leaf_end: row.leaf_end,
                    };
                    let (from, to) = (stage.join(&row.uri), stage.join(key.uri()));
                    fs::rename(&from, &to)
                        .map_err(|e| JobError::io("rename coarse tile", &from, e))?;
                    row.uri = key.uri();
                    row.depth = depth;
                }
                // Publication may collapse a single-child chain. Resolve its contract at
                // the published depth even when durable audit output is disabled.
                let key = TileKey {
                    first: row.first,
                    end: row.end,
                    depth: row.depth,
                    leaf_begin: row.leaf_begin,
                    leaf_end: row.leaf_end,
                };
                // A quick tile was built without a contract: it reports the empty one.
                let contract = if row.quick.is_some() {
                    free_contract(job, key)?
                } else {
                    job.borders
                        .contract_with(
                            key,
                            job.input
                                .settings
                                .mutation
                                .contract_rows(job.input.settings.cap),
                            &keep.borrow().overlay,
                        )?
                        .ok_or_else(|| state("published tile has no bounded contract"))?
                };
                row.border_epsilon = contract
                    .certificates
                    .iter()
                    .map(|c| c.epsilon)
                    .fold(0., f64::max);
                row.terminal_locks = contract.terminal_locks();
                if let Some(audit) = audit {
                    row.audit_record = Some(audit.tile(&row, &contract)?);
                }
                if row.recovery.is_some() {
                    report.recovery.clone_from(&row.recovery);
                }
                tally(report, &row);
                serde_json::to_writer(&mut writer, &row).map_err(|e| state(e.to_string()))?;
                writer
                    .write_all(b"\n")
                    .map_err(|e| JobError::io("write coarse rows", rows_path, e))?;
                *written += 1;
                input
                    .phases
                    .progress(Phase::HlodGeometry, *written, Some(total))?;
            }
            Ok(())
        };
        let mut kinds: HashMap<u64, Child> = HashMap::new();
        let mut publish: HashMap<u64, Publish> = HashMap::new();
        let passed = &mut passed;
        let close = |stack: &mut Vec<Frame>,
                     pending: &mut Vec<Closed>,
                     leaf: u32,
                     next_seq: &mut u64,
                     kinds: &mut HashMap<u64, Child>,
                     publish: &mut HashMap<u64, Publish>,
                     passed: &mut u64|
         -> Result<(), JobError> {
            let frame = stack.pop().ok_or_else(|| state("no open frame"))?;
            if frame.children.is_empty() {
                return Err(state("an internal tile closed without children"));
            }
            // Pass-through: a single coarse child is the whole cell, and its parent would be
            // the same tile (input within the cap is kept as is). The child is published at
            // the top of the chain instead, and the cells below it there publish no content.
            // Same rank range and leaf interval, so the same outer interface.
            if let ([only], 1) = (&frame.children[..], frame.started) {
                let border_chain = !matches!(kinds.get(only), Some(Child::Coarse(_)))
                    || job.borders.can_collapse(
                        frame.node.first,
                        frame.node.end,
                        frame.node.depth(),
                    )?;
                let only = *only;
                if let Some(Child::Coarse(seq)) = kinds.get(&only).copied().filter(|_| border_chain)
                {
                    let p = publish
                        .get_mut(&seq)
                        .ok_or_else(|| state("a coarse child without its row"))?;
                    p.depth = frame.node.depth();
                    p.chain.push(p.depth);
                    match stack.last_mut() {
                        Some(parent) => adopt(parent, only, kinds, publish),
                        None => p.done = true,
                    }
                    // A pass-through cell never builds: its chords' co-owners need not wait.
                    let node = job.borders.node_id(TileKey {
                        first: frame.node.first,
                        end: frame.node.end,
                        depth: frame.node.depth(),
                        leaf_begin: 0,
                        leaf_end: 0,
                    })?;
                    let mut k = keep.borrow_mut();
                    k.resolved.insert(node);
                    k.final_nodes.insert(node);
                    drop(k);
                    *passed += 1;
                    return Ok(());
                }
            }
            let single_leaf = matches!(
                frame.children[..],
                [only] if matches!(kinds.get(&only), Some(Child::Leaf))
            );
            // The cell publishes its own tile, so its children's published depths are final
            // (a single coarse child it cannot collapse onto included). A row already
            // final may already be written.
            for c in &frame.children {
                if let Some(Child::Coarse(seq)) = kinds.remove(c) {
                    if let Some(p) = publish.get_mut(&seq) {
                        p.done = true;
                    }
                }
            }
            let closed = Closed {
                id: frame.id,
                seq: *next_seq,
                key: TileKey {
                    first: frame.node.first,
                    end: frame.node.end,
                    depth: frame.node.depth(),
                    leaf_begin: frame.leaf_begin,
                    leaf_end: leaf,
                },
                children: frame.children,
                single_leaf,
                ownership_root: stack.is_empty(),
                recover: false,
                stand_in_only: false,
                frontier: Vec::new(),
                stand_in_labels: Vec::new(),
                label_union: None,
                v2_off: false,
                stand_in_folds: false,
                s2_width: 0,
                folds_below: false,
            };
            *next_seq += 1;
            kinds.insert(closed.id, Child::Coarse(closed.seq));
            publish.insert(
                closed.seq,
                Publish {
                    depth: closed.key.depth,
                    done: stack.is_empty(),
                    chain: Vec::new(),
                },
            );
            if let Some(parent) = stack.last_mut() {
                adopt(parent, closed.id, kinds, publish);
            }
            pending.push(closed);
            Ok(())
        };
        let run = (|| -> Result<(), JobError> {
            for node in nodes.by_ref() {
                let node = node?;
                check()?;
                // While the child window is full, read nothing further and let in-flight jobs
                // finish. No earlier tile needs a leaf not yet read (it is closed), so this
                // never blocks the walk. Finished rows waiting for earlier tiles are charged
                // for every internal cell (`queued_rows_bytes`): they never stop the reading,
                // since a built cell waiting for its siblings (D) can hold back the rows of
                // their whole subtrees.
                while ready.len() + pending.len() + inflight >= ready_limit && inflight > 0 {
                    receive(&mut pending, &mut ready, &mut inflight, &mut finished_rows)?;
                    flush(&mut finished_rows, &mut publish, &mut written)?;
                }
                while stack.last().is_some_and(|f| f.node.end <= node.first) {
                    close(
                        &mut stack,
                        &mut pending,
                        leaf,
                        &mut next_seq,
                        &mut kinds,
                        &mut publish,
                        passed,
                    )?;
                    drain(&mut ready, &mut finished_rows)?;
                    flush(&mut finished_rows, &mut publish, &mut written)?;
                    spawn(&mut pending, &mut ready, &mut inflight)?;
                }
                let id = next_id;
                next_id += 1;
                if let Some(parent) = stack.last_mut() {
                    parent.started += 1;
                    settle(parent, &kinds, &mut publish);
                }
                if node.kind == NodeKind::Internal {
                    stack.push(Frame {
                        id,
                        node,
                        leaf_begin: leaf,
                        children: Vec::new(),
                        started: 0,
                    });
                    continue;
                }
                let charge = node
                    .triangles()
                    .saturating_mul(store::LEAF_READ_BYTES_PER_TRIANGLE)
                    .saturating_add(store::LEAF_READ_FIXED_BYTES);
                let mut lease = loop {
                    // Read-ahead keeps one job's admission free for the parents it feeds.
                    if let Some(lease) = ledger.try_lease(charge, job_bytes) {
                        break lease;
                    }
                    if inflight == 0 && spill.borrow_mut().spill_one(&mut ready)? {
                        continue;
                    }
                    receive(&mut pending, &mut ready, &mut inflight, &mut finished_rows)?;
                    flush(&mut finished_rows, &mut publish, &mut written)?;
                };
                let error = leaf_errors.next(node.first)?;
                let mut tile = read_leaf(&node, leaf, captured, &mut streams, error, check)?;
                lease.shrink(tile.check_charge()?);
                tile.lease = Some(lease);
                leaf += 1;
                match stack.last_mut() {
                    Some(parent) => {
                        kinds.insert(id, Child::Leaf);
                        adopt(parent, id, &kinds, &mut publish);
                        ready.insert(id, vec![store::spill::Held::Resident(tile)]);
                        #[cfg(test)]
                        if settings.mutation.force_spill() {
                            while spill.borrow_mut().spill_one(&mut ready)? {}
                        }
                    }
                    None => {
                        return Err(state(
                            "a leaf without a parent in a tree with internal tiles",
                        ))
                    }
                }
            }
            while !stack.is_empty() {
                close(
                    &mut stack,
                    &mut pending,
                    leaf,
                    &mut next_seq,
                    &mut kinds,
                    &mut publish,
                    passed,
                )?;
            }
            drain(&mut ready, &mut finished_rows)?;
            spawn(&mut pending, &mut ready, &mut inflight)?;
            let unsettled = |k: &KeepWalk| !k.waiting.is_empty() || !k.rebuilds.is_empty();
            while !pending.is_empty() || inflight > 0 || unsettled(&keep.borrow()) {
                if inflight == 0 {
                    drain(&mut ready, &mut finished_rows)?;
                    spawn(&mut pending, &mut ready, &mut inflight)?;
                    if inflight == 0 && pending.is_empty() {
                        if unsettled(&keep.borrow()) {
                            return Err(state("a built cell waits for co-owners that never built"));
                        }
                        break;
                    }
                }
                receive(&mut pending, &mut ready, &mut inflight, &mut finished_rows)?;
                flush(&mut finished_rows, &mut publish, &mut written)?;
            }
            flush(&mut finished_rows, &mut publish, &mut written)?;
            if written + *passed != total || !publish.is_empty() || streams.rows.next().is_some() {
                return Err(state("coarse tiles or interface rows differ from the tree"));
            }
            Ok(())
        })();
        if run.is_err() {
            // Let running workers finish so the scope can end; their results are dropped.
            while inflight > 0 {
                if receiver.recv().is_err() {
                    break;
                }
                inflight -= 1;
            }
        }
        run
    });
    let pool_ended = std::time::Instant::now();
    outcome?;
    let keep = keep.into_inner();
    let mut attempts = attempts.into_inner();
    attempts.sort_unstable_by_key(|a| (a.1, a.0));
    report.recovery_v2_stand_ins = attempts;
    report.kept_vertices = keep.kept_vertices;
    report.rebuilt_cells = keep.rebuilt;
    report.keep_peak_waiting = keep.peak_waiting;
    report.keep_peak_held_triangles = keep.peak_held_triangles;
    report.keep_refused_earlier = keep.refused_earlier;
    let mut records = keep.records;
    records.sort_by_key(|r| (r.first, r.depth));
    report.keep_records = records;
    report.rebuilt_omitted = keep.rebuilt_omitted;
    report.keep_dropped_at_settle = keep.dropped_at_settle.len() as u64;
    let workers = u32::try_from(jobs).unwrap_or(u32::MAX);
    let utilisation = utilisation::measure(workers, pool_started, pool_ended, &spans);
    report.pass_through = passed;
    report.max_job_input_triangles = job_peak.get();
    if passed > 0 {
        // Pass-through cells complete with their child.
        input
            .phases
            .progress(Phase::HlodGeometry, total, Some(total))?;
    }
    if streams.triangles.next().transpose()?.is_some() || leaf_errors.lines.next().is_some() {
        return Err(state("HLOD walk did not consume every leaf"));
    }
    writer
        .flush()
        .and_then(|_| writer.get_ref().sync_all())
        .map_err(|e| JobError::io("finish coarse rows", rows_path, e))?;
    Ok((
        ledger.peak(),
        timings.into_inner(),
        spill.into_inner().stats(),
        utilisation,
    ))
}
