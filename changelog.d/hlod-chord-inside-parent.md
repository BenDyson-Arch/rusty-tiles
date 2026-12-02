### Fixed

- Validation: a coarse tile holding, inside it, a chord that its children delivered for
  their shared border arc is no longer refused as an `interfaceWinding` overlap when the
  arc carries a nonmanifold book (for example overlapping curtain faces hanging from a
  terrain seam). The chord now stands for that arc, as a tile's own contracted chords do:
  its faces must correspond, one to one and on their own sides, to source faces on every
  edge of every arc a descendant delivers it for. A book on such a chord that no
  descendant delivered, or with more pages than the source arc, is still refused.
