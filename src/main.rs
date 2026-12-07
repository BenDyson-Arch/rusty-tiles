use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

// Rust ignores SIGPIPE, so `println!`/`eprintln!` panic (exit 101) when the
// reader of stdout or stderr has gone away. The conversion's status must not
// depend on either pipe: stderr write errors are ignored, and a broken stdout
// is ignored too. Any other stdout error (ENOSPC, EIO, ...) is reported on
// stderr and turns a successful run into the I/O failure status in `main`.
macro_rules! errln {
    ($($arg:tt)*) => {{
        let _ = std::io::Write::write_fmt(
            &mut std::io::stderr().lock(),
            format_args!("{}\n", format_args!($($arg)*)),
        );
    }};
}
macro_rules! outln {
    ($($arg:tt)*) => {{
        if let Err(error) = std::io::Write::write_fmt(
            &mut std::io::stdout().lock(),
            format_args!("{}\n", format_args!($($arg)*)),
        ) {
            stdout_error(&error);
        }
    }};
}

static STDOUT_FAILED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn stdout_error(error: &io::Error) {
    if error.kind() != io::ErrorKind::BrokenPipe {
        errln!("error: writing to stdout: {error}");
        STDOUT_FAILED.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

mod interrupt;

use clap::builder::{PossibleValue, PossibleValuesParser};
use clap::{Args, Parser, Subcommand};
use serde_json::{json, Value};

use rusty_tiles::error::Error;
use rusty_tiles::georef::SourceAxes;
use rusty_tiles::package::{package, PackageRequest, PackageResult};
use rusty_tiles::{
    doctor, terrain, vector, JobError, JobErrorKind, MeshPlacement, MeshSourceCrs, MeshSubset,
    MeshWeld, ModelManifestRequest, ModelManifestResult, ModelWrapRequest, ModelWrapResult,
    Observer, OutputPolicy, RasterDirectoryRequest, RasterDirectoryResult, RasterLimits,
    RasterRequest, RasterResult, RunEvent, TilerJobs, TilerProfile, TilerRequest, TilerResult,
};

// Option spelling: multi-word options keep their camelCase name as the primary
// spelling (3d-tiles-tools compatibility, scripts and machine contracts) and
// always carry a `visible_alias` kebab-case spelling, e.g.
// `#[arg(long = "maxZoom", visible_alias = "max-zoom")]`. Single-word options
// have one spelling. A unit test below enforces this for every subcommand.

#[derive(Parser)]
#[command(
    name = "rusty-tiles",
    about = "Transform admitted geospatial sources into 3D Tiles packages.",
    version,
    arg_required_else_help = true
)]
struct Cli {
    /// Emit one machine-readable result on stdout (diagnostics stay on stderr)
    #[arg(long, global = true, display_order = 900)]
    json: bool,
    /// Emit newline-delimited phase events on stderr
    #[arg(long, global = true, display_order = 901, value_parser = ["json"])]
    progress: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Stream a static glTF/GLB mesh (local metres Y-up, or a declared --source-crs) into a Tiles 1.1 implicit .3tz
    Mesh(TilerArgs),
    /// Check a mesh source before a bake: open edges and loops, primitive seams, repeated
    /// positions, components and an estimated coarse omission per cell (no archive written)
    #[command(name = "mesh-inspect")]
    MeshInspect(MeshInspectArgs),
    /// Inspect a self-contained 3TZ archive against the bounded C1 payload profile
    Validate {
        /// .3tz archive to check (raster/terrain directories are not validated yet)
        input: PathBuf,
        /// Set an opt-in volume cap or replace an amplification budget; repeatable. KEY is one
        /// of sourceArchiveBytes, archiveEntries, centralDirectoryBytes, archiveStoredBytes,
        /// hierarchyVisits, references, totalBytesRead, totalPayloadElements,
        /// containmentWorkUnits, containmentBytesRead, containmentDecodedBytes; N is a decimal
        /// integer. Values may be below the defaults (stricter); per-item format limits are fixed
        #[arg(
            long = "maxVolume",
            visible_alias = "max-volume",
            value_name = "KEY=N",
            value_parser = parse_max_volume
        )]
        max_volume: Vec<(rusty_tiles::validate::LimitKey, u64)>,
        /// Put validation scratch files inside this existing directory (default: TMPDIR, then
        /// the user cache directory, then the system temporary directory, disk-backed first)
        #[arg(long = "scratchDir", visible_alias = "scratch-dir", value_name = "DIR")]
        scratch_dir: Option<PathBuf>,
        /// Require a delivery profile regardless of labels inside the archive. `hlod`: every
        /// payload must carry source identity and every HLOD check runs; an archive declaring
        /// HLOD (asset.extras.rustyTiles.lod or conversion.json lod) is held to it anyway
        #[arg(
            long = "expectProfile",
            visible_alias = "expect-profile",
            value_name = "PROFILE",
            value_parser = ["hlod"]
        )]
        expect_profile: Option<String>,
        /// Memory budget the scratch stores are sized from: bytes, or with a KiB/MiB/GiB/TiB
        /// suffix (2GiB). A ceiling, never raised; at least 512MiB. Default: the lesser of 4 GiB
        /// and half the detected headroom. Verdicts and reports do not depend on it
        #[arg(long = "memory-budget", visible_alias = "memoryBudget", value_name = "BYTES",
              value_parser = parse_memory_budget)]
        memory_budget: Option<u64>,
        /// Maximum workers or auto (every core); capped by cores and the memory budget.
        /// Verdicts and reports do not depend on it
        #[arg(long, default_value = "auto")]
        jobs: TilerJobs,
        /// Also count coarse self-intersections on HLOD archives
        /// (interfaceCensus.coarseCrossings): face pairs of one coarse tile meeting outside
        /// their common corners, present in the tile's children together or new. Reported only: no
        /// verdict or exit code depends on it. Costs about 3-11 µs per coarse face
        #[arg(long = "coarseCrossings", visible_alias = "coarse-crossings")]
        coarse_crossings: bool,
    },
    /// Check converter capabilities and local CRS resources
    Doctor(DoctorArgs),
    /// Serve selected output directories with an installed Cesium IIFE runtime
    Preview(PreviewArgs),
    #[command(hide = true)]
    EncodeVectorContent {
        #[arg(short, long)]
        input: PathBuf,
    },
    /// Admitted static GLB/glTF → sibling tileset.json without copying source resources
    #[command(name = "createTilesetJson", visible_alias = "create-tileset-json")]
    CreateTilesetJson(ModelManifestArgs),
    /// Tileset directory or tileset.json → .3tz (3d-tiles-tools convert)
    Convert(IoArgs),
    /// Admitted static GLB/glTF → exact-byte .3tz with optional rigid placement
    #[command(name = "glb-to-3tz", visible_alias = "glbTo3tz")]
    GlbTo3tz(ModelArchiveArgs),
    /// GeoJSON/GeoPackage → glTF .3tz; other OGR inputs require native-geospatial
    Vector(VectorArgs),
    /// LAS/LAZ → point-cloud 3D Tiles with native disk-backed spatial LOD
    PointCloud(PointCloudArgs),
    /// DEM → bounded 3D Tiles 1.1 mesh directory (requires native-geospatial)
    Terrain(TerrainArgs),
    /// GeoTIFF imagery → lossless COG and PNG XYZ pyramid (requires GDAL)
    Raster(RasterArgs),
    /// Copy one aligned RGB GeoTIFF tile into a new directory (native-geospatial)
    RasterTileToDirectory(RasterTileArgs),
}

impl Command {
    fn name(&self) -> &'static str {
        match self {
            Self::Mesh(_) => "mesh",
            Self::MeshInspect(_) => "mesh-inspect",
            Self::Validate { .. } => "validate",
            Self::Doctor(_) => "doctor",
            Self::Preview(_) => "preview",
            Self::EncodeVectorContent { .. } => "encode-vector-content",
            Self::CreateTilesetJson(_) => "createTilesetJson",
            Self::Convert(_) => "convert",
            Self::GlbTo3tz(_) => "glb-to-3tz",
            Self::Vector(_) => "vector",
            Self::PointCloud(_) => "point-cloud",
            Self::Terrain(_) => "terrain",
            Self::Raster(_) => "raster",
            Self::RasterTileToDirectory(_) => "raster-tile-to-directory",
        }
    }
}

/// Input, output and replacement flags shared by every converter; flattened
/// first so they lead each subcommand's help.
#[derive(Args)]
struct IoArgs {
    /// Source file or directory
    #[arg(short = 'i', long)]
    input: PathBuf,
    /// Output path
    #[arg(short = 'o', long)]
    output: PathBuf,
    /// Replace an existing output after successful conversion
    #[arg(short = 'f', long)]
    force: bool,
}

#[derive(Args)]
struct TilerArgs {
    #[command(flatten)]
    io: IoArgs,
    /// Output policy: fast, balanced, quality or lossless; constants remain provisional
    #[arg(long, default_value = "balanced")]
    profile: TilerProfile,
    /// How coarse (HLOD) tiles are built: ideal keeps exact shared borders between coarse
    /// tiles and builds a cell it cannot build that way, and every cell above it, quick;
    /// quick reduces each cell's children to the triangle cap and hangs skirts on its
    /// shared borders. Leaves are the same either way
    #[arg(
        long = "coarseMode",
        visible_alias = "coarse-mode",
        default_value = "ideal",
        value_name = "ideal|quick"
    )]
    coarse_mode: rusty_tiles::CoarseMode,
    /// Maximum workers or auto; actual workers are capped by cores and available memory
    #[arg(long, default_value = "auto")]
    jobs: TilerJobs,
    /// Owned working-data parent; publication staging remains beside the output
    #[arg(long = "scratchDir", visible_alias = "scratch-dir")]
    scratch_dir: Option<PathBuf>,
    /// Declared memory budget: bytes, or with a KiB/MiB/GiB/TiB suffix (2GiB). A ceiling for
    /// every stage, never raised; a run that cannot fit is refused. Default: the lesser of
    /// 4 GiB and half the detected headroom
    #[arg(long = "memory-budget", visible_alias = "memoryBudget", value_name = "BYTES",
          value_parser = parse_memory_budget)]
    memory_budget: Option<u64>,
    /// Write a JSON run report here, rewritten atomically as each stage finishes (timing,
    /// CPU, scratch peaks, HLOD omissions, last resorts and worker use), so a stopped run
    /// leaves a valid partial report. Never part of the archive; see docs/MESH.md
    #[arg(
        long = "report-path",
        visible_alias = "reportPath",
        value_name = "FILE"
    )]
    report_path: Option<PathBuf>,
    #[command(flatten)]
    placement: RigidPlacementArgs,
    #[command(flatten)]
    source: SourceCrsArgs,
    #[command(flatten)]
    subset: SubsetArgs,
    #[command(flatten)]
    weld: WeldArgs,
}

/// `--weld-epsilon` / `--join-primitives`: an opt-in weld of source vertex positions.
#[derive(Args)]
struct WeldArgs {
    /// Weld source vertices within METRES of each other (0: exact repeats only) before
    /// capture, each primitive's own; a merged vertex takes its class's lowest-index
    /// position, its normal, UVs and colour stay its own. The merged count and largest
    /// displacement are reported. Geometric error is certified against the original source
    #[arg(
        long = "weld-epsilon",
        visible_alias = "weldEpsilon",
        value_name = "METRES"
    )]
    weld_epsilon: Option<f64>,
    /// `same-material`: also weld across primitives with the same material, so their
    /// coincident boundaries become interior edges; source_primitive stays per triangle.
    /// Without --weld-epsilon it welds exact repeats only
    #[arg(
        long = "join-primitives",
        visible_alias = "joinPrimitives",
        value_name = "MODE",
        value_parser = ["same-material"]
    )]
    join_primitives: Option<String>,
}
impl WeldArgs {
    fn resolve(self) -> Result<Option<MeshWeld>, Error> {
        Ok(
            MeshWeld::from_parameters(self.weld_epsilon, self.join_primitives.as_deref()).map_err(
                |error| rusty_tiles::JobFailure {
                    error,
                    secondary: Vec::new(),
                    retained_paths: Vec::new(),
                    recovery: None,
                },
            )?,
        )
    }
}

/// `--bbox` / `--polygon`: bake part of the source.
#[derive(Args)]
struct SubsetArgs {
    /// Bake only triangles whose centroid lies in MINX MINY MAXX MAXY (min edges inside, max
    /// edges outside): post-node glTF X and -Z in source metres, or WGS84 longitude and
    /// latitude in degrees with --source-crs. Placement and tiling stay the whole source's
    #[arg(
        long,
        num_args = 4,
        value_names = ["MINX", "MINY", "MAXX", "MAXY"],
        allow_hyphen_values = true,
        conflicts_with = "polygon"
    )]
    bbox: Vec<f64>,
    /// Like --bbox, with a GeoJSON Polygon or MultiPolygon (holes allowed; even-odd rule) in
    /// the same coordinates
    #[arg(long, value_name = "GEOJSON")]
    polygon: Option<PathBuf>,
}
impl SubsetArgs {
    fn resolve(self) -> Result<Option<MeshSubset>, Error> {
        Ok(MeshSubset::from_parameters(
            (!self.bbox.is_empty()).then_some(&self.bbox[..]),
            self.polygon.as_deref(),
        )
        .map_err(|error| rusty_tiles::JobFailure {
            error,
            secondary: Vec::new(),
            retained_paths: Vec::new(),
            recovery: None,
        })?)
    }
}

#[derive(Args)]
struct MeshInspectArgs {
    /// Source glTF/GLB, read as `mesh` reads it
    #[arg(short = 'i', long)]
    input: PathBuf,
    /// Also write a GeoJSON (.geojson) of open loops and seams at least --minFeatureLength
    /// long and of the cells at risk, in WGS84; needs --anchor or --source-crs unless
    /// --geojsonLocal is given
    #[arg(long, value_name = "PATH")]
    geojson: Option<PathBuf>,
    /// Write the GeoJSON in local east/north metres (east = glTF +X, north = glTF -Z), not
    /// RFC 7946 WGS84; the file says so in a top-level `rustyTilesFrame` member
    #[arg(
        long = "geojsonLocal",
        visible_alias = "geojson-local",
        requires = "geojson"
    )]
    geojson_local: bool,
    /// Shortest open loop or seam written to the GeoJSON, in metres
    #[arg(
        long = "minFeatureLength",
        visible_alias = "min-feature-length",
        value_name = "METRES",
        default_value_t = rusty_tiles::DEFAULT_MIN_FEATURE_LENGTH
    )]
    min_feature_length: f64,
    /// Replace an existing GeoJSON
    #[arg(short = 'f', long)]
    force: bool,
    /// The bake's profile: with --forecast, give the same as `mesh` so cells line up
    #[arg(long, default_value = "balanced")]
    profile: TilerProfile,
    /// Maximum workers or auto; the report does not depend on it
    #[arg(long, default_value = "auto")]
    jobs: TilerJobs,
    /// Also estimate coarse omissions per cell (and write the cells at risk to the GeoJSON).
    /// This captures the source and builds the bake's border contracts: it costs most of a
    /// bake
    #[arg(long)]
    forecast: bool,
    /// Owned working-data parent
    #[arg(long = "scratchDir", visible_alias = "scratch-dir")]
    scratch_dir: Option<PathBuf>,
    /// Inspect the source welded as `mesh` would weld it (see `mesh --help`)
    #[command(flatten)]
    weld: WeldArgs,
    /// Declared memory budget, as for `mesh`: a ceiling for every stage, never raised
    #[arg(long = "memory-budget", visible_alias = "memoryBudget", value_name = "BYTES",
          value_parser = parse_memory_budget)]
    memory_budget: Option<u64>,
    #[command(flatten)]
    placement: RigidPlacementArgs,
    #[command(flatten)]
    source: SourceCrsArgs,
}

#[derive(Args)]
struct SourceCrsArgs {
    /// Source CRS: local (metres, glTF Y up) or a 2D horizontal EPSG/WKT/PROJ definition
    #[arg(
        long = "sourceCrs",
        visible_alias = "source-crs",
        default_value = "local"
    )]
    source_crs: String,
    /// Source CRS axes after node transforms: y-up (E,height,-N; default) or xyz (E,N,height)
    #[arg(long = "sourceAxes", visible_alias = "source-axes", value_enum)]
    source_axes: Option<SourceAxes>,
    /// Source CRS shift E N [A], added in f64: E/N in horizontal CRS units, A metres
    #[arg(
        long = "sourceOffset",
        visible_alias = "source-offset",
        num_args = 2..=3,
        allow_hyphen_values = true
    )]
    source_offset: Vec<f64>,
    /// Offset file you write, with exactly the lines "E: <n>", "N: <n>", "A: <n>"
    #[arg(long = "sourceOffsetFile", visible_alias = "source-offset-file")]
    source_offset_file: Option<PathBuf>,
    /// Metres added to source height plus A to give ellipsoidal height (default 0 with a source CRS)
    #[arg(
        long = "heightOffset",
        visible_alias = "height-offset",
        allow_hyphen_values = true
    )]
    height_offset: Option<f64>,
}
impl SourceCrsArgs {
    fn resolve(self) -> Result<Option<MeshSourceCrs>, Error> {
        Ok(MeshSourceCrs::from_parameters(
            Some(&self.source_crs),
            self.source_axes,
            (!self.source_offset.is_empty()).then_some(&self.source_offset[..]),
            self.source_offset_file.as_deref(),
            self.height_offset,
        )
        .map_err(|error| rusty_tiles::JobFailure {
            error,
            secondary: Vec::new(),
            retained_paths: Vec::new(),
            recovery: None,
        })?)
    }
}

#[derive(Args)]
struct RasterTileArgs {
    #[arg(short = 'i', long)]
    input: PathBuf,
    /// Directory in an existing supported local parent
    #[arg(short = 'o', long)]
    output: PathBuf,
    /// Replace the current output entry after conversion finishes
    #[arg(short = 'f', long)]
    force: bool,
    #[arg(long)]
    zoom: u8,
    #[arg(long)]
    x: u32,
    #[arg(long)]
    y: u32,
}

#[derive(Args)]
struct ModelArchiveArgs {
    #[command(flatten)]
    io: IoArgs,
    #[command(flatten)]
    placement: RigidPlacementArgs,
}

#[derive(Args)]
struct ModelManifestArgs {
    #[arg(short, long)]
    input: PathBuf,
    /// Replace the sibling tileset.json through completed-file publication
    #[arg(long)]
    force: bool,
    #[command(flatten)]
    placement: RigidPlacementArgs,
}

fn doctor_commands() -> impl clap::builder::TypedValueParser<Value = doctor::Command> {
    use clap::builder::TypedValueParser;
    PossibleValuesParser::new(
        doctor::Command::ALL
            .map(|command| PossibleValue::new(command.name()).aliases(command.aliases())),
    )
    .map(|name| doctor::Command::from_name(&name).expect("clap admits only doctor commands"))
}

#[derive(Args)]
struct DoctorArgs {
    /// Check only these converters; repeat to select several
    #[arg(long = "command", value_parser = doctor_commands())]
    commands: Vec<doctor::Command>,
    /// Also resolve this source CRS (EPSG:<code>, WKT or PROJ) as the converters would,
    /// and report its backend and any allow-listed datum operation with its accuracy
    #[arg(long = "sourceCrs", visible_alias = "source-crs")]
    source_crs: Option<String>,
    /// Cesium Build/Cesium directory to look for (informational preview check;
    /// the default is the README install location relative to the working directory)
    #[arg(
        long,
        default_value = "target/preview-runtime/node_modules/cesium/Build/Cesium"
    )]
    cesium: PathBuf,
}

#[derive(Args)]
struct PreviewArgs {
    /// Cesium 1.146.0 Build/Cesium directory containing Cesium.js (IIFE)
    #[arg(long)]
    cesium: PathBuf,
    /// Listen IP address. Any non-loopback address serves every host that
    /// can reach it; names are not resolved.
    #[arg(long, default_value = "127.0.0.1")]
    host: std::net::IpAddr,
    #[arg(long, default_value_t = 9227)]
    port: u16,
    #[arg(long)]
    point_cloud: Option<PathBuf>,
    #[arg(long)]
    mesh: Option<PathBuf>,
    #[arg(long)]
    annotations: Option<PathBuf>,
    #[arg(long)]
    imagery: Option<PathBuf>,
    #[arg(long)]
    terrain: Option<PathBuf>,
}

#[derive(Args)]
struct TerrainArgs {
    #[command(flatten)]
    io: IoArgs,
    /// Source-pixel cells per GLB leaf edge: 16, 32, 64 or 128
    #[arg(long, default_value_t = 128)]
    cells_per_leaf: u16,
    /// Add to raw DEM metre heights to obtain ellipsoidal heights; never inferred
    #[arg(long, allow_hyphen_values = true)]
    height_offset: f64,
}

#[derive(Args)]
struct RasterArgs {
    #[command(flatten)]
    io: IoArgs,
    /// Coarsest zoom level (0..maxZoom)
    #[arg(long = "minZoom", visible_alias = "min-zoom", default_value_t = 0)]
    min_zoom: u8,
    /// Finest zoom level (0..24)
    #[arg(long = "maxZoom", visible_alias = "max-zoom")]
    max_zoom: u8,
    /// image (RGB/RGBA bands) or gray (one band stretched by displayMin/displayMax)
    #[arg(long, default_value = "image")]
    display: String,
    /// Selected gray band; defaults to 1 for gray display
    #[arg(long)]
    band: Option<u16>,
    /// Explicit opacity band; 0 selects the declared alpha, otherwise opaque
    #[arg(long = "alphaBand", visible_alias = "alpha-band", default_value_t = 0)]
    alpha_band: u16,
    /// Value mapped to black for gray display
    #[arg(
        long = "displayMin",
        visible_alias = "display-min",
        allow_hyphen_values = true
    )]
    display_min: Option<f64>,
    /// Value mapped to white for gray display
    #[arg(
        long = "displayMax",
        visible_alias = "display-max",
        allow_hyphen_values = true
    )]
    display_max: Option<f64>,
    /// Operation worker cap (1..4)
    #[arg(long, default_value_t = RasterLimits::default().workers)]
    jobs: u8,
    /// Aggregate admitted source bytes
    #[arg(long, default_value_t = RasterLimits::default().max_source_bytes)]
    max_source_bytes: u64,
    #[arg(long, default_value_t = RasterLimits::default().max_source_pixels)]
    max_source_pixels: u64,
    #[arg(long, default_value_t = RasterLimits::default().max_decoded_bytes)]
    max_decoded_bytes: u64,
    #[arg(long, default_value_t = RasterLimits::default().max_tiles)]
    max_tiles: u64,
    /// Completed output bytes; checked after artifact close
    #[arg(long, default_value_t = RasterLimits::default().max_output_bytes)]
    max_output_bytes: u64,
    /// Logical work and completed workspace allowance; not an RSS quota
    #[arg(long, default_value_t = RasterLimits::default().max_working_bytes)]
    max_working_bytes: u64,
}

#[derive(Args)]
struct PointCloudArgs {
    #[command(flatten)]
    io: IoArgs,
    /// Keep every source field per point in a property table (off: position and colour only)
    #[arg(long)]
    metadata: bool,
    /// Expose classification, intensity and return number as vertex property attributes
    #[arg(long = "metadataAttributes", visible_alias = "metadata-attributes")]
    metadata_attributes: bool,
    /// local XYZ metres, header CRS, or explicit 2D horizontal CRS (e.g. EPSG:32632)
    #[arg(long = "sourceCrs", visible_alias = "source-crs")]
    source_crs: String,
    /// Metre offset to ellipsoidal height; required for geospatial input
    #[arg(
        long = "heightOffset",
        visible_alias = "height-offset",
        allow_hyphen_values = true
    )]
    height_offset: Option<f64>,
    /// Maximum points per tile, at most 8192
    #[arg(
        long = "maxPoints",
        visible_alias = "max-points",
        default_value_t = rusty_tiles::point_cloud::MAX_POINTS_PER_TILE
    )]
    max_points: usize,
    /// Points read per source chunk
    #[arg(
        long = "chunkPoints",
        visible_alias = "chunk-points",
        default_value_t = 100000
    )]
    chunk_points: usize,
}

#[derive(Args)]
struct VectorArgs {
    #[command(flatten)]
    io: IoArgs,
    /// Omit volatile performance diagnostics for byte-identical archives
    #[arg(long)]
    reproducible: bool,
    /// Maximum encoding worker threads (defaults to available cores)
    #[arg(long, default_value_t = std::thread::available_parallelism().map_or(1, usize::from))]
    jobs: usize,
    /// Attribute filter applied to every selected layer (SQLite in the portable build)
    #[arg(long = "where")]
    where_clause: Option<String>,
    /// Encode list-valued properties as JSON strings, or reject them
    #[arg(
        long = "listFields",
        visible_alias = "list-fields",
        default_value = "error",
        value_parser = ["error", "json"]
    )]
    list_fields: String,
    /// Include only these source fields (comma-separated)
    #[arg(long, value_delimiter = ',', conflicts_with = "drop_fields")]
    fields: Vec<String>,
    /// Exclude these source fields (comma-separated)
    #[arg(
        long = "dropFields",
        visible_alias = "drop-fields",
        value_delimiter = ',',
        conflicts_with = "fields"
    )]
    drop_fields: Vec<String>,
    /// Skip unconvertible features and report every omitted source identity
    #[arg(long = "skipInvalid", visible_alias = "skip-invalid")]
    skip_invalid: bool,
    /// Reuse unchanged subtrees from a compatible prior vector archive
    #[arg(long = "reuseTileset", visible_alias = "reuse-tileset")]
    reuse_tileset: Option<PathBuf>,
    /// Select a spatial layer; repeat to include several layers
    #[arg(long = "layer")]
    layers: Vec<String>,
    /// Include every spatial layer (otherwise multi-layer inputs require selection)
    #[arg(
        long = "allLayers",
        visible_alias = "all-layers",
        conflicts_with = "layers"
    )]
    all_layers: bool,
    /// Override input CRS, or use local for metre XYZ
    #[arg(long = "sourceCrs", visible_alias = "source-crs")]
    source_crs: Option<String>,
    /// Explicit additive offset from source heights to ellipsoidal metres
    #[arg(
        long = "heightOffset",
        visible_alias = "height-offset",
        allow_hyphen_values = true
    )]
    height_offset: Option<f64>,
    /// Maximum encoded POSITION vertices per content tile (at least 4)
    #[arg(
        long = "maxVertices",
        visible_alias = "max-vertices",
        default_value_t = 65536
    )]
    max_vertices: usize,
    /// Maximum encoded GLB bytes per content tile (at least 4096)
    #[arg(
        long = "maxBytes",
        visible_alias = "max-bytes",
        default_value_t = 4194304
    )]
    max_bytes: usize,
    /// Maximum tiles in the hierarchy
    #[arg(
        long = "maxTiles",
        visible_alias = "max-tiles",
        default_value_t = 100000
    )]
    max_tiles: usize,
    /// Maximum coordinates in one source feature, bounding reader memory
    #[arg(
        long = "maxSourceVertices",
        visible_alias = "max-source-vertices",
        default_value_t = 1000000
    )]
    max_source_vertices: usize,
    /// Tolerance in metres of the first coarse level above each leaf; doubles at each level above it
    #[arg(
        long = "lodTolerance",
        visible_alias = "lod-tolerance",
        default_value_t = 0.1
    )]
    lod_tolerance: f64,
    /// Coarse levels above each full-detail leaf (1..16)
    #[arg(long = "lodLevels", visible_alias = "lod-levels", default_value_t = 3)]
    lod_levels: u8,
    /// Repair invalid polygon outlines with an explicit per-feature conversion report
    #[arg(long)]
    repair: bool,
    /// Preserve geometrically ambiguous filled polygons as their source 3D outlines
    #[arg(long = "ambiguousOutlines", visible_alias = "ambiguous-outlines")]
    ambiguous_outlines: bool,
    /// Quantize vector positions to normalized 16-bit integers (lossy, reported)
    #[arg(long)]
    quantize: bool,
    /// Losslessly compress vector accessor buffers with EXT_meshopt_compression
    #[arg(long)]
    meshopt: bool,
    /// Allow explicitly reported outline stand-ins for unsimplifiable parent polygons
    #[arg(long = "parentRepair", visible_alias = "parent-repair")]
    parent_repair: bool,
    /// Aggregate every point-only parent into per-layer voxel counts (over-budget ones always are)
    #[arg(long = "aggregatePoints", visible_alias = "aggregate-points")]
    aggregate_points: bool,
    /// Maximum feature fragments in parent content; leaves use maxFeatures
    #[arg(
        long = "maxParentFeatures",
        visible_alias = "max-parent-features",
        default_value_t = 4096
    )]
    max_parent_features: usize,
    /// Maximum feature fragments in leaf content
    #[arg(
        long = "maxFeatures",
        visible_alias = "max-features",
        default_value_t = 64
    )]
    max_features: usize,
}

#[derive(Args)]
struct RigidPlacementArgs {
    /// WGS84 longitude/latitude degrees and ellipsoidal height metres
    #[arg(long, num_args = 3, allow_hyphen_values = true)]
    anchor: Vec<f64>,
    /// Active ENU unit quaternion XYZW; requires --anchor
    #[arg(
        long = "orientationXyzw",
        visible_alias = "orientation-xyzw",
        num_args = 4,
        allow_hyphen_values = true
    )]
    orientation_xyzw: Vec<f64>,
    /// Post-node source Y-up translation metres; requires --anchor
    #[arg(
        long = "sceneOffset",
        visible_alias = "scene-offset",
        num_args = 3,
        allow_hyphen_values = true
    )]
    scene_offset: Vec<f64>,
}
impl RigidPlacementArgs {
    fn resolve(self) -> Result<MeshPlacement, Error> {
        Ok(MeshPlacement::from_parameters(
            optional_components(self.anchor),
            optional_components(self.orientation_xyzw),
            optional_components(self.scene_offset),
        )
        .map_err(|error| rusty_tiles::JobFailure {
            error,
            secondary: Vec::new(),
            retained_paths: Vec::new(),
            recovery: None,
        })?)
    }
}

fn optional_components<const N: usize>(values: Vec<f64>) -> Option<[f64; N]> {
    if values.is_empty() {
        None
    } else {
        Some(values.try_into().expect("clap enforces component count"))
    }
}

/// What a successful command produced.
enum Outcome {
    /// A command with its own single machine result (validate, doctor).
    Report(Value),
    /// A validation report, written streamed: its payload rows are never materialized.
    Validation(Box<rusty_tiles::validate::ValidationReport>),
    /// Installed package with a typed receipt separate from source reports.
    Pack(PackageResult),
    Tiler(Box<TilerResult>),
    Inspect(Box<rusty_tiles::InspectResult>),
    ModelArchive(Box<ModelWrapResult>),
    ModelManifest(Box<ModelManifestResult>),
    RasterDirectory(RasterDirectoryResult),
    Raster(Box<RasterResult>),
    Vector(vector::VectorResult),
    Terrain(Box<terrain::TerrainResult>),
    PointCloud(Box<rusty_tiles::point_cloud::PointCloudResult>),
    Done,
}

fn main() -> ExitCode {
    let code = run_cli();
    // The line-buffered stdout may still hold a result when the process ends.
    if let Err(error) = io::Write::flush(&mut io::stdout().lock()) {
        stdout_error(&error);
    }
    // The conversion's own failure status wins; a lost result on a stdout that
    // is not a closed pipe must not look like success.
    if code == ExitCode::SUCCESS && STDOUT_FAILED.load(std::sync::atomic::Ordering::SeqCst) {
        return ExitCode::from(1);
    }
    code
}

fn run_cli() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => {
            let code = error.exit_code();
            if code != 0 && std::env::args().any(|arg| arg == "--json") {
                outln!(
                    "{}",
                    json!({"ok":false,"error":{"code":"usage","message":error.to_string()},"exitCode":code})
                );
            } else {
                let _ = error.print();
            }
            return ExitCode::from(code as u8);
        }
    };
    // The internal compression worker has a separate JSON protocol.
    let internal = matches!(cli.command, Command::EncodeVectorContent { .. });
    let json = cli.json && !internal;
    let events = cli.progress.is_some() && !internal;
    let name = cli.command.name();
    // SIGINT/SIGTERM cancel the run so its scratch is cleaned before exit.
    interrupt::install();
    // NDJSON progress mode keeps stderr machine-readable.
    let progress = |done: u64| {
        if events {
            errln!(
                "{}",
                json!({"event":"progress","phase":"conversion","done":done,"total":1})
            );
        }
    };
    progress(0);
    match run(cli) {
        Ok(Outcome::Report(report)) if report["ok"] == false => {
            outln!("{report}");
            let code = report["exitCode"]
                .as_u64()
                .and_then(|c| u8::try_from(c).ok());
            ExitCode::from(code.unwrap_or(4))
        }
        Ok(outcome) => {
            progress(1);
            let summary = match outcome {
                Outcome::Report(report) => {
                    if json {
                        outln!("{report}");
                    }
                    None
                }
                Outcome::Validation(report) => {
                    if json {
                        let mut out = std::io::BufWriter::new(std::io::stdout().lock());
                        let written = report
                            .write_json(&mut out)
                            .and_then(|()| std::io::Write::write_all(&mut out, b"\n"))
                            .and_then(|()| std::io::Write::flush(&mut out));
                        // A closed stdout reader does not change the validation result.
                        if let Err(error) = written {
                            if error.kind() != io::ErrorKind::BrokenPipe {
                                errln!("error: writing the validation report: {error}");
                                return ExitCode::from(1);
                            }
                        }
                    }
                    None
                }
                Outcome::Inspect(result) => {
                    if json {
                        outln!("{}", inspect_summary(&result));
                    } else if !events {
                        for line in result.summary_lines() {
                            errln!("{line}");
                        }
                    }
                    None
                }
                Outcome::Pack(result) => Some((package_summary(&result), result.output)),
                Outcome::Tiler(result) => Some((tiler_summary(&result), result.output)),
                Outcome::ModelArchive(result) => Some((
                    model_summary(
                        &result.output,
                        &result.report,
                        &result.cleanup_diagnostics,
                        true,
                    ),
                    result.output,
                )),
                Outcome::ModelManifest(result) => Some((
                    model_summary(
                        &result.output,
                        &result.report,
                        &result.cleanup_diagnostics,
                        false,
                    ),
                    result.output,
                )),
                Outcome::Vector(result) => Some((vector_summary(&result), result.output)),
                Outcome::Terrain(result) => Some((terrain_summary(&result), result.output)),
                Outcome::PointCloud(result) => Some((point_cloud_summary(&result), result.output)),
                Outcome::RasterDirectory(result) => {
                    Some((raster_directory_summary(&result), result.output))
                }
                Outcome::Raster(result) => Some((raster_summary(&result), result.output)),
                Outcome::Done => None,
            };
            if let Some((summary, output)) = summary {
                if json {
                    outln!("{summary}");
                } else if !events {
                    for line in human_summary(name, &output, &summary) {
                        errln!("{line}");
                    }
                }
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            let (category, mut code) = match &error {
                Error::Job(failure) => job_category(failure.error.kind()),
                _ => error.category(),
            };
            if let Some(signal) = interrupt::signal().filter(|_| is_cancellation(&error)) {
                code = interrupt::exit_status(signal);
            }
            if json {
                let failure = error_summary(&error, category, code);
                outln!("{failure}");
            } else {
                errln!("{error}");
            }
            // Problems found beside the failure (cleanup, a run report that could not
            // record it) reach stderr too, not only the --json result.
            if let Error::Job(failure) = &error {
                for cause in &failure.secondary {
                    if events {
                        errln!(
                            "{}",
                            json!({"event":"warning","code":"secondary_diagnostic","message":cause.to_string()})
                        );
                    } else {
                        errln!("warning: {cause}");
                    }
                }
            }
            if events {
                errln!(
                    "{}",
                    json!({"event":"failed","phase":"conversion","code":category})
                );
            }
            ExitCode::from(code)
        }
    }
}

/// Cancellation surfaces as a job failure from every producer except the validator, which
/// reports its own `ValidationFailure::Cancelled`.
fn is_cancellation(error: &Error) -> bool {
    match error {
        Error::Job(failure) => failure.error.kind() == JobErrorKind::Cancelled,
        Error::Validation(failure) => {
            matches!(failure, rusty_tiles::validate::ValidationFailure::Cancelled)
        }
        _ => false,
    }
}

/// Transport categories and process statuses belong to this CLI adapter.
fn job_category(kind: JobErrorKind) -> (&'static str, u8) {
    match kind {
        JobErrorKind::InvalidRequest => ("invalid_request", 2),
        JobErrorKind::InvalidInput => ("invalid_input", 3),
        JobErrorKind::Unsupported => ("unsupported", 2),
        JobErrorKind::ResourceLimit => ("resource_limit", 1),
        JobErrorKind::Io => ("io", 1),
        JobErrorKind::Conflict => ("output_conflict", 5),
        JobErrorKind::Cancelled => ("cancelled", 1),
        JobErrorKind::ObserverFailure => ("observer_failure", 1),
        JobErrorKind::InvalidState => ("invalid_state", 1),
    }
}

struct CliRunObserver;

impl Observer for CliRunObserver {
    fn observe(&self, event: &RunEvent<'_>) -> Result<(), JobError> {
        let value = match event {
            RunEvent::Progress { phase, done, total } => {
                json!({"event":"progress","phase":phase,"done":done,"total":total})
            }
            RunEvent::Warning { code, message } => {
                json!({"event":"warning","code":code,"message":message})
            }
            RunEvent::Note { message } => json!({"event":"log","message":message}),
        };
        // A closed or broken stderr must not fail the conversion.
        errln!("{value}");
        Ok(())
    }
}

struct VectorCliObserver {
    progress_json: bool,
}
impl Observer for VectorCliObserver {
    fn observe(&self, event: &RunEvent<'_>) -> Result<(), JobError> {
        if self.progress_json {
            return CliRunObserver.observe(event);
        }
        if let RunEvent::Warning { message, .. } = event {
            errln!("warning: {message}");
        }
        Ok(())
    }
}

// Display paths remain convenient, while recovery also preserves exact native
// filename units for tools operating on names that are not Unicode strings.
#[cfg(unix)]
fn native_recovery_paths(recovery: &rusty_tiles::DirectoryRecovery) -> Value {
    use std::os::unix::ffi::OsStrExt;
    json!({"encoding":"unix-bytes", "output":recovery.output.as_os_str().as_bytes(),
        "previousOutput":recovery.previous_output.as_os_str().as_bytes()})
}
#[cfg(windows)]
fn native_recovery_paths(recovery: &rusty_tiles::DirectoryRecovery) -> Value {
    use std::os::windows::ffi::OsStrExt;
    json!({"encoding":"windows-utf16", "output":recovery.output.as_os_str().encode_wide().collect::<Vec<_>>(),
        "previousOutput":recovery.previous_output.as_os_str().encode_wide().collect::<Vec<_>>()})
}
#[cfg(not(any(unix, windows)))]
fn native_recovery_paths(_: &rusty_tiles::DirectoryRecovery) -> Value {
    Value::Null // Directory publication is unsupported on these platforms.
}

fn error_summary(error: &Error, category: &str, code: u8) -> Value {
    let mut failure =
        json!({"ok":false,"error":{"code":category,"message":error.to_string()},"exitCode":code});
    if let Some(limit) = match error {
        Error::Validation(failure) => failure.exceeded(),
        _ => None,
    } {
        failure["error"]["limit"] = json!(limit);
    }
    if let Error::Job(job) = error {
        failure["error"]["kind"] = json!(category);
        failure["error"]["recovery"] = job.recovery.as_ref().map_or(Value::Null, |recovery| json!({"output":recovery.output.to_string_lossy(),"previousOutput":recovery.previous_output.to_string_lossy(),"nativePaths":native_recovery_paths(recovery)}));
        failure["error"]["secondaryDiagnostics"] = json!(job
            .secondary
            .iter()
            .map(|cause| cause.to_string())
            .collect::<Vec<_>>());
        failure["error"]["retainedPaths"] = json!(job
            .retained_paths
            .iter()
            .map(|path| path.to_string_lossy())
            .collect::<Vec<_>>());
    }
    failure
}

fn cleanup_diagnostics_summary(diagnostics: &[rusty_tiles::CleanupDiagnostic]) -> Value {
    json!(diagnostics.iter().map(|diagnostic| {
        json!({"path":diagnostic.path.to_string_lossy(),"kind":job_category(diagnostic.error.kind()).0,"message":diagnostic.error.to_string()})
    }).collect::<Vec<_>>())
}

fn raster_directory_summary(result: &RasterDirectoryResult) -> Value {
    let mut summary = output_summary(&result.output, None, false);
    summary["rasterReport"] = json!(result.report);
    summary["counts"] = json!({"tiles":1});
    summary["cleanupDiagnostics"] = cleanup_diagnostics_summary(&result.cleanup_diagnostics);
    summary
}

fn raster_summary(result: &RasterResult) -> Value {
    let mut summary = output_summary(&result.output, None, false);
    summary["rasterReport"] = json!(&result.report);
    summary["counts"] = json!({"tiles":result.report.tiles,
        "sourceBands":result.report.source.bands.as_slice().len()});
    summary["settings"] = json!({"minZoom":result.report.grid.min_zoom,
        "maxZoom":result.report.grid.max_zoom,"workers":result.report.resolved_workers});
    summary["conversionReport"] =
        json!({"path":result.output.join("report.json").to_string_lossy()});
    summary["cleanupDiagnostics"] = cleanup_diagnostics_summary(&result.cleanup_diagnostics);
    summary
}

fn terrain_summary(result: &terrain::TerrainResult) -> Value {
    let report = json!(&result.report);
    let mut summary = output_summary(&result.output, Some(&report), false);
    summary["terrainReport"] = report;
    summary["cleanupDiagnostics"] = cleanup_diagnostics_summary(&result.cleanup_diagnostics);
    summary
}

fn vector_summary(result: &vector::VectorResult) -> Value {
    let mut summary = output_summary(&result.output, Some(&result.report), true);
    summary["cleanupDiagnostics"] = cleanup_diagnostics_summary(&result.cleanup_diagnostics);
    summary
}

fn point_cloud_summary(result: &rusty_tiles::point_cloud::PointCloudResult) -> Value {
    let report = json!(&result.report);
    let mut summary = output_summary(&result.output, Some(&report), true);
    summary["cleanupDiagnostics"] = cleanup_diagnostics_summary(&result.cleanup_diagnostics);
    summary
}

fn inspect_summary(result: &rusty_tiles::InspectResult) -> Value {
    json!({
        "ok":true,
        "inspectReport":result.report,
        "geojson":result.geojson.as_ref().map(|p| p.to_string_lossy()),
        "diagnostics":result.diagnostics,
        "cleanupDiagnostics":cleanup_diagnostics_summary(&result.cleanup_diagnostics),
    })
}

/// RUSTY_TILES_STAGE_TIMING=<file>: the run's summed per-thread stage timing
/// (`rusty_tiles_stage_timing_v1`, with the leaf stage's share under
/// `run.leafStageTiming`), written after a successful run. Diagnostics only: as when the
/// library wrote it, a write failure is ignored (stderr may carry NDJSON events) and never
/// fails the run.
fn write_stage_timing(
    path: Option<std::ffi::OsString>,
    diagnostics: &rusty_tiles::TilerDiagnostics,
) {
    let (Some(path), Some(mut document)) = (path, diagnostics.stage_timing.clone()) else {
        return;
    };
    document["run"]["leafStageTiming"] = json!(diagnostics.leaf_delivery.timing);
    if let Ok(bytes) = serde_json::to_vec_pretty(&document) {
        let _ = std::fs::write(path, bytes);
    }
}

fn tiler_summary(result: &TilerResult) -> Value {
    let mut summary = json!({
        "ok":true,
        "output":result.output.to_string_lossy(),
        "tilerReport":result.report,
        "diagnostics":result.diagnostics,
        "counts":{"triangles":result.report.triangles,"tiles":result.report.tiles,"leaf_tiles":result.report.leaves},
        "conversionReport":{"archive":result.output.to_string_lossy(),"entry":"conversion.json"},
        "cleanupDiagnostics":cleanup_diagnostics_summary(&result.cleanup_diagnostics),
    });
    let report = json!(&result.report);
    if let Some(operation) = report["source_crs"].get("datum_operation") {
        summary["crsOperations"] = json!([operation]);
    }
    summary
}

/// "subset: kept 1,234 of 5,678 source triangles in the bbox; extent x 1 to 2, y 3 to 4
/// (local x/-z)"
fn subset_line(subset: &Value) -> Option<String> {
    let kept = subset["kept_triangles"].as_u64()?;
    let source = subset["source_triangles"].as_u64()?;
    let extent: Vec<f64> = subset["extent"]
        .as_array()?
        .iter()
        .filter_map(Value::as_f64)
        .collect();
    let [x0, y0, x1, y1] = extent[..] else {
        return None;
    };
    let axes = if subset["coordinates"] == "wgs84" {
        "WGS84 longitude/latitude, degrees"
    } else {
        "post-node glTF x/-z, source metres"
    };
    Some(format!(
        "subset: kept {kept} of {source} source triangles in the {}; extent x {x0} to {x1}, y {y0} to {y1} ({axes})",
        subset["region"].as_str().unwrap_or("region"),
    ))
}

/// The weld statement's lines (`MeshWeldReport::summary_lines`), shared with
/// `mesh-inspect`.
fn weld_lines(weld: &Value) -> Vec<String> {
    serde_json::from_value::<rusty_tiles::MeshWeldReport>(weld.clone())
        .map(|weld| weld.summary_lines())
        .unwrap_or_default()
}

/// Allow-listed EPSG datum operations a converter report names (point cloud at the top
/// level, vector per layer), without duplicates.
fn crs_operations(report: &Value) -> Vec<Value> {
    let mut found: Vec<Value> = Vec::new();
    let layers = report["layers"].as_array().into_iter().flatten();
    for operation in std::iter::once(&report["crsOperation"])
        .chain(layers.map(|layer| &layer["crsOperation"]))
        .filter(|operation| operation.is_object())
    {
        if !found.contains(operation) {
            found.push(operation.clone());
        }
    }
    found
}

/// "EPSG:7856: GDA2020 to WGS 84 (2) (EPSG:8450), EPSG-stated accuracy 3 m"
fn crs_operation_line(operation: &Value) -> String {
    let accuracy = match (
        operation["kind"].as_str(),
        operation["accuracyMetres"].as_f64(),
    ) {
        (Some("conversion"), _) => "no datum change".to_owned(),
        (_, Some(metres)) => format!("EPSG-stated accuracy {metres} m"),
        _ => "EPSG states no accuracy".to_owned(),
    };
    let id = operation["operationId"]
        .as_str()
        .map(|id| format!(" ({id})"))
        .unwrap_or_default();
    format!(
        "CRS operation: {}: {}{id}, {accuracy}",
        operation["source"].as_str().unwrap_or("?"),
        operation["operation"].as_str().unwrap_or("?")
    )
}

fn model_summary(
    output: &Path,
    report: &rusty_tiles::ModelReport,
    diagnostics: &[rusty_tiles::CleanupDiagnostic],
    archive: bool,
) -> Value {
    let report = json!(report);
    let mut summary = output_summary(output, Some(&report), archive);
    if !archive {
        // A sibling manifest returns its report inline; it publishes no report file.
        summary["conversionReport"] = Value::Null;
    }
    summary["modelReport"] = report;
    summary["cleanupDiagnostics"] = cleanup_diagnostics_summary(diagnostics);
    summary
}

fn package_summary(result: &PackageResult) -> Value {
    let mut summary = output_summary(&result.output, None, true);
    summary["packageReceipt"] = json!({
        "memberCount": result.receipt.member_count,
        "sourceBytes": result.receipt.source_bytes,
        "archiveBytes": result.receipt.archive_bytes,
    });
    summary["cleanupDiagnostics"] = cleanup_diagnostics_summary(&result.cleanup_diagnostics);
    summary
}

/// Top-level numeric conversion.json fields that count produced or skipped
/// things. Every other numeric field is a setting or a derived measurement and
/// is reported under `settings`.
const COUNT_KEYS: &[&str] = &[
    // F1a local mesh
    "triangles",
    "leaf_tiles",
    // point-cloud, terrain and vector
    "points",
    "tiles",
    "vertices",
    // vector
    "features",
    "fragments",
    "leafTiles",
    "routingTiles",
    "maximumTileVertices",
    "maximumTileBytes",
    "fragmentedPolygons",
    "skippedFeatures",
    "featuresWithoutGeometry",
    "geometryReportCount",
    "lockedSharedVertices",
    // raster
    "sourceBands",
];

/// Machine summary of a successful conversion, built from the report the
/// converter published (no output is reread).
fn output_summary(output: &Path, report: Option<&Value>, archive: bool) -> Value {
    let location = match report {
        None => Value::Null,
        Some(_) if archive => json!({"archive":output.to_string_lossy(),"entry":"conversion.json"}),
        Some(_) => json!({"path":output.join("conversion.json").to_string_lossy()}),
    };
    let report = report.unwrap_or(&Value::Null);
    let mut counts = serde_json::Map::new();
    let mut settings = serde_json::Map::new();
    for (key, value) in report.as_object().into_iter().flatten() {
        if value.is_number() {
            let target = if COUNT_KEYS.contains(&key.as_str()) {
                &mut counts
            } else {
                &mut settings
            };
            target.insert(key.clone(), value.clone());
        }
    }
    let mut summary = json!({"ok":true,"output":output.to_string_lossy(),"counts":counts,"settings":settings,
        "skippedFeatures":report["skippedFeatures"],"reuse":report["reuse"],"conversionReport":location});
    let operations = crs_operations(report);
    if !operations.is_empty() {
        summary["crsOperations"] = Value::Array(operations);
    }
    summary
}

/// Quote a path for a copy-pasteable shell suggestion when needed.
fn shell_path(path: &Path) -> String {
    let text = path.display().to_string();
    if !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+:=@,".contains(c))
    {
        text
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

fn plural(count: u64, noun: &str) -> String {
    format!("{count} {noun}{}", if count == 1 { "" } else { "s" })
}

/// One to three stderr lines after a successful conversion: what was written,
/// anything omitted or reported, and the command to run next.
fn human_summary(command: &str, output: &Path, summary: &Value) -> Vec<String> {
    let counts = &summary["counts"];
    let mut parts: Vec<String> = [
        ("features", "feature"),
        ("points", "point"),
        ("tiles", "tile"),
        ("triangles", "triangle"),
        ("leaf_tiles", "leaf"),
    ]
    .into_iter()
    .filter_map(|(key, noun)| counts[key].as_u64().map(|n| plural(n, noun)))
    .collect();
    if command == "mesh" {
        if let (Some(profile), Some(capture), Some(leaves)) = (
            summary["tilerReport"]["profile"].as_str(),
            summary["diagnostics"]["capture"]["jobs"].as_u64(),
            summary["diagnostics"]["leaf_delivery"]["jobs"].as_u64(),
        ) {
            parts.push(format!("{profile} profile"));
            parts.push(format!("workers: capture {capture}, leaves {leaves}"));
        }
    }
    if parts.is_empty() && output.is_file() {
        if let Ok(metadata) = output.metadata() {
            parts.push(format!("{:.1} MiB", metadata.len() as f64 / 1048576.));
        }
    }
    let detail = if parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", parts.join(", "))
    };
    let mut lines = vec![format!("{command}: wrote {}{detail}", output.display())];
    for operation in summary["crsOperations"].as_array().into_iter().flatten() {
        lines.push(crs_operation_line(operation));
    }
    if let Some(line) = subset_line(&summary["tilerReport"]["subset"]) {
        lines.push(line);
    }
    lines.extend(weld_lines(&summary["tilerReport"]["weld"]));
    let count = |key: &str| counts[key].as_u64().filter(|n| *n > 0);
    let mut warnings = Vec::new();
    if let Some(n) = count("skippedFeatures") {
        warnings.push(plural(n, "skipped feature"));
    }
    if let Some(n) = count("featuresWithoutGeometry") {
        warnings.push(format!("{} without geometry", plural(n, "feature")));
    }
    let reports = count("geometryReportCount").map(|n| plural(n, "geometry report"));
    match (warnings.is_empty(), reports) {
        (true, None) => {}
        (true, Some(reports)) => {
            lines.push(format!("reported: {reports} in geometry-reports.jsonl"))
        }
        (false, reports) => {
            warnings.extend(reports);
            lines.push(format!(
                "warnings: {}; see conversion.json and geometry-reports.jsonl",
                warnings.join(", ")
            ));
        }
    }
    for diagnostic in summary["cleanupDiagnostics"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if let (Some(path), Some(message)) =
            (diagnostic["path"].as_str(), diagnostic["message"].as_str())
        {
            lines.push(format!(
                "cleanup warning: {message}; retained work at {path}"
            ));
        }
    }
    let path = shell_path(output);
    let next = match command {
        "raster-tile-to-directory" => {
            format!("serve {path}/tilejson.json with its tiles directory")
        }
        "raster" => format!("rusty-tiles preview --cesium <Build/Cesium> --imagery {path}"),
        "terrain" => format!("rusty-tiles preview --cesium <Build/Cesium> --terrain {path}"),
        "createTilesetJson" => format!("rusty-tiles convert -i {path} -o <archive>.3tz"),
        _ => format!("rusty-tiles validate {path}"),
    };
    lines.push(format!("next: {next}"));
    lines
}

/// `KEY=N` of `validate --maxVolume`: a configurable limit key and a decimal u64 with no sign,
/// separator or suffix.
fn parse_max_volume(value: &str) -> Result<(rusty_tiles::validate::LimitKey, u64), String> {
    let (key, number) = value
        .split_once('=')
        .ok_or_else(|| format!("expected KEY=N, got {value:?}"))?;
    let key = key
        .parse::<rusty_tiles::validate::LimitKey>()
        .map_err(|error| error.to_string())?;
    if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("{key}: expected a decimal integer, got {number:?}"));
    }
    let number = number
        .parse::<u64>()
        .map_err(|_| format!("{key}: {number} exceeds the largest value 18446744073709551615"))?;
    Ok((key, number))
}

fn parse_memory_budget(value: &str) -> Result<u64, String> {
    rusty_tiles::parse_memory_budget(value).map_err(|e| e.to_string())
}

fn run(cli: Cli) -> Result<Outcome, Error> {
    let pack_events = cli.progress.is_some();
    let json = cli.json;
    Ok(match cli.command {
        Command::Mesh(a) => {
            let mut request = TilerRequest::new(a.io.input, a.io.output)
                .with_profile(a.profile)
                .with_coarse_mode(a.coarse_mode)
                .with_jobs(a.jobs)
                .with_output_policy(if a.io.force {
                    OutputPolicy::Replace
                } else {
                    OutputPolicy::CreateNew
                })
                .with_placement(a.placement.resolve()?);
            if let Some(source_crs) = a.source.resolve()? {
                request = request.with_source_crs(source_crs);
            }
            if let Some(subset) = a.subset.resolve()? {
                request = request.with_subset(subset);
            }
            if let Some(weld) = a.weld.resolve()? {
                request = request.with_weld(weld);
            }
            if let Some(path) = a.scratch_dir {
                request = request.with_scratch_dir(path);
            }
            if let Some(bytes) = a.memory_budget {
                request = request.with_memory_budget(bytes);
            }
            if let Some(path) = a.report_path {
                request = request.with_report_path(path);
            }
            let stage_timing = std::env::var_os("RUSTY_TILES_STAGE_TIMING");
            request = request.with_stage_timing(stage_timing.is_some());
            let observer: Option<Arc<dyn Observer>> =
                pack_events.then(|| Arc::new(CliRunObserver) as Arc<dyn Observer>);
            let result = rusty_tiles::mesh_to_tileset(request, &interrupt::run_control(observer))?;
            write_stage_timing(stage_timing, &result.diagnostics);
            Outcome::Tiler(Box::new(result))
        }
        Command::MeshInspect(a) => {
            let mut request = rusty_tiles::InspectRequest::new(a.input)
                .with_profile(a.profile)
                .with_jobs(a.jobs)
                .with_forecast(a.forecast)
                .with_min_feature_length(a.min_feature_length)
                .with_geojson_local(a.geojson_local)
                .with_output_policy(if a.force {
                    OutputPolicy::Replace
                } else {
                    OutputPolicy::CreateNew
                })
                .with_placement(a.placement.resolve()?);
            if let Some(path) = a.geojson {
                request = request.with_geojson(path);
            }
            if let Some(weld) = a.weld.resolve()? {
                request = request.with_weld(weld);
            }
            if let Some(source_crs) = a.source.resolve()? {
                request = request.with_source_crs(source_crs);
            }
            if let Some(path) = a.scratch_dir {
                request = request.with_scratch_dir(path);
            }
            if let Some(bytes) = a.memory_budget {
                request = request.with_memory_budget(bytes);
            }
            let observer: Option<Arc<dyn Observer>> =
                pack_events.then(|| Arc::new(CliRunObserver) as Arc<dyn Observer>);
            Outcome::Inspect(Box::new(rusty_tiles::inspect_mesh(
                request,
                &interrupt::run_control(observer),
            )?))
        }
        Command::Validate {
            input,
            max_volume,
            scratch_dir,
            expect_profile,
            memory_budget,
            jobs,
            coarse_crossings,
        } => {
            let mut request = rusty_tiles::validate::ValidationRequest::new(&input);
            if coarse_crossings {
                request = request.coarse_crossings();
            }
            if let Some(bytes) = memory_budget {
                request = request.memory_budget(bytes);
            }
            if let TilerJobs::Maximum(n) = jobs {
                request = request.jobs(n);
            }
            if expect_profile.is_some() {
                request = request.expect_profile(rusty_tiles::validate::ExpectedProfile::Hlod);
            }
            let mut seen = std::collections::BTreeSet::new();
            for (key, value) in max_volume {
                if !seen.insert(key) {
                    return Err(
                        rusty_tiles::validate::ValidationFailure::InvalidRequest(format!(
                            "--maxVolume {key} is given more than once"
                        ))
                        .into(),
                    );
                }
                request = request.max_volume(key, value);
            }
            if let Some(dir) = scratch_dir {
                request = request.scratch_dir(dir);
            }
            let observer = pack_events.then(|| Arc::new(CliRunObserver) as Arc<dyn Observer>);
            let report =
                rusty_tiles::validate::inspect_with(request, &interrupt::run_control(observer))?;
            if !json {
                outln!(
                    "Inspected {}: {} tiles, {} content references",
                    input.display(),
                    report.tiles,
                    report.content_references
                );
                if !report.not_inspected.is_empty() {
                    outln!("Not inspected: {}", report.not_inspected.join(", "));
                }
                for warning in &report.warnings {
                    errln!("warning: {}: {}", warning.code, warning.message);
                }
            }
            Outcome::Validation(Box::new(report))
        }
        Command::Doctor(a) => {
            let mut report = doctor::report(&a.commands, Some(&a.cesium));
            if let Some(definition) = &a.source_crs {
                report = report.with_source_crs(definition);
            }
            // Each not-ready command carries the failure kind its own execution
            // check returns; present it with execution's category and status.
            // The first not-ready command in name order decides the process exit.
            let refused = |(name, capability): (&str, &doctor::Capability)| {
                let kind = capability.refusal.unwrap_or(JobErrorKind::Unsupported);
                let reason = capability.reason.as_deref().unwrap_or("not ready");
                (kind, format!("{name}: {reason}"))
            };
            let failure = report.refusal().map(refused);
            if json {
                let mut value = serde_json::to_value(&report)?;
                value["ok"] = report.ready.into();
                for (name, readiness) in &report.commands {
                    if let Some(kind) = readiness.capability.refusal {
                        let (code, exit) = job_category(kind);
                        value["commands"][*name]["refusal"] = json!({"code":code,"exitCode":exit});
                    }
                }
                if let Some((kind, message)) = failure {
                    // Include the inventory in the single error result.
                    let (code, exit) = job_category(kind);
                    value["error"] = json!({"code":code,"message":message});
                    value["exitCode"] = exit.into();
                }
                return Ok(Outcome::Report(value));
            }
            outln!("{report}");
            return match failure {
                None => Ok(Outcome::Done),
                Some((kind, message)) => Err(Error::Job(rusty_tiles::JobFailure {
                    error: JobError::new(kind, format!("{message}; see doctor report")),
                    secondary: Vec::new(),
                    retained_paths: Vec::new(),
                    recovery: None,
                })),
            };
        }
        Command::Preview(a) => {
            let layers: Vec<_> = [
                ("point-cloud", a.point_cloud),
                ("mesh", a.mesh),
                ("annotations", a.annotations),
                ("imagery", a.imagery),
                ("terrain", a.terrain),
            ]
            .into_iter()
            .filter_map(|(name, path)| path.map(|path| (name.to_owned(), path)))
            .collect();
            rusty_tiles::preview::Preview::new(&a.cesium, &layers)?
                .serve(std::net::SocketAddr::new(a.host, a.port), json)?;
            Outcome::Done
        }
        Command::EncodeVectorContent { input } => {
            let result = rusty_tiles::compress_vector_file(
                rusty_tiles::VectorCompressionRequest::new(input),
                &interrupt::run_control(None),
            )?;
            outln!("{}", result.report_json());
            Outcome::Done
        }
        Command::CreateTilesetJson(a) => {
            let request = ModelManifestRequest::local_gltf(a.input)
                .with_policy(if a.force {
                    OutputPolicy::Replace
                } else {
                    OutputPolicy::CreateNew
                })
                .with_placement(a.placement.resolve()?);
            let observer = pack_events.then(|| Arc::new(CliRunObserver) as Arc<dyn Observer>);
            Outcome::ModelManifest(Box::new(rusty_tiles::model_to_manifest(
                request,
                &interrupt::run_control(observer),
            )?))
        }
        Command::PointCloud(a) => {
            use rusty_tiles::point_cloud::{
                PointCloudCoordinates, PointCloudCrs, PointCloudOptions, PointCloudRequest,
            };
            let invalid = |message: &'static str| {
                Error::Job(rusty_tiles::JobFailure {
                    error: JobError::new(JobErrorKind::InvalidRequest, message),
                    secondary: Vec::new(),
                    retained_paths: Vec::new(),
                    recovery: None,
                })
            };
            let coordinates = if a.source_crs == "local" {
                if a.height_offset.is_some() {
                    return Err(invalid(
                        "heightOffset applies only to geospatial CRS; local XYZ is in metres",
                    ));
                }
                PointCloudCoordinates::LocalMetres
            } else {
                PointCloudCoordinates::Horizontal {
                    source: if a.source_crs == "header" { PointCloudCrs::Header } else { PointCloudCrs::Definition(a.source_crs) },
                    height_offset_metres: a.height_offset.ok_or_else(|| invalid("geospatial input requires explicit --heightOffset to ellipsoidal metres"))?,
                }
            };
            let options = PointCloudOptions {
                metadata: a.metadata,
                metadata_attributes: a.metadata_attributes,
                max_points: a.max_points,
                chunk_points: a.chunk_points,
            };
            let policy = if a.io.force {
                OutputPolicy::Replace
            } else {
                OutputPolicy::CreateNew
            };
            let request = PointCloudRequest::new(a.io.input, a.io.output, coordinates, options)
                .with_policy(policy);
            let observer: Option<Arc<dyn Observer>> =
                pack_events.then(|| Arc::new(CliRunObserver) as Arc<dyn Observer>);
            let run = interrupt::run_control(observer);
            Outcome::PointCloud(Box::new(rusty_tiles::point_cloud::point_cloud_to_archive(
                request, &run,
            )?))
        }
        Command::Convert(a) => {
            let observer: Option<Arc<dyn Observer>> =
                pack_events.then(|| Arc::new(CliRunObserver) as Arc<dyn Observer>);
            let run = interrupt::run_control(observer);
            let policy = if a.force {
                OutputPolicy::Replace
            } else {
                OutputPolicy::CreateNew
            };
            let request = PackageRequest::directory(a.input, a.output).with_policy(policy);
            Outcome::Pack(package(request, &run)?)
        }
        Command::GlbTo3tz(a) => {
            let request = ModelWrapRequest::local_gltf(a.io.input, a.io.output)
                .with_policy(if a.io.force {
                    OutputPolicy::Replace
                } else {
                    OutputPolicy::CreateNew
                })
                .with_placement(a.placement.resolve()?);
            let observer = pack_events.then(|| Arc::new(CliRunObserver) as Arc<dyn Observer>);
            Outcome::ModelArchive(Box::new(rusty_tiles::model_to_archive(
                request,
                &interrupt::run_control(observer),
            )?))
        }
        Command::RasterTileToDirectory(a) => {
            let observer: Option<Arc<dyn Observer>> =
                pack_events.then(|| Arc::new(CliRunObserver) as Arc<dyn Observer>);
            let run = interrupt::run_control(observer);
            let request =
                RasterDirectoryRequest::web_mercator_rgb(a.input, a.output, a.zoom, a.x, a.y)
                    .with_policy(if a.force {
                        OutputPolicy::Replace
                    } else {
                        OutputPolicy::CreateNew
                    });
            Outcome::RasterDirectory(rusty_tiles::raster_to_directory(request, &run)?)
        }
        Command::Vector(a) => {
            let run = interrupt::run_control(Some(Arc::new(VectorCliObserver {
                progress_json: pack_events,
            })));
            let policy = if a.io.force {
                OutputPolicy::Replace
            } else {
                OutputPolicy::CreateNew
            };
            let options = vector::VectorOptions {
                reproducible: a.reproducible,
                jobs: a.jobs,
                quantize: a.quantize,
                meshopt: a.meshopt,
                parent_repair: a.parent_repair,
                aggregate_points: a.aggregate_points,
                max_parent_features: a.max_parent_features,
                where_clause: a.where_clause,
                max_features: a.max_features,
                repair: a.repair,
                ambiguous_outlines: a.ambiguous_outlines,
                list_fields: a.list_fields,
                fields: a.fields,
                drop_fields: a.drop_fields,
                skip_invalid: a.skip_invalid,
                reuse_tileset: a.reuse_tileset,
                lod: vector::VectorLodOptions {
                    tolerance_metres: a.lod_tolerance,
                    levels: a.lod_levels,
                },
                layers: a.layers,
                all_layers: a.all_layers,
                source_crs: a.source_crs,
                height_offset: a.height_offset,
                max_vertices: a.max_vertices,
                max_bytes: a.max_bytes,
                max_tiles: a.max_tiles,
                max_source_vertices: a.max_source_vertices,
            };
            let request =
                vector::VectorRequest::new(a.io.input, a.io.output, options).with_policy(policy);
            Outcome::Vector(vector::vector_to_archive(request, &run)?)
        }
        Command::Terrain(a) => {
            let observer: Option<Arc<dyn Observer>> =
                pack_events.then(|| Arc::new(CliRunObserver) as Arc<dyn Observer>);
            let run = interrupt::run_control(observer);
            let policy = if a.io.force {
                OutputPolicy::Replace
            } else {
                OutputPolicy::CreateNew
            };
            let request = terrain::TerrainRequest::new(
                a.io.input,
                a.io.output,
                terrain::TerrainHeights::RawMetres {
                    height_offset_metres: a.height_offset,
                },
                terrain::TerrainOptions::new(a.cells_per_leaf),
            )
            .with_policy(policy);
            Outcome::Terrain(Box::new(terrain::terrain_to_directory(request, &run)?))
        }
        Command::Raster(a) => {
            let observer = pack_events.then(|| Arc::new(CliRunObserver) as Arc<dyn Observer>);
            let control = interrupt::run_control(observer);
            Outcome::Raster(Box::new(rusty_tiles::raster_to_pyramid(
                raster_request(a)?,
                &control,
            )?))
        }
    })
}

fn raster_request(args: RasterArgs) -> Result<RasterRequest, Error> {
    let invalid = |message: &'static str| {
        Error::Job(rusty_tiles::JobFailure {
            error: JobError::new(JobErrorKind::InvalidRequest, message),
            secondary: Vec::new(),
            retained_paths: Vec::new(),
            recovery: None,
        })
    };
    let request = match args.display.as_str() {
        "image" => {
            if args.band.is_some() || args.display_min.is_some() || args.display_max.is_some() {
                return Err(invalid(
                    "--band/--displayMin/--displayMax require --display gray",
                ));
            }
            RasterRequest::image(args.io.input, args.io.output, args.min_zoom, args.max_zoom)
        }
        "gray" => {
            let (Some(low), Some(high)) = (args.display_min, args.display_max) else {
                return Err(invalid(
                    "--display gray requires --displayMin and --displayMax",
                ));
            };
            RasterRequest::gray(
                args.io.input,
                args.io.output,
                args.min_zoom,
                args.max_zoom,
                args.band.unwrap_or(1),
                low,
                high,
            )
        }
        _ => return Err(invalid("--display must be image or gray")),
    };
    let request = if args.alpha_band == 0 {
        request
    } else {
        request.with_alpha_band(args.alpha_band)
    };
    Ok(request
        .with_policy(if args.io.force {
            OutputPolicy::Replace
        } else {
            OutputPolicy::CreateNew
        })
        .with_limits(RasterLimits {
            max_source_bytes: args.max_source_bytes,
            max_source_pixels: args.max_source_pixels,
            max_decoded_bytes: args.max_decoded_bytes,
            max_tiles: args.max_tiles,
            max_output_bytes: args.max_output_bytes,
            max_working_bytes: args.max_working_bytes,
            workers: args.jobs,
        }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resource_refusal_is_operational_status_one_with_explicit_kind() {
        assert_eq!(
            job_category(JobErrorKind::ResourceLimit),
            ("resource_limit", 1)
        );
        let failure = rusty_tiles::JobFailure {
            error: JobError::new(JobErrorKind::ResourceLimit, "codec work refused"),
            secondary: Vec::new(),
            retained_paths: Vec::new(),
            recovery: None,
        };
        let error = Error::Job(failure);
        assert_eq!(error.category(), ("resource_limit", 1));
        let value = error_summary(&error, "resource_limit", 1);
        assert_eq!(value["error"]["kind"], "resource_limit");
    }

    #[test]
    fn recovery_json_distinguishes_previous_output_from_scratch() {
        let failure = rusty_tiles::JobFailure {
            error: rusty_tiles::JobError::new(
                rusty_tiles::JobErrorKind::Conflict,
                "install blocked",
            ),
            secondary: vec![rusty_tiles::JobError::new(
                rusty_tiles::JobErrorKind::Io,
                "restore blocked",
            )],
            retained_paths: vec![PathBuf::from("/work/candidate")],
            recovery: Some(rusty_tiles::DirectoryRecovery {
                output: PathBuf::from("/work/output"),
                previous_output: PathBuf::from("/work/holder/previous"),
            }),
        };
        let value = error_summary(&Error::Job(failure), "output_conflict", 5);
        assert_eq!(value["error"]["kind"], "output_conflict");
        assert_eq!(
            json!({"output":value["error"]["recovery"]["output"], "previousOutput":value["error"]["recovery"]["previousOutput"]}),
            json!({
                "output": "/work/output", "previousOutput": "/work/holder/previous"
            })
        );
        assert_eq!(value["error"]["retainedPaths"], json!(["/work/candidate"]));
        assert_eq!(
            value["error"]["secondaryDiagnostics"],
            json!(["restore blocked"])
        );
    }

    #[cfg(unix)]
    #[test]
    fn recovery_json_preserves_non_utf8_filename_bytes() {
        use std::os::unix::ffi::OsStringExt;
        let output = PathBuf::from(std::ffi::OsString::from_vec(b"/work/output-\xff".to_vec()));
        let previous_output = output.join("previous");
        let failure = rusty_tiles::JobFailure {
            error: rusty_tiles::JobError::new(rusty_tiles::JobErrorKind::Io, "install failed"),
            secondary: Vec::new(),
            retained_paths: Vec::new(),
            recovery: Some(rusty_tiles::DirectoryRecovery {
                output,
                previous_output,
            }),
        };
        let value = error_summary(&Error::Job(failure), "io", 1);
        let native = &value["error"]["recovery"]["nativePaths"];
        assert_eq!(native["encoding"], "unix-bytes");
        assert_eq!(native["output"], json!(b"/work/output-\xff".as_slice()));
        assert_eq!(
            native["previousOutput"],
            json!(b"/work/output-\xff/previous".as_slice())
        );
    }

    #[cfg(windows)]
    #[test]
    fn recovery_json_preserves_native_utf16_units() {
        use std::os::windows::ffi::OsStringExt;
        let units = [b'C' as u16, b':' as u16, b'/' as u16, 0xd800];
        let path = PathBuf::from(std::ffi::OsString::from_wide(&units));
        let native = native_recovery_paths(&rusty_tiles::DirectoryRecovery {
            output: path.clone(),
            previous_output: path,
        });
        assert_eq!(native["encoding"], "windows-utf16");
        assert_eq!(native["output"], json!(units));
        assert_eq!(native["previousOutput"], json!(units));
    }

    use clap::CommandFactory;

    fn kebab(name: &str) -> String {
        name.chars()
            .flat_map(|c| {
                let lower = c.to_ascii_lowercase();
                (c.is_ascii_uppercase())
                    .then_some('-')
                    .into_iter()
                    .chain([lower])
            })
            .collect()
    }

    #[test]
    fn removed_legacy_mesh_commands_are_unknown_subcommands() {
        for name in ["mesh-to-3tz", "meshTo3tz", "mesh-local-to-3tz"] {
            let error = Cli::try_parse_from(["rusty-tiles", name, "-i", "in.glb", "-o", "o.3tz"])
                .err()
                .unwrap_or_else(|| panic!("{name} still parses"));
            assert_eq!(
                error.kind(),
                clap::error::ErrorKind::InvalidSubcommand,
                "{name}"
            );
        }
    }

    #[test]
    fn mesh_jobs_default_to_auto_and_accept_maximums() {
        let parse = |extra: &[&str]| {
            let mut args = vec!["rusty-tiles", "mesh", "-i", "a.glb", "-o", "out"];
            args.extend_from_slice(extra);
            match Cli::try_parse_from(args).map(|cli| cli.command) {
                Ok(Command::Mesh(args)) => Ok(args.jobs),
                Ok(_) => panic!("wrong command"),
                Err(error) => Err(error),
            }
        };
        assert_eq!(parse(&[]).unwrap(), TilerJobs::Auto);
        assert_eq!(parse(&["--jobs", "auto"]).unwrap(), TilerJobs::Auto);
        assert_eq!(
            parse(&["--jobs", "3"]).unwrap(),
            TilerJobs::Maximum(std::num::NonZeroUsize::new(3).unwrap())
        );
        assert!(parse(&["--jobs", "0"]).is_err());
        assert!(parse(&["--jobs", "many"]).is_err());
    }

    #[test]
    fn raster_directory_requires_address_and_supports_explicit_replace() {
        let args = [
            "rusty-tiles",
            "raster-tile-to-directory",
            "-i",
            "source.tif",
            "-o",
            "output",
            "--zoom",
            "3",
            "--x",
            "5",
            "--y",
            "2",
        ];
        assert!(Cli::try_parse_from(args).is_ok());
        assert!(Cli::try_parse_from(&args[..6]).is_err());
        let parsed = Cli::try_parse_from(args.into_iter().chain(["--force"])).unwrap();
        let Command::RasterTileToDirectory(parsed) = parsed.command else {
            panic!("wrong command");
        };
        assert!(parsed.force);
    }

    #[test]
    fn terrain_defaults_to_128_cells_per_leaf() {
        let args = "rusty-tiles terrain -i a -o b --height-offset 0".split(' ');
        let Command::Terrain(parsed) = Cli::try_parse_from(args).unwrap().command else {
            panic!()
        };
        assert_eq!(parsed.cells_per_leaf, 128);
    }

    #[test]
    fn camel_case_options_and_subcommands_have_visible_kebab_aliases() {
        let cli = Cli::command();
        for command in cli.get_subcommands().filter(|c| !c.is_hide_set()) {
            let name = command.get_name();
            if name.chars().any(|c| c.is_ascii_uppercase()) {
                let aliases: Vec<_> = command.get_visible_aliases().collect();
                assert!(aliases.contains(&kebab(name).as_str()), "{name}");
            }
            for arg in command.get_arguments() {
                let Some(long) = arg.get_long() else { continue };
                if long.chars().any(|c| c.is_ascii_uppercase()) {
                    let aliases = arg.get_visible_aliases().unwrap_or_default();
                    assert!(aliases.contains(&kebab(long).as_str()), "{name} --{long}");
                }
            }
            if command.get_arguments().any(|arg| arg.get_id() == "output") {
                let first: Vec<_> = command
                    .get_arguments()
                    .filter(|arg| !arg.is_global_set() && arg.get_long().is_some())
                    .take(3)
                    .map(|arg| arg.get_id().as_str().to_owned())
                    .collect();
                assert_eq!(&first[..2], ["input", "output"], "{name}");
                if command.get_arguments().any(|arg| arg.get_id() == "force") {
                    assert_eq!(first[2], "force", "{name}");
                }
            }
        }
    }

    #[test]
    fn doctor_commands_match_cli_subcommands_and_aliases() {
        let cli = Cli::command();
        let mut seen = Vec::new();
        for command in cli.get_subcommands().filter(|c| !c.is_hide_set()) {
            let name = command.get_name();
            if name == "doctor" {
                continue;
            }
            let readiness = doctor::Command::from_name(name)
                .unwrap_or_else(|| panic!("doctor::Command lacks {name}"));
            assert_eq!(readiness.name(), name);
            let mut expected: Vec<_> = command.get_all_aliases().collect();
            let mut actual = readiness.aliases().to_vec();
            expected.sort_unstable();
            actual.sort_unstable();
            assert_eq!(actual, expected, "{name}");
            for alias in readiness.aliases() {
                assert_eq!(doctor::Command::from_name(alias), Some(readiness));
            }
            seen.push(name);
        }
        assert_eq!(seen.len(), doctor::Command::ALL.len());
        let parsed = Cli::try_parse_from([
            "rusty-tiles",
            "doctor",
            "--command",
            "glbTo3tz",
            "--command",
            "create-tileset-json",
        ])
        .unwrap();
        let Command::Doctor(args) = parsed.command else {
            panic!("doctor")
        };
        assert_eq!(
            args.commands,
            [
                doctor::Command::GlbTo3tz,
                doctor::Command::CreateTilesetJson
            ]
        );
    }

    #[test]
    fn kebab_aliases_parse_like_camel_case() {
        let parse = |flag: &str| {
            let cli = Cli::try_parse_from([
                "rusty-tiles",
                "point-cloud",
                "-i",
                "in.las",
                "-o",
                "out.3tz",
                flag,
                "local",
                "--max-points",
                "7",
            ])
            .unwrap();
            let Command::PointCloud(args) = cli.command else {
                panic!("point-cloud")
            };
            (args.source_crs, args.max_points)
        };
        assert_eq!(parse("--sourceCrs"), parse("--source-crs"));
    }

    #[test]
    fn summary_separates_counts_from_settings() {
        let root = tempfile::tempdir().unwrap();
        let report = json!({"tiles":5,"heightOffset":2.5,"cellsPerLeaf":64,"positionErrorMetres":0.01,
               "lodLevels":3,"lodToleranceMetres":0.1,"skippedFeatures":2,"features":9,"sourceCrs":"x"});
        let summary = output_summary(root.path(), Some(&report), false);
        assert_eq!(
            summary["conversionReport"],
            json!({"path":root.path().join("conversion.json")})
        );
        assert_eq!(
            summary["counts"],
            json!({"tiles":5,"skippedFeatures":2,"features":9})
        );
        assert_eq!(
            summary["settings"],
            json!({"heightOffset":2.5,"cellsPerLeaf":64,"positionErrorMetres":0.01,
                "lodLevels":3,"lodToleranceMetres":0.1})
        );
        assert_eq!(summary["skippedFeatures"], 2);
        let lines = human_summary("vector", root.path(), &summary);
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(lines[0].contains("9 features, 5 tiles"), "{lines:?}");
        assert!(lines[1].contains("2 skipped features"), "{lines:?}");
        assert!(lines[2].starts_with("next: rusty-tiles validate "));
    }
}
