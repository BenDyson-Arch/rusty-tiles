### Fixed

- HLOD: a recovered root (root recovery v2) declares the dropped child components the
  validator recounts when a published frontier tile holds a face with a repeated corner,
  such as a degenerate source triangle that a leaf publishes, or a coarse face whose
  snapped corners meet. Such a face no longer joins components in the producer's count,
  components are formed over delivered positions, and the root's kept points are those of
  its own faces on three distinct points. Before, the root could declare fewer drops than
  `validate` recounted (`coarseDrops`).
