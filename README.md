# kessel-term

The Kessel terminal crate family by Alakazam Labs: composable Rust crates for
server-hosted, websocket-delivered terminals.

## Crates

- [`crates/kessel-pty`](crates/kessel-pty) — Per-user PTY host library and
  `kessel-ptyd` binary that keeps terminal sessions alive across controller
  restarts.
- [`crates/kessel-grid`](crates/kessel-grid) — Terminal grid model for remote
  rendering: snapshots and deltas of an `alacritty_terminal` `Term`, plus a
  compact line model.
- [`crates/kessel-wire`](crates/kessel-wire) — Compact binary wire format
  ("k1") for encoding and decoding `kessel-grid` snapshots and deltas over a
  websocket.
- [`crates/kessel-term`](crates/kessel-term) — Restart-surviving multiplayer
  terminal session library composing `kessel-pty`, `kessel-grid`, `kessel-wire`,
  and `osc-5377`.

These Kessel terminal crates are separate from the Kessel engine crates (such
as `kessel-crdt`).

## Licence

Dual-licensed under either of:

- MIT license ([LICENSE-MIT](LICENSE-MIT))
- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))

at your option.

## Issues

Report bugs or request features at
<https://github.com/AlakazamLabs/kessel-term/issues/new>.

## Security

Please report security vulnerabilities privately via GitHub's private
vulnerability reporting on this repository's **Security** tab; see
[SECURITY.md](SECURITY.md).
