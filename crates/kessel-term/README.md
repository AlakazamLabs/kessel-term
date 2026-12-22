# kessel-term

A headless terminal session: one PTY, one authoritative screen, any number
of viewers, and a controller that can restart without losing either.

> Part of the Kessel family of open-source terminal crates by Alakazam Labs.
> Source: <https://github.com/AlakazamLabs/kessel-term>.

A `Session` runs a program on a PTY, feeds its output into an
[`alacritty_terminal`](https://crates.io/crates/alacritty_terminal) screen
and serves that screen to viewers: websockets, windows, anything that
can carry frames. It has no server, no async runtime and no accounts of its
own; the embedder plugs those in.

## What's in it

- **Sessions** (`Session`): spawn, input with a budget (a program that stops
  reading never blocks anyone), debounced resizes clamped to an optional
  pin, labels, screen inspection (`visible_rows`, `scan_rows` with OSC 8
  links, `snapshot`), and events (`subscribe_events`) that never count as a
  viewer.
- **Viewers** (`Session::attach_viewer`, `ViewerHandle`): one shared frame
  emitter per session builds each frame once and encodes it once per
  format (JSON, or k1 binary from
  [kessel-wire](https://github.com/AlakazamLabs/kessel-term/tree/main/crates/kessel-wire)),
  16 ms coalescing, no blank frames while a resize settles. Claimers drive
  the PTY size (the active one), watchers see the same screen; when the
  active viewer leaves, the most recent survivor takes over. Ack-gated
  pacing pauses a slow viewer alone and brings it back with one snapshot.
  Clipboard writes go only to the active claimer. Access is the embedder's
  (`Authorizer`), checked live.
- **Restarts** (`Session::detach`, `Session::adopt`): a controller lets go
  of a session on a
  [kessel-pty](https://github.com/AlakazamLabs/kessel-term/tree/main/crates/kessel-pty)
  host without ending its program, saving the screen at the first byte it
  hasn't fully seen (`KTSNAP01`: postcard, then gzip). The next controller
  restores it and replays only what came after; the program's queries,
  bells and clipboard writes from replayed output are never acted on
  again. A running session also checkpoints its screen, so a crash
  restores too.
- **OSC 5377** (feature `osc-5377`): the program can learn that its session
  survived a restart, how many viewers watch, and when to redraw. Off
  until the embedder grants consent for that program; only live output is
  answered; presence is withheld unless offered.
- **Backends** (`PtyBackend`): a `kessel-ptyd` host (`ptyd`, Unix;
  `kessel-ptyd` is kessel-pty's daemon binary), an in-process PTY or
  Windows ConPTY (`local-pty`, the backend on Windows), and an in-memory host for
  tests (`backend::fake`). Your own plugs in the same way.
- **Taps** (`ByteTap`): the embedder's own view of the raw output, every
  byte marked live or replayed (after a controller restart) so it acts on
  live output only.

## Example

A session on the in-memory backend with one viewer. This example runs as
a doctest.

```rust
use std::sync::Arc;
use std::time::Duration;
use kessel_term::backend::fake::FakePtyBackend;
use kessel_term::{AllowAll, Session, SessionId, SessionOptions, SpawnSpec, ViewerOptions, ViewerOutbound};

let host = FakePtyBackend::new();
let id = SessionId::new("readme").unwrap();
let session = Session::spawn(id.clone(), SpawnSpec::new(["program"]).size(40, 5), Arc::new(host.clone()), SessionOptions::default()).unwrap();

let mut viewer = session.attach_viewer(ViewerOptions::new(()), Arc::new(AllowAll)).unwrap();
let first = viewer.initial_frames();
assert!(matches!(&first[0], ViewerOutbound::Grid(f) if f.full)); // a full snapshot first

host.output(&id, b"hello\r\n"); // what the program writes
let mut got_text = false;
while let Some(out) = viewer.next_outbound(Duration::from_millis(500)).unwrap() {
    if let ViewerOutbound::Grid(frame) = out {
        got_text |= frame.json().contains("hello"); // or frame.k1() for the binary wire
    }
}
assert!(got_text);
assert_eq!(session.visible_text_rows()[0], "hello");
```

`examples/two_viewers.rs` shows two viewers at different sizes and a slow
one; `examples/survive_restart.rs` a real controller restart on a
`kessel-ptyd` host.

## Features, MSRV and platforms

| Feature | Default | What it adds |
|---|---|---|
| `ptyd` | yes | `backend::ptyd::PtydBackend`, sessions on a `kessel-ptyd` host that outlive their controller (Unix; ignored elsewhere). |
| `wire` | yes | `GridFrame::k1`, the k1 binary frames, and `WireFormat::K1` viewers, which are ack-gated by default (paused past 32 frames or 2 MiB unacknowledged). |
| `osc-5377` | yes | The OSC 5377 host (`osc5377`). Consent is off in every session until granted. |
| `local-pty` | no | `backend::local::LocalPtyBackend`, an in-process Unix PTY or Windows ConPTY, and `backend::win_cmd` (Windows program lookup). |

On Windows build with `--no-default-features --features local-pty,wire,osc-5377`
(the `kessel-ptyd` host is Unix only). The minimum supported Rust version is
1.88 (`alacritty_terminal` 0.26 and its dependency tree).

`unsafe` code is denied crate-wide; the `local-pty` backend allows it at
three sites, each with its `SAFETY` comment: registering the PTY with the
poller and, on Unix, signalling the program's process group and setting the
terminal size.

## Dependencies

[kessel-grid](https://github.com/AlakazamLabs/kessel-term/tree/main/crates/kessel-grid)
(the screen's frames), kessel-wire, kessel-pty and
[osc-5377](https://github.com/AlakazamLabs/osc-5377) (optional, by
feature), `alacritty_terminal` 0.26 and `vte` 0.15, `serde`, `serde_json`,
`postcard` and `flate2` (saved screens), `parking_lot` and `log`; `libc`
on Unix and `polling` with `local-pty`. `alacritty_terminal` is licensed
Apache-2.0 only, so a build that uses this crate carries an Apache-2.0
dependency whichever licence you take this crate under.

## Known issues: upstream vte

This crate builds and is tested against `vte` 0.15.0 from crates.io with no
patches, and guards against two of its problems before any byte reaches the
parser (`vte_safe`):

- a 2-byte UTF-8 character split between two reads, followed by an ASCII
  byte and another non-ASCII character, loses the ASCII byte: the guard
  never ends a read inside a character;
- an OSC string has no size limit: the guard holds each OSC itself and
  drops one over its budget whole (16 KiB, 1.5 MiB for OSC 52, the
  clipboard writes).

`vte` 0.15.0 also logs unhandled OSC strings, contents included, at the
`log` crate's debug level. Keep `vte`'s debug logging off where terminal
output may be private.

## Compatibility

The frame shapes are kessel-grid's (camelCase JSON) and kessel-wire's (k1)
and follow their semver. The saved-screen format is `KTSNAP01` with a
format version: an unknown version (or any other file) decodes as nothing
and the session replays its host's ring instead. A session keeps its own
state in its host's meta under the key `kessel_term`.

## Issues

The source is in [`crates/kessel-term`](https://github.com/AlakazamLabs/kessel-term/tree/main/crates/kessel-term), and its issues
are on that repository's tracker:

- [report a bug or ask a question](https://github.com/AlakazamLabs/kessel-term/issues/new) (say it's about
  kessel-term);
- [the issues so far](https://github.com/AlakazamLabs/kessel-term/issues).

## Security

Please report vulnerabilities privately, never in a public issue: see
[SECURITY.md](https://github.com/AlakazamLabs/kessel-term/blob/main/SECURITY.md)
(GitHub's private vulnerability reporting on the Security tab of
[AlakazamLabs/kessel-term](https://github.com/AlakazamLabs/kessel-term/security)).

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](https://github.com/AlakazamLabs/kessel-term/blob/main/crates/kessel-term/LICENSE-APACHE))
- MIT license ([LICENSE-MIT](https://github.com/AlakazamLabs/kessel-term/blob/main/crates/kessel-term/LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in the work by you, as defined in the Apache-2.0 license, shall be
dual licensed as above, without any additional terms or conditions.
