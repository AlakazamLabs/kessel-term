//! A guard in front of the `vte` parser, so the crate is safe on the `vte`
//! 0.15.0 that crates.io serves (no patches).
//!
//! Two problems of `vte` 0.15.0 are handled here, before any byte reaches
//! the parser:
//!
//! 1. **A dropped byte after a split UTF-8 character.** When a 2-byte
//!    character is split across two `advance` calls and the second call
//!    goes on with one ASCII byte and then the lead byte of another
//!    non-ASCII character, `vte` 0.15.0 drops the ASCII byte (`"ïcø"` split
//!    after its first byte prints `"ïø"`). [`SafeFeeder`] never ends a
//!    chunk inside a UTF-8 character: an incomplete character at the end of
//!    a read is held back and sent with the next one, so the parser never
//!    holds a partial character between calls.
//! 2. **Unbounded OSC memory.** `vte` keeps every byte of an OSC string
//!    until its terminator, with no limit. [`SafeFeeder`] holds each OSC
//!    itself and gives it to the parser whole, only once it is terminated
//!    and within its budget ([`OscLimits`]); an OSC over its budget is
//!    dropped whole (never dispatched cut short), and its bytes are not
//!    kept.
//!
//! Neither changes what a correct stream does: held bytes are exactly the
//! ones the parser could not act on yet (the [`crate::shadow::Shadow`]
//! scanner places a saved screen's offset before them too).

use vte::ansi::{Handler, Processor};

/// Raw-byte budgets for one OSC string (the bytes between `ESC ]` and its
/// terminator).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OscLimits {
    /// The budget of any OSC other than 52, and of the OSC number itself
    /// before its first `;`.
    pub default: usize,
    /// The budget of OSC 52 (clipboard). 1 MiB of clipboard text is
    /// 1,398,104 bytes of padded base64 plus the `52;c;` header.
    pub clipboard: usize,
}

impl Default for OscLimits {
    /// 16 KiB for an OSC, 1.5 MiB for OSC 52.
    fn default() -> Self {
        OscLimits { default: 16 << 10, clipboard: 1536 << 10 }
    }
}

/// The parser's state as `vte` 0.15.0 tracks it (its `State`), so the
/// guard knows exactly when the parser enters and leaves an OSC string.
/// The transitions below are vte's own, byte for byte (`Parser::advance_*`
/// and `anywhere`); only the actions are left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum St {
    #[default]
    Ground,
    Esc,
    EscIntermediate,
    CsiEntry,
    CsiParam,
    CsiIntermediate,
    CsiIgnore,
    DcsEntry,
    DcsParam,
    DcsIntermediate,
    DcsPassthrough,
    DcsIgnore,
    SosPmApc,
    /// Inside an OSC string, held by the guard.
    Osc,
    /// An ESC inside an OSC: the OSC ended (or `ESC \` ends it).
    OscEsc,
}

/// The C0 bytes vte executes (or ignores) without leaving its state.
fn is_c0_kept(b: u8) -> bool {
    matches!(b, 0x00..=0x17 | 0x19 | 0x1c..=0x1f)
}

/// vte's `anywhere`: CAN and SUB return to ground, ESC starts an escape,
/// anything else changes nothing.
fn anywhere(st: St, b: u8) -> St {
    match b {
        0x18 | 0x1a => St::Ground,
        0x1b => St::Esc,
        _ => st,
    }
}

/// The state vte 0.15.0 moves to from `st` on `b`, for every state but
/// ground and the OSC string (which the guard handles itself).
fn next_state(st: St, b: u8) -> St {
    match st {
        St::Esc => match b {
            _ if is_c0_kept(b) => St::Esc,
            0x20..=0x2f => St::EscIntermediate,
            0x50 => St::DcsEntry,
            0x58 | 0x5e | 0x5f => St::SosPmApc,
            0x5b => St::CsiEntry,
            0x5d => St::Osc,
            0x30..=0x7e => St::Ground,
            0x18 | 0x1a => St::Ground,
            // ESC, DEL and 0x80..=0xff: still in the escape.
            _ => St::Esc,
        },
        St::EscIntermediate => match b {
            _ if is_c0_kept(b) => st,
            0x20..=0x2f | 0x7f => st,
            0x30..=0x7e => St::Ground,
            _ => anywhere(st, b),
        },
        St::CsiEntry => match b {
            _ if is_c0_kept(b) => st,
            0x20..=0x2f => St::CsiIntermediate,
            0x30..=0x3f => St::CsiParam,
            0x40..=0x7e => St::Ground,
            _ => anywhere(st, b),
        },
        St::CsiIgnore => match b {
            _ if is_c0_kept(b) => st,
            0x20..=0x3f | 0x7f => st,
            0x40..=0x7e => St::Ground,
            _ => anywhere(st, b),
        },
        St::CsiIntermediate => match b {
            _ if is_c0_kept(b) => st,
            0x20..=0x2f => st,
            0x30..=0x3f => St::CsiIgnore,
            0x40..=0x7e => St::Ground,
            _ => anywhere(st, b),
        },
        St::CsiParam => match b {
            _ if is_c0_kept(b) => st,
            0x20..=0x2f => St::CsiIntermediate,
            0x30..=0x3b | 0x7f => st,
            0x3c..=0x3f => St::CsiIgnore,
            0x40..=0x7e => St::Ground,
            _ => anywhere(st, b),
        },
        St::DcsEntry => match b {
            _ if is_c0_kept(b) => st,
            0x20..=0x2f => St::DcsIntermediate,
            0x30..=0x3f => St::DcsParam,
            0x40..=0x7e => St::DcsPassthrough,
            0x7f => st,
            _ => anywhere(st, b),
        },
        St::DcsIntermediate => match b {
            _ if is_c0_kept(b) => st,
            0x20..=0x2f | 0x7f => st,
            0x30..=0x3f => St::DcsIgnore,
            0x40..=0x7e => St::DcsPassthrough,
            _ => anywhere(st, b),
        },
        St::DcsParam => match b {
            _ if is_c0_kept(b) => st,
            0x20..=0x2f => St::DcsIntermediate,
            0x30..=0x3b | 0x7f => st,
            0x3c..=0x3f => St::DcsIgnore,
            0x40..=0x7e => St::DcsPassthrough,
            _ => anywhere(st, b),
        },
        St::DcsPassthrough => match b {
            0x18 | 0x1a | 0x9c => St::Ground,
            0x1b => St::Esc,
            _ => st,
        },
        St::DcsIgnore | St::SosPmApc => anywhere(st, b),
        St::Ground | St::Osc | St::OscEsc => st,
    }
}

/// The guard. One per parser: feed every byte through it, in order.
#[derive(Debug, Default)]
pub struct SafeFeeder {
    limits: OscLimits,
    st: St,
    /// A UTF-8 character held back: its bytes so far and how many more it
    /// needs.
    utf8: [u8; 4],
    utf8_len: usize,
    utf8_need: usize,
    /// The OSC being read (`ESC ]` included when the ESC was taken back),
    /// not yet given to the parser. Only the bytes the parser would keep.
    osc: Vec<u8>,
    /// Bytes of the OSC that count against its budget.
    osc_len: usize,
    /// Where the OSC's number starts in `osc`.
    osc_num_at: usize,
    /// The OSC's number is complete (its first `;` was seen).
    osc_num_done: bool,
    /// The budget for the OSC being read.
    osc_budget: usize,
    /// The OSC went over its budget: it is dropped at its terminator.
    osc_over: bool,
    /// Where in this call's output the last ESC went, while it can still be
    /// taken back (it hasn't reached the parser).
    esc_at: Option<usize>,
    /// Scratch for one chunk's output.
    out: Vec<u8>,
    dropped: u64,
}

/// U+FFFD, sent in place of an incomplete UTF-8 character.
const REPLACEMENT: &[u8] = "\u{FFFD}".as_bytes();

impl SafeFeeder {
    /// A guard with these limits.
    pub fn new(limits: OscLimits) -> SafeFeeder {
        SafeFeeder { limits, ..SafeFeeder::default() }
    }

    /// The limits.
    pub fn limits(&self) -> OscLimits {
        self.limits
    }

    /// How many OSC strings were dropped for being over their budget.
    pub fn dropped_oscs(&self) -> u64 {
        self.dropped
    }

    /// Bytes held back, not given to the parser yet (an incomplete UTF-8
    /// character, an unterminated OSC).
    pub fn held(&self) -> usize {
        self.utf8_len + self.osc.len() + usize::from(self.st == St::OscEsc)
    }

    /// Feed `bytes` through the guard into `parser` and `handler`.
    pub fn advance<H: Handler>(&mut self, parser: &mut Processor, handler: &mut H, bytes: &[u8]) {
        let mut out = std::mem::take(&mut self.out);
        out.clear();
        self.filter(bytes, &mut out);
        if !out.is_empty() {
            parser.advance(handler, &out);
        }
        if out.capacity() > 256 << 10 {
            out = Vec::new();
        }
        self.out = out;
    }

    /// Filter `bytes`, appending what the parser may have now to `out`.
    pub fn filter(&mut self, bytes: &[u8], out: &mut Vec<u8>) {
        // An ESC from an earlier call has reached the parser.
        self.esc_at = None;
        for &b in bytes {
            self.step(b, out);
        }
    }

    fn step(&mut self, b: u8, out: &mut Vec<u8>) {
        match self.st {
            St::Ground => self.ground(b, out),
            St::Osc => match b {
                0x07 => {
                    // A dropped OSC's BEL is dropped too (never a bell).
                    if self.osc_flush(out) {
                        out.push(b);
                    }
                    self.st = St::Ground;
                }
                0x18 | 0x1a => {
                    self.osc_flush(out);
                    out.push(b);
                    self.st = St::Ground;
                }
                0x1b => self.st = St::OscEsc,
                _ => self.osc_put(b),
            },
            St::OscEsc => {
                if self.osc_over && b == b'\\' {
                    // A dropped OSC's `ESC \`: dropped too.
                    self.osc_flush(out);
                    self.st = St::Ground;
                } else {
                    // ESC ends the OSC (the parser dispatches it there); it
                    // also starts the next escape. That ESC must reach the
                    // parser: it terminates the OSC just given to it.
                    self.osc_flush(out);
                    out.push(0x1b);
                    self.st = St::Esc;
                    self.esc_at = None;
                    self.step(b, out);
                }
            }
            st => {
                let next = next_state(st, b);
                if next == St::Osc {
                    self.osc_start(out);
                    return;
                }
                self.esc_at = if next == St::Esc && b == 0x1b {
                    Some(out.len())
                } else if next == St::Esc {
                    self.esc_at
                } else {
                    None
                };
                out.push(b);
                self.st = next;
            }
        }
    }

    /// `]` after an ESC: the OSC is held from here.
    fn osc_start(&mut self, out: &mut Vec<u8>) {
        // Take the ESC back when it is the last byte out and hasn't reached
        // the parser, so the OSC goes out whole; otherwise the parser waits
        // in its escape state and `]` starts the OSC there.
        if self.esc_at.is_some_and(|at| at + 1 == out.len()) {
            out.pop();
            self.osc.push(0x1b);
        }
        self.esc_at = None;
        self.osc.push(b']');
        self.osc_num_at = self.osc.len();
        self.st = St::Osc;
        self.osc_len = 0;
        self.osc_num_done = false;
        self.osc_budget = self.limits.default;
        self.osc_over = false;
    }

    fn ground(&mut self, b: u8, out: &mut Vec<u8>) {
        if self.utf8_need > 0 {
            if (0x80..=0xbf).contains(&b) {
                self.utf8[self.utf8_len] = b;
                self.utf8_len += 1;
                self.utf8_need -= 1;
                if self.utf8_need == 0 {
                    out.extend_from_slice(&self.utf8[..self.utf8_len]);
                    self.utf8_len = 0;
                }
                return;
            }
            // Not a continuation: the held character is cut. The parser
            // gets one U+FFFD for it, never the raw bytes (which it would
            // hold as a partial character across calls). Then this byte,
            // from ground.
            out.extend_from_slice(REPLACEMENT);
            self.utf8_len = 0;
            self.utf8_need = 0;
        }
        let need = match b {
            0xc2..=0xdf => 1,
            0xe0..=0xef => 2,
            0xf0..=0xf4 => 3,
            _ => 0,
        };
        if need > 0 {
            self.utf8[0] = b;
            self.utf8_len = 1;
            self.utf8_need = need;
        } else if b == 0x1b {
            self.esc_at = Some(out.len());
            out.push(b);
            self.st = St::Esc;
        } else {
            out.push(b);
        }
    }

    fn osc_put(&mut self, b: u8) {
        // The C0 bytes the parser ignores inside an OSC: neither kept nor
        // counted, here as there.
        if self.osc_over || matches!(b, 0x00..=0x06 | 0x08..=0x17 | 0x19 | 0x1c..=0x1f) {
            return;
        }
        if self.osc_len >= self.osc_budget {
            self.osc_over = true;
            self.osc = Vec::new();
            return;
        }
        self.osc_len += 1;
        if !self.osc_num_done && b == b';' {
            self.osc_num_done = true;
            if self.osc.get(self.osc_num_at..) == Some(b"52".as_slice()) {
                self.osc_budget = self.limits.clipboard;
            }
        }
        self.osc.push(b);
    }

    /// The OSC ended: give it to the parser whole (true), or drop it
    /// (false).
    fn osc_flush(&mut self, out: &mut Vec<u8>) -> bool {
        let kept = !self.osc_over;
        if kept {
            out.extend_from_slice(&self.osc);
        } else {
            self.dropped += 1;
            // The parser may wait in its escape state (the OSC's ESC reached
            // it earlier): CAN returns it to ground and does nothing else,
            // from any state.
            out.push(0x18);
        }
        self.osc_over = false;
        if self.osc.capacity() > self.limits.default {
            self.osc = Vec::new();
        } else {
            self.osc.clear();
        }
        self.osc_len = 0;
        self.osc_num_done = false;
        kept
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records what the parser does.
    #[derive(Default)]
    struct Rec {
        text: String,
        titles: Vec<Option<String>>,
        clip: Vec<usize>,
    }

    impl Handler for Rec {
        fn input(&mut self, c: char) {
            self.text.push(c);
        }
        fn set_title(&mut self, t: Option<String>) {
            self.titles.push(t);
        }
        fn clipboard_store(&mut self, _: u8, data: &[u8]) {
            self.clip.push(data.len());
        }
    }

    /// Feed `chunks` through a guard.
    fn run(chunks: &[&[u8]]) -> Rec {
        let mut f = SafeFeeder::default();
        let mut p: Processor = Processor::new();
        let mut r = Rec::default();
        for c in chunks {
            f.advance(&mut p, &mut r, c);
        }
        r
    }

    /// The upstream bug: "ïcø" split after the first byte drops the 'c'
    /// on an unpatched vte 0.15.0. Through the guard it never does.
    #[test]
    fn a_split_two_byte_character_keeps_the_ascii_byte_after_it() {
        let input = "ïcø".as_bytes();
        assert_eq!(run(&[&input[..1], &input[1..]]).text, "ïcø");
    }

    /// Every split point of a UTF-8 rich stream prints what the whole
    /// stream prints.
    #[test]
    fn every_split_point_prints_the_same_text() {
        let s = "aïcøb 漢字 x🎉y ü\x1b[1mz\x1b[0m ç".as_bytes();
        let whole = run(&[s]).text;
        assert_eq!(whole, "aïcøb 漢字 x🎉y üz ç");
        for i in 0..=s.len() {
            for j in i..=s.len() {
                let got = run(&[&s[..i], &s[i..j], &s[j..]]).text;
                assert_eq!(got, whole, "split at {i}, {j}");
            }
        }
    }

    /// Byte by byte too.
    #[test]
    fn byte_by_byte_prints_the_same_text() {
        let s = "ïcø漢🎉\x1b]2;tïtle\x07ok".as_bytes();
        let chunks: Vec<&[u8]> = s.chunks(1).collect();
        let r = run(&chunks);
        assert_eq!(r.text, "ïcø漢🎉ok");
        assert_eq!(r.titles, vec![Some("tïtle".to_string())]);
    }

    /// An OSC over its budget is dropped whole and the text after it
    /// prints; one within it is dispatched, split anywhere.
    #[test]
    fn an_oversized_osc_is_dropped_whole() {
        let big = format!("\x1b]2;{}\x07after", "A".repeat(20 << 10));
        let r = run(&[big.as_bytes()]);
        assert!(r.titles.is_empty(), "the oversized title was dispatched");
        assert_eq!(r.text, "after");

        // ST-terminated, split in the middle and across the terminator.
        let big = format!("\x1b]2;{}\x1b\\after", "A".repeat(20 << 10));
        let b = big.as_bytes();
        let n = b.len();
        let r = run(&[&b[..100], &b[100..n - 6], &b[n - 6..n - 5], &b[n - 5..]]);
        assert!(r.titles.is_empty());
        assert_eq!(r.text, "after");

        let ok = format!("\x1b]2;{}\x07after", "B".repeat(1000));
        let o = ok.as_bytes();
        let r = run(&[&o[..3], &o[3..500], &o[500..]]);
        assert_eq!(r.titles, vec![Some("B".repeat(1000))]);
        assert_eq!(r.text, "after");
    }

    /// OSC 52 has its own, larger budget: a 1 MiB clipboard passes, a
    /// larger one is dropped.
    #[test]
    fn osc52_has_its_own_budget() {
        let b64 = "QUFB".repeat((1 << 20) / 3 + 1); // ~1 MiB decoded
        let ok = format!("\x1b]52;c;{b64}\x07x");
        let r = run(&[ok.as_bytes()]);
        assert_eq!(r.clip.len(), 1, "a 1 MiB clipboard is dispatched");
        assert_eq!(r.text, "x");

        let too_big = format!("\x1b]52;c;{}\x07y", "QUFB".repeat(600 << 10));
        let mut f = SafeFeeder::default();
        let mut p: Processor = Processor::new();
        let mut r = Rec::default();
        f.advance(&mut p, &mut r, too_big.as_bytes());
        assert!(r.clip.is_empty());
        assert_eq!(r.text, "y");
        assert_eq!(f.dropped_oscs(), 1);
        assert_eq!(f.held(), 0);
    }

    /// The guard never holds an oversized OSC's bytes.
    #[test]
    fn a_dropped_osc_is_not_kept() {
        let mut f = SafeFeeder::default();
        let mut out = Vec::new();
        f.filter(b"\x1b]2;", &mut out);
        for _ in 0..64 {
            f.filter(&[b'A'; 4096], &mut out);
        }
        assert!(f.held() <= f.limits().default + 8, "held {}", f.held());
        assert!(out.is_empty(), "nothing of the OSC went to the parser");
    }

    /// An OSC ended by an ESC that starts another sequence: both apply.
    #[test]
    fn an_osc_ended_by_another_escape() {
        let r = run(&[b"\x1b]2;one\x1b]2;two\x07t"]);
        assert_eq!(r.titles, vec![Some("one".into()), Some("two".into())]);
        assert_eq!(r.text, "t");
    }

    /// An oversized OSC whose ESC reached the parser in an earlier chunk:
    /// the parser is returned to ground and the next text prints whole.
    #[test]
    fn an_oversized_osc_after_a_split_introducer() {
        let big = format!("]2;{}\x07after", "A".repeat(20 << 10));
        let r = run(&[b"x\x1b", big.as_bytes()]);
        assert!(r.titles.is_empty());
        assert_eq!(r.text, "xafter");
    }

    /// An OSC ended by ESC and followed by an oversized one: the first is
    /// dispatched, the second dropped, the text after both prints.
    #[test]
    fn an_osc_then_an_oversized_one() {
        let s = format!("\x1b]2;one\x1b]2;{}\x07after", "A".repeat(20 << 10));
        let r = run(&[s.as_bytes()]);
        assert_eq!(r.titles, vec![Some("one".into())]);
        assert_eq!(r.text, "after");
    }

    /// `ESC ]` split between two chunks still starts an OSC.
    #[test]
    fn an_osc_introducer_split_across_chunks() {
        let r = run(&[b"x\x1b", b"]2;split\x07y"]);
        assert_eq!(r.titles, vec![Some("split".into())]);
        assert_eq!(r.text, "xy");
    }

    /// The C0 bytes vte ignores inside an OSC are neither kept nor
    /// counted, so an endless run of them holds nothing, and they don't
    /// hide an OSC 52's number.
    #[test]
    fn ignored_c0_bytes_in_an_osc_are_not_kept() {
        let mut f = SafeFeeder::default();
        let mut out = Vec::new();
        f.filter(b"\x1b]2;", &mut out);
        for _ in 0..256 {
            f.filter(&[0u8; 4096], &mut out);
        }
        assert!(f.held() < 16, "held {}", f.held());
        let clip = format!("\x1b]5\x002;c;{}\x07", "QUFB".repeat(8 << 10));
        let r = run(&[clip.as_bytes()]);
        assert_eq!(r.clip.len(), 1, "OSC 5<NUL>2 is OSC 52 to the parser: its budget too");
    }

    /// The parser stays in its escape state on C0 bytes, DEL and bytes
    /// above 0x7f after an ESC (and in an escape's intermediates): the guard
    /// must too, or an OSC that follows reaches the parser unbounded.
    #[test]
    fn an_osc_after_an_escape_that_lingers_is_still_held() {
        for lead in [&b"\x1b\x00"[..], b"\x1b\x7f", b"\x1b\x9c", b"\x1b\xff", b"\x1b\x1b", b"\x1b\x05\x06"] {
            let mut f = SafeFeeder::default();
            let mut out = Vec::new();
            f.filter(lead, &mut out);
            f.filter(b"]2;", &mut out);
            let before = out.len();
            for _ in 0..16 {
                f.filter(&[b'A'; 4096], &mut out);
            }
            assert_eq!(out.len(), before, "{lead:?}: the OSC body went to the parser");
            f.filter(b"\x07after", &mut out);
            assert!(out.ends_with(b"\x18after"), "{lead:?}: dropped with CAN, then the text: {:?}", &out[out.len().saturating_sub(12)..]);
        }
        // `ESC (` then a C0 byte stays in the escape's intermediates; `]` is
        // then a final byte, not an OSC.
        let mut f = SafeFeeder::default();
        let mut out = Vec::new();
        f.filter(b"\x1b(\x00]x", &mut out);
        assert_eq!(out, b"\x1b(\x00]x");
    }

    /// The states vte enters after ESC: CSI, DCS (parameters, passthrough,
    /// ignore), SOS/PM/APC. An OSC introducer inside them is not an OSC;
    /// leaving them by ESC or CAN is.
    #[test]
    fn strings_and_sequences_follow_vte() {
        let held_after = |input: &[u8]| {
            let mut f = SafeFeeder::default();
            let mut out = Vec::new();
            f.filter(input, &mut out);
            (f.held(), out.len())
        };
        // DCS passthrough: `]` is data; 0x9c (C1 ST) ends it; then an OSC.
        assert_eq!(held_after(b"\x1bPq]2;xx").0, 0);
        assert!(held_after(b"\x1bPqdata\x9c\x1b]2;xx").0 > 0);
        // SOS/PM/APC: 0x9c does NOT end it in vte; ESC does.
        assert_eq!(held_after(b"\x1b_apc\x9c]2;x").0, 0);
        assert!(held_after(b"\x1b_apc\x1b]2;x").0 > 0);
        // A CSI's parameters, then CAN, then an OSC.
        assert!(held_after(b"\x1b[12\x18\x1b]2;x").0 > 0);
    }

    /// A cut UTF-8 character reaches the parser as one U+FFFD, never
    /// as raw bytes it would carry across calls.
    #[test]
    fn a_cut_character_becomes_one_replacement() {
        let mut f = SafeFeeder::default();
        let mut out = Vec::new();
        f.filter(b"hi\xe0\xc3", &mut out);
        assert_eq!(out, "hi\u{FFFD}".as_bytes());
        assert_eq!(f.held(), 1, "the 0xc3 waits for its continuation");
        assert_eq!(run(&[b"a\xe0", b"b"]).text, "a\u{FFFD}b");
    }

    /// `]` as a CSI final byte or after an ESC intermediate starts no OSC.
    #[test]
    fn a_bracket_that_starts_no_osc() {
        let r = run(&[b"\x1b[1]a\x1b(]b"]);
        assert!(r.titles.is_empty());
        assert!(r.text.ends_with('b'));
    }
}
