//! The shared frame emitter: one per session, the only consumer of the
//! screen's damage.
//!
//! The screen's damage tracker is one accumulator, and building a frame
//! consumes it, so with several viewers each building its own frames all
//! but the first would miss rows. One emitter builds each frame once and
//! broadcasts it; each encoding (JSON, k1) is made at most once per frame,
//! and only while some viewer uses it.
//!
//! - **Coalescing.** An isolated change goes out at once; changes faster
//!   than [`MIN_FRAME_INTERVAL`] fold into one frame.
//! - **No viewers.** Damage is still drained (without building a frame), so
//!   the first delta after a viewer attaches never repeats scrollback its
//!   attach snapshot already holds.
//! - **Resize settle.** A real resize clears the screen until the program
//!   repaints. Frames of that blank moment never go out: the emitter drains
//!   damage until evidence of the repaint (a change at least
//!   [`RESIZE_REPAINT_EVIDENCE_MIN`] after the resize) or
//!   [`RESIZE_SETTLE_MAX`], then sends one full snapshot. A session that
//!   keeps its screen on resize skips this. Viewers read the window through
//!   a settle probe.
//! - **Lock order.** `(emit state, screen)`, always; a viewer's own
//!   snapshot takes both in the same order, which makes its version stamp
//!   exact: a frame with a higher version holds only later changes.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use kessel_grid::grid_snapshot::{build_emit, drain_damage, EmitDecision, TermGridDelta, TermGridSnapshot};
use serde::Serialize;

use crate::events::Hub;
use crate::session::Core;

/// The least time between two frames (about 60 a second).
pub const MIN_FRAME_INTERVAL: Duration = Duration::from_millis(16);
/// The longest a resize's blank moment is held back.
pub const RESIZE_SETTLE_MAX: Duration = Duration::from_millis(150);
/// A change this long after a resize counts as the program's repaint.
pub const RESIZE_REPAINT_EVIDENCE_MIN: Duration = Duration::from_millis(30);
/// Frames a viewer may fall behind before it gets a fresh snapshot.
pub const FRAMES_CAP: usize = 256;

/// A frame's content.
#[derive(Debug, Clone)]
pub enum GridPayload {
    /// A full snapshot.
    Snapshot(Arc<TermGridSnapshot>),
    /// A delta.
    Delta(Arc<TermGridDelta>),
}

#[derive(Serialize)]
#[serde(tag = "event", content = "payload", rename_all = "snake_case")]
enum JsonFrame<'a> {
    Snapshot(&'a TermGridSnapshot),
    Delta(&'a TermGridDelta),
}

/// One frame, shared by every viewer that gets it. Its encodings are made
/// once, when first asked for (the emitter asks while some viewer uses
/// that encoding, outside every lock).
#[derive(Debug, Clone)]
pub struct GridFrame {
    /// The frame's version (monotonic per session).
    pub version: u64,
    /// A full snapshot (`true`) or a delta.
    pub full: bool,
    payload: GridPayload,
    json: Arc<OnceLock<Arc<str>>>,
    #[cfg(feature = "wire")]
    k1: Arc<OnceLock<Arc<[u8]>>>,
}

impl GridFrame {
    /// A frame of this snapshot (its version is the snapshot's).
    pub fn from_snapshot(s: TermGridSnapshot) -> GridFrame {
        GridFrame::new(s.version, true, GridPayload::Snapshot(Arc::new(s)))
    }

    /// A frame of this delta (its version is the delta's).
    pub fn from_delta(d: TermGridDelta) -> GridFrame {
        GridFrame::new(d.version, false, GridPayload::Delta(Arc::new(d)))
    }

    pub(crate) fn snapshot(s: TermGridSnapshot) -> GridFrame {
        GridFrame::from_snapshot(s)
    }

    pub(crate) fn delta(d: TermGridDelta) -> GridFrame {
        GridFrame::from_delta(d)
    }

    fn new(version: u64, full: bool, payload: GridPayload) -> GridFrame {
        GridFrame {
            version,
            full,
            payload,
            json: Arc::new(OnceLock::new()),
            #[cfg(feature = "wire")]
            k1: Arc::new(OnceLock::new()),
        }
    }

    /// The typed content.
    pub fn payload(&self) -> &GridPayload {
        &self.payload
    }

    /// The frame as JSON text: `{"event":"snapshot","payload":{…}}` or
    /// `{"event":"delta","payload":{…}}`, the payload in kessel-grid's
    /// camelCase shape.
    pub fn json(&self) -> Arc<str> {
        Arc::clone(self.json.get_or_init(|| {
            let r = match &self.payload {
                GridPayload::Snapshot(s) => serde_json::to_string(&JsonFrame::Snapshot(s)),
                GridPayload::Delta(d) => serde_json::to_string(&JsonFrame::Delta(d)),
            };
            // Plain structs of strings, numbers and booleans: serializing
            // them can't fail.
            Arc::from(r.unwrap_or_default())
        }))
    }

    /// The frame as one k1 binary message (kessel-wire).
    #[cfg(feature = "wire")]
    pub fn k1(&self) -> Arc<[u8]> {
        Arc::clone(self.k1.get_or_init(|| {
            Arc::from(match &self.payload {
                GridPayload::Snapshot(s) => kessel_wire::k1::encode_snapshot(s),
                GridPayload::Delta(d) => kessel_wire::k1::encode_delta(d),
            })
        }))
    }
}

/// A viewer's settle view of the emitter (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SettleState {
    /// The screen is a real picture.
    Settled,
    /// A settle window is open: the screen may be the cleared moment.
    Open,
    /// A resize the emitter hasn't seen yet (`live_gen`): its next change
    /// opens the window. A silent program never sends one.
    Unseen { live_gen: u64 },
}

/// The emitter's settle window and the resize generation it last saw, in
/// one word (`seen << 1 | open`), so a reader never pairs a new generation
/// with a stale flag.
#[derive(Debug, Default)]
pub(crate) struct SettleProbe {
    state: AtomicU64,
}

impl SettleProbe {
    pub(crate) fn publish(&self, open: bool, seen_gen: u64) {
        self.state.store((seen_gen << 1) | u64::from(open), Ordering::Release);
    }

    /// Against `live_gen`, read under the screen lock (itself under the
    /// emit-state lock) for an answer that holds.
    pub(crate) fn state(&self, live_gen: u64) -> SettleState {
        let word = self.state.load(Ordering::Acquire);
        let (open, seen) = (word & 1 == 1, word >> 1);
        if open {
            SettleState::Open
        } else if live_gen != seen {
            SettleState::Unseen { live_gen }
        } else {
            SettleState::Settled
        }
    }
}

/// What the emitter shares with the viewers.
pub(crate) struct EmitterShared {
    pub(crate) frames: Hub<GridFrame>,
    pub(crate) json_subs: AtomicUsize,
    #[cfg(feature = "wire")]
    pub(crate) k1_subs: AtomicUsize,
    pub(crate) settle: SettleProbe,
    started: AtomicBool,
}

impl EmitterShared {
    pub(crate) fn new(seen_gen: u64) -> EmitterShared {
        let e = EmitterShared {
            frames: Hub::new(FRAMES_CAP),
            json_subs: AtomicUsize::new(0),
            #[cfg(feature = "wire")]
            k1_subs: AtomicUsize::new(0),
            settle: SettleProbe::default(),
            started: AtomicBool::new(false),
        };
        e.settle.publish(false, seen_gen);
        e
    }
}

impl EmitterShared {
    /// The emitter thread was started (and may still run).
    pub(crate) fn running(&self) -> bool {
        self.started.load(Ordering::Acquire)
    }
}

impl EmitterShared {
    /// Claim the emitter's start: true for exactly one caller, under the
    /// session's `(emit, term)` locks (the first viewer's attach).
    pub(crate) fn claim_start(&self) -> bool {
        !self.started.swap(true, Ordering::AcqRel)
    }
}

/// Start the emitter (after [`EmitterShared::claim_start`]). `dirty` and
/// `seen_gen` are the change count and resize generation its first viewer's
/// snapshot covers, read under the same locks.
pub(crate) fn start(core: &Arc<Core>, dirty: u64, seen_gen: u64) {
    let c = Arc::clone(core);
    let spawned = std::thread::Builder::new().name(format!("kt-emit {}", core.id)).spawn(move || run(c, dirty, seen_gen));
    if let Err(e) = spawned {
        log::debug!("session {}: no emitter thread: {e}", core.id);
        core.emitter.started.store(false, Ordering::Release);
    }
}

/// The settle decision for one change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SettleAction {
    /// Inside the window, too early to be the repaint: drain only.
    Suppress,
    /// Emit.
    Emit,
}

/// The emitter's settle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Settle {
    pub(crate) seen_gen: u64,
    pub(crate) since: Option<Instant>,
    pub(crate) force_full: bool,
}

impl Settle {
    /// A change arrived at `now` with the live resize generation `gen`.
    pub(crate) fn gate(&mut self, gen: u64, keeps_screen: bool, now: Instant) -> SettleAction {
        if gen != self.seen_gen {
            self.seen_gen = gen;
            self.force_full = true;
            if keeps_screen {
                // Nothing was cleared: the reshaped screen is real.
                self.since = None;
                return SettleAction::Emit;
            }
            self.since = Some(now);
            return SettleAction::Suppress;
        }
        if let Some(started) = self.since {
            if now.saturating_duration_since(started) < RESIZE_REPAINT_EVIDENCE_MIN {
                return SettleAction::Suppress;
            }
            self.since = None;
        }
        SettleAction::Emit
    }

    /// When the open window must close, if one is open.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.since.map(|s| s + RESIZE_SETTLE_MAX)
    }
}

enum Outcome {
    Clean,
    /// A resize applied while the frame was built: it was discarded.
    ResizeRaced(u64),
}

fn drain_only(core: &Core) {
    let mut st = core.emit.lock();
    let mut term = core.term.lock();
    drain_damage(&mut *term, &mut st);
}

fn emit_once(core: &Core, force_full: bool, expected_gen: u64) -> Outcome {
    // Built under the locks, encoded after them.
    let (decision, gen) = {
        let mut st = core.emit.lock();
        let mut term = core.term.lock();
        // Counted under the locks a viewer's attach takes: a viewer counted
        // later snapshots after this drain, never before it.
        if core.viewer_count.load(Ordering::Acquire) == 0 {
            drain_damage(&mut *term, &mut st);
            return Outcome::Clean;
        }
        if force_full {
            st.has_emitted = false;
        }
        let d = build_emit(&core.pane_id, &mut *term, &mut st);
        (d, core.resize_generation.load(Ordering::Acquire))
    };
    if gen != expected_gen {
        return Outcome::ResizeRaced(gen);
    }
    let frame = match decision {
        EmitDecision::Full(s) => GridFrame::snapshot(s),
        EmitDecision::Delta(d) => GridFrame::delta(d),
        EmitDecision::Skip => return Outcome::Clean,
    };
    if core.emitter.json_subs.load(Ordering::Acquire) > 0 {
        frame.json();
    }
    #[cfg(feature = "wire")]
    if core.emitter.k1_subs.load(Ordering::Acquire) > 0 {
        frame.k1();
    }
    core.emitter.frames.send(frame);
    Outcome::Clean
}

/// A resize raced a frame: open the window for the repaint, or (a kept
/// screen) send the reshaped screen at once. Returns whether the next
/// emit must still be full.
fn after_race(core: &Core, gen: u64, settle: &mut Settle) -> bool {
    settle.seen_gen = gen;
    if !core.keep_screen_on_resize.load(Ordering::Acquire) {
        settle.since = Some(core.clock.now());
        return true;
    }
    settle.since = None;
    match emit_once(core, true, gen) {
        Outcome::Clean => false,
        Outcome::ResizeRaced(g) => {
            settle.seen_gen = g;
            true
        }
    }
}

fn emit(core: &Core, settle: &mut Settle) {
    match emit_once(core, settle.force_full, settle.seen_gen) {
        Outcome::Clean => settle.force_full = false,
        Outcome::ResizeRaced(gen) => settle.force_full = after_race(core, gen, settle),
    }
}

fn run(core: Arc<Core>, dirty: u64, seen_gen: u64) {
    let shared = Arc::clone(&core.shared);
    let mut seen_dirty = dirty;
    let mut last_emit = Instant::now().checked_sub(MIN_FRAME_INTERVAL).unwrap_or_else(Instant::now);
    let mut settle = Settle { seen_gen, since: None, force_full: false };
    loop {
        core.emitter.settle.publish(settle.since.is_some(), settle.seen_gen);
        // Wait for a change, the end, or the settle window's deadline.
        let timed_out = {
            let mut g = shared.dirty.lock();
            let mut timed_out = false;
            while *g == seen_dirty && !core.ended() {
                let wait = match settle.deadline() {
                    Some(d) => d.saturating_duration_since(core.clock.now()),
                    None => Duration::from_secs(1),
                };
                if shared.dirty_cv.wait_for(&mut g, wait).timed_out() && settle.deadline().is_some_and(|d| core.clock.now() >= d) {
                    timed_out = true;
                    break;
                }
            }
            seen_dirty = *g;
            timed_out
        };
        // Once the end is seen, every byte of output is on the screen: the
        // next frame is the last.
        let ended = core.ended();
        if timed_out && !ended {
            // The program never repainted: publish the true screen.
            settle.since = None;
            settle.force_full = true;
            emit(&core, &mut settle);
            last_emit = Instant::now();
            continue;
        }
        let gen = core.resize_generation.load(Ordering::Acquire);
        let keeps = core.keep_screen_on_resize.load(Ordering::Acquire);
        if settle.gate(gen, keeps, core.clock.now()) == SettleAction::Suppress && !ended {
            drain_only(&core);
            continue;
        }
        if ended {
            settle.since = None;
        }
        let since = last_emit.elapsed();
        if since < MIN_FRAME_INTERVAL && !ended {
            std::thread::sleep(MIN_FRAME_INTERVAL - since);
            seen_dirty = *shared.dirty.lock();
        }
        emit(&core, &mut settle);
        last_emit = Instant::now();
        if ended {
            break;
        }
    }
    core.emitter.settle.publish(false, settle.seen_gen);
    core.emitter.frames.close();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_resize_opens_the_window_until_repaint_evidence() {
        let t0 = Instant::now();
        let mut s = Settle { seen_gen: 0, since: None, force_full: false };
        assert_eq!(s.gate(0, false, t0), SettleAction::Emit, "no resize");
        assert_eq!(s.gate(1, false, t0), SettleAction::Suppress, "the resize's own clear");
        assert!(s.force_full);
        assert_eq!(s.deadline(), Some(t0 + RESIZE_SETTLE_MAX));
        assert_eq!(s.gate(1, false, t0 + Duration::from_millis(5)), SettleAction::Suppress, "too early to be the repaint");
        assert_eq!(s.gate(1, false, t0 + RESIZE_REPAINT_EVIDENCE_MIN), SettleAction::Emit, "the repaint");
        assert_eq!(s.since, None);
    }

    #[test]
    fn a_kept_screen_goes_out_at_once() {
        let mut s = Settle { seen_gen: 0, since: None, force_full: false };
        assert_eq!(s.gate(1, true, Instant::now()), SettleAction::Emit);
        assert!(s.force_full, "whole");
        assert_eq!(s.since, None);
    }

    #[test]
    fn the_probe_pairs_the_flag_with_its_generation() {
        let p = SettleProbe::default();
        p.publish(false, 3);
        assert_eq!(p.state(3), SettleState::Settled);
        assert_eq!(p.state(4), SettleState::Unseen { live_gen: 4 });
        p.publish(true, 4);
        assert_eq!(p.state(4), SettleState::Open);
    }

    #[test]
    fn json_frames_wrap_the_payload_in_an_event() {
        use alacritty_terminal::event::VoidListener;
        let t = crate::screen::new_term(10, 2, VoidListener);
        let f = GridFrame::snapshot(kessel_grid::grid_snapshot::snapshot_term("p", &t, 7));
        let v: serde_json::Value = serde_json::from_str(&f.json()).unwrap();
        assert_eq!(v["event"], "snapshot");
        assert_eq!(v["payload"]["paneId"], "p");
        assert_eq!(v["payload"]["version"], 7);
        assert!(Arc::ptr_eq(&f.json(), &f.json()), "encoded once");
        assert_eq!(f.version, 7);
        assert!(f.full);
    }
}
