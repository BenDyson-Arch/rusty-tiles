//! Quick coarse tiles (`mesh --coarseMode quick`). A quick payload declares
//! `asset.extras.rustyTiles.coarse` {mode "quick", surfaceTriangles n, skirtLength L}: its
//! triangles in scene order (nodes, primitives, index order) are `[0, n)` surface and
//! `[n, total)` skirt. A quick tile has no border contract, so the exact-seam families
//! (`border`, its images in the pairwise depth rules, `seamOwner` and the contracted arcs of
//! `equal_directions`) do not apply to it; every other coarse family reads its surface only.
//! `triangleCap`, identity, texture and recovery keep reading every triangle.
//!
//! - `quickDeclaration`: the declaration's exact shape, `1 <= n <=` the payload's triangles,
//!   no declaration on a leaf, and one declaration for every payload of a tile.
//! - `quickSkirt`: `L <= 2 G (1 + 2^-20)`; `L > 0` when skirt faces exist; every skirt face
//!   has a corner that is no surface face's key (a bottom corner); every bottom corner lies
//!   within `L (1 + 2^-20)` of a vertex of an open surface edge (an edge one nondegenerate
//!   surface face uses), measured in the payload's decoded frame before placement, as the
//!   producer measures it. Keys are the common-frame canonical keys of every other check.
//! - `quickRegion`: the nearest content ancestor of a quick tile is quick, or declares
//!   `descendantRecovery`.
use super::{
    bad, canonical, identity, integer, sql, CanonicalPoint, Effort, Error, Point, Store, Surface,
    SEEK_UNITS,
};
use serde_json::value::RawValue;
use std::collections::{HashMap, HashSet};

/// Relative slack on the skirt bounds: the producer measures in f32-decoded positions, this
/// check in the f64 node-chain evaluation of the same decoded values.
const SLACK: f64 = 1. + 1. / (1u64 << 20) as f64;
/// Units per surface corner recorded, per open vertex inserted into the grid, and per
/// bottom-to-vertex distance test (a few hash and float operations each).
const CORNER_UNITS: usize = 4;
const TEST_UNITS: usize = 2;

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

/// One quick placement's surface corners and skirt faces, collected by the coarse replay.
pub(super) struct Skirt {
    quick: Quick,
    /// Faces seen so far, in scene order.
    seen: u64,
    /// Every surface face's corner keys, with a payload-frame position of each.
    corners: HashMap<CanonicalPoint, Point>,
    faces: Vec<[(CanonicalPoint, Point); 3]>,
}

impl Skirt {
    pub(super) fn new(quick: Quick) -> Self {
        Self {
            quick,
            seen: 0,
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
    pub(super) fn check(self, surface: &Surface, work: &mut identity::Work) -> Result<(), Error> {
        if self.faces.is_empty() {
            return Ok(());
        }
        let reach = self.quick.skirt * SLACK;
        // Cells twice the reach: a vertex within reach is in a neighbouring cell whatever
        // the division rounds.
        let cell = |p: Point| p.map(|v| (v / (2. * reach)).floor() as i64);
        let mut grid: HashMap<[i64; 3], Vec<Point>> = HashMap::new();
        let mut open = HashSet::new();
        for (edge, e) in &surface.edges {
            work.charge(1)?;
            if e.forward.saturating_add(e.reverse) != 1 {
                continue;
            }
            for key in [edge.0, edge.1] {
                if open.insert(key) {
                    work.charge(CORNER_UNITS)?;
                    let p = self.corners[&key];
                    grid.entry(cell(p)).or_default().push(p);
                }
            }
        }
        for (i, face) in self.faces.iter().enumerate() {
            let index = self.quick.surface + i as u64;
            let mut bottoms = face
                .iter()
                .filter(|(key, _)| !self.corners.contains_key(key))
                .peekable();
            if bottoms.peek().is_none() {
                return Err(bad(
                    "quickSkirt",
                    &format!("skirt face {index} has every corner on the surface"),
                ));
            }
            for &(_, p) in bottoms {
                let at = cell(p);
                let mut near = false;
                'cells: for dx in -1..=1i64 {
                    for dy in -1..=1i64 {
                        for dz in -1..=1i64 {
                            work.charge(1)?;
                            let key = [
                                at[0].saturating_add(dx),
                                at[1].saturating_add(dy),
                                at[2].saturating_add(dz),
                            ];
                            for q in grid.get(&key).into_iter().flatten() {
                                work.charge(TEST_UNITS)?;
                                let d = (0..3).map(|a| (p[a] - q[a]).powi(2)).sum::<f64>().sqrt();
                                if d <= reach {
                                    near = true;
                                    break 'cells;
                                }
                            }
                        }
                    }
                }
                if !near {
                    return Err(bad(
                        "quickSkirt",
                        &format!(
                            "skirt face {index} has a bottom corner farther than skirtLength {} from every open surface edge",
                            self.quick.skirt
                        ),
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Quick tiles: their count and skirt faces (`interfaceCensus.quickTiles`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct QuickCensus {
    pub(super) tiles: u64,
    pub(super) skirt_faces: u64,
}

impl Store {
    /// Records an admitted payload declaration. The tables are created at the first one, so
    /// archives without a quick payload keep their store unchanged.
    pub(super) fn record_quick(&mut self, rank: u64, quick: Quick) -> Result<(), Error> {
        if self.quick_payloads == 0 {
            self.connection
                .execute_batch(
                    "CREATE TABLE quick(rank INTEGER PRIMARY KEY,surface INTEGER NOT NULL,skirt REAL NOT NULL);
                     CREATE TABLE quick_tiles(tile INTEGER PRIMARY KEY);",
                )
                .map_err(sql)?;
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
    /// no leaf declares one, every payload of a tile declares the same, and its skirt is at
    /// most 2 G. Fills `quick_tiles`, then checks the region rule.
    pub(super) fn resolve_quick(&self, effort: &Effort) -> Result<QuickCensus, Error> {
        let mut census = QuickCensus::default();
        if self.quick_payloads == 0 {
            return Ok(census);
        }
        let mut query = self
            .connection
            .prepare(
                "SELECT r.tile,t.leaf,t.error,count(q.rank),count(*),min(q.surface),max(q.surface),
                    min(q.skirt),max(q.skirt),sum(p.triangles-q.surface)
                 FROM refs r JOIN tiles t ON t.id=r.tile JOIN payloads p ON p.rank=r.rank
                 LEFT JOIN quick q ON q.rank=r.rank
                 WHERE r.tile IN (SELECT r2.tile FROM refs r2 JOIN quick q2 ON q2.rank=r2.rank)
                 GROUP BY r.tile ORDER BY r.tile",
            )
            .map_err(sql)?;
        let mut insert = self
            .connection
            .prepare("INSERT INTO quick_tiles VALUES(?)")
            .map_err(sql)?;
        let mut rows = query.query([]).map_err(sql)?;
        while let Some(row) = rows.next().map_err(sql)? {
            let references: i64 = row.get(4).map_err(sql)?;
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
            let declared: i64 = row.get(3).map_err(sql)?;
            let (n, skirt): (i64, f64) = (row.get(5).map_err(sql)?, row.get(7).map_err(sql)?);
            if declared != references
                || n != row.get::<_, i64>(6).map_err(sql)?
                || skirt != row.get::<_, f64>(8).map_err(sql)?
            {
                return Err(bad(
                    "quickDeclaration",
                    &format!("tile {tile}: payloads disagree"),
                ));
            }
            let g = row.get::<_, Option<f64>>(2).map_err(sql)?.unwrap_or(0.);
            if skirt > 2. * g * SLACK {
                return Err(bad(
                    "quickSkirt",
                    &format!("tile {tile}: skirtLength {skirt} exceeds 2 G = {}", 2. * g),
                ));
            }
            insert.execute([tile]).map_err(sql)?;
            census.tiles += 1;
            census.skirt_faces = census
                .skirt_faces
                .saturating_add(u64::try_from(row.get::<_, i64>(9).map_err(sql)?).unwrap_or(0));
        }
        drop(rows);
        self.quick_region(effort)?;
        Ok(census)
    }

    /// `quickRegion`: the nearest content ancestor of every quick tile is quick or declares
    /// `descendantRecovery`. One seek per ancestor walked (placeholders and content-less
    /// cells are passed over).
    fn quick_region(&self, effort: &Effort) -> Result<(), Error> {
        let mut quick = self
            .connection
            .prepare("SELECT tile FROM quick_tiles ORDER BY tile")
            .map_err(sql)?;
        let mut up = self
            .connection
            .prepare_cached(
                "SELECT t.parent,EXISTS(SELECT 1 FROM refs r WHERE r.tile=t.parent),
                    EXISTS(SELECT 1 FROM quick_tiles q WHERE q.tile=t.parent),
                    EXISTS(SELECT 1 FROM refs r JOIN payloads p ON p.rank=r.rank
                           WHERE r.tile=t.parent AND p.recovery=1)
                 FROM tiles t WHERE t.id=?1",
            )
            .map_err(sql)?;
        let mut rows = quick.query([]).map_err(sql)?;
        while let Some(row) = rows.next().map_err(sql)? {
            let tile: i64 = row.get(0).map_err(sql)?;
            let mut at = tile;
            loop {
                effort.charge(SEEK_UNITS)?;
                let (parent, content, quick, recovery): (Option<i64>, bool, bool, bool) = up
                    .query_row([at], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                    .map_err(sql)?;
                let Some(parent) = parent else { break };
                if content {
                    if !(quick || recovery) {
                        return Err(bad(
                            "quickRegion",
                            &format!(
                                "quick tile {tile}: its nearest content ancestor {parent} is neither quick nor declares descendantRecovery"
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

    /// Whether a coarse tile is quick: one seek, only when some payload declares one.
    pub(super) fn is_quick(&self, tile: i64, effort: &Effort) -> Result<bool, Error> {
        if self.quick_payloads == 0 {
            return Ok(false);
        }
        effort.charge(SEEK_UNITS)?;
        self.connection
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM quick_tiles WHERE tile=?1)")
            .map_err(sql)?
            .query_row([tile], |r| r.get(0))
            .map_err(sql)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        replay_units,
        tests::{budget, effort_for_tests, pack_fixture, store},
        Matrix, IDENTITY,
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

    type Face = [Point; 3];
    /// The two faces of the rectangle [0, 4] x [0, 1] (z = 0).
    const TOP: [Face; 2] = [
        [[0., 0., 0.], [4., 0., 0.], [4., 1., 0.]],
        [[0., 0., 0.], [4., 1., 0.], [0., 1., 0.]],
    ];
    /// The rectangle's skirt `length` below its open edges: [b, a, a'] and [b, a', b'].
    fn skirt(length: f64) -> Vec<Face> {
        let corners = [[0., 0., 0.], [4., 0., 0.], [4., 1., 0.], [0., 1., 0.]];
        let down = |p: Point| [p[0], p[1], p[2] - length];
        (0..4)
            .flat_map(|i| {
                let (a, b) = (corners[i], corners[(i + 1) % 4]);
                [[b, a, down(a)], [b, down(a), down(b)]]
            })
            .collect()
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
    fn replay(faces: &[Face], length: f64, frame: Matrix) -> Result<Surface, Error> {
        replay_units(
            &payload(faces, 2, length),
            frame,
            1 << 20,
            budget(),
            0,
            true,
        )
        .map(|(surface, _)| surface)
    }

    #[test]
    fn a_skirt_hangs_within_its_length_of_an_open_surface_edge() {
        let surface = replay(&[&TOP[..], &skirt(0.5)].concat(), 0.5, IDENTITY).unwrap();
        // The skirt never reaches the surface the other families read.
        assert_eq!((surface.faces.len(), surface.triangles), (2, 2));
        assert_eq!(surface.points.len(), 4);
        // Measured in the decoded frame, before placement: scaled by 4 when placed.
        let mut scaled = IDENTITY;
        for k in [0, 5, 10] {
            scaled[k] = 4.;
        }
        replay(&[&TOP[..], &skirt(0.5)].concat(), 0.5, scaled).unwrap();
        // One bottom 0.75 below its top: beyond L = 0.5 from every open edge vertex.
        let mut deep = skirt(0.5);
        deep[0][2][2] = -0.75;
        let error = replay(&[&TOP[..], &deep].concat(), 0.5, IDENTITY)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("quickSkirt") && error.contains("farther than"),
            "{error}"
        );
        // The same skirt under a declared L of 0.75 passes.
        replay(&[&TOP[..], &deep].concat(), 0.75, IDENTITY).unwrap();
        // A skirt face whose corners are all surface vertices.
        let flat = [&TOP[..], &skirt(0.5), &[[TOP[0][1], TOP[0][0], TOP[1][2]]]].concat();
        let error = replay(&flat, 0.5, IDENTITY).unwrap_err().to_string();
        assert!(error.contains("every corner on the surface"), "{error}");
        // A bottom beside the surface but near no open edge vertex: a surface without one.
        let closed = [
            [[0., 0., 0.], [1., 0., 0.], [0., 1., 0.]],
            [[1., 0., 0.], [0., 0., 0.], [0., 1., 0.]],
            [[0., 0., 0.], [1., 0., 0.], [0., 0., -0.5]],
        ];
        let error = replay(&closed, 0.5, IDENTITY).unwrap_err().to_string();
        assert!(error.contains("farther than"), "{error}");
    }

    /// Root 0 (rank 0) over coarse 1 (rank 1) over leaf 2 (rank 2), and leaf 3 (rank 3)
    /// under the root; each coarse G is 1. `quick` ranks declare (2, `length`).
    fn region(quick: &[(u64, f64)], recovery: bool) -> Result<QuickCensus, Error> {
        let mut s = store();
        for (id, parent) in [(0, None), (1, Some(0)), (2, Some(1)), (3, Some(0))] {
            s.tile(id, parent, IDENTITY)?;
            s.kind(id, None, false, if id < 2 { 1. } else { 0. }, None)?;
            s.reference(id, id)?;
            s.payload(id, true, id >= 2)?;
        }
        s.materialize()?;
        s.connection
            .execute("UPDATE payloads SET triangles=10", [])
            .unwrap();
        if recovery {
            s.connection
                .execute("UPDATE payloads SET recovery=1 WHERE rank=0", [])
                .unwrap();
        }
        let effort = effort_for_tests();
        s.hierarchy(&effort)?;
        for &(rank, skirt) in quick {
            s.record_quick(rank, Quick { surface: 2, skirt })?;
        }
        s.resolve_quick(&effort)
    }

    #[test]
    fn quick_tiles_resolve_once_and_stay_inside_a_quick_or_recovering_region() {
        let refused = |r: Result<QuickCensus, Error>, family: &str, reason: &str| {
            let error = r.unwrap_err().to_string();
            assert!(error.contains(family) && error.contains(reason), "{error}");
        };
        assert_eq!(region(&[], false).unwrap(), QuickCensus::default());
        assert_eq!(
            region(&[(0, 0.5), (1, 0.5)], false).unwrap(),
            QuickCensus {
                tiles: 2,
                skirt_faces: 16
            }
        );
        // An ideal root over a quick tile, unless the root declares descendant recovery.
        refused(region(&[(1, 0.5)], false), "quickRegion", "tile 1");
        region(&[(1, 0.5)], true).unwrap();
        // A quick root over ideal tiles is in its own region.
        region(&[(0, 0.5)], false).unwrap();
        refused(
            region(&[(0, 0.5), (2, 0.)], false),
            "quickDeclaration",
            "leaf tile 2",
        );
        // L <= 2 G (G = 1), with the stated relative slack only.
        region(&[(0, 2.)], false).unwrap();
        refused(region(&[(0, 2.0001)], false), "quickSkirt", "exceeds 2 G");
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
