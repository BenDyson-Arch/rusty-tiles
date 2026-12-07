### Fixed

- HLOD: an ideal coarse tile keeps its children's point components (source faces
  whose corners weld onto one or two points and touch no surface face, which leaves
  publish as degenerate faces) as those same faces, at their leaf-canonical
  positions, as many as the triangle cap leaves room for. Before, an ideal tile
  dropped them and S2 measured their distance into its geometric error and every
  ancestor's, so a stray point far from the surface set G for the coarse levels above
  it. Quick tiles already keep them.
