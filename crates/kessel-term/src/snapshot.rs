//! Saved screens: a session's whole screen at a known stream offset, so a
//! controller that restarts rebuilds the screen and replays only the
//! output after it.
//!
//! When a controller lets go of a session (`Session::detach`) it
//! saves the session's screen together with the stream offset of the first
//! byte the screen has NOT seen ([`crate::shadow::Shadow::partial_start`],
//! exact once a synchronized update is flushed). A running session also
//! checkpoints the same way while its output changes, so a crash restores
//! too. The next controller rebuilds the screen from the snapshot and
//! replays only the output after that offset: the whole scrollback comes
//! back even when the PTY host's ring has wrapped past it, and a
//! full-screen program's screen is exact. When the ring has wrapped past
//! the saved offset too, the saved text and scrollback still come back
//! ([`Snapshot::past_a_gap`]) and the whole ring replays on top.
//!
//! **Content:** the active screen with its scrollback, both cursors with
//! their pen and pending wrap, the private-mode bits (with the kitty
//! keyboard flags), the cursor style, the palette, the size and the
//! offset. **Restore order:** a fresh screen at the snapshot's size, then a
//! prelude of escape sequences (the alternate screen first, origin mode
//! before the cursors, then the other modes, kitty flags, cursor style,
//! palette), then the grid, then both cursors, then a resize to the live
//! size, then the replayed tail. **Not restored:** the inactive screen, the
//! scrolling region, tab stops, the title stack, the charsets and the
//! parser's mid-sequence state.
//!
//! **Encoding** ([`Snapshot::encode`]): the magic `KTSNAP01`, a big-endian
//! `u32` format version ([`FORMAT`]), then gzip of the postcard encoding of
//! [`Snapshot`]. Decoding is bounded: at most [`MAX_RAW`] bytes inflated,
//! and a cursor that isn't on the grid it came with is refused. Screen
//! contents only: never environment values, tokens or keys.
//!
//! **Storage** is the embedder's ([`SnapshotStore`]); [`FileSnapshotStore`]
//! keeps one private file per session, [`MemorySnapshotStore`] keeps them
//! in memory.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use alacritty_terminal::event::{EventListener, VoidListener};
use alacritty_terminal::grid::{Dimensions, Grid};
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::cell::Cell;
use alacritty_terminal::term::{Term, TermMode};
use alacritty_terminal::vte::ansi::{CursorShape, Processor};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::config::SessionId;
use crate::error::Error;
use crate::screen::{new_term, TermSize, MAX_COLS, MAX_ROWS, SCROLLBACK_CAP};

/// A saved-screen file larger than this is refused (and removed). A full
/// 5,000-line scrollback is well under 8 MiB.
pub const MAX_FILE: u64 = 64 << 20;
/// The most a saved screen may inflate to. A full 5,000-line scrollback at
/// 200 columns is under 16 MiB.
pub const MAX_RAW: u64 = 64 << 20;
/// The file magic.
pub const MAGIC: &[u8; 8] = b"KTSNAP01";
/// The format version after the magic. A change in layout bumps it; an
/// unknown version decodes as nothing and the session replays from the
/// ring.
pub const FORMAT: u32 = 1;

/// Palette entries a terminal program can set with OSC 4/10/11/12: the 256
/// indexed colours plus foreground (256), background (257), cursor (258).
const PALETTE_SETTABLE: usize = 259;

/// A cursor as saved: position, pen and pending wrap.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapCursor {
    /// The line (0 = the top of the screen).
    pub line: i32,
    /// The column.
    pub column: usize,
    /// The pen: the attributes new characters get.
    pub template: Cell,
    /// The next character wraps first (the cursor is past the right
    /// margin).
    pub input_needs_wrap: bool,
}

/// One session's screen at a known stream offset.
///
/// The grid and cell types are `alacritty_terminal`'s (the crate re-exports
/// it as [`crate::alacritty_terminal`], so an embedder that builds a
/// `Snapshot` itself, for example from an older format of its own, uses
/// the same version).
///
/// Deserializing (with any serde format) checks the grid the way
/// [`Snapshot::decode`] does: bytes whose parts don't hold together are an
/// error, never an unchecked grid.
#[derive(Debug, Clone, Serialize)]
pub struct Snapshot {
    /// The first stream byte NOT on this screen: replay starts here.
    pub ring_offset: u64,
    /// Columns.
    pub cols: usize,
    /// Rows.
    pub rows: usize,
    /// The active grid with its scrollback.
    pub grid: Grid<Cell>,
    /// The cursor.
    pub cursor: SnapCursor,
    /// The saved cursor (DECSC).
    pub saved_cursor: SnapCursor,
    /// `TermMode` bits.
    pub mode_bits: u32,
    /// Cursor shape: 0 block, 1 underline, 2 beam, 3 hollow, 4 hidden.
    pub cursor_shape: u8,
    /// The cursor blinks.
    pub cursor_blinking: bool,
    /// Palette entries that differ from unset: (index, r, g, b).
    pub palette: Vec<(u16, u8, u8, u8)>,
}

fn snap_cursor(c: &alacritty_terminal::grid::Cursor<Cell>) -> SnapCursor {
    SnapCursor { line: c.point.line.0, column: c.point.column.0, template: c.template.clone(), input_needs_wrap: c.input_needs_wrap }
}

fn shape_code(s: CursorShape) -> u8 {
    match s {
        CursorShape::Block => 0,
        CursorShape::Underline => 1,
        CursorShape::Beam => 2,
        CursorShape::HollowBlock => 3,
        CursorShape::Hidden => 4,
    }
}

impl Snapshot {
    /// Capture `term` with `ring_offset` = the first byte it has not seen.
    /// The caller holds the Term (or its lock) and has already flushed any
    /// synchronized update.
    pub fn capture<L: EventListener>(term: &Term<L>, ring_offset: u64) -> Snapshot {
        let grid = term.grid();
        let style = term.cursor_style();
        let colors = term.colors();
        let palette = (0..PALETTE_SETTABLE).filter_map(|i| colors[i].map(|c| (i as u16, c.r, c.g, c.b))).collect();
        Snapshot {
            ring_offset,
            cols: grid.columns(),
            rows: grid.screen_lines(),
            grid: grid.clone(),
            cursor: snap_cursor(&grid.cursor),
            saved_cursor: snap_cursor(&grid.saved_cursor),
            mode_bits: term.mode().bits(),
            cursor_shape: shape_code(style.shape),
            cursor_blinking: style.blinking,
            palette,
        }
    }

    /// The escape sequences that put a fresh Term (same config) into this
    /// snapshot's modes, cursor style and palette: the alternate screen
    /// first, origin mode before the cursors are set.
    pub fn prelude(&self, defaults: TermMode) -> Vec<u8> {
        let mode = TermMode::from_bits_truncate(self.mode_bits);
        let mut out = Vec::new();
        if mode.contains(TermMode::ALT_SCREEN) {
            out.extend_from_slice(b"\x1b[?1049h");
        }
        // (mode, DEC private number): the private modes DECSET can set.
        const DEC_MODES: &[(TermMode, u16)] = &[
            (TermMode::ORIGIN, 6),
            (TermMode::APP_CURSOR, 1),
            (TermMode::SHOW_CURSOR, 25),
            (TermMode::LINE_WRAP, 7),
            (TermMode::MOUSE_REPORT_CLICK, 1000),
            (TermMode::MOUSE_DRAG, 1002),
            (TermMode::MOUSE_MOTION, 1003),
            (TermMode::FOCUS_IN_OUT, 1004),
            (TermMode::UTF8_MOUSE, 1005),
            (TermMode::SGR_MOUSE, 1006),
            (TermMode::ALTERNATE_SCROLL, 1007),
            (TermMode::URGENCY_HINTS, 1042),
            (TermMode::BRACKETED_PASTE, 2004),
        ];
        for &(m, n) in DEC_MODES {
            if mode.contains(m) != defaults.contains(m) {
                let c = if mode.contains(m) { 'h' } else { 'l' };
                out.extend_from_slice(format!("\x1b[?{n}{c}").as_bytes());
            }
        }
        // ANSI (non-private) modes: IRM (4), LNM (20).
        for (m, n) in [(TermMode::INSERT, 4u16), (TermMode::LINE_FEED_NEW_LINE, 20)] {
            if mode.contains(m) != defaults.contains(m) {
                let c = if mode.contains(m) { 'h' } else { 'l' };
                out.extend_from_slice(format!("\x1b[{n}{c}").as_bytes());
            }
        }
        if mode.contains(TermMode::APP_KEYPAD) != defaults.contains(TermMode::APP_KEYPAD) {
            out.extend_from_slice(if mode.contains(TermMode::APP_KEYPAD) { b"\x1b=" } else { b"\x1b>" });
        }
        // Kitty keyboard flags (TermMode bits 18..=22, in protocol order):
        // push them as the current set.
        let kitty = (self.mode_bits >> 18) & 0x1f;
        if kitty != 0 {
            out.extend_from_slice(format!("\x1b[>{kitty}u").as_bytes());
        }
        // DECSCUSR: 1/2 block, 3/4 underline, 5/6 beam (odd = blinking).
        let base = match self.cursor_shape {
            0 => Some(1),
            1 => Some(3),
            2 => Some(5),
            _ => None, // hollow and hidden are not settable by DECSCUSR
        };
        if let Some(b) = base {
            let n = if self.cursor_blinking { b } else { b + 1 };
            out.extend_from_slice(format!("\x1b[{n} q").as_bytes());
        }
        for &(i, r, g, b) in &self.palette {
            let rgb = format!("rgb:{r:02x}/{g:02x}/{b:02x}");
            let osc = match i {
                0..=255 => format!("\x1b]4;{i};{rgb}\x07"),
                256 => format!("\x1b]10;{rgb}\x07"),
                257 => format!("\x1b]11;{rgb}\x07"),
                258 => format!("\x1b]12;{rgb}\x07"),
                _ => continue,
            };
            out.extend_from_slice(osc.as_bytes());
        }
        out
    }

    /// Apply this snapshot to a FRESH Term built at the snapshot's size,
    /// then resize it to `cols`×`rows`. The caller has muted the
    /// listener's replies to queries: the prelude must not answer anything
    /// into the program.
    pub fn restore_into<L: EventListener>(&self, term: &mut Term<L>, cols: usize, rows: usize) {
        let defaults = *term.mode();
        let mut parser: Processor = Processor::new();
        parser.advance(term, &self.prelude(defaults));
        *term.grid_mut() = self.grid.clone();
        let g = term.grid_mut();
        // The limits a file carries are not trusted: the session's own.
        g.update_history(SCROLLBACK_CAP);
        g.scroll_display(alacritty_terminal::grid::Scroll::Bottom);
        for (dst, src) in [(&mut g.cursor, &self.cursor), (&mut g.saved_cursor, &self.saved_cursor)] {
            dst.point = Point::new(Line(src.line), Column(src.column));
            dst.template = src.template.clone();
            dst.input_needs_wrap = src.input_needs_wrap;
            // Not saved: a fresh Term's, whether this snapshot came from a
            // file or straight from a capture.
            dst.charsets = Default::default();
        }
        if cols != self.cols || rows != self.rows {
            term.resize(TermSize::new(cols, rows));
        }
    }

    /// For a ring that has moved past this snapshot's offset: the output
    /// between the two is gone, so the snapshot can't be continued
    /// exactly. Keep what the screen showed, its text and scrollback (and
    /// the cursor style and palette), and reset what the lost output may
    /// have changed: every mode (mouse and keyboard reporting, bracketed
    /// paste, origin, insert, …), the pen, the charsets and the saved
    /// cursor. `None` on the alternate screen: its grid has no scrollback
    /// to keep, and putting it back could leave the Term on a screen the
    /// program has since left.
    ///
    /// The seam: the ring starts at an arbitrary byte and is fed exactly as
    /// it is, so nothing it writes may land on the saved text. The visible
    /// rows go up into the scrollback (as a clear screen would push them)
    /// and the ring starts on a blank screen at its top-left corner, so
    /// every earlier line stays whole above the replay, wherever the cursor
    /// stood. The ring's first, partial line is alone on its row; a UTF-8
    /// character cut at the ring's start shows as one U+FFFD, and the tail
    /// of a cut escape sequence (its ESC lost) prints as plain text and
    /// never applies. Nothing else is inserted (no marker).
    pub fn past_a_gap(&self) -> Option<Snapshot> {
        if TermMode::from_bits_truncate(self.mode_bits).contains(TermMode::ALT_SCREEN) {
            return None;
        }
        let plain = || SnapCursor { line: 0, column: 0, template: Cell::default(), input_needs_wrap: false };
        let mut grid = self.grid.clone();
        // Rows cleared by the push take the plain pen, not a stale colour.
        grid.cursor.template = Cell::default();
        grid.clear_viewport();
        Some(Snapshot { mode_bits: TermMode::default().bits(), grid, cursor: plain(), saved_cursor: plain(), ..self.clone() })
    }

    /// The bytes to save: `KTSNAP01`, the format version, then gzip of the
    /// postcard encoding.
    pub fn encode(&self) -> io::Result<Vec<u8>> {
        let raw = postcard::to_allocvec(self).map_err(io::Error::other)?;
        let mut out = Vec::with_capacity(raw.len() / 8 + 16);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&FORMAT.to_be_bytes());
        let mut gz = flate2::write::GzEncoder::new(out, flate2::Compression::fast());
        gz.write_all(&raw)?;
        gz.finish()
    }

    /// `None` for a foreign file (any other magic, including other
    /// programs' older formats), another format version, or corrupt data.
    /// Bounded: the gzip stream inflates to at most [`MAX_RAW`] bytes, so a
    /// hostile file can't exhaust memory.
    pub fn decode(bytes: &[u8]) -> Option<Snapshot> {
        let rest = bytes.strip_prefix(MAGIC.as_slice())?;
        let (ver, body) = rest.split_at_checked(4)?;
        if u32::from_be_bytes(ver.try_into().ok()?) != FORMAT {
            return None;
        }
        let mut raw = Vec::new();
        flate2::read::GzDecoder::new(body).take(MAX_RAW + 1).read_to_end(&mut raw).ok()?;
        if raw.len() as u64 > MAX_RAW {
            return None;
        }
        // The grid's own internals (its ring buffer and rows) are never
        // taken from the file: the bytes go into a plain mirror first, are
        // checked and rebuilt there, and only then become a Grid.
        // Snapshot's Deserialize goes through the checked mirror.
        postcard::from_bytes(&raw).ok()
    }

    /// Whether this snapshot can be used at all: a size in bounds
    /// (1..=[`MAX_COLS`] by 1..=[`MAX_ROWS`]) that the grid really has, at
    /// most [`SCROLLBACK_CAP`] lines of scrollback, a view no further up
    /// than the scrollback, every row exactly as wide as the screen, both cursors on it, a palette of settable
    /// entries. A grid whose internals don't hold together (a crafted file)
    /// panics while it is looked at: that panic is caught and means no.
    pub fn is_sane(&self) -> bool {
        let dims_ok = (1..=MAX_COLS).contains(&self.cols) && (1..=MAX_ROWS).contains(&self.rows);
        let palette_ok = self.palette.len() <= PALETTE_SETTABLE && self.palette.iter().all(|p| (p.0 as usize) < PALETTE_SETTABLE);
        let cursor_ok = |c: &SnapCursor| c.column < self.cols && c.line >= 0 && (c.line as usize) < self.rows;
        if !(dims_ok && palette_ok && cursor_ok(&self.cursor) && cursor_ok(&self.saved_cursor)) {
            return false;
        }
        let g = &self.grid;
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if g.columns() != self.cols || g.screen_lines() != self.rows {
                return false;
            }
            let history = g.history_size();
            // A view scrolled past the scrollback would draw rows above the
            // grid.
            if history > SCROLLBACK_CAP || g.total_lines() != self.rows + history || g.display_offset() > history {
                return false;
            }
            (-(history as i32)..self.rows as i32).all(|l| g[Line(l)].len() == self.cols)
        }))
        .unwrap_or(false)
    }

    /// Restore into a scratch Term at `cols`×`rows` and catch any panic (a
    /// grid whose internals don't hold together). A saved screen that fails
    /// this is never used: it must not turn an adoption into a crash loop.
    pub fn restores_cleanly(&self, cols: usize, rows: usize) -> bool {
        let snap = self.clone();
        std::panic::catch_unwind(move || {
            let mut t = new_term(snap.cols, snap.rows, VoidListener);
            snap.restore_into(&mut t, cols.max(1), rows.max(1));
        })
        .is_ok()
    }

    /// Decode `bytes` and check that they restore cleanly at
    /// `cols`×`rows`: what a controller uses before adopting a session.
    pub fn decode_checked(bytes: &[u8], cols: usize, rows: usize) -> Option<Snapshot> {
        Snapshot::decode(bytes).filter(|s| s.restores_cleanly(cols, rows))
    }
}

// A plain mirror of `Snapshot` with alacritty_terminal 0.26's serde layout
// of `Grid<Cell>` (its `cursor` and `saved_cursor` are not serialized):
// field for field, in order, so the same postcard bytes decode into it.

#[derive(Serialize, Deserialize)]
struct SnapshotWire {
    ring_offset: u64,
    cols: usize,
    rows: usize,
    grid: GridWire,
    cursor: SnapCursor,
    saved_cursor: SnapCursor,
    mode_bits: u32,
    cursor_shape: u8,
    cursor_blinking: bool,
    palette: Vec<(u16, u8, u8, u8)>,
}

#[derive(Serialize, Deserialize)]
struct GridWire {
    raw: StorageWire,
    columns: usize,
    lines: usize,
    display_offset: usize,
    max_scroll_limit: usize,
}

#[derive(Serialize, Deserialize)]
struct StorageWire {
    inner: Vec<RowWire>,
    zero: usize,
    visible_lines: usize,
    len: usize,
}

#[derive(Serialize, Deserialize)]
struct RowWire {
    inner: Vec<Cell>,
    occ: usize,
}

/// The same fields with alacritty's own `Grid` deserializer: only ever fed
/// a mirror that [`SnapshotWire::rebuilt`] passed.
#[derive(Deserialize)]
struct SnapshotChecked {
    ring_offset: u64,
    cols: usize,
    rows: usize,
    grid: Grid<Cell>,
    cursor: SnapCursor,
    saved_cursor: SnapCursor,
    mode_bits: u32,
    cursor_shape: u8,
    cursor_blinking: bool,
    palette: Vec<(u16, u8, u8, u8)>,
}

impl<'de> Deserialize<'de> for Snapshot {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Snapshot, D::Error> {
        use serde::de::Error as _;
        let refused = || D::Error::custom("the saved screen's grid does not hold together");
        let wire = SnapshotWire::deserialize(d)?.rebuilt().ok_or_else(refused)?;
        let bytes = postcard::to_allocvec(&wire).map_err(D::Error::custom)?;
        drop(wire);
        let c: SnapshotChecked = postcard::from_bytes(&bytes).map_err(D::Error::custom)?;
        let s = Snapshot {
            ring_offset: c.ring_offset,
            cols: c.cols,
            rows: c.rows,
            grid: c.grid,
            cursor: c.cursor,
            saved_cursor: c.saved_cursor,
            mode_bits: c.mode_bits,
            cursor_shape: c.cursor_shape,
            cursor_blinking: c.cursor_blinking,
            palette: c.palette,
        };
        if s.is_sane() {
            Ok(s)
        } else {
            Err(refused())
        }
    }
}

impl SnapshotWire {
    /// The grid's ring buffer checked and laid out afresh: exactly its
    /// `len` lines, bottom line first at index 0, every row as wide as the
    /// screen with `occ` within it; `None` if the parts don't agree.
    fn rebuilt(mut self) -> Option<SnapshotWire> {
        let (cols, rows) = (self.cols, self.rows);
        if !(1..=MAX_COLS).contains(&cols) || !(1..=MAX_ROWS).contains(&rows) {
            return None;
        }
        let g = &mut self.grid;
        let st = &mut g.raw;
        let n = st.inner.len();
        let ok = n > 0
            && st.zero < n
            && st.len <= n
            && st.len >= rows
            && st.visible_lines == rows
            && g.lines == rows
            && g.columns == cols
            && st.len - rows <= SCROLLBACK_CAP
            && g.display_offset <= st.len - rows;
        if !ok {
            return None;
        }
        // In place: index p becomes the ring's line p, then only `len`
        // lines are kept.
        st.inner.rotate_left(st.zero);
        st.inner.truncate(st.len);
        if st.inner.iter().any(|row| row.inner.len() != cols || row.occ > cols) {
            return None;
        }
        st.zero = 0;
        st.visible_lines = rows;
        g.max_scroll_limit = SCROLLBACK_CAP;
        Some(self)
    }
}

/// Where saved screens are kept. Implementations must be atomic per call
/// (a reader sees the old bytes or the new ones, never a mix) and may be
/// called from any thread.
pub trait SnapshotStore: Send + Sync + 'static {
    /// Save `bytes` (an encoded [`Snapshot`]) as `id`'s screen, replacing
    /// any earlier one.
    fn save(&self, id: &SessionId, bytes: &[u8]) -> Result<(), Error>;
    /// `id`'s saved screen, if any. A store that finds something unusable
    /// (not a regular file, too large) removes it and returns `Ok(None)`.
    fn load(&self, id: &SessionId) -> Result<Option<Vec<u8>>, Error>;
    /// Forget `id`'s screen (the session ended). Removing nothing is not
    /// an error.
    fn remove(&self, id: &SessionId) -> Result<(), Error>;
}

/// Saved screens in memory (tests, or an embedder that keeps nothing on
/// disk).
#[derive(Debug, Default)]
pub struct MemorySnapshotStore {
    map: Mutex<HashMap<SessionId, Vec<u8>>>,
}

impl MemorySnapshotStore {
    /// An empty store.
    pub fn new() -> MemorySnapshotStore {
        MemorySnapshotStore::default()
    }

    /// How many screens it holds.
    pub fn len(&self) -> usize {
        self.map.lock().len()
    }

    /// It holds none.
    pub fn is_empty(&self) -> bool {
        self.map.lock().is_empty()
    }
}

impl SnapshotStore for MemorySnapshotStore {
    fn save(&self, id: &SessionId, bytes: &[u8]) -> Result<(), Error> {
        if bytes.len() as u64 > MAX_FILE {
            return Err(Error::Snapshot(format!("{} bytes is over the {MAX_FILE} byte limit", bytes.len())));
        }
        self.map.lock().insert(id.clone(), bytes.to_vec());
        Ok(())
    }

    fn load(&self, id: &SessionId) -> Result<Option<Vec<u8>>, Error> {
        Ok(self.map.lock().get(id).cloned())
    }

    fn remove(&self, id: &SessionId) -> Result<(), Error> {
        self.map.lock().remove(id);
        Ok(())
    }
}

/// One file per session, `<dir>/<id>.ktsnap`.
///
/// On Unix the directory is private (created 0700, refused when it is a
/// symlink or owned by someone else) and every file is written 0600 to an
/// unpredictable temporary name opened without following symlinks, synced,
/// then renamed into place, so a planted file or symlink is never followed
/// or truncated. Reads take only a regular file (not a symlink) of at most
/// [`MAX_FILE`] bytes; anything else is removed and reads as none.
#[derive(Debug, Clone)]
pub struct FileSnapshotStore {
    dir: PathBuf,
}

impl FileSnapshotStore {
    /// A store in `dir` (created on the first save).
    pub fn new(dir: impl Into<PathBuf>) -> FileSnapshotStore {
        FileSnapshotStore { dir: dir.into() }
    }

    /// The directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The file of `id`.
    pub fn path_for(&self, id: &SessionId) -> PathBuf {
        self.dir.join(format!("{id}.ktsnap"))
    }

    /// The directory is a real one (or not there yet): never a symlink a
    /// read, a removal or a sweep would follow.
    fn dir_ok(&self) -> bool {
        match std::fs::symlink_metadata(&self.dir) {
            Ok(md) => md.is_dir() && !md.file_type().is_symlink(),
            Err(_) => true,
        }
    }

    /// Remove the saved screens of every session not in `keep` (after a
    /// controller restart, the sessions the PTY host no longer has).
    /// Returns how many files went.
    pub fn retain(&self, keep: &std::collections::HashSet<SessionId>) -> usize {
        if !self.dir_ok() {
            return 0;
        }
        let Ok(rd) = std::fs::read_dir(&self.dir) else { return 0 };
        let mut n = 0;
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(id) = name.strip_suffix(".ktsnap") else { continue };
            let kept = SessionId::new(id).is_ok_and(|id| keep.contains(&id));
            if !kept && std::fs::remove_file(e.path()).is_ok() {
                n += 1;
            }
        }
        n
    }
}

impl SnapshotStore for FileSnapshotStore {
    fn save(&self, id: &SessionId, bytes: &[u8]) -> Result<(), Error> {
        if bytes.len() as u64 > MAX_FILE {
            return Err(Error::Snapshot(format!("{} bytes is over the {MAX_FILE} byte limit", bytes.len())));
        }
        write_private_atomic(&self.path_for(id), bytes).map_err(Error::Io)
    }

    fn load(&self, id: &SessionId) -> Result<Option<Vec<u8>>, Error> {
        if !self.dir_ok() {
            return Err(Error::Snapshot(format!("{} is not a private directory", self.dir.display())));
        }
        let path = self.path_for(id);
        let bad = |why: &str| {
            log::debug!("saved screen {} refused ({why}); removed", path.display());
            let _ = std::fs::remove_file(&path);
            Ok(None)
        };
        let md = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::Io(e)),
        };
        if !md.is_file() {
            return bad("not a regular file");
        }
        if md.len() > MAX_FILE {
            return bad("too large");
        }
        let mut bytes = Vec::new();
        match open_nofollow(&path).and_then(|f| f.take(MAX_FILE + 1).read_to_end(&mut bytes)) {
            Ok(_) if bytes.len() as u64 <= MAX_FILE => Ok(Some(bytes)),
            Ok(_) => bad("too large"),
            Err(_) => bad("unreadable"),
        }
    }

    fn remove(&self, id: &SessionId) -> Result<(), Error> {
        if !self.dir_ok() {
            return Err(Error::Snapshot(format!("{} is not a private directory", self.dir.display())));
        }
        match std::fs::remove_file(self.path_for(id)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(Error::Io(e)),
        }
    }
}

#[cfg(unix)]
fn open_nofollow(path: &Path) -> io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path)
}

#[cfg(not(unix))]
fn open_nofollow(path: &Path) -> io::Result<std::fs::File> {
    std::fs::File::open(path)
}

/// A name no one can guess, for a temporary file.
fn temp_suffix() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut h = RandomState::new().build_hasher();
    h.write_u64(COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    h.write_u32(std::process::id());
    if let Ok(d) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        h.write_u128(d.as_nanos());
    }
    format!("{:016x}", h.finish())
}

/// Write `bytes` to `path` atomically and privately: a private parent
/// directory, a temporary file with an unpredictable name opened
/// `create_new` (and on Unix `O_NOFOLLOW`, mode 0600), fsync, rename. The
/// temporary file is removed on any failure.
pub fn write_private_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path.parent().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no parent directory"))?;
    create_private_dir(dir)?;
    // Never create anything through a symlinked or foreign directory.
    let md = std::fs::symlink_metadata(dir)?;
    if md.file_type().is_symlink() || !md.is_dir() {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, format!("{} is not a private directory of ours", dir.display())));
    }
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.{}.tmp", temp_suffix()));
    let res = (|| {
        let mut f = create_new_private(&tmp)?;
        check_private_dir(dir, &f)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    match std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)
}

#[cfg(unix)]
fn create_new_private(path: &Path) -> io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(path)
}

#[cfg(not(unix))]
fn create_new_private(path: &Path) -> io::Result<std::fs::File> {
    std::fs::OpenOptions::new().write(true).create_new(true).open(path)
}

/// The directory must still be a real directory (not a symlink) and be
/// owned by the user who just created `file` in it; then it is made 0700.
#[cfg(unix)]
fn check_private_dir(dir: &Path, file: &std::fs::File) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let md = std::fs::symlink_metadata(dir)?;
    let me = file.metadata()?.uid();
    if md.file_type().is_symlink() || !md.is_dir() || md.uid() != me {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, format!("{} is not a private directory of ours", dir.display())));
    }
    if md.mode() & 0o777 != 0o700 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_private_dir(_dir: &Path, _file: &std::fs::File) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    type T = Term<VoidListener>;

    fn term(cols: usize, rows: usize) -> T {
        new_term(cols, rows, VoidListener)
    }

    fn feed(t: &mut T, bytes: &[u8]) {
        let mut p: Processor = Processor::new();
        p.advance(t, bytes);
    }

    fn screen(t: &T) -> Vec<String> {
        let g = t.grid();
        let top = -(g.history_size() as i32);
        (top..g.screen_lines() as i32).map(|l| (0..g.columns()).map(|c| g[Line(l)][Column(c)].c).collect::<String>().trim_end().to_string()).collect()
    }

    /// A rich stream: coloured scrollback, UTF-8 and CJK, modes, kitty
    /// flags, DECSCUSR, palette, DECSC, a pen left on.
    fn stream() -> Vec<u8> {
        let mut s = Vec::new();
        for i in 0..300 {
            s.extend_from_slice(format!("\x1b[3{}mline {i} ünï 漢字\x1b[0m\r\n", i % 8).as_bytes());
        }
        s.extend_from_slice(b"\x1b[?2004h\x1b[?1h\x1b=\x1b[?1004h\x1b[4 q\x1b]4;1;rgb:12/34/56\x07\x1b]11;rgb:01/02/03\x07");
        s.extend_from_slice(b"\x1b[5;10H\x1b7\x1b[2;3H\x1b[1;31mpen-on");
        s
    }

    /// Snapshot at an offset, encode, decode, restore, feed the same tail
    /// to both: the restored Term equals the uninterrupted one (cells,
    /// history, cursor, pen, modes, cursor style, palette).
    #[test]
    fn restore_then_tail_equals_the_uninterrupted_term() {
        let all = stream();
        let tail = b"\x1b[0m and more\r\nnext \x1b8saved".to_vec();
        let mut whole = term(80, 24);
        feed(&mut whole, &all);
        feed(&mut whole, &tail);

        let mut before = term(80, 24);
        feed(&mut before, &all);
        let snap = Snapshot::capture(&before, all.len() as u64);
        let snap = Snapshot::decode(&snap.encode().expect("encode")).expect("decode");
        assert_eq!(snap.ring_offset, all.len() as u64);

        let mut restored = term(snap.cols, snap.rows);
        snap.restore_into(&mut restored, 80, 24);
        feed(&mut restored, &tail);

        assert_eq!(screen(&restored), screen(&whole), "cells and scrollback");
        assert_eq!(restored.grid().history_size(), whole.grid().history_size());
        assert_eq!(restored.grid().cursor.point, whole.grid().cursor.point, "cursor");
        assert_eq!(restored.grid().cursor.template, whole.grid().cursor.template, "pen");
        assert_eq!(restored.grid().saved_cursor.point, whole.grid().saved_cursor.point, "saved cursor");
        assert_eq!(restored.mode(), whole.mode(), "modes");
        assert_eq!(restored.cursor_style(), whole.cursor_style(), "cursor style");
        for i in 0..PALETTE_SETTABLE {
            assert_eq!(restored.colors()[i], whole.colors()[i], "palette {i}");
        }
    }

    /// The encoding starts with the magic and the format version.
    #[test]
    fn the_header_is_the_magic_then_the_version() {
        let bytes = Snapshot::capture(&term(10, 4), 0).encode().unwrap();
        assert_eq!(&bytes[..8], b"KTSNAP01");
        assert_eq!(&bytes[8..12], &1u32.to_be_bytes());
    }

    /// A snapshot taken on the alt screen restores ON the alt screen (the
    /// prelude's 1049 runs before the grid is put back).
    #[test]
    fn alt_screen_snapshot_restores_on_the_alt_screen() {
        let mut t = term(40, 10);
        feed(&mut t, b"primary\r\n\x1b[?1049h\x1b[Halt-screen-ui");
        let snap = Snapshot::capture(&t, 0);
        let mut r = term(40, 10);
        snap.restore_into(&mut r, 40, 10);
        assert!(r.mode().contains(TermMode::ALT_SCREEN));
        assert_eq!(screen(&r)[r.grid().history_size()], "alt-screen-ui");
        assert_eq!(screen(&r), screen(&t));
    }

    /// `screen` without its trailing blank rows.
    fn text_rows(t: &T) -> Vec<String> {
        let mut v = screen(t);
        while v.last().is_some_and(|l| l.is_empty()) {
            v.pop();
        }
        v
    }

    /// Past a gap: every line the saved screen held comes back whole above
    /// a blank screen; modes, pen, charsets and saved cursor are a fresh
    /// Term's; the ring's output lands below all of it.
    #[test]
    fn past_a_gap_keeps_every_line_and_replays_below_them() {
        let mut t = term(80, 24);
        feed(&mut t, &stream());
        feed(&mut t, b"\x1b(0"); // DEC line drawing on: must not carry over
        assert!(t.grid().cursor.point.line.0 < 23, "the cursor is mid-screen");
        let before = text_rows(&t);
        let snap = Snapshot::capture(&t, 100);
        let gap = snap.past_a_gap().expect("main screen keeps its scrollback");
        assert_eq!(gap.ring_offset, 100);
        let mut r = term(gap.cols, gap.rows);
        gap.restore_into(&mut r, 80, 24);
        let fresh = term(80, 24);
        assert_eq!(text_rows(&r), before, "every saved line, in order");
        assert_eq!(r.grid().history_size(), before.len(), "all of it in the scrollback");
        assert_eq!(r.grid().cursor.point, Point::new(Line(0), Column(0)), "replay starts top-left");
        assert_eq!(r.mode(), fresh.mode(), "modes are a fresh Term's");
        assert!(!r.mode().contains(TermMode::BRACKETED_PASTE));
        assert_eq!(r.grid().cursor.template, Cell::default(), "pen reset");
        assert_eq!(r.grid().saved_cursor.point, fresh.grid().saved_cursor.point, "saved cursor reset");
        feed(&mut r, b"qq");
        let after = text_rows(&r);
        assert_eq!(&after[..before.len()], &before[..], "no saved line was overwritten");
        assert_eq!(after[before.len()], "qq", "line drawing didn't carry over (q would be a line)");
    }

    fn seam(before: &[u8], ring: &[u8]) -> Vec<String> {
        let mut t = term(20, 5);
        feed(&mut t, before);
        let gap = Snapshot::capture(&t, 1).past_a_gap().expect("main screen");
        let mut r = term(20, 5);
        gap.restore_into(&mut r, 20, 5);
        feed(&mut r, ring);
        text_rows(&r)
    }

    #[test]
    fn past_a_gap_seam_starts_the_first_partial_line_on_its_own_row() {
        let rows = seam(b"one\r\nprompt$ ", b"tail-of-a-line\r\nnext line\r\n");
        assert_eq!(rows, vec!["one", "prompt$", "tail-of-a-line", "next line"]);
    }

    #[test]
    fn past_a_gap_seam_keeps_a_full_width_line_whole() {
        let rows = seam(b"abcdefghijklmnopqrst", b"XY\r\n");
        assert_eq!(rows, vec!["abcdefghijklmnopqrst", "XY"]);
    }

    #[test]
    fn past_a_gap_seam_shows_a_cut_utf8_char_and_escape_as_text() {
        // "\xbc" is the tail of 'ü' (C3 BC); "[1;31m" the tail of an SGR.
        let rows = seam(b"x\r\n", b"\xbcok [1;31mred\r\n");
        assert_eq!(rows, vec!["x", "\u{FFFD}ok [1;31mred"]);
    }

    #[test]
    fn past_a_gap_on_the_alt_screen_keeps_nothing() {
        let mut t = term(40, 10);
        feed(&mut t, b"primary\r\n\x1b[?1049h\x1b[Halt-screen-ui");
        assert!(Snapshot::capture(&t, 0).past_a_gap().is_none());
    }

    #[test]
    fn restores_at_snapshot_size_then_resizes() {
        let mut t = term(100, 30);
        feed(&mut t, &stream());
        let snap = Snapshot::capture(&t, 7);
        let mut r = term(snap.cols, snap.rows);
        snap.restore_into(&mut r, 120, 40);
        assert_eq!((r.grid().columns(), r.grid().screen_lines()), (120, 40));
        let mut want = term(100, 30);
        feed(&mut want, &stream());
        want.resize(TermSize::new(120, 40));
        assert_eq!(screen(&r), screen(&want));
    }

    #[test]
    fn decode_refuses_foreign_and_other_versions() {
        let snap = Snapshot::capture(&term(10, 4), 0);
        let mut bytes = snap.encode().unwrap();
        assert!(Snapshot::decode(&bytes).is_some());
        assert!(Snapshot::decode(b"not a snapshot").is_none());
        bytes[MAGIC.len() + 3] ^= 0xff; // the version
        assert!(Snapshot::decode(&bytes).is_none());
        let mut bytes = snap.encode().unwrap();
        let n = bytes.len();
        bytes.truncate(n - 8);
        assert!(Snapshot::decode(&bytes).is_none(), "truncated gzip");
    }

    /// Another program's older magic (an 8-byte magic ending in NUL, a
    /// version, a gzip body) is foreign: it decodes as nothing, so the
    /// embedder that wrote it decides what to do with it.
    #[test]
    fn an_older_foreign_magic_is_refused() {
        let good = Snapshot::capture(&term(10, 4), 0).encode().unwrap();
        let mut legacy = b"XXTSNAP\0".to_vec();
        legacy.extend_from_slice(&good[8..]);
        assert!(Snapshot::decode(&legacy).is_none());
    }

    /// Garbage after a valid header and body that doesn't decode as a
    /// snapshot, or whose cursor is off its grid, is refused.
    #[test]
    fn a_body_that_is_not_a_snapshot_is_refused() {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&[0xff; 4096]).unwrap();
        let mut bytes = MAGIC.to_vec();
        bytes.extend_from_slice(&FORMAT.to_be_bytes());
        bytes.extend_from_slice(&gz.finish().unwrap());
        assert!(Snapshot::decode(&bytes).is_none());

        let mut snap = Snapshot::capture(&term(10, 4), 0);
        snap.cursor.line = 9;
        assert!(Snapshot::decode(&snap.encode().unwrap()).is_none(), "a cursor below the grid");
    }

    #[test]
    fn a_full_scrollback_snapshot_is_small_and_fast() {
        let mut t = term(200, 50);
        let mut s = Vec::new();
        for i in 0..6000 {
            s.extend_from_slice(format!("\x1b[3{}m{i:05} the quick brown fox jumps over the lazy dog {}\x1b[0m\r\n", i % 8, "x".repeat(i % 120)).as_bytes());
        }
        feed(&mut t, &s);
        let t0 = std::time::Instant::now();
        let bytes = Snapshot::capture(&t, 0).encode().unwrap();
        let took = t0.elapsed();
        assert!(bytes.len() < 8 << 20, "snapshot is {} bytes", bytes.len());
        // Generous (debug builds, busy CI).
        assert!(took < std::time::Duration::from_secs(5), "capture + encode took {took:?}");
        let back = Snapshot::decode(&bytes).expect("decodes");
        assert_eq!(back.grid.history_size(), t.grid().history_size());
    }

    /// A gzip bomb (a valid header over a stream inflating past MAX_RAW)
    /// is refused without inflating it all.
    #[test]
    fn a_gzip_bomb_is_refused() {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let zeros = vec![0u8; 1 << 20];
        for _ in 0..(MAX_RAW / (1 << 20) + 2) {
            gz.write_all(&zeros).unwrap();
        }
        let body = gz.finish().unwrap();
        let mut bytes = MAGIC.to_vec();
        bytes.extend_from_slice(&FORMAT.to_be_bytes());
        bytes.extend_from_slice(&body);
        assert!(bytes.len() < 8 << 20, "the bomb itself is small ({} bytes)", bytes.len());
        assert!(Snapshot::decode(&bytes).is_none());
    }

    /// A small file claiming a huge screen (or a screen with no
    /// size) is refused at decode, before anything is built from it.
    /// A file whose grid internals were edited: the snapshot's postcard
    /// bytes through the mirror, `edit`, back, and wrapped as a file.
    fn tampered(good: &Snapshot, edit: impl FnOnce(&mut SnapshotWire)) -> Vec<u8> {
        let mut w: SnapshotWire = postcard::from_bytes(&postcard::to_allocvec(good).unwrap()).unwrap();
        edit(&mut w);
        file_of(&w)
    }

    /// A file around the mirror's bytes, as `encode` would write it.
    fn file_of(w: &SnapshotWire) -> Vec<u8> {
        let raw = postcard::to_allocvec(w).unwrap();
        let mut out = MAGIC.to_vec();
        out.extend_from_slice(&FORMAT.to_be_bytes());
        let mut gz = flate2::write::GzEncoder::new(out, flate2::Compression::fast());
        gz.write_all(&raw).unwrap();
        gz.finish().unwrap()
    }

    fn scrolled() -> Snapshot {
        let mut t = term(10, 4);
        for i in 0..30 {
            feed(&mut t, format!("line {i}\r\n").as_bytes());
        }
        Snapshot::capture(&t, 0)
    }

    /// The mirror has alacritty's field order: a real grid whose ring has
    /// turned (zero is not 0) comes back as the same screen and scrollback.
    #[test]
    fn a_turned_ring_round_trips_through_the_mirror() {
        let good = scrolled();
        let w: SnapshotWire = postcard::from_bytes(&postcard::to_allocvec(&good).unwrap()).unwrap();
        assert_ne!(w.grid.raw.zero, 0, "the test needs a turned ring");
        assert_eq!(w.grid.lines, 4);
        assert_eq!(w.grid.columns, 10);
        let back = Snapshot::decode(&good.encode().unwrap()).expect("a real grid decodes");
        let (mut a, mut b) = (term(10, 4), term(10, 4));
        good.restore_into(&mut a, 10, 4);
        back.restore_into(&mut b, 10, 4);
        assert_eq!(screen(&a), screen(&b));
        assert!(screen(&b).iter().any(|r| r == "line 0"), "{:?}", screen(&b));
    }

    /// Ring offsets past the buffer: refused.
    #[test]
    fn a_ring_start_past_the_buffer_is_refused() {
        let good = scrolled();
        let bytes = tampered(&good, |w| {
            let st = &mut w.grid.raw;
            let pad = st.inner[0].inner.clone();
            for _ in 0..5 {
                st.inner.push(RowWire { inner: pad.clone(), occ: 0 });
            }
            st.zero = st.inner.len() + 5;
        });
        assert!(Snapshot::decode(&bytes).is_none(), "zero past the buffer");
        let bytes = tampered(&good, |w| w.grid.raw.len = w.grid.raw.inner.len() + 1);
        assert!(Snapshot::decode(&bytes).is_none(), "len past the buffer");
    }

    /// A visible-lines count that disagrees with the screen: refused.
    #[test]
    fn visible_lines_that_disagree_are_refused() {
        let good = scrolled();
        let bytes = tampered(&good, |w| w.grid.raw.visible_lines = w.grid.lines + 5);
        assert!(Snapshot::decode(&bytes).is_none());
    }

    /// Rows cached past `len` (empty in a crafted file) are dropped: the
    /// restored screen's scrollback grows without meeting them.
    #[test]
    fn rows_cached_past_len_are_dropped() {
        let good = scrolled();
        let bytes = tampered(&good, |w| {
            // The ring laid out from its start (so the real rows stay where
            // they are), then empty rows cached past `len`.
            let st = &mut w.grid.raw;
            let n = st.inner.len();
            let mut old: Vec<Option<RowWire>> = std::mem::take(&mut st.inner).into_iter().map(Some).collect();
            st.inner = (0..n).map(|p| old[(st.zero + p) % n].take().unwrap()).collect();
            st.zero = 0;
            for _ in 0..50 {
                st.inner.push(RowWire { inner: Vec::new(), occ: 0 });
            }
        });
        let s = Snapshot::decode(&bytes).expect("still a usable screen");
        let mut t = term(10, 4);
        s.restore_into(&mut t, 10, 4);
        for i in 0..200 {
            feed(&mut t, format!("more {i}\r\n").as_bytes());
        }
        assert!(screen(&t).iter().any(|r| r == "more 199"));
    }

    /// A row's occupied count past its width: refused.
    #[test]
    fn an_occupied_count_past_the_width_is_refused() {
        let good = scrolled();
        let bytes = tampered(&good, |w| w.grid.raw.inner[1].occ = 50);
        assert!(Snapshot::decode(&bytes).is_none());
    }

    /// Deserializing a Snapshot with any serde format runs the same
    /// checks: no public path takes the grid's parts unchecked.
    #[test]
    fn every_deserializer_checks_the_grid() {
        let good = scrolled();
        let v = serde_json::to_value(&good).unwrap();
        let back: Snapshot = serde_json::from_value(v.clone()).expect("a real grid deserializes");
        assert_eq!(back.grid.history_size(), good.grid.history_size());
        let mut bad = v;
        let n = bad["grid"]["raw"]["inner"].as_array().unwrap().len();
        bad["grid"]["raw"]["zero"] = (n + 3).into();
        assert!(serde_json::from_value::<Snapshot>(bad).is_err(), "an unchecked grid came through serde_json");
    }

    #[test]
    fn a_snapshot_with_out_of_bounds_dims_is_refused() {
        let good = Snapshot::capture(&term(10, 4), 0);
        let craft = |edit: &dyn Fn(&mut serde_json::Value)| {
            let mut v = serde_json::to_value(&good).unwrap();
            edit(&mut v);
            let w: SnapshotWire = serde_json::from_value(v).unwrap();
            file_of(&w)
        };
        let bytes = craft(&|v| {
            v["cols"] = 10_000_000.into();
            v["rows"] = 10_000_000.into();
            v["grid"]["columns"] = 10_000_000.into();
            v["grid"]["lines"] = 10_000_000.into();
        });
        assert!(bytes.len() < 4096, "the bomb is small: {}", bytes.len());
        assert!(Snapshot::decode(&bytes).is_none(), "10M x 10M must be refused");
        let zero = craft(&|v| {
            v["cols"] = 0.into();
            v["grid"]["columns"] = 0.into();
        });
        assert!(Snapshot::decode(&zero).is_none(), "0 columns");
        let wide = craft(&|v| {
            v["cols"] = (MAX_COLS + 1).into();
            v["grid"]["columns"] = (MAX_COLS + 1).into();
        });
        assert!(Snapshot::decode(&wide).is_none(), "one column over");
        let narrow_rows = craft(&|v| {
            v["cols"] = 20.into();
            v["grid"]["columns"] = 20.into();
        });
        assert!(Snapshot::decode(&narrow_rows).is_none(), "rows narrower than the screen");
        let palette = craft(&|v| {
            v["palette"] = serde_json::json!([[9999, 1, 2, 3]]);
        });
        assert!(Snapshot::decode(&palette).is_none(), "a palette index nobody can set");
        let scrolled = craft(&|v| {
            v["grid"]["display_offset"] = 3.into();
        });
        assert!(Snapshot::decode(&scrolled).is_none(), "a view scrolled past an empty scrollback");
        assert!(Snapshot::decode(&good.encode().unwrap()).is_some(), "the honest one passes");
    }

    #[test]
    fn decode_checked_needs_a_clean_restore() {
        let mut t = term(20, 5);
        feed(&mut t, b"hello\r\nworld");
        let bytes = Snapshot::capture(&t, 3).encode().unwrap();
        assert_eq!(Snapshot::decode_checked(&bytes, 20, 5).expect("good").ring_offset, 3);
        assert!(Snapshot::decode_checked(b"KTSNAP01\0\0\0\x01junk", 20, 5).is_none());
    }

    fn id(s: &str) -> SessionId {
        SessionId::new(s).unwrap()
    }

    #[test]
    fn the_memory_store_saves_loads_and_removes() {
        let s = MemorySnapshotStore::new();
        assert!(s.is_empty());
        s.save(&id("a"), b"one").unwrap();
        s.save(&id("a"), b"two").unwrap();
        assert_eq!(s.load(&id("a")).unwrap().as_deref(), Some(&b"two"[..]));
        assert_eq!(s.len(), 1);
        s.remove(&id("a")).unwrap();
        s.remove(&id("a")).unwrap();
        assert_eq!(s.load(&id("a")).unwrap(), None);
    }

    /// A saved screen round-trips through the file store; files that
    /// aren't usable are removed and read as none.
    #[test]
    fn the_file_store_round_trips_and_removes_unusable_files() {
        let d = tempfile::tempdir().unwrap();
        let store = FileSnapshotStore::new(d.path().join("term"));
        let mut t = term(20, 5);
        feed(&mut t, b"hello\r\nworld");
        let bytes = Snapshot::capture(&t, 3).encode().unwrap();
        store.save(&id("good"), &bytes).unwrap();
        assert_eq!(store.load(&id("good")).unwrap().as_deref(), Some(&bytes[..]));
        assert_eq!(store.load(&id("absent")).unwrap(), None);

        let big = store.path_for(&id("big"));
        std::fs::File::create(&big).unwrap().set_len(MAX_FILE + 1).unwrap();
        assert_eq!(store.load(&id("big")).unwrap(), None);
        assert!(!big.exists(), "an oversized file is removed");

        let dir_in_place = store.path_for(&id("dir"));
        std::fs::create_dir(&dir_in_place).unwrap();
        assert_eq!(store.load(&id("dir")).unwrap(), None);

        store.remove(&id("good")).unwrap();
        store.remove(&id("good")).unwrap();
        assert_eq!(store.load(&id("good")).unwrap(), None);
    }

    #[test]
    fn the_file_store_refuses_oversized_saves_and_symlinked_dirs() {
        let d = tempfile::tempdir().unwrap();
        let store = FileSnapshotStore::new(d.path().join("term"));
        let big = vec![0u8; MAX_FILE as usize + 1];
        assert!(store.save(&id("big"), &big).is_err());
        #[cfg(unix)]
        {
            let real = d.path().join("real");
            std::fs::create_dir(&real).unwrap();
            std::fs::write(real.join("x.ktsnap"), b"x").unwrap();
            let link = d.path().join("link");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            let via = FileSnapshotStore::new(&link);
            assert!(via.load(&id("x")).is_err());
            assert!(via.remove(&id("x")).is_err());
            assert_eq!(via.retain(&Default::default()), 0);
            assert!(real.join("x.ktsnap").exists(), "nothing was removed through the symlink");
        }
    }

    #[test]
    fn retain_keeps_only_the_listed_sessions() {
        let d = tempfile::tempdir().unwrap();
        let store = FileSnapshotStore::new(d.path().join("term"));
        for s in ["a", "b", "c"] {
            store.save(&id(s), b"x").unwrap();
        }
        std::fs::write(store.dir().join("unrelated.txt"), b"keep me").unwrap();
        let keep = [id("b")].into_iter().collect();
        assert_eq!(store.retain(&keep), 2);
        assert!(store.load(&id("b")).unwrap().is_some());
        assert!(store.dir().join("unrelated.txt").exists());
    }

    /// A symlink is never followed: a symlinked directory is refused (its
    /// target's mode untouched), a symlink at the final path is replaced by
    /// the new file while its target stays intact, and a symlinked file
    /// reads as none.
    #[cfg(unix)]
    #[test]
    fn private_writes_and_reads_do_not_follow_symlinks() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let d = d.path();
        let elsewhere = d.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o755)).unwrap();
        let term_dir = d.join("term");
        std::os::unix::fs::symlink(&elsewhere, &term_dir).unwrap();
        let err = write_private_atomic(&term_dir.join("x.ktsnap"), b"data").expect_err("a symlinked dir must be refused");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
        let mode = std::fs::metadata(&elsewhere).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755, "the symlink's target was chmodded");
        assert!(std::fs::read_dir(&elsewhere).unwrap().next().is_none(), "nothing was left behind through the symlink");

        let real = d.join("real");
        let victim = d.join("victim.txt");
        std::fs::write(&victim, b"victim").unwrap();
        let target = real.join("s.ktsnap");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&victim, &target).unwrap();
        write_private_atomic(&target, b"new").unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"victim", "the victim file was overwritten");
        assert!(std::fs::symlink_metadata(&target).unwrap().is_file(), "the symlink was replaced by a real file");
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert_eq!(std::fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(&real).unwrap().permissions().mode() & 0o777, 0o700);
        let names: Vec<String> = std::fs::read_dir(&real).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(names, vec!["s.ktsnap".to_string()], "{names:?}");

        let store = FileSnapshotStore::new(&real);
        std::os::unix::fs::symlink(&victim, store.path_for(&id("link"))).unwrap();
        assert_eq!(store.load(&id("link")).unwrap(), None);
        assert!(victim.exists(), "the symlink's target is untouched");
    }
}
