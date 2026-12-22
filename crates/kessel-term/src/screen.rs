//! The terminal screen's size and construction (crate-internal).

use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::term::{Config as TermConfig, Term};

/// Scrollback lines a session keeps.
pub const SCROLLBACK_CAP: usize = 5000;
/// The widest screen a session has (wider requests are clamped).
pub const MAX_COLS: usize = 1000;
/// The tallest screen a session has (taller requests are clamped).
pub const MAX_ROWS: usize = 500;

/// The `Dimensions` a `Term` is built and resized with. `total_lines` is
/// rows + [`SCROLLBACK_CAP`] so the Term sizes its scrollback up front.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TermSize {
    pub cols: usize,
    pub rows: usize,
}

impl TermSize {
    /// Clamped to 1..=[`MAX_COLS`] by 1..=[`MAX_ROWS`]: no size from a
    /// viewer, a host or a saved screen builds a larger screen.
    pub fn new(cols: usize, rows: usize) -> TermSize {
        TermSize { cols: cols.clamp(1, MAX_COLS), rows: rows.clamp(1, MAX_ROWS) }
    }
}

impl Dimensions for TermSize {
    fn total_lines(&self) -> usize {
        self.rows + SCROLLBACK_CAP
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

/// The configuration every session's Term uses.
pub(crate) fn term_config() -> TermConfig {
    TermConfig { scrolling_history: SCROLLBACK_CAP, ..TermConfig::default() }
}

/// A fresh Term of this size.
pub(crate) fn new_term<L: EventListener>(cols: usize, rows: usize, listener: L) -> Term<L> {
    Term::new(term_config(), &TermSize::new(cols, rows), listener)
}

/// One visible row as plain text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibleRow {
    /// Styles dropped. Trailing blanks trimmed, except on a wrapped row:
    /// its content reached the last column, so a trailing space is real
    /// text on the wrap boundary.
    pub text: String,
    /// The terminal soft-wrapped here: the logical line continues on the
    /// next row (no newline was written between them).
    pub wrapped: bool,
}

/// One row for screen scraping: its text, the soft-wrap flag, the OSC 8
/// hyperlink targets on it, and whether it is on the visible screen (false:
/// scrollback).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanRow {
    /// Same rules as [`VisibleRow::text`].
    pub text: String,
    /// Same rules as [`VisibleRow::wrapped`].
    pub wrapped: bool,
    /// Distinct OSC 8 link targets on the row's cells, in column order.
    /// The terminal keeps the whole URI per cell, so a target is never cut
    /// by layout or wrapping.
    pub links: Vec<String>,
    /// On the visible screen (not scrollback).
    pub visible: bool,
}

fn row_of<T>(term: &Term<T>, r: i32, links: Option<&mut Vec<String>>) -> (String, bool) {
    use alacritty_terminal::index::{Column, Line, Point};
    use alacritty_terminal::term::cell::Flags;
    let cols = term.columns();
    let grid = term.grid();
    let mut line = String::with_capacity(cols);
    let mut links = links;
    for c in 0..cols {
        let cell = &grid[Point::new(Line(r), Column(c))];
        line.push(if cell.c == '\0' { ' ' } else { cell.c });
        if let (Some(l), Some(h)) = (links.as_deref_mut(), cell.hyperlink()) {
            let uri = h.uri();
            if !l.iter().any(|x| x == uri) {
                l.push(uri.to_string());
            }
        }
    }
    let wrapped = cols > 0 && grid[Point::new(Line(r), Column(cols - 1))].flags.contains(Flags::WRAPLINE);
    if !wrapped {
        let n = line.trim_end().len();
        line.truncate(n);
    }
    (line, wrapped)
}

/// The visible rows of `term`.
pub(crate) fn visible_rows_of<T>(term: &Term<T>) -> Vec<VisibleRow> {
    (0..term.screen_lines() as i32)
        .map(|r| {
            let (text, wrapped) = row_of(term, r, None);
            VisibleRow { text, wrapped }
        })
        .collect()
}

/// Up to `history` scrollback rows above the screen, then the visible
/// rows, oldest first, with each row's OSC 8 links.
pub(crate) fn scan_rows_of<T>(term: &Term<T>, history: usize) -> Vec<ScanRow> {
    let back = history.min(term.grid().history_size()) as i32;
    (-back..term.screen_lines() as i32)
        .map(|r| {
            let mut links = Vec::new();
            let (text, wrapped) = row_of(term, r, Some(&mut links));
            ScanRow { text, wrapped, links, visible: r >= 0 }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::vte::ansi::Processor;

    fn term_with(cols: usize, rows: usize, bytes: &[u8]) -> Term<VoidListener> {
        let mut t = new_term(cols, rows, VoidListener);
        let mut p: Processor = Processor::new();
        p.advance(&mut t, bytes);
        t
    }

    #[test]
    fn visible_rows_trim_and_flag_soft_wraps() {
        let t = term_with(10, 3, b"abcdefghij k\r\nshort  ");
        let rows = visible_rows_of(&t);
        assert_eq!(rows[0], VisibleRow { text: "abcdefghij".into(), wrapped: true });
        assert_eq!(rows[1], VisibleRow { text: " k".into(), wrapped: false });
        assert_eq!(rows[2], VisibleRow { text: "short".into(), wrapped: false });
    }

    #[test]
    fn scan_rows_reach_into_the_scrollback_and_keep_links() {
        let t = term_with(20, 2, b"one\r\ntwo\r\n\x1b]8;;https://example.com/x\x07link\x1b]8;;\x07 three");
        let rows = scan_rows_of(&t, 10);
        let texts: Vec<&str> = rows.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(texts, vec!["one", "two", "link three"]);
        assert!(!rows[0].visible && rows[1].visible && rows[2].visible);
        assert_eq!(rows[2].links, vec!["https://example.com/x".to_string()]);
        assert!(rows[1].links.is_empty());
        assert_eq!(scan_rows_of(&t, 0).len(), 2);
    }
}
