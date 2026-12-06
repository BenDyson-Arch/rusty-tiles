### Changed

- `mesh --coarseMode ideal` (the default) falls back to quick: a cell whose ideal
  build fails, and every cell above it, publishes a quick coarse tile, so no cell
  is omitted for its border (only a cell even the quick build cannot fit is
  omitted). An archive with a fallback declares `rustyTiles.coarseMode = "ideal"`
  in `tileset.json`; archives whose ideal builds all succeed are unchanged. The
  producer no longer publishes descendant (root) recovery; `validate` still
  checks archives that carry it.
