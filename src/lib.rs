//! rusty-tiles: transform geospatial sources into 3D Tiles packages.
//!
//! Typed foundation producers have explicit bounded source and output contracts.
//! Raster and elevation source decoding require the native-geospatial build.

mod archive3tz;
mod basisu_ktx2;
pub mod bbox;
#[doc(hidden)]
pub mod cleanup;
mod content_integrity;
mod crs;
mod crs_jacobian;
mod dir_sync;
pub mod error;
pub mod fixtures;
pub mod georef;
#[cfg(feature = "native-geospatial")]
pub mod geospatial;
mod glb;
mod gltf_source;
pub mod implicit;
mod mesh_archive;
mod mesh_large;
pub mod metadata;
mod output;
mod output_path;
pub mod pack;
pub mod package;
pub mod point_cloud;
mod point_sampling;
mod raster_directory;
mod runtime;
mod spill;
mod stage_timing;
mod storage_meter;
pub mod terrain;
#[cfg(test)]
mod test_alloc;
mod test_hooks;
pub mod tile_view;
mod tileset_node;
mod vec3;
pub mod vector;

pub use crs::{
    crs_table_info, resolve_source_crs, supported_epsg_codes, CrsOperation, CrsTableInfo,
    OperationKind, SourceCrsKind, SourceCrsResolution,
};
pub use error::Error;
pub use georef::{Cartographic, RotationDegrees, SourceAxes, SourceOffset};
pub use mesh_archive::{
    model_to_archive, model_to_manifest, MeshPlacement, MeshPlacementReport, ModelManifestRequest,
    ModelManifestResult, ModelReport, ModelWrapRequest, ModelWrapResult,
};
pub use mesh_large::{
    inspect_mesh, mesh_to_tileset, parse_memory_budget, BudgetSource, CoarseMode, DeclaredTile,
    HlodDiagnostics, HlodMemoryPlan, InspectDiagnostics, InspectReport, InspectRequest,
    InspectResult, MemoryBudget, MemoryDiagnostics, MeshSourceCrs, MeshSourceCrsReport, MeshSubset,
    MeshSubsetReport, MeshWeld, MeshWeldReport, RepeatReuse, StorageDiagnostics, TilerDiagnostics,
    TilerJobs, TilerProfile, TilerReport, TilerRequest, TilerResult, DEFAULT_MIN_FEATURE_LENGTH,
};
pub use pack::{validate_3tz, TZ_INDEX_NAME};
pub use raster_directory::{
    raster_to_directory, RasterDirectoryReport, RasterDirectoryRequest, RasterDirectoryResult,
};
pub use runtime::{
    CancellationHandle, CleanupDiagnostic, DirectoryRecovery, JobError, JobErrorKind, JobFailure,
    Observer, OutputPolicy, RunControl, RunEvent,
};

/// npm package pin used as the v0 oracle. Golden tests call this via `npx`.
pub const ORACLE_NPM: &str = "3d-tiles-tools@0.5.4";

mod raster;
pub use raster::{
    raster_to_pyramid, RasterBandReport, RasterBands, RasterDisplay, RasterGridReport,
    RasterLimits, RasterReport, RasterRequest, RasterResult, RasterSourceReport,
};

mod vector_compression;
mod vector_encoding;
pub use vector_compression::{
    compress_vector_file, CompressionLimits, VectorCompressionReport, VectorCompressionRequest,
    VectorCompressionResult,
};

pub mod doctor;

pub mod preview;

pub mod validate;

#[cfg(test)]
mod test_corpora;

#[cfg(test)]
#[path = "../bench/architecture_audit/c1_payload_integrity/production_controls/compiled_private_controls_clippy.rs"]
mod payload_integrity_acceptance;

#[cfg(test)]
#[path = "../bench/architecture_audit/c1_payload_integrity/production_controls/context_controls/2026-10-10/compiled_context_controls.rs"]
mod payload_context_acceptance;

#[cfg(test)]
#[path = "../bench/architecture_audit/c1_payload_integrity/production_controls/stride_controls/2026-10-10/compiled_stride_controls_clippy.rs"]
mod payload_stride_acceptance;

#[cfg(test)]
#[path = "../bench/architecture_audit/c2_decoded_containment/acceptance/oracle_parity.rs"]
mod c2_oracle_parity;

#[cfg(test)]
#[path = "../bench/architecture_audit/implicit_read/acceptance/oracle_parity.rs"]
mod i1_oracle_parity;

#[cfg(test)]
#[path = "../bench/architecture_audit/mesh_large_h8/decode_ktx.rs"]
mod h8_ktx_artifact_decoder;
