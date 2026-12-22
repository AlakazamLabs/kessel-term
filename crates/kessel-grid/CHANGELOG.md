# Changelog

## 0.1.0 (2026-12-21)

The first release.

- `grid_snapshot`: `TermGridSnapshot` and `TermGridDelta` built from an
  `alacritty_terminal` `Term` (rows as style runs with soft-wrap and
  column-span hints, scrollback, cursor, mouse and alternate-screen modes),
  with `build_emit` and `drain_damage` to turn the Term's damage into the
  next frame.
- `grid_types`: the compact line model (`GridUpdate`, `CompactLine`,
  `StyleSpan`).
- The `grid_snapshot` types serialize and deserialize as camelCase JSON;
  the `grid_types` types serialize only, with snake_case field names. The
  JSON shapes follow the crate's semver.
- MSRV: Rust 1.88.
