### Added

- `mesh --coarseMode quick` (Python `coarse_mode="quick"`): every coarse (HLOD)
  tile is its children's surface reduced to the triangle cap with no shared-border
  contract, skirted by at most 2 G where it meets its neighbours, so no cell is
  omitted for its border. Its geometric error is measured and certified as for
  ideal tiles. A quick archive declares
  `asset.extras.rustyTiles.coarseMode = "quick"` in `tileset.json`, and each quick
  payload declares `asset.extras.rustyTiles.coarse`. `validate` checks the
  declarations (a quick archive is all quick), the skirts and that quick tiles have
  quick parents, exempts quick borders from the exact-seam checks, and reports skirt
  coverage (`interfaceCensus.quickUncoveredBorderEdges`). `--coarseMode ideal` stays
  the default; leaves are identical in both modes.

### Changed

- `mesh --coarseMode ideal` (the default) falls back to quick: a cell whose ideal
  build fails, and every cell above it, publishes a quick coarse tile, so no cell
  is omitted for its border (only a cell even the quick build cannot fit is
  omitted). An archive with a fallback declares
  `asset.extras.rustyTiles.coarseMode = "ideal"` in `tileset.json`; archives whose
  ideal builds all succeed are unchanged. `validate` accepts the `"ideal"`
  declaration when the quick tiles form an upward-closed region of at least one
  tile, and keeps every exact-seam check on the ideal tiles beside them; `"ideal"`
  with no quick tile, and any other mode, are refused.
- The producer no longer publishes descendant (root) recovery; ideal
  mode's fallback replaces it. `validate` still checks 0.4.x archives that carry
  it, and refuses `descendantRecovery` in an archive that declares `coarseMode`.
  `mesh-inspect --forecast` keeps its counts and reports that ideal mode builds the
  predicted cells quick.

### Fixed

- Validation: a coarse tile holding, inside it, a chord that its children delivered for
  their shared border arc is no longer refused as an `interfaceWinding` overlap when the
  arc carries a nonmanifold book (for example overlapping curtain faces hanging from a
  terrain seam). The chord now stands for that arc, as a tile's own contracted chords do:
  its faces must correspond, one to one and on their own sides, to source faces on every
  edge of every arc a descendant delivers it for. A book on such a chord that no
  descendant delivered, or with more pages than the source arc, is still refused.
- HLOD: a contracted border chord whose endpoints an inner face already joins (the base
  of a border "ear") is licensed by the directions of its source arc, not by that inner
  edge's own counts. Where the faces beyond that edge were two-sided (a face and its
  reversed twin), the old licence let a coarse tile deliver both directions on the chord,
  and `validate` refused it (`interfaceWinding: decoded chord direction is not witnessed
  along its source arc`).
- HLOD: at a last resort, a cell's seam ownership no longer licenses a border chord whose
  source arc runs both ways (the inside flips at a contracted vertex, so the arc licenses
  the chord in neither direction). It was taken for a new seam edge, and the coarse tile
  delivered a face on it that `validate` refused (`interfaceWinding: decoded chord
  direction is not witnessed along its source arc`).
- HLOD: an ideal coarse tile keeps its children's point components (source faces
  whose corners weld onto one or two points and touch no surface face, which leaves
  publish as degenerate faces) as those same faces, at their leaf-canonical
  positions, as many as fit under the triangle cap and within a quarter of it.
  Before, an ideal tile
  dropped them and S2 measured their distance into its geometric error and every
  ancestor's, so a stray point far from the surface set G for the coarse levels above
  it. Quick tiles already keep them.
