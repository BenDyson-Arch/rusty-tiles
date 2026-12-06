//! Coarse tile GLB: one node and glTF primitive per material group, indexed triangles whose
//! bit-identical corners are welded (one `source_primitive` feature ID per triangle at all
//! three corners, D4, so corners split where IDs differ), smooth
//! normals when the source carries them, and the S3 appearance: fresh-chart TEXCOORD_0 and
//! embedded pages for textured classes (tangents with a baked normal map), per-vertex
//! COLOR_0 or flat class factors otherwise; meshopt compression. Positions keep every
//! outer-interface vertex at its leaf-canonical decode. The bytes are decoded again and
//! checked before they are published (D1).
use super::{
    appearance::Appearance,
    store::{SourcePrimitive, TileGeometry},
};
use crate::{
    glb::{self, MeshoptStream},
    mesh_large::{
        batching::material_key,
        leaves::geometry::{CoarsePositions, PositionStorage},
        records::Bounds,
    },
    JobError, JobErrorKind,
};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

fn invalid(message: impl Into<String>) -> JobError {
    JobError::new(JobErrorKind::InvalidState, message.into())
}

/// Test controls: defects the pre-publication check or the independent census must catch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Mutation {
    #[default]
    None,
    /// Drop one face holding a required segment, with the pre-publication check on.
    DropSegment,
    /// Corrupt the expected measurement position while leaving published bytes intact.
    WrongMeasuredPosition,
    /// Move one locked vertex by one code/ulp and skip the pre-publication check.
    MoveVertexUnchecked,
    /// Exercise the real sibling spill/reload path independently of available RAM.
    #[cfg(test)]
    ForceSpill,
    /// Leave dropped surface out of S2's controls, so G may not cover it.
    #[cfg(test)]
    UnderstateDropError,
    /// Publish a coarse-drop tile without its drop declaration.
    #[cfg(test)]
    UndeclaredDrop,
    /// Every cell's contract exceeds its row bound: quick cells build and publish without
    /// one (and without a skirt).
    #[cfg(test)]
    UnboundedContracts,
    /// Build without the last resorts after develop's strategies (identity reference).
    #[cfg(test)]
    Develop,
    /// Force only the incumbent root to fail, exercising candidate recovery.
    #[cfg(test)]
    OmitRootBaseline,
    /// Keep production construction but disable only root competition (control).
    #[cfg(test)]
    NoRootCompetition,
    /// Skip P1 (`geometry::p1`): the ladder of builds alone, as before it (N1 included).
    #[cfg(test)]
    NoP1,
    /// `NoP1` and `NoRootCompetition` together.
    #[cfg(test)]
    NoP1NoRootCompetition,
    /// P1 records a cell its workspace estimate refuses, and the primary build, fix 2 and
    /// the staged reduction are refused: the next build is N1.
    #[cfg(test)]
    P1Unfit,
    /// As `P1Unfit`, with P1 recording a first pass that spends its work budget.
    #[cfg(test)]
    P1Exhausted,
    /// Weld corners on POSITION and feature ID only (the weld's own check must refuse).
    #[cfg(test)]
    WeldPositionsOnly,
    /// Declare one fold face more than a last-resort payload holds (on D11's ladder, where
    /// N2's fixture folds).
    #[cfg(test)]
    MiscountFolds,
    /// Publish a last-resort payload without its declaration (on D11's ladder).
    #[cfg(test)]
    UndeclaredFolds,
    /// Build the shared borders without relief (A1's reference: D11's ladder alone).
    #[cfg(test)]
    NoRelief,
    /// `Develop` and `NoRelief` together: develop's strategies on D11's ladder alone.
    #[cfg(test)]
    DevelopNoRelief,
    /// `NoRelief` without root recovery: an omission reaches the root (the omission
    /// controls; root recovery v2 has its own).
    #[cfg(test)]
    NoReliefNoRecovery,
    /// Publish relieved tiles without their relief floor on G.
    #[cfg(test)]
    UnflooredRelief,
    /// Failure-injection controls for bounded frontier lifetime and root publication.
    #[cfg(test)]
    OmitRecoveryInput,
    #[cfg(test)]
    OmitRecoveryInputSpill,
    #[cfg(test)]
    OmitRecoveryInputNoRecovery,
    #[cfg(test)]
    RefuseRecoveryRoot,
    /// Cap coarse pages at a 64-texel edge, so a small dense fixture has page-capped,
    /// refinable coarse tiles (D5 amendment A3).
    #[cfg(test)]
    SmallPages,
    /// `SmallPages`, publishing geometric G only while the archive still declares the
    /// texture term.
    #[cfg(test)]
    UnderstateTextureError,
    /// Recompute every exact repeat of the coarse ladder (the identity reference).
    #[cfg(test)]
    NoRepeatReuse,
    /// Refuse (as S2 controls) every proposal of the first `k` builds of the coarse
    /// ladder: primary, P1, fix 2, staged, N1, N2, N3. Reuse is off, since a replayed refusal
    /// would stand for an assessment that is no longer the same.
    #[cfg(test)]
    RefuseBuilds(u8),
    /// Keep no stuck border vertex (D off): a cell whose ladder fails is omitted, as before.
    #[cfg(test)]
    NoKeep,
    /// The cell at this depth holding this source rank stalls (D's control): every build of
    /// its ladder is refused and P1 reports every border vertex it must remove as stuck, so
    /// it builds only by keeping them (`hlod::Kept`), when the flag lets it keep them.
    #[cfg(test)]
    KeepAt(u32, bool, u64),
    /// `KeepAt(depth, false, 0)` with root recovery's scaffold bound at 0: the recovered
    /// root's declaration exceeds it, so the root stays omitted (and the stage completes).
    #[cfg(test)]
    StallPastScaffoldBound(u32),
}

impl Mutation {
    /// The most contract rows a cell's build reads (`borders::Borders::contract_with`).
    pub(crate) fn contract_rows(self, cap: usize) -> usize {
        match self {
            #[cfg(test)]
            Self::UnboundedContracts => 0,
            _ => 6 * cap,
        }
    }
    /// Root recovery v2: every omitted cell passes up a contract-free stand-in, and the
    /// root builds over them, delivered over the whole frontier.
    pub(crate) fn recovery_v2(self) -> bool {
        self.recovery()
    }

    /// The most omitted cells a recovered root's scaffold may name (`recovery::OMITTED`).
    pub(crate) fn scaffold_bound(self) -> usize {
        #[cfg(test)]
        if matches!(self, Self::StallPastScaffoldBound(_)) {
            return 0;
        }
        super::recovery::OMITTED
    }

    /// The cell a test stalls, as (depth, source rank): `KeepAt` and
    /// `StallPastScaffoldBound`.
    #[cfg(test)]
    pub(crate) fn stalled_at(self) -> Option<(u32, u64)> {
        match self {
            Self::KeepAt(d, _, rank) => Some((d, rank)),
            Self::StallPastScaffoldBound(d) => Some((d, 0)),
            _ => None,
        }
    }

    /// Ideal mode builds a failed cell quick (production; tests of omission itself turn it
    /// off, as they turned root recovery off).
    pub(crate) fn fallback(self) -> bool {
        self.recovery()
    }
    pub(crate) fn recovery(self) -> bool {
        #[cfg(test)]
        if matches!(
            self,
            Self::OmitRecoveryInputNoRecovery | Self::NoReliefNoRecovery
        ) {
            return false;
        }
        self.last_resorts()
    }
    #[cfg(test)]
    pub(crate) fn force_spill(self) -> bool {
        matches!(self, Self::ForceSpill | Self::OmitRecoveryInputSpill)
    }
    #[cfg(test)]
    pub(crate) fn omit_recovery_input(self) -> bool {
        matches!(
            self,
            Self::OmitRecoveryInput
                | Self::OmitRecoveryInputSpill
                | Self::OmitRecoveryInputNoRecovery
                | Self::RefuseRecoveryRoot
        )
    }
    pub(crate) fn root_competition(self) -> bool {
        #[cfg(test)]
        if matches!(self, Self::NoRootCompetition | Self::NoP1NoRootCompetition) {
            return false;
        }
        self.last_resorts()
    }

    /// Whether P1 runs after a failed first build (`geometry::p1`).
    pub(crate) fn p1(self) -> super::geometry::p1::Run {
        use super::geometry::p1::Run;
        #[cfg(test)]
        match self {
            Self::NoP1 | Self::NoP1NoRootCompetition => return Run::Off,
            Self::P1Unfit => return Run::Unfit,
            Self::P1Exhausted => return Run::Exhausted,
            _ => {}
        }
        if self.last_resorts() {
            Run::On
        } else {
            Run::Off
        }
    }

    /// Whether a cell whose whole ladder failed keeps the border vertices P1 could not
    /// remove (D, `hlod::Kept`). Only with P1.
    pub(crate) fn keep_stuck(self) -> bool {
        #[cfg(test)]
        if matches!(
            self,
            Self::NoKeep | Self::KeepAt(_, false, _) | Self::StallPastScaffoldBound(_)
        ) {
            return false;
        }
        self.p1() == super::geometry::p1::Run::On
    }

    /// Whether the coarse ladder reuses exact repeats (`geometry::build_parent`).
    pub(crate) fn reuse(self) -> bool {
        #[cfg(test)]
        {
            !matches!(self, Self::NoRepeatReuse | Self::RefuseBuilds(_))
        }
        #[cfg(not(test))]
        {
            true
        }
    }

    pub(crate) fn last_resorts(self) -> bool {
        #[cfg(test)]
        {
            !matches!(self, Self::Develop | Self::DevelopNoRelief)
        }
        #[cfg(not(test))]
        {
            true
        }
    }
    /// The coarse page edge cap (D5).
    pub(crate) fn max_page_edge(self) -> u32 {
        #[cfg(test)]
        if matches!(self, Self::SmallPages | Self::UnderstateTextureError) {
            return 64;
        }
        super::appearance::MAX_PAGE_EDGE
    }
    /// The hard cap the border relief trigger is a share of (A1).
    pub(crate) fn relief_cap(self, cap: usize) -> usize {
        #[cfg(test)]
        if matches!(
            self,
            Self::NoRelief
                | Self::DevelopNoRelief
                | Self::NoReliefNoRecovery
                | Self::MiscountFolds
                | Self::UndeclaredFolds
        ) {
            return usize::MAX / 200;
        }
        cap
    }
    /// The relief floor publication applies to G (A1).
    pub(crate) fn relief_floor(self, floor: f64) -> f64 {
        #[cfg(test)]
        if self == Self::UnflooredRelief {
            return 0.;
        }
        floor
    }
}

pub(crate) struct Encoded {
    pub glb: Vec<u8>,
    pub bounds: Bounds,
    pub displacement: f64,
    pub decoded: Vec<[f32; 3]>,
    pub face_order: Vec<usize>,
    pub gltf_primitives: usize,
    pub quantized: bool,
}

/// Per vertex: whether it lies on an open-border edge (held by other than two faces) of
/// the nondegenerate triangles.
pub(crate) fn open_border(triangles: &[[u32; 3]], vertices: usize) -> Vec<bool> {
    let mut edges: Vec<(u32, u32)> = triangles
        .iter()
        .filter(|t| t[0] != t[1] && t[1] != t[2] && t[0] != t[2])
        .flat_map(|t| (0..3).map(move |k| (t[k].min(t[(k + 1) % 3]), t[k].max(t[(k + 1) % 3]))))
        .collect();
    edges.sort_unstable();
    let mut border = vec![false; vertices];
    let mut i = 0;
    while i < edges.len() {
        let mut j = i + 1;
        while j < edges.len() && edges[j] == edges[i] {
            j += 1;
        }
        if j - i != 2 {
            border[edges[i].0 as usize] = true;
            border[edges[i].1 as usize] = true;
        }
        i = j;
    }
    border
}

struct Wire {
    binary: Vec<u8>,
    views: Vec<Value>,
    streams: Vec<Option<MeshoptStream>>,
    accessors: Vec<Value>,
}

impl Wire {
    fn view(&mut self, bytes: &[u8], stream: Option<MeshoptStream>) -> usize {
        let offset = glb::append_aligned(&mut self.binary, 8, bytes);
        let mut v = json!({"buffer":0,"byteOffset":offset,"byteLength":bytes.len()});
        match stream {
            Some(MeshoptStream::Attributes { stride, .. }) => {
                v["byteStride"] = json!(stride);
                v["target"] = json!(34962);
            }
            Some(MeshoptStream::TriangleIndices { .. }) => v["target"] = json!(34963),
            _ => {}
        }
        self.views.push(v);
        self.streams.push(stream);
        self.views.len() - 1
    }
    fn attribute(&mut self, bytes: &[u8], count: usize, stride: usize, accessor: Value) -> usize {
        let view = self.view(bytes, Some(MeshoptStream::Attributes { count, stride }));
        let mut accessor = accessor;
        accessor["bufferView"] = json!(view);
        accessor["count"] = json!(count);
        self.accessors.push(accessor);
        self.accessors.len() - 1
    }
    /// u16 triangle indices (a coarse tile has at most 3 × 8,192 corners).
    fn indices(&mut self, indices: &[u32], vertex_count: usize) -> Result<usize, JobError> {
        let mut bytes = Vec::with_capacity(indices.len() * 2);
        for &i in indices {
            let i = u16::try_from(i).map_err(|_| invalid("coarse vertex index exceeds u16"))?;
            bytes.extend_from_slice(&i.to_le_bytes());
        }
        let count = indices.len();
        let stream = MeshoptStream::TriangleIndices {
            count,
            width: 2,
            vertex_count,
        };
        let view = self.view(&bytes, Some(stream));
        let accessor =
            json!({"bufferView":view,"componentType":5123,"type":"SCALAR","count":count});
        self.accessors.push(accessor);
        Ok(self.accessors.len() - 1)
    }
    /// A tightly packed property column; 4/8-byte values are a lossless meshopt stream.
    fn column(&mut self, bytes: &[u8], rows: usize, width: usize) -> usize {
        let id = self.view(bytes, None);
        if width.is_multiple_of(4) && !bytes.is_empty() {
            self.streams[id] = Some(MeshoptStream::Attributes {
                count: rows,
                stride: width,
            });
        }
        id
    }
}

fn table(wire: &mut Wire, rows: &[SourcePrimitive]) -> (Value, Value) {
    let columns: [(&str, &str, Vec<u64>); 5] = [
        (
            "node_index",
            "UINT32",
            rows.iter().map(|p| u64::from(p.node)).collect(),
        ),
        (
            "mesh_index",
            "UINT32",
            rows.iter().map(|p| u64::from(p.mesh)).collect(),
        ),
        (
            "primitive_index",
            "UINT32",
            rows.iter().map(|p| u64::from(p.primitive)).collect(),
        ),
        (
            "expanded_ordinal",
            "UINT64",
            rows.iter().map(|p| p.expanded_ordinal).collect(),
        ),
        (
            "material_index",
            "UINT32",
            rows.iter().map(|p| u64::from(p.material)).collect(),
        ),
    ];
    let mut schema = Map::new();
    let mut properties = Map::new();
    for (name, component, values) in columns {
        let width = if component == "UINT64" { 8 } else { 4 };
        let mut bytes = Vec::with_capacity(values.len() * width);
        for v in values {
            bytes.extend_from_slice(&v.to_le_bytes()[..width]);
        }
        let id = wire.column(&bytes, rows.len(), width);
        properties.insert(name.into(), json!({"values":id}));
        schema.insert(
            name.into(),
            json!({"type":"SCALAR","componentType":component,"required":true}),
        );
    }
    (
        json!({"source_primitive":{"properties":schema}}),
        json!({"class":"source_primitive","count":rows.len(),"properties":properties}),
    )
}

/// One per-corner attribute: name, bytes, stride and accessor.
type Stream = (&'static str, Vec<u8>, usize, Value);
/// Each output face's input face, the triangle indices and each vertex's source corner.
type Welded = (Vec<usize>, Vec<u32>, Vec<usize>);
/// Weld bit-identical corners (all attribute bytes together, so every decoded triangle
/// keeps its corners) into indexed vertices: faces in vertex-cache order, vertices in fetch
/// order. Every corner's full record is checked against its vertex's.
fn weld(streams: &[Stream], corners: usize, mutation: Mutation) -> Result<Welded, JobError> {
    // Corner records over the keyed streams: every stream, or (test mutation) a subset.
    let flat = |keyed: &dyn Fn(&str) -> bool| -> (Vec<u8>, usize) {
        let width: usize = streams.iter().filter(|s| keyed(s.0)).map(|s| s.2).sum();
        let mut out = Vec::with_capacity(corners * width);
        for c in 0..corners {
            for (_, bytes, stride, _) in streams.iter().filter(|s| keyed(s.0)) {
                out.extend_from_slice(&bytes[c * stride..(c + 1) * stride]);
            }
        }
        (out, width)
    };
    let (records, width) = flat(&|_| true);
    #[cfg(test)]
    let subset = (mutation == Mutation::WeldPositionsOnly)
        .then(|| flat(&|n| n == "POSITION" || n == "_FEATURE_ID_0"));
    #[cfg(not(test))]
    let subset: Option<(Vec<u8>, usize)> = {
        let _ = mutation;
        None
    };
    let (keys, key_width) = subset.as_ref().map_or((&records, width), |(k, w)| (k, *w));
    let mut ids = HashMap::with_capacity(corners);
    let mut first = Vec::new();
    let remap: Vec<u32> = keys
        .chunks_exact(key_width)
        .enumerate()
        .map(|(c, key)| {
            *ids.entry(key).or_insert_with(|| {
                first.push(c);
                first.len() as u32 - 1
            })
        })
        .collect();
    let at = |c: usize| &records[c * width..(c + 1) * width];
    if (0..corners).any(|c| at(c) != at(first[remap[c] as usize])) {
        return Err(invalid(
            "coarse weld merged corners whose attributes differ",
        ));
    }
    let n = first.len();
    let cached = meshopt::optimize_vertex_cache(&remap, n);
    // The optimizer only reorders faces; map each back (equal faces in input order).
    let mut input: HashMap<&[u32; 3], Vec<usize>> = HashMap::new();
    for (f, t) in remap.as_chunks::<3>().0.iter().enumerate().rev() {
        input.entry(t).or_default().push(f);
    }
    let order = cached
        .as_chunks::<3>()
        .0
        .iter()
        .map(|t| input.get_mut(t).and_then(Vec::pop))
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| invalid("vertex-cache order lost a face"))?;
    let fetch = meshopt::optimize_vertex_fetch_remap(&cached, n);
    let mut corner = vec![0; n];
    for (old, &new) in fetch.iter().enumerate() {
        *corner
            .get_mut(new as usize)
            .ok_or_else(|| invalid("unreferenced coarse vertex"))? = first[old];
    }
    Ok((
        order,
        cached.iter().map(|&v| fetch[v as usize]).collect(),
        corner,
    ))
}

fn unorm16(v: f32) -> [u8; 2] {
    ((v.clamp(0., 1.) * 65535.).round() as u16).to_le_bytes()
}
fn snorm8(v: f32) -> u8 {
    ((v.clamp(-1., 1.) * 127.).round() as i8) as u8
}

/// Independently checked declarations stored in the coarse payload.
#[derive(Default)]
pub(crate) struct Declarations {
    pub dropped: u64,
    pub last_resort: Option<(u8, u64)>,
    pub recovery: bool,
    /// A quick coarse tile (`--coarseMode quick`): its surface triangle count (skirt
    /// faces follow) and declared skirt length.
    pub quick: Option<(u32, f64)>,
}

/// Encode `tile` (its `locked` vertices on the outer interface) at its tile depth, at
/// `positions` with `appearance`.
pub(crate) fn encode(
    tile: &TileGeometry,
    locked: &[bool],
    mut positions: CoarsePositions,
    appearance: &Appearance,
    declarations: Declarations,
    mutation: Mutation,
) -> Result<Encoded, JobError> {
    let rows = tile.primitives.len();
    let limit = crate::mesh_large::config::CONSUMER_TABLE_ROWS as usize;
    if rows == 0 || rows > limit || tile.triangles.is_empty() || tile.triangles.len() > limit {
        return Err(invalid("coarse tile rows or triangles outside 1..=8192"));
    }
    if mutation == Mutation::MoveVertexUnchecked {
        if let Some(v) = locked.iter().position(|l| *l) {
            match &mut positions.storage {
                PositionStorage::Quantized { codes, .. } => {
                    codes[v][0] = codes[v][0].wrapping_add(1);
                }
                PositionStorage::Float { positions } => {
                    positions[v][0] = f32::from_bits(positions[v][0].to_bits() + 1);
                }
            }
        }
    }
    let mut wire = Wire {
        binary: Vec::new(),
        views: Vec::new(),
        streams: Vec::new(),
        accessors: Vec::new(),
    };
    let (classes_json, table_json) = table(&mut wire, &tile.primitives);
    // Untextured, uncoloured groups with equal flat materials (H28 classes, numbers by
    // value) share one glTF primitive, as in S1; textured or coloured groups stand alone.
    struct Out<'g> {
        key: Option<Value>,
        material: Value,
        groups: Vec<&'g super::appearance::Group>,
    }
    let mut outs: Vec<Out<'_>> = Vec::new();
    for g in &appearance.groups {
        let plain = g.uvs.is_none() && g.colors.is_none();
        let key = plain.then(|| material_key(&g.material, false));
        match outs.iter_mut().find(|o| key.is_some() && o.key == key) {
            Some(o) => o.groups.push(g),
            None => outs.push(Out {
                key,
                material: g.material.clone(),
                groups: vec![g],
            }),
        }
    }
    let mut images = Vec::new();
    let mut textures = Vec::new();
    let mut basis = false;
    let mut face_order = Vec::with_capacity(tile.triangles.len());
    let mut nodes = Vec::new();
    let mut meshes = Vec::new();
    let mut materials_json = Vec::new();
    // A quick tile's skirt faces (from `surface` on) follow every surface face in the
    // payload, in primitives of their own with their group's material: the surface
    // primitives first (pass 0), then the skirt's (pass 1). Others have no pass 1 faces.
    let surface = declarations
        .quick
        .map_or(tile.triangles.len(), |(n, _)| n as usize);
    for pass in 0..2 {
        for (index, out) in outs.iter().enumerate() {
            // (tile face, group, group face) in tile face order.
            let mut faces: Vec<(usize, usize, usize)> = out
                .groups
                .iter()
                .enumerate()
                .flat_map(|(g, group)| {
                    group
                        .faces
                        .iter()
                        .enumerate()
                        .map(move |(gf, &f)| (f, g, gf))
                })
                .collect();
            faces.sort_unstable();
            let lead = out.groups[0];
            if pass == 0 {
                let mut material = out.material.clone();
                if !lead.pages.is_empty() {
                    let base = textures.len();
                    for page in &lead.pages {
                        let image = images.len();
                        images.push(
                            json!({"bufferView":wire.view(&page.bytes, None),"mimeType":page.mime}),
                        );
                        if page.mime == "image/ktx2" {
                            basis = true;
                            textures.push(json!({"sampler":u32::from(!page.mipmapped),"extensions":{"KHR_texture_basisu":{"source":image}}}));
                        } else {
                            textures
                                .push(json!({"sampler":u32::from(!page.mipmapped),"source":image}));
                        }
                    }
                    offset_textures(&mut material, base);
                }
                materials_json.push(material);
            }
            faces.retain(|&(t, _, _)| (t < surface) == (pass == 0));
            if faces.is_empty() {
                continue;
            }
            let count = faces.len() * 3;
            let corners = || faces.iter().flat_map(|&(t, _, _)| tile.triangles[t]);
            let position = match &positions.storage {
                PositionStorage::Quantized { codes, .. } => {
                    let mut bytes = Vec::with_capacity(count * 8);
                    let mut min = [u16::MAX; 3];
                    let mut max = [0u16; 3];
                    for v in corners() {
                        for (a, c) in codes[v as usize].iter().enumerate() {
                            bytes.extend_from_slice(&c.to_le_bytes());
                            min[a] = min[a].min(*c);
                            max[a] = max[a].max(*c);
                        }
                        bytes.extend_from_slice(&[0, 0]);
                    }
                    (
                        bytes,
                        8,
                        json!({"componentType":5123,"type":"VEC3","normalized":false,"min":min,"max":max}),
                    )
                }
                PositionStorage::Float { positions } => {
                    let mut bytes = Vec::with_capacity(count * 12);
                    let mut min = [f32::INFINITY; 3];
                    let mut max = [f32::NEG_INFINITY; 3];
                    for v in corners() {
                        for (a, c) in positions[v as usize].iter().enumerate() {
                            bytes.extend_from_slice(&c.to_le_bytes());
                            min[a] = min[a].min(*c);
                            max[a] = max[a].max(*c);
                        }
                    }
                    (
                        bytes,
                        12,
                        json!({"componentType":5126,"type":"VEC3","min":min.map(f64::from),"max":max.map(f64::from)}),
                    )
                }
            };
            // Per-corner attribute streams, welded into indexed vertices below.
            let mut streams = vec![("POSITION", position.0, position.1, position.2)];
            if let Some(smooth) = &appearance.normals {
                let mut bytes = Vec::with_capacity(count * 4);
                for &(t, _, _) in &faces {
                    for corner in smooth[t] {
                        for c in corner {
                            bytes.push(snorm8(c));
                        }
                        bytes.push(0);
                    }
                }
                streams.push((
                    "NORMAL",
                    bytes,
                    4,
                    json!({"componentType":5120,"type":"VEC3","normalized":true}),
                ));
            }
            let groups = &out.groups;
            if let Some(uvs) = &lead.uvs {
                let mut bytes = Vec::with_capacity(count * 4);
                for &(_, _, gf) in &faces {
                    for uv in uvs[gf] {
                        bytes.extend(unorm16(uv[0]));
                        bytes.extend(unorm16(uv[1]));
                    }
                }
                streams.push((
                    "TEXCOORD_0",
                    bytes,
                    4,
                    json!({"componentType":5123,"type":"VEC2","normalized":true}),
                ));
            }
            if let Some(tangents) = &lead.tangents {
                let mut bytes = Vec::with_capacity(count * 4);
                for &(_, _, gf) in &faces {
                    for t in tangents[gf] {
                        bytes.extend(t.map(snorm8));
                    }
                }
                streams.push((
                    "TANGENT",
                    bytes,
                    4,
                    json!({"componentType":5120,"type":"VEC4","normalized":true}),
                ));
            }
            if lead.colors.is_some() {
                let mut bytes = Vec::with_capacity(count * 8);
                for &(_, g, gf) in &faces {
                    let colors = groups[g]
                        .colors
                        .as_ref()
                        .ok_or_else(|| invalid("mixed colour group"))?;
                    for c in colors[gf] {
                        for v in c {
                            bytes.extend(unorm16(v));
                        }
                    }
                }
                streams.push((
                    "COLOR_0",
                    bytes,
                    8,
                    json!({"componentType":5123,"type":"VEC4","normalized":true}),
                ));
            }
            let mut bytes = Vec::with_capacity(count * 4);
            for &(t, _, _) in &faces {
                let id = tile.representative[t] as f32;
                for _ in 0..3 {
                    bytes.extend_from_slice(&id.to_le_bytes());
                }
            }
            streams.push((
                "_FEATURE_ID_0",
                bytes,
                4,
                json!({"componentType":5126,"type":"SCALAR"}),
            ));
            let (order, indices, corner) = weld(&streams, count, mutation)?;
            face_order.extend(order.iter().map(|&f| faces[f].0));
            let mut attributes = Map::new();
            for (name, bytes, stride, accessor) in streams {
                let vertices: Vec<u8> = corner
                    .iter()
                    .flat_map(|&c| &bytes[c * stride..(c + 1) * stride])
                    .copied()
                    .collect();
                let id = wire.attribute(&vertices, corner.len(), stride, accessor);
                attributes.insert(name.into(), json!(id));
            }
            let indices = wire.indices(&indices, corner.len())?;
            let mut node = json!({"mesh":meshes.len()});
            if let PositionStorage::Quantized {
                translation, scale, ..
            } = &positions.storage
            {
                node["translation"] = json!(translation.map(f64::from));
                node["scale"] = json!([f64::from(*scale), f64::from(*scale), f64::from(*scale)]);
            }
            nodes.push(node);
            meshes.push(json!({"primitives":[{
            "attributes":attributes,"indices":indices,
            "mode":4,"material":index,
            "extensions":{"EXT_mesh_features":{"featureIds":[
                {"featureCount":rows,"attribute":0,"propertyTable":0,"label":"source_primitive"}]}}}]}));
        }
    }
    let gltf_primitives = meshes.len();
    let Wire {
        binary,
        views,
        streams,
        accessors,
    } = wire;
    let mut document = json!({"asset":{"version":"2.0","generator":"rusty-tiles HLOD"},"scene":0,
        "scenes":[{"nodes":(0..nodes.len()).collect::<Vec<_>>()}],"nodes":nodes,"meshes":meshes,
        "materials":materials_json,"images":images,"textures":textures,
        // Complete KTX2 chains are mip-sampled; a PNG fallback page is level 0 only.
        "samplers":[{"magFilter":9729,"minFilter":9987,"wrapS":33071,"wrapT":33071},
            {"magFilter":9729,"minFilter":9729,"wrapS":33071,"wrapT":33071}],
        "buffers":[{"byteLength":binary.len()}],"bufferViews":views,
        "accessors":accessors,"extensionsUsed":["EXT_mesh_features","EXT_structural_metadata"],
        "extensions":{"EXT_structural_metadata":{"schema":{"id":"rusty_tiles_large_hlod_v1",
        "classes":classes_json},"propertyTables":[table_json]}}});
    // D11 drop declaration: the components of the immediate children this payload no
    // longer holds (validators recount them and check G against each). A2 last-resort
    // declaration: its stage and fold faces (`folds::fold_faces`, recounted likewise).
    let mut declared = serde_json::Map::new();
    if declarations.dropped > 0 {
        declared.insert("droppedComponents".into(), json!(declarations.dropped));
    }
    if let Some((stage, folds)) = declarations.last_resort {
        declared.insert(
            "lastResort".into(),
            json!({"stage": stage, "foldFaces": folds}),
        );
    }
    if declarations.recovery {
        declared.insert("descendantRecovery".into(), json!(1));
    }
    // Quick coarse tile: faces [0, surfaceTriangles) are its surface, the rest its skirt,
    // whose bottom corners lie within skirtLength (at most 2 G) of the surface's border.
    if let Some((surface, length)) = declarations.quick {
        declared.insert(
            "coarse".into(),
            json!({"mode": "quick", "surfaceTriangles": surface, "skirtLength": length}),
        );
    }
    if !declared.is_empty() {
        document["asset"]["extras"] = json!({ "rustyTiles": declared });
    }
    if images.is_empty() {
        for field in ["images", "textures", "samplers"] {
            if let Some(o) = document.as_object_mut() {
                o.remove(field);
            }
        }
    }
    // Byte normals and normalized UVs need KHR_mesh_quantization even for float positions.
    glb::add_extension(&mut document, "KHR_mesh_quantization", true)
        .map_err(|e| invalid(e.to_string()))?;
    if basis {
        glb::add_extension(&mut document, "KHR_texture_basisu", true)
            .map_err(|e| invalid(e.to_string()))?;
    }
    let compressed = glb::meshopt_compress(&mut document, &binary, 8, |i, _| Ok(streams[i]))
        .map_err(|e| invalid(e.to_string()))?;
    let bytes = glb::encode_glb(&document, &compressed).map_err(|e| invalid(e.to_string()))?;
    let quantized = matches!(positions.storage, PositionStorage::Quantized { .. });
    let mut result = Encoded {
        glb: bytes,
        face_order,
        bounds: positions.bounds,
        displacement: positions.displacement,
        decoded: positions.decoded,
        gltf_primitives,
        quantized,
    };
    if mutation == Mutation::WrongMeasuredPosition {
        let v = tile.triangles[0][0] as usize;
        result.decoded[v][0] = result.decoded[v][0].next_up();
    }
    Ok(result)
}

/// Shift every texture index of a coarse material by `base` (group-local → document).
fn offset_textures(material: &mut Value, base: usize) {
    for pointer in [
        "/pbrMetallicRoughness/baseColorTexture/index",
        "/pbrMetallicRoughness/metallicRoughnessTexture/index",
        "/normalTexture/index",
        "/occlusionTexture/index",
        "/emissiveTexture/index",
    ] {
        if let Some(v) = material.pointer_mut(pointer) {
            *v = json!(v.as_u64().unwrap_or(0) as usize + base);
        }
    }
}

/// D1's pre-publication check on the encoded bytes, decoded as a client does: the triangle
/// count, every required segment and interface vertex at its exact leaf-canonical decode,
/// every decoded open-border vertex at a leaf-canonical position of the tile (no border
/// vertex is displaced, perpendicular or otherwise), and every triangle's representative
/// row. Every decoded corner must carry the measured position bits; returns the
/// published positions.
pub(crate) fn check(
    tile: &TileGeometry,
    locked: &[bool],
    encoded: &Encoded,
) -> Result<Vec<[f32; 3]>, JobError> {
    let decoded = super::decode::decode(&encoded.glb)?;
    let mut published = vec![[0.; 3]; tile.positions.len()];
    let what = || format!("coarse tile f{}-d{}", tile.key.first, tile.key.depth);
    if decoded.faces.len() != tile.triangles.len()
        || encoded.face_order.len() != tile.triangles.len()
    {
        return Err(invalid(format!(
            "{}: decoded triangle count differs",
            what()
        )));
    }
    let bits = |p: [f32; 3]| p.map(f32::to_bits);
    let mut edges = HashSet::with_capacity(decoded.faces.len() * 3);
    let mut points = HashSet::with_capacity(decoded.faces.len() * 3);
    let mut counted: std::collections::HashMap<([u32; 3], [u32; 3]), u32> =
        std::collections::HashMap::with_capacity(decoded.faces.len() * 3);
    let mut seen = vec![false; tile.triangles.len()];
    for (face, &triangle) in decoded.faces.iter().zip(&encoded.face_order) {
        let mapped = seen
            .get_mut(triangle)
            .ok_or_else(|| invalid("decoded face mapping outside tile"))?;
        if std::mem::replace(mapped, true) {
            return Err(invalid("duplicate decoded face mapping"));
        }
        let (id, _) = face
            .features
            .first()
            .copied()
            .ok_or_else(|| invalid(format!("{}: a face without a feature ID", what())))?;
        if !face.uniform_features || id as usize >= tile.primitives.len() {
            return Err(invalid(format!(
                "{}: invalid representative feature ID",
                what()
            )));
        }
        if id != tile.representative[triangle] {
            return Err(invalid("decoded representative differs"));
        }
        // The index codec may rotate a face's corners; winding is kept.
        let vertices = tile.triangles[triangle];
        let at = |r: usize, k: usize| face.p[(k + r) % 3];
        let r = (0..3)
            .find(|&r| {
                (0..3).all(|k| bits(at(r, k)) == bits(encoded.decoded[vertices[k] as usize]))
            })
            .ok_or_else(|| invalid("measured positions differ from decoded GLB bits"))?;
        for (k, &vertex) in vertices.iter().enumerate() {
            published[vertex as usize] = at(r, k);
        }
        let corners = face.p.map(bits);
        let degenerate =
            corners[0] == corners[1] || corners[1] == corners[2] || corners[0] == corners[2];
        for k in 0..3 {
            let (a, b) = (corners[k], corners[(k + 1) % 3]);
            let e = if a <= b { (a, b) } else { (b, a) };
            edges.insert(e);
            points.insert(a);
            if !degenerate {
                *counted.entry(e).or_default() += 1;
            }
        }
    }
    let canonical: HashSet<[u32; 3]> = tile.positions.iter().map(|p| bits(*p)).collect();
    if counted
        .iter()
        .any(|((a, b), n)| *n != 2 && !(canonical.contains(a) && canonical.contains(b)))
    {
        return Err(invalid(format!(
            "{}: a decoded open-border vertex left its leaf-canonical position",
            what()
        )));
    }
    let locked_points: HashSet<[u32; 3]> = tile
        .positions
        .iter()
        .zip(locked)
        .filter(|(_, l)| **l)
        .map(|(p, _)| bits(*p))
        .collect();
    for row in &tile.interface {
        if !locked_points.contains(&row.a) || !locked_points.contains(&row.b) {
            return Err(invalid(format!("{}: interface point not locked", what())));
        }
        if row.is_vertex() {
            if !points.contains(&row.a) {
                return Err(invalid(format!(
                    "{}: decoded bytes lost interface point {:?}",
                    what(),
                    row.a.map(f32::from_bits)
                )));
            }
        } else if !edges.contains(&(row.a, row.b)) {
            return Err(invalid(format!(
                "{}: decoded bytes lost interface segment {:?}-{:?}",
                what(),
                row.a.map(f32::from_bits),
                row.b.map(f32::from_bits)
            )));
        }
    }
    Ok(published)
}
