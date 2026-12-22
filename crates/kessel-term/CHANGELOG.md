# Changelog

## 0.1.0 (2026-12-22)

The first release.

- `Session`: one program on a PTY from a pluggable `PtyBackend`, its
  output fed into an `alacritty_terminal` screen on a driver thread of its
  own, input through a budgeted queue on a writer thread (refused whole,
  never blocking, when the program stops reading), debounced resizes
  clamped to an optional pin (`set_pinned`), labels with a source
  (`LabelSource`), screen inspection (`visible_rows`, `visible_text_rows`,
  `scan_rows` with OSC 8 links, `snapshot`, `screen_before_resize`,
  `bracketed_paste_active`), and events (`subscribe_events`) that never
  count as a viewer.
- Restarts: `detach` lets go without ending the program and saves the
  screen at the first byte it has not fully seen; `adopt` restores it and
  replays only what came after (or keeps the saved text and scrollback when
  the host's ring moved past it), with the program's queries unanswered and
  its bells and clipboard writes unsignalled for every replayed byte;
  running sessions checkpoint their screen. The session keeps its label,
  pin and OSC 5377 counters in the host's meta under `kessel_term`.
- Viewers: `attach_viewer` and `ViewerHandle`, served by one shared frame
  emitter per session (16 ms coalescing, damage drained with no viewers,
  no blank frames while a resize settles, JSON and k1 encodings made once
  per frame and only while a viewer uses them); claimer and watcher modes,
  the active slot, ephemeral claim pins, successor election when the active
  viewer leaves, clipboard writes for the active claimer only, ack-gated
  pacing with a quiet resume or one catch-up snapshot, the attach settle
  fence, paced and byte-bounded refreshes (`ViewerInbound::Resync`), and
  live revocation through the `Authorizer`. `ViewerInbound::from_json`
  reads the JSON messages a client sends.
- Backends: `backend::ptyd::PtydBackend` (a `kessel-ptyd` host; re-attaches
  across overruns and host reconnects; feature `ptyd`, Unix),
  `backend::local::LocalPtyBackend` (an in-process PTY or Windows ConPTY,
  with `backend::win_cmd` for Windows program lookup; feature `local-pty`),
  `backend::fake::FakePtyBackend` (in memory, for tests), and
  `backend::env` (a child's environment, locale and command line).
- OSC 5377 host (`osc5377`, feature `osc-5377`): consent off until granted,
  live output only, `presence` withheld unless offered, the protocol's
  rate limits, `attached` after an adoption or a gap, counters and the
  grant kept across restarts. `Osc5377Host` works without a `Session`.
- `ByteTap`: the raw output, each byte marked live or replayed, with gaps,
  re-attaches and the close.
- `shadow`: the byte-exact scanner that tracks the first stream offset the
  screen has not fully seen (unfinished escape and UTF-8 sequences, open
  DEC 2026 synchronized updates).
- `snapshot`: saved screens (`Snapshot`) with their stream offset, encoded
  as `KTSNAP01` + format version + gzip of postcard; bounded decoding;
  `past_a_gap` for a ring that wrapped past the saved offset. Storage is
  pluggable (`SnapshotStore`), with a private-file store
  (`FileSnapshotStore`) and an in-memory one (`MemorySnapshotStore`).
- `vte_safe`: a guard in front of the `vte` 0.15 parser that never splits a
  UTF-8 character between parser calls (the upstream dropped-byte bug) and
  bounds every OSC string (16 KiB, 1.5 MiB for OSC 52; an OSC over its
  budget is dropped whole).
- `auth`: the `Authorizer` trait, `ViewerCapabilities`, `AllowAll` and
  `Fixed`. `clock`: the `Clock` trait, `SystemClock` and `ManualClock`.
- MSRV: Rust 1.88.
