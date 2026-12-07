//! D11: bounded parents from immediate children and a common, certified border contract.
//! Boundary reconstruction precedes meshopt reduction. Stalled interiors get bounded
//! topology cleanup and remeshing; only the reported capped frontier remains afterwards.
#[cfg(test)]
mod cluster_controls;
mod collapse;
#[cfg(test)]
mod combined_controls;
mod constrained;
#[cfg(test)]
mod contraction_memory;
pub(crate) mod embedding;
pub(crate) mod folds;
pub(crate) mod locations;
pub(crate) mod measurement;
pub(crate) mod p1;
pub(crate) mod quick;
mod relief;
mod sheets;
mod topology;
pub(crate) use topology::Receipt as TopologyReceipt;

use super::{
    borders::Contract,
    interfaces::{key, InterfaceRow, Key},
    store::{SourcePrimitive, StoppingBound, TileGeometry, TileKey},
};
use crate::{mesh_large::leaves::geometry::LatticePlan, JobError, JobErrorKind};
use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

type BorderMap<'a> = dyn Fn(Key) -> Result<Option<(Key, Key, f64, u8)>, JobError> + 'a;

/// Protect-and-retry rounds after the first simplification.
pub(crate) const RETRIES: u32 = 3;
// Geometry proposals have no S2/audit write until accepted. This separate fixed
// allowance lets local carrier protection converge without multiplying measured
// hole-opening attempts or their scratch reservation.
const FOLD_RETRIES: u32 = 8;
// Ordinary and independent-sheet strategies share ten reduction passes. Reserve
// one for the second strategy; exhausting this allowance enters constructive
// remeshing, rather than supplying evidence of cap infeasibility.
const REDUCTION_PASSES: u32 = 10;

fn state(message: impl Into<String>) -> JobError {
    JobError::new(JobErrorKind::InvalidState, message.into())
}

/// Grow by distinct keys, never by the duplicated endpoint iterator's size hint.
fn interface_points(interface: &[InterfaceRow]) -> HashSet<Key> {
    let mut points = HashSet::default();
    for row in interface {
        points.insert(row.a);
        points.insert(row.b);
    }
    points
}

/// A built parent, before encoding.
#[derive(Debug)]
pub(crate) struct Built {
    pub geometry: TileGeometry,
    /// Per vertex: kept at its leaf-canonical decode (locked): the parent's outer interface,
    /// and the points of passed-through point components (`Points::pass`).
    pub locked: Vec<bool>,
    /// P1's Steiner vertices (indices into `geometry.positions`): kept at their canonical
    /// decode, and their faces checked on the delivered positions
    /// (`embedding::generated_embedded`).
    pub generated: Vec<u32>,
    pub stopping: StoppingBound,
    pub simplifier_error: f64,
    pub children_error: f64,
    pub input_triangles: u32,
    pub protected_faces: u32,
    pub retries: u32,
    /// Published by the last-resort build (`build_parent`).
    pub last_resort: bool,
    /// Proposed by the staged build or the last resort. Only an accepted one is audited:
    /// its rejected proposals revisit the earlier builds' strategies
    /// (`audit::topology_attempt`).
    pub staged: bool,
    /// The last-resort stage (1-3) that proposed it, 0 otherwise: 1 for P1's second pass or
    /// `Resort::N1`, 2 and 3 for `N2` and `N3`.
    pub last_resort_stage: u8,
    /// Why the caller's assessment refused this proposal (set by the caller, if it did).
    pub rejection: Option<Rejection>,
    /// Proposed by the primary build (`Resort::None`), whose calls are never reused.
    pub primary: bool,
    /// Proposed by P1's contraction (`p1`).
    pub p1: bool,
    /// Border vertices N3 snapped from an A1 hand-over (`Contracted::stuck`).
    pub relief_stuck: u32,
    pub interface_vertices: u32,
    pub interface_segments: u32,
    /// Historical receipt field; proposals are rejected rather than reoriented.
    pub reoriented: u32,
    pub topology: topology::Receipt,
    pub change: topology::Change,
    pub controls: measurement::Controls,
    /// S2's search statistics of this proposal's assessment (set by the caller's assess).
    pub search: super::error::SearchStats,
}

/// Work a later build of the same cell would repeat exactly, and what was reused.
///
/// Each reuse rests on code facts, not on hashes: `build` is a function of its
/// arguments (no global state; `Merged` vertex arrays never grow; every recovery round
/// restarts from the reference faces), and the per-call state an `assessed_attempt` call
/// changes is the attempted-topology receipt, the opening pins and S2's search statistics,
/// all replayed below. Disabled while the audit sidecar records every attempt.
struct Repeats {
    enabled: bool,
    /// Failed contractions by argument class, with the receipt each build returned.
    failed: Vec<(ContractionClass, TopologyReceipt)>,
    /// `None`'s calls in order, kept only while its contraction finished without the
    /// constrained rebuild or recovery: the only steps that read `Fix2`'s `fallbacks`.
    primary: Option<Vec<Call>>,
    /// `Fix2`'s position in `primary` while it replays (its call sequence is `None`'s, then
    /// the panels).
    replay: Option<usize>,
    /// The last call's result (round-zero reuse within a build).
    last: Option<Call>,
    reused: Reused,
}

/// What determines a build's contraction: `fix2` (fallbacks), the N3 policy, the relief
/// seed, and the recovery caps after `recover_contraction`'s duplicate skip.
#[derive(Clone, PartialEq)]
struct ContractionClass {
    fix2: bool,
    clustered: bool,
    seeded: bool,
    rounds: Vec<usize>,
}

impl ContractionClass {
    fn of(resort: Resort, caps: &[usize], seeded: bool) -> Self {
        let mut rounds: Vec<usize> = Vec::with_capacity(caps.len());
        for &c in caps {
            if !rounds.contains(&c) {
                rounds.push(c);
            }
        }
        Self {
            fix2: resort == Resort::Fix2,
            clustered: resort.clustered(),
            seeded: seeded && resort.clustered(),
            rounds,
        }
    }
}

/// One failed `assessed_attempt` call: its receipt contribution, the opening pins it added,
/// whether `attempt` set the touching-refusal flag, and its S2 search statistics.
///
/// A build's opening pins start empty and only grow: `assessed_attempt_inner` is their one
/// writer, and it only inserts. A replayed call starts from the same pins as the call it
/// repeats, so inserting the keys that call added restores the same set. The rest of the
/// ladder reads pins only by membership and count, so the set's layout never reaches
/// output. A log therefore holds each pin at most once: no more keys than the build's own
/// pin set, instead of one copy of the set per call.
#[derive(Clone, Default)]
struct Call {
    attempted: TopologyReceipt,
    added: Vec<Key>,
    refused: bool,
    search: super::error::SearchStats,
}

impl Call {
    fn apply(&self, attempted: &mut TopologyReceipt, pins: &mut HashSet<Key>, reused: &mut Reused) {
        attempted.add(self.attempted);
        pins.extend(self.added.iter().copied());
        reused.search.add(self.search);
    }
}

impl Repeats {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            failed: Vec::new(),
            primary: None,
            replay: None,
            last: None,
            reused: Reused::default(),
        }
    }
    fn failed_contraction(&self, class: &ContractionClass) -> Option<TopologyReceipt> {
        self.failed
            .iter()
            .find(|(c, _)| c == class)
            .map(|(_, r)| *r)
    }
    /// A build's contraction succeeded; `direct`: without the constrained rebuild or
    /// recovery. `None` starts its call log; `Fix2` replays it (its contraction then
    /// equals `None`'s: everything before the rebuild ignores `fallbacks`).
    fn contracted(&mut self, resort: Resort, direct: bool) {
        self.last = None;
        if !self.enabled {
            return;
        }
        match resort {
            Resort::None => self.primary = direct.then(Vec::new),
            Resort::Fix2 => self.replay = (direct && self.primary.is_some()).then_some(0),
            _ => self.replay = None,
        }
    }
    /// `Fix2`'s next replayable call; replay ends at a call that set the refusal flag
    /// (`attempt`'s `Fix2` branch could then differ) or at the end of `None`'s calls.
    fn replay_next(&mut self, resort: Resort) -> Option<Call> {
        if resort != Resort::Fix2 {
            return None;
        }
        let at = self.replay?;
        match self.primary.as_ref().and_then(|p| p.get(at)) {
            Some(call) if !call.refused => {
                self.replay = Some(at + 1);
                Some(call.clone())
            }
            _ => {
                self.replay = None;
                None
            }
        }
    }
    fn log(&mut self, resort: Resort, call: &Call) {
        if resort == Resort::None {
            if let Some(p) = &mut self.primary {
                p.push(call.clone());
            }
        }
        self.last = Some(call.clone());
    }
}

/// Reused work of one cell (`build_parent`), and the S2 search statistics of replayed
/// calls, which the caller adds to the tile's accumulator.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Reused {
    /// Builds that reused an earlier build's failed contraction.
    pub contractions: u64,
    /// `Fix2` calls replayed from `None`'s.
    pub calls: u64,
    /// Remesh round 0 calls reused from the same build's full-cap calls.
    pub rounds: u64,
    pub search: super::error::SearchStats,
}

/// Why the caller's assessment refused a proposal (`Built::rejection`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Rejection {
    /// Its decoded positions break the fold or interface guard.
    Decode,
    /// It changed topology (dropped, closed or opened surface) beyond its licence.
    Topology,
    /// S2's controls make it ineligible at the border scale.
    Controls,
}

/// How a retry published a tile (`build_parent`, or the root competition's candidate):
/// the build that published it, whether the primary build's contraction failed
/// (otherwise every primary proposal was refused or none was made), and whether the
/// root candidate replaced a primary build.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Retry {
    pub resort: &'static str,
    pub primary_contraction_failed: bool,
    pub root_competition: bool,
}

pub(crate) struct Outcome {
    pub built: Option<Built>,
    /// Set by `build_parent` once the primary build failed (and by the root competition
    /// when its candidate wins).
    pub retry: Option<Retry>,
    pub contraction_failed: bool,
    /// All measured proposals, including rejected candidates and the accepted publication.
    pub attempted_topology: TopologyReceipt,
    pub construction_dropped: Vec<[[f32; 3]; 3]>,
    /// A border contraction the primary build started but could not finish (A1 border
    /// relief); the last resort's N3 continues from it (`Contracted`).
    pub relief: Option<Contracted>,
    /// Exact repeats skipped (`Repeats`); set by `build_parent`.
    pub reused: Reused,
    /// What P1 did, when `build_parent` ran it (`p1::Report`).
    pub p1: Option<p1::Report>,
}

/// A border contraction handed to the last resort's N3 (A1 border relief): the merged
/// children with every accepted collapse applied (vertex indexing, keys, positions and ells
/// of `merge(children)`, unchanged) and the border vertices still to remove, each onto its
/// chord. N3 snaps only those (`snap_stuck`) and neither re-merges nor re-contracts.
pub(super) struct Contracted {
    pub merged: Merged,
    /// Sorted by vertex.
    pub stuck: Vec<Stuck>,
}

/// A relieved border vertex left on its chord: its index in `Contracted::merged`, its key,
/// the chord's retained endpoints in source-arc order and its parameter along it (t <= 0.5
/// is nearer `chord[0]`).
pub(super) struct Stuck {
    pub vertex: u32,
    pub key: Key,
    pub chord: [Key; 2],
    pub t: f64,
}

/// N3 on a handed-over contraction: each stuck vertex snaps to its nearer chord endpoint
/// (no voting: a pure function of the hand-over), degenerate faces go, and the result must
/// keep every interface item, leave the topology unchanged and pass `guard`: the merged
/// children's contraction licences under N3's policy (folds admitted, a new face or edge on
/// shared points only in their seam owner). None refuses (the cell is omitted).
fn snap_stuck(
    reference: &Merged,
    seed: &Contracted,
    interface: &[InterfaceRow],
    guard: &folds::Source,
) -> Option<Merged> {
    let m = &seed.merged;
    if m.keys != reference.keys {
        return None;
    }
    let ids: HashMap<Key, u32> = m
        .keys
        .iter()
        .enumerate()
        .map(|(i, k)| (*k, i as u32))
        .collect();
    let mut map: Vec<u32> = (0..m.keys.len() as u32).collect();
    for s in &seed.stuck {
        if m.keys.get(s.vertex as usize) != Some(&s.key) {
            return None;
        }
        map[s.vertex as usize] = *ids.get(&s.chord[usize::from(s.t > 0.5)])?;
    }
    let triangles: Vec<[u32; 3]> = m
        .triangles
        .iter()
        .map(|t| t.map(|v| map[v as usize]))
        .filter(|t| t[0] != t[1] && t[1] != t[2] && t[0] != t[2])
        .collect();
    let segments = interface
        .iter()
        .filter(|r| !r.is_vertex())
        .map(|r| (r.a, r.b))
        .collect();
    let (edges, points) = missing_owned(&triangles, &m.keys, segments, interface_points(interface));
    if !edges.is_empty() || !points.is_empty() || triangles.is_empty() {
        return None;
    }
    topology::changes(reference, &triangles, interface, 0.)?;
    if guard.violations(&m.positions, &triangles).contains(&true) {
        return None;
    }
    Some(Merged {
        representative: vec![reference.representative[0]; triangles.len()],
        triangles,
        ..m.clone()
    })
}

/// Children merged into one vertex space welded by canonical decoded position, in child
/// (slot) order.
#[derive(Clone)]
pub(super) struct Merged {
    keys: Vec<Key>,
    ells: Vec<u8>,
    positions: Vec<[f32; 3]>,
    triangles: Vec<[u32; 3]>,
    representative: Vec<SourcePrimitive>,
}

fn merge(children: &[TileGeometry]) -> Merged {
    merge_with(children, false)
}

/// `merge`, keeping the faces whose corners weld onto fewer than three points when
/// `points` is set (the quick reduction keeps them as the leaves publish them).
fn merge_with(children: &[TileGeometry], points: bool) -> Merged {
    let _cpu = super::cpu_profile::start(
        super::cpu_profile::Stage::Merge,
        children.iter().map(|c| c.triangles.len()).sum(),
    );
    let triangles: usize = children.iter().map(|c| c.triangles.len()).sum();
    let mut index: HashMap<Key, u32> =
        HashMap::with_capacity_and_hasher(triangles, Default::default());
    let mut merged = Merged {
        keys: Vec::new(),
        ells: Vec::new(),
        positions: Vec::new(),
        triangles: Vec::with_capacity(triangles),
        representative: Vec::with_capacity(triangles),
    };
    for child in children {
        let mut local = Vec::with_capacity(child.positions.len());
        for (v, p) in child.positions.iter().enumerate() {
            let next = merged.keys.len() as u32;
            let id = *index.entry(key(*p)).or_insert(next);
            if id == next {
                merged.keys.push(key(*p));
                merged.ells.push(child.ells[v]);
                merged.positions.push(*p);
            } else {
                // A finer lattice still holds the point exactly.
                let ell = &mut merged.ells[id as usize];
                *ell = (*ell).max(child.ells[v]);
            }
            local.push(id);
        }
        for (t, tri) in child.triangles.iter().enumerate() {
            merged.triangles.push(tri.map(|v| local[v as usize]));
            merged
                .representative
                .push(child.primitives[child.representative[t] as usize]);
        }
    }
    // Triangles whose corners decode onto fewer than three points carry no surface: drop
    // them, unless nothing else is left (then the parent publishes the same zero-area
    // geometry its leaves publish).
    let surface = |t: &[u32; 3]| t[0] != t[1] && t[1] != t[2] && t[0] != t[2];
    if !points && merged.triangles.iter().any(surface) {
        let keep: Vec<bool> = merged.triangles.iter().map(surface).collect();
        let mut i = 0;
        merged.triangles.retain(|_| (keep[i], i += 1).0);
        let mut i = 0;
        merged.representative.retain(|_| (keep[i], i += 1).0);
    }
    merged
}

fn edge(a: Key, b: Key) -> (Key, Key) {
    (a.min(b), a.max(b))
}

/// Required segments and points (canonical keys) missing from `triangles`.
fn missing(
    triangles: &[[u32; 3]],
    keys: &[Key],
    segments: &HashSet<(Key, Key)>,
    points: &HashSet<Key>,
) -> (Vec<(Key, Key)>, Vec<Key>) {
    missing_owned(triangles, keys, segments.clone(), points.clone())
}

/// Consume temporary queries instead of retaining a second copy during the scan.
fn missing_owned(
    triangles: &[[u32; 3]],
    keys: &[Key],
    missing_edges: HashSet<(Key, Key)>,
    missing_points: HashSet<Key>,
) -> (Vec<(Key, Key)>, Vec<Key>) {
    missing_among(triangles, keys, missing_edges, missing_points, &|_| true)
}

/// Vertices whose Key is a required point or a required segment's endpoint: only
/// their corners and edges can match a query, so the scan skips every other probe.
fn required_corners(
    keys: &[Key],
    segments: &HashSet<(Key, Key)>,
    points: &HashSet<Key>,
) -> Vec<bool> {
    let ends: HashSet<Key> = segments.iter().flat_map(|&(a, b)| [a, b]).collect();
    keys.iter()
        .map(|k| ends.contains(k) || points.contains(k))
        .collect()
}

/// [`missing_owned`], probing only corners for which `relevant` holds. Exact when
/// `relevant` covers every required point and both endpoints of every segment.
fn missing_among(
    triangles: &[[u32; 3]],
    keys: &[Key],
    mut missing_edges: HashSet<(Key, Key)>,
    mut missing_points: HashSet<Key>,
    relevant: &dyn Fn(u32) -> bool,
) -> (Vec<(Key, Key)>, Vec<Key>) {
    for t in triangles {
        for k in 0..3 {
            let (u, w) = (t[k], t[(k + 1) % 3]);
            if !relevant(u) {
                continue;
            }
            let a = keys[u as usize];
            if relevant(w) {
                missing_edges.remove(&edge(a, keys[w as usize]));
            }
            missing_points.remove(&a);
        }
        if missing_edges.is_empty() && missing_points.is_empty() {
            return (Vec::new(), Vec::new());
        }
    }
    let mut edges: Vec<_> = missing_edges.into_iter().collect();
    let mut lost: Vec<_> = missing_points.into_iter().collect();
    edges.sort_unstable();
    lost.sort_unstable();
    (edges, lost)
}

// Staged reduction (`Resort::Staged`), fixed bounds: steps, tries of a refused step, its
// least size, carrier-merge rounds and passes.
const STAGES: u32 = 120;
const STAGE_TRIES: u32 = 10;
const MIN_STEP: usize = 4;
const MERGE_ROUNDS: u32 = 4;
const MERGE_PASSES: u32 = 32;
/// A staged reduction still above `ABANDON_FACTOR` times the cap when its step
/// `ABANDON_STEP` begins (counted from 0 across merge rounds) is abandoned and its attempt
/// fails. This is an owner rule for 0.4.2, measured but not proved. In the measured
/// replays, no reduction that crossed this point was ever repaired into an accepted
/// proposal, and stopping there changed no tile.
const ABANDON_STEP: u32 = 12;
const ABANDON_FACTOR: usize = 2;

fn abandons(steps: u32, faces: usize, cap: usize) -> bool {
    steps == ABANDON_STEP && faces > ABANDON_FACTOR * cap
}

/// Reduce toward the cap in steps from the current mesh (the first a third of the
/// excess). The unchanged guard, the interface items and component survival judge each
/// step; a refused step keeps its own faces around the flagged vertices and is redone,
/// then halves. At a plateau border carriers merge, then the steps resume. The error is
/// the largest step's meshopt estimate against its previous step (merges add none): a
/// lower bound, as S2 measures the published G. `None`: abandoned (`abandons`).
fn staged_reduce(
    merged: &Merged,
    source: &[[u32; 3]],
    interface: &[InterfaceRow],
    locked: &[bool],
    cap: usize,
    policy: &folds::Policy,
) -> Option<(Vec<[u32; 3]>, f64)> {
    let guard = folds::Source::new(&merged.positions, source)
        .with_boundary(interface)
        .with_policy(policy.clone());
    let segments: HashSet<(Key, Key)> = interface
        .iter()
        .filter(|r| !r.is_vertex())
        .map(|r| (r.a, r.b))
        .collect();
    let points = interface_points(interface);
    let (mut current, mut error) = (merged.triangles.clone(), 0f64);
    let mut steps = 0;
    for _ in 0..MERGE_ROUNDS {
        let mut step = (current.len().saturating_sub(cap) / 3).max(1);
        for _ in 0..STAGES {
            if abandons(steps, current.len(), cap) {
                return None;
            }
            steps += 1;
            if current.len() <= cap {
                break;
            }
            step = step.min(current.len() - cap);
            let target = current.len() - step;
            let component = topology::components(&Merged {
                triangles: current.clone(),
                ..merged.clone()
            });
            let mut seen = HashSet::default();
            let mut keep: Vec<bool> = current
                .iter()
                .map(|t| seen.insert(component[t[0] as usize]))
                .collect();
            let mut done = false;
            for _ in 0..STAGE_TRIES {
                let (kept, rest): (Vec<_>, Vec<_>) =
                    current.iter().zip(&keep).partition(|(_, k)| **k);
                let kept: Vec<[u32; 3]> = kept.into_iter().map(|(t, _)| *t).collect();
                let fixed: HashSet<u32> = kept.iter().flatten().copied().collect();
                let rest: Vec<[u32; 3]> = rest.into_iter().map(|(t, _)| *t).collect();
                let (mut out, e) = simplify(
                    merged,
                    &rest,
                    &|v| locked[v as usize] || fixed.contains(&v),
                    target.saturating_sub(kept.len()),
                );
                out.extend(kept);
                let mut bad = guard.violations(&merged.positions, &out);
                let (edges, lost) = missing(&out, &merged.keys, &segments, &points);
                for (v, k) in merged.keys.iter().enumerate() {
                    bad[v] |= lost.contains(k) || edges.iter().any(|(a, b)| a == k || b == k);
                }
                if !bad.contains(&true) {
                    if out.len() < current.len() {
                        (current, error, done) = (out, error.max(e), true);
                    }
                    break;
                }
                let before = keep.iter().filter(|k| **k).count();
                for (k, t) in keep.iter_mut().zip(&current) {
                    *k |= t.iter().any(|&v| bad[v as usize]);
                }
                if keep.iter().filter(|k| **k).count() == before {
                    break;
                }
            }
            if !done {
                if step <= MIN_STEP {
                    break;
                }
                step /= 2;
            }
        }
        if current.len() <= cap
            || !carrier_merge(merged, &guard, locked, &points, &mut current, cap)
        {
            break;
        }
    }
    Some((current, error))
}

/// N2/N3: faces the source holds only the other way round are turned; N2 also drops
/// coincident copies beyond the source's count (`folds::Source::settle`).
fn settle(
    merged: &Merged,
    source: &[[u32; 3]],
    policy: &folds::Policy,
    resort: Resort,
    out: &mut Vec<[u32; 3]>,
) {
    if policy.folds {
        folds::Source::new(&merged.positions, source).settle(
            &merged.positions,
            out,
            !resort.clustered(),
        );
    }
}

// N3 clustering bounds: cell-size doublings from the shortest edge, then bisections
// toward the finest cell that fits.
const CLUSTER_DOUBLINGS: u32 = 64;
const CLUSTER_BISECTIONS: u32 = 12;

/// N3 (`Resort::N3`): vertex clustering. Every locked vertex (interface points, opening
/// pins, open boundaries touching the interface) is its own cluster, so a face on a contract edge keeps that edge with its third
/// corner clustered, and no edge between two locked vertices appears that was not there.
/// Unlocked vertices merge per input component and grid cell (no face spans two
/// components, as topology accounting requires) onto the member nearest the cell's mean
/// (least index on ties); degenerate faces go and the rest settle (`settle`). The cell starts at
/// the shortest edge, doubles until the output fits, then bisects toward the finest fit.
/// In recovery after complete cell failure, a rejected settled grid uses the
/// remaining doubling allowance to seek a capped guard-valid grid. The error
/// is the largest move onto a representative.
fn cluster_reduce(
    merged: &Merged,
    source: &[[u32; 3]],
    interface: &[InterfaceRow],
    locked: &[bool],
    cap: usize,
    policy: &folds::Policy,
    recover: bool,
) -> (Vec<[u32; 3]>, f64) {
    let guard = folds::Source::new(&merged.positions, source)
        .with_boundary(interface)
        .with_policy(policy.clone());
    let faces = &merged.triangles;
    let component = topology::components(merged);
    let touching = topology::touching_boundary(merged, interface);
    let locked: Vec<bool> = locked
        .iter()
        .zip(&touching)
        .map(|(a, b)| *a || *b)
        .collect();
    let p = |v: u32| merged.positions[v as usize].map(f64::from);
    let mut free: Vec<u32> = faces
        .iter()
        .flatten()
        .copied()
        .filter(|&v| !locked[v as usize])
        .collect();
    free.sort_unstable();
    free.dedup();
    if free.is_empty() {
        return (faces.clone(), 0.);
    }
    let mut lo = [f64::INFINITY; 3];
    for &v in &free {
        for (l, x) in lo.iter_mut().zip(p(v)) {
            *l = l.min(x);
        }
    }
    let shortest = faces
        .iter()
        .flat_map(|t| (0..3).map(move |j| (t[j], t[(j + 1) % 3])))
        .map(|(a, b)| distance(p(a), p(b)))
        .filter(|d| *d > 0.)
        .fold(f64::INFINITY, f64::min);
    let run = |h: f64| -> (Vec<[u32; 3]>, f64) {
        let cell = |v: u32| {
            let q = p(v);
            let c = [0, 1, 2].map(|i| ((q[i] - lo[i]) / h).floor() as i64);
            (component[v as usize], c)
        };
        // Per (component, grid cell): coordinate sum, member count and members.
        type Cell = ([f64; 3], u32, Vec<u32>);
        let mut cells: HashMap<(usize, [i64; 3]), Cell> = HashMap::default();
        for &v in &free {
            let c = cells.entry(cell(v)).or_insert(([0.; 3], 0, Vec::new()));
            for (s, x) in c.0.iter_mut().zip(p(v)) {
                *s += x;
            }
            c.1 += 1;
            c.2.push(v);
        }
        let mut map: Vec<u32> = (0..merged.positions.len() as u32).collect();
        let mut error = 0f64;
        for (sum, n, members) in cells.values() {
            let mean = sum.map(|x| x / *n as f64);
            let rep = *members
                .iter()
                .min_by(|a, b| {
                    distance(p(**a), mean)
                        .total_cmp(&distance(p(**b), mean))
                        .then(a.cmp(b))
                })
                .unwrap();
            for &v in members {
                map[v as usize] = rep;
                error = error.max(distance(p(v), p(rep)));
            }
        }
        let mut out: Vec<[u32; 3]> = faces
            .iter()
            .map(|t| t.map(|v| map[v as usize]))
            .filter(|t| t[0] != t[1] && t[1] != t[2] && t[0] != t[2])
            .collect();
        guard.settle(&merged.positions, &mut out, false);
        (out, error)
    };
    let (mut fine, mut h) = (shortest, shortest);
    let mut best = run(h);
    if !h.is_finite() {
        return best;
    }
    let mut doublings = 0;
    if best.0.len() > cap {
        let mut fit = None;
        while doublings < CLUSTER_DOUBLINGS {
            h *= 2.;
            doublings += 1;
            best = run(h);
            if best.0.len() <= cap {
                fit = Some(h);
                break;
            }
            fine = h;
        }
        if let Some(mut coarse) = fit {
            for _ in 0..CLUSTER_BISECTIONS {
                let mid = (fine + coarse) / 2.;
                let r = run(mid);
                if r.0.len() <= cap {
                    (coarse, best) = (mid, r);
                } else {
                    fine = mid;
                }
            }
            h = coarse;
        }
    }
    // Settling a reversed source face can increase a shared edge's directed
    // incidence. A count-fitting grid is then unusable even though a coarser
    // grid keeps the same exact border. Preserve an already valid result; spend
    // only the remaining doubling allowance before the ordinary protected retry.
    let valid = |faces: &[[u32; 3]]| !guard.rejects(&merged.positions, faces);
    if recover && !interface.is_empty() && best.0.len() <= cap && !valid(&best.0) {
        while doublings < CLUSTER_DOUBLINGS {
            h *= 2.;
            doublings += 1;
            let candidate = run(h);
            if !candidate.0.is_empty() && candidate.0.len() <= cap && valid(&candidate.0) {
                return candidate;
            }
        }
    }
    best
}

fn distance(a: [f64; 3], b: [f64; 3]) -> f64 {
    (0..3).map(|i| (a[i] - b[i]).powi(2)).sum::<f64>().sqrt()
}

/// Merge border carriers (unlocked vertices next to an interface point, off free edges)
/// into an adjacent carrier, shortest edge first, never onto an interface point. A
/// collapse keeps each moved face's orientation and area and every other vertex's last
/// face, and passes the guard on the affected stars (exact: they hold every face on a
/// changed edge). A pass's collapses have disjoint stars; a pass the whole-mesh guard
/// refuses is dropped. Whether any merged.
fn carrier_merge(
    merged: &Merged,
    guard: &folds::Source,
    locked: &[bool],
    points: &HashSet<Key>,
    faces: &mut Vec<[u32; 3]>,
    cap: usize,
) -> bool {
    let p = &merged.positions;
    let border = |v: u32| points.contains(&merged.keys[v as usize]);
    let mut any = false;
    for _ in 0..MERGE_PASSES {
        if faces.len() <= cap {
            break;
        }
        let mut star: HashMap<u32, Vec<usize>> = HashMap::default();
        let mut uses: HashMap<(u32, u32), u32> = HashMap::default();
        for (i, t) in faces.iter().enumerate() {
            for k in 0..3 {
                star.entry(t[k]).or_default().push(i);
                let (a, b) = (t[k], t[(k + 1) % 3]);
                *uses.entry((a.min(b), a.max(b))).or_default() += 1;
            }
        }
        let free: HashSet<u32> = uses
            .iter()
            .filter(|(_, n)| **n != 2)
            .flat_map(|(e, _)| [e.0, e.1])
            .collect();
        let carrier = |v: u32| {
            !locked[v as usize]
                && !border(v)
                && !free.contains(&v)
                && star[&v]
                    .iter()
                    .any(|&f| faces[f].iter().any(|&u| border(u)))
        };
        let mut candidates: Vec<(f64, u32, u32)> = uses
            .keys()
            .filter(|&&(a, b)| carrier(a) && carrier(b))
            .map(|&(a, b)| {
                let d = (0..3)
                    .map(|i| (f64::from(p[a as usize][i]) - f64::from(p[b as usize][i])).powi(2))
                    .sum();
                (d, a, b)
            })
            .collect();
        candidates.sort_by(|x, y| x.0.total_cmp(&y.0).then((x.1, x.2).cmp(&(y.1, y.2))));
        let (mut next, mut dead) = (faces.clone(), vec![false; faces.len()]);
        let (mut alive, mut used, mut done) = (faces.len(), HashSet::default(), 0);
        for &(_, a, b) in &candidates {
            if alive <= cap {
                break;
            }
            if used.contains(&a) || used.contains(&b) {
                continue;
            }
            for (from, to) in [(a, b), (b, a)] {
                let change: Option<HashMap<usize, Option<[u32; 3]>>> = star[&from]
                    .iter()
                    .map(|&f| {
                        let t = faces[f];
                        if t.contains(&to) {
                            return Some((f, None));
                        }
                        let n = t.map(|v| if v == from { to } else { v });
                        let (o, q) = (topology::normal(p, t), topology::normal(p, n));
                        let kept = q.iter().any(|&x| x != 0.)
                            && (0..3).map(|i| o[i] * q[i]).sum::<f64>() > 0.;
                        kept.then_some((f, Some(n)))
                    })
                    .collect();
                let Some(change) = change else { continue };
                let orphan = change.iter().filter(|(_, n)| n.is_none()).any(|(f, _)| {
                    faces[*f].iter().any(|&v| {
                        v != from
                            && star[&v]
                                .iter()
                                .all(|g| change.get(g).is_some_and(Option::is_none))
                    })
                });
                let mut ids: HashSet<usize> = star[&to].iter().copied().collect();
                for v in change.values().flatten().flatten() {
                    ids.extend(star[v].iter().copied());
                }
                let local: Vec<[u32; 3]> = ids
                    .iter()
                    .filter_map(|f| change.get(f).copied().unwrap_or(Some(faces[*f])))
                    .collect();
                if orphan || guard.rejects(p, &local) {
                    continue;
                }
                for &f in star[&from].iter().chain(&star[&to]) {
                    used.extend(faces[f]);
                }
                for (f, n) in change {
                    match n {
                        Some(n) => next[f] = n,
                        None => (dead[f], alive) = (true, alive - 1),
                    }
                }
                done += 1;
                break;
            }
        }
        let out: Vec<[u32; 3]> = next
            .into_iter()
            .zip(&dead)
            .filter(|(_, d)| !**d)
            .map(|(t, _)| t)
            .collect();
        if done == 0 || guard.violations(p, &out).contains(&true) {
            break;
        }
        (*faces, any) = (out, true);
    }
    any
}

/// meshopt over a subset of the merged triangles, compacted to the vertices they use.
/// Returns triangles in merged vertex indices and the absolute error estimate.
fn simplify(
    merged: &Merged,
    faces: &[[u32; 3]],
    locked: &dyn Fn(u32) -> bool,
    target: usize,
) -> (Vec<[u32; 3]>, f64) {
    let mut local = vec![u32::MAX; merged.positions.len()];
    simplify_mapped(merged, faces, locked, target, &mut local)
}

fn simplify_mapped(
    merged: &Merged,
    faces: &[[u32; 3]],
    locked: &dyn Fn(u32) -> bool,
    target: usize,
    local: &mut [u32],
) -> (Vec<[u32; 3]>, f64) {
    // meshopt requires `target_index_count <= index_count`; its C++ `assert` is live in
    // debug builds (CI runs the lib tests in debug, so the vendored asserts fire there;
    // run touched lib tests in debug, not only `--release`, which defines NDEBUG).
    // Callers may ask for more than they hold: contraction recovery passes the tile cap,
    // which `sheets::simplify` splits across sheets in proportion to size. In 0.6.2 every
    // use of the target is `result_count > target_index_count` with `result_count`
    // starting at `index_count`, so a larger target behaves exactly as this clamp: the
    // input unchanged.
    let target = target.min(faces.len());
    let _cpu = super::cpu_profile::start(super::cpu_profile::Stage::Simplify, faces.len());
    // In pinned meshopt 0.6.2, a satisfied target or all locked vertices leaves
    // the copied index buffer untouched: no collapse, pruning or solve runs for
    // our ErrorAbsolute-only options. Avoid allocating its quadrics/adjacency
    // for these common tiny sheets. A finite extent is needed for its final
    // sqrt(0) * extent to equal zero; unusual coordinates retain the FFI path.
    if !faces.is_empty()
        && (target == faces.len() || faces.iter().flatten().all(|&v| locked(v)))
        && finite_extent(&merged.positions, faces)
    {
        let _fixed =
            super::cpu_profile::start(super::cpu_profile::Stage::FixedSimplify, faces.len());
        return (faces.to_vec(), 0.);
    }
    // Merged indices are dense and bounded to eight capped children. Preserve first-use
    // order without hashing each corner, including when simplifying a protected subset.
    let mut global = Vec::new();
    let mut indices = Vec::with_capacity(faces.len() * 3);
    for f in faces {
        for &v in f {
            let next = global.len() as u32;
            let id = &mut local[v as usize];
            if *id == u32::MAX {
                *id = next;
                global.push(v);
            }
            indices.push(*id);
        }
    }
    let positions: Vec<[f32; 3]> = global
        .iter()
        .map(|&v| merged.positions[v as usize])
        .collect();
    let locks: Vec<u8> = global.iter().map(|&v| u8::from(locked(v))).collect();
    let mut destination = vec![0u32; indices.len()];
    let mut error = 0f32;
    // SAFETY: every pointer covers the lengths passed with it: `indices` and `destination`
    // hold `indices.len()` u32 (meshopt's worst-case output is the input count),
    // `positions` holds `global.len()` tightly packed f32x3 (stride 12), `locks` one byte per
    // vertex, and no attributes are passed. Indices are all below `global.len()`.
    let count = unsafe {
        meshopt::ffi::meshopt_simplifyWithAttributes(
            destination.as_mut_ptr(),
            indices.as_ptr(),
            indices.len(),
            positions.as_ptr().cast::<f32>(),
            positions.len(),
            12,
            std::ptr::null(),
            0,
            std::ptr::null(),
            0,
            locks.as_ptr(),
            target.saturating_mul(3),
            f32::MAX,
            meshopt::SimplifyOptions::ErrorAbsolute.bits(),
            &mut error,
        )
    };
    destination.truncate(count);
    let triangles = destination
        .as_chunks::<3>()
        .0
        .iter()
        .map(|t| t.map(|v| global[v as usize]))
        .collect();
    for &v in &global {
        local[v as usize] = u32::MAX;
    }
    (triangles, f64::from(error))
}

fn finite_extent(positions: &[[f32; 3]], faces: &[[u32; 3]]) -> bool {
    let mut lo = [f32::MAX; 3];
    let mut hi = [-f32::MAX; 3];
    for &v in faces.iter().flatten() {
        for (i, x) in positions[v as usize].into_iter().enumerate() {
            if !x.is_finite() {
                return false;
            }
            lo[i] = lo[i].min(x);
            hi[i] = hi[i].max(x);
        }
    }
    (0..3).all(|i| (hi[i] - lo[i]).is_finite())
}

/// Faces of the merged children (the size P1 reports for a cell).
#[cfg(test)]
fn merged_faces(children: &[TileGeometry]) -> usize {
    children.iter().map(|c| c.triangles.len()).sum()
}

/// A triangle rotated to start at its least vertex: equal for the same oriented face.
fn oriented(t: &[u32; 3]) -> [u32; 3] {
    let k = (0..3).min_by_key(|&k| t[k]).unwrap();
    [t[k], t[(k + 1) % 3], t[(k + 2) % 3]]
}
/// P1 alone on `contract` (D's keep-and-retry rounds, `hlod::keep`): its proposal, set up
/// as `build_parent` sets up P1's (for the caller to assess), and P1's record (with the
/// border vertices a stalled pass left).
pub(crate) fn p1_on(
    tile: TileKey,
    children: &[TileGeometry],
    caps: &[usize],
    contract: &Contract,
    mapping: &BorderMap<'_>,
    lattice: &LatticePlan,
    check: &(dyn Fn() -> Result<(), JobError> + Sync),
) -> Result<(Option<Built>, p1::Report), JobError> {
    let (proposal, report) = p1::attempt(tile, children, caps, contract, mapping, lattice, check)?;
    let points = Points::of(children);
    Ok((
        proposal.map(|(stage, mut b)| {
            b.last_resort_stage = stage;
            b.staged = stage > 0;
            points.pass(&mut b, caps.last().copied().unwrap_or(0));
            b
        }),
        report,
    ))
}

/// The children's border points the contract removes onto a chord (D's control: what a
/// stalled P1 pass would leave, at most).
#[cfg(test)]
fn removals(
    children: &[TileGeometry],
    contract: &Contract,
    mapping: &BorderMap<'_>,
) -> Result<Vec<Key>, JobError> {
    let points = interface_points(&contract.interface);
    let mut out: Vec<Key> = Vec::new();
    for c in children {
        for r in &c.interface {
            for k in [r.a, r.b] {
                if !points.contains(&k) {
                    if let Some((a, b, _, _)) = mapping(k)? {
                        if a != b {
                            out.push(k);
                        }
                    }
                }
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

/// Reconstruct the common contracted boundary before ordinary reduction. Only capped
/// immediate children enter this job. After a stalled reduction, explicitly remesh the
/// interior; omission is the reported last resort and propagates upwards in the walk.
/// Only when that fails, and with `last_resorts` (production: always), P1's contraction is
/// tried (`p1`), then the whole build runs again with fix 2's last resorts, then with
/// staged reduction (`Resort`), so no tile an earlier build publishes changes.
#[expect(
    clippy::too_many_arguments,
    reason = "predates the lint policy; scripts/lint_debt.py keeps the count from growing"
)]
pub(crate) fn build_parent(
    tile: TileKey,
    children: &[TileGeometry],
    caps: &[usize],
    contract: &Contract,
    mapping: &BorderMap<'_>,
    lattice: &LatticePlan,
    assess: &mut dyn FnMut(&mut Built) -> Result<bool, JobError>,
    check: &(dyn Fn() -> Result<(), JobError> + Sync),
    last_resorts: bool,
    reuse: bool,
    p1: impl Into<p1::Run>,
) -> Result<Outcome, JobError> {
    let mut repeats = Repeats::new(reuse);
    // Every proposal carries the children's point faces before it is assessed.
    let points = Points::of(children);
    let cap = caps.last().copied().unwrap_or(0);
    let assess = &mut |b: &mut Built| {
        points.pass(b, cap);
        assess(b)
    };
    let run = |r,
               seed,
               assess: &mut dyn FnMut(&mut Built) -> Result<bool, JobError>,
               repeats: &mut Repeats| {
        build(
            tile, children, caps, contract, mapping, assess, check, r, seed, repeats,
        )
    };
    let mut first = run(Resort::None, None, assess, &mut repeats)?;
    if first.built.is_some() || !last_resorts {
        first.reused = repeats.reused;
        return Ok(first);
    }
    let primary_contraction_failed = first.contraction_failed;
    // P1: one guard-by-construction contraction before the retry ladder. It is outside
    // `build`, so the ladder's exact-repeat reuse is unchanged.
    let (proposal, mut report) = match p1.into() {
        p1::Run::Off => (None, None),
        p1::Run::On => {
            let (proposal, report) =
                p1::attempt(tile, children, caps, contract, mapping, lattice, check)?;
            (proposal, Some(report))
        }
        #[cfg(test)]
        p1::Run::Unfit => (None, Some(p1::Report::unfit(merged_faces(children)))),
        #[cfg(test)]
        p1::Run::Exhausted => (
            None,
            Some(p1::Report::exhausted_first_pass(merged_faces(children))),
        ),
        #[cfg(test)]
        p1::Run::Stalled => (
            None,
            Some(p1::Report::stalled_on(
                merged_faces(children),
                removals(children, contract, mapping)?,
            )),
        ),
    };
    if let Some((stage, mut b)) = proposal {
        b.last_resort_stage = stage;
        b.staged = stage > 0;
        let accepted = assess(&mut b)?;
        // P1's proposal is measured like any other: its topology joins the attempted set.
        first.attempted_topology.add(b.topology);
        if let Some(r) = &mut report {
            r.outcome = if accepted { "built" } else { "refused" };
        }
        if accepted {
            first.built = Some(b);
            first.p1 = report;
            first.reused = repeats.reused;
            first.retry = Some(Retry {
                resort: "p1",
                primary_contraction_failed,
                root_competition: false,
            });
            return Ok(first);
        }
    }
    // A1 hand-over from the primary contraction, kept for N3 (`Contracted`). Its chord
    // collapse resumes under N3's policy (a seam face or edge in its owner), so N3 snaps
    // only what that still leaves.
    let relief = first.relief.take().map(|seed| {
        let policy = folds::Policy::last_resort(
            Resort::N3.stage(),
            tile.leaf_begin,
            tile.leaf_end,
            &contract.holders,
        );
        relief::resume(&seed, &contract.interface, &policy)
    });
    let mut last = run(Resort::Fix2, None, assess, &mut repeats)?;
    last.attempted_topology.add(first.attempted_topology);
    let mut published = Resort::Fix2;
    // N1 (the seam-owner licence on develop's strategies) only where P1 did not try that
    // licence to its end: P1 off, skipped, out of budget, or stopped at a first-pass
    // proposal. Where P1's second pass ran, N1 built no cell on the test inputs.
    let n1 = !report.as_ref().is_some_and(p1::Report::stage_one_finished);
    for resort in [Resort::Staged, Resort::N1, Resort::N2, Resort::N3] {
        if last.built.is_some() {
            break;
        }
        if resort == Resort::N1 && !n1 {
            continue;
        }
        published = resort;
        let mut next = run(resort, relief.as_ref(), assess, &mut repeats)?;
        next.attempted_topology.add(last.attempted_topology);
        if let (Some(b), Some(relief)) = (&mut next.built, &relief) {
            if resort == Resort::N3 {
                b.relief_stuck = u32::try_from(relief.stuck.len()).unwrap_or(u32::MAX);
            }
        }
        last = next;
    }
    // Preserve every successful cell, including a protected N3 repair or a
    // later cap/hole strategy. Only a complete failure gets this additional
    // full-cap construction strategy; its policy and admission remain N3's.
    if last.built.is_none() && !contract.interface.is_empty() {
        let mut next = build(
            tile,
            children,
            &caps[caps.len() - 1..],
            contract,
            mapping,
            assess,
            check,
            Resort::N3Recovery,
            relief.as_ref(),
            &mut repeats,
        )?;
        next.attempted_topology.add(last.attempted_topology);
        if let (Some(b), Some(relief)) = (&mut next.built, &relief) {
            b.relief_stuck = u32::try_from(relief.stuck.len()).unwrap_or(u32::MAX);
        }
        last = next;
        published = Resort::N3Recovery;
    }
    if let Some(b) = &mut last.built {
        b.last_resort = true;
    }
    last.retry = Some(Retry {
        resort: published.name(),
        primary_contraction_failed,
        root_competition: false,
    });
    last.reused = repeats.reused;
    last.p1 = report;
    Ok(last)
}

/// One additional full-cap root proposal. No contraction or border-relief handover:
/// an ownership root has no external interface. Component-aware N3 preserves the
/// existing drop/fold/topology guards; the caller still performs final decode and S2.
pub(crate) fn root_candidate(
    tile: TileKey,
    children: &[TileGeometry],
    cap: usize,
    contract: &Contract,
    check: &(dyn Fn() -> Result<(), JobError> + Sync),
) -> Result<Option<Built>, JobError> {
    check()?;
    if !contract.interface.is_empty() {
        return Ok(None);
    }
    let merged = merge(children);
    let policy = folds::Policy::last_resort(3, tile.leaf_begin, tile.leaf_end, &contract.holders);
    let proposal = attempt(
        tile,
        &merged,
        &contract.interface,
        cap,
        children
            .iter()
            .map(|c| c.geometric_error)
            .fold(0., f64::max),
        &merged,
        &merged.triangles,
        f64::INFINITY,
        false,
        &HashSet::default(),
        Resort::N3,
        &policy,
        &mut false,
    );
    match proposal {
        Ok(mut built) => {
            built.last_resort = true;
            built.last_resort_stage = 3;
            built.staged = true;
            Points::of(children).pass(&mut built, cap);
            Ok(Some(built))
        }
        Err(e) if e.kind() == JobErrorKind::Unsupported => Ok(None),
        Err(e) => Err(e),
    }
}

/// The children's point faces: faces whose corners weld onto fewer than three points and
/// share no point with any of the children's faces on three distinct points, once each (by
/// their sorted points), in child order. `merge` drops them, so an ideal tile passes them
/// through unchanged (`Points::pass`), as a quick tile does (`merge_with`): a point
/// component keeps the degenerate face its leaf publishes, and its distance does not set G.
/// A degenerate face touching the surface is not one: it goes wherever its surface goes.
/// (One touching only such a face is: `[s, s, a]` goes with `s`, `[a, a, b]` passes.)
/// With no surface at all `merge` keeps every face, so there are none.
pub(crate) struct Points {
    positions: Vec<[f32; 3]>,
    ells: Vec<u8>,
    faces: Vec<[usize; 3]>,
}

impl Points {
    pub(crate) fn of(children: &[TileGeometry]) -> Points {
        let mut points = Points {
            positions: Vec::new(),
            ells: Vec::new(),
            faces: Vec::new(),
        };
        let degenerate = |k: [Key; 3]| k[0] == k[1] || k[1] == k[2] || k[0] == k[2];
        let keys = |c: &TileGeometry, t: &[u32; 3]| t.map(|v| key(c.positions[v as usize]));
        if !children
            .iter()
            .any(|c| c.triangles.iter().any(|t| degenerate(keys(c, t))))
        {
            return points;
        }
        let surface: HashSet<Key> = children
            .iter()
            .flat_map(|c| c.triangles.iter().map(move |t| keys(c, t)))
            .filter(|k| !degenerate(*k))
            .flatten()
            .collect();
        if surface.is_empty() {
            return points;
        }
        let mut index: HashMap<Key, usize> = HashMap::default();
        let mut seen: HashSet<[Key; 3]> = HashSet::default();
        for c in children {
            for t in &c.triangles {
                let k = keys(c, t);
                if !degenerate(k) || k.iter().any(|k| surface.contains(k)) {
                    continue;
                }
                let mut sorted = k;
                sorted.sort_unstable();
                if !seen.insert(sorted) {
                    continue;
                }
                let face = std::array::from_fn(|i| {
                    let v = t[i] as usize;
                    let next = points.positions.len();
                    let id = *index.entry(k[i]).or_insert(next);
                    if id == next {
                        points.positions.push(c.positions[v]);
                        points.ells.push(c.ells[v]);
                    } else {
                        // A finer lattice still holds the point exactly (as `merge`).
                        let ell = &mut points.ells[id as usize];
                        *ell = (*ell).max(c.ells[v]);
                    }
                    id
                });
                points.faces.push(face);
            }
        }
        points
    }

    /// Appends the point faces to an ideal proposal, in order, as many as fit both under
    /// the cap and within a quarter of it (quick stands its zero-area components in past a
    /// quarter of its target; S2 measures the rest). Their points are locked, so they
    /// publish at their leaf-canonical decode, and the tile's single primitive carries them.
    pub(crate) fn pass(&self, built: &mut Built, cap: usize) {
        let room = cap
            .saturating_sub(built.geometry.triangles.len())
            .min(cap / 4);
        if self.faces.is_empty() || room == 0 {
            return;
        }
        let g = &mut built.geometry;
        let mut at: HashMap<Key, u32> = g
            .positions
            .iter()
            .zip(0u32..)
            .map(|(p, i)| (key(*p), i))
            .collect();
        for f in self.faces.iter().take(room) {
            let mut t = [0u32; 3];
            for (o, &v) in t.iter_mut().zip(f) {
                let k = key(self.positions[v]);
                *o = match at.get(&k) {
                    Some(&i) => i,
                    None => {
                        // A coarse tile's vertices fit u32 (at most three per capped face).
                        let Ok(i) = u32::try_from(g.positions.len()) else {
                            return;
                        };
                        g.positions.push(self.positions[v]);
                        g.ells.push(self.ells[v]);
                        built.locked.push(true);
                        at.insert(k, i);
                        i
                    }
                };
            }
            g.triangles.push(t);
            g.representative.push(0);
        }
    }
}

/// A build's last resorts. `Fix2`: contraction rebuilds also flip interface diagonals and
/// join slivers (`constrained::contract`), an attempt also pins touching paths (`attempt`),
/// and coarse drops and wall panels follow every strategy. `Staged`: develop's strategies,
/// each reduction staged against the fold guard (`staged`). `N1`-`N3` (D1/D11 amendment
/// A2) replace omission: develop's first strategies only, staged, with the guard relaxed
/// by `folds::Policy`: N1 admits new shared-point faces and edges in their seam owner,
/// N2 also admits folds, N3 also reduces by clustering with every locked vertex fixed
/// (`cluster_reduce`).
#[derive(Clone, Copy, PartialEq)]
enum Resort {
    None,
    Fix2,
    Staged,
    N1,
    N2,
    N3,
    /// After complete failure: coarsen an invalid grid, with N3 permissions.
    N3Recovery,
}

impl Resort {
    /// The build's name in the stage report.
    fn name(self) -> &'static str {
        match self {
            Self::None => "primary",
            Self::Fix2 => "fix2",
            Self::Staged => "staged",
            Self::N1 => "n1",
            Self::N2 => "n2",
            Self::N3 => "n3",
            Self::N3Recovery => "n3Recovery",
        }
    }
    /// The last-resort stage, 0 before it.
    fn stage(self) -> u8 {
        match self {
            Self::N1 => 1,
            Self::N2 => 2,
            Self::N3 | Self::N3Recovery => 3,
            _ => 0,
        }
    }
    fn clustered(self) -> bool {
        matches!(self, Self::N3 | Self::N3Recovery)
    }
    /// Whether the first reduction is staged or clustered (without contact pins).
    fn staged(self) -> bool {
        matches!(self, Self::Staged | Self::N1 | Self::N2) || self.clustered()
    }
}

/// One build with the given last resorts.
#[expect(
    clippy::too_many_arguments,
    reason = "predates the lint policy; scripts/lint_debt.py keeps the count from growing"
)]
fn build(
    tile: TileKey,
    children: &[TileGeometry],
    caps: &[usize],
    contract: &Contract,
    mapping: &BorderMap<'_>,
    assess: &mut dyn FnMut(&mut Built) -> Result<bool, JobError>,
    check: &(dyn Fn() -> Result<(), JobError> + Sync),
    resort: Resort,
    seed: Option<&Contracted>,
    repeats: &mut Repeats,
) -> Result<Outcome, JobError> {
    let fix2 = resort == Resort::Fix2;
    check()?;
    if caps.is_empty() {
        return Err(state("a parent build needs at least one cap"));
    }
    // An earlier build failed this exact contraction: it fails again with that receipt.
    // (The primary build is first, so a reuse never stands in for its relief hand-over.)
    let class = ContractionClass::of(resort, caps, seed.is_some());
    if resort != Resort::None {
        if let Some(receipt) = repeats.failed_contraction(&class) {
            repeats.reused.contractions += 1;
            return Ok(Outcome {
                p1: None,
                built: None,
                contraction_failed: true,
                attempted_topology: receipt,
                construction_dropped: Vec::new(),
                relief: None,
                reused: Reused::default(),
                retry: None,
            });
        }
    }
    let mut direct = seed.is_none() || !resort.clustered();
    let mut merged = merge(children);
    let reference = merged.clone();
    if merged.triangles.is_empty() {
        return Err(state(format!(
            "coarse tile f{}-d{} has no source triangle",
            tile.first, tile.depth
        )));
    }
    let children_error = children
        .iter()
        .map(|c| c.geometric_error)
        .fold(0., f64::max);
    let interface = &contract.interface;
    let policy = folds::Policy::last_resort(
        resort.stage(),
        tile.leaf_begin,
        tile.leaf_end,
        &contract.holders,
    );
    let n3 = resort.clustered().then_some(&policy);
    let mut topology = topology::Receipt::default();
    let mut attempted = topology::Receipt::default();
    // Coarsening only merges owners: every live parent border is a child border.
    // Nested canonical endpoints therefore make the union of child interfaces a
    // complete lookup domain. Interior vertices need no disk-backed source search.
    let mut previous_interface =
        Vec::with_capacity(children.iter().map(|c| c.interface.len()).sum());
    for child in children {
        previous_interface.extend_from_slice(&child.interface);
    }
    super::interfaces::merge_rows(&mut previous_interface);
    previous_interface.shrink_to_fit();
    let child_border = interface_points(&previous_interface);
    // The contraction guards count only exterior child rows as path witnesses.
    let leaves = [tile.leaf_begin, tile.leaf_end];
    let lookup = |k| {
        if child_border.contains(&k) {
            mapping(k)
        } else {
            Ok(None)
        }
    };
    let relieved = contract.relieved();
    let mut residue = None;
    if let Some(seed) = seed.filter(|_| resort.clustered()) {
        // A1 hand-over: continue the primary contraction, snapping only its stuck vertices,
        // licensed like any contraction (`folds::Source::for_contraction`).
        let mapped = reference
            .keys
            .iter()
            .map(|&k| lookup(k))
            .collect::<Result<Vec<_>, JobError>>()?;
        let guard = folds::Source::for_contraction(
            &reference.positions,
            &reference.triangles,
            interface,
            &previous_interface,
            leaves,
            &mapped,
        )
        .with_policy(policy.clone());
        let Some(snapped) = snap_stuck(&reference, seed, interface, &guard) else {
            if repeats.enabled {
                repeats.failed.push((class, attempted));
            }
            return Ok(Outcome {
                p1: None,
                built: None,
                contraction_failed: true,
                attempted_topology: attempted,
                construction_dropped: Vec::new(),
                relief: None,
                reused: Reused::default(),
                retry: None,
            });
        };
        merged = snapped;
    } else {
        // A1: a relieved contract contracts by collapse along its chords. Only the
        // primary build's residue is the cell's hand-over (`Outcome::relief`).
        let mut discard = None;
        let slot = if resort == Resort::None {
            &mut residue
        } else {
            &mut discard
        };
        let mut rebuilt = false;
        let contracted = topology::contract_noting(
            &mut merged,
            interface,
            &previous_interface,
            leaves,
            &lookup,
            &mut topology,
            fix2,
            n3,
            relieved.then_some(slot),
            &mut rebuilt,
        )?;
        direct &= !rebuilt && contracted;
        if !contracted {
            attempted.add(topology);
            topology = Default::default();
            if !recover_contraction(
                &mut merged,
                &reference,
                interface,
                &previous_interface,
                leaves,
                &lookup,
                caps,
                &mut topology,
                check,
                fix2,
                n3,
                relieved,
            )? {
                attempted.add(topology);
                if repeats.enabled {
                    repeats.failed.push((class, attempted));
                }
                return Ok(Outcome {
                    p1: None,
                    built: None,
                    contraction_failed: true,
                    attempted_topology: attempted,
                    construction_dropped: Vec::new(),
                    relief: residue,
                    reused: Reused::default(),
                    retry: None,
                });
            }
        }
    }
    repeats.contracted(resort, direct);
    let contracted_faces = merged.triangles.clone();
    let contracted_representative = merged.representative.clone();
    let floor = contract.scale.max(children_error);
    // Components may go only under cap pressure: the contracted input exceeds the hard
    // cap (validators refuse a drop whose children fit it). Below it, a zero floor
    // licenses no drop, even for a smaller D11 target.
    let pressure = contracted_faces.len() > *caps.last().unwrap();
    // N3's clustering may drop or close any border-free component or hole: declared,
    // ordered smallest first and covered by S2's measured G like every drop.
    let drops = if resort.clustered() {
        f64::INFINITY
    } else if pressure {
        floor
    } else {
        0.
    };
    let mut opening_pins = HashSet::default();
    // Round-zero reuse: the full-cap calls, and how many pins they started from (pins only
    // grow within a build, so an equal count is an equal set).
    let full_cap = *caps.last().unwrap();
    let mut full: Option<(usize, Vec<Call>)> = None;
    for (i, &cap) in caps.iter().enumerate() {
        if caps[..i].contains(&cap) {
            continue;
        }
        for preserve_holes in [false, true] {
            let pins_before = (repeats.enabled && cap == full_cap && !preserve_holes)
                .then_some(opening_pins.len());
            let found = assessed_attempt(
                tile,
                &merged,
                interface,
                cap,
                children_error,
                &reference,
                &contracted_faces,
                drops,
                preserve_holes,
                &mut opening_pins,
                resort,
                &policy,
                &mut attempted,
                assess,
                check,
                repeats,
                None,
            )?;
            if let Some(mut b) = found {
                attempted.add(topology);
                b.topology.add(topology);
                return Ok(Outcome {
                    p1: None,
                    built: Some(b),
                    contraction_failed: false,
                    attempted_topology: attempted,
                    construction_dropped: Vec::new(),
                    relief: None,
                    reused: Reused::default(),
                    retry: None,
                });
            }
            if cap == full_cap && repeats.enabled {
                if let Some(pins) = pins_before {
                    full = Some((pins, Vec::new()));
                }
                if let (Some((_, calls)), Some(call)) = (&mut full, &repeats.last) {
                    calls.push(call.clone());
                }
            }
        }
    }
    // The last resort runs develop's first strategies only (fixed work per stage).
    if resort.stage() > 0 {
        attempted.add(topology);
        return Ok(Outcome {
            p1: None,
            built: None,
            contraction_failed: false,
            attempted_topology: attempted,
            construction_dropped: Vec::new(),
            relief: None,
            reused: Reused::default(),
            retry: None,
        });
    }
    // D11: simplifier stagnation alone is not cap infeasibility. Deduplicate and remove
    // eligible interior components, then remesh with increasingly coarse interior cells.
    let construction_dropped = topology::cleanup(&mut merged, interface, drops, &mut topology);
    if let Some(receipt) = constrained::remesh(&mut merged, interface, *caps.last().unwrap()) {
        topology.add(receipt);
    }
    // Round 0 repeats the full-cap calls exactly when cleanup and the constrained remesh
    // left the contracted mesh as it was and the pins are those the calls started from.
    let unchanged =
        merged.triangles == contracted_faces && merged.representative == contracted_representative;
    let mut round_zero = full
        .filter(|(pins, calls)| unchanged && calls.len() == 2 && *pins == opening_pins.len())
        .map(|(_, calls)| calls);
    for round in 0..=6 {
        check()?;
        if round != 0 && !topology::remesh(&mut merged, interface, round, &mut topology) {
            continue;
        }
        for (h, preserve_holes) in [false, true].into_iter().enumerate() {
            let known = round_zero
                .as_ref()
                .filter(|_| round == 0)
                .map(|calls| calls[h].clone());
            if let Some(mut b) = assessed_attempt(
                tile,
                &merged,
                interface,
                *caps.last().unwrap(),
                children_error,
                &reference,
                &contracted_faces,
                drops,
                preserve_holes,
                &mut opening_pins,
                resort,
                &policy,
                &mut attempted,
                assess,
                check,
                repeats,
                known.as_ref(),
            )? {
                // Final comparison already counts actual changes against the reference.
                topology.dropped_components = 0;
                topology.closed_holes = 0;
                topology.opened_holes = 0;
                attempted.add(topology);
                b.topology.add(topology);
                return Ok(Outcome {
                    p1: None,
                    built: Some(b),
                    contraction_failed: false,
                    attempted_topology: attempted,
                    construction_dropped: Vec::new(),
                    relief: None,
                    reused: Reused::default(),
                    retry: None,
                });
            }
        }
        round_zero = None;
    }
    // D11 coarse drops (owner decision 2026-10-28): only once every strategy above has
    // failed, and only for cap pressure: the contracted input exceeds the cap (validators
    // refuse a coarse drop whose children fit it). Whole components with no border
    // contact go smallest first: the least prefix that fits, found by doubling and then
    // bisection (at most 2 log2(C) + 2 proposals; each prefix licenses drops below its
    // last diagonal). S2's fixed controls on every dropped triangle carry their loss into
    // the published G.
    let mut base = merged.clone();
    base.triangles = contracted_faces.clone();
    base.representative = contracted_representative;
    let candidates = if pressure {
        coarse_candidates(&base, interface, floor)
    } else {
        Vec::new()
    };
    let n = candidates.len();
    let (mut failed, mut fitted) = (0, None);
    let mut next = (n > 0).then_some(1);
    while let Some(k) = next {
        check()?;
        let license = candidates[k - 1].diagonal.next_up();
        merged.triangles.clone_from(&base.triangles);
        merged.representative.clone_from(&base.representative);
        let mut receipt = topology::Receipt::default();
        topology::cleanup(&mut merged, interface, license, &mut receipt);
        if let Some(r) = constrained::remesh(&mut merged, interface, *caps.last().unwrap()) {
            receipt.add(r);
        }
        let mut built = None;
        for preserve_holes in [false, true] {
            built = assessed_attempt(
                tile,
                &merged,
                interface,
                *caps.last().unwrap(),
                children_error,
                &reference,
                &contracted_faces,
                license,
                preserve_holes,
                &mut opening_pins,
                resort,
                &policy,
                &mut attempted,
                assess,
                check,
                repeats,
                None,
            )?;
            if built.is_some() {
                break;
            }
        }
        // The final comparison counts every published change against the reference.
        receipt.dropped_components = 0;
        receipt.closed_holes = 0;
        receipt.opened_holes = 0;
        topology.add(receipt);
        match built {
            Some(b) => fitted = Some((k, b)),
            None => failed = k,
        }
        next = match &fitted {
            None if k < n => Some((2 * k).min(n)),
            Some((fit, _)) if fit - failed > 1 => Some(failed + (fit - failed) / 2),
            _ => None,
        };
    }
    // In the last-resort build, once every strategy above failed (a parent that fits in
    // either build never reaches this). Panels: every exactly coplanar chart rebuilt from its boundary
    // (exact geometry, fewer interior samples), then the remesh rounds. Then, under cap
    // pressure, coarse-drop prefixes followed by the same sequence: all candidates are
    // probed first, so a parent no drop can fit costs one sequence; if they fit, bisect
    // for the least prefix (at most log2(C) + 1 more sequences).
    if fitted.is_none() && fix2 {
        let mut sequence = |merged: &mut Merged,
                            license: f64,
                            rounds: u32,
                            receipt: &mut topology::Receipt,
                            attempted: &mut TopologyReceipt|
         -> Result<Option<(Built, u32)>, JobError> {
            merged.triangles.clone_from(&base.triangles);
            merged.representative.clone_from(&base.representative);
            topology::cleanup(merged, interface, license, receipt);
            if let Some(r) = constrained::remesh_panels(merged, interface) {
                receipt.add(r);
            }
            for round in 0..=rounds {
                check()?;
                if round != 0 && !topology::remesh(merged, interface, round, receipt) {
                    continue;
                }
                for preserve_holes in [false, true] {
                    if let Some(b) = assessed_attempt(
                        tile,
                        merged,
                        interface,
                        *caps.last().unwrap(),
                        children_error,
                        &reference,
                        &contracted_faces,
                        license,
                        preserve_holes,
                        &mut opening_pins,
                        Resort::Fix2,
                        &folds::Policy::default(),
                        attempted,
                        assess,
                        check,
                        repeats,
                        None,
                    )? {
                        return Ok(Some((b, round)));
                    }
                }
            }
            Ok(None)
        };
        let mut run =
            |merged: &mut Merged, license: f64, rounds: u32, attempted: &mut TopologyReceipt| {
                let mut receipt = topology::Receipt::default();
                let built = sequence(merged, license, rounds, &mut receipt, attempted);
                receipt.dropped_components = 0;
                receipt.closed_holes = 0;
                receipt.opened_holes = 0;
                built.map(|b| (b, receipt))
            };
        let (b, receipt) = run(&mut merged, drops, 6, &mut attempted)?;
        topology.add(receipt);
        if let Some((b, _)) = b {
            fitted = Some((0, b));
        } else if n > 0 {
            let license = |k: usize| candidates[k - 1].diagonal.next_up();
            let (b, receipt) = run(&mut merged, license(n), 6, &mut attempted)?;
            topology.add(receipt);
            // The bisection stops each prefix at the remesh round all candidates needed
            // (a bound on work; the prefix it finds fits by construction).
            if let Some((b, rounds)) = b {
                let (mut failed, mut fit) = (0, n);
                fitted = Some((n, b));
                while fit - failed > 1 {
                    let k = failed + (fit - failed) / 2;
                    let (b, receipt) = run(&mut merged, license(k), rounds, &mut attempted)?;
                    topology.add(receipt);
                    match b {
                        Some((b, _)) => {
                            fit = k;
                            fitted = Some((k, b));
                        }
                        None => failed = k,
                    }
                }
            }
        }
    }
    if let Some((_, mut b)) = fitted {
        let kept: HashSet<Key> = b
            .geometry
            .triangles
            .iter()
            .flatten()
            .map(|&v| key(b.geometry.positions[v as usize]))
            .collect();
        b.topology.coarse_dropped_components = candidates
            .iter()
            .filter(|c| !c.keys.iter().any(|k| kept.contains(k)))
            .count() as u64;
        attempted.add(topology);
        topology.dropped_components = 0;
        topology.closed_holes = 0;
        topology.opened_holes = 0;
        b.topology.add(topology);
        return Ok(Outcome {
            p1: None,
            built: Some(b),
            contraction_failed: false,
            attempted_topology: attempted,
            construction_dropped: Vec::new(),
            relief: None,
            reused: Reused::default(),
            retry: None,
        });
    }
    attempted.add(topology);
    Ok(Outcome {
        p1: None,
        built: None,
        contraction_failed: false,
        attempted_topology: attempted,
        construction_dropped,
        relief: residue,
        reused: Reused::default(),
        retry: None,
    })
}

/// A component with no border contact at or above the G floor, which only a coarse drop
/// can remove.
struct Candidate {
    diagonal: f64,
    keys: Vec<Key>,
}

/// Coarse-drop candidates in drop order: bounding-box diagonal, then triangle count, then
/// least key. One component pass and one sort: O(F + C log C).
fn coarse_candidates(m: &Merged, interface: &[InterfaceRow], floor: f64) -> Vec<Candidate> {
    #[derive(Default)]
    struct Component {
        lo: [f64; 3],
        hi: [f64; 3],
        touch: bool,
        triangles: u64,
        keys: Vec<Key>,
    }
    let component = topology::components(m);
    let border = interface_points(interface);
    let mut components: HashMap<usize, Component> = HashMap::default();
    let mut seen = vec![false; m.keys.len()];
    for t in &m.triangles {
        let c = components
            .entry(component[t[0] as usize])
            .or_insert_with(|| Component {
                lo: [f64::MAX; 3],
                hi: [f64::MIN; 3],
                ..Default::default()
            });
        c.triangles += 1;
        for &v in t {
            let p = m.positions[v as usize].map(f64::from);
            for ((lo, hi), x) in c.lo.iter_mut().zip(&mut c.hi).zip(p) {
                *lo = lo.min(x);
                *hi = hi.max(x);
            }
            let k = m.keys[v as usize];
            c.touch |= border.contains(&k);
            if !std::mem::replace(&mut seen[v as usize], true) {
                c.keys.push(k);
            }
        }
    }
    let mut candidates: Vec<(f64, u64, Key, Vec<Key>)> = components
        .into_values()
        .filter_map(|mut c| {
            let diagonal = (0..3)
                .map(|a| (c.hi[a] - c.lo[a]).powi(2))
                .sum::<f64>()
                .sqrt();
            c.keys.sort_unstable();
            (!c.touch && diagonal >= floor).then(|| (diagonal, c.triangles, c.keys[0], c.keys))
        })
        .collect();
    candidates.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    candidates
        .into_iter()
        .map(|(diagonal, _, _, keys)| Candidate { diagonal, keys })
        .collect()
}

/// Failed contraction is not an omission decision. Preserve the old border samples
/// while reducing separate sheets at both caps, then try constructive and six bounded
/// interior remeshes. Every final contraction is checked against the original faces.
#[expect(
    clippy::too_many_arguments,
    reason = "predates the lint policy; scripts/lint_debt.py keeps the count from growing"
)]
fn recover_contraction(
    merged: &mut Merged,
    reference: &Merged,
    interface: &[InterfaceRow],
    previous: &[InterfaceRow],
    leaves: [u32; 2],
    mapping: &BorderMap<'_>,
    caps: &[usize],
    receipt: &mut TopologyReceipt,
    check: &(dyn Fn() -> Result<(), JobError> + Sync),
    fallbacks: bool,
    folds: Option<&folds::Policy>,
    relieved: bool,
) -> Result<bool, JobError> {
    let border = interface_points(previous);
    let locked: Vec<_> = merged.keys.iter().map(|k| border.contains(k)).collect();
    drop(border);
    for round in 0..caps.len() + 7 {
        check()?;
        merged.triangles.clone_from(&reference.triangles);
        merged.representative.clone_from(&reference.representative);
        let mut attempt = TopologyReceipt::default();
        if round < caps.len() {
            if caps[..round].contains(&caps[round]) {
                continue;
            }
            let (faces, _) = sheets::simplify(
                merged,
                &merged.triangles,
                &|v| locked[v as usize],
                caps[round],
            );
            if faces == merged.triangles {
                continue;
            }
            merged.triangles = faces;
            merged
                .representative
                .resize(merged.triangles.len(), reference.representative[0]);
        } else if round == caps.len() {
            let Some(r) = constrained::remesh(merged, previous, reference.triangles.len()) else {
                continue;
            };
            attempt.add(r);
        } else if !topology::remesh(merged, previous, (round - caps.len()) as u32, &mut attempt) {
            receipt.rejected_remesh_rounds += attempt.rejected_remesh_rounds;
            continue;
        }
        if topology::contract_from(
            merged,
            interface,
            previous,
            leaves,
            mapping,
            &mut attempt,
            Some(&reference.triangles),
            fallbacks,
            folds,
            // A recovery copy's residue is not the cell's: only the primary one is kept.
            relieved.then_some(&mut None),
            &mut false,
        )? {
            receipt.add(attempt);
            return Ok(true);
        }
        receipt.rejected_remesh_rounds += attempt.rejected_remesh_rounds;
    }
    Ok(false)
}

/// `assessed_attempt_inner`, or the exact result of an equal earlier call (`Repeats`):
/// `Fix2` replaying `None`, or `known` (round zero repeating the full-cap calls).
#[expect(
    clippy::too_many_arguments,
    reason = "predates the lint policy; scripts/lint_debt.py keeps the count from growing"
)]
fn assessed_attempt(
    tile: TileKey,
    merged: &Merged,
    interface: &[InterfaceRow],
    cap: usize,
    children_error: f64,
    reference: &Merged,
    contracted_faces: &[[u32; 3]],
    floor: f64,
    preserve_holes: bool,
    opening_pins: &mut HashSet<Key>,
    resort: Resort,
    policy: &folds::Policy,
    attempted: &mut TopologyReceipt,
    assess: &mut dyn FnMut(&mut Built) -> Result<bool, JobError>,
    check: &(dyn Fn() -> Result<(), JobError> + Sync),
    repeats: &mut Repeats,
    known: Option<&Call>,
) -> Result<Option<Built>, JobError> {
    if let Some(call) = repeats.replay_next(resort) {
        check()?;
        call.apply(attempted, opening_pins, &mut repeats.reused);
        repeats.reused.calls += 1;
        repeats.log(resort, &call);
        return Ok(None);
    }
    if let Some(call) = known {
        check()?;
        call.apply(attempted, opening_pins, &mut repeats.reused);
        repeats.reused.rounds += 1;
        repeats.log(resort, call);
        return Ok(None);
    }
    // The receipt (u64 sums, f64 max) and S2's statistics (u64 sums, u64 max) are commutative
    // monoids from `Default`, so a call's own contribution added once equals its rounds'.
    let mut call = Call::default();
    let out = assessed_attempt_inner(
        tile,
        merged,
        interface,
        cap,
        children_error,
        reference,
        contracted_faces,
        floor,
        preserve_holes,
        opening_pins,
        resort,
        policy,
        assess,
        check,
        &mut call,
    )?;
    attempted.add(call.attempted);
    if out.is_none() && repeats.enabled {
        repeats.log(resort, &call);
    }
    Ok(out)
}

/// Keep the source face ring around a rejected new hole before considering omission.
/// Pins grow monotonically and retries are bounded; no patch or new boundary is invented.
#[expect(
    clippy::too_many_arguments,
    reason = "predates the lint policy; scripts/lint_debt.py keeps the count from growing"
)]
fn assessed_attempt_inner(
    tile: TileKey,
    merged: &Merged,
    interface: &[InterfaceRow],
    cap: usize,
    children_error: f64,
    reference: &Merged,
    contracted_faces: &[[u32; 3]],
    floor: f64,
    preserve_holes: bool,
    opening_pins: &mut HashSet<Key>,
    resort: Resort,
    policy: &folds::Policy,
    assess: &mut dyn FnMut(&mut Built) -> Result<bool, JobError>,
    check: &(dyn Fn() -> Result<(), JobError> + Sync),
    call: &mut Call,
) -> Result<Option<Built>, JobError> {
    for round in 0..=RETRIES {
        check()?;
        let proposal = attempt(
            tile,
            merged,
            interface,
            cap,
            children_error,
            reference,
            contracted_faces,
            floor,
            preserve_holes,
            opening_pins,
            resort,
            policy,
            &mut call.refused,
        );
        let mut b = match proposal {
            Ok(b) => b,
            Err(e) if e.kind() == JobErrorKind::Unsupported => return Ok(None),
            Err(e) => return Err(e),
        };
        b.retries += round;
        b.staged = resort.staged();
        b.last_resort_stage = resort.stage();
        b.primary = resort == Resort::None;
        let accepted = assess(&mut b)?;
        call.search.add(b.search);
        if !accepted {
            b.change.receipt.rejected_hole_closures += b.change.receipt.closed_holes;
            b.change.receipt.rejected_hole_openings += b.change.receipt.opened_holes;
        }
        call.attempted.add(b.change.receipt);
        if accepted {
            return Ok(Some(b));
        }
        if round == RETRIES || b.change.receipt.opened_holes == 0 {
            break;
        }
        let rim: HashSet<Key> = b
            .change
            .opening_boundary
            .iter()
            .flatten()
            .map(|p| key(*p))
            .collect();
        let before = opening_pins.len();
        for t in &reference.triangles {
            let keys = t.map(|v| reference.keys[v as usize]);
            if keys.iter().any(|k| rim.contains(k)) {
                for k in keys {
                    if opening_pins.insert(k) {
                        call.added.push(k);
                    }
                }
            }
        }
        if opening_pins.len() == before {
            break;
        }
    }
    Ok(None)
}

/// One bounded parent proposal. Unsupported means its protected repair did not
/// produce an eligible capped result; it is not a proof of cap infeasibility. With `Fix2`,
/// when both modes fail after the touching-boundary comparison refused a proposal, reduce
/// once more with the anchored paths of touching boundaries locked
/// (`topology::touching_pins`). An abandoned staged reduction (`abandons`) fails the
/// attempt without the separate-sheets mode.
#[expect(
    clippy::too_many_arguments,
    reason = "predates the lint policy; scripts/lint_debt.py keeps the count from growing"
)]
fn attempt(
    tile: TileKey,
    merged: &Merged,
    interface: &[InterfaceRow],
    cap: usize,
    children_error: f64,
    reference: &Merged,
    contracted_faces: &[[u32; 3]],
    floor: f64,
    preserve_holes: bool,
    opening_pins: &HashSet<Key>,
    resort: Resort,
    policy: &folds::Policy,
    refused_out: &mut bool,
) -> Result<Built, JobError> {
    let mut refused = false;
    let mut abandoned = false;
    let mut remaining = REDUCTION_PASSES;
    let reduce = |locked: &HashSet<Key>,
                  sheets,
                  remaining: &mut u32,
                  refused: &mut bool,
                  abandoned: &mut bool| {
        attempt_mode(
            tile,
            merged,
            interface,
            cap,
            children_error,
            reference,
            contracted_faces,
            floor,
            preserve_holes,
            locked,
            sheets,
            remaining,
            refused,
            abandoned,
            resort,
            policy,
        )
    };
    // An overprotected ring is a failed strategy, not a cap lower bound. Both
    // strategies retain the same source guards and pre-contraction reference.
    let result = match reduce(
        opening_pins,
        false,
        &mut remaining,
        &mut refused,
        &mut abandoned,
    ) {
        Err(e) if e.kind() == JobErrorKind::Unsupported && !abandoned => reduce(
            opening_pins,
            true,
            &mut remaining,
            &mut refused,
            &mut abandoned,
        ),
        result => result,
    };
    *refused_out |= refused;
    match result {
        Err(e) if e.kind() == JobErrorKind::Unsupported && resort == Resort::Fix2 && refused => {
            let border = interface_points(interface);
            let mut locked = opening_pins.clone();
            locked.extend(
                merged
                    .keys
                    .iter()
                    .zip(topology::touching_pins(merged, interface))
                    .filter(|(k, pin)| *pin && !border.contains(*k))
                    .map(|(k, _)| *k),
            );
            if locked.len() == opening_pins.len() {
                Err(e)
            } else {
                reduce(
                    &locked,
                    false,
                    &mut { REDUCTION_PASSES },
                    &mut false,
                    &mut false,
                )
            }
        }
        result => result,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "predates the lint policy; scripts/lint_debt.py keeps the count from growing"
)]
fn attempt_mode(
    tile: TileKey,
    merged: &Merged,
    interface: &[InterfaceRow],
    cap: usize,
    children_error: f64,
    reference: &Merged,
    contracted_faces: &[[u32; 3]],
    floor: f64,
    preserve_holes: bool,
    opening_pins: &HashSet<Key>,
    separate_sheets: bool,
    remaining: &mut u32,
    touching: &mut bool,
    abandoned: &mut bool,
    resort: Resort,
    policy: &folds::Policy,
) -> Result<Built, JobError> {
    let _cpu =
        super::cpu_profile::start(super::cpu_profile::Stage::Attempt, merged.triangles.len());
    let required = || {
        let segments: HashSet<(Key, Key)> = interface
            .iter()
            .filter(|r| !r.is_vertex())
            .map(|r| (r.a, r.b))
            .collect();
        let vertices: HashSet<Key> = interface
            .iter()
            .filter(|r| r.is_vertex())
            .map(|r| r.a)
            .collect();
        (segments, vertices)
    };
    let (segments, vertices) = required();
    let (interface_segments, interface_vertices) = (segments.len(), vertices.len());
    // By induction every child kept its own outer interface, a superset of these.
    let (lost_edges, lost_points) = missing(&merged.triangles, &merged.keys, &segments, &vertices);
    if !lost_edges.is_empty() || !lost_points.is_empty() {
        return Err(state(format!(
            "children of f{}-d{} lost {} interface segments and {} interface vertices",
            tile.first,
            tile.depth,
            lost_edges.len(),
            lost_points.len()
        )));
    }
    let corners = required_corners(&merged.keys, &segments, &vertices);
    let mut locked: Vec<bool> = if preserve_holes {
        topology::protected(merged, interface, true).0
    } else {
        merged.keys.iter().map(|k| vertices.contains(k)).collect()
    };
    let contact_pins = folds::contact_pins(&merged.keys, &merged.triangles, interface);
    for (v, lock) in locked.iter_mut().enumerate() {
        *lock |= opening_pins.contains(&merged.keys[v]);
    }
    // Staged reduction checks every step with the guard, so it needs no contact pins.
    let staged_lock = (resort.staged() && !separate_sheets).then(|| locked.clone());
    for (lock, &pin) in locked.iter_mut().zip(&contact_pins) {
        *lock |= pin;
    }
    drop(contact_pins);
    drop(segments);
    drop(vertices);
    let input = merged.triangles.len();
    let mut protected = vec![false; input];
    let mut retries = 0;
    let degenerate_only = merged
        .triangles
        .iter()
        .all(|t| t[0] == t[1] || t[1] == t[2] || t[0] == t[2]);
    let mut accepted_change = None;
    let (mut output, simplifier_error, stopping) = if input <= cap {
        (merged.triangles.clone(), 0., StoppingBound::Input)
    } else if degenerate_only {
        (
            merged.triangles[..cap].to_vec(),
            0.,
            StoppingBound::TriangleBudget,
        )
    } else {
        let mut reduce = |faces: &[[u32; 3]], lock: &dyn Fn(u32) -> bool, target| {
            let reserve = u32::from(!separate_sheets);
            if *remaining <= reserve {
                return Err(JobError::new(
                    JobErrorKind::Unsupported,
                    "protected reduction exhausted its shared strategy budget",
                ));
            }
            *remaining -= 1;
            Ok(if separate_sheets {
                sheets::simplify(merged, faces, lock, target)
            } else {
                simplify(merged, faces, lock, target)
            })
        };
        let (mut output, mut error) = match &staged_lock {
            Some(lock) if resort.clustered() => cluster_reduce(
                merged,
                contracted_faces,
                interface,
                lock,
                cap,
                policy,
                resort == Resort::N3Recovery,
            ),
            Some(lock) => staged_reduce(merged, contracted_faces, interface, lock, cap, policy)
                .ok_or_else(|| {
                    *abandoned = true;
                    JobError::new(
                        JobErrorKind::Unsupported,
                        "staged reduction abandoned above twice the cap",
                    )
                })?,
            None => reduce(&merged.triangles, &|v| locked[v as usize], cap)?,
        };
        settle(merged, contracted_faces, policy, resort, &mut output);
        let mut topology_protected = false;
        let mut fold_retries = 0;
        // Only one immutable post-contraction source per retry sequence. Release
        // the interface query sets before the guard, and all repair sets before
        // meshopt, so these maps fit the same parent workspace charge.
        let mut fold_source = None;
        loop {
            let (segments, vertices) = required();
            let (edges, points) = missing_among(&output, &merged.keys, segments, vertices, &|v| {
                corners[v as usize]
            });
            let invalid = fold_source
                .get_or_insert_with(|| {
                    folds::Source::new(&merged.positions, contracted_faces)
                        .with_boundary(interface)
                        .with_policy(policy.clone())
                })
                .violations(&merged.positions, &output);
            let valid = edges.is_empty() && points.is_empty() && !invalid.iter().any(|v| *v);
            if valid {
                // Topology comparison has its own tables; do not overlap them
                // with a retained fold source. Rebuild only if it rejects.
                fold_source = None;
                accepted_change =
                    topology::changes_noting(reference, &output, interface, floor, touching);
                if accepted_change.is_some() {
                    break;
                }
            }
            let previously_protected = protected.iter().filter(|p| **p).count();
            if valid || fold_retries == FOLD_RETRIES {
                fold_source = None;
                if topology_protected {
                    return Err(JobError::new(
                        JobErrorKind::Unsupported,
                        format!("coarse tile f{}-d{}: protected reduction exhausted its repair budget for topology and orientation ({input} input triangles, {} protected, cap {cap})",
                            tile.first, tile.depth, protected.iter().filter(|p| **p).count()),
                    ));
                }
                // Keep these carriers in the SAME partition as all previous fold
                // protection. A fresh whole-mesh reduction would discard that evidence.
                for (keep, support) in protected.iter_mut().zip(topology::support_faces(
                    merged,
                    interface,
                    preserve_holes,
                )) {
                    *keep |= support;
                }
                topology_protected = true;
                fold_retries = 0;
            } else {
                fold_retries += 1;
            }
            retries += 1;
            let edges: HashSet<(Key, Key)> = edges.into_iter().collect();
            let points: HashSet<Key> = points.into_iter().collect();
            let mut carried = if separate_sheets {
                vec![false; invalid.len()]
            } else {
                Vec::new()
            };
            for (i, t) in merged.triangles.iter().enumerate() {
                let o = t.map(|v| merged.keys[v as usize]);
                if (0..3)
                    .any(|k| edges.contains(&edge(o[k], o[(k + 1) % 3])) || points.contains(&o[k]))
                {
                    protected[i] = true;
                }
                // A full vertex star can consume the cap even on a two-sided plate.
                // The sheet retry retains one fresh local carrier per offending
                // corner per round; all failures are rechecked on the next proposal.
                let needed = t
                    .iter()
                    .any(|&v| invalid[v as usize] && (!separate_sheets || !carried[v as usize]));
                if needed && (!separate_sheets || !protected[i]) {
                    protected[i] = true;
                    if separate_sheets {
                        for &v in t {
                            carried[v as usize] = true;
                        }
                    }
                }
            }
            drop(carried);
            if protected.iter().filter(|p| **p).count() == previously_protected {
                return Err(JobError::new(
                    JobErrorKind::Unsupported,
                    "protected reduction made no progress",
                ));
            }
            drop(edges);
            drop(points);
            drop(invalid);
            if separate_sheets {
                // Partition incidence workspace and the cached Source must not
                // overlap; the regular path keeps its established retry cache.
                fold_source = None;
            }
            let keep: Vec<[u32; 3]> = merged
                .triangles
                .iter()
                .zip(&protected)
                .filter(|(_, p)| **p)
                .map(|(t, _)| *t)
                .collect();
            let rest: Vec<[u32; 3]> = merged
                .triangles
                .iter()
                .zip(&protected)
                .filter(|(_, p)| !**p)
                .map(|(t, _)| *t)
                .collect();
            let kept: HashSet<u32> = keep.iter().flatten().copied().collect();
            let (mut reduced, e) = if rest.is_empty() {
                (Vec::new(), 0.)
            } else {
                reduce(
                    &rest,
                    &|v| locked[v as usize] || kept.contains(&v),
                    cap.saturating_sub(keep.len()),
                )?
            };
            reduced.extend(keep);
            output = reduced;
            settle(merged, contracted_faces, policy, resort, &mut output);
            error = e;
        }
        if output.len() > cap {
            return Err(JobError::new(
                JobErrorKind::Unsupported,
                format!(
                    "coarse tile f{}-d{}: its locked outer interface ({} segments, {} vertices) \
                     and {} protected faces cannot be simplified to the {cap}-triangle cap \
                     ({input} input triangles, {} after simplification)",
                    tile.first,
                    tile.depth,
                    interface_segments,
                    interface_vertices,
                    protected.iter().filter(|p| **p).count(),
                    output.len()
                ),
            ));
        } else {
            (output, error, StoppingBound::TriangleBudget)
        }
    };
    if matches!(stopping, StoppingBound::Input)
        && folds::Source::new(&merged.positions, contracted_faces)
            .with_boundary(interface)
            .with_policy(policy.clone())
            .violations(&merged.positions, &output)
            .iter()
            .any(|v| *v)
    {
        return Err(JobError::new(
            JobErrorKind::Unsupported,
            "remeshing introduces coincident or folded faces",
        ));
    }
    if output.is_empty() {
        return Err(JobError::new(
            JobErrorKind::Unsupported,
            format!(
                "coarse tile f{}-d{} simplified to no triangles",
                tile.first, tile.depth
            ),
        ));
    }
    // Drops go smallest first (validators check it): extra smaller drops, all licensed,
    // invalidate the loop's comparison.
    if topology::order_drops(reference, &mut output, interface, children_error) {
        accepted_change = None;
        // Meshopt kept only smaller border-free components than one it dropped: this
        // strategy fails, and the next cap, remesh or D11 stage runs (its cleanup keeps
        // the largest).
        if output.is_empty() {
            return Err(JobError::new(
                JobErrorKind::Unsupported,
                format!(
                    "coarse tile f{}-d{}: drop order would empty the tile",
                    tile.first, tile.depth
                ),
            ));
        }
    }
    // The successful loop check used these same immutable inputs. Preserve its
    // witnesses before compaction; input/degenerate-only paths still compare here.
    let topology_change = accepted_change
        .or_else(|| topology::changes_noting(reference, &output, interface, floor, touching));
    let Some(change) = topology_change else {
        return Err(JobError::new(
            JobErrorKind::Unsupported,
            "simplification removes a border-connected component or touching boundary loop",
        ));
    };
    if !simplifier_error.is_finite() {
        return Err(state("meshopt reported a nonfinite error"));
    }

    // Compact to the vertices the output uses, in first-use order.
    let mut remap = vec![u32::MAX; merged.keys.len()];
    let mut geometry = TileGeometry {
        key: tile,
        ells: Vec::new(),
        positions: Vec::new(),
        triangles: Vec::with_capacity(output.len()),
        representative: Vec::with_capacity(output.len()),
        primitives: Vec::new(),
        interface: interface.to_vec(),
        geometric_error: 0.,
        published_error: 0.,
        surface_error: 0.,
        decoded_override: Vec::new(),
        texture: Default::default(),
        quick: false,
        lease: None,
    };
    let mut out_locked = Vec::new();
    for t in &output {
        geometry.triangles.push(t.map(|v| {
            let slot = &mut remap[v as usize];
            if *slot == u32::MAX {
                *slot = geometry.positions.len() as u32;
                geometry.ells.push(merged.ells[v as usize]);
                geometry.positions.push(merged.positions[v as usize]);
                out_locked.push(locked[v as usize]);
            }
            *slot
        }));
    }
    geometry.primitives.push(merged.representative[0]);
    geometry.representative.resize(output.len(), 0);
    geometry.interface.shrink_to_fit();
    geometry.ells.shrink_to_fit();
    geometry.positions.shrink_to_fit();
    geometry.triangles.shrink_to_fit();
    geometry.representative.shrink_to_fit();
    geometry.primitives.shrink_to_fit();
    Ok(Built {
        locked: out_locked,
        generated: Vec::new(),
        stopping,
        simplifier_error,
        children_error,
        input_triangles: input as u32,
        protected_faces: protected.iter().filter(|p| **p).count() as u32,
        retries,
        last_resort: false,
        staged: false,
        rejection: None,
        primary: false,
        p1: false,
        last_resort_stage: 0,
        relief_stuck: 0,
        interface_vertices: interface_vertices as u32,
        interface_segments: interface_segments as u32,
        reoriented: 0,
        search: Default::default(),
        topology: change.receipt,
        change,
        controls: Default::default(),
        geometry,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The 0.4.2 owner rule (`abandons`). A staged reduction still above twice the cap when
    /// step 12 begins (the thirteenth, counted across merge rounds) is abandoned. One at or
    /// below twice the cap, or at any other step, carries on.
    /// An `n` x `n` grid (`2 n^2` faces), no interface: with every vertex locked, a staged
    /// reduction can never take a step.
    fn grid(n: u32) -> Merged {
        let positions: Vec<[f32; 3]> = (0..=n)
            .flat_map(|j| (0..=n).map(move |i| [i as f32, j as f32, 0.]))
            .collect();
        let triangles: Vec<[u32; 3]> = (0..n)
            .flat_map(|j| {
                (0..n).flat_map(move |i| {
                    let v = j * (n + 1) + i;
                    [[v, v + 1, v + n + 2], [v, v + n + 2, v + n + 1]]
                })
            })
            .collect();
        Merged {
            keys: positions.iter().map(|&p| key(p)).collect(),
            ells: vec![0; positions.len()],
            representative: vec![
                SourcePrimitive {
                    node: 0,
                    mesh: 0,
                    primitive: 0,
                    expanded_ordinal: 0,
                    material: u32::MAX,
                };
                triangles.len()
            ],
            positions,
            triangles,
        }
    }

    fn tile(positions: Vec<[f32; 3]>, triangles: Vec<[u32; 3]>) -> TileGeometry {
        TileGeometry {
            key: TileKey {
                first: 0,
                end: 1,
                depth: 0,
                leaf_begin: 0,
                leaf_end: 1,
            },
            ells: vec![0; positions.len()],
            positions,
            representative: vec![0; triangles.len()],
            triangles,
            primitives: Vec::new(),
            interface: Vec::new(),
            geometric_error: 0.,
            published_error: 0.,
            surface_error: 0.,
            decoded_override: Vec::new(),
            texture: Default::default(),
            quick: false,
            lease: None,
        }
    }

    /// Point components: the degenerate faces sharing no point with a face on three
    /// distinct points, once each by their points across children. A needle on the surface
    /// is not one; a face touching only that needle is. With no surface at all (where
    /// `merge` keeps every face) there are none, so nothing is published twice.
    #[test]
    fn point_components_are_the_degenerate_faces_off_the_surface() {
        let far = [9., 9., 9.];
        let a = tile(
            vec![
                [0., 0., 0.],
                [1., 0., 0.],
                [0., 0., 1.],
                [0.5, 1., 0.5],
                [0.5, 2., 0.5],
                far,
            ],
            vec![[0, 1, 2], [0, 0, 3], [3, 3, 4], [5, 5, 5], [5, 5, 5]],
        );
        let b = || tile(vec![far], vec![[0, 0, 0]]);
        let points = Points::of(&[a, b()]);
        let faces: Vec<[[f32; 3]; 3]> = points
            .faces
            .iter()
            .map(|f| f.map(|v| points.positions[v]))
            .collect();
        assert_eq!(
            faces,
            vec![[[0.5, 1., 0.5], [0.5, 1., 0.5], [0.5, 2., 0.5]], [far; 3]]
        );
        assert_eq!(points.positions.len(), 3);
        assert!(Points::of(&[b(), b()]).faces.is_empty());
    }

    #[test]
    fn a_staged_reduction_above_twice_the_cap_at_step_twelve_is_abandoned() {
        let cap = 100;
        assert!(abandons(12, 2 * cap + 1, cap));
        assert!(!abandons(12, 2 * cap, cap));
        assert!(!abandons(11, 3 * cap, cap));
        assert!(!abandons(13, 3 * cap, cap));
        // A fully locked grid never reduces and merges no carrier. Every step is refused
        // and halves, from a third of the excess down to `MIN_STEP`. 32,768 faces start at
        // 10,889 and are still stepping at step 12, above twice the cap. 8,192 faces start
        // at 2,697 and stop after 11 steps, so that reduction ends unchanged, not abandoned.
        let reduce = |merged: &Merged| {
            staged_reduce(
                merged,
                &merged.triangles,
                &[],
                &vec![true; merged.positions.len()],
                cap,
                &folds::Policy::default(),
            )
        };
        let large = grid(128);
        assert_eq!(large.triangles.len(), 32_768);
        assert!(reduce(&large).is_none());
        let small = grid(64);
        let (faces, _) = reduce(&small).expect("ends before step 12");
        assert_eq!(faces, small.triangles);
        assert!(faces.len() > 2 * cap);
    }

    /// An abandoned staged reduction fails its attempt without the separate-sheets retry,
    /// as the measured replays did. The attempt returns the abandon itself; had the retry
    /// run, its own failure would replace that error. Opening pins on every vertex lock the
    /// whole grid. A reduction that ends before step 12 fails its own way and falls through
    /// to the retry as before.
    #[test]
    fn an_abandoned_staged_attempt_skips_the_separate_sheets_retry() {
        let cap = 100;
        let fail = |merged: &Merged, resort| {
            let pins: HashSet<Key> = merged.keys.iter().copied().collect();
            let tile = TileKey {
                first: 0,
                end: merged.triangles.len() as u64,
                depth: 0,
                leaf_begin: 0,
                leaf_end: 1,
            };
            let error = attempt(
                tile,
                merged,
                &[],
                cap,
                0.,
                merged,
                &merged.triangles,
                1.,
                false,
                &pins,
                resort,
                &folds::Policy::default(),
                &mut false,
            )
            .expect_err("a locked grid cannot fit the cap");
            assert_eq!(error.kind(), JobErrorKind::Unsupported);
            error.message().to_string()
        };
        let abandoned = "staged reduction abandoned above twice the cap";
        let large = grid(128);
        assert_eq!(fail(&large, Resort::Staged), abandoned);
        assert_eq!(fail(&large, Resort::N1), abandoned);
        assert_ne!(fail(&large, Resort::None), abandoned);
        assert_ne!(fail(&grid(64), Resort::Staged), abandoned);
    }

    /// A1 → N3 hand-over: border chain a-m-b with m left on chord a-b (t 0.25) and an
    /// interior apex c. `snap_stuck` moves m onto a, drops the face it degenerates and
    /// keeps the chord, licensed as any contraction is; a snap that leaves no face on the
    /// chord, or a stuck entry naming another vertex, is refused.
    #[test]
    fn handed_over_stuck_vertices_snap_onto_their_chords() {
        let p = [[0., 0., 0.], [1., 0.1, 0.], [2., 0., 0.], [1., 1., 0.]];
        let k: Vec<Key> = p.iter().map(|&q| key(q)).collect();
        let (a, m, b) = (k[0], k[1], k[2]);
        let merged = |triangles: Vec<[u32; 3]>| Merged {
            keys: k.clone(),
            ells: vec![0; 4],
            positions: p.to_vec(),
            representative: vec![
                SourcePrimitive {
                    node: 0,
                    mesh: 0,
                    primitive: 0,
                    expanded_ordinal: 0,
                    material: u32::MAX,
                };
                triangles.len()
            ],
            triangles,
        };
        let interface = [
            InterfaceRow::new(0, a, a, 0, 1),
            InterfaceRow::new(0, b, b, 0, 1),
            InterfaceRow::new(0, a.min(b), a.max(b), 0, 1),
        ];
        let previous = [
            InterfaceRow::new(0, a.min(m), a.max(m), 0, 1),
            InterfaceRow::new(0, m.min(b), m.max(b), 0, 1),
        ];
        let mapped = [None, Some((a, b, 0.25, 0)), None, None];
        let stuck = || {
            vec![Stuck {
                vertex: 1,
                key: m,
                chord: [a, b],
                t: 0.25,
            }]
        };
        let check = |triangles: Vec<[u32; 3]>, stuck: Vec<Stuck>| {
            let reference = merged(triangles);
            let guard = folds::Source::for_contraction(
                &reference.positions,
                &reference.triangles,
                &interface,
                &previous,
                [0, 0],
                &mapped,
            )
            .with_policy(folds::Policy::last_resort(
                3,
                0,
                1,
                &super::super::borders::holders_from_rows(&interface),
            ));
            let seed = Contracted {
                merged: reference.clone(),
                stuck,
            };
            snap_stuck(&reference, &seed, &interface, &guard).map(|m| m.triangles)
        };
        assert_eq!(
            check(vec![[0, 1, 3], [1, 2, 3]], stuck()),
            Some(vec![[0, 2, 3]])
        );
        assert_eq!(check(vec![[0, 1, 2]], stuck()), None);
        let mut wrong = stuck();
        wrong[0].key = b;
        assert_eq!(check(vec![[0, 1, 3], [1, 2, 3]], wrong), None);
    }

    /// A target above the face count is the target equal to it, on both paths (the
    /// fixed-sheet shortcut and the FFI, taken for a non-finite extent) and through
    /// `sheets::simplify`, whose proportional split over-asks per sheet when the whole
    /// target over-asks (contraction recovery passes the tile cap). Without the clamp a
    /// debug build aborts in meshopt's `target_index_count <= index_count` assert.
    #[test]
    fn simplify_targets_above_the_face_count_keep_the_input() {
        let grid = |far: bool| {
            let mut positions = Vec::new();
            for y in 0..6 {
                for x in 0..6 {
                    positions.push([x as f32, y as f32, ((x * 3 + y) % 4) as f32 * 0.1]);
                }
            }
            if far {
                // A non-finite extent keeps the FFI path for satisfied targets.
                positions[35] = [f32::MAX, 0., 0.];
                positions[0] = [-f32::MAX, 0., 0.];
            }
            let mut triangles = Vec::new();
            for y in 0..5u32 {
                for x in 0..5u32 {
                    let a = y * 6 + x;
                    triangles.push([a, a + 1, a + 7]);
                    triangles.push([a, a + 7, a + 6]);
                }
            }
            Merged {
                keys: positions.iter().copied().map(key).collect(),
                ells: vec![1; positions.len()],
                positions,
                triangles,
                representative: vec![],
            }
        };
        for far in [false, true] {
            let merged = grid(far);
            let faces = merged.triangles.clone();
            for locked in [false, true] {
                let lock = |_: u32| locked;
                let at = simplify(&merged, &faces, &lock, faces.len());
                for over in [faces.len() + 1, 2 * faces.len(), 5_077, usize::MAX / 3] {
                    let above = simplify(&merged, &faces, &lock, over);
                    assert_eq!(above.0, at.0, "far {far} locked {locked} target {over}");
                    assert_eq!(above.1.to_bits(), at.1.to_bits());
                    let sheets = sheets::simplify(&merged, &faces, &lock, over);
                    let sheets_at = sheets::simplify(&merged, &faces, &lock, faces.len());
                    assert_eq!(sheets.0, sheets_at.0, "sheets far {far} target {over}");
                    assert_eq!(sheets.1.to_bits(), sheets_at.1.to_bits());
                }
                if !far {
                    // A satisfied target leaves the input, as meshopt does in release.
                    assert_eq!(at.0, faces);
                }
            }
        }
    }

    #[test]
    fn fixed_sheet_shortcut_matches_pinned_meshopt_with_degeneracies() {
        for seed in 0..32u32 {
            let positions: Vec<_> = (0..12)
                .map(|i| {
                    if seed % 4 == 0 {
                        [0., -0., 0.]
                    } else {
                        [((i * 7 + seed) % 5) as f32, (i % 3) as f32, 0.]
                    }
                })
                .collect();
            // Includes repeated positions/indices, duplicate and reversed faces,
            // nonmanifold shared edges and unused vertices. No cleanup is implied.
            let triangles = vec![
                [1, 2, 3],
                [3, 2, 1],
                [1, 2, 3],
                [1, 2, 4],
                [1, 5, 2],
                [1, 1, 6],
                [7, 8, 9],
            ];
            let merged = Merged {
                keys: positions.iter().copied().map(key).collect(),
                ells: vec![1; positions.len()],
                positions,
                triangles: triangles.clone(),
                representative: vec![],
            };
            for (locked, target) in [(true, 0), (true, 3), (false, triangles.len())] {
                let indices: Vec<_> = triangles.iter().flatten().copied().collect();
                let mut actual = vec![0; indices.len()];
                let locks = vec![u8::from(locked); merged.positions.len()];
                let mut error = -1f32;
                // SAFETY: buffers cover the declared indices/vertices, positions
                // are tightly packed f32x3, and all indices are in range.
                let n = unsafe {
                    meshopt::ffi::meshopt_simplifyWithAttributes(
                        actual.as_mut_ptr(),
                        indices.as_ptr(),
                        indices.len(),
                        merged.positions.as_ptr().cast::<f32>(),
                        merged.positions.len(),
                        12,
                        std::ptr::null(),
                        0,
                        std::ptr::null(),
                        0,
                        locks.as_ptr(),
                        target * 3,
                        f32::MAX,
                        meshopt::SimplifyOptions::ErrorAbsolute.bits(),
                        &mut error,
                    )
                };
                actual.truncate(n);
                assert_eq!(actual, indices);
                assert_eq!(error.to_bits(), 0);
                let mut local = vec![u32::MAX; merged.positions.len()];
                let (output, estimate) =
                    simplify_mapped(&merged, &triangles, &|_| locked, target, &mut local);
                assert_eq!(output, triangles);
                assert_eq!(estimate.to_bits(), 0);
                assert!(local.iter().all(|&i| i == u32::MAX));
            }
        }
        assert!(!finite_extent(
            &[[f32::MAX, 0., 0.], [-f32::MAX, 0., 0.]],
            &[[0, 1, 0]]
        ));
        assert!(!finite_extent(&[[f32::NAN, 0., 0.]], &[[0, 0, 0]]));
    }

    #[test]
    fn parent_mapping_queries_only_child_interfaces_and_keeps_the_contracted_arc() {
        let parent = TileKey {
            first: 0,
            end: 2,
            depth: 0,
            leaf_begin: 0,
            leaf_end: 1,
        };
        let positions = vec![
            [0., 0., 0.],
            [0.5, 0., 0.],
            [1., 0., 0.],
            [0., 1., 0.],
            [1., 1., 0.],
        ];
        let [a, middle, b] = [key(positions[0]), key(positions[1]), key(positions[2])];
        let child = TileGeometry {
            key: TileKey { depth: 1, ..parent },
            positions,
            ells: vec![1; 5],
            triangles: vec![[0, 1, 3], [1, 4, 3], [1, 2, 4]],
            representative: vec![0; 3],
            primitives: vec![SourcePrimitive {
                node: 0,
                mesh: 0,
                primitive: 0,
                expanded_ordinal: 0,
                material: u32::MAX,
            }],
            interface: vec![
                InterfaceRow::new(0, a, middle, 0, 1),
                InterfaceRow::new(0, middle, b, 0, 1),
            ],
            geometric_error: 0.,
            published_error: 0.,
            surface_error: 0.,
            decoded_override: Vec::new(),
            texture: Default::default(),
            quick: false,
            lease: None,
        };
        let calls = std::cell::Cell::new(0);
        let built = build_parent(
            parent,
            &[child],
            &[8],
            &Contract {
                depth: 0,
                interface: vec![InterfaceRow::new(0, a, b, 0, 1)],
                certificates: vec![],
                terminal_vertices: vec![],
                holders: vec![],
                scale: 0.,
                relief_floor: 0.,
            },
            &|p| {
                assert!([a, middle, b].contains(&p), "interior source lookup");
                calls.set(calls.get() + 1);
                Ok((p == middle).then_some((a, b, 0.5, 1)))
            },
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
        assert_eq!(calls.get(), 3);
        let geometry = built.geometry;
        let keys: Vec<_> = geometry.positions.iter().copied().map(key).collect();
        let absent = missing(
            &geometry.triangles,
            &keys,
            &[edge(a, b)].into_iter().collect(),
            &HashSet::default(),
        );
        assert!(absent.0.is_empty());
        assert!(built.topology.contracted_vertices > 0);
    }

    /// A thin tetrahedron over a flat triangle (6 faces, 3 interface points), one tile.
    fn thin_tetrahedron() -> (Merged, Vec<InterfaceRow>, TileKey) {
        let positions = vec![
            [0., 0., 0.],
            [1., 0., 0.],
            [0., 1., 0.],
            [0.25, 0.25, 0.01],
            [1. / 3., 1. / 3., 0.],
        ];
        let triangles = vec![
            [0, 1, 4],
            [1, 2, 4],
            [2, 0, 4],
            [0, 3, 1],
            [1, 3, 2],
            [2, 3, 0],
        ];
        let merged = Merged {
            keys: positions.iter().copied().map(key).collect(),
            ells: vec![0; positions.len()],
            positions,
            representative: vec![
                SourcePrimitive {
                    node: 0,
                    mesh: 0,
                    primitive: 0,
                    expanded_ordinal: 0,
                    material: u32::MAX,
                };
                triangles.len()
            ],
            triangles,
        };
        let interface = (0..3)
            .map(|v| InterfaceRow::new(0, merged.keys[v], merged.keys[v], 0, 1))
            .collect();
        let tile = TileKey {
            first: 0,
            end: 6,
            depth: 0,
            leaf_begin: 0,
            leaf_end: 1,
        };
        (merged, interface, tile)
    }

    /// Contraction reuse keys (`ContractionClass`). The primary build, `Staged`, `N1` and `N2`
    /// contract alike; `Fix2` (fallbacks) and the clustered `N3` do not, nor does a relief
    /// seed. `N3Recovery` repeats `N3` only when its recovery caps reduce to the same rounds.
    /// A wrong key is the way a reuse can go wrong: it would hand a build another's failure.
    #[test]
    fn contraction_classes_equal_only_for_equal_contraction_arguments() {
        let class = |resort, caps: &[usize], seeded| ContractionClass::of(resort, caps, seeded);
        let caps = [6144, 8192];
        let primary = class(Resort::None, &caps, false);
        for resort in [Resort::Staged, Resort::N1, Resort::N2] {
            assert!(class(resort, &caps, false) == primary);
            // A relief seed only reaches the clustered contraction.
            assert!(class(resort, &caps, true) == primary);
        }
        assert!(class(Resort::Fix2, &caps, false) != primary);
        assert!(class(Resort::N3, &caps, false) != primary);
        assert!(class(Resort::None, &[8192], false) != primary);
        assert!(class(Resort::N3, &caps, true) != class(Resort::N3, &caps, false));
        assert!(
            class(Resort::N3Recovery, &[8192, 8192], false) == class(Resort::N3, &[8192], false)
        );
        assert!(
            class(Resort::N3Recovery, &[6144, 8192], false) != class(Resort::N3, &[8192], false)
        );
    }

    /// `Fix2` replays the primary build's failed calls only up to the first that set the
    /// touching-refusal flag. From there `attempt`'s `Fix2` branch can differ, so that call
    /// and every later one run live (`assess` sees their proposals) and add their own pins,
    /// not the logged ones.
    #[test]
    fn fix2_replay_stops_at_the_first_refused_call_and_runs_live() {
        let (merged, interface, tile) = thin_tetrahedron();
        let logged = |x: f32| key([x, 7., 0.]);
        let mut repeats = Repeats::new(true);
        repeats.contracted(Resort::None, true);
        for (refused, x) in [(false, 1.), (true, 2.), (false, 3.)] {
            repeats.log(
                Resort::None,
                &Call {
                    refused,
                    added: vec![logged(x)],
                    ..Call::default()
                },
            );
        }
        repeats.contracted(Resort::Fix2, true);
        let mut pins = HashSet::default();
        let mut attempted = TopologyReceipt::default();
        for live in [false, true, true] {
            let mut assessed = 0;
            let out = assessed_attempt(
                tile,
                &merged,
                &interface,
                6,
                0.,
                &merged,
                &merged.triangles,
                1.,
                false,
                &mut pins,
                Resort::Fix2,
                &folds::Policy::default(),
                &mut attempted,
                &mut |_: &mut Built| {
                    assessed += 1;
                    Ok(false)
                },
                &|| Ok(()),
                &mut repeats,
                None,
            )
            .unwrap();
            assert!(out.is_none());
            assert_eq!(assessed > 0, live);
        }
        assert_eq!(repeats.reused.calls, 1);
        assert!(pins.contains(&logged(1.)));
        assert!(!pins.contains(&logged(2.)) && !pins.contains(&logged(3.)));
    }

    #[test]
    fn thin_tetrahedron_collapse_retries_instead_of_publishing_fresh_twins() {
        let (merged, interface, tile) = thin_tetrahedron();
        let source = folds::Source::new(&merged.positions, &merged.triangles);
        let (raw, _) = simplify(&merged, &merged.triangles, &|v| v < 3, 2);
        assert!(
            source
                .violations(&merged.positions, &raw)
                .iter()
                .any(|v| *v),
            "{raw:?}"
        );
        let pins = HashSet::default();
        assert!(attempt(
            tile,
            &merged,
            &interface,
            2,
            0.,
            &merged,
            &merged.triangles,
            1.,
            false,
            &pins,
            Resort::None,
            &folds::Policy::default(),
            &mut false,
        )
        .is_err());
        let built = attempt(
            tile,
            &merged,
            &interface,
            6,
            0.,
            &merged,
            &merged.triangles,
            1.,
            false,
            &pins,
            Resort::None,
            &folds::Policy::default(),
            &mut false,
        )
        .unwrap();
        assert_eq!(built.geometry.triangles.len(), 6);
        assert_eq!(built.reoriented, 0);
    }
}
