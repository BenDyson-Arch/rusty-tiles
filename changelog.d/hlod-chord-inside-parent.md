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
