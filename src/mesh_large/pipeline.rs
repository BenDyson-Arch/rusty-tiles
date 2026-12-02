//! One operation owns capture, private leaves, archive serialization and publication.
use super::{
    config::{Jobs, TreeConfig},
    delivery::{self, DeliveryFacts, MeshTilesetRequest},
    full,
    hlod::{HlodDiagnostics, HlodMemoryPlan},
    input::StreamSource,
    leaves::producer,
    phases::{Phase, PhaseSeconds, Phases, StepProgress},
    resources::MemoryBudget,
    run_report::RunReport,
    source_crs::{MeshSourceCrs, MeshSourceCrsReport},
    subset::{MeshSubset, MeshSubsetReport},
    weld::{MeshWeld, MeshWeldReport},
};
use crate::{
    mesh_archive::ResolvedPlacement, runtime::Staging, CleanupDiagnostic, JobError, JobErrorKind,
    JobFailure, MeshPlacement, MeshPlacementReport, OutputPolicy, RunControl, RunEvent,
};
use serde::Serialize;
use std::{
    io,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    str::FromStr,
};

/// Provisional texture profiles; their constants are implementation choices.
pub use super::hlod::CoarseMode;
pub use producer::LeafProfile as TilerProfile;
pub use producer::LeafStageDiagnostics;

impl FromStr for TilerProfile {
    type Err = JobError;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "fast" => Ok(Self::Fast),
            "balanced" => Ok(Self::Balanced),
            "quality" => Ok(Self::Quality),
            "lossless" => Ok(Self::Lossless),
            _ => Err(invalid(
                "profile must be fast, balanced, quality or lossless",
            )),
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TilerJobs {
    #[default]
    Auto,
    Maximum(NonZeroUsize),
}
impl FromStr for TilerJobs {
    type Err = JobError;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value == "auto" {
            return Ok(Self::Auto);
        }
        if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(n) = value.parse::<NonZeroUsize>() {
                return Ok(Self::Maximum(n));
            }
        }
        Err(invalid("jobs must be auto or a positive integer maximum"))
    }
}
impl From<TilerJobs> for Jobs {
    fn from(value: TilerJobs) -> Self {
        match value {
            TilerJobs::Auto => Self::Auto,
            TilerJobs::Maximum(n) => Self::Fixed(n),
        }
    }
}
#[derive(Clone, Debug)]
pub struct TilerRequest {
    input: PathBuf,
    output: PathBuf,
    profile: TilerProfile,
    coarse_mode: CoarseMode,
    jobs: TilerJobs,
    scratch_dir: Option<PathBuf>,
    placement: MeshPlacement,
    source_crs: Option<MeshSourceCrs>,
    subset: Option<MeshSubset>,
    weld: Option<MeshWeld>,
    policy: OutputPolicy,
    memory_budget: Option<u64>,
    report_path: Option<PathBuf>,
    stage_timing: bool,
    #[cfg(test)]
    hlod: super::hlod::Settings,
    /// Test seam: smaller leaves, so small inputs get coarse levels.
    #[cfg(test)]
    leaf_triangles: Option<u64>,
    /// Test seam: sort configuration and largest spill chunk, so small inputs spill.
    #[cfg(test)]
    test_spill: Option<(crate::spill::SortConfig, usize)>,
    /// Test seam: meter the work directory with this charge whatever its filesystem, as if
    /// it were memory-backed.
    #[cfg(test)]
    test_work_charge: Option<u64>,
    /// Test seam: let capture and the incidence pass grow their sorts under the budget
    /// (production always does; fixtures otherwise keep `test_spill`'s configuration).
    #[cfg(test)]
    test_sort_plan: bool,
}
impl TilerRequest {
    pub fn new(input: impl Into<PathBuf>, output: impl Into<PathBuf>) -> Self {
        Self {
            input: input.into(),
            output: output.into(),
            profile: TilerProfile::Balanced,
            coarse_mode: CoarseMode::Ideal,
            jobs: TilerJobs::Auto,
            scratch_dir: None,
            placement: MeshPlacement::Local,
            source_crs: None,
            subset: None,
            weld: None,
            policy: OutputPolicy::CreateNew,
            memory_budget: None,
            report_path: None,
            stage_timing: false,
            #[cfg(test)]
            hlod: super::hlod::Settings::default(),
            #[cfg(test)]
            leaf_triangles: None,
            #[cfg(test)]
            test_spill: None,
            #[cfg(test)]
            test_work_charge: None,
            #[cfg(test)]
            test_sort_plan: false,
        }
    }
    /// Declared memory budget in bytes, a ceiling for every stage of the run: never raised,
    /// and a run that cannot fit under it is refused as `resource_limit` before the binding
    /// stage allocates. Without one the run resolves the lesser of 4 GiB and half the
    /// detected host/cgroup headroom (2 GiB when headroom is undetected). Zero is refused as
    /// `invalid_request` before any source I/O.
    pub fn with_memory_budget(mut self, bytes: u64) -> Self {
        self.memory_budget = Some(bytes);
        self
    }
    #[cfg(test)]
    pub(crate) fn with_hlod_settings(mut self, settings: super::hlod::Settings) -> Self {
        self.hlod = settings;
        self
    }
    #[cfg(test)]
    pub(crate) fn with_test_leaf_triangles(mut self, leaf_triangles: u64) -> Self {
        self.leaf_triangles = Some(leaf_triangles);
        self
    }
    #[cfg(test)]
    pub(crate) fn with_test_work_charge(mut self, bytes: u64) -> Self {
        self.test_work_charge = Some(bytes);
        self
    }
    #[cfg(test)]
    pub(crate) fn with_test_spill(mut self, sort: crate::spill::SortConfig, chunk: usize) -> Self {
        self.test_spill = Some((sort, chunk));
        self
    }
    #[cfg(test)]
    pub(crate) fn with_test_sort_plan(mut self, plan: bool) -> Self {
        self.test_sort_plan = plan;
        self
    }
    pub fn with_profile(mut self, profile: TilerProfile) -> Self {
        self.profile = profile;
        self
    }
    /// How coarse tiles are built ([`CoarseMode`]); ideal by default. Leaves are the same
    /// in both modes.
    pub fn with_coarse_mode(mut self, mode: CoarseMode) -> Self {
        self.coarse_mode = mode;
        self
    }
    pub fn with_jobs(mut self, jobs: TilerJobs) -> Self {
        self.jobs = jobs;
        self
    }
    pub fn with_scratch_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.scratch_dir = Some(path.into());
        self
    }
    /// Write the run report (`docs/MESH.md`, "Run report") to `path`: a JSON summary
    /// rewritten atomically as each stage finishes, so a stopped run leaves a valid partial
    /// report. It is first written once the request is accepted, before the source is read
    /// (a report that cannot be written refuses the run), and never enters the archive.
    pub fn with_report_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.report_path = Some(path.into());
        self
    }
    /// Report the whole run's stage timing as `TilerDiagnostics::stage_timing` (the CLI
    /// asks for it when `RUSTY_TILES_STAGE_TIMING` names a file). Diagnostics only.
    pub fn with_stage_timing(mut self, stage_timing: bool) -> Self {
        self.stage_timing = stage_timing;
        self
    }
    pub fn with_placement(mut self, placement: MeshPlacement) -> Self {
        self.placement = placement;
        self
    }
    /// Map source positions through a declared CRS at capture. Mutually exclusive with a
    /// rigid placement: the root transform is derived from the source.
    pub fn with_source_crs(mut self, source_crs: MeshSourceCrs) -> Self {
        self.source_crs = Some(source_crs);
        self
    }
    /// Bake only the source triangles whose centroid lies in `subset`'s region: post-node
    /// glTF x and -z for a local source, WGS84 longitude and latitude with a source CRS.
    /// Placement, the source CRS frame and the tile grid stay those of the whole source.
    pub fn with_subset(mut self, subset: MeshSubset) -> Self {
        self.subset = Some(subset);
        self
    }
    /// Weld source vertex positions before capture (opt-in, reported): see [`MeshWeld`]. The
    /// original positions are retained for geometric-error certification.
    pub fn with_weld(mut self, weld: MeshWeld) -> Self {
        self.weld = Some(weld);
        self
    }
    pub fn with_output_policy(mut self, policy: OutputPolicy) -> Self {
        self.policy = policy;
        self
    }
}

/// Stable semantic report, also stored verbatim as conversion.json in the archive.
#[derive(Clone, Debug, Serialize)]
pub struct TilerReport {
    pub schema_version: u32,
    pub operation: &'static str,
    pub tiles_version: &'static str,
    pub gltf_version: &'static str,
    pub profile: TilerProfile,
    pub coarse_mode: CoarseMode,
    pub source_bytes: u64,
    pub external_files: u64,
    pub external_bytes: u64,
    pub triangles: u64,
    pub leaves: u64,
    pub glb_bytes: u64,
    pub maximum_glb_bytes: u64,
    pub maximum_leaf_geometry_error: f64,
    pub density_reduced_leaves: u64,
    /// Leaves whose density was lowered so one leaf job fits the declared memory budget.
    pub memory_reduced_leaves: u64,
    /// Lossy pages a stronger UASTC step delivered after a gate miss.
    pub escalated_pages: producer::EscalatedPages,
    /// Level-0-sampled pages delivered as exact PNG after every lossy step missed.
    pub lossless_fallback_pages: u64,
    /// Mip-sampled pages delivered as exact level-0 PNG, whose coarser levels the viewer
    /// generates outside the decoded guarantee; each is listed, uncapped.
    pub viewer_mip_fallback_pages: u64,
    pub viewer_mip_fallbacks: Vec<producer::ViewerMipFallback>,
    /// Escalated pages by what the profile step missed: `gate` or `codec_verify`.
    pub escalation_reasons: producer::EscalationReasons,
    /// The first escalated pages in leaf order, naming leaf, slot, sources,
    /// step and each missed gate with its level.
    pub escalation_diagnostics: Vec<producer::EscalationDiagnostic>,
    pub escalation_diagnostics_omitted: u64,
    pub tiles: u64,
    pub explicit_tiles: u64,
    pub implicit_roots: u64,
    pub implicit_tiles: u64,
    pub documents: u64,
    pub max_depth: u32,
    pub synthetic_leaves: u64,
    pub packed_leaves: u64,
    pub members: u64,
    pub member_ceiling: u64,
    pub root_geometric_error: f64,
    pub tileset_geometric_error: f64,
    pub placement: MeshPlacementReport,
    pub source_coordinates: &'static str,
    pub coordinates: &'static str,
    pub root_transform: Option<[f64; 16]>,
    /// H28 texture-space editability per tile (`unique` unless listed as `shared`).
    pub texel_ownership: producer::TexelOwnership,
    /// The resolved source CRS; omitted for local sources.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_crs: Option<MeshSourceCrsReport>,
    /// A subset bake's region, kept count and extent; omitted for a whole-source bake.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subset: Option<MeshSubsetReport>,
    /// An opt-in weld's tolerance, merged count and largest displacement; omitted without
    /// one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weld: Option<MeshWeldReport>,
}
impl TilerReport {
    fn new(
        capture: &full::FullCaptureReport,
        leaf: &producer::LeafOutputReport,
        coarse_mode: CoarseMode,
        facts: &DeliveryFacts,
    ) -> Self {
        Self {
            schema_version: 1,
            operation: "mesh_tiler",
            tiles_version: "1.1",
            gltf_version: "2.0",
            profile: leaf.profile,
            coarse_mode,
            source_bytes: capture.source_bytes,
            external_files: capture.external_files,
            external_bytes: capture.external_bytes,
            triangles: leaf.triangles,
            leaves: leaf.leaves,
            glb_bytes: leaf.glb_bytes,
            maximum_glb_bytes: leaf.maximum_glb_bytes,
            maximum_leaf_geometry_error: leaf.maximum_geometry_error,
            density_reduced_leaves: leaf.density_reduced_leaves,
            memory_reduced_leaves: leaf.memory_reduced_leaves,
            escalated_pages: leaf.escalated_pages,
            lossless_fallback_pages: leaf.lossless_fallback_pages,
            viewer_mip_fallback_pages: leaf.viewer_mip_fallback_pages,
            viewer_mip_fallbacks: leaf.viewer_mip_fallbacks.clone(),
            escalation_reasons: leaf.escalation_reasons,
            escalation_diagnostics: leaf.escalation_diagnostics.clone(),
            escalation_diagnostics_omitted: leaf.escalation_diagnostics_omitted,
            tiles: facts.tiles,
            explicit_tiles: facts.explicit_tiles,
            implicit_roots: facts.implicit_roots,
            implicit_tiles: facts.implicit_tiles,
            documents: facts.documents,
            max_depth: facts.max_depth,
            synthetic_leaves: facts.synthetic_leaves,
            packed_leaves: facts.packed_leaves,
            members: facts.members,
            member_ceiling: facts.member_ceiling,
            root_geometric_error: facts.root_geometric_error,
            tileset_geometric_error: facts.tileset_geometric_error,
            placement: facts.placement.clone(),
            source_coordinates: if capture.source_crs.is_some() {
                "source-crs"
            } else {
                "local-gltf"
            },
            coordinates: if facts.root_transform.is_some() {
                "wgs84-ecef"
            } else {
                "local-gltf"
            },
            root_transform: facts.root_transform,
            texel_ownership: leaf.texel_ownership.clone(),
            source_crs: capture.source_crs.clone(),
            subset: capture.subset.clone(),
            weld: capture.weld.clone(),
        }
    }
}
#[derive(Clone, Debug, Serialize)]
pub struct CaptureDiagnostics {
    pub jobs: u64,
    pub jobs_limited_by: &'static str,
    /// The sorts inside capture as planned under the memory budget.
    pub sort: super::capture_sort::SortPlan,
    /// The direct assembly: its plan, vertex stores (resident, spilled, routed) and buckets.
    pub assembly: super::assembly::AssemblyReport,
    pub available_memory_bytes: Option<u64>,
    pub memory_bound_bytes: u64,
    pub scratch_need_bytes: u64,
    pub scratch_logical_need_bytes: u64,
    pub scratch_logical_peak_bytes: u64,
    pub scratch_memory_backed: bool,
    /// Declared largest working set of each capture stage, retained files included.
    pub scratch_stage_bytes: super::full::ScratchStages,
    /// Measured peak of each capture stage (`hlod_incidence` runs later and reads 0).
    pub scratch_stage_peak_bytes: super::full::ScratchStages,
    /// Output-side admission reservation on the work directory and output filesystems.
    pub output_reserve_bytes: u64,
    /// Whole-run spill peak, including the HLOD stage; at most the larger of
    /// the capture, leaf image-store and HLOD stage declarations.
    pub run_scratch_peak_bytes: u64,
    pub run_scratch_bound_bytes: u64,
}
/// Run diagnostics. Fields are added as runs report more, so it is `non_exhaustive`: read
/// it, do not build it.
#[derive(Clone, Debug, Serialize)]
#[non_exhaustive]
pub struct TilerDiagnostics {
    pub requested_jobs: String,
    pub capture: CaptureDiagnostics,
    pub leaf_delivery: LeafStageDiagnostics,
    pub archive_bytes: u64,
    pub peak_held_records: u64,
    /// Wall seconds of each named phase of the run.
    pub phase_seconds: PhaseSeconds,
    /// Process CPU by sequential phase, including intervening admission work.
    pub phase_cpu_seconds: Option<PhaseSeconds>,
    /// The declared budget and each stage's admission.
    pub memory: MemoryDiagnostics,
    /// HLOD stage run facts.
    pub hlod: HlodDiagnostics,
    /// The whole run's summed per-thread stage timing (`schema`
    /// `rusty_tiles_stage_timing_v1`; the leaf stage's share is `leaf_delivery.timing`),
    /// when the request asked for it ([`TilerRequest::with_stage_timing`]); omitted
    /// otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage_timing: Option<serde_json::Value>,
}

/// D8: the resolved budget and what each stage planned and needed under it.
#[derive(Clone, Debug, Serialize)]
pub struct MemoryDiagnostics {
    pub budget: MemoryBudget,
    /// The least budget admitting every stage (the largest stage minimum); one byte
    /// less is refused before the binding stage allocates.
    pub minimum_bytes: u64,
    pub capture_minimum_bytes: u64,
    pub capture_bound_bytes: u64,
    /// The direct assembly's working set within `capture_bound_bytes` (it runs before
    /// capture's sorts; the bound charges the larger).
    pub capture_assembly_bytes: u64,
    /// A subset bake's selection within `capture_bound_bytes`: kept-triangle and
    /// kept-vertex ranks and the polygon index. Absent without a subset.
    #[serde(skip_serializing_if = "is_zero")]
    pub capture_subset_bytes: u64,
    /// An opt-in weld's union-find, bitmaps, sort, window and move readers within
    /// `capture_bound_bytes`. Absent without a weld.
    #[serde(skip_serializing_if = "is_zero")]
    pub capture_weld_bytes: u64,
    pub leaf_minimum_bytes: u64,
    pub leaf_bound_bytes: u64,
    pub hlod: HlodMemoryPlan,
    /// Archive preparation and writing: captured metadata, runtime reserve, memory-backed
    /// scratch and H16's declared resident bound.
    pub archive_minimum_bytes: u64,
    /// Memory-backed output and intermediate storage charged to the budget
    /// (`budget.memory_backed_storage_bytes` is their sum) and what was measured against it.
    pub memory_backed_storage: StorageDiagnostics,
}

/// D8 charges of memory-backed (tmpfs) storage after capture, `None` for an owner on disk.
/// Each owner is charged one copy of capture's output reservation (`output_reserve_bytes`
/// holds three: leaf staging, archive staging and a replaced destination, whose existing
/// bytes the detected headroom already excludes) plus a fixed 32 MiB for files that do not
/// scale with triangles. Every write into a charged owner is admitted against its charge
/// before it lands (whole allocation units plus 1 KiB per file, link or directory); a write
/// that would pass it is a `resource_limit` refusal, so the budget bounds the run.
#[derive(Clone, Debug, Serialize)]
pub struct StorageDiagnostics {
    /// How each owner's filesystem was classified: `disk`, `memory_backed`,
    /// `memory_backed_assumed` (an overlay whose writable upper layer could not be resolved,
    /// as inside most containers, charged as memory-backed to fail safe) or `disk_declared`
    /// (such storage declared disk-backed by `RUSTY_TILES_STORAGE_DISK=1`, not charged).
    pub work_storage: &'static str,
    pub archive_storage: &'static str,
    /// The allocation unit each owner's writes are charged in: the filesystem's fragment, or
    /// the transparent huge page size on a tmpfs whose `huge=` policy lets `write(2)` use one.
    pub work_allocation_unit_bytes: u64,
    pub archive_allocation_unit_bytes: u64,
    /// A mount was identified by path prefix in mount-table order, because the kernel did not
    /// report mount IDs (`statx`, Linux 5.8+).
    pub mount_by_prefix: bool,
    /// What happened and what to do, when an owner's kind could not be resolved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// The private work directory: leaf and coarse payloads, forest staging and the
    /// archive's scratch.
    pub work_charge_bytes: Option<u64>,
    /// The archive staged beside the output.
    pub archive_charge_bytes: Option<u64>,
    /// What the work directory's meter admitted over the run.
    pub work_admitted_bytes: Option<u64>,
    /// The charged work directory's stored files (in the meter's allocation model), measured
    /// once the forest is staged; never above what was admitted.
    pub work_bytes: Option<u64>,
    /// What the staged archive's meter admitted: its length in allocation units plus its entry.
    pub archive_admitted_bytes: Option<u64>,
    /// The charged staged archive's length.
    pub archive_bytes: Option<u64>,
}

/// Fixed part of each memory-backed storage charge: leaf and coarse manifests, forest
/// documents, the conversion report and the archive's index and directory scratch, which do
/// not scale with triangles and dominate a small source's files.
const STORAGE_FIXED_BYTES: u64 = 32 << 20;

/// The meter charging `copy` to an owner on memory-backed storage (detected or assumed);
/// none for disk, including storage declared disk-backed.
fn owner_meter(
    volume: &crate::spill::Volume,
    copy: u64,
    what: &'static str,
    advice: &'static str,
) -> Option<std::sync::Arc<crate::storage_meter::Meter>> {
    volume
        .memory_backed
        .then(|| crate::storage_meter::Meter::new(what, advice, copy, volume.allocation_unit_bytes))
}

/// The plain explanation of storage whose kind could not be resolved, if any.
fn storage_note(work: &str, archive: &str, mount_by_prefix: bool) -> Option<String> {
    let note = storage_class_note(work, archive);
    if !mount_by_prefix {
        return note;
    }
    let prefix = "Mounts were identified by path prefix in mount-table order because the \
                  kernel did not report mount IDs (statx, Linux 5.8+); a moved or propagated \
                  mount may be misidentified.";
    Some(match note {
        Some(note) => format!("{note} {prefix}"),
        None => prefix.to_owned(),
    })
}

fn storage_class_note(work: &str, archive: &str) -> Option<String> {
    let owners = |class: &str| match (work == class, archive == class) {
        (true, true) => Some("the work directory and the archive staging"),
        (true, false) => Some("the work directory"),
        (false, true) => Some("the archive staging beside the output"),
        (false, false) => None,
    };
    let env = crate::spill::STORAGE_DISK_ENV;
    if let Some(owners) = owners("memory_backed_assumed") {
        return Some(format!(
            "{owners} could not be classified (an overlay whose writable layer is not visible, \
             as inside most containers), so it was charged to the memory budget as \
             memory-backed storage. If it is on disk, either put the output and --scratch-dir \
             on a mounted volume, which is detected as disk, or set {env}=1 to declare \
             unresolvable storage disk-backed."
        ));
    }
    owners("disk_declared").map(|owners| {
        format!(
            "{owners} could not be classified and {env}=1 declares it disk-backed, so it was \
             not charged to the memory budget."
        )
    })
}

/// A meter of one copy of the output reservation, plus [`STORAGE_FIXED_BYTES`], for each of
/// the work directory and the output parent that is memory-backed, with each owner's class.
/// What one memory-backed storage owner (the work directory, the staged archive) is
/// charged to the budget.
fn storage_copy_bytes(scratch: &super::full::FullScratchNeed) -> u64 {
    (scratch.output_reserve_bytes / 3).saturating_add(STORAGE_FIXED_BYTES)
}
/// The storage charge [`storage_charges`] will take for work under `work_parent` and an
/// archive staged in `output_parent`, known before capture plans its leaves.
pub(super) fn storage_charge_bytes(
    (work_parent, output_parent): (&Path, &Path),
    scratch: &super::full::FullScratchNeed,
) -> Result<u64, JobError> {
    let copy = storage_copy_bytes(scratch);
    [work_parent, output_parent]
        .iter()
        .try_fold(0u64, |n, path| {
            let volume = crate::spill::inspect_volume(path).map_err(JobError::from)?;
            Ok(n.saturating_add(if volume.memory_backed { copy } else { 0 }))
        })
}
fn storage_charges(
    work: &Path,
    output_parent: &Path,
    scratch: &super::full::FullScratchNeed,
) -> Result<(delivery::StorageCharges, [crate::spill::Volume; 2]), JobError> {
    let copy = storage_copy_bytes(scratch);
    let charge = |path: &Path, what, advice| -> Result<_, JobError> {
        let volume = crate::spill::inspect_volume(path).map_err(JobError::from)?;
        Ok((owner_meter(&volume, copy, what, advice), volume))
    };
    let (work, work_class) = charge(
        work,
        "the work directory",
        "use a disk-backed scratch directory",
    )?;
    let (archive, archive_class) = charge(
        output_parent,
        "the archive staged beside the output",
        "stage the output on disk",
    )?;
    Ok((
        delivery::StorageCharges { work, archive },
        [work_class, archive_class],
    ))
}
#[derive(Debug)]
pub struct TilerResult {
    pub output: PathBuf,
    pub report: TilerReport,
    pub diagnostics: TilerDiagnostics,
    pub cleanup_diagnostics: Vec<CleanupDiagnostic>,
}
fn invalid(message: &str) -> JobError {
    JobError::new(JobErrorKind::InvalidRequest, message)
}
fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Budget request rules, checked before any filesystem access.
fn check_memory_budget(request: &TilerRequest) -> Result<(), JobError> {
    match request.memory_budget {
        Some(bytes) => super::resources::validate_memory_budget(bytes).map(|_| ()),
        None => Ok(()),
    }
}

fn preflight(request: &TilerRequest) -> Result<(PathBuf, ResolvedPlacement), JobError> {
    if !request
        .output
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("3tz"))
    {
        return Err(invalid("mesh output must have the .3tz extension"));
    }
    let placement = ResolvedPlacement::resolve(&request.placement)?;
    if let Some(source_crs) = &request.source_crs {
        if request.placement != MeshPlacement::Local {
            return Err(invalid(
                "a source CRS cannot be combined with --anchor, --orientation-xyzw or --scene-offset",
            ));
        }
        source_crs.check()?;
        if let Some(subset) = &request.subset {
            subset.check_geographic()?;
        }
    }
    match std::fs::symlink_metadata(&request.output) {
        Ok(m) if !m.is_file() => return Err(invalid("mesh output must be a regular file path")),
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(JobError::io("inspect mesh output", &request.output, e)),
    }
    let output = crate::output_path::resolve(&request.output)?;
    let input = crate::output_path::resolve(&request.input)?;
    if output == input
        || (output.exists()
            && input.exists()
            && same_file::is_same_file(&input, &output)
                .map_err(|e| JobError::io("inspect mesh output alias", &output, e))?)
    {
        return Err(invalid("mesh output aliases the source"));
    }
    if request.policy == OutputPolicy::CreateNew && output.exists() {
        return Err(JobError::conflict(
            &output,
            io::ErrorKind::AlreadyExists.into(),
        ));
    }
    if let Some(path) = &request.report_path {
        let report = crate::output_path::resolve(path)?;
        let aliases = |other: &Path| -> Result<bool, JobError> {
            Ok(report == other
                || (report.exists()
                    && other.exists()
                    && same_file::is_same_file(&report, other)
                        .map_err(|e| JobError::io("inspect run report alias", &report, e))?))
        };
        if aliases(&input)? || aliases(&output)? {
            return Err(invalid(
                "the run report path aliases the mesh source or output",
            ));
        }
        if report.is_dir() {
            return Err(invalid("the run report path must be a file path"));
        }
    }
    Ok((output, placement))
}
fn add_cleanup(failure: &mut JobFailure, path: PathBuf, result: Result<(), JobError>) {
    if let Err(error) = result {
        failure.secondary.push(error);
        if path.exists() {
            failure.retained_paths.push(path);
        }
    }
}

/// Convert an admitted local-metre glTF/GLB into one Tiles 1.1 .3tz.
/// One control attempt owns every stage and publishes only after cleanup and observers finish.
pub fn mesh_to_tileset(
    request: TilerRequest,
    control: &RunControl,
) -> Result<TilerResult, JobFailure> {
    let run_report = RunReport::new(request.report_path.clone());
    let mut result = run(request, control, &run_report);
    // A started report records the failure (cancellation included) with the stages that
    // finished; installation failing after `succeeded` was written is recorded too. If
    // that write fails, the failure says so beside its own cause: the report on disk
    // would otherwise go on saying `running`.
    if let Err(failure) = &mut result {
        if let Some(error) = run_report.failed(failure) {
            failure.secondary.push(error);
        }
    }
    result
}

fn run(
    request: TilerRequest,
    control: &RunControl,
    run_report: &RunReport,
) -> Result<TilerResult, JobFailure> {
    let attempt = control.begin()?;
    attempt.check().map_err(|e| attempt.fail(e))?;
    // Stage timing totals are process-wide: the run reports their change over its interval.
    let timing_mark = crate::stage_timing::mark();
    // Request intent is refused first: no path, source or output is touched for a bad budget.
    check_memory_budget(&request).map_err(|e| attempt.fail(e))?;
    let (output, placement) = preflight(&request).map_err(|e| attempt.fail(e))?;
    // An unwritable report path refuses the run here; a report held open elsewhere that
    // cannot be replaced yet is only stale, and the run goes on with a warning.
    let stale = run_report
        .start(&request.input, &output)
        .map_err(|e| attempt.fail(e))?;
    if let Some(message) = stale {
        attempt
            .emit(&RunEvent::Warning {
                code: "run_report",
                message: &message,
            })
            .map_err(|e| attempt.fail(e))?;
    }
    let mut config = TreeConfig::new(request.profile.into());
    config.jobs = request.jobs.into();
    config.source_crs = request.source_crs.clone();
    config.subset = request.subset.clone();
    config.weld = request.weld;
    config.stop = Some(attempt.probe());
    let budget = MemoryBudget::resolve(request.memory_budget).map_err(|e| attempt.fail(e))?;
    config.memory_budget = Some(budget);
    #[cfg(test)]
    if let Some(leaf_triangles) = request.leaf_triangles {
        config = config.with_leaf_triangles(leaf_triangles);
    }
    #[cfg(test)]
    if let Some((sort, chunk)) = request.test_spill {
        config.sort = sort;
        config.test_chunk_bytes = Some(chunk);
    }
    #[cfg(test)]
    {
        config.test_sort_plan = request.test_sort_plan;
    }
    config.scratch_dir = request
        .scratch_dir
        .as_deref()
        .map(crate::output_path::resolve)
        .transpose()
        .map_err(|e| attempt.fail(e))?;
    config.validate().map_err(|e| attempt.fail(e))?;
    let source =
        StreamSource::open(&request.input, &mut || attempt.check()).map_err(|e| attempt.fail(e))?;
    source.reject_output(&output).map_err(|e| attempt.fail(e))?;
    let mut staging = Staging::create(&output, &attempt)?;
    let parent = output.parent().unwrap_or(Path::new("."));
    let work_parent = config.scratch_dir.as_deref().unwrap_or(parent);
    let work = match tempfile::Builder::new()
        .prefix(".tiles-mesh-")
        .tempdir_in(work_parent)
    {
        Ok(work) => crate::cleanup::RegisteredDir::new(work),
        Err(error) => {
            return Err(staging.fail(JobError::io("create mesh intermediate", work_parent, error)))
        }
    };
    let work_path = work.path().to_owned();
    // Capture admission also reserves output-side space where leaves and the archive stage.
    config.output_parents = Some((work_parent.to_owned(), parent.to_owned()));
    let emit = |event: &RunEvent<'_>| attempt.emit(event);
    let phases = Phases::new(&emit).reporting(run_report);
    let capture_check = || attempt.check();
    let capture_progress = StepProgress::new(&capture_check, Some(&emit));
    let capture_started = std::time::Instant::now();
    // Capture's total is the source's instanced triangles (records), known before any
    // geometry is read.
    let source_triangles = u64::try_from(source.document.triangle_count()).unwrap_or(u64::MAX);
    let captured = match attempt
        .emit(&RunEvent::Progress {
            phase: "capture",
            done: 0,
            total: Some(source_triangles),
        })
        .map_err(super::failure)
        .and_then(|_| full::capture_admitted(source, &config, &capture_progress))
    {
        Ok(captured) => captured,
        Err(inner) => {
            let mut failure = staging.fail(inner.error);
            failure.secondary.extend(inner.secondary);
            failure.retained_paths.extend(inner.retained_paths);
            add_cleanup(
                &mut failure,
                work_path.clone(),
                work.close()
                    .map_err(|e| JobError::io("remove mesh intermediate", &work_path, e)),
            );
            return Err(failure);
        }
    };
    let capture_path = captured.scratch.path().to_owned();
    let result = (|| {
        // Preserve the source weld’s topology rule for isolated collapses.
        if let Some(weld) = captured
            .report
            .weld
            .as_ref()
            .filter(|weld| weld.isolated_collapses > 0)
        {
            return Err(JobError::new(
                JobErrorKind::InvalidRequest,
                format!(
                    "the weld collapses {} triangles onto no surviving face; use a smaller --weld-epsilon (mesh-inspect reports \
                     them as isolated_collapses)",
                    weld.isolated_collapses
                ),
            ));
        }
        attempt.emit(&RunEvent::Progress {
            phase: "capture",
            done: source_triangles,
            total: Some(source_triangles),
        })?;
        let c = &captured.report;
        phases.finished_with(
            Phase::Capture,
            capture_started.elapsed().as_secs_f64(),
            serde_json::json!({
                "triangles": c.scan.triangles,
                "jobs": c.jobs.jobs,
                "scratch_need_bytes": c.scratch.need_bytes,
                "scratch_logical_need_bytes": c.scratch.logical_need_bytes,
                "scratch_logical_peak_bytes": c.scratch_logical_peak_bytes,
                "scratch_stage_peak_bytes": c.scratch_stage_peaks,
                "scratch_memory_backed": c.scratch_memory_backed,
            }),
        )?;
        // D8: memory-backed storage written from here on is charged before any later stage
        // plans, so every stage (leaf, HLOD, archive) sees the budget it leaves.
        #[cfg_attr(
            not(test),
            expect(unused_mut, reason = "test builds replace the work charge below")
        )]
        let (mut charges, [work_volume, archive_volume]) =
            storage_charges(work.path(), parent, &captured.report.scratch)?;
        let (work_storage, archive_storage) = (work_volume.class(), archive_volume.class());
        let mount_by_prefix = work_volume.mount_by_prefix || archive_volume.mount_by_prefix;
        #[cfg(test)]
        if let Some(limit) = request.test_work_charge {
            charges.work = Some(crate::storage_meter::Meter::new(
                "the work directory",
                "use a disk-backed scratch directory",
                limit,
                4096,
            ));
        }
        let limit = |meter: &Option<std::sync::Arc<crate::storage_meter::Meter>>| {
            meter.as_ref().map(|m| m.limit())
        };
        let storage = limit(&charges.work)
            .unwrap_or(0)
            .checked_add(limit(&charges.archive).unwrap_or(0))
            .ok_or_else(|| JobError::new(JobErrorKind::ResourceLimit, "storage charge overflow"))?;
        // Every entry written under the work directory from here on is admitted first.
        let _work_meter = charges
            .work
            .clone()
            .map(|meter| crate::storage_meter::register(work.path(), meter));
        // A write the meters refused surfaces as the refusal, not its writer's I/O error.
        let refused = |error: JobError| {
            [&charges.work, &charges.archive]
                .into_iter()
                .flatten()
                .find_map(|meter| meter.refusal())
                .unwrap_or(error)
        };
        let budget = MemoryBudget {
            memory_backed_storage_bytes: storage,
            ..budget
        };
        let mut config = config.clone();
        config.memory_budget = Some(budget);
        let config = &config;
        // Every leaf's source crops, planned before the stage's memory plan, which holds
        // the crop store's index when the store is used.
        let crop_check = || attempt.check();
        let crop_progress = super::phases::StepProgress::new(&crop_check, phases.emitter());
        let crops = producer::crop_plan(config, &captured, &crop_progress)?;
        // HLOD admits its own stage against the declared budget before any leaf is built,
        // with the sparse chains the crop store cuts for it when they fit.
        #[cfg(test)]
        let base = request.hlod.clone();
        #[cfg(not(test))]
        let base = super::hlod::Settings::default();
        let coarse_mode = request.coarse_mode;
        let settings = &super::hlod::Settings {
            coarse: coarse_mode,
            ..base
        };
        let hlod_plan = |coarse| super::hlod::plan(&captured, config, &budget, settings, coarse);
        let (plan, crops, hlod) = producer::settle(config, &captured, crops, &hlod_plan)?;
        let c = &captured.report;
        let capture_minimum = c
            .jobs
            .base_memory_bytes
            .saturating_add(c.jobs.per_job_memory_bytes)
            .saturating_add(c.jobs.memory_backed_scratch_bytes);
        let tmpfs = if captured.scratch.memory_backed() {
            c.scratch.need_bytes
        } else {
            0
        };
        let archive_minimum = captured
            .resident_bytes()
            .saturating_add(256 << 20)
            .saturating_add(tmpfs)
            .saturating_add(delivery::resident_bound(
                delivery::source::TILER_MAX_GLB_JSON,
            ));
        let available = budget.ceiling(super::config::available_memory());
        if available < archive_minimum {
            return Err(JobError::new(
                JobErrorKind::ResourceLimit,
                format!(
                    "archive preparation needs at least {archive_minimum} bytes but the \
                     memory budget allows {available}"
                ),
            ));
        }
        // Stages after capture admit against the budget less the storage charge.
        let mut memory = MemoryDiagnostics {
            budget,
            minimum_bytes: capture_minimum.max(
                plan.minimum_bytes()
                    .max(hlod.minimum_bytes)
                    .max(archive_minimum)
                    .saturating_add(storage),
            ),
            archive_minimum_bytes: archive_minimum,
            capture_minimum_bytes: capture_minimum,
            capture_bound_bytes: c.memory.bound_bytes,
            capture_assembly_bytes: c.memory.assembly_bytes,
            capture_subset_bytes: c.memory.subset_bytes,
            capture_weld_bytes: c.memory.weld_bytes,
            leaf_minimum_bytes: plan.minimum_bytes(),
            leaf_bound_bytes: plan.bound_bytes(),
            hlod: hlod.clone(),
            memory_backed_storage: StorageDiagnostics {
                work_storage,
                archive_storage,
                work_allocation_unit_bytes: work_volume.allocation_unit_bytes,
                archive_allocation_unit_bytes: archive_volume.allocation_unit_bytes,
                mount_by_prefix,
                note: storage_note(work_storage, archive_storage, mount_by_prefix),
                work_charge_bytes: limit(&charges.work),
                archive_charge_bytes: limit(&charges.archive),
                work_admitted_bytes: None,
                work_bytes: None,
                archive_admitted_bytes: None,
                archive_bytes: None,
            },
        };
        let leaf = producer::produce(
            work.path(),
            &captured,
            config,
            &plan,
            request.profile,
            producer::Coarse {
                plan: &hlod,
                settings,
            },
            &phases,
            crops,
            &|| attempt.check(),
        )
        .map_err(refused)?;
        attempt.emit(&RunEvent::Progress {
            phase: "leaf_payloads",
            done: leaf.report.leaves,
            total: Some(leaf.report.leaves),
        })?;
        // HLOD built the coarse tiles inside the producer, while the capture was live;
        // delivery publishes them with the leaves.
        let delivery_request = MeshTilesetRequest::new(work.path(), &output);
        // A source CRS derives the root placement from the captured origin.
        let placement = captured.placement.clone().unwrap_or(placement);
        let archive_started = std::time::Instant::now();
        // The archive's total is its tiles (leaves and coarse tiles), known before it starts.
        let archive_tiles = leaf.report.leaves.saturating_add(leaf.report.proxies);
        phases.progress(Phase::Archive, 0, Some(archive_tiles))?;
        let prepared = delivery::prepare_tiler(
            &delivery_request,
            placement,
            &mut || attempt.check(),
            |facts| {
                serde_json::to_vec(&TilerReport::new(
                    &captured.report,
                    &leaf.report,
                    coarse_mode,
                    facts,
                ))
                .map_err(|e| JobError::new(JobErrorKind::InvalidState, e.to_string()))
            },
            // The run's budget charged archive preparation for its own small members.
            delivery::source::TILER_MAX_GLB_JSON,
        )?;
        let report = TilerReport::new(
            &captured.report,
            &leaf.report,
            coarse_mode,
            &prepared.facts(),
        );
        let (delivered, archive_bytes, work_bytes) = delivery::write_prepared(
            prepared,
            &mut || attempt.check(),
            staging.writer(),
            work.path(),
            &charges,
            Some(&attempt.probe()),
        )
        .map_err(refused)?;
        let storage_diagnostics = &mut memory.memory_backed_storage;
        storage_diagnostics.work_bytes = work_bytes;
        storage_diagnostics.work_admitted_bytes = charges.work.as_ref().map(|m| m.used());
        storage_diagnostics.archive_admitted_bytes = charges.archive.as_ref().map(|m| m.used());
        storage_diagnostics.archive_bytes = charges.archive.as_ref().map(|_| archive_bytes);
        phases.progress(Phase::Archive, archive_tiles, Some(archive_tiles))?;
        let archive_seconds = archive_started.elapsed().as_secs_f64();
        let c = &captured.report;
        // Every spill stage shares the admitted scratch: the whole-run peak must stay within
        // what was declared and admitted before it was written. Capture declares its stages
        // up front; the HLOD stage (incidence phases, source index, coarse walk) declares and
        // admits each of its phases as it starts, from counts known then (isolated triangles
        // reach the incidence pass's six items per triangle, beyond any capture stage).
        let run_scratch_peak_bytes = captured.scratch.peak_bytes();
        let declared = c
            .scratch
            .logical_need_bytes
            .max(leaf.hlod.stage_scratch_bound_bytes)
            .max(leaf.diagnostics.image_scratch_bound_bytes);
        phases.finished_with(
            Phase::Archive,
            archive_seconds,
            serde_json::json!({
                "tiles": archive_tiles,
                "archive_bytes": archive_bytes,
                "peak_held_records": delivered.peak_held_records,
                "run_scratch_peak_bytes": run_scratch_peak_bytes,
                "run_scratch_bound_bytes": declared,
            }),
        )?;
        if run_scratch_peak_bytes > declared {
            return Err(JobError::new(
                JobErrorKind::ResourceLimit,
                format!(
                    "mesh run spill peak {run_scratch_peak_bytes} bytes exceeded the declared \
                     scratch bound {declared} (capture {}, HLOD stage {})",
                    c.scratch.logical_need_bytes, leaf.hlod.stage_scratch_bound_bytes
                ),
            ));
        }
        let diagnostics = TilerDiagnostics {
            requested_jobs: c.jobs.requested.clone(),
            capture: CaptureDiagnostics {
                jobs: c.jobs.jobs,
                jobs_limited_by: c.jobs.limited_by,
                sort: c.sort,
                assembly: c.assembly.clone(),
                available_memory_bytes: c.jobs.available_memory_bytes,
                memory_bound_bytes: c.memory.bound_bytes,
                scratch_need_bytes: c.scratch.need_bytes,
                scratch_logical_need_bytes: c.scratch.logical_need_bytes,
                scratch_logical_peak_bytes: c.scratch_logical_peak_bytes,
                scratch_memory_backed: c.scratch_memory_backed,
                scratch_stage_bytes: c.scratch.stages,
                scratch_stage_peak_bytes: c.scratch_stage_peaks,
                output_reserve_bytes: c.scratch.output_reserve_bytes,
                run_scratch_peak_bytes,
                run_scratch_bound_bytes: declared,
            },
            leaf_delivery: leaf.diagnostics,
            archive_bytes,
            peak_held_records: delivered.peak_held_records,
            phase_seconds: phases.seconds(),
            phase_cpu_seconds: phases.cpu_seconds(),
            memory,
            hlod: leaf.hlod,
            stage_timing: request
                .stage_timing
                .then(|| {
                    crate::stage_timing::since_with(
                        &timing_mark,
                        serde_json::json!({"lod": "hlod"}),
                    )
                })
                .flatten(),
        };
        Ok::<_, JobError>((report, diagnostics))
    })();
    let capture_cleanup = captured.close();
    let work_cleanup = work
        .close()
        .map_err(|e| JobError::io("remove mesh intermediate", &work_path, e));
    let (report, diagnostics) = match result {
        Err(error) => {
            let mut failure = staging.fail(error);
            add_cleanup(&mut failure, capture_path, capture_cleanup);
            add_cleanup(&mut failure, work_path, work_cleanup);
            return Err(failure);
        }
        Ok(result) => {
            if let Err(error) = capture_cleanup {
                let mut failure = staging.fail(error);
                if capture_path.exists() {
                    failure.retained_paths.push(capture_path);
                }
                add_cleanup(&mut failure, work_path, work_cleanup);
                return Err(failure);
            }
            if let Err(error) = work_cleanup {
                let mut failure = staging.fail(error);
                if work_path.exists() {
                    failure.retained_paths.push(work_path);
                }
                return Err(failure);
            }
            result
        }
    };
    // The report's final document, written before installation (a failed installation
    // rewrites it as failed).
    if let Some(message) = run_report.succeeded(&report, &diagnostics) {
        if let Err(error) = attempt.emit(&RunEvent::Warning {
            code: "run_report",
            message: &message,
        }) {
            return Err(staging.fail(error));
        }
    }
    if let Err(error) = attempt
        .emit(&RunEvent::Progress {
            phase: "ready_to_publish",
            done: report.leaves,
            total: Some(report.leaves),
        })
        .and_then(|_| attempt.close_events())
    {
        return Err(staging.fail(error));
    }
    let published = staging.seal()?.publish(&output, request.policy)?;
    Ok(TilerResult {
        output: published.output,
        report,
        diagnostics,
        cleanup_diagnostics: published.cleanup_diagnostics,
    })
}

#[cfg(test)]
mod storage_note_tests {
    use super::{owner_meter, storage_note};
    use crate::spill::{Classification, Volume};

    /// Assumed memory-backed storage is charged; the same storage declared disk-backed is
    /// not; detected tmpfs is charged whatever is declared (the declaration only reaches
    /// unresolved storage, `spill::volume`).
    #[test]
    fn declared_disk_removes_the_charge_and_detected_tmpfs_keeps_it() {
        let volume = |memory_backed, classification| Volume {
            available_bytes: 0,
            memory_backed,
            classification,
            mount_by_prefix: false,
            allocation_unit_bytes: 4096,
        };
        let meter = |v: &Volume| owner_meter(v, 1 << 20, "w", "a").map(|m| m.limit());
        let assumed = volume(true, Classification::AssumedMemory);
        let declared = volume(false, Classification::DeclaredDisk);
        let tmpfs = volume(true, Classification::Detected);
        assert_eq!(meter(&assumed), Some(1 << 20));
        assert_eq!(meter(&declared), None);
        assert_eq!(meter(&tmpfs), Some(1 << 20));
        assert_eq!(
            (assumed.class(), declared.class(), tmpfs.class()),
            ("memory_backed_assumed", "disk_declared", "memory_backed")
        );
    }

    /// Assumed memory-backed storage is explained with both fixes; declared disk is named;
    /// detected storage needs no note.
    #[test]
    fn unresolved_storage_is_explained_with_its_fixes() {
        for (work, archive) in [
            ("disk", "disk"),
            ("memory_backed", "disk"),
            ("disk", "memory_backed"),
        ] {
            assert_eq!(storage_note(work, archive, false), None);
        }
        let note = storage_note("memory_backed_assumed", "memory_backed_assumed", false).unwrap();
        for part in [
            "the work directory and the archive staging",
            "charged to the memory budget as memory-backed",
            "inside most containers",
            "--scratch-dir on a mounted volume",
            "RUSTY_TILES_STORAGE_DISK=1",
        ] {
            assert!(note.contains(part), "{part}: {note}");
        }
        let archive = storage_note("disk", "memory_backed_assumed", false).unwrap();
        assert!(
            archive.starts_with("the archive staging beside the output"),
            "{archive}"
        );
        let declared = storage_note("disk_declared", "memory_backed", false).unwrap();
        assert!(
            declared.starts_with("the work directory could not be classified")
                && declared.contains("RUSTY_TILES_STORAGE_DISK=1 declares it disk-backed")
                && declared.contains("not charged"),
            "{declared}"
        );
    }

    /// The prefix fallback is always reported, alone or after a class note.
    #[test]
    fn mount_prefix_fallback_is_reported() {
        let alone = storage_note("disk", "memory_backed", true).unwrap();
        assert!(
            alone.starts_with("Mounts were identified by path prefix"),
            "{alone}"
        );
        let both = storage_note("memory_backed_assumed", "disk", true).unwrap();
        assert!(
            both.starts_with("the work directory could not be classified"),
            "{both}"
        );
        assert!(both.contains("statx, Linux 5.8+"), "{both}");
    }
}
