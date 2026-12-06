//! Quick coarse tiles. The root `tileset.json` declares
//! `asset.extras.rustyTiles.coarseMode`: `"quick"` (`mesh --coarseMode quick`) binds every
//! coarse content tile to quick; `"ideal"` (ideal mode's fallback: a cell whose ideal build
//! failed, and every cell above it) admits quick tiles in an upward-closed region holding at
//! least one. A quick payload declares `asset.extras.rustyTiles.coarse` {mode "quick",
//! surfaceTriangles n, skirtLength L}: its triangles in scene order (nodes, primitives, index
//! order) are `[0, n)` surface and `[n, total)` skirt. A quick tile has no border contract,
//! so the exact-seam families (`border`, its images in the pairwise depth rules, `seamOwner`
//! and the contracted arcs of `equal_directions`) do not apply to it; every other coarse
//! family reads its surface only. `triangleCap`, identity, texture and recovery keep reading
//! every triangle.
//!
//! - `quickDeclaration`: the tileset's `coarseMode` is the string "quick" or "ideal" (in an
//!   HLOD tileset); a payload declares `coarse` only under it; the declaration's exact shape,
//!   `1 <= n <=` the payload's triangles, no declaration on a leaf, one declaration for every
//!   payload of a tile; under "quick" every coarse content tile is quick, under "ideal" at
//!   least one is.
//! - `quickSkirt`: `L <= 2 G (1 + 2^-20) + 4 ulp32(M)`; `L > 0` when skirt faces exist; every
//!   skirt face has one or two surface corners (keys a surface face uses): two are an open
//!   surface edge (one nondegenerate surface face uses it) which the skirt face runs in
//!   reverse, one is a vertex of an open surface edge; every other (bottom) corner lies within
//!   `L (1 + 2^-20) + 4 ulp32(M)` of an open surface vertex at most [`STEPS`] open edges from
//!   one of the face's surface corners. M is the largest |coordinate| of the payload's face
//!   corners; distances are measured in the payload's decoded frame before placement, as the
//!   producer measures them. Keys are the common-frame canonical keys of every other check.
//! - `quickRegion`: the nearest content ancestor of a quick tile is quick (so the quick tiles
//!   are upward-closed), and no payload of an archive declaring `coarseMode` declares
//!   `descendantRecovery`: no producer writes both.
//!
//! `interfaceCensus.quickUncoveredBorderEdges` (report-only) counts the open surface edges of
//! quick tiles whose two corners are border keys (held by a leaf outside the tile) and that no
//! skirt face runs in reverse.
use super::{
    bad, canonical, identity, integer, sql, CanonicalEdge, CanonicalPoint, Effort, Error, Point,
    Store, Surface, SEEK_UNITS,
};
use rusqlite::OptionalExtension;
use serde_json::value::RawValue;
use std::collections::{HashMap, HashSet};

/// Relative slack on the skirt bounds: the producer measures in f32-decoded positions, this
/// check in the f64 node-chain evaluation of the same decoded values.
const SLACK: f64 = 1. + 1. / 1_048_576.;
/// Open-edge steps from a skirt face's surface corners to the vertex its bottom hangs from:
/// the producer's fan runs share their first vertex's bottom over at most four edges.
pub(super) const STEPS: usize = 4;
/// Units per corner recorded, and per bottom-to-vertex distance test.
const CORNER_UNITS: usize = 4;
const TEST_UNITS: usize = 2;

/// The spacing of f32 values at magnitude `m`: `2^(floor(log2 m) - 23)`, and `2^-149` below
/// the smallest normal f32.
pub(super) fn ulp32(m: f64) -> f64 {
    // NaN and magnitudes below the smallest normal f32 (2^-126) take the subnormal spacing.
    if m.is_nan() || m < 2f64.powi(-126) {
        return 2f64.powi(-149);
    }
    // A finite m >= 2^-126 is a normal f64: its biased exponent is floor(log2 m) + 1023.
    let biased = i32::try_from((m.to_bits() >> 52) & 0x7ff).unwrap_or(1023);
    2f64.powi(biased - 1023 - 23)
}

/// The absolute slack `4 ulp32(M)` of both skirt bounds, for corners of magnitude up to `M`.
fn absolute(extent: f64) -> f64 {
    4. * ulp32(extent)
}

/// One payload's quick declaration.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Quick {
    pub(super) surface: u64,
    pub(super) skirt: f64,
}

/// A coarse payload's quick declaration, `asset.extras.rustyTiles.coarse`; absent is none.
pub(super) fn declared(raw: &RawValue) -> Result<Option<Quick>, Error> {
    let value = identity::field(raw, "asset")
        .and_then(|r| identity::field(r, "extras"))
        .and_then(|r| identity::field(r, "rustyTiles"))
        .and_then(|r| identity::field(r, "coarse"));
    let Some(v) = value else { return Ok(None) };
    // Payload JSON with a repeated key never reaches this parser (content integrity refuses
    // it at decode); serde's duplicate-field error refuses one here too.
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields, rename_all = "camelCase")]
    struct Coarse {
        mode: String,
        surface_triangles: u64,
        skirt_length: f64,
    }
    match serde_json::from_str::<Coarse>(v.get()) {
        Ok(c)
            if c.mode == "quick"
                && c.surface_triangles >= 1
                && c.skirt_length.is_finite()
                && c.skirt_length >= 0. =>
        {
            Ok(Some(Quick {
                surface: c.surface_triangles,
                skirt: c.skirt_length,
            }))
        }
        _ => Err(bad(
            "quickDeclaration",
            "coarse is not {mode: \"quick\", surfaceTriangles: unsigned integer >= 1, skirtLength: finite number >= 0}",
        )),
    }
}

/// The payload-level rules once its triangles are counted (ingest).
pub(super) fn admit(quick: Quick, triangles: u64) -> Result<(), Error> {
    if quick.surface > triangles {
        return Err(bad(
            "quickDeclaration",
            &format!(
                "surfaceTriangles {} exceeds the payload's {triangles} triangles",
                quick.surface
            ),
        ));
    }
    if quick.surface < triangles && quick.skirt <= 0. {
        return Err(bad(
            "quickSkirt",
            &format!(
                "{} skirt faces with skirtLength 0",
                triangles - quick.surface
            ),
        ));
    }
    Ok(())
}

/// What a quick placement's replay leaves for its tile: the largest |coordinate| of its face
/// corners in the payload frame, and the surface edges its skirt faces run in reverse.
#[derive(Debug, Default)]
pub(super) struct Facts {
    pub(super) extent: f64,
    pub(super) covered: Vec<CanonicalEdge>,
}

impl Facts {
    pub(super) fn merge(&mut self, other: Facts) {
        self.extent = self.extent.max(other.extent);
        self.covered.extend(other.covered);
    }
}

/// One quick placement's surface corners and skirt faces, collected by the coarse replay.
pub(super) struct Skirt {
    quick: Quick,
    /// Faces seen so far, in scene order.
    seen: u64,
    /// The largest |coordinate| of every face corner seen, in the payload frame.
    extent: f64,
    /// Every surface face's corner keys, with a payload-frame position of each.
    corners: HashMap<CanonicalPoint, Point>,
    faces: Vec<[(CanonicalPoint, Point); 3]>,
}

impl Skirt {
    pub(super) fn new(quick: Quick) -> Self {
        Self {
            quick,
            seen: 0,
            extent: 0.,
            corners: HashMap::new(),
            faces: Vec::new(),
        }
    }

    /// Records the next face (common-frame `xyz`, payload-frame `local`); whether it is a
    /// skirt face, which the surface does not receive.
    pub(super) fn face(
        &mut self,
        xyz: [Point; 3],
        local: [Point; 3],
        work: &mut identity::Work,
    ) -> Result<bool, Error> {
        work.charge(3 * CORNER_UNITS)?;
        let skirt = self.seen >= self.quick.surface;
        self.seen += 1;
        for p in &local {
            for v in p {
                self.extent = self.extent.max(v.abs());
            }
        }
        let keys = [canonical(xyz[0])?, canonical(xyz[1])?, canonical(xyz[2])?];
        if skirt {
            self.faces
                .push(std::array::from_fn(|k| (keys[k], local[k])));
        } else {
            for k in 0..3 {
                self.corners.entry(keys[k]).or_insert(local[k]);
            }
        }
        Ok(skirt)
    }

    /// The skirt faces against the placement's surface (its nondegenerate faces' edges).
    pub(super) fn check(
        self,
        surface: &Surface,
        work: &mut identity::Work,
    ) -> Result<Facts, Error> {
        let mut facts = Facts {
            extent: self.extent,
            covered: Vec::new(),
        };
        if self.faces.is_empty() {
            return Ok(facts);
        }
        let reach = self.quick.skirt * SLACK + absolute(self.extent);
        // Open surface edges (one nondegenerate surface face uses them), as adjacency.
        let mut open: HashMap<CanonicalPoint, Vec<CanonicalPoint>> = HashMap::new();
        for (&(a, b), e) in &surface.edges {
            work.charge(1)?;
            if e.forward.saturating_add(e.reverse) == 1 {
                open.entry(a).or_default().push(b);
                open.entry(b).or_default().push(a);
            }
        }
        let mut index = self.quick.surface;
        for face in &self.faces {
            let on = face.map(|(key, _)| self.corners.contains_key(&key));
            let tops: Vec<CanonicalPoint> = (0..3).filter(|&k| on[k]).map(|k| face[k].0).collect();
            match tops.len() {
                0 => {
                    return Err(bad(
                        "quickSkirt",
                        &format!("skirt face {index} has no surface corner"),
                    ))
                }
                3 => {
                    return Err(bad(
                        "quickSkirt",
                        &format!("skirt face {index} has every corner on the surface"),
                    ))
                }
                2 => {
                    // The face runs u -> v; the one surface face on the open edge runs v -> u.
                    let k = (0..3).find(|&k| on[k] && on[(k + 1) % 3]).unwrap_or(0);
                    let (u, v) = (face[k].0, face[(k + 1) % 3].0);
                    let edge = (u.min(v), u.max(v));
                    let Some(e) = surface
                        .edges
                        .get(&edge)
                        .filter(|e| u != v && e.forward.saturating_add(e.reverse) == 1)
                    else {
                        return Err(bad(
                            "quickSkirt",
                            &format!(
                                "skirt face {index}: its two surface corners are not an open surface edge"
                            ),
                        ));
                    };
                    // `forward` counts uses from the smaller key: v -> u is forward when v < u.
                    if (if v < u { e.forward } else { e.reverse }) != 1 {
                        return Err(bad(
                            "quickSkirt",
                            &format!(
                                "skirt face {index} runs along its open surface edge in the surface's direction, not reversed"
                            ),
                        ));
                    }
                    facts.covered.push(edge);
                }
                _ => {
                    if !open.contains_key(&tops[0]) {
                        return Err(bad(
                            "quickSkirt",
                            &format!(
                                "skirt face {index}: its surface corner is on no open surface edge"
                            ),
                        ));
                    }
                }
            }
            // Open vertices within STEPS open edges of the face's surface corners, in
            // breadth-first order (`seen` deduplicates).
            let mut seen: HashSet<CanonicalPoint> = tops.iter().copied().collect();
            let mut near = tops.clone();
            let mut ring = tops;
            for _ in 0..STEPS {
                let mut next = Vec::new();
                for key in &ring {
                    for &w in open.get(key).into_iter().flatten() {
                        work.charge(1)?;
                        if seen.insert(w) {
                            next.push(w);
                        }
                    }
                }
                near.extend_from_slice(&next);
                ring = next;
            }
            for k in (0..3).filter(|&k| !on[k]) {
                let p = face[k].1;
                let mut found = false;
                for key in &near {
                    work.charge(TEST_UNITS)?;
                    let q = self.corners[key];
                    if (0..3).map(|a| (p[a] - q[a]).powi(2)).sum::<f64>().sqrt() <= reach {
                        found = true;
                        break;
                    }
                }
                if !found {
                    return Err(bad(
                        "quickSkirt",
                        &format!(
                            "skirt face {index} has a bottom corner farther than skirtLength {} (plus slack) from every open surface vertex within {STEPS} open edges of its surface corners",
                            self.quick.skirt
                        ),
                    ));
                }
            }
            index = index.saturating_add(1);
        }
        Ok(facts)
    }
}

/// The tileset's `rustyTiles.coarseMode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    /// `"quick"`: every coarse content tile is quick.
    Quick,
    /// `"ideal"`: quick tiles (ideal mode's fallbacks and the cells above them) form an
    /// upward-closed region holding at least one tile.
    Ideal,
}

/// Quick tiles: their count and skirt faces (`interfaceCensus.quickTiles`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct QuickCensus {
    pub(super) tiles: u64,
    pub(super) skirt_faces: u64,
}

impl Store {
    /// The root tileset's `asset.extras.rustyTiles.coarseMode`: absent, or the string
    /// "quick" or "ideal" in an HLOD tileset.
    pub(in crate::validate) fn expect_coarse_mode(
        &mut self,
        tileset: &serde_json::Value,
        hlod: bool,
    ) -> Result<(), Error> {
        let Some(mode) = tileset["asset"]["extras"]["rustyTiles"].get("coarseMode") else {
            return Ok(());
        };
        if !hlod {
            return Err(bad(
                "quickDeclaration",
                "coarseMode is declared outside an HLOD tileset",
            ));
        }
        self.coarse_mode = Some(match mode.as_str() {
            Some("quick") => Mode::Quick,
            Some("ideal") => Mode::Ideal,
            _ => {
                return Err(bad(
                    "quickDeclaration",
                    "tileset.json coarseMode is not the string \"quick\" or \"ideal\"",
                ))
            }
        });
        Ok(())
    }

    fn quick_tables(&self) -> Result<(), Error> {
        self.connection
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS quick(rank INTEGER PRIMARY KEY,surface INTEGER NOT NULL,skirt REAL NOT NULL);
                 CREATE TABLE IF NOT EXISTS quick_tiles(tile INTEGER PRIMARY KEY,skirt REAL NOT NULL);",
            )
            .map_err(sql)
    }

    /// Records an admitted payload declaration, only under the tileset's `coarseMode`.
    /// The tables are created at the first one, so archives without a quick payload keep
    /// their store unchanged.
    pub(super) fn record_quick(&mut self, rank: u64, quick: Quick) -> Result<(), Error> {
        if self.coarse_mode.is_none() {
            return Err(bad(
                "quickDeclaration",
                "a payload declares coarse but tileset.json does not declare rustyTiles.coarseMode",
            ));
        }
        if self.quick_payloads == 0 {
            self.quick_tables()?;
        }
        self.quick_payloads += 1;
        self.connection
            .execute(
                "INSERT INTO quick VALUES(?,?,?)",
                rusqlite::params![integer(rank)?, integer(quick.surface)?, quick.skirt],
            )
            .map_err(sql)?;
        Ok(())
    }

    /// Resolves every quick declaration per tile, once, before any coarse check reads it:
    /// no payload of the archive declares recovery, no leaf declares one and every payload of
    /// a tile declares the same. Fills `quick_tiles`, checks the region rule, then that
    /// every coarse content tile is quick ("quick") or that one is ("ideal").
    pub(super) fn resolve_quick(&self, effort: &Effort) -> Result<QuickCensus, Error> {
        let mut census = QuickCensus::default();
        let Some(mode) = self.coarse_mode else {
            return Ok(census);
        };
        self.quick_tables()?;
        // One scan of the references, as the archive's other EXISTS scans.
        effort.charge(SEEK_UNITS)?;
        let recovering: Option<i64> = self
            .connection
            .query_row(
                "SELECT min(r.tile) FROM refs r JOIN payloads p ON p.rank=r.rank WHERE p.recovery=1",
                [],
                |r| r.get(0),
            )
            .map_err(sql)?;
        if let Some(tile) = recovering {
            return Err(bad(
                "quickRegion",
                &format!(
                    "tile {tile} declares descendantRecovery in an archive declaring coarseMode: no producer writes both"
                ),
            ));
        }
        let mut query = self
            .connection
            .prepare(
                "SELECT r.tile,t.leaf,count(q.rank),count(*),min(q.surface),max(q.surface),
                    min(q.skirt),max(q.skirt),sum(p.triangles-q.surface)
                 FROM refs r JOIN tiles t ON t.id=r.tile JOIN payloads p ON p.rank=r.rank
                 LEFT JOIN quick q ON q.rank=r.rank
                 WHERE r.tile IN (SELECT r2.tile FROM refs r2 JOIN quick q2 ON q2.rank=r2.rank)
                 GROUP BY r.tile ORDER BY r.tile",
            )
            .map_err(sql)?;
        let mut insert = self
            .connection
            .prepare("INSERT INTO quick_tiles VALUES(?,?)")
            .map_err(sql)?;
        let mut rows = query.query([]).map_err(sql)?;
        while let Some(row) = rows.next().map_err(sql)? {
            let references: i64 = row.get(3).map_err(sql)?;
            effort.charge(
                usize::try_from(references)
                    .map_err(|_| super::super::refused())?
                    .saturating_mul(super::ROW_UNITS),
            )?;
            let tile: i64 = row.get(0).map_err(sql)?;
            if row.get::<_, bool>(1).map_err(sql)? {
                return Err(bad(
                    "quickDeclaration",
                    &format!("leaf tile {tile} declares a quick coarse tile"),
                ));
            }
            let declared: i64 = row.get(2).map_err(sql)?;
            let (n, skirt): (i64, f64) = (row.get(4).map_err(sql)?, row.get(6).map_err(sql)?);
            if declared != references
                || n != row.get::<_, i64>(5).map_err(sql)?
                || skirt != row.get::<_, f64>(7).map_err(sql)?
            {
                return Err(bad(
                    "quickDeclaration",
                    &format!("tile {tile}: payloads disagree"),
                ));
            }
            insert
                .execute(rusqlite::params![tile, skirt])
                .map_err(sql)?;
            census.tiles += 1;
            census.skirt_faces = census
                .skirt_faces
                .saturating_add(u64::try_from(row.get::<_, i64>(8).map_err(sql)?).unwrap_or(0));
        }
        drop(rows);
        self.quick_region(effort)?;
        match mode {
            Mode::Quick => self.all_quick(effort)?,
            Mode::Ideal if census.tiles == 0 => {
                return Err(bad(
                    "quickDeclaration",
                    "tileset.json declares coarseMode \"ideal\" but no coarse tile is quick: it declares a fallback that did not occur",
                ))
            }
            Mode::Ideal => {}
        }
        Ok(census)
    }

    /// `quickRegion`: the nearest content ancestor of every quick tile is quick. One seek per
    /// ancestor walked (placeholders and content-less cells are passed over).
    fn quick_region(&self, effort: &Effort) -> Result<(), Error> {
        let mut quick = self
            .connection
            .prepare("SELECT tile FROM quick_tiles ORDER BY tile")
            .map_err(sql)?;
        let mut up = self
            .connection
            .prepare_cached(
                "SELECT t.parent,EXISTS(SELECT 1 FROM refs r WHERE r.tile=t.parent),
                    EXISTS(SELECT 1 FROM quick_tiles q WHERE q.tile=t.parent)
                 FROM tiles t WHERE t.id=?1",
            )
            .map_err(sql)?;
        let mut rows = quick.query([]).map_err(sql)?;
        while let Some(row) = rows.next().map_err(sql)? {
            let tile: i64 = row.get(0).map_err(sql)?;
            let mut at = tile;
            loop {
                effort.charge(SEEK_UNITS)?;
                let (parent, content, quick): (Option<i64>, bool, bool) = up
                    .query_row([at], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                    .map_err(sql)?;
                let Some(parent) = parent else { break };
                if content {
                    if !quick {
                        return Err(bad(
                            "quickRegion",
                            &format!(
                                "quick tile {tile}: its nearest content ancestor {parent} is not quick"
                            ),
                        ));
                    }
                    break;
                }
                at = parent;
            }
        }
        Ok(())
    }

    /// Under the tileset's quick declaration every coarse content tile (content with content
    /// below) is quick. One row and two seeks per coarse content tile.
    fn all_quick(&self, effort: &Effort) -> Result<(), Error> {
        let mut query = self
            .connection
            .prepare(
                "SELECT t.id,EXISTS(SELECT 1 FROM quick_tiles q WHERE q.tile=t.id) FROM tiles t
                 WHERE t.leaf=0 AND EXISTS(SELECT 1 FROM refs r WHERE r.tile=t.id) ORDER BY t.id",
            )
            .map_err(sql)?;
        let mut rows = query.query([]).map_err(sql)?;
        while let Some(row) = rows.next().map_err(sql)? {
            effort.charge(super::ROW_UNITS.saturating_add(SEEK_UNITS))?;
            if !row.get::<_, bool>(1).map_err(sql)? {
                let tile: i64 = row.get(0).map_err(sql)?;
                return Err(bad(
                    "quickDeclaration",
                    &format!(
                        "tileset.json declares coarseMode \"quick\" but coarse tile {tile} does not declare coarse"
                    ),
                ));
            }
        }
        Ok(())
    }

    /// A coarse tile's declared skirt length when it is quick: one seek, only in an archive
    /// declaring `coarseMode`.
    pub(super) fn quick_skirt(&self, tile: i64, effort: &Effort) -> Result<Option<f64>, Error> {
        if self.coarse_mode.is_none() {
            return Ok(None);
        }
        effort.charge(SEEK_UNITS)?;
        self.connection
            .prepare_cached("SELECT skirt FROM quick_tiles WHERE tile=?1")
            .map_err(sql)?
            .query_row([tile], |r| r.get(0))
            .optional()
            .map_err(sql)
    }

    /// One quick tile's merged surface: `L <= 2 G (1 + 2^-20) + 4 ulp32(M)`, and its open
    /// surface edges between two border keys that no skirt face runs in reverse (the census).
    /// One seek for the tile, and at most two per open vertex tested.
    pub(super) fn quick_tile(
        &self,
        tile: i64,
        length: f64,
        surface: &Surface,
        effort: &Effort,
    ) -> Result<u64, Error> {
        effort.charge(SEEK_UNITS)?;
        let (g, last): (Option<f64>, i64) = self
            .connection
            .prepare_cached("SELECT error,last FROM tiles WHERE id=?1")
            .map_err(sql)?
            .query_row([tile], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(sql)?;
        let g = g.unwrap_or(0.);
        let empty = Facts::default();
        let facts = surface.quick.as_ref().unwrap_or(&empty);
        if length > 2. * g * SLACK + absolute(facts.extent) {
            return Err(bad(
                "quickSkirt",
                &format!("tile {tile}: skirtLength {length} exceeds 2 G = {}", 2. * g),
            ));
        }
        let covered: HashSet<CanonicalEdge> = facts.covered.iter().copied().collect();
        let mut border: HashMap<CanonicalPoint, bool> = HashMap::new();
        let mut uncovered = 0u64;
        for (edge, e) in &surface.edges {
            effort.charge(1)?;
            if e.forward.saturating_add(e.reverse) != 1 || covered.contains(edge) {
                continue;
            }
            let mut both = true;
            for key in [edge.0, edge.1] {
                let held = match border.get(&key) {
                    Some(&held) => held,
                    None => {
                        effort.charge(SEEK_UNITS)?;
                        let held = self.outside_leaf(key, tile, last, effort)?;
                        border.insert(key, held);
                        held
                    }
                };
                if !held {
                    both = false;
                    break;
                }
            }
            uncovered += u64::from(both);
        }
        Ok(uncovered)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        point_bytes, replay_units,
        tests::{budget, effort_for_tests, pack_fixture, store},
        Incidence, Matrix, IDENTITY,
    };
    use super::*;

    fn parse(coarse: &str) -> Result<Option<Quick>, Error> {
        let doc = format!(r#"{{"asset":{{"extras":{{"rustyTiles":{{"coarse":{coarse}}}}}}}}}"#);
        let raw: &RawValue = serde_json::from_str(&doc).unwrap();
        declared(raw)
    }

    #[test]
    fn the_declaration_has_exactly_its_three_fields() {
        let quick = |n, skirt| Some(Quick { surface: n, skirt });
        assert_eq!(
            parse(r#"{"mode":"quick","surfaceTriangles":3,"skirtLength":0.5}"#).unwrap(),
            quick(3, 0.5)
        );
        assert_eq!(
            parse(r#"{"skirtLength":0,"surfaceTriangles":1,"mode":"quick"}"#).unwrap(),
            quick(1, 0.)
        );
        let raw: &RawValue = serde_json::from_str(r#"{"asset":{"version":"2.0"}}"#).unwrap();
        assert_eq!(declared(raw).unwrap(), None);
        for bad in [
            r#"{"mode":"ideal","surfaceTriangles":3,"skirtLength":0.5}"#,
            r#"{"mode":"quick","surfaceTriangles":0,"skirtLength":0.5}"#,
            r#"{"mode":"quick","surfaceTriangles":3.0,"skirtLength":0.5}"#,
            r#"{"mode":"quick","surfaceTriangles":-3,"skirtLength":0.5}"#,
            r#"{"mode":"quick","surfaceTriangles":"3","skirtLength":0.5}"#,
            r#"{"mode":"quick","surfaceTriangles":3,"skirtLength":-0.5}"#,
            r#"{"mode":"quick","surfaceTriangles":3,"skirtLength":1e999}"#,
            r#"{"mode":"quick","surfaceTriangles":3,"skirtLength":"0.5"}"#,
            r#"{"mode":"quick","surfaceTriangles":3}"#,
            r#"{"mode":"quick","surfaceTriangles":3,"skirtLength":0.5,"extra":1}"#,
            r#"{"mode":"quick","mode":"quick","surfaceTriangles":3,"skirtLength":0.5}"#,
            "null",
            "[]",
        ] {
            let error = parse(bad).unwrap_err().to_string();
            assert!(error.contains("quickDeclaration"), "{bad}: {error}");
        }
    }

    #[test]
    fn the_surface_count_and_skirt_length_bound_the_payload() {
        let q = |surface, skirt| Quick { surface, skirt };
        assert!(admit(q(5, 0.), 4)
            .unwrap_err()
            .to_string()
            .contains("quickDeclaration"));
        admit(q(4, 0.), 4).unwrap();
        assert!(admit(q(4, 0.), 6)
            .unwrap_err()
            .to_string()
            .contains("quickSkirt"));
        admit(q(4, 0.1), 6).unwrap();
    }

    #[test]
    fn ulp32_is_the_f32_spacing_at_the_magnitude() {
        let p = |e: i32| 2f64.powi(e);
        assert_eq!(ulp32(1.), p(-23));
        assert_eq!(ulp32(1.999), p(-23));
        assert_eq!(ulp32(2.), p(-22));
        assert_eq!(ulp32(p(20) + 3.), p(-3));
        assert_eq!(ulp32(p(-126)), p(-149));
        assert_eq!(ulp32(p(-127)), p(-149));
        assert_eq!(ulp32(0.), p(-149));
    }

    type Face = [Point; 3];
    /// The two faces of the rectangle [0, 4] x [0, 1] (z = 0).
    const TOP: [Face; 2] = [
        [[0., 0., 0.], [4., 0., 0.], [4., 1., 0.]],
        [[0., 0., 0.], [4., 1., 0.], [0., 1., 0.]],
    ];
    fn down(p: Point, length: f64) -> Point {
        [p[0], p[1], p[2] - length]
    }
    /// The rectangle's skirt `length` below its open edges: [b, a, a'] and [b, a', b'].
    fn skirt(length: f64) -> Vec<Face> {
        let corners = [[0., 0., 0.], [4., 0., 0.], [4., 1., 0.], [0., 1., 0.]];
        (0..4)
            .flat_map(|i| {
                let (a, b) = (corners[i], corners[(i + 1) % 4]);
                [
                    [b, a, down(a, length)],
                    [b, down(a, length), down(b, length)],
                ]
            })
            .collect()
    }
    /// `k` unit squares along +X (z = 0), and their open border loop in the surface's
    /// direction: (0,0) .. (k,0), (k,1) .. (0,1).
    fn strip(k: u32) -> (Vec<Face>, Vec<Point>) {
        let mut faces = Vec::new();
        for i in 0..k {
            let x = f64::from(i);
            faces.push([[x, 0., 0.], [x + 1., 0., 0.], [x + 1., 1., 0.]]);
            faces.push([[x, 0., 0.], [x + 1., 1., 0.], [x, 1., 0.]]);
        }
        let mut chain: Vec<Point> = (0..=k).map(|i| [f64::from(i), 0., 0.]).collect();
        chain.extend((0..=k).rev().map(|i| [f64::from(i), 1., 0.]));
        (faces, chain)
    }
    /// The producer's fan skirt along a closed chain: runs of `run` edges share their first
    /// vertex's bottom, each closed by a connector to its last vertex's bottom.
    fn fan(chain: &[Point], run: usize, length: f64) -> Vec<Face> {
        let n = chain.len();
        let mut out = Vec::new();
        let mut start = 0;
        while start < n {
            let end = (start + run).min(n);
            let bottom = down(chain[start], length);
            for j in start..end {
                out.push([chain[(j + 1) % n], chain[j], bottom]);
            }
            let last = chain[end % n];
            out.push([last, bottom, down(last, length)]);
            start = end;
        }
        out
    }
    fn payload(faces: &[Face], n: usize, length: f64) -> Vec<u8> {
        let bin: Vec<u8> = faces
            .iter()
            .flatten()
            .flatten()
            .flat_map(|v| (*v as f32).to_le_bytes())
            .collect();
        let doc = serde_json::json!({"asset":{"version":"2.0","extras":{"rustyTiles":{"coarse":
            {"mode":"quick","surfaceTriangles":n,"skirtLength":length}}}},
            "scene":0,"scenes":[{"nodes":[0]}],"nodes":[{"mesh":0}],
            "meshes":[{"primitives":[{"attributes":{"POSITION":0}}]}],
            "accessors":[{"bufferView":0,"componentType":5126,"type":"VEC3","count":faces.len()*3}],
            "bufferViews":[{"buffer":0,"byteLength":bin.len()}],"buffers":[{"byteLength":bin.len()}]});
        pack_fixture(doc, bin)
    }
    fn replay_n(faces: &[Face], n: usize, length: f64, frame: Matrix) -> Result<Surface, Error> {
        replay_units(
            &payload(faces, n, length),
            frame,
            1 << 20,
            budget(),
            0,
            true,
        )
        .map(|(surface, _)| surface)
    }
    fn replay(faces: &[Face], length: f64, frame: Matrix) -> Result<Surface, Error> {
        replay_n(faces, 2, length, frame)
    }
    fn skirt_refused(r: Result<Surface, Error>, reason: &str) {
        let error = r.unwrap_err().to_string();
        assert!(
            error.contains("quickSkirt") && error.contains(reason),
            "{error}"
        );
    }

    #[test]
    fn a_skirt_hangs_within_its_length_of_an_open_surface_edge() {
        let surface = replay(&[&TOP[..], &skirt(0.5)].concat(), 0.5, IDENTITY).unwrap();
        // The skirt never reaches the surface the other families read.
        assert_eq!((surface.faces.len(), surface.triangles), (2, 2));
        assert_eq!(surface.points.len(), 4);
        // Every open edge is covered by a reversed skirt face; corners reach 4.
        let facts = surface.quick.unwrap();
        assert_eq!((facts.covered.len(), facts.extent), (4, 4.));
        // Measured in the decoded frame, before placement: scaled by 4 when placed.
        let mut scaled = IDENTITY;
        for k in [0, 5, 10] {
            scaled[k] = 4.;
        }
        replay(&[&TOP[..], &skirt(0.5)].concat(), 0.5, scaled).unwrap();
        // One bottom 0.75 below its top: beyond L = 0.5 from every open edge vertex.
        let mut deep = skirt(0.5);
        deep[0][2][2] = -0.75;
        skirt_refused(
            replay(&[&TOP[..], &deep].concat(), 0.5, IDENTITY),
            "farther than",
        );
        // The same skirt under a declared L of 0.75 passes.
        replay(&[&TOP[..], &deep].concat(), 0.75, IDENTITY).unwrap();
        // A skirt face whose corners are all surface vertices.
        let flat = [&TOP[..], &skirt(0.5), &[[TOP[0][1], TOP[0][0], TOP[1][2]]]].concat();
        skirt_refused(replay(&flat, 0.5, IDENTITY), "every corner on the surface");
        // A skirt face with no surface corner.
        let loose = [
            &TOP[..],
            &skirt(0.5),
            &[[
                down(TOP[0][0], 0.5),
                down(TOP[0][1], 0.5),
                down(TOP[0][2], 0.5),
            ]],
        ]
        .concat();
        skirt_refused(replay(&loose, 0.5, IDENTITY), "no surface corner");
    }

    #[test]
    fn two_surface_corners_are_an_open_edge_run_in_reverse() {
        // The rectangle's diagonal (0,0)-(4,1) is interior: two surface faces use it.
        let diagonal = [&TOP[..], &[[TOP[0][2], TOP[0][0], down(TOP[0][0], 0.5)]]].concat();
        skirt_refused(replay(&diagonal, 0.5, IDENTITY), "not an open surface edge");
        // Along the open edge (0,0) -> (4,0) in the surface's own direction.
        let along = [&TOP[..], &[[TOP[0][0], TOP[0][1], down(TOP[0][0], 0.5)]]].concat();
        skirt_refused(replay(&along, 0.5, IDENTITY), "not reversed");
        // Two faces opposite each other: no open edge at all.
        let closed = [
            [[0., 0., 0.], [1., 0., 0.], [0., 1., 0.]],
            [[1., 0., 0.], [0., 0., 0.], [0., 1., 0.]],
            [[0., 0., 0.], [1., 0., 0.], [0., 0., -0.5]],
        ];
        skirt_refused(replay(&closed, 0.5, IDENTITY), "not an open surface edge");
    }

    #[test]
    fn a_connector_hangs_from_an_open_vertex() {
        // A square fanned around its interior centre c.
        let c = [1., 1., 0.];
        let corners = [[0., 0., 0.], [2., 0., 0.], [2., 2., 0.], [0., 2., 0.]];
        let square: Vec<Face> = (0..4)
            .map(|i| [corners[i], corners[(i + 1) % 4], c])
            .collect();
        let hung = fan(&corners, 4, 0.5);
        replay_n(&[&square[..], &hung].concat(), 4, 0.5, IDENTITY).unwrap();
        let interior = [
            &square[..],
            &hung,
            &[[c, down(corners[0], 0.5), down(corners[1], 0.5)]],
        ]
        .concat();
        skirt_refused(
            replay_n(&interior, 4, 0.5, IDENTITY),
            "surface corner is on no open surface edge",
        );
    }

    #[test]
    fn a_fan_bottom_hangs_at_most_four_open_edges_away() {
        let (surface, chain) = strip(6);
        let n = surface.len();
        // The producer's runs of four edges, and of one.
        for run in [4, 1] {
            let s = replay_n(
                &[&surface[..], &fan(&chain, run, 0.5)].concat(),
                n,
                0.5,
                IDENTITY,
            )
            .unwrap();
            assert_eq!(s.quick.unwrap().covered.len(), chain.len());
        }
        // A run of six: its last face is five open edges from the run's first vertex.
        skirt_refused(
            replay_n(
                &[&surface[..], &fan(&chain, 6, 0.5)].concat(),
                n,
                0.5,
                IDENTITY,
            ),
            "within 4 open edges",
        );
        // A bottom within L of nothing.
        let mut lost = fan(&chain, 4, 0.5);
        lost[0][2] = [-3., -3., -3.];
        skirt_refused(
            replay_n(&[&surface[..], &lost].concat(), n, 0.5, IDENTITY),
            "farther than",
        );
    }

    #[test]
    fn the_absolute_slack_follows_the_largest_coordinate() {
        // Far from the origin (|x| ~ 2^20, f32 spacing 1/8): a bottom 0.8 below its top
        // is within L = 0.5 plus 4 ulp32 = 0.5; 1.1 below is not.
        let shift = |f: &Face| f.map(|p| [p[0] + 1_048_576., p[1], p[2]]);
        let top: Vec<Face> = TOP.iter().map(shift).collect();
        let mut hung: Vec<Face> = skirt(0.5).iter().map(shift).collect();
        hung[0][2][2] = -0.8;
        replay(&[&top[..], &hung].concat(), 0.5, IDENTITY).unwrap();
        hung[0][2][2] = -1.1;
        skirt_refused(
            replay(&[&top[..], &hung].concat(), 0.5, IDENTITY),
            "farther than",
        );
        // Near the origin the same 0.8 is refused.
        let mut near = skirt(0.5);
        near[0][2][2] = -0.8;
        skirt_refused(
            replay(&[&TOP[..], &near].concat(), 0.5, IDENTITY),
            "farther than",
        );
    }

    /// Root 0 (rank 0) over coarse 1 (rank 1) over leaf 2 (rank 2), and leaf 3 (rank 3)
    /// under the root; each coarse G is 1. The tileset declares `mode`; `recovery` ranks
    /// declare descendant recovery.
    fn hierarchy_in(mode: Mode, recovery: &[u64]) -> (Store, Effort) {
        let mut s = store();
        s.coarse_mode = Some(mode);
        for (id, parent) in [(0, None), (1, Some(0)), (2, Some(1)), (3, Some(0))] {
            s.tile(id, parent, IDENTITY).unwrap();
            s.kind(id, None, false, if id < 2 { 1. } else { 0. }, None)
                .unwrap();
            s.reference(id, id).unwrap();
            s.payload(id, true, id >= 2).unwrap();
        }
        s.materialize().unwrap();
        s.connection
            .execute("UPDATE payloads SET triangles=10", [])
            .unwrap();
        for &rank in recovery {
            s.connection
                .execute(
                    "UPDATE payloads SET recovery=1 WHERE rank=?",
                    [integer(rank).unwrap()],
                )
                .unwrap();
        }
        let effort = effort_for_tests();
        s.hierarchy(&effort).unwrap();
        (s, effort)
    }
    fn hierarchy(recovery: &[u64]) -> (Store, Effort) {
        hierarchy_in(Mode::Quick, recovery)
    }
    /// `quick` ranks declare (2, `skirt`).
    fn region_in(mode: Mode, quick: &[(u64, f64)], recovery: &[u64]) -> Result<QuickCensus, Error> {
        let (mut s, effort) = hierarchy_in(mode, recovery);
        for &(rank, skirt) in quick {
            s.record_quick(rank, Quick { surface: 2, skirt })?;
        }
        s.resolve_quick(&effort)
    }
    fn region(quick: &[(u64, f64)], recovery: &[u64]) -> Result<QuickCensus, Error> {
        region_in(Mode::Quick, quick, recovery)
    }
    fn refused<T: std::fmt::Debug>(r: Result<T, Error>, family: &str, reason: &str) {
        let error = r.unwrap_err().to_string();
        assert!(error.contains(family) && error.contains(reason), "{error}");
    }

    #[test]
    fn the_tileset_declaration_binds_every_coarse_tile() {
        // A payload declaration needs the tileset's.
        let mut s = store();
        s.materialize().unwrap();
        refused(
            s.record_quick(
                0,
                Quick {
                    surface: 2,
                    skirt: 0.5,
                },
            ),
            "quickDeclaration",
            "tileset.json does not declare",
        );
        let mode = |m: serde_json::Value| serde_json::json!({"asset":{"extras":{"rustyTiles":{"lod":"hlod","coarseMode":m}}}});
        let mut s = store();
        s.expect_coarse_mode(&serde_json::json!({"asset":{}}), true)
            .unwrap();
        assert_eq!(s.coarse_mode, None);
        for bad in [
            serde_json::json!("mixed"),
            serde_json::json!("Quick"),
            serde_json::json!(1),
            serde_json::Value::Null,
        ] {
            refused(
                s.expect_coarse_mode(&mode(bad), true),
                "quickDeclaration",
                "not the string",
            );
        }
        refused(
            s.expect_coarse_mode(&mode(serde_json::json!("quick")), false),
            "quickDeclaration",
            "outside an HLOD tileset",
        );
        s.expect_coarse_mode(&mode(serde_json::json!("quick")), true)
            .unwrap();
        assert_eq!(s.coarse_mode, Some(Mode::Quick));
        s.expect_coarse_mode(&mode(serde_json::json!("ideal")), true)
            .unwrap();
        assert_eq!(s.coarse_mode, Some(Mode::Ideal));
        // Under it, every coarse content tile is quick.
        refused(
            region(&[], &[]),
            "quickDeclaration",
            "coarse tile 0 does not declare",
        );
        refused(
            region(&[(0, 0.5)], &[]),
            "quickDeclaration",
            "coarse tile 1 does not declare",
        );
    }

    #[test]
    fn quick_tiles_resolve_once_and_stay_inside_a_quick_region() {
        assert_eq!(
            region(&[(0, 0.5), (1, 0.5)], &[]).unwrap(),
            QuickCensus {
                tiles: 2,
                skirt_faces: 16
            }
        );
        // An ideal root over a quick tile.
        refused(region(&[(1, 0.5)], &[]), "quickRegion", "0 is not quick");
        // No payload of a declared archive declares recovery: a recovering root over a
        // quick tile, a quick root, or an ideal tile away from any quick one.
        for (quick, recovery) in [
            (&[(1, 0.5)][..], 0),
            (&[(0, 0.5), (1, 0.5)][..], 0),
            (&[(0, 0.5), (1, 0.5)][..], 3),
        ] {
            refused(
                region(quick, &[recovery]),
                "quickRegion",
                &format!("tile {recovery} declares descendantRecovery in an archive declaring coarseMode"),
            );
        }
        refused(
            region(&[(0, 0.5), (1, 0.5), (2, 0.)], &[]),
            "quickDeclaration",
            "leaf tile 2",
        );
    }

    #[test]
    fn an_ideal_archive_holds_an_upward_closed_quick_region_of_at_least_one_tile() {
        let ideal =
            |quick: &[(u64, f64)], recovery: &[u64]| region_in(Mode::Ideal, quick, recovery);
        // A fallback at tile 1 and the quick root above it; or only the root.
        assert_eq!(
            ideal(&[(0, 0.5), (1, 0.5)], &[]).unwrap(),
            QuickCensus {
                tiles: 2,
                skirt_faces: 16
            }
        );
        assert_eq!(ideal(&[(0, 0.5)], &[]).unwrap().tiles, 1);
        // An ideal root over a quick tile; no quick tile at all; recovery.
        refused(ideal(&[(1, 0.5)], &[]), "quickRegion", "0 is not quick");
        refused(
            ideal(&[], &[]),
            "quickDeclaration",
            "declares coarseMode \"ideal\" but no coarse tile is quick",
        );
        refused(
            ideal(&[(0, 0.5), (1, 0.5)], &[3]),
            "quickRegion",
            "tile 3 declares descendantRecovery",
        );
        // The payload rules are the quick archive's.
        refused(
            ideal(&[(0, 0.5), (1, 0.5), (2, 0.)], &[]),
            "quickDeclaration",
            "leaf tile 2",
        );
    }

    #[test]
    fn the_skirt_length_is_at_most_twice_g_plus_the_absolute_slack() {
        let bound = |length: f64, extent: f64| {
            let (mut s, effort) = hierarchy(&[]);
            for rank in [0, 1] {
                s.record_quick(
                    rank,
                    Quick {
                        surface: 2,
                        skirt: length,
                    },
                )
                .unwrap();
            }
            s.resolve_quick(&effort).unwrap();
            assert_eq!(s.quick_skirt(1, &effort).unwrap(), Some(length));
            assert_eq!(s.quick_skirt(2, &effort).unwrap(), None);
            let surface = Surface {
                quick: Some(Facts {
                    extent,
                    covered: Vec::new(),
                }),
                ..Default::default()
            };
            s.quick_tile(1, length, &surface, &effort)
        };
        // G = 1: L <= 2 (1 + 2^-20) + 4 ulp32(M).
        assert_eq!(bound(2., 4.).unwrap(), 0);
        refused(bound(2.0001, 4.), "quickSkirt", "exceeds 2 G");
        // |coordinates| up to 2^20 (f32 spacing 1/8) add 0.5.
        bound(2.45, 1_048_576.).unwrap();
        refused(bound(2.55, 1_048_576.), "quickSkirt", "exceeds 2 G");
    }

    #[test]
    fn uncovered_border_edges_are_counted_not_refused() {
        let (mut s, effort) = hierarchy(&[]);
        for rank in [0, 1] {
            s.record_quick(
                rank,
                Quick {
                    surface: 2,
                    skirt: 0.5,
                },
            )
            .unwrap();
        }
        s.resolve_quick(&effort).unwrap();
        // Tile 1 spans preorder 1..=2: keys held by leaf 3 are its border, leaf 2's are not.
        let key = |x: f32| [x.to_bits(), 0, 0];
        let (a, b, c) = (key(1.), key(2.), key(3.));
        for (k, tile) in [(a, 3), (b, 3), (c, 2)] {
            s.connection
                .execute(
                    "INSERT INTO leaf_points VALUES(?,?)",
                    rusqlite::params![point_bytes(k), tile],
                )
                .unwrap();
        }
        let open = Incidence {
            forward: 1,
            reverse: 0,
        };
        let census = |covered: Vec<CanonicalEdge>| {
            let surface = Surface {
                edges: [((a, b), open), ((b, c), open), ((a, c), open)]
                    .into_iter()
                    .collect(),
                quick: Some(Facts {
                    extent: 1.,
                    covered,
                }),
                ..Default::default()
            };
            s.quick_tile(1, 0.5, &surface, &effort).unwrap()
        };
        assert_eq!(census(Vec::new()), 1);
        assert_eq!(census(vec![(a, b)]), 0);
    }

    #[test]
    fn every_reference_of_a_quick_tile_declares_the_same() {
        for (second, ok) in [(Some(0.5), true), (Some(0.25), false), (None, false)] {
            let mut s = store();
            s.tile(0, None, IDENTITY).unwrap();
            s.tile(1, Some(0), IDENTITY).unwrap();
            s.kind(0, None, false, 1., None).unwrap();
            for (tile, rank) in [(0, 0), (0, 1), (1, 2)] {
                s.reference(tile, rank).unwrap();
                s.payload(rank, true, rank == 2).unwrap();
            }
            s.materialize().unwrap();
            s.coarse_mode = Some(Mode::Quick);
            let effort = effort_for_tests();
            s.hierarchy(&effort).unwrap();
            s.record_quick(
                0,
                Quick {
                    surface: 2,
                    skirt: 0.5,
                },
            )
            .unwrap();
            if let Some(skirt) = second {
                s.record_quick(1, Quick { surface: 2, skirt }).unwrap();
            }
            let result = s.resolve_quick(&effort);
            if ok {
                assert_eq!(result.unwrap().tiles, 1);
            } else {
                assert!(result
                    .unwrap_err()
                    .to_string()
                    .contains("tile 0: payloads disagree"));
            }
        }
    }
}
