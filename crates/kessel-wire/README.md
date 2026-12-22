# kessel-wire

A compact binary wire format ("k1") for sending terminal grid snapshots and
deltas over a websocket: the binary form of
[kessel-grid](https://github.com/AlakazamLabs/kessel-term/tree/main/crates/kessel-grid)'s `TermGridSnapshot` and `TermGridDelta`.

> Part of the Kessel family of open-source terminal crates by Alakazam Labs.
> Source: <https://github.com/AlakazamLabs/kessel-term>.

## What's in it

The `k1` module:

- `encode_snapshot` / `encode_delta` produce one binary frame each;
- `decode_frame` reads one back into a `WireFrame`.

A k1 frame carries exactly what the JSON form carries in fewer bytes (no
field names or quoting; how many fewer depends on the screen), and decoding
it reproduces the same object. Integers are little-endian with a fixed
layout, run text is length-prefixed UTF-8, a sentinel stands for "terminal
default" colour, and the style flags fit in one byte. The full layout is in the
`k1` module docs, which are the single source of truth.

The intended transport is one websocket per viewer. The server sends a snapshot
on connect and deltas after that as binary messages. Other events and the
client's input stay JSON text. This crate holds the codec only.

## Example

An encode/decode round trip. This example runs as a doctest.

```rust
use kessel_grid::grid_snapshot::{CellRun, CursorSnapshot, TermGridSnapshot};
use kessel_wire::k1::{decode_frame, encode_snapshot, WireFrame};

let run = CellRun {
    text: "hello".into(),
    fg: Some(0xff8800), // 0xRRGGBB; None = the terminal's default colour
    bg: None,
    bold: true,
    italic: false,
    underline: false,
    inverse: false,
    dim: false,
    strikeout: false,
    wrapped: None,
    cols: None,
};
let snapshot = TermGridSnapshot {
    pane_id: "pane-1".into(),
    cols: 80,
    rows: 24,
    grid: vec![vec![run]],
    scrollback: vec![],
    cursor: CursorSnapshot { row: 0, col: 5, visible: true },
    version: 1,
    display_offset: 0,
    mouse_report: false,
    sgr_mouse: false,
    alt_screen: false,
};

let bytes = encode_snapshot(&snapshot); // send as one websocket binary message
let WireFrame::Snapshot(back) = decode_frame(&bytes).unwrap() else {
    panic!("a snapshot decodes as a snapshot");
};
assert_eq!(back.grid[0][0].text, "hello");
assert_eq!(back.grid[0][0].fg, Some(0xff8800));
```

## What "k1" means

"k1" is wire format version 1. Every frame starts with three bytes:

| Byte | Value | Meaning |
|---|---|---|
| 0 | `0x6B` (ASCII `k`) | magic byte (`WIRE_MAGIC`) |
| 1 | `1` | format version (`WIRE_VERSION`) |
| 2 | `1` or `2` | frame kind: snapshot or delta |

`decode_frame` returns a `WireDecodeError` for any other magic byte, version
or kind, and for a truncated frame, invalid UTF-8 or bytes after the end of
the frame (a frame is exactly one message). It never guesses. The
next incompatible layout gets version 2, so a decoder that only knows k1
refuses it instead of misreading it. (History from before 0.1.0: a style
bit, `has-cols`, for runs with wide or zero-width characters, was added
while k1 was still unpublished. Every published k1 encoder and decoder
knows it.)

The k1 layout and the refusals are this crate's API: changing either is a
breaking change.

## Decoders in other languages

Browsers need a decoder in their own language. None is published with this
crate yet; the `k1` module docs are the spec to write one from. The source
tree has shared test vectors,
[`tests/vectors/k1.json`](https://github.com/AlakazamLabs/kessel-term/blob/main/crates/kessel-wire/tests/vectors/k1.json): frames as hex with the JSON
object each decodes to, and frames every decoder must refuse. This crate's
tests check its encoder and decoder against that file, and so does the
TypeScript decoder in [K5](https://k5.dev) (Alakazam Labs' AI workspace
tool); [`tests/vectors/README.md`](https://github.com/AlakazamLabs/kessel-term/blob/main/crates/kessel-wire/tests/vectors/README.md) says
how another decoder uses it. The vectors are not in the published package.

A decoder whose numbers are doubles reads the `u64` frame `version` exactly
only below 2^53.

## How the crates fit

Three crates make a terminal that runs on a server and that any number of
viewers can watch and type into over a websocket:

1. [**kessel-pty**](https://github.com/AlakazamLabs/kessel-term/tree/main/crates/kessel-pty) keeps the programs alive: it owns their
   PTYs in its own process and keeps their output in a ring.
2. Their output feeds an [`alacritty_terminal`](https://crates.io/crates/alacritty_terminal)
   `Term`, which runs the terminal emulation.
3. [**kessel-grid**](https://github.com/AlakazamLabs/kessel-term/tree/main/crates/kessel-grid) turns that `Term` into snapshots and
   deltas.
4. **kessel-wire** (this crate) encodes the snapshots and deltas as compact
   binary websocket messages.

kessel-wire depends on kessel-grid (for the types it encodes) and on nothing
else. kessel-crdt and kessel-sync are unrelated sibling crates in the Kessel
family; nothing here depends on them.

Used in [K5](https://k5.dev) (Alakazam Labs), an AI workspace tool, for its
terminal and agent sessions.

## Features, MSRV and platforms

No optional features. The minimum supported Rust version is 1.88 (it
follows kessel-grid). Plain Rust with no OS calls; builds wherever
kessel-grid does.

## Issues

The source is in [`crates/kessel-wire`](https://github.com/AlakazamLabs/kessel-term/tree/main/crates/kessel-wire), and its issues
are on that repository's tracker:

- [report a bug or ask a question](https://github.com/AlakazamLabs/kessel-term/issues/new) (say it's about
  kessel-wire);
- [the issues so far](https://github.com/AlakazamLabs/kessel-term/issues).

## Security

Please report vulnerabilities privately, never in a public issue: see
[SECURITY.md](https://github.com/AlakazamLabs/kessel-term/blob/main/SECURITY.md)
(GitHub's private vulnerability reporting on the Security tab of
[AlakazamLabs/kessel-term](https://github.com/AlakazamLabs/kessel-term/security)). A decoder
crash or hang on a crafted frame counts.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](https://github.com/AlakazamLabs/kessel-term/blob/main/crates/kessel-wire/LICENSE-APACHE))
- MIT license ([LICENSE-MIT](https://github.com/AlakazamLabs/kessel-term/blob/main/crates/kessel-wire/LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in the work by you, as defined in the Apache-2.0 license, shall be
dual licensed as above, without any additional terms or conditions.
