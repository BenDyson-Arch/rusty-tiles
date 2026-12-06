### Changed

- `validate` accepts `rustyTiles.coarseMode = "ideal"` in `tileset.json`: ideal
  mode's fallback archives, whose quick tiles (cells whose ideal build failed, and
  every cell above them) form an upward-closed region of at least one tile. Ideal
  tiles beside quick ones keep every exact-seam check. An archive declaring either
  `coarseMode` must not declare `descendantRecovery`; `"ideal"` with no quick tile,
  and any other mode, are refused. Archives without `coarseMode` validate as before.
