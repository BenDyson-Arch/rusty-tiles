# Mesh tiling

`rusty-tiles mesh` and Python's `rusty_tiles.mesh_to_tileset` stream one static
glTF/GLB scene, in local metres or a declared source CRS, into a 3D Tiles 1.1
implicit forest in one `.3tz`. Content is glTF 2.0. The meshopt and KTX2/Basis
encoders are bundled, so the standard CLI and wheel need no external executable
or system geospatial library. Only a [source CRS](#source-crs) outside the
grid-free tier needs the [native-geospatial build](INSTALL.md#native-geospatial-cli).

The pipeline captures the source, writes exact full-detail leaf tiles, builds
every coarse parent tile from its children as a classic octree level of detail
([coarse levels](#coarse-levels-hlod)), and publishes the hierarchy. A coarse
tile's [geometric error](#certified-geometric-error) bounds the continuous
distance in both directions between its captured source and its decoded surface.
Coarse textures can raise the published value ([texture-aware G](#texture-aware-published-g)).

## Convert a local scene

```sh
rusty-tiles doctor --command mesh
rusty-tiles mesh -i local.glb -o local.3tz --jobs auto
rusty-tiles validate local.3tz
```

Input and output are filesystem paths. Output must end in `.3tz`; directory
output and `.3dtiles.zip` are not supported. An existing destination is a
conflict unless `--force` (or `-f`) is given. The new archive is installed only
after all work and callbacks finish; a failure before that leaves the previous
destination in place. The output cannot overwrite or alias the source or its
dependencies. Installation does not promise power-loss durability.

The archive declares itself an HLOD delivery (`asset.extras.rustyTiles.lod` is
`"hlod"` in `tileset.json`). `validate` therefore applies every HLOD check
without being asked, and refuses a copy whose payload labels were stripped.

## Check a source before baking

`rusty-tiles mesh-inspect` (Python: `rusty_tiles.inspect_mesh`) reports what in
a source makes [coarse levels](#coarse-levels-hlod) fragment, without baking:

```sh
rusty-tiles mesh-inspect -i site.glb --source-crs EPSG:3857 \
  --source-offset-file site_offset.txt --geojson site-check.geojson
rusty-tiles --json mesh-inspect -i local.glb > check.json
```

It takes `mesh`'s source options (`--profile`, `--jobs`, `--scratch-dir`,
`--memory-budget`, the placement, the [source CRS](#source-crs) and the
[weld](#weld-the-source) options) and writes no archive.

By default it reads the source once and reports its topology, without capture.
Each corner gets the position `mesh` would capture: after its node transform,
any source CRS mapping and any weld. Used vertices and triangle edges are
written to scratch in ranges of position, and the ranges are sorted and counted
in memory on the `--jobs` workers. Loops and seams are then joined from the
open and closed edges alone. Partition files, position tables and kept edges
are admitted on the scratch, and every resident array against the memory
budget, before they are written. A source the budget cannot hold is refused as
`resource_limit`. On Walem (10 M triangles) and an 80 M-triangle copy of it,
with `--jobs 4`, it took about 1 % of a bake's wall time.

Without `--forecast` it checks the source's topology and payload: its indices,
positions (with the source CRS and any weld) and accessor data, with `mesh`'s
checks and errors in `mesh`'s order. It does not run the checks that only a
bake needs, so `mesh` can still refuse a source it passed: the image preflight
and decode admission, the attribute layout, the tile member gate, the
triangle record limit, and with a source CRS the per-vertex Jacobian that
normals and tangents need (a position whose Jacobian cannot be evaluated). Without a table of every instance's positions in
memory, a single primitive instance larger than the budget's position-table
allowance (13 bytes per vertex) is read per task instead, each task decoding
its own vertices once in vertex order, at about the same speed.

`--forecast` (Python `forecast=True`) adds the [omission
forecast](#the-omission-forecast-is-an-estimate). It costs most of a bake:
it captures the source exactly as `mesh` does (the same capture, cell tree,
lattice, incidence pass and shared-border contracts), so give it the options
you will bake with and its cells are the bake's cells. Its topology section is
the same as without it.

The report (`--json`'s `inspectReport`, Python's `report`;
`schema_version` 2) is the same for every `--jobs`, budget, scratch location
and GeoJSON path; the path is reported beside it (`geojson` in `--json`,
`InspectResult.geojson` in Python). Without `--json`, five lines on stderr
summarise it, the last saying the forecast was not run and that `--profile`
applies only with it; six with `--forecast`. A weld adds one line before them, and a
last line names the GeoJSON. It holds:

- **Source topology** (`source`), on exact positions: two corners are one
  position only when their captured coordinates are bit-equal, with no
  tolerance. A source vertex is a primitive instance's POSITION index.
  - `open`: edges with one face after welding positions, the loops they form,
    and the loops by length class (under 1 m, 1–5 m, 5–20 m, over 20 m).
  - `primitive_boundaries`: edges open within their own primitive, split into
    those exactly coincident with another primitive's edge, those coincident
    only with another face of the same primitive (unwelded vertices), and those
    open after welding.
  - `repeated_positions`: positions held by more than one source vertex, the
    extra vertices, and the edges welding them closes. The bake already joins
    exact repeats; `--weld-epsilon` [welds near repeats](#weld-the-source).
  - `seams`: those closed edges joined into chains, with their length classes.
  - `components` (connected after welding positions), `nonmanifold_edges`,
    `degenerate_triangles`, `surface_area_m2` and the counts of triangles,
    positions, source vertices and primitive instances. `surface_area_m2` is
    the correctly rounded sum of the triangles' areas, independent of order;
    releases up to 0.4.1 summed it in capture's order, so it may differ from
    theirs in the last bits.
- With `--weld-epsilon` or `--join-primitives`, the **weld statement**
  (`weld`), as `mesh` reports it.
- With `--forecast` only:
  - **the bake's view** (`hlod_view`): open edges as the bake's incidence pass
    counts them, after welding on the leaf-canonical lattice. The bake keeps
    every one exactly.
  - **The cell tree** (`tree`): leaves, coarse cells, height, leaf size and the
    triangle cap.
  - **An omission risk estimate** (`forecast`), labelled `"estimate": true`.

The topology counts are exact. The forecast is not.

### The omission forecast is an estimate

With `--forecast`, the forecast replays the bake's structural rules over its
real contracts and estimates whether each cell's own build fails:

- **Certain omissions.** A cell whose border contract alone cannot fit the
  triangle cap is omitted without a build (`risk: "certain"`), and the bake
  reports it as `contract_lower_bound`. The rule is the bake's own. It has been
  checked against a bake only on a synthetic sheet with a tiny cap, where the
  certain cells matched cell for cell. None of the real sources measured had a
  certain cell.
- **The estimate.** Every other cell is scored by
  `load = (merged contract points + open-boundary estimate) / cap`.
  - The merged contract points are the distinct border points of the tiles the
    build merges: its children's or, over an omitted child, the tiles that child
    holds below it. They come from the same contracts the bake builds with.
  - The open-boundary estimate counts the source's open edges on loops that
    cross the cell's border (the boundaries the last resort must keep), at the
    resolution of the merged capped tiles.
  - On measured bakes the omission sources were contraction stalls (the parent
    could not remove the border points its children keep inside it) or stalled
    proposals.
  - Risk is `high` from a load of 1 (counted as a predicted omission),
    `elevated` from 0.5, otherwise `low`. The thresholds were fixed before
    measuring, not fitted.
- **Propagation.** Omission propagates as in a bake without the quick
  fallback: every ancestor of an omitted cell is omitted (`root: "omitted"`).
  Pass-through cells share their child's outcome.
- **Fallback.** In `ideal` mode the bake builds those cells quick instead: each
  predicted source is a predicted [fallback to quick](#coarse-levels-hlod), and
  every predicted descendant omission above it a quick tile. The counts are the
  same.

**Measured quality.** Four bakes with known omissions were compared cell by
cell: two crops of private photogrammetry models and two synthetic surfaces.

- Precision for omitted cells was 0.13–1.00 and recall 0.33–1.00. The lower
  precision went with high recall, and the reverse.
- The estimate rarely finds the cell that actually fails: 3 of the 18 bakes'
  omission sources. Its recall comes mostly from propagation: any predicted
  failure marks the same shallow ancestors the bake omits.
- It predicts failures that the coarse drops and last-resort stages avoid,
  such as cities whose open boundaries belong to border-free buildings. It
  misses fold and stall failures on surfaces with few open boundaries.

Treat `high` risk as a reason to look at a region, not as a verdict.
`forecast.by_depth` gives the cells, risks and predicted omissions at each
depth, and `top_cells` lists the highest loads and every certain cell.

### GeoJSON

`--geojson PATH` (a `.geojson` path; `--force` replaces an existing one)
writes one FeatureCollection:

- `open_loop` and `seam` features: each open loop and seam chain at least
  `--minFeatureLength` metres long (default 5), as a MultiLineString of
  ordered polylines. A loop is a closed ring; a branching chain is split at its
  branch points. Features are written longest first, up to 250,000 segments
  in all, and `omitted_line_features` counts the rest.
- With `--forecast`, `cell` features: the footprint of every cell at
  `elevated` risk or above, or predicted omitted, with its forecast as
  properties (`geojson.cells` counts them; 0 without the forecast).

Coordinates are WGS84 longitude and latitude in degrees (RFC 7946), so the
source must be placed with `--anchor` or a source CRS. Otherwise the request is
refused before the source is read, unless `--geojson-local` asks for local
metres. A local file holds east and north metres of the tileset's local frame:
east is glTF +X and north is glTF −Z, the tiler's own Y-up convention. A
top-level `rustyTilesFrame` member says the coordinates are not WGS84. There is
no source-CRS output: capture maps the source one way (to WGS84 through the
CRS operation), and an inverse is not part of it. Reproject the WGS84 file in a
GIS instead. The file is installed only after the run succeeds.

```python
check = rusty_tiles.inspect_mesh(
    Path("site.glb"), geojson=Path("site-check.geojson"), min_feature_length=5.0,
    source_crs="EPSG:3857", source_offset_file=Path("site_offset.txt"),
    callback=None,
)
print(*check.summary, sep="\n")
```

`inspect_mesh(input, *, geojson=None, geojson_local=False,
min_feature_length=5.0, forecast=False, ...)` takes `mesh_to_tileset`'s
keywords, without `output`. It returns a frozen `InspectResult` with `report`,
`diagnostics`, `geojson` (the installed path, or `None`), `summary` and
`cleanup_diagnostics`. Progress reaches `callback` as for `mesh_to_tileset`;
every step has a total and repeats its count at least every 250 ms. Without
`--forecast` the phases are:

- `inspect_scan` (every index and used position checked, as `mesh`'s scan
  checks them; with a source CRS their bounds choose its origin),
  `inspect_validate` (the payload check), and with a weld `capture_weld`;
- `inspect_sample` (corner positions sampled to split the position ranges),
  `inspect_stream` (triangles read), `inspect_vertices` (used vertices
  counted), `inspect_edges` (edges counted), `inspect_components` (edges
  between position ranges joined), and with a weld `capture_weld_check`;
- `inspect_loops` (and `inspect_merge` when the GeoJSON's sort merges);
- `ready_to_publish`.

With `--forecast`:

- `capture` and its steps;
- `inspect_vertices`, `inspect_edges` and `inspect_loops` (and `inspect_merge`
  when a sort merges);
- the incidence steps `hlod_incidence_items`, `hlod_incidence_reduce` and
  `hlod_incidence_ends`;
- the shared-border steps `hlod_borders_rows`, `hlod_borders_graph`,
  `hlod_borders_faces`, `hlod_borders_levels` and `hlod_borders_publish` (and
  `hlod_borders_merge` when the row sort merges), as for `mesh`;
- `inspect_contracts` (every border contract the forecast reads, gathered in
  one pass, one unit per linked item) and `inspect_forecast` (the omission
  forecast, one unit per tree node), with `inspect_merge` for a merge pass;
- `ready_to_publish`.

## Source and placement

By default the source is **local metres with glTF Y up**. Node transforms are
evaluated during capture. Each source POSITION component, and each component
after the accumulated node transform, must lie within ±1,000,000 metres (source
units with a [source CRS](#source-crs)) before the final f32 rounding. This
source domain is separate from the placement precision limit. Coordinates are
never treated as geographic or projected because of their magnitudes, file
names or an offset file; a source CRS is always declared.

The source must have a default or sole scene, TRIANGLES primitives, local
resources and core PBR materials. Supported:

- authored normals and tangents, UV0/UV1 and `COLOR_0`;
- all five core PBR texture slots, from PNG or JPEG images with 8-bit
  channels, at most 16,384 px per edge and 1 GiB encoded each. 1 GiB is only a
  sanity ceiling: each image is charged against the
  [memory budget](#memory-budget) at its actual encoded size;
- normal maps, when the source has authored normals and tangents;
- tangent-bearing geometry, when the accumulated transform is conformal
  (supported reflections included).

Animation, skins, morph targets, alpha blending, imported
extensions/extras/metadata, remote or data-URI images and other unsupported
semantics are refused, never silently discarded. Dependencies must stay inside
the source directory, without escaping, absolute or network URIs, or symlinks.
Source files must not change during capture; change detection is best-effort,
not an atomic filesystem snapshot.

Without an anchor the tileset stays in its local frame. To place it on Earth:

```sh
rusty-tiles mesh -i local.glb -o placed.3tz \
  --anchor 153.02 -27.47 25 \
  --orientation-xyzw 0 0 0 1 --scene-offset 10 2 -5
```

- `--anchor` takes longitude and latitude in WGS84 degrees and **ellipsoidal
  height in metres**; give an explicit zero when intended. Longitude must be in
  [-180,180] and latitude in [-90,90].
- `--orientation-xyzw` is an active right-handed ENU quaternion with scalar W
  last. Its norm must be within 1e-12 of one; it is normalized once.
- `--scene-offset` is a metre translation in source glTF Y-up coordinates,
  applied after node transforms and before orientation.
- Orientation and offset require an anchor. With an anchor they default to the
  identity rotation and zero translation. `--orientationXyzw` and
  `--sceneOffset` are equivalent spellings.

All placement numbers must be finite. Placement applies one rigid transform at
the tileset root. It never converts a projected CRS, infers source axes,
applies an E/N/A shift or converts geoid heights; use a
[source CRS](#source-crs) for projected or geographic sources. A finite
anchor or offset too large for the shared precision budget is `unsupported`; an
invalid number, range or quaternion is `invalid_request`.

## Source CRS

Projected or geographic sources, such as a Metashape GLB export in EPSG:3857
whose coordinates were shifted by an offset typed into the export dialog,
declare their CRS instead of a rigid placement:

```sh
rusty-tiles mesh -i site.glb -o site.3tz \
  --source-crs EPSG:3857 --source-offset-file site_offset.txt
# the same request, spelled out:
rusty-tiles mesh -i site.glb -o site.3tz \
  --source-crs EPSG:3857 --source-axes y-up \
  --source-offset 14812000 -1384000 100 --height-offset 0
```

| Option | Meaning |
| --- | --- |
| `--source-crs` (`--sourceCrs`) | `local` (the default) or a 2D horizontal EPSG, WKT or PROJ definition, resolved by the shared [CRS resolver](FORMATS.md#point-clouds) |
| `--source-axes` (`--sourceAxes`) | Default `y-up` (glTF is Y up): X=E, Y=height, Z=−N. `xyz` is X=E, Y=N, Z=height. Axes are read after node transforms and never inferred from data |
| `--source-offset E N [A]` (`--sourceOffset`) | Added in double precision: E/N in horizontal CRS units, A in metres (default 0). Default `0 0 0` |
| `--source-offset-file` (`--sourceOffsetFile`) | A text file you write, holding exactly the lines `E: <number>`, `N: <number>`, `A: <number>` in that order (for example the shift entered in Metashape's export dialog, which Metashape does not save) (optional final LF or CRLF, at most 4 KiB). Anything else is `invalid_request`. Excludes `--source-offset` |
| `--height-offset` (`--heightOffset`) | Default `0`: metres added to source height plus A to give WGS84 **ellipsoidal** height. The default is right only when source height plus A is already ellipsoidal |

A source CRS cannot be combined with `--anchor`, `--orientation-xyzw` or
`--scene-offset` (`invalid_request`), and `local` accepts none of the
source-CRS options. Name the CRS explicitly, for example `EPSG:4326` or
`EPSG:3857`; the keywords `auto`, `geographic` and Web Mercator, and bare codes,
are not accepted. Horizontal feet never rescale source height or A. No geoid
model is applied: orthometric Metashape heights need an explicit
`--height-offset` to the ellipsoid.

EPSG:4326, EPSG:3857, EPSG:3395, UTM (EPSG:326xx/327xx), the codes of the
[GDAL-verified EPSG allow-list](FORMATS.md#gdal-verified-epsg-allow-list) (for
example GDA2020 MGA EPSG:7856, GDA94 MGA EPSG:28356, NZTM2000 EPSG:2193 and ETRS89
UTM EPSG:25832) and the grid-free PROJ methods
[listed for point clouds](FORMATS.md#coordinate-reference-systems) work in the
standard build. An allow-listed code adds `datum_operation` to the report's
`source_crs`: the EPSG datum transformation and its stated accuracy (GDA2020 to
WGS 84 (2) is a null transformation with 3 m accuracy, not an exact one). Other
EPSG codes, including grid-based ones such as British National Grid EPSG:27700,
coordinate epochs and Lambert azimuthal equal area need the native-geospatial
build and its PROJ database; without it they are `unsupported` before any source
is read. One operation
serves the whole capture: a source that would need native PROJ for only some
vertices is refused.

Every source coordinate must lie in the CRS's verified domain; a vertex outside
it is `invalid_input`. A mapped position beyond ±1,000,000 local metres is
`unsupported`.

### How source positions are mapped

Capture maps each post-node source position plus the offset through the CRS to
WGS84 ECEF, then into one local east-north-up frame in f64, and rounds once to
f32. Every vertex is mapped exactly. The frame's origin is the mapped centre of
the used post-node source bounds; the root transform carries ENU to ECEF.
Sorting, leaves, coarse levels and delivery then work in local metres.

A CRS map is not conformal in 3D, because horizontal scale differs from
vertical. Authored normals are therefore transformed by the inverse transpose
of the Jacobian at the vertex and renormalized. Tangents are transformed by the
Jacobian, then re-orthonormalized against the transformed normal
(Gram–Schmidt). The W handedness sign is kept; it would flip only for an
orientation-reversing Jacobian.

Jacobians use central differences through the same CRS operation (one-sided at
a projection-domain edge). They are evaluated exactly at the nodes of a lattice
over the source bounds and interpolated trilinearly. The lattice has at most 32
cells per axis, each nominally 1 km horizontally (0.01° for geographic CRSs) and
100 m vertically. A cell uses per-vertex Jacobians instead when its
interpolated Jacobian at the centre differs from the exact one by more than
1e-7 (relative), or when it touches the CRS domain edge.

The resulting normal error is about 1e-7 times the Jacobian's condition number.
For EPSG:3857 that is about 1/cos(latitude), so about 2e-7 rad at 60°. The
centre check estimates the quadratic interpolation term, not higher-order
terms. Measured errors in the tests are below 1e-7 rad, including a 150 km site
at 60°. The report states the lattice and its per-vertex cells.

## Bake part of the source

To try settings on a small area of a large source, bake only part of it:

```sh
rusty-tiles mesh -i local.glb -o part.3tz --bbox 100 -50 400 250
rusty-tiles mesh -i site.glb -o part.3tz \
  --source-crs EPSG:3857 --source-offset-file site_offset.txt --polygon area.geojson
```

`--bbox MINX MINY MAXX MAXY` keeps the triangles whose centroid lies in the box,
and `--polygon FILE` those whose centroid lies in a GeoJSON polygon. Pass at
most one of them. Python takes `bbox=(minx, miny, maxx, maxy)` or
`polygon=path`.

**Coordinates.** Heights are ignored; the region is a 2D area.

- A local source: `x` is glTF X and `y` is glTF −Z (north in a Y-up scene, and
  the Y axis Blender shows), in source metres, after node transforms and before
  `--scene-offset` or any other placement.
- With a [source CRS](#source-crs): `x` is WGS84 longitude and `y` is latitude,
  in degrees. Longitudes must lie in [−180, 180] and latitudes in [−90, 90]
  (`invalid_request`), so a region cannot cross the antimeridian.

**Which triangles are kept.** A triangle is kept when its centroid lies inside.
Triangles are never split, so kept triangles can reach past the region's edge
by up to one triangle. The centroid is `(a + b + c) / 3` of the three post-node
source positions, in double precision. With a source CRS, that point plus the
source offset is mapped through the run's CRS operation and converted to WGS84
longitude and latitude. The test therefore sees the source-space centroid, not
the mean of the mapped corners.

**Boundary.** Inclusion is half-open, so abutting regions partition the source:

- A bbox keeps `minx ≤ x < maxx` and `miny ≤ y < maxy`. A centroid exactly on
  the west or south edge is kept; one on the east or north edge is not.
- A polygon uses the **even-odd rule** over each polygon's rings, holes
  included: a point is inside when a ray towards +x crosses the rings an odd
  number of times. An edge counts when one endpoint has `y ≤ p.y` and the
  other `y > p.y`, and its crossing, computed from its lower endpoint, lies at
  `x > p.x`. Ring winding is ignored.
- So a bbox is the same region as its rectangle polygon, a hole drops a
  centroid on its own west or south edge and keeps one on its east or north
  edge, and two polygons sharing an edge (same vertex coordinates) keep a
  centroid on that edge exactly once.
- A MultiPolygon, or a FeatureCollection, is the union of its polygons:
  overlapping members do not cancel each other.

**GeoJSON.** The file (at most 64 MiB) holds a Polygon or MultiPolygon
geometry, a Feature with one, or a FeatureCollection of such Features. Rings
must be closed (first position equal to the last) with at least four positions.
A position is two or three finite numbers; a third is ignored. Malformed JSON,
other types (Point, LineString, GeometryCollection, nested Features...), a
Feature without geometry and a `crs` member are `invalid_request`.

**Placement and tiling stay the whole source's.** A subset is placed exactly as
a full bake of the same source would be. With a source CRS, the local frame's
origin, its Jacobian lattice and the root transform come from the whole
source's bounds. The octree's root cube, which keys triangles into cells, and
the position lattice's zero origin and radius are also the whole source's. A
subset bake therefore lines up with a later full bake with the same profile and
options. Triangles are matched by their leaf provenance rows, and positions are
compared in the shared tile frame under the identical root transform:

- Capture maps every kept vertex to the same f32 position as the full bake.
  `quality` and `lossless` store leaf positions as f32, so there a kept
  triangle's decoded leaf positions are bit-identical to the full bake's.
- `fast` and `balanced` quantize leaf positions to a power-of-two step per tree
  depth. The step follows the largest tile at that depth, which a subset can
  make smaller. Each decoded position is within half its own step of the shared
  f32 position, so the two bakes agree to within the coarser of their steps
  (at most 0.49 mm on a 10-million-triangle site).

Near the cut, cells hold fewer triangles than in the full bake, so leaves there
may split less deeply, and coarse tiles are built from the kept triangles only.
Tile names (which count triangle ranks), tight bounding volumes and the tree
above the subset therefore differ from the full bake's.

**Report.** `tilerReport.subset`, also in `conversion.json`, states:

- `region` (`bbox` or `polygon`), `coordinates` (`local` or `wgs84`) and
  `axes` (`["x", "-z"]` or `["longitude", "latitude"]`);
- `bounds`, the bbox or the polygons' bounding box, with `polygons` and `rings`
  for a polygon;
- `rule` (`centroid`), `source_triangles` and `kept_triangles`;
- `extent`: the kept triangles' corners as `[minx, miny, maxx, maxy]` in the
  region's coordinates, and `local_bounds`: their box in the tile frame (local
  metres, Y up).

`triangles` counts the kept triangles, and the CLI's summary line repeats the
kept count and the extent. Without a subset the report has no `subset` field
and the archive is unchanged.

**Resources.** The selection is capture's step `capture_select`. It runs right
after the scan, before any scratch exists. Each triangle's centroid is tested on
the capture workers, then the vertices of kept triangles are marked; with a
source CRS every used vertex is also mapped once, for the whole source's box.
Every vertex therefore still meets the CRS-domain checks a full bake applies.
The selection holds one bit per source triangle and per vertex, with ranks, and
the polygon's edge index. It is charged in capture's resident bound
(`diagnostics.memory.capture_subset_bytes`). Capture then decodes and stores only
the vertices kept triangles use, and every later stage plans, admits memory and
scratch, and reserves output for the kept triangles only. Excluded triangles
cost no scratch.

**Empty selection.** A region that keeps no triangle is `invalid_request`
before any scratch or output exists. The message names the span of the source's
centroids in the region's coordinates.

## Weld the source

Photogrammetry sources often arrive split into tiles or clusters whose shared
boundaries are not welded: the same surface point is stored once per tile, a
little apart. The bake keeps every open edge exactly, so such seams stay open
and coarse levels fragment. Two opt-in options weld the source before capture:

```sh
rusty-tiles mesh-inspect -i site.glb --weld-epsilon 0.002     # preview the effect
rusty-tiles mesh -i site.glb -o site.3tz --weld-epsilon 0.002
rusty-tiles mesh -i site.glb -o site.3tz --weld-epsilon 0.002 --join-primitives same-material
```

Python takes `weld_epsilon=0.002` and `join_primitives="same-material"` in
both `mesh_to_tileset` and `inspect_mesh`.

This is a declared change to the source before tiling. The [exact-seam
rule](#hierarchy-and-cracks) for the seams between output tiles is unchanged:
the bake still locks only exactly shared edges and never matches T-junctions
with a tolerance. Without either option the archive is byte-identical to a bake
without them.

**What is welded.** A source vertex is one primitive instance's POSITION
element that a captured triangle uses (in a [subset bake](#bake-part-of-the-source),
a kept triangle). Its position is the one capture decodes: after node
transforms and any [source CRS](#source-crs) mapping, in local metres, as f32.
Vertices no captured triangle uses take no part.

- `--weld-epsilon METRES` (finite, at least 0) pairs two vertices when each
  coordinate differs by at most ε and their distance is at most ε. At 0 it
  pairs exact repeats only (bit-equal positions).
- The default scope is one primitive instance: only its own vertices pair.
  `--join-primitives same-material` widens it to every primitive instance with
  the same glTF material index (primitives without a material form one scope),
  so coincident boundaries between such primitives become interior edges. Given
  alone, it welds at ε = 0.
- **Classes.** The weld classes are the connected components of the pairs
  (union-find), so they do not depend on the order pairs are found in, on
  `--jobs` or on the budget. Every vertex of a class takes the position of the
  class's representative: its lowest global vertex index (primitive instances in
  scene order, then POSITION index). A chain of pairs can move a vertex by more
  than ε from its representative; the report gives the true largest
  displacement.
- **Positions only.** Normals, tangents, UVs and colours stay each vertex's
  own. A UV or normal seam stays a seam in attribute space while its geometry
  closes, so no texture coordinate is averaged or taken from another vertex and
  no texture is corrupted. Each triangle keeps its provenance:
  `source_primitive`, `source_triangle` and the authored vertex indices. A
  triangle whose corners land on fewer than three positions becomes degenerate,
  as capture already defines it.
- **Short edges collapse.** The weld pairs any two vertices of a scope within ε,
  including the ends of a real edge shorter than ε. On a dense photogrammetry
  mesh even 1 mm collapses some of its own short edges; each one leaves
  degenerate triangles. Pick ε below the mesh's shortest real edges and above
  the gaps you want closed. Check `mesh-inspect` with the same options first:
  its `weld.collapsed_triangles`, `source.degenerate_triangles` and open edges.
- **Placement and tiling stay the source's.** A welded vertex sits on another
  used vertex's position, so the welded source lies inside the unwelded source's
  box. The frame, the root cube that keys triangles into cells and the position
  lattice are the unwelded source's.

**What changes in the bake.** The bake already treats bit-equal positions as
one point: coarse tiles weld their children's vertices by decoded position, and
the incidence pass by leaf-canonical position. A weld at ε = 0 therefore moves
no vertex and changes no tile; it reports the exact repeats. With ε > 0, near
repeats land on one position, and the edges between them close. `mesh-inspect`
with the same options shows how many: its `source.open` and `hlod_view` counts
are of the welded source.

**Honest geometric error.** The reference is the selected, original source in
local metres, before the weld. The weld retains the original XYZ bits of
each moved vertex, including vertices on slivers that collapse to a segment
or point. A leaf pairs the original corners with its delivered corners. A
coarse tile covers every original face assigned to its welded tree interval,
either directly or through the certified child frontier. The weld displacement
and the position lattice are included in these measurements. See
[certified geometric error](#certified-geometric-error).

**Collapse diagnostics.** Let `d` be the largest vertex displacement. A
collapsed segment on a surviving edge, or a collapsed point on a surviving
corner, places the whole original triangle within `d` of that face by
barycentric interpolation. Otherwise the weld audit tests each collapsed
corner `s` shared with a surviving face. The source triangle is within
`d + max_j |v′_j − s|` of that face. The report records the best such bound
per collapse and the greatest over the job. A collapsed triangle sharing no
corner with a surviving face is counted in `isolated_collapses`, and
`mesh` continues to refuse that topology change before publication.

**Report.** `tilerReport.weld` (also in `conversion.json`, and so in the
[run report](#run-report)) and `inspectReport.weld` state:

- `epsilon_m` and `join_primitives` (`none` or `same-material`);
- `vertices`: the source vertices the weld considered;
- `merged_vertices`: vertices merged into another (every class member but its
  representative), and `moved_vertices`: those whose position changed;
- `classes` (of two or more vertices) and `largest_class`;
- `max_displacement_m`: the true largest move;
- `degenerate_triangles`: captured triangles with fewer than three distinct
  corners after the weld, and of those `collapsed_triangles`, the ones the
  weld made (a moved corner);
- `isolated_collapses` and `collapse_bound_m`, as above;
- `coincident_triangles`: faces sharing all three corner positions with
  another face (either orientation), counted in groups that hold a face with a
  moved corner;
- `geometric_error_term_m` is zero with original-source certification.

The CLI's summary for `mesh` and `mesh-inspect` repeats these on one line. A
warning line follows when the weld collapsed, isolated or duplicated faces.
Without the options the report has no `weld` field.

**Resources.** The weld is capture's step `capture_weld`, after
`capture_validate` and before the assembly splits the work. On the capture
workers, every used vertex is decoded and listed in its column: its scope and
its cell of side `max(4ε, 2⁻²⁰ m)` in y and z (at ε = 0, its exact y and z),
and also the lower neighbour cell on each of those axes that its ε-range
reaches (at most four records). One external sort by column and x, and one
sweep with a window of the records within ε in x, meet every pair. The classes
are then sorted under their representatives, and the moves by vertex. All of
it is deterministic for every `--jobs`.

- Memory: one 4-byte union-find entry per expanded source vertex, two bitmaps,
  one external sort at a time, the sweep's window (at most 2¹⁶ records) or the
  audit's collapsed triangles, and
  each decoding task's move reader, charged in capture's resident bound
  (`diagnostics.memory.capture_weld_bytes`). A source of 2³¹ or more expanded
  vertices is `resource_limit`.
- Scratch: the column sort (up to four 28-byte records per vertex, two run
  generations), the vertices' positions, the class sort and the move lists, at
  most 256 bytes per considered vertex for this weld term before file rounding.
  Capture also reserves up to 12 bytes per considered vertex for original XYZs.
  The sorted move list uses 16 bytes per moved vertex through the capture audit.
  A separate 12-byte XYZ record per moved vertex stays
  through certification. Its shared lookup uses 16 bytes per 64 expanded
  vertices and 8 bytes per primitive offset, plus fixed overhead.
- The sweep is linear in its records. A record at exactly the position and
  scope of one already in the window joins it without entering it, so exact
  repeats cost one comparison each, and ε = 0 never fills the window. A source
  is refused as `resource_limit` if more than 2¹⁶ distinct positions lie
  within ε of each other along one column, or if the sweep averages more than
  1,024 comparisons per record. Use a smaller ε. The stop check runs at least
  every 2¹⁶ comparisons.
- The audit (`capture_weld_check`) reads the captured triangles once, or twice
  when some collapsed, and sorts one 37-byte record per surviving face for the
  coincident count. It holds at most 2²⁰ collapsed triangles; a weld that
  collapses more is `resource_limit`.

## Coarse levels (HLOD)

Leaves are the exact tiles. Each occupied cell above them publishes one coarse
tile built from its children, unless the cell is
[omitted](#hierarchy-and-cracks). `--coarseMode` (Python `coarse_mode`) selects
how coarse tiles are built; leaves are byte for byte the same either way.

- **`ideal`** (the default): exact shared borders between coarse tiles, as
  described in the sections below. A cell it cannot build that way falls back
  to a [quick tile](#quick-coarse-tiles), and so does every cell above it:
  - **Region.** The quick tiles form an upward-closed region. An ideal build
    never stands over a quick child's border; an ideal tile next to a quick one
    keeps its exact border, and the quick tile's skirt covers the gap.
  - **Omission.** Nothing is omitted unless even the quick build cannot fit the
    cap.
  - **Declaration.** An archive with a fallback declares
    `asset.extras.rustyTiles.coarseMode = "ideal"` in `tileset.json`. An archive
    whose ideal builds all succeed declares nothing.
  - **Diagnostics.** The run report's `quick` facts count the fallbacks by depth
    (`fallbacksByDepth`) and the quick tiles by reason (`reasons`: `mode`,
    `child` or `fallback`).
- **`quick`**: each cell's children reduced to the cap with no shared-border
  contract, skirted where they meet their neighbours
  ([quick coarse tiles](#quick-coarse-tiles)).

### Quick coarse tiles

`mesh --coarseMode quick` builds every coarse tile from its children's surfaces
alone. A coarse tile is for viewing a dense mesh from afar, so it keeps the
shape within its published geometric error and leaves exact seams to the
leaves.

- **Reduction.** The children are welded by decoded position. Their faces are
  taken once each: a reversed twin or a repeated face counts once. They are
  reduced with meshopt to 90 % of the 8,192-triangle cap, keeping the rest for
  the skirt; where the cell's shared border needs more skirt than that, the
  surface is reduced again (at most twice, to no less than 75 % of the cap) to
  leave room for it, and past that the skirt covers part of the border. Every
  connected component keeps its largest face, so no part of the surface
  vanishes. Where there are too many components for that, small
  components (under 8, 32, 128, then 512 faces) are represented by one original
  face per occupied voxel. If anchoring still cannot fit, the cell is reduced
  with nothing kept, and finally by vertex clustering. Components whose faces
  all have zero area (lines) pass through unchanged when the cell fits with them;
  otherwise they are stood in for with the small components, so that a source
  with many of them cannot push the cell to the step that keeps nothing.
- **Honest G.** A quick tile's geometric error is measured and certified on
  its surface exactly as for an ideal tile, against the same source, and is at
  least its children's. Every source face is measured, including faces of
  zero area. A face whose corners coincide (a point) is kept as the same
  degenerate face the leaves publish, as in an ideal tile
  ([point components](#hierarchy-and-cracks)), so it is represented and its
  distance does not set G; where there are too many such components to keep, they are
  stood in for with the small components, and a lost one far from the rest
  sets G for the tile and every ancestor. To find such data before baking,
  check `topology.components` and `topology.degenerate_triangles` in
  [`mesh-inspect`](#check-a-source-before-baking), and clean the source.
- **Skirts.** Where the tile's surface ends at an edge whose corners are shared
  with a neighbouring cell, a skirt hangs from the edge: one triangle per edge to
  a bottom corner shared by a run of four edges, and one connector between runs.
  Each corner hangs against its faces' average normal (downwards on terrain)
  by at most 2 G, its bottom on the leaf lattice. Two neighbouring tiles each lie
  within their own G of the source, so their borders are at most 2 G apart, and
  the larger-G tile's skirt spans that gap. A skirt hangs only from an edge
  whose two corners are shared border points, so not under the data's own
  boundary; an edge between two such points that also bounds a hole reaching
  the cell border does get one, as a short wall into that hole. Shared border
  points are those a leaf outside the cell also holds: a quick cell reads no
  border contract. A bottom whose lattice point would land beyond 2 G aims a
  little shorter; an edge is left bare only when its bottom snaps back onto it,
  lands on a surface vertex or finds no room under the cap, and `validate`
  counts such edges (`quickUncoveredBorderEdges`). Skirts are not measured,
  certified or passed to the parent.
- **Surface before full skirt coverage.** The 75 % floor is the chosen
  trade-off: a tile keeps its surface detail rather than skirting every border
  edge. On the 10M-triangle city, whose cells have long building-cut borders,
  nearly a fifth of the shared border edges (192,000) stay bare, and G at
  depths 0–4 is 116, 65, 31, 9.3 and 0.64 m (ideal: 227, 197, 113, 36 and
  25 m); leaving room for every edge would raise d3 to 51 m. On the #344 rock,
  a 10M-triangle photogrammetry site and the synthetic terrains, at most 200
  edges per archive stay bare, and 20,491 (0.09 %) on a 648M-triangle scanned
  terrain. `validate` reports the count (`quickUncoveredBorderEdges`).
- **Declaration.** The archive's `tileset.json` declares
  `asset.extras.rustyTiles.coarseMode = "quick"`, and each quick payload declares
  `asset.extras.rustyTiles.coarse = {"mode": "quick", "surfaceTriangles": n,
  "skirtLength": L}`: its first `n` triangles (in scene, primitive and index
  order) are the surface, the rest are the skirt, and every skirt corner lies
  within `L` (at most 2 G) of the surface's border. `validate` refuses a quick
  payload in an archive that does not declare quick mode, and a quick archive
  whose coarse tiles are not all quick. Quick tiles also declare
  `lastResort` stage 3 and their `droppedComponents`, which `validate` recounts
  on the surface. See [quick tiles in VALIDATION.md](VALIDATION.md).
- **Positions.** Every quick vertex is published at its leaf-canonical position,
  so a quick tile's points are its children's.
- **Memory.** A quick build holds its children's merged faces (at most 8 times
  the cap) and per-face component tables, a few megabytes per job. The HLOD
  memory plan is the same in both modes and does not charge this workspace
  separately. Measured peak RSS, quick against ideal, at 4 workers and a 4 GiB
  budget: 432 / 404 MiB (#344 rock), 531 / 539 MiB (10M city), 1,134 / 997 MiB
  (10M photogrammetry site).
- **Omission.** A quick cell is omitted only if even vertex clustering cannot
  bring it under the cap, which no measured input has done. Its ancestors are
  then omitted too, in either mode.
- **What it costs.** On the public measurements so far, quick builds coarse
  levels several times faster than ideal mode, which runs the ideal build first
  and falls back only where it fails, and adds a few percent of archive bytes
  (skirts and canonical positions). Same-depth
  gaps between quick neighbours are a few pixels at their switch distance,
  covered by the skirts; ideal's are zero.
- **Diagnostics.** The run report's `hlod_geometry` facts gain `quick`: quick
  tiles by reduction path, surface and skirt triangles, tiles with no point
  shared outside their cell (no skirt), dropped components, the largest G per
  depth, and the 16 tiles whose G rose most above their children's, each with
  what it dropped and how far S2 found it from the source each way. Nothing in it is a coordinate.

### Hierarchy and cracks

- **Leaves are exact.** Each leaf holds its source triangles unchanged (at most
  8,192) with original vertex references and full provenance. Coarse levels
  never alter a leaf.
- **Coarse tiles are bounded.** A parent welds its children's vertices by
  decoded position and reduces them with meshopt to at most 8,192 triangles.
  The triangle cap leads; there is no error target.
- **Shared borders by construction.** Every tile at a given depth uses the same
  border vertices and edges as its neighbours. Coarser levels may simplify
  source border arcs, with displacement bounded against those arcs at no more
  than `E_d/16`; published geometric error is at least that depth's budget
  `E_d`. A cell whose border alone nearly fills the cap relaxes its shared arcs
  to a larger tolerance (at most 256 times that), and every tile on those arcs
  publishes at least 8 times the displacement bound. Same-depth gaps are zero;
  mixed-depth gaps are at most one eighth of the larger geometric error.
  Junctions and contacts with exact leaves stay fixed. Source defects and
  T-junctions are counted, never matched with a tolerance. Adjacent faces may be
  retriangulated, but delivered border edges and border-connected components
  survive. This does not make the source watertight.
- **P1 contraction.** When a cell's ordinary build publishes nothing, one
  more build contracts and simplifies its children in a single pass that never
  makes what the fold guard, the topology check or the interface check refuses
  (link condition, orientation, source edge and face multiplicities, shared
  points). A border vertex whose removal would need a new face on three shared
  points is replaced by an interior vertex on the leaf lattice (a Steiner
  vertex), which is never on the contract. A Steiner rescue is admitted only
  when the vertex's faces form one simple fan between its two arc neighbours on
  its own contract chord, the new point is a canonical lattice point no other
  vertex or source border point holds, every changed face keeps a strictly
  positive orientation (an unresolved sign refuses it), and no changed face
  meets another face outside their common vertices (exact predicates). The Steiner vertex keeps its canonical decode,
  and its faces are checked again on the delivered positions. Its proposal is
  assessed like any other; a second pass adds the stage-1 seam-owner licence and
  is declared as stage 1. P1 runs only where the ordinary build publishes
  nothing; the ordinary build's tiles change only where the corrected chord
  licence (exterior child segments only, which every build's contraction guard
  uses) changes what the guard accepts.
- **Last resorts.** When ordinary simplification and P1 cannot meet the cap,
  the [last-resort stages](#last-resort-declarations) run. N1, the stage-1
  seam-owner licence on the ordinary strategies, runs only where P1 did not
  finish its own second pass: P1 skipped the cell (its workspace estimate
  exceeds the job's charge), spent its work budget, or stopped at a first-pass
  proposal that assessment refused.
- **Fallback to quick.** A cell's ideal build fails only if the shared border
  geometry it must keep exceeds the 8,192-triangle cap on its own, or if the
  last resort cannot keep the open boundaries that touch its border. The run
  does not fail: the cell and every cell above it publish
  [quick tiles](#quick-coarse-tiles) instead.
- **Residual omission.** A coarse tile is omitted only if even its quick build
  cannot fit the cap. Omission propagates upward: every ancestor up to the root
  is omitted too, because a parent cannot be built with a hole where the
  omitted tile was. An omitted cell holds no content; the coarse tiles and
  leaves below it are published instead. It takes the empty-parent error (at
  least 16 times its box diagonal), so it refines whenever it is visible. No
  content-bearing tile sits above a content-less one; delivery and `validate`
  refuse a coarse tile above an omitted cell. Omission costs extra client
  requests near the omitted region (about 8 times the depth in content-less
  cells, plus the children's tiles).
- **Omission is not a resource refusal.** A budget, scratch or disk shortfall is
  still `resource_limit`, and an unreadable or unsupported source is still
  refused.
- **Point components.** A face whose corners weld onto one or two points (a
  degenerate face, which leaves publish) and that shares no point with any of
  the children's faces on three distinct points is a point component. A coarse
  tile keeps it as the same degenerate face, at its leaf-canonical position, so
  its distance does not set the tile's G and every ancestor's. An ideal tile
  adds them after its build, as many as fit under the cap and within a quarter
  of it, and S2 measures any it could not keep. A degenerate face touching the surface goes with that
  surface. Such a face is no surface: it adds no border point or edge, and
  the drop counts and `validate` leave out faces with fewer than three
  distinct corners.
- **Coarse drops.** Outside stage 3, whole border-free components may drop
  under cap pressure; drops at or above child G go smallest first (bounding-box
  diagonal, then triangle count). Stage 3 lets border-free components and holes
  drop or close at any size. Loss is measured into G, which stays at least child
  G. Every component drop is declared in
  `asset.extras.rustyTiles.droppedComponents`. See the
  [validator caveat](VALIDATION.md).
- **Single-child chains.** A cell whose only child is a coarse tile publishes
  that tile once, at the top of the chain; the cells below carry no content and
  the same error, so refinement stays monotone. A cell whose only child is a
  leaf publishes a reduced copy of it.

`diagnostics.hlod` reports `omitted_proxies`, `omission_sources` and
`omitted_by_depth`, including zeros at every tree depth. Its `borders_by_depth`
summary reports border displacement, terminal locks, topology changes by kind,
omission sources and capped-frontier uses, including zeros;
`borders_by_depth[].topology` reports `droppedComponents` and nonzero
`coarseDroppedComponents`. The internal leaf manifest carries the same counts.

### Last-resort declarations

When ordinary simplification fails, a cell is rebuilt in up to three stages:

- **Stage 1** admits a new face or edge between shared border points only in
  its single seam owner, a cell chosen by a deterministic rule from the leaves
  holding those points. Each side of a two-sided seam owns about half of it.
- **Stage 2** also admits folds. Reversed faces are turned to the source
  orientation, and coincident copies beyond the source's count are removed.
- **Stage 3** clusters vertices per input component while fixing interface
  points, opening pins and open boundaries touching the border. Border-free
  components and holes may drop or close at any size, with the loss measured
  into G rather than bounded by `E_d`.

A tile built by a last resort declares it in its GLB as
`asset.extras.rustyTiles.lastResort`. This is a strict object with exactly two
required integer fields: `stage` in 0–3 and `foldFaces` in
0–18446744073709551615. Unknown fields, missing fields and other types are
invalid; absence means no declaration. Stage 0 marks a tile that keeps folds
inherited from a stage-2 or stage-3 descendant; it is not a reduction strategy.

```json
{"extras":{"rustyTiles":{"lastResort":{"stage":2,"foldFaces":4}}}}
```

`foldFaces` counts decoded faces that are in a coincident group (at least two
faces on the same corner set, in either orientation) or incident to an edge
used in the same direction by at least two faces. Each qualifying face counts
once, not once per pair or edge. The example declares four such faces.

`validate` recounts `foldFaces` and refuses a mismatch (`lastResort`). It
requires a fold-admitting descendant for stage 0, and permits folds only from
stage 2 or in a declared ancestor of such a tile. On every coarse tile,
`seamOwner` refuses new shared-point edges or faces outside their seam owner;
the [HLOD design notes](architecture/hlod-040-decision.md) give the ownership
rule. A declaration does not certify source-distance maxima.

Conversion `diagnostics.hlod` reports `last_resort_tiles`,
`last_resort_stages` (counts for stages 1, 2 and 3), `fold_faces` and
`declared_tiles` (including stage-0 tiles, with stage and fold count).
`last_resort_records` lists every tile a retry published, with its stage, the
publishing build and why the primary build did not publish it (also in the
stage manifest as `hlod.lastResortRecords`; [VALIDATION.md](VALIDATION.md)
lists the fields). When the root competition's candidate replaces a root a
retry built, the record names `rootCandidate` and keeps the primary build's
reason. It is a run record; validators do not read it.
`diagnostics.hlod.repeat_reuse` counts the exact repeats the coarse ladder
skipped: `contractions` (a build returned an earlier build's failed border
contraction), `replayed_calls` (`Fix2` proposal calls replayed from the
primary build's) and `round_zero_calls` (remesh round 0 repeating the full-cap
calls). The published output is the same as recomputing them. The counts are 0
while the `RT_HLOD_AUDIT_DIR` sidecar records every attempt.

### Certified geometric error

A coarse tile's `geometricError` bounds the **two-sided, continuous Hausdorff
distance in local metres** between the original, pre-weld source triangles assigned to
that tile and its decoded GLB triangles. Both directions include edges, face
interiors, disconnected components, segments and points. The version in
`asset.extras.rustyTiles.surfaceErrorPolicy` is
`hlod-certified-decoded-surface-v1`.

For up to 131,072 original faces in a tile, the bake checks the final decoded
surface directly against the original range. Above that count it checks the
complete decoded child frontier against the final tile and adds the largest
child surface certificate. The cutoff bounds the size of the original-source
search index per worker. Child accumulation can make a coarse level refine
earlier. Each direction stops a search once actual target-face witnesses
cover the entire panel within the current target. Connected projected faces
can certify a retessellated planar wall without subdividing it. Folds and holes
still require complete coverage. Certification includes border chord movement,
relief, simplification and position encoding. Same-depth seam identity and the mixed-depth seam-gap
rule are checked separately.

S2 still guides simplification, root selection and texture spacing. Its sampled
term, the texture term and the largest published child error remain floors on
the certified value. Certification runs after final encoding. It can raise G
without changing the geometry, UVs, textures or selected simplification.
Failure or cancellation during certification stops publication. The
`hlod_certify` progress count measures completed domain triangles across both
directions and all workers. The diagnostic `certification_cpu_by_depth`
gives their summed CPU seconds by encoded depth where a thread clock is available.

The archive validator checks certified-policy declarations and a necessary
geometric consequence against decoded descendant leaves. With the original
source geometry, the independent S5 oracle can also verify the continuous
distance in both directions. See the [validation guide](VALIDATION.md) and
the [surface error contract](architecture/hlod-s2-error.md).

### Texture-aware published G

CesiumJS refines a tile on its published `geometricError` alone (maximum
screen-space error 16). A coarse page capped at 1,024 texels a side can be far
coarser than `G` implies, so a blurry coarse tile could stay on screen beside
sharp leaves. In `balanced`, `quality` and `lossless`, the published error of a
coarse tile T is therefore

`G'(T) = max(G(T), 16 · s(T) / t if T is refinable, max child G')`

- `s(X) = sqrt(A / X)` over the textured triangles of X's payload. `A` is their
  decoded surface area and `X` their base-colour texel area: UV area, on the
  TEXCOORD set the material names, times the page's base-level width × height.
  It is the mean texel spacing in metres. Textured area with no UV area counts
  as infinitely coarse.
- T is **refinable** when `s(T) > 1.25 · s(C)`, with `C` T's children pooled:
  refining actually delivers texels at least 1.25× finer. Where the source
  limits the children as much as T, nothing is raised.
- `t` is the most screen pixels per base texel when T is replaced: 2 in
  `balanced`, 1.25 in `quality` and `lossless`. `fast` has no texture term and
  publishes `G`.

`G'` is an upper bound like `G`, so the error stays honest, and it is monotone
down the tree. Only the published value changes: simplification, coarse page
texel spacing, sampling, seams and caps all use the measured `G`.

Every HLOD archive declares its rule in `tileset.json` as
`asset.extras.rustyTiles.textureError`: exactly
`{"version": 1, "pxPerTexel": t, "refinableRatio": 1.25}`, with
`"pxPerTexel": null` in `fast`, matching the profile in `conversion.json`.
`validate` refuses any other value, an HLOD archive with textured payloads but
no declaration, and a profile mismatch. It recomputes `s` from every payload's
pages, UVs and positions and the hierarchy, and refuses any refinable tile
whose `geometricError` is below `16 · s / t` ([validation](VALIDATION.md)).
`diagnostics.hlod.texture_error` counts the refinable tiles, those the term
raised and those raised only to stay above a child.

In `quality` and `lossless` the term can raise the root. On a photogrammetry
test scene whose root page is cap-limited, the root's `G` rose from 5.82 m to
6.28 m; in `balanced` it did not. Replaying CesiumJS tile selection on that
scene showed no change at `balanced` with a 2048² texture input. With the
8192² original, the blurry coarse tiles beside leaves at 10–20 m went away, and
views there cost about 29% more bytes.

### Coarse appearance

Each material class of a coarse tile gets fresh planar charts on its final
decoded positions. Source UV seams are ignored and positions never move. The
charts are packed into one content-sized page per bound slot: the least-area
rectangle of whole 4×4 codec blocks, at most 1,024 texels a side, with a
2-texel gutter. Charts pack by their covered shape (gutter included), so they
interlock instead of each taking its bounding rectangle. Texel spacing is
`max(1.25 · G / 16, 1e-5 m)`, but never finer than the source's own texel
spacing over that surface, so a page never carries more texels than the source
has. If the content cannot fit 1,024², the page uses the finest spacing that
does.

Each covered texel takes the nearest captured source point and samples the
source images at the texel's footprint level in linear light. Base colour
(multiplied by `COLOR_0`), emissive, metallic-roughness and occlusion are
resampled; normal maps are re-expressed in the coarse tile's tangent frame.
Factors, `alphaMode`, MASK cutoff and double-sidedness are kept, so one
[material class](#primitives-atlases-and-editability) stays one class. Source
samplers (wrap, filters) apply while texels are sampled from the source images.
They are not carried onto the coarse page, which publishes newly
authored atlas samplers: clamp to edge, linear with mip-linear minification for
a KTX2 page, and linear without mips for a PNG page.

Untextured classes keep flat class factors, plus a per-vertex `COLOR_0` taken
from the nearest source surface when the source carries colours. `NORMAL` is
published only when the source carries normals, so leaves and coarse tiles of
one source shade the same way. Coarse pages need not reproduce leaf texels:
they approximate the surface's appearance, with no appearance certificate.

Coarse `NORMAL` comes from the coarse tile's own geometry, not from the source
normals. It is crease-aware. Around each vertex, faces whose normals differ by
less than 60° across a shared edge share one area-weighted normal. Sharper
edges, and edges between faces wound opposite ways, keep a separate normal on
each side. Where a run of smooth edges turns that shared normal more than 60°
from one of its faces, that face's corner averages only the faces at the vertex
within 60° of its own. Every corner normal is therefore within 60° of its
face's normal, and no face is shaded against its own winding. Earlier coarse
tiles averaged all faces at a vertex, which gave rough surfaces such as rock
walls starburst gradients and, under double-sided lighting, inverted facets.
Splitting adds coarse vertices, never triangles: on the measured meshes (0.8 M
to 10 M triangles), coarse tiles of sources with normals gained 15–18% vertices
and 13–15% bytes. Coarse tiles do not carry the source's fine shading detail
(untextured classes get no normal map). Leaves are unaffected.

60° is the single crease angle, with no option. Any angle below 90° keeps every
face from shading against its own winding, for every input. 60° sits between
the measured alternatives on a synthetic rock wall: 45° shaded closest to the
source but cost 36% more coarse bytes (60°: 15%), and 80° cost only 4% but
shaded further from the source, close to the earlier averaged normals at the
coarsest levels. At 45–60°, rough coarse tiles look faceted where their own
geometry is, instead of blurred. `validate` reports any coarse corner normal
more than 90° from its face as the `coarseNormalInversion` warning
([VALIDATION.md](VALIDATION.md#coarse-normals)); archives written before this
change usually carry it.

Simplification can still leave some coarse faces wound against the source
surface they replace (issue #372): on one 10 M-triangle photogrammetry mesh, a
nearest-source estimate put about 7% of the root tile's area and 3–5% at the
next three depths against the source. Double-sided materials shade them on the
viewer's side; single-sided materials cull them, as before.

Coarse pages go through the same encoder and decoded-image gates as leaf pages,
so a profile chooses one colour codec for both (see
[Profiles](#profiles-and-resources)). A tile's pages together are bounded to
about 2²⁰ texels per slot, shared by surface area among its material classes.
A parent with many classes therefore splits one page's worth instead of taking
a full page for each.

A coarse page that misses a gate is re-encoded (UASTC level 2, then 3) like a
leaf page. A coarse page that no codec step can deliver is published as its
exact level-0 PNG and, unlike a leaf page, sampled without mips; it
never fails the run. `diagnostics.hlod.appearance_by_depth` counts these per depth
(`escalatedPages`, `pngPages`). The report's `escalated_pages` and
`escalation_diagnostics` cover leaf pages only.

Normal, metallic-roughness and other data pages, MASK coverage and ID pages
follow their own class rules in every profile.

### Leaf atlases

Leaf atlases keep only each leaf's needed source regions, with aligned crops,
wrap, gutters and per-level mips. A leaf never depends on a whole source image
merely because one triangle samples it.

When a leaf's UVs for one source image span at least one whole period of a
REPEAT or MIRRORED_REPEAT axis, the leaf needs every texel on that axis. Its
page then holds that axis whole and a crop of the other axis, published with
the source wrap and the source UVs unchanged there, instead of one unrolled copy
per period. When both axes qualify, the page is the source image itself. Such a
period page:

- has the source's own size, which a KTX2 page needs to be a multiple of four;
  otherwise ordinary crops are used;
- is used only where it holds no more texels than crops of the triangles
  actually there, so a few small triangles a period apart keep crops;
- is a texture of its own, so a leaf publishes one extra primitive (draw call)
  per distinct period page (source image, slot, sampler and MASK class);
- need not be a power of two. WebGL2 (the CesiumJS default) samples such pages
  directly; WebGL1 cannot, and CesiumJS cannot resize compressed (KTX2) images
  to fix that.

### Identity, annotation and editability

- **Leaves** keep exact `source_primitive` and `source_triangle` feature IDs for
  every triangle, with original corner order.
- **Coarse tiles** carry one `source_primitive` feature ID per triangle,
  duplicated at all three corners: the source primitive nearest to the
  triangle's decoded centroid within the tile's source range (ties by distance,
  then source order). It is a **representative**, not ancestry or a triangle
  mapping, and a primitive that no longer shows in a coarse tile need not
  appear there. Coarse tiles have no per-triangle source IDs and no
  source-triangle table. Each tile keeps one property table per ID set.
- **Annotation.** Primitive-level labels may be shown on coarse tiles as
  representative picks. Exact annotation maps source-triangle annotations onto
  **leaves**. An arbitrary region cannot propagate exactly through coarse IDs.
- **Texture editing.** A leaf is exact in texture space when no two triangles'
  decoded UVs share interior area on a page (`unique`). Overlapping, mirrored or
  repeated source UVs make it `shared`, editable in vertex space only. Coarse
  charts never overlap, so a coarse page is editable, but editing it changes
  only that coarse tile, not its leaves or other levels, and does not make its
  provenance exact.

## Profiles and resources

`--profile` accepts `fast`, `balanced` (the default), `quality` or `lossless`.
Leaf sizing, texture resolution, encoder effort and other profile constants may
change between releases; do not build scripts around today's numbers. Every
present PBR slot follows its colour or data class and the chosen profile.

Lossy profiles use in-process KTX2/Basis; `lossless` leaf textures use PNG.
`lossless` describes the leaf texel policy, not exact source GLB bytes,
arbitrary viewer filtering or lossless coarse geometry. Leaf coordinate
encoding and provenance are the same in every profile.

### Texture codecs

| Profile | Leaf colour codec | Coarse colour codec |
| --- | --- | --- |
| `fast` | ETC1S quality 50 / effort 0 | ETC1S quality 50 / effort 0 |
| `balanced` (default) | UASTC level 0 + Zstd, no RDO | ETC1S quality 90 / effort 0 |
| `quality` | UASTC + Zstd | UASTC + Zstd |
| `lossless` | PNG | PNG |

Colour-class pages are base colour and emissive. They are sRGB, with
class-correct authored mips. Other classes use the same codec in every lossy
profile:

- normal and metallic-roughness pages are UASTC;
- occlusion is scalar ETC1S quality 90 / effort 0 in `fast` and `balanced`, and
  UASTC in `quality`;
- MASK pages keep their own codec and coverage policy;
- ID pages are exact PNG in every profile.

Every leaf UASTC page, of any class or ladder step, is encoded with Basis
Universal's fastest ETC1 hints (`cPackUASTCETC1FastestHints |
cPackUASTCETC1DisableFlipAndIndividual`). The hints are used only when a
viewer transcodes UASTC to ETC1, which CesiumJS does on GPUs with none of
ASTC, BC7 or S3TC; decodes to RGBA, ASTC, BC7 and BC1/3 are the same with
either setting. Coarse UASTC pages, and MASK pages on leaves and coarse tiles
alike (they use the coarse codec policy), keep the full hint search.

ETC1S quality uses the wrapper's 1–100 scale; effort 0 maps to native ETC1S
compression level 0. ETC1S at effort 0 costs about three times the encode CPU of
UASTC level 0 for smaller pages; the
[effort sweep](../bench/architecture_audit/etc1s_default/effort.md) has the
timing and byte tables.

Coarse tiles in `balanced`, `quality` and `lossless` publish a texture-aware
error (`t` = 2, 1.25 and 1.25 screen pixels per texel; see
[texture-aware G](#texture-aware-published-g)); `fast` publishes the measured
error.

On a photogrammetry test scene, delivered `balanced` leaf colour measured
46.08 dB / 0.9956 SSIM against the bake input with UASTC level 0 + Zstd, versus
35.83 dB / 0.9432 with ETC1S; projected all-leaf bytes rose from 531.9 MB to
753.0 MB ([measurement](../bench/architecture_audit/leaf_uastc/README.md)).
Neither codec recovers detail removed before baking. Higher UASTC levels add
little source fidelity.

### Decoded-image gates

Every lossy page is decoded and checked before delivery. UASTC pages also meet
the UASTC-specific decode floors; the floors below are shared minima and are
never relaxed.

Decoded RGB floors are support-weighted and checked on **every mip**, including
1×1. The leaf/delivery gate picks a band by the number of texels with positive
support, not their summed weights or the padded level area. The large band is
at least 1,024 supported texels, the middle band 64–1,023, and tiny fewer than
64. A page must meet every applicable criterion. PSNR is in dB; errors are in
RGBA8 byte units.

| Colour profile | PSNR large / middle / tiny | Large p99.9 cap | Worst supported 4×4 block RMSE cap |
| --- | --- | --- | --- |
| `fast` | 20 / 16 / 13 | 112 | 96 |
| `balanced` | 20 / 16 / 13 | 80 | 80 |
| `quality` | 27 / 23 / 23 | 64 | 48 |

- The percentile cap is skipped below 1,024 supported texels; the block cap
  always applies.
- Tiny `fast` and `balanced` levels also need **combined RGB PSNR ≥16 dB**,
  computed from the mean of the three channel MSEs, never the mean of their dB
  values. This catches correlated RGB damage while admitting error concentrated
  in one channel.
- Alpha keeps PSNR / max-error floors of 30/80 (`fast`), 30/64 (`balanced`) and
  34/32 (`quality`).
- Normal RGB keeps 30/112, plus normalized-length mean/max caps of 0.08/0.20,
  0.05/0.15 and 0.03/0.10 for the three profiles, and angular mean/p99 caps of
  3°/12°.
- Metallic-roughness keeps 30/32 on G/B. Occlusion keeps 30/80 on R (`quality`
  30/8).
- MASK decoded coverage keeps the attainable semantic gap plus 0.02, 0.01 and
  0.005 for the three profiles.

A separate source-sampler check compares decoded colour against the source as
the source sampler would read it. For `fast` and `balanced` it uses the same RGB
PSNR bands, chosen by the sampled level's **area** (width × height, including
padding) rather than its supported-texel count. So a sparsely supported 32×32
level uses the large sampler band even when its leaf gate uses the tiny band.
The joint 16 dB floor applies to decoded colour in the sampler's own tiny band.
Nearest-mip filtering rounds to the selected level; a fractional mip blend uses
the coarser participating level; non-mip filters use level zero. Maximum errors
are 160 (`fast`) and 144 (`balanced`); `quality` keeps 34 dB / 24. Before
encoding, chart correspondence to the source keeps 22/56, 22/32 and 34/24 for
the three profiles; codec error does not weaken it. These errors are in sRGB
byte space after linear-light sampling. Non-MASK alpha and data pages keep their
own sampler floors.

A valid ETC1S decode is not automatically accepted: some smooth photographic
and noisy pages miss these floors and escalate. Percentile and block caps catch
local damage. Black pages, inverted channels and an upsampled coarse checker mip
fail the gate, but PSNR does not prove mip provenance: smooth wrong-mip content
can pass even a 20 dB floor. The
[ETC1S acceptance record](../bench/architecture_audit/etc1s_default/README.md)
gives the calibration fixtures, controls and measurements.

### Escalation

In a lossy profile, a **leaf** page that misses any decoded-image gate at the
profile's encoder setting (per-level channel and normal floors, MASK coverage,
the source-sampler check) is re-encoded one step stronger instead of failing
the run: UASTC level 2, then UASTC level 3. Each step is checked by the same
gates; gates are never loosened. UASTC encodes every 4×4 block independently,
so a step can be rejected without encoding the whole chain when blocks or
coarser levels that already missed also miss when encoded alone. Such a miss is
exact; its message starts `block probe:` or `level probe:`.

If level 3 also misses, the page is delivered as an exact level-0 PNG with the
same sampler, so one page never fails the run. glTF PNG cannot carry authored
mip levels, so on a mip-sampled page the viewer generates them, outside the
decoded guarantee, as for `lossless` pages. The page's islands sit whole on the
8-texel grid with real-source gutters, so a box-filtering viewer reproduces the
authored data averages through level 3; colour and normal mips use the viewer's
own filter.

The report and the archive's `conversion.json` count these pages as
`viewer_mip_fallback_pages` and list every one (`first`, `depth`, `page`,
`slot`) in `viewer_mip_fallbacks`, uncapped. Level-0-sampled PNG pages, which
stay inside the guarantee, are counted as `lossless_fallback_pages`.

Escalation costs size: an ETC1S page re-encoded as UASTC is several times
larger, and a PNG page is usually the largest form (up to 4 bytes per texel).
The ladder depends only on the page, so output is identical for any worker
count. Cancellation is checked before every re-encode step.

### Leaf normals and provenance tables

`lossless` keeps the f32 source normal, after the node transform and
renormalized at capture. `fast`, `balanced` and `quality` store 12-bit
octahedral codes through the `EXT_meshopt_compression` OCTAHEDRAL filter;
viewers decode them to normalized 16-bit `NORMAL` (`KHR_mesh_quantization`).
The angle to the source normal is at most about 0.06° (0.0596° maximum and
0.020° mean over the 73 million leaf corners of a 24-million-triangle scene).
The bit count may change between releases.

The per-triangle provenance tables (`source_primitive`, `source_triangle`) are
losslessly meshopt-compressed in every profile.

### Workers and scratch

`--jobs auto` is memory-aware. A positive `--jobs N` is a **maximum**, also
capped by available cores and each stage's memory plan. The diagnostics report
the requested choice and actual workers for capture and leaf delivery
separately. When available memory cannot be queried, one worker is used. One
worker does not make an item fit: memory or scratch exhaustion returns
`resource_limit`.

`--scratch-dir PATH` (`--scratchDir`) selects the parent for working data.
Without it, capture uses the platform scratch default and leaf and forest
intermediates use the output's parent directory. Final archive staging is always
on the output filesystem beside the destination. Prefer disk-backed scratch for
large sources, especially when the output directory is memory-backed;
memory-backed scratch counts against the [memory budget](#memory-budget).

Capture's external sorts (the assembly's oversize buckets and routed corners,
the cell tree's nodes, and the corner-depth join's candidates and patches) are planned
once against the [memory budget](#memory-budget). The fixed sort configuration,
an 80 MiB run buffer per live sort with fan-in 64, is the floor: capture's
worker plan and `capture_minimum_bytes` are computed with it, so a budget that
admits it is never refused for want of larger runs. Above the floor, runs grow
to the smallest size at which every capture sort has at most `F` initial runs,
so each sort writes its records once and merges them once, in the stream that
feeds the next step. `F` is 64, 128 or 256, whichever admits the most background
run writers. Writers sort and write full runs on their own threads while the
next run fills, at most one fewer than capture's workers, so `--jobs 1` writes
runs on the capturing thread. A budget too small for one pass even at `F = 256`
gets the largest run buffer that fits, without writers. A plan never declares
more scratch than the floor, so no scratch admission refuses a run the floor
would admit. The plan is charged in
capture's declared resident bound (`diagnostics.memory.capture_bound_bytes`)
and reported as `diagnostics.capture.sort`: `run_bytes`, `fan_in`,
`buffer_bytes`, `writers`, `max_runs`, `single_pass` and `limited_by`
(`floor`, `single_pass`, `budget`, or `unknown_memory` and
`memory_backed_scratch`, which keep the floor). It changes resources only:
each sort's output is the stable sort of its input order for every run size,
fan-in and writer count, so the archive does not depend on the plan.

Capture assembles its rank-ordered triangles directly, without sorting
corners or merging triangles:

- **Decode.** Each expanded primitive's used vertices are decoded once (world
  position, source frame, the run's attributes) on the capture workers, each
  task with a copy of the resolved frame. Only a native (GDAL/PROJ) source CRS
  transform decodes on the calling thread, which holds it. They stay in memory while the
  vertex allowance lasts: what the memory budget leaves beside capture's
  declared bound, reported as `diagnostics.capture.assembly.plan`
  (`vertex_allowance_bytes`). Otherwise
  they are written to scratch, block-compressed, and read back through small
  per-worker block caches.
- **Locality route.** A spilled primitive whose triangle chunks mostly touch
  more vertex blocks than a cache holds (fewer than 31 in 32 fit) has its
  corners sorted by vertex instead. They are joined with the decoded vertices
  in order and sorted back to triangle order, two external sorts as before but
  for that primitive only. `routed_primitives` counts them.
- **Buckets.** Triangle keys are counted per depth-7 Morton prefix. Contiguous
  prefix ranges form buckets sized for the sort window, and triangles are
  built in parallel and staged per bucket as compressed runs. A prefix cell
  holding more than one bucket's worth is sorted externally.
- **Sort.** Buckets are sorted in key order, a window of them on the workers,
  and written in order as the retained sequence.

The records and their order are those of the corner sorts and triangle merge
the assembly replaces. Its working sets (vertex allowance, caches, tables,
gathering buffers, sort window and one external sort) are charged in
capture's resident bound and reported as
`diagnostics.memory.capture_assembly_bytes`. Its
scratch is declared at raw size: every primitive spilled and routed, every
record staged.

Capture's preflight scan and payload validation run on the capture workers. The
scan reads each primitive's index buffer into a bitmap of the vertices its
triangles use, then reads the used positions once each in file order, instead
of once per corner in index order. Validation checks every accessor and
primitive in ranges. When any check fails, the sequential pass runs instead,
so an invalid source reports the same first error as before.

Capture's cell tree is built as parallel subtrees: the largest octree cells of
the sorted triangles are split (found by binary search on their Morton keys)
until there are about 16 per worker, each cell's subtree is built on a worker,
and the levels above them are closed in rank order. The nodes are those of one
pass over the triangles, so the archive does not depend on the worker count.
Workers stop at the run's stop request between units of 4,096 triangles.

Each corner's depth (the least leaf depth over every corner at its exact
position, which coarse levels use to keep shared vertices welded) is joined
over the leaves without sorting every corner. A leaf's box holds all its
corners; each leaf also records which of the 16 x 16 x 16 cells of its box hold
one of its corners. A corner whose position lies in no other leaf's box, or
only in cells another leaf leaves empty, is welded only inside its own leaf
and keeps its leaf's depth. Only the remaining corners are sorted by position
to find each position's least depth. Both passes over the leaves run on the capture workers, which stop
at the run's stop request before each leaf. The depths are those of the full
join, so the archive does not change.

The coarse stage's incidence pass reuses those masks, kept from capture with
each leaf's least corner depth (513 bytes per leaf, charged in the stage's fixed
memory). Its items (the canonical points and edges of each leaf's triangles)
are generated by chunks of leaves on `diagnostics.memory.hlod.incidence_jobs`
workers: as many as the capture workers that the stage's memory holds beside
the floor's sorts, at least one. A canonical point lies within half the lattice
step of its leaf's least depth of its source corner (the snapped value is exact
in f32), so only an item that another leaf's box, grown by that reach, and occupied mask
cells can hold is sorted, with every edge that has one face in its leaf. Every
other item belongs to its own leaf alone and is counted where it is made. The
rows, open-edge endpoints and counts are those of sorting every item, so the
archive does not change. Workers stop at the run's stop request before each
leaf; when a chunk fails, the first failing leaf in tree order is reported.

The coarse stage's incidence pass (`hlod_incidence`) plans its item and
open-edge endpoint sorts the same way inside the coarse stage's admission,
before the walk admits any parent job: runs grow toward one pass at the
floor's fan-in, at which no staged scratch declaration exceeds the floor's, and
run writers are added as the stage's memory admits. The row sort, whose stream the walk
reads later, keeps the floor. The item workers are fixed first, the sorts then
planned with them. The planned pass must fit the stage's memory
after its fixed terms; its resident need is reported as
`diagnostics.memory.hlod.incidence_bytes` and the plan as
`diagnostics.memory.hlod.incidence_sort` (whose `max_runs` assumes the worst
case of six items per triangle). The coarse stage's minimum is computed with the
floor and one item worker. Its item wave is charged at the worst case: per
worker one leaf's work and two chunks of kept items (six per triangle of 16,384
plus one leaf, with vector growth) and two stream buffers, about 31 MB at the
default leaf size and buffer, and the holders' boxes and grid (about 380 bytes
per leaf).

Before starting, the run checks for enough free scratch for its largest
declared stage working set: files kept from earlier stages, the HLOD incidence
pass and source index, and each external sort's runs. Sort runs are 8 MiB chunk
files removed as soon as they are read, so a sorted stream and its output share
space. A 10% margin and per-file rounding are added. At scale this comes to
about 0.5 KB per source triangle with every vertex attribute present, or about
0.3 KB with positions and one texture coordinate set; capture stores only the
attributes some selected primitive carries.

The triangle and corner-depth streams capture keeps for the later stages are
stored as LZ4 blocks of at most 64 KiB (a quarter of the stream buffer when that
is smaller); a block that does not shrink is stored as is. The records read back
are the same bytes, so the archive does not depend on it. Declared and preflight
scratch bounds count these files at their uncompressed size; measured scratch
(`scratch_stage_peak_bytes`, `run_scratch_peak_bytes`) is what is on disk. Their
block indexes (9 bytes per block) are charged in capture's resident bound.

The HLOD source index stores the captured f32 positions losslessly in blocks
of 256 triangles. With `n` source triangles and `k = ceil(n/256)` nonempty
blocks, it reserves `77n + 72(2k − 1)` bytes, about 77.6 bytes per triangle
at scale. The bake reports the two files' combined peak length in
`diagnostics.hlod.source_index_stored_bytes` and their raw upper bound in
`diagnostics.hlod.scratch_components["s2-source-index"]`.

The shared borders (`s1b-shared-borders`) are admitted twice under one name. Their
graph is built under a bound from the incidence pass's counts. Once it is built,
that admission is released, and the borders are admitted once more, with free
space preflighted, for everything they hold through the walk:
- the graph as built;
- every depth's vertex maps (24 bytes per vertex per depth);
- the segments and owner references each depth may emit (at most one segment per
  edge or vertex that spans more than one cell at that depth, and its owner run
  in references);
- one level's temporaries, the largest over the levels.

A bake without the space is refused there, before the first level, never during
the walk. `scratch_components["s1b-shared-borders"]` reports the larger of the
two admissions.

The run also reserves output-side space for leaf staging, archive staging and a
replaced destination: three copies of 119 bytes per triangle (a conservative
estimate; measured archives are about 47) plus the encoded image bytes. Once
image dimensions are known, the image part rises to 4 bytes per source texel
for `lossless` PNG pages or 1 byte per texel for KTX2 profiles, each with a 4/3
mip allowance. These are estimates, not bounds. Output demands are added to the
scratch figure when they share a filesystem, by device id. Btrfs subvolumes of
one pool report different ids, so their demands are checked separately against
the same free space.

Each capture stage rechecks free space for its own working set on entry and
fails if its measured peak exceeds its declared bound; the diagnostics report
both (`scratch_stage_bytes`, `scratch_stage_peak_bytes`). The HLOD incidence
pass is measured the same way
(`leaf_delivery.hlod_incidence_scratch_peak_bytes`). The whole-run spill peak
(`run_scratch_peak_bytes`) must stay within `run_scratch_bound_bytes`: the
largest of capture's up-front need, the leaf stage's image-store bound
(`leaf_delivery.image_scratch_bound_bytes`) and the HLOD stage's own bound
(`diagnostics.hlod.stage_scratch_bound_bytes`), whose phases are each declared
and admitted as they start. Isolated triangles reach the incidence pass's worst
case of six interface items per triangle without a refusal. The coarse stage's
own scratch is admitted through its memory leases
(`diagnostics.hlod.scratch_components`). Capture scratch figures cover capture
files only; leaf and forest intermediates and the final archive are outside
them.

Source textures are decoded once per stage for each image and sampling class
(HLOD: colour or data chain; leaves: the source image and, when a density step
needs one, a reduced chain per class), never again under cache pressure.
The coarse stage decodes one source image at a time. Its decode working set (about
16 bytes per texel of the largest image, its encoded bytes and the chain built from
it) is reserved once for the stage as `diagnostics.memory.hlod.decode_bytes`, not in
every parent job, so coarse jobs run side by side within smaller budgets.
Decoded images stay resident while they fit the stage's image cache. The rest
spill to scratch as 128×128 texel tiles, one file per chain, read through a
bounded tile cache with a bounded set of open files. The spill is admitted
before it is written and reported as `leaf_delivery.image_scratch_bound_bytes`,
`image_scratch_peak_bytes`, `image_scratch_bytes` and
`hlod.image_cache.scratchBytes`. `leaf_delivery.source_decode_count` counts
leaf source decodes. On memory-backed scratch, spilled tiles are charged to
memory only when the planned cache cannot hold every source image. Leaf density
chains never spill there; they are rebuilt from the decoded source when they do
not fit.

Leaf pages read their texels from a crop store cut before any leaf is built.
The leaf stage plans every leaf's crops at its planned density, then decodes
each source image once and cuts all of its crops (from a reduced chain for
density-stepped leaves) into one scratch file, each crop a vertical-predictor
residual in an LZ4 block. Images are cut in parallel in fixed batches within the
page gate's memory, so neither the output nor the memory peak depends on the
worker count. The store's index (160 bytes per crop) is held through delivery
and its raw crop bytes are admitted as scratch beside the image store's bound. A
page the store covers takes no source decode in its memory lease. The store is
optional: when its index does not fit beside one leaf job, its largest image cut
does not fit the page gate, scratch is memory-backed, its raw crops do not fit
the scratch volume, or the run has no memory figure (no budget and no detected
headroom), the stage runs without it and pages decode their sources. While a
batch of images is cut, `leaf_crop_store` keeps its 250 ms heartbeat, and an
image that fails stops the rest of its batch.
MASK base colour pages and pages that repeat whole source periods always read
decoded sources. Archives are byte-identical with and without the store.
`leaf_delivery.crop_store` reports `crops`, `images`, `raw_bytes`,
`written_bytes`, `memory_bytes`, `memory_peak_bytes`, `index_bytes`,
`plan_seconds`, `build_seconds` and `misses` (pages the store could not serve,
which then decode their sources); it is `null` when the stage ran without it.

The same pass cuts the coarse stage's sparse source chains. A coarse texel
samples the nearest point of a source triangle, whose texture coordinates lie
inside that triangle's UV hull. For every source triangle and every texture its
material binds, the plan marks the 64×64 tiles of the coarse chain (the source
and each halving down to 1×1) that a bilinear sample anywhere in the hull can
read at any level, under the binding's wrap modes and with a rounding margin.
The pass builds each image's chain once from its decode and writes the marked
tiles to a second scratch log in the same block format, which lives until the
coarse stage ends. The coarse stage then samples those tiles with its usual
arithmetic, through one small tile cache per job, and decodes no source image:
its plan reserves the chains' index (`diagnostics.memory.hlod.sparse_index_bytes`)
instead of a decode slot and an image cache, so its minimum budget falls and
more coarse jobs fit. A sample outside the marked tiles is an internal error,
not a fallback. The sparse chains are optional with the store: they are not cut
when the coarse stage's plan with them is refused (it then plans as before).
`leaf_delivery.crop_store` adds `coarse_chains`, `coarse_tiles` (stored),
`coarse_chain_tiles` (all tiles of those chains), `coarse_raw_bytes`,
`coarse_written_bytes` and `coarse_index_bytes`; `diagnostics.hlod` reports
`sparse_tile_decodes`.

A free-space check is not a reservation against other writers. Working files
are removed on success and failure. A cleanup failure reports the paths
involved and does not replace the original error.

The internal diagnostic audit (`RT_HLOD_AUDIT_DIR`) reserves at most 64 MiB on
a memory-backed destination, counted in both the memory plan and its write
budget. Exceeding it refuses the run with `resource_limit`; it never truncates
the audit or skips work. On ordinary disk the audit checks free space as the
file grows.

### Size limits

There is no total source-byte or triangle-count refusal. JSON, hierarchy,
per-item and format limits still apply. A `.3tz` holds at most 178,956,970
members, including the root document, reports and index; more is
`unsupported`. Per-tile budgets come from the profile. `mesh` has no
`--leaf-triangles`, coarse-tile triangle or error option, explicit or
full-detail selector, texture-format option, external encoder fallback or
compression bypass.

### Memory budget

One declared ceiling governs the whole run, with the same rule on every surface:

| Surface | Spelling |
| --- | --- |
| CLI | `--memory-budget BYTES` (`--memoryBudget`) |
| Python | `mesh_to_tileset(..., memory_budget_bytes=None)` |
| Rust | `TilerRequest::with_memory_budget(bytes)` |

- **Values.** A positive integer number of bytes. The CLI also accepts the
  binary suffixes `B`, `KiB`, `MiB`, `GiB` and `TiB` (`2GiB`); Python takes an
  `int` and Rust a `u64`. Zero, signs, fractions, exponents, decimal-unit
  (`GB`) or lowercase suffixes, booleans (Python: `TypeError`) and values above
  2⁶⁴−1 are `invalid_request`. They are refused before any source, output or
  offset file is touched. A CLI usage error exits 2 with
  `error.code="usage"`, like `--jobs`.
- **Default.** The lesser of **4 GiB** and half the detected host or cgroup
  headroom; 2 GiB when headroom cannot be detected. An explicit budget is a
  ceiling that is never silently raised: every stage plans against the lesser
  of the budget and the detected headroom.
- **What it covers.** Capture, the leaf stage and the coarse stage admit their
  work against it before allocating: source and JSON metadata, sort buffers
  (capture grows its sort runs and run writers into the budget it is given; see
  [workers and scratch](#workers-and-scratch)),
  interface incidence, child tiles held for their parents and the active
  parents, decoded source images, chart/page/codec workspace, memory-backed
  capture scratch and the archive stage's resident buffers
  (`archive_minimum_bytes`). A source without images reserves no texture,
  chart, mip or codec workspace.
- **Source images.** Each decode of a source image is charged at the image's
  actual encoded length, which decoding holds whole, plus the decoder's working
  memory (at most 8 bytes per texel) and the decoded RGBA8 copy. There is no
  fixed encoded-size allowance. Before it writes any scratch, capture reads each
  image's header (PNG `IHDR`, or the first JPEG frame header after skipping
  earlier segments, holding at most 64 KiB at a time) and checks the largest
  decode charge against what its own resident bound leaves for decoding. Each decode is checked again against the
  decoder's own header, which must declare the same dimensions. An image the
  budget cannot hold is a `resource_limit` refusal; over 1 GiB encoded or
  16,384 px per edge is `unsupported` whatever the budget. For example, an
  8192² PNG of 110 MB built under a 4 GiB budget with a peak resident set of
  about 0.83 GiB; the reported `minimum_bytes` of that run was 3.6 GiB, mostly
  the leaf stage's page workspace for the full-size image.
- **Memory-backed storage.** Files on memory-backed (tmpfs) storage are charged
  too. Capture scratch there is charged at its declared need. After capture,
  each other location on tmpfs is charged one copy of the output-side
  reservation (see [scratch](#workers-and-scratch)) plus 32 MiB for manifests,
  documents and archive scratch. These locations are the private work directory
  (leaf and coarse payloads, forest staging and archive scratch) and the archive
  staged beside the output. Later stages plan against the budget less that
  charge.
- **Writes to tmpfs.** Every write into charged storage is admitted before it
  lands, in whole allocation units plus 1 KiB per file, link or directory. The
  allocation unit is the transparent huge page, usually 2 MiB, on a tmpfs whose
  `huge=` option is `always` or `within_size`, or when huge pages are forced
  globally, because one written byte can take a whole huge page there. The
  archive's index, central directory and end records are admitted together, at
  their exact size. A write that would exceed the charge is a `resource_limit`
  refusal (`use a disk-backed scratch directory` or `stage the output on disk`),
  so tmpfs never holds more than was charged. The estimate is generous for
  textured sources and tighter for untextured ones (about 1.4× a measured
  untextured 0.79M-triangle crop), so disk remains the better place for large
  outputs.
- **Overlay filesystems.** An overlay is classified by its writable upper layer,
  read from `/proc/self/mountinfo` by the path's `statx` mount ID. Kernels older
  than 5.8 fall back to mount-table order, reported as `mount_by_prefix`.
- **Containers.** Inside most containers the root filesystem is an overlay whose
  writable layer lives outside the container, so its kind cannot be resolved.
  It is charged as memory-backed to fail safe, reported as
  `memory_backed_assumed` and explained in `memory_backed_storage.note`. If it
  is on disk, put the output and `--scratch-dir` on a mounted volume (a bind or
  named volume is detected as disk), or set `RUSTY_TILES_STORAGE_DISK=1` to
  declare unresolvable storage disk-backed. It is then reported as
  `disk_declared` and not charged. The variable never reclassifies storage
  detected as tmpfs or ramfs; values other than `1` or `0` are refused.
- **Pressure never changes output.** It serializes work (`--jobs` stays a
  maximum under the same budget). Work that cannot fit even alone is a
  `resource_limit` refusal naming the stage and the bytes it needs, before that
  stage allocates and before anything is published.
- **One declared exception.** The leaf stage may be unable to fit its largest
  leaf page beside its largest leaf closure in the declared budget (the explicit
  one, otherwise the 4 GiB default ceiling) less everything else charged to it
  (memory-backed scratch, work and archive storage, metadata and the decoded
  source cache floor). Leaves whose pages do not fit then take the next texture
  density step instead of refusing the run; the report counts them in
  `memory_reduced_leaves`. Output therefore depends on the request and on
  whether scratch, work directory or output staging is memory-backed, not on
  detected headroom. Under tight detected headroom the default budget resolves
  below 4 GiB (half the headroom), but density planning does not follow it: such
  a run can still refuse where an explicit, smaller `--memory-budget` steps the
  density and succeeds. Archives are identical for every budget that admits the
  run without a density step.
- **Reporting.** `diagnostics.memory` holds the `budget` (`requested_bytes`,
  `resolved_bytes`, `source`: `explicit`, `default_ceiling`, `default_headroom`
  or `default_undetected`, and the detected headroom); the least budget that
  admits each stage (`minimum_bytes`, `capture_minimum_bytes`,
  `leaf_minimum_bytes`, `archive_minimum_bytes`); the coarse stage's plan
  (`hlod`); and the memory-backed storage charges with what was measured
  against them (`memory_backed_storage`, summed in
  `budget.memory_backed_storage_bytes`). `diagnostics.hlod.lease_peak_bytes` is
  the coarse stage's highest simultaneous lease. The minima include charged
  request facts such as the lengths of the input, output and scratch paths, and
  headroom is a host observation, so the same conversion reports slightly
  different minima from differently named paths (a few hundred bytes to about
  130 kB on a 0.79M-triangle crop). The archive does not depend on this
  accounting.
- **What it is not.** It is an admission and planning ceiling, not an
  operating-system limit or a peak-RSS guarantee.

### Primitives, atlases and editability

Each tile publishes as few glTF primitives as glTF allows. Source primitives
share one node, mesh, primitive, material and texture page set when their
materials belong to one class and they carry the same vertex attributes. A
material class means equal factors, `alphaMode`, MASK `alphaCutoff`,
`doubleSided`, the same bound slots with equal normal scale and occlusion
strength, and equal source min/mag filters. An omitted value equals its glTF
default; texture identity and wrap modes do not count. A leaf's merged
positions are rebased onto one shared quantization offset without being
quantized again, so every decoded vertex is bit-identical to a per-primitive
encoding.

Primitives split only where those properties differ, where a mipmapped source
sampler keeps a dedicated leaf page in a lossy profile, where repeated UVs keep
a [period page](#leaf-atlases) of their own, or where a class overflows one
page. Every leaf triangle keeps its `source_primitive` and `source_triangle`
feature IDs; a coarse triangle carries one representative `source_primitive` ID
([identity](#identity-annotation-and-editability)). Each tile has one property
table per feature-ID set. Feature IDs are exact per-face vertex attributes, so
no ID textures are baked.

Leaves are exact in vertex space: every triangle keeps its source provenance.
They are also exact in texture space when no two triangles' decoded UVs share
interior area on a page, so each texel has one owner; the tiler checks this
after atlasing. Overlapping, mirrored or repeated source UVs make a leaf
`shared`, editable in vertex space only; such a leaf is never refused.

Feature-ID attributes are UNSIGNED_BYTE, UNSIGNED_SHORT or FLOAT. rusty-tiles
does not write UNSIGNED_INT vertex attributes, which glTF advises against.
FLOAT holds every integer only up to 2^24; a larger ID is `unsupported` rather
than rounded.

## Python

```python
from pathlib import Path
import rusty_tiles

result = rusty_tiles.mesh_to_tileset(
    Path("local.glb"), Path("placed.3tz"),
    profile="balanced", jobs=None, scratch_dir=None, memory_budget_bytes=None,
    report_path=None,
    anchor=(153.02, -27.47, 25.0),
    orientation_xyzw=(0.0, 0.0, 0.0, 1.0),
    scene_offset=(10.0, 2.0, -5.0),
    force=False, callback=None,
)
projected = rusty_tiles.mesh_to_tileset(
    Path("site.glb"), Path("site.3tz"),
    source_crs="EPSG:3857", source_offset_file=Path("site_offset.txt"),
)
print(result.report["triangles"], result.diagnostics["leaf_delivery"]["jobs"])
```

`mesh_to_tileset(input, output, *, profile="balanced", coarse_mode="ideal", jobs=None,
scratch_dir=None, memory_budget_bytes=None, report_path=None, anchor=None,
orientation_xyzw=None,
scene_offset=None, source_crs=None, source_axes=None, source_offset=None,
source_offset_file=None, height_offset=None, bbox=None, polygon=None,
weld_epsilon=None, join_primitives=None, force=False, callback=None)` accepts `str` or `os.PathLike` paths. The keywords
follow the CLI's rules:

- `source_crs=None` or `"local"` keeps local input. `source_axes` is `"y-up"`
  (the default with a CRS) or `"xyz"`, `source_offset` a two- or three-number
  sequence, `source_offset_file` a path, and `height_offset` defaults to 0.
- `bbox=(minx, miny, maxx, maxy)` or `polygon=path` bakes
  [part of the source](#bake-part-of-the-source); the callback receives the
  `capture_select` step like any other.
- `weld_epsilon` (metres) and `join_primitives="same-material"`
  [weld the source](#weld-the-source) as `--weld-epsilon` and
  `--join-primitives` do; `report["weld"]` states the result and the callback
  receives the `capture_weld` step. `inspect_mesh` takes them too.
- `coarse_mode` is `"ideal"` (the default) or `"quick"`, as `--coarseMode`
  selects how [coarse tiles](#coarse-levels-hlod) are built; any other value
  raises `InvalidRequestError` before any output.
- `jobs=None` means auto; a positive integer is a maximum. Booleans and
  non-integer worker counts are rejected.
- `memory_budget_bytes` is the [memory budget](#memory-budget): a positive
  `int` (not a `bool`), checked before any file is read; `None` takes the
  default.
- `report_path` writes the [run report](#run-report), as `--report-path` does.
- Unknown keywords raise `TypeError`.

Python calls the same core operation without launching the CLI or an encoder,
and releases the GIL during native work.

The frozen `TilerResult` has the resolved absolute `output: pathlib.Path`,
`archive=True`, `report` and `diagnostics` dictionaries, and
`cleanup_diagnostics`. Frozen attributes do not make the dictionaries deeply
immutable. Paths are resolved before callbacks run, so a callback that changes
the current directory cannot redirect the output. Callbacks run before
installation and can fail the run; the winning callback exception is re-raised
as the original Python exception. Python errors raised after installation, while
building the result or from unrelated asynchronous sources, are outside the
installation guarantee.

### Decoded tile views

Viewers that read neither `EXT_meshopt_compression` nor `KHR_texture_basisu`
can show a tile through the Python view functions. Blender 5.2's bundled glTF
importer is one: it has no KTX2 support, and it fails on the explicit
`"filter": "NONE"` that meshopt views in archives from 0.4.0 and earlier carry
(later archives omit it, #370).

- `rusty_tiles.list_tiles(archive)` lists each content URI with its depth,
  `leaf` or `coarse` role, geometric error and accumulated transform.
- `rusty_tiles.decode_tile(archive, uri)` returns a plain glTF 2.0 GLB: meshopt
  views decoded, KTX2 pages transcoded to PNG at level 0. Samplers, materials,
  quantized accessors, feature IDs and property tables are kept.
- `rusty_tiles.decode_tile(archive, uri, format="arrays")` returns NumPy arrays
  per primitive, RGBA pages and property tables.

`archive` is a `.3tz` or an unpacked tileset directory. Positions are in the
Z-up tile frame. Only the root carries a transform, so every tile shares the
local frame described in [How source positions are mapped](#how-source-positions-are-mapped)
or [rigid placement](#source-and-placement), and `transform` maps it to ECEF.
A decoded tile is a view for display and inspection, not a reversible round
trip: an edited view cannot be re-encoded or published back. See the
[Python reference](../bindings/python/README.md#decoded-tile-views).

## Reports and errors

`--json` writes one stdout object with `ok`, resolved `output`, `tilerReport`,
`diagnostics` and `cleanupDiagnostics`. `counts` and `conversionReport` locate
the same archive-resident `conversion.json`. The versioned `tilerReport` uses
snake_case and equals Python's `result.report` and the published report.

The report includes:

- profile, source and resource counts, leaf/triangle/GLB counts and maximum
  leaf geometry error, hierarchy/implicit/document counts, depth and
  packed/synthetic leaf counts, member limits, separate root and tileset
  errors, and normalized placement;
- `escalated_pages` (`uastc_level2` and `uastc_level3` counts, by the step that
  delivered the page), `lossless_fallback_pages`, and
  `viewer_mip_fallback_pages` with its uncapped list `viewer_mip_fallbacks`
  ([escalation](#escalation));
- `escalation_diagnostics`: the first 32 escalated pages in leaf order, each
  with its `leaf`, `first` source triangle rank and `depth`, `page`, `slot`,
  `sources` (`image`, `material`), delivering `step`, and every gate it missed
  on the way (`misses`: `step`, `mip` or null for the all-level sampler check,
  `gate`). `escalation_diagnostics_omitted` counts escalated pages beyond that
  list;
- `texel_ownership` for texture-space editability: `unique_leaves`,
  `shared_leaves`, the `shared_triangles` of shared leaves, `unique_proxies`
  (every coarse tile, since coarse charts never overlap; the name is
  historical), and `shared`. That list holds the first 64 shared leaves
  (`leaf`, `first`, `depth`, `texel_ownership: "shared"`, `triangles`);
  `shared_omitted` counts the rest. Every leaf not listed or omitted is
  `unique`. Ownership is all-or-nothing per leaf: one pair of overlapping
  footprints marks the whole leaf `shared`, so compare `shared_triangles` (and
  a leaf row's `sharedTriangles`) with the leaf's `triangles` to see how much
  is affected;
- `source_coordinates` (`local-gltf` or `source-crs`) and `coordinates`
  (`local-gltf` or `wgs84-ecef`). A source CRS adds `source_crs` (definition,
  axes, source offset, height offset, `portable` or `native` operation, the
  chosen origin, `jacobian_lattice_cells` and `jacobian_exact_cells`) and
  reports its ENU frame as a `wgs84` placement at that origin;
- `subset` for a [subset bake](#bake-part-of-the-source): the region, the kept
  and source triangle counts and the kept extent;
- `root_transform`: null for local output, whose root has no transform, or the
  exact column-major matrix for placed output.

Runtime diagnostics stay **outside the archive**, so worker and scratch choices
do not change its bytes. They include `requested_jobs`, `capture`,
`leaf_delivery`, `archive_bytes`, `peak_held_records`, `phase_seconds`, the
`memory` budget and stage plan ([memory budget](#memory-budget)), the coarse
stage's `hlod` facts (tiles, workers, CPU seconds, lease peak,
`error_measurement`, the per-depth appearance summary: page texels, covered
texels, cap hits and the requested and achieved spacing, and
`walk_utilisation`, below) and, when asked for, `stage_timing`. `memory` and
`hlod` are present in every result.

- `phase_seconds` holds the wall seconds of `capture`, `leaf_build`,
  `hlod_incidence`, `hlod_geometry` and `archive`. `phase_cpu_seconds` holds
  the process CPU seconds of the same phases (all workers, including admission
  work between phases; null where process CPU is unavailable).
- `leaf_delivery.timing` is the leaf stage's timing: process-wide counters over
  this job's leaf-stage interval, so a concurrent job in the same process adds
  to them. It holds summed per-thread seconds, CPU seconds and calls per step
  (`source_reconstruct`, `source_decode`, `density_mips`, `basis_encode`,
  `codec_verify`, `glb_write`, `member_write`, ...) and texel counters.
- `stage_timing` is the same document over the whole run (schema
  `rusty_tiles_stage_timing_v1`), the coarse stage's `lod` step included. It is
  present only when asked for: the CLI asks when
  `RUSTY_TILES_STAGE_TIMING=<file>` is set, and after a successful run writes it
  to that file, with the leaf stage's share under `run.leafStageTiming`
  (Rust: `TilerRequest::with_stage_timing`).
- `hlod.walk_utilisation` measures how the coarse walk used its workers, by
  cell depth: `workers`, `wall_seconds` (the walk's worker pool), and summed
  `busy_worker_seconds` (cells building) and `idle_worker_seconds`
  (`workers × wall_seconds` minus busy). `by_depth` has one entry per depth
  that built a cell, root first: `cells`, `busy_worker_seconds`,
  `wall_seconds` (first of its cells starting to the last finishing),
  `slowest_cell_seconds` and `slowest_cell_share` (the slowest cell's share of
  that wall time), and `idle_worker_seconds`. A parent starts as soon as its
  children are built, so depths overlap; idle time is charged to the coarsest
  depth building at that moment (the work the idle workers wait behind), and
  idle time with no cell building, the walk's own serial work, is
  `serial_idle_worker_seconds`. The depths' idle times and the serial idle
  time add up to `idle_worker_seconds`.
- Stage objects describe worker admission and owned memory and scratch. Their
  accounting is declared, not a measured RSS guarantee. Absolute scratch paths
  and resource observations are diagnostics, not profile constants.

`--progress json` writes NDJSON work events to stderr with named phases and
their totals: `conversion`, `capture` (the source's triangles), then inside the
leaf stage `leaf_build` (leaves), `hlod_incidence` (retained triangles) and
`hlod_geometry` (coarse cells) for the coarse stage, then `leaf_payloads`,
`archive` (leaf and coarse tiles) and `ready_to_publish`. Every mesh phase
reports a total; a stage that only knows its end reports `0`, then its total. Each finished phase also
logs its wall seconds and the run's elapsed seconds as a `log` event. Inside
`capture`, each step is a phase whose total is known when it starts:
`capture_scan` (triangles), for a [subset](#bake-part-of-the-source)
`capture_select` (triangles tested, then every POSITION element of each
expanded primitive marked or mapped), `capture_validate` (one unit), for a
[weld](#weld-the-source) `capture_weld` (every POSITION element of each expanded
primitive decoded and listed, then every used vertex swept) and, after
`capture_sequence`, `capture_weld_check` (two units per captured triangle),
`capture_corners`
(vertices decoded, counting every POSITION element of each expanded
primitive), `capture_positions` (triangles keyed for the bucket histogram),
`capture_triangles` (triangles built and staged in their buckets),
`capture_sequence` (triangles sorted and written in rank order), `capture_images` (two
units per image), `capture_tree` (triangles), `capture_corner_depths` (three
units per triangle: leaf masks, candidates, depths written) and `capture_leaf_plans` (leaves). Each step reports `0`
and its total; all but `capture_validate`, `capture_tree` and
`capture_leaf_plans` also report counts between. An intermediate sort merge pass, which a budget
too small for one pass needs (or a bucket over the in-memory sort size), is
reported as `capture_merge` (records
rewritten, counted on across passes so the count never goes back), after which
the interrupted step resumes. While capture runs, the
current step's latest count is repeated at least every 250 ms. These events are
capture's cancellation checkpoints, also for a Python callback, so a cancel or
callback exception lands within about a second, as in the leaf stage. The coarse
stage's `hlod_incidence` phase reports its steps the same way:
`hlod_incidence_items` (triangles read into their leaves' interface items),
`hlod_incidence_reduce` (the sorted items, merged into shared rows) and `hlod_incidence_ends`
(two units per open-edge endpoint), with `hlod_incidence_merge` for an
intermediate merge pass. The shared-border contracts built next report
`hlod_borders_rows` (incidence rows stored and sorted), `hlod_borders_graph`
(the sorted rows reduced to the border graph), `hlod_borders_faces` (retained
triangles read for face retention), `hlod_borders_levels` (one unit per tree
depth) and `hlod_borders_publish` (tree nodes), with `hlod_borders_merge` for an
intermediate merge pass of the row sort. Before `leaf_build`, a run with source images on
disk-backed scratch reports `leaf_crop_plan` (leaves re-projected for their
crops) and, when it builds the crop store, `leaf_crop_store` (source images
cut), the same way. Required
events finish before publication; a successful result means the archive is
installed. A cleanup problem after installation is still success, with cleanup
diagnostics.

### Run report

`--report-path FILE` (Python `report_path=`) writes a JSON summary of the run
to `FILE` while it runs. Long runs can be followed without waiting for the
`--json` result, and a stopped run still leaves a valid report of the stages
that finished. The report is never part of the archive, and the archive is
byte-identical with or without it. No report is written unless asked for.

The file is first written once the request is accepted, before the source is
read; a path that cannot be written (a missing directory, say) refuses the run
as `io`, and one naming the source, the output or a directory as
`invalid_request`. It is then rewritten after every stage. Each write replaces
the whole file atomically: a synced temporary file beside it
(`.rusty-tiles-report-*.tmp`) is renamed over it, and on Unix the directory is
synced. A reader sees a complete document at any moment. A process killed
outright, or a power loss, in the middle of a write can leave that temporary
file behind; it is safe to delete. A replaced report keeps its permission bits;
a new one gets the usual mode for new files (on Unix, 0666 less the umask).

While another program holds the report open without allowing it to be
replaced (common on Windows: editors, file previews, virus scanners), the
rename is retried for about 0.4 s. If it is still refused, the report is
**stale**: it still holds the previous document. Every such write, the first
one included, is reported as a `warning` event (`code` `run_report`) saying the
report is stale, and the run goes on; the next stage tries again. A report
that cannot be written at all (an unwritable directory) still refuses the run
before the source is read. If the final `failed` document cannot be written,
the run's error carries that as a secondary diagnostic, which the CLI also
prints on stderr, so a failed run is not left looking `running` unnoticed.

Version 1 of the document holds:

| Field | Meaning |
| --- | --- |
| `schema` | `rusty_tiles_mesh_run_report` |
| `schema_version` | `1`. Fields may be added within a version; a field that changes meaning or is removed changes it. |
| `status` | `running`, then `succeeded` or `failed` |
| `input`, `output` | The source as given and the resolved output path |
| `elapsed_seconds` | Run seconds when this document was written |
| `stages` | One entry per finished stage, in order: `stage` (`capture`, `leaf_build`, `hlod_incidence`, `hlod_geometry`, `archive`; the coarse stages are absent when the tree has no coarse cells), `wall_seconds`, `cpu_seconds` (process CPU since the previous stage, all workers; null where unavailable), `run_elapsed_seconds` and `facts` |
| `error` | With `failed`: `kind` (the error codes below, `cancelled` for an interrupt) and `message` |
| `tilerReport`, `diagnostics` | With `succeeded`: the `--json` result's `tilerReport` and `diagnostics`, under the same keys |

Each stage's `facts`:

- `capture`: `triangles`, `jobs`, `scratch_need_bytes`,
  `scratch_logical_need_bytes`, `scratch_logical_peak_bytes`,
  `scratch_stage_peak_bytes` (by capture stage) and `scratch_memory_backed`;
- `leaf_build`: `leaves`, `triangles`, `glb_bytes`, `jobs`,
  `image_scratch_peak_bytes` and `image_scratch_bound_bytes`,
  `page_gate_peak_bytes`, `cache_peak_resident_bytes` and `timing` (as
  `leaf_delivery.timing`);
- `hlod_incidence`: `triangles`, `items`, `rows`, `scratch_peak_bytes`,
  `scratch_bound_bytes` and `scratch` (its declared phases);
- `hlod_geometry`: `tiles`, `jobs`, `omitted_proxies`, `omitted_by_depth`,
  `last_resort_tiles`, `last_resort_stages` (stage 1: P1's second pass or N1;
  2: N2; 3: N3), `last_resort_records` (as in the diagnostics: every tile a
  retry published), `fold_faces`,
  `scratch_peak_bytes` and `scratch_bound_bytes` (the coarse stage's),
  `lease_peak_bytes` and `walk_utilisation` (as in the diagnostics), and with
  `--coarseMode quick`, `quick` ([quick coarse tiles](#quick-coarse-tiles));
- `archive`: `tiles`, `archive_bytes`, `peak_held_records`,
  `run_scratch_peak_bytes` and `run_scratch_bound_bytes`.

`succeeded` is written as the archive is handed to installation; if
installation then fails, the report is rewritten as `failed`. A run stopped
with SIGINT or SIGTERM is cancelled and ends as `failed` with `kind`
`cancelled`; a process killed outright keeps its last stage's document, with
`status` `running` (and possibly a leftover temporary file, above).

| Core failure | CLI exit / JSON code | Python exception |
| --- | --- | --- |
| Invalid request | 2 / `invalid_request` | `InvalidRequestError` |
| Malformed or changed source | 3 / `invalid_input` | `DataError` |
| Unsupported semantics/domain/container size | 2 / `unsupported` | `UnsupportedError` |
| Resource refusal | 1 / `resource_limit` | `ResourceLimitError` |
| I/O | 1 / `io` | `TilesIOError` |
| Existing output | 5 / `output_conflict` | `OutputExistsError` |
| Cancellation | 1 / `cancelled` | `CancelledError` |
| Required observer failure | 1 / `observer_failure` | `ObserverError` or original winning callback exception |
| Internal invariant failure | 1 / `invalid_state` | `TilesError` |

CLI parser and usage errors happen before the core; with `--json` they exit 2
with `error.code="usage"`. Core errors carry their domain `kind`, secondary
diagnostics and retained paths. Request, placement and output options are
validated before the source is read; later failures report their original
cause, and cleanup never replaces it. `doctor --command mesh` checks build
capability without writing anything; it does not approve a particular source,
resource plan, filesystem or viewer.

## Known Cesium colour limitation

CesiumJS 1.146.0 uploads KTX2 sRGB colour textures as linear (UNORM) formats on
the ASTC, BC7, ETC2 and uncompressed paths, so filtering happens on encoded
values. In the tested Chromium WebGL2 setup with an NVIDIA RTX 4080 SUPER,
high-contrast base-colour and emissive textures filtered incorrectly despite
correct authored sRGB mip levels and transfer metadata. This can change their
appearance, especially between texels or mip levels. The worst errors measured
on high-contrast test textures were 72/255 (base colour) and 61/255 (emissive).
Linear data textures (metallic-roughness, occlusion, normal) were unaffected
apart from codec error. This was measured on one setup; it is not a claim about
all devices or other viewers.

The tiler keeps its class-correct textures and adds no viewer-specific colour
correction. Do not edit the pages to compensate. In the same probe, uploading
the KTX2 payload with a matching sRGB format removed the error; that is a
loader change, and no CesiumJS release or setting that does it has been tested.
If colour accuracy matters, check the result in your own viewer.

### Colour space and lighting in CesiumJS

Base colour and emissive pages of leaves and coarse tiles are sRGB-encoded.
Lossy profiles carry the sRGB transfer in the KTX2 container; coarse pages are
sampled in linear light and re-encoded to sRGB when baked. Metallic-roughness,
occlusion and normal pages are linear data.

Whether a tile is lit depends on its vertex attributes; the tiler has no
lighting or colour-space option. A source without NORMAL (typical of
photogrammetry exports) gives leaves with POSITION and TEXCOORD_0 only, which
CesiumJS 1.146 draws unlit, showing the texture colour as sampled. Coarse tiles
publish NORMAL only where the source has normals, so leaves and coarse tiles of
one source shade the same way, without the seams and tint step a lit coarse
tile beside unlit leaves would show. A source with normals is lit for leaves
and coarse tiles alike, so its apparent brightness follows Cesium's lighting.

Verified: the worst-case filtering errors above, from shader samples of KTX2
pages; the lit-versus-unlit mismatch and its removal, by a visual check (not a
pixel measurement) on one 0.79M-triangle photogrammetry crop in CesiumJS 1.146;
and the coarse tiles' attribute set against the leaves, which the tests pin.

Not verified: how much of the filtering error shows on the unlit path compared
with the lit one; other CesiumJS versions, GPUs, browsers and viewers; whether
PNG pages (`lossless` profile) avoid the error; and any lighting setting that
hides a tint step on a source with normals.

## Migration from older mesh converters

`mesh` replaces `mesh-to-3tz` (alias `meshTo3tz`) and `mesh-local-to-3tz`. The
old command names are now unknown subcommands (exit 2). Their output cannot be
reproduced; re-run `mesh` on the source.

- **Source CRS.** `--source-crs epsg:3857 --source-offset E N A` becomes
  `--source-crs EPSG:3857 --source-offset E N A`, with the default `y-up` axes
  and zero height offset. `--source-offset-file` accepts only the strict
  `E:`/`N:`/`A:` format. Automatic detection (`auto`) and the `geographic` and
  Web Mercator keywords are gone: name the CRS, for example `EPSG:4326`.
- **Placement.** Euler placement (`--cartographic-position-degrees`,
  `--rotation-degrees`) has no direct replacement: use `--anchor` and
  `--orientation-xyzw`.
- **Tile and texture options.** Triangle, byte and error limits, atlas sizes,
  texel density, `--explicit`, `--node-features`, `--no-meshopt` and texture
  output selectors (`--texture-format`, `--basisu`, Python `texture_format`)
  have no one-to-one replacement: choose a [profile](#profiles-and-resources).
  JPEG sources are still read; JPEG and WebP output are no longer written.
- **Identity.** Primitive and triangle source identities are always carried for
  leaf picking. Leaf-local table row IDs are not global business IDs.
- **Explicit output.** There is no explicit output mode. The implicit forest may
  still contain an explicit skeleton and link documents.

`glb-to-3tz` / `glb_to_3tz` and `createTilesetJson` / `model_to_manifest`
remain the separate exact-byte packaging and sibling-manifest commands.
