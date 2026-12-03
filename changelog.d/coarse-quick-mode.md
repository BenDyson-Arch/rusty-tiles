### Added

- `mesh --coarseMode quick` (Python `coarse_mode="quick"`): every coarse (HLOD)
  tile is its children's surface reduced to the triangle cap with no shared-border
  contract, skirted by at most 2 G where it meets its neighbours, so no cell is
  omitted for its border. Its geometric error is measured and certified as for
  ideal tiles. A quick archive declares `rustyTiles.coarseMode = "quick"` in
  `tileset.json` and each quick payload declares `asset.extras.rustyTiles.coarse`;
  `validate` checks the declarations (a quick archive is all quick), the skirts and
  that quick tiles have quick parents, exempts quick borders from the exact-seam
  checks, and reports skirt coverage (`interfaceCensus.quickUncoveredBorderEdges`).
  `--coarseMode ideal` stays the default and is unchanged; leaves are identical in
  both modes.
