//! One headless terminal session: a PTY from a [`PtyBackend`], the screen
//! its output builds, and the size, pin, label and input rules every viewer
//! shares.
//!
//! **Threads.** A session runs a reader thread (it blocks on the backend's
//! output and hands each event over), a driver thread (it feeds the output
//! through the [`crate::vte_safe`] guard into the screen, tracks the exact
//! stream offset with the [`crate::shadow::Shadow`] scanner, flushes
//! synchronized updates on their timeout and saves the screen as it goes)
//! and a writer thread (it writes queued input to the PTY, so a program
//! that stops reading never blocks anyone). No async runtime.
//!
//! **Viewers and observers.** [`Session::subscribe_events`] never counts as
//! a viewer: [`Session::viewer_count`] is only what attached viewers hold.
//!
//! **Restarts.** [`Session::detach`] lets go of a hosted session without
//! ending its program, saving the screen at the first byte it has not
//! fully seen; [`Session::adopt`] rebuilds it in a new controller and
//! replays only the output after that offset, with the program's queries
//! left unanswered, and its bells and clipboard writes unsignalled, for
//! every byte the previous controller already handled.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use alacritty_terminal::event::{Event as AlacEvent, EventListener};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::term::{Term, TermMode};
use alacritty_terminal::vte::ansi::Processor;
use kessel_grid::grid_snapshot::{snapshot_term, EmitState, TermGridSnapshot};
use parking_lot::{Condvar, Mutex};

use crate::backend::{ExitStatus, OutputEvent, PtyBackend, PtyControl, PtyOutput, SpawnSpec};
use crate::clock::SharedClock;
use crate::config::SessionId;
use crate::error::{Error, WriteRefused};
use crate::events::{ClipboardCopy, EventSubscription, Hub, LabelSource, SessionEvent};
use crate::screen::{new_term, scan_rows_of, visible_rows_of, ScanRow, TermSize, VisibleRow};
use crate::shadow::Shadow;
use crate::snapshot::{Snapshot, SnapshotStore};
use crate::tap::ByteTap;
use crate::vte_safe::{OscLimits, SafeFeeder};

/// Input one session may hold queued (bytes plus [`INPUT_MSG_OVERHEAD`]
/// per write) before [`Session::try_write`] refuses more.
pub const INPUT_BUDGET: usize = 2 << 20;
/// What each queued write costs on top of its bytes (so a flood of tiny
/// writes is bounded too).
pub const INPUT_MSG_OVERHEAD: usize = 64;
/// The trailing debounce window of [`Session::request_resize`].
pub const RESIZE_DEBOUNCE: Duration = Duration::from_millis(120);
/// Events a subscriber may fall behind before it is told it lagged.
pub const EVENT_CAPACITY: usize = 4096;
/// How often a running session saves its screen while output changes.
pub const CHECKPOINT_EVERY: Duration = Duration::from_secs(30);
/// The key under which a session keeps its own state in a hosting
/// backend's meta.
pub const META_KEY: &str = "kessel_term";

/// Hooks for the code around a session (process accounting, cleanup).
/// Every method has an empty default. Called from the session's threads:
/// return quickly.
pub trait SessionHooks: Send + Sync + 'static {
    /// The program started (or was adopted) with this pid.
    fn on_spawned(&self, _id: &SessionId, _pid: Option<i32>) {}
    /// The program exited.
    fn on_exited(&self, _id: &SessionId, _status: ExitStatus) {}
    /// The PTY host is gone.
    fn on_host_lost(&self, _id: &SessionId, _reason: &str) {}
}

/// Everything about a session except what to run.
#[derive(Clone)]
pub struct SessionOptions {
    /// The first label. Empty: none until the program sets a title.
    pub label: String,
    /// Where the label comes from.
    pub label_source: LabelSource,
    /// Where the screen is saved (checkpoints and detach). `None`: never
    /// saved; an adoption replays the host's ring.
    pub snapshots: Option<Arc<dyn SnapshotStore>>,
    /// How often a running session saves its screen while output changes.
    pub checkpoint_every: Duration,
    /// The clock the session's timers read.
    pub clock: SharedClock,
    /// Hooks.
    pub hooks: Option<Arc<dyn SessionHooks>>,
    /// OSC budgets for the vte guard.
    pub osc_limits: OscLimits,
    /// Input bytes the session may hold queued.
    pub input_budget: usize,
    /// The resize debounce window.
    pub resize_debounce: Duration,
    /// How long [`Session::adopt`] waits for the replay to reach the live
    /// offset before returning anyway (replies stay muted until it does).
    pub replay_wait: Duration,
    /// [`Session::kill`]'s grace between the hangup and the kill.
    pub kill_grace: Duration,
    /// The pane id stamped on grid snapshots (default: the session id).
    pub pane_id: Option<String>,
    /// Raw output observers ([`ByteTap`]), called in order.
    pub taps: Vec<Arc<dyn ByteTap>>,
    /// What OSC 5377 offers (feature `osc-5377`). Consent is off until
    /// [`Session::grant_osc5377_consent`].
    #[cfg(feature = "osc-5377")]
    pub osc5377: crate::osc5377::Osc5377Options,
}

impl Default for SessionOptions {
    fn default() -> Self {
        SessionOptions {
            label: String::new(),
            label_source: LabelSource::Pty,
            snapshots: None,
            checkpoint_every: CHECKPOINT_EVERY,
            clock: crate::clock::system(),
            hooks: None,
            osc_limits: OscLimits::default(),
            input_budget: INPUT_BUDGET,
            resize_debounce: RESIZE_DEBOUNCE,
            replay_wait: Duration::from_secs(10),
            kill_grace: Duration::from_secs(2),
            pane_id: None,
            taps: Vec::new(),
            #[cfg(feature = "osc-5377")]
            osc5377: crate::osc5377::Osc5377Options::default(),
        }
    }
}

impl std::fmt::Debug for SessionOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionOptions")
            .field("label", &self.label)
            .field("label_source", &self.label_source)
            .field("snapshots", &self.snapshots.is_some())
            .field("checkpoint_every", &self.checkpoint_every)
            .field("input_budget", &self.input_budget)
            .finish_non_exhaustive()
    }
}

/// What [`Session::detach`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DetachResult {
    /// The first stream byte the screen has not fully seen: the next
    /// controller replays from here.
    pub safe_offset: u64,
    /// Stream bytes read so far.
    pub reader_pos: u64,
    /// The screen was saved to the snapshot store.
    pub saved: bool,
}

/// How [`Session::adopt`] rebuilt the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdoptedScreen {
    /// From a saved screen, exactly; only the output after it was replayed.
    Restored,
    /// The host's ring had moved past the saved screen: its text and
    /// scrollback were kept and the whole ring replayed below them.
    Scrollback,
    /// No usable saved screen: the whole ring was replayed.
    Replayed,
}

// ---------------------------------------------------------------------------
// Input

#[derive(Default)]
struct InQ {
    q: std::collections::VecDeque<Vec<u8>>,
    used: usize,
    closed: bool,
}

/// One session's input queue, drained by its writer thread.
pub(crate) struct InputQueue {
    st: Mutex<InQ>,
    cv: Condvar,
    budget: usize,
}

impl InputQueue {
    fn new(budget: usize) -> InputQueue {
        InputQueue { st: Mutex::new(InQ::default()), cv: Condvar::new(), budget }
    }

    pub(crate) fn push(&self, bytes: Vec<u8>) -> Result<(), WriteRefused> {
        let cost = bytes.len() + INPUT_MSG_OVERHEAD;
        let mut g = self.st.lock();
        if g.closed {
            return Err(WriteRefused::Closed);
        }
        if g.used + cost > self.budget {
            return Err(WriteRefused::Busy { queued: g.used, budget: self.budget });
        }
        g.used += cost;
        g.q.push_back(bytes);
        drop(g);
        self.cv.notify_all();
        Ok(())
    }

    fn pop(&self) -> Option<Vec<u8>> {
        let mut g = self.st.lock();
        loop {
            if g.closed {
                return None;
            }
            if let Some(b) = g.q.pop_front() {
                return Some(b);
            }
            self.cv.wait(&mut g);
        }
    }

    fn release(&self, bytes: usize) {
        let mut g = self.st.lock();
        g.used = g.used.saturating_sub(bytes + INPUT_MSG_OVERHEAD);
    }

    fn used(&self) -> usize {
        let g = self.st.lock();
        if g.closed {
            0
        } else {
            g.used
        }
    }

    fn close(&self) {
        let mut g = self.st.lock();
        g.closed = true;
        g.q.clear();
        g.used = 0;
        drop(g);
        self.cv.notify_all();
    }
}

// ---------------------------------------------------------------------------
// The listener the screen reports to

/// What the screen's listener and the session's threads share.
pub(crate) struct Shared {
    pub(crate) events: Hub<SessionEvent>,
    pub(crate) clipboard: Hub<ClipboardCopy>,
    pub(crate) input: InputQueue,
    /// Query replies are dropped (an adoption replay: the previous
    /// controller answered them).
    replies_muted: AtomicBool,
    /// Bells and clipboard writes are dropped (bytes from before the live
    /// offset can still complete a sequence).
    history_muted: AtomicBool,
    /// The viewer whose claim is active (0: none).
    pub(crate) active: AtomicU64,
    label: Mutex<(String, LabelSource)>,
    /// Woken on every screen change (the frame emitter waits on it).
    pub(crate) dirty: Mutex<u64>,
    pub(crate) dirty_cv: Condvar,
}

impl Shared {
    /// A title from the program becomes the label unless it is locked.
    fn title_label(&self, t: String) {
        let mut g = self.label.lock();
        if g.1 != LabelSource::Locked && g.0 != t {
            g.0 = t.clone();
            drop(g);
            self.events.send(SessionEvent::LabelChanged(t));
        }
    }

    pub(crate) fn wake(&self) {
        *self.dirty.lock() += 1;
        self.dirty_cv.notify_all();
        self.events.send(SessionEvent::Wakeup);
    }
}

/// The screen's event listener.
#[derive(Clone)]
pub(crate) struct Listener {
    shared: Arc<Shared>,
}

impl EventListener for Listener {
    fn send_event(&self, event: AlacEvent) {
        let s = &self.shared;
        match event {
            // Answers to the program's queries go into its input, never to
            // viewers. During an adoption replay they were answered already.
            AlacEvent::PtyWrite(text) => {
                if !s.replies_muted.load(Ordering::SeqCst) {
                    // A reply never waits: a program that stopped reading
                    // can't read it either.
                    let _ = s.input.push(text.into_bytes());
                }
            }
            AlacEvent::Title(t) => {
                s.events.send(SessionEvent::Title(t.clone()));
                s.title_label(t);
            }
            // A reset is an empty title: an unlocked label clears.
            AlacEvent::ResetTitle => {
                s.events.send(SessionEvent::ResetTitle);
                s.title_label(String::new());
            }
            AlacEvent::Bell => {
                if !s.history_muted.load(Ordering::SeqCst) {
                    s.events.send(SessionEvent::Bell);
                }
            }
            AlacEvent::ClipboardStore(_, text) => {
                if s.history_muted.load(Ordering::SeqCst) {
                    log::debug!("OSC 52 copy ({} bytes) from before the restart dropped", text.len());
                    return;
                }
                // Addressed here, once, to the viewer that holds the claim
                // now. Logs never carry the text.
                let target = s.active.load(Ordering::SeqCst);
                if target == 0 {
                    log::debug!("OSC 52 copy ({} bytes) dropped: no active viewer", text.len());
                    return;
                }
                s.clipboard.send(ClipboardCopy { target, text: Arc::from(text) });
            }
            // Never answered: colour and window-size queries, clipboard
            // reads. The rest is the event loop's business.
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Size arbitration

/// Last-declared viewport of one viewer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Viewport {
    pub(crate) cols: u16,
    pub(crate) rows: u16,
    /// The viewer may claim (a watcher's size is remembered but never
    /// drives the PTY).
    pub(crate) eligible: bool,
    /// Recency stamp (a counter, so the election is deterministic).
    pub(crate) last_seen: u64,
}

/// The successor when viewer `departing` leaves: when it held the active
/// claim, the most recently seen surviving viewer with known dims (ties to
/// the higher id, the later connection).
pub(crate) fn elect_on_detach(viewports: &HashMap<u64, Viewport>, departing: u64, current_active: u64) -> Option<(u64, Viewport)> {
    if current_active != departing {
        return None;
    }
    viewports
        .iter()
        .filter(|(id, vp)| **id != departing && vp.eligible && vp.cols > 0 && vp.rows > 0)
        .max_by_key(|(id, vp)| (vp.last_seen, **id))
        .map(|(id, vp)| (*id, *vp))
}

/// What the resize debouncer decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GateDecision {
    /// The target is the current size: nothing to do.
    Skip,
    /// Apply now.
    Apply,
    /// Held for the trailing apply; start a flusher when told.
    Deferred { start_flusher: bool },
}

/// What a parked flusher should do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Flush {
    /// Not yet: wait this long.
    Wait(Duration),
    /// Apply this size and stop.
    Apply(u16, u16),
    /// Nothing left: stop.
    Done,
}

/// The resize debouncer: an isolated request applies at once (the first
/// fit of a fresh session too); requests inside the window after an apply
/// coalesce into one trailing apply of the newest size; a request for the
/// current size is skipped outright (a no-op resize clears the screen and
/// a program doesn't repaint on an unchanged size).
#[derive(Debug)]
pub(crate) struct ResizeGate {
    window: Duration,
    pending: Option<(u16, u16)>,
    deadline: Option<Instant>,
    flusher_live: bool,
    last_applied: Option<Instant>,
}

impl ResizeGate {
    pub(crate) fn new(window: Duration) -> ResizeGate {
        ResizeGate { window, pending: None, deadline: None, flusher_live: false, last_applied: None }
    }

    pub(crate) fn request(&mut self, now: Instant, target: (u16, u16), current: (u16, u16)) -> GateDecision {
        if target == current {
            self.pending = None;
            return GateDecision::Skip;
        }
        let in_window = self.flusher_live || self.last_applied.is_some_and(|t| now.saturating_duration_since(t) < self.window);
        if !in_window {
            self.last_applied = Some(now);
            return GateDecision::Apply;
        }
        self.pending = Some(target);
        self.deadline = Some(now.checked_add(self.window).unwrap_or(now));
        let start_flusher = !self.flusher_live;
        self.flusher_live = true;
        GateDecision::Deferred { start_flusher }
    }

    /// An attach-critical apply: never deferred; cancels anything pending.
    pub(crate) fn apply_now(&mut self, now: Instant, target: (u16, u16), current: (u16, u16)) -> bool {
        self.pending = None;
        if target == current {
            return false;
        }
        self.last_applied = Some(now);
        true
    }

    pub(crate) fn flush(&mut self, now: Instant, current: (u16, u16)) -> Flush {
        if let Some(d) = self.deadline.filter(|d| now < *d) {
            return Flush::Wait(d - now);
        }
        self.flusher_live = false;
        match self.pending.take() {
            Some(t) if t != current => {
                self.last_applied = Some(now);
                Flush::Apply(t.0, t.1)
            }
            _ => Flush::Done,
        }
    }
}

#[derive(Default)]
struct Pin {
    dims: Option<(u16, u16)>,
    set_by: Option<String>,
    /// The viewer that owns an ephemeral pin (0: a normal pin, or none).
    ephemeral_owner: u64,
}

// ---------------------------------------------------------------------------
// The session's core (shared by its threads)

/// A request to the driver (never queued behind output).
enum Msg {
    /// Something outside the driver queued OSC 5377 output: flush it.
    #[cfg(feature = "osc-5377")]
    Tick,
    Stop(mpsc::SyncSender<Option<DetachResult>>),
    Checkpoint(mpsc::SyncSender<bool>),
}

/// Output the reader may have queued for the driver: past this, the reader
/// waits (and the host holds the program's output, or the program waits).
pub const INBOX_BYTES: usize = 4 << 20;

#[derive(Default)]
struct InboxSt {
    out: std::collections::VecDeque<OutputEvent>,
    out_bytes: usize,
    ctl: std::collections::VecDeque<Msg>,
    /// The driver ended: nothing more is taken.
    closed: bool,
}

/// What the reader and the session's callers hand the driver: output,
/// bounded, and requests, which always go first.
struct Inbox {
    st: Mutex<InboxSt>,
    cv: Condvar,
}

enum Next {
    Ctl(Msg),
    Out(OutputEvent),
    Timeout,
}

impl Inbox {
    fn new() -> Inbox {
        Inbox { st: Mutex::new(InboxSt::default()), cv: Condvar::new() }
    }

    fn cost(ev: &OutputEvent) -> usize {
        match ev {
            OutputEvent::Data { bytes, .. } => bytes.len(),
            _ => 0,
        }
    }

    /// The reader's event; waits while the driver is behind. False once the
    /// driver ended.
    fn push_output(&self, ev: OutputEvent) -> bool {
        let n = Inbox::cost(&ev);
        let mut g = self.st.lock();
        while !g.closed && g.out_bytes > 0 && g.out_bytes + n > INBOX_BYTES {
            self.cv.wait(&mut g);
        }
        if g.closed {
            return false;
        }
        g.out_bytes += n;
        g.out.push_back(ev);
        drop(g);
        self.cv.notify_all();
        true
    }

    /// A request; false once the driver ended.
    fn push_ctl(&self, msg: Msg) -> bool {
        let mut g = self.st.lock();
        if g.closed {
            return false;
        }
        g.ctl.push_back(msg);
        drop(g);
        self.cv.notify_all();
        true
    }

    /// The next request, else the next output, waiting until `deadline`.
    fn next(&self, deadline: Option<Instant>) -> Next {
        let mut g = self.st.lock();
        loop {
            if let Some(m) = g.ctl.pop_front() {
                return Next::Ctl(m);
            }
            if let Some(ev) = g.out.pop_front() {
                g.out_bytes -= Inbox::cost(&ev);
                drop(g);
                self.cv.notify_all();
                return Next::Out(ev);
            }
            match deadline {
                Some(d) => {
                    if self.cv.wait_until(&mut g, d).timed_out() && g.ctl.is_empty() && g.out.is_empty() {
                        return Next::Timeout;
                    }
                }
                None => self.cv.wait(&mut g),
            }
        }
    }

    fn close(&self) {
        let mut g = self.st.lock();
        g.closed = true;
        g.out.clear();
        g.out_bytes = 0;
        g.ctl.clear();
        drop(g);
        self.cv.notify_all();
    }
}

pub(crate) struct Core {
    pub(crate) id: SessionId,
    pub(crate) pane_id: String,
    backend_name: &'static str,
    /// Lock order: `emit` before `term`, always (an emitter and a viewer's
    /// own snapshot take both).
    pub(crate) emit: Mutex<EmitState>,
    pub(crate) term: Mutex<Term<Listener>>,
    pub(crate) shared: Arc<Shared>,
    pub(crate) emitter: crate::emitter::EmitterShared,
    #[cfg(feature = "osc-5377")]
    pub(crate) osc: Mutex<crate::osc5377::Osc5377Host>,
    control: Arc<dyn PtyControl>,
    pub(crate) clock: SharedClock,
    opts: SessionOptions,
    inbox: Inbox,
    meta: Mutex<serde_json::Value>,
    child_exited: AtomicBool,
    exit_status: Mutex<Option<ExitStatus>>,
    detached: AtomicBool,
    killed: AtomicBool,
    adopted: Option<AdoptedScreen>,
    live: AtomicBool,
    pub(crate) viewer_count: AtomicUsize,
    pub(crate) ever_attached: AtomicBool,
    pin: Mutex<Pin>,
    pub(crate) viewports: Mutex<HashMap<u64, Viewport>>,
    viewport_clock: AtomicU64,
    gate: Mutex<ResizeGate>,
    resizes_applied: AtomicU64,
    pub(crate) resize_generation: AtomicU64,
    before_resize: Mutex<Option<(u64, Vec<String>)>>,
    pub(crate) keep_screen_on_resize: AtomicBool,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

/// A session. Cheap to clone; clones share it. When the last clone is
/// dropped, a session that wasn't detached is killed.
#[derive(Clone)]
pub struct Session {
    handle: Arc<Handle>,
}

struct Handle {
    core: Arc<Core>,
}

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.core.detached.load(Ordering::Acquire) && !self.core.child_exited.load(Ordering::Acquire) {
            if let Err(e) = self.core.kill() {
                log::debug!("session {}: kill on drop: {e}", self.core.id);
            }
        }
    }
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session").field("id", &self.core().id).field("backend", &self.core().backend_name).finish_non_exhaustive()
    }
}

/// How a session's screen starts.
struct Start {
    term: Term<Listener>,
    shadow_at: u64,
    replay: bool,
    restore: Option<(Snapshot, bool)>,
    adopted: Option<AdoptedScreen>,
    #[cfg(feature = "osc-5377")]
    osc_saved: Option<crate::osc5377::Osc5377Saved>,
}

impl Session {
    pub(crate) fn core(&self) -> &Arc<Core> {
        &self.handle.core
    }

    /// Start `spec` as session `id` on `backend`.
    pub fn spawn(id: SessionId, spec: SpawnSpec, backend: Arc<dyn PtyBackend>, opts: SessionOptions) -> Result<Session, Error> {
        let mut spec = spec;
        let size = TermSize::new(spec.cols as usize, spec.rows as usize);
        spec.cols = size.cols as u16;
        spec.rows = size.rows as u16;
        spec.meta = with_state(&spec.meta, &opts.label, opts.label_source, None, None);
        let spawned = backend.spawn(&id, &spec)?;
        let shared = new_shared(&opts);
        let term = new_term(spawned.cols as usize, spawned.rows as usize, Listener { shared: Arc::clone(&shared) });
        let start = Start {
            term,
            shadow_at: 0,
            replay: false,
            restore: None,
            adopted: None,
            #[cfg(feature = "osc-5377")]
            osc_saved: None,
        };
        Session::start(id, backend.name(), spawned.output, spawned.control, spawned.meta, shared, opts, start)
    }

    /// Rebuild session `id`, which `backend` kept running after its last
    /// controller let go (or died). The program is untouched. A saved screen
    /// whose offset the host still has is restored and only the output after
    /// it replayed; one the host's ring has moved past keeps its text and
    /// scrollback ([`Snapshot::past_a_gap`]) with the whole ring replayed
    /// below; with none the ring is replayed. Replayed bytes never answer a
    /// query, ring a bell or write the clipboard. Returns once the replay
    /// reached the live offset (or after [`SessionOptions::replay_wait`]).
    pub fn adopt(id: SessionId, backend: Arc<dyn PtyBackend>, opts: SessionOptions) -> Result<Session, Error> {
        let hosted = backend.list()?.into_iter().find(|h| h.id == id).ok_or_else(|| Error::Backend(format!("the host has no session {id}")))?;
        let (cols, rows) = (hosted.cols.max(1) as usize, hosted.rows.max(1) as usize);
        let saved = match &opts.snapshots {
            Some(store) => match store.load(&id) {
                Ok(Some(bytes)) => Snapshot::decode_checked(&bytes, cols, rows).filter(|s| s.ring_offset <= hosted.end),
                Ok(None) => None,
                Err(e) => {
                    log::debug!("adopt {id}: saved screen unreadable: {e}");
                    None
                }
            },
            None => None,
        };
        let (from, restore, adopted) = match saved {
            Some(s) if s.ring_offset >= hosted.start => (s.ring_offset, Some((s, true)), AdoptedScreen::Restored),
            Some(s) => match s.past_a_gap() {
                Some(g) => (0, Some((g, false)), AdoptedScreen::Scrollback),
                None => (0, None, AdoptedScreen::Replayed),
            },
            None => (0, None, AdoptedScreen::Replayed),
        };
        // The label and pin come back from the host's meta.
        let state = hosted.meta.get(META_KEY).cloned().unwrap_or(serde_json::Value::Null);
        let mut opts = opts;
        if let Some(l) = state.get("label").and_then(|v| v.as_str()) {
            opts.label = l.to_string();
        }
        if let Some(s) = state.get("label_source").and_then(|v| v.as_str()) {
            opts.label_source = LabelSource::parse(s);
        }
        let pin = state.get("pin").filter(|p| !p.is_null()).and_then(|p| {
            let c = p.get("cols")?.as_u64()? as u16;
            let r = p.get("rows")?.as_u64()? as u16;
            (c > 0 && r > 0).then(|| ((c, r), p.get("set_by").and_then(|v| v.as_str()).map(str::to_string)))
        });
        let spawned = backend.attach(&id, from)?;
        let shared = new_shared(&opts);
        shared.replies_muted.store(true, Ordering::SeqCst);
        shared.history_muted.store(true, Ordering::SeqCst);
        let listener = Listener { shared: Arc::clone(&shared) };
        let term = match &restore {
            Some((snap, _)) => {
                let mut t = new_term(snap.cols, snap.rows, listener);
                snap.restore_into(&mut t, cols, rows);
                t
            }
            None => new_term(cols, rows, listener),
        };
        let start = Start {
            term,
            shadow_at: from,
            replay: true,
            restore,
            adopted: Some(adopted),
            #[cfg(feature = "osc-5377")]
            osc_saved: state.get("osc5377").and_then(crate::osc5377::Osc5377Saved::from_json),
        };
        let wait = opts.replay_wait;
        let session = Session::start(id, backend.name(), spawned.output, spawned.control, spawned.meta, shared, opts, start)?;
        if let Some((dims, by)) = pin {
            session.set_pinned(Some(dims), by);
        }
        let t0 = Instant::now();
        while !session.core().live.load(Ordering::Acquire) && t0.elapsed() < wait && !session.core().child_exited.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(session)
    }

    #[allow(clippy::too_many_arguments)]
    fn start(
        id: SessionId,
        backend_name: &'static str,
        output: Box<dyn PtyOutput>,
        control: Arc<dyn PtyControl>,
        meta: serde_json::Value,
        shared: Arc<Shared>,
        opts: SessionOptions,
        start: Start,
    ) -> Result<Session, Error> {
        let core = Arc::new(Core {
            pane_id: opts.pane_id.clone().unwrap_or_else(|| id.to_string()),
            id: id.clone(),
            backend_name,
            emit: Mutex::new(EmitState::default()),
            term: Mutex::new(start.term),
            shared,
            emitter: crate::emitter::EmitterShared::new(0),
            #[cfg(feature = "osc-5377")]
            osc: Mutex::new(crate::osc5377::Osc5377Host::new(opts.osc5377, opts.clock.now(), start.osc_saved)),
            control: Arc::clone(&control),
            clock: Arc::clone(&opts.clock),
            gate: Mutex::new(ResizeGate::new(opts.resize_debounce)),
            opts,
            inbox: Inbox::new(),
            meta: Mutex::new(meta),
            child_exited: AtomicBool::new(false),
            exit_status: Mutex::new(None),
            detached: AtomicBool::new(false),
            killed: AtomicBool::new(false),
            adopted: start.adopted,
            live: AtomicBool::new(!start.replay),
            viewer_count: AtomicUsize::new(0),
            ever_attached: AtomicBool::new(false),
            pin: Mutex::new(Pin::default()),
            viewports: Mutex::new(HashMap::new()),
            viewport_clock: AtomicU64::new(0),
            resizes_applied: AtomicU64::new(0),
            resize_generation: AtomicU64::new(0),
            before_resize: Mutex::new(None),
            keep_screen_on_resize: AtomicBool::new(false),
            threads: Mutex::new(Vec::new()),
        });
        let mut threads = Vec::new();
        // Reader: the backend's output, handed to the driver (it waits when
        // the driver is behind, so a flood backs up into the host).
        let rcore = Arc::clone(&core);
        let mut output = output;
        threads.push(spawn_thread(format!("kt-read {id}"), move || loop {
            let ev = match output.next() {
                Ok(ev) => ev,
                Err(e) => OutputEvent::HostLost(e.to_string()),
            };
            let last = matches!(ev, OutputEvent::Exited(_) | OutputEvent::HostLost(_));
            if !rcore.inbox.push_output(ev) || last {
                return;
            }
        })?);
        // Writer: queued input to the PTY.
        let wcore = Arc::clone(&core);
        threads.push(spawn_thread(format!("kt-write {id}"), move || {
            while let Some(bytes) = wcore.shared.input.pop() {
                let n = bytes.len();
                if let Err(e) = wcore.control.write(&bytes) {
                    log::debug!("session {}: input not written: {e}", wcore.id);
                }
                wcore.shared.input.release(n);
            }
        })?);
        // Driver: the screen.
        let dcore = Arc::clone(&core);
        let mut driver = Driver::new(dcore, start.shadow_at, start.replay, start.restore);
        threads.push(spawn_thread(format!("kt-drive {id}"), move || driver.run())?);
        *core.threads.lock() = threads;
        if let Some(h) = &core.opts.hooks {
            h.on_spawned(&core.id, control.pid());
        }
        Ok(Session { handle: Arc::new(Handle { core }) })
    }

    // -- lifecycle ----------------------------------------------------------

    /// Let go of the session without ending its program: stop reading, save
    /// the screen (with a snapshot store) at the first byte it has not
    /// fully seen, and hand the PTY back to its host. Afterwards
    /// [`Session::kill`] and dropping the session leave the program alone.
    /// For a backend that doesn't host its PTYs the program can't outlive
    /// this process anyway.
    pub fn detach(&self) -> Result<DetachResult, Error> {
        let core = self.core();
        if core.detached.swap(true, Ordering::AcqRel) {
            return Err(Error::Closed);
        }
        let Some(report) = core.ask_driver(Msg::Stop, Duration::from_secs(10)).flatten() else {
            // The driver ended first (the program exited): nothing to let go.
            core.detached.store(false, Ordering::Release);
            return Err(Error::Closed);
        };
        let mut saved = false;
        if let Some(store) = &core.opts.snapshots {
            let snap = Snapshot::capture(&*core.term.lock(), report.safe_offset);
            match snap.encode().map_err(Error::Io).and_then(|b| store.save(&core.id, &b)) {
                Ok(()) => saved = true,
                Err(e) => log::debug!("detach {}: screen not saved: {e}", core.id),
            }
        }
        core.sync_meta();
        core.control.release();
        core.shared.input.close();
        // The emitter sends its last frame and stops.
        core.shared.wake();
        core.shared.events.send(SessionEvent::Detached);
        core.shared.events.close();
        core.shared.clipboard.close();
        Ok(DetachResult { saved, ..report })
    }

    /// End the program: a hangup to its process group, a kill after the
    /// grace ([`SessionOptions::kill_grace`]). Idempotent. A detached
    /// session is left alone.
    pub fn kill(&self) -> Result<(), Error> {
        self.core().kill()
    }

    /// Save the screen now (outside a synchronized update and an adoption
    /// replay). Returns whether it was saved. Needs a snapshot store.
    pub fn checkpoint_now(&self) -> bool {
        self.core().ask_driver(Msg::Checkpoint, Duration::from_secs(10)).unwrap_or(false)
    }

    // -- observation ----------------------------------------------------------

    /// Subscribe to the session's events. Never counts as a viewer.
    pub fn subscribe_events(&self) -> EventSubscription {
        EventSubscription { inner: self.core().shared.events.subscribe() }
    }

    /// Viewers attached now.
    pub fn viewer_count(&self) -> usize {
        self.core().viewer_count.load(Ordering::Acquire)
    }

    /// Whether any viewer ever attached.
    pub fn ever_attached(&self) -> bool {
        self.core().ever_attached.load(Ordering::Acquire)
    }

    // -- input and size -----------------------------------------------------

    /// Queue `bytes` for the program. Never blocks: refused whole when the
    /// queue is over its budget (the program isn't reading) or the session
    /// ended.
    pub fn try_write(&self, bytes: &[u8]) -> Result<(), WriteRefused> {
        self.core().shared.input.push(bytes.to_vec())
    }

    /// [`Session::try_write`] as an [`Error`].
    pub fn write(&self, bytes: &[u8]) -> Result<(), Error> {
        self.try_write(bytes).map_err(|e| match e {
            WriteRefused::Closed => Error::Closed,
            other => Error::Io(std::io::Error::new(std::io::ErrorKind::WouldBlock, other.to_string())),
        })
    }

    /// Input bytes queued now (plus per-write overhead).
    pub fn queued_input(&self) -> usize {
        self.core().shared.input.used()
    }

    /// Resize, debounced: an isolated request applies at once; a burst
    /// inside [`SessionOptions::resize_debounce`] coalesces into one
    /// trailing apply of the newest size. Clamped to the pin, if any.
    pub fn request_resize(&self, cols: u16, rows: u16) {
        Core::request_resize(self.core(), cols, rows);
    }

    /// Resize now (an attach or a first fit that must not wait). Clamped to
    /// the pin. Returns the size after.
    pub fn apply_resize_now(&self, cols: u16, rows: u16) -> (u16, u16) {
        self.core().apply_resize_now(cols, rows)
    }

    /// Keep (true) or clear (false, the default) the visible screen when the
    /// size really changes. A program that prints inline and can't repaint
    /// its history wants it kept; a full-screen program repaints anyway.
    pub fn set_keep_screen_on_resize(&self, keep: bool) {
        let _t = self.core().term.lock();
        self.core().keep_screen_on_resize.store(keep, Ordering::Release);
    }

    /// See [`Session::set_keep_screen_on_resize`].
    pub fn keeps_screen_on_resize(&self) -> bool {
        self.core().keep_screen_on_resize.load(Ordering::Acquire)
    }

    /// Pin the PTY to a size (`Some`), so no viewer moves it, or unpin
    /// (`None`), which restores the active viewer's size (else the most
    /// recently seen viewer's).
    pub fn set_pinned(&self, dims: Option<(u16, u16)>, set_by: Option<String>) {
        Core::set_pinned(self.core(), dims, set_by, 0);
    }

    /// The pin.
    pub fn pinned(&self) -> Option<(u16, u16)> {
        self.core().pin.lock().dims
    }

    /// Who set the pin.
    pub fn pinned_set_by(&self) -> Option<String> {
        self.core().pin.lock().set_by.clone()
    }

    /// How many resizes were really applied (skipped and coalesced ones
    /// don't count).
    pub fn resizes_applied(&self) -> u64 {
        self.core().resizes_applied.load(Ordering::Relaxed)
    }

    /// The screen size.
    pub fn dims(&self) -> (u16, u16) {
        self.core().dims()
    }

    // -- label ----------------------------------------------------------------

    /// Set the label; `locked` keeps the program's titles from changing it.
    pub fn set_label(&self, label: String, locked: bool) {
        let core = self.core();
        {
            let mut g = core.shared.label.lock();
            g.0 = label.clone();
            if locked {
                g.1 = LabelSource::Locked;
            }
        }
        core.shared.events.send(SessionEvent::LabelChanged(label));
        core.sync_meta();
    }

    /// The label and where it came from.
    pub fn label(&self) -> (String, LabelSource) {
        self.core().shared.label.lock().clone()
    }

    // -- the screen -----------------------------------------------------------

    /// A full grid snapshot (what a viewer's first frame carries).
    pub fn snapshot(&self) -> TermGridSnapshot {
        let core = self.core();
        let emit = core.emit.lock();
        let term = core.term.lock();
        snapshot_term(&core.pane_id, &*term, emit.version)
    }

    /// The visible rows as plain text, each trimmed.
    pub fn visible_text_rows(&self) -> Vec<String> {
        visible_rows_of(&*self.core().term.lock()).into_iter().map(|r| r.text.trim_end().to_string()).collect()
    }

    /// The visible rows with their soft-wrap flags.
    pub fn visible_rows(&self) -> Vec<VisibleRow> {
        visible_rows_of(&*self.core().term.lock())
    }

    /// Up to `history` scrollback rows, then the visible rows, with OSC 8
    /// links.
    pub fn scan_rows(&self, history: usize) -> Vec<ScanRow> {
        scan_rows_of(&*self.core().term.lock(), history)
    }

    /// The screen as it was just before the last real resize cleared it,
    /// while nothing has resized it since (a program may not have repainted
    /// yet).
    pub fn screen_before_resize(&self) -> Option<Vec<String>> {
        let core = self.core();
        let now = core.resize_generation.load(Ordering::Acquire);
        core.before_resize.lock().as_ref().filter(|(g, _)| *g == now).map(|(_, r)| r.clone())
    }

    /// The program has bracketed paste on.
    pub fn bracketed_paste_active(&self) -> bool {
        self.core().term.lock().mode().contains(TermMode::BRACKETED_PASTE)
    }

    // -- process and metadata ------------------------------------------------

    /// The session's id.
    pub fn id(&self) -> &SessionId {
        &self.core().id
    }

    /// The program's pid, if known.
    pub fn child_pid(&self) -> Option<i32> {
        self.core().control.pid()
    }

    /// The program hasn't exited (as far as its output says).
    pub fn is_child_alive(&self) -> bool {
        !self.core().child_exited.load(Ordering::Acquire)
    }

    /// How it exited, once it has.
    pub fn exit_status(&self) -> Option<ExitStatus> {
        *self.core().exit_status.lock()
    }

    /// [`Session::detach`] ran.
    pub fn is_detached(&self) -> bool {
        self.core().detached.load(Ordering::Acquire)
    }

    /// The session was adopted ([`Session::adopt`]), not spawned.
    pub fn is_adopted(&self) -> bool {
        self.core().adopted.is_some()
    }

    /// How an adopted session's screen was rebuilt.
    pub fn adopted_screen(&self) -> Option<AdoptedScreen> {
        self.core().adopted
    }

    /// An adopted session's replay reached the live offset (always true
    /// for a spawned one).
    pub fn is_live(&self) -> bool {
        self.core().live.load(Ordering::Acquire)
    }

    /// The backend's name.
    pub fn backend_name(&self) -> &'static str {
        self.core().backend_name
    }

    /// The meta the backend keeps with the session (the session's own
    /// state is under [`META_KEY`]).
    pub fn metadata(&self) -> serde_json::Value {
        self.core().meta.lock().clone()
    }

    /// Grant OSC 5377 reader consent: the program is one the embedder knows
    /// speaks the protocol (it started it). Until then the session answers
    /// nothing. After an adoption this also restores the previous
    /// controller's grant and sends the pending `attached`.
    #[cfg(feature = "osc-5377")]
    pub fn grant_osc5377_consent(&self) {
        let core = self.core();
        {
            let mut e = core.osc.lock();
            let now = e.now_ms(core.clock.now());
            e.grant(now);
        }
        core.poke();
    }

    /// End OSC 5377 consent (the reader may have changed): the subscription
    /// and every queued notice go.
    #[cfg(feature = "osc-5377")]
    pub fn revoke_osc5377_consent(&self) {
        self.core().osc.lock().revoke();
        self.core().sync_meta();
    }

    /// The session's OSC 5377 state.
    #[cfg(feature = "osc-5377")]
    pub fn osc5377_state(&self) -> crate::osc5377::Osc5377State {
        self.core().osc.lock().state()
    }

    /// Replace the embedder's part of the meta (the session's own key is
    /// kept) and send it to the backend.
    pub fn set_metadata(&self, meta: serde_json::Value) {
        *self.core().meta.lock() = meta;
        self.core().sync_meta();
    }
}

fn spawn_thread(name: String, f: impl FnOnce() + Send + 'static) -> Result<JoinHandle<()>, Error> {
    std::thread::Builder::new().name(name).spawn(f).map_err(Error::Io)
}

fn new_shared(opts: &SessionOptions) -> Arc<Shared> {
    Arc::new(Shared {
        events: Hub::new(EVENT_CAPACITY),
        clipboard: Hub::new(16),
        input: InputQueue::new(opts.input_budget),
        replies_muted: AtomicBool::new(false),
        history_muted: AtomicBool::new(false),
        active: AtomicU64::new(0),
        label: Mutex::new((opts.label.clone(), opts.label_source)),
        dirty: Mutex::new(0),
        dirty_cv: Condvar::new(),
    })
}

/// `meta` with the session's own state under [`META_KEY`]. A meta that
/// isn't a JSON object is replaced by one holding only the state.
fn with_state(
    meta: &serde_json::Value,
    label: &str,
    source: LabelSource,
    pin: Option<(&(u16, u16), Option<&String>)>,
    osc: Option<serde_json::Value>,
) -> serde_json::Value {
    let mut m = match meta {
        serde_json::Value::Object(o) => o.clone(),
        _ => serde_json::Map::new(),
    };
    let pin = match pin {
        Some(((c, r), by)) => serde_json::json!({"cols": c, "rows": r, "set_by": by}),
        None => serde_json::Value::Null,
    };
    let mut state = serde_json::json!({"label": label, "label_source": source.as_str(), "pin": pin});
    if let Some(osc) = osc {
        state["osc5377"] = osc;
    }
    m.insert(META_KEY.into(), state);
    serde_json::Value::Object(m)
}

impl Core {
    fn ask_driver<T>(&self, make: impl FnOnce(mpsc::SyncSender<T>) -> Msg, timeout: Duration) -> Option<T> {
        let (tx, rx) = mpsc::sync_channel(1);
        if !self.inbox.push_ctl(make(tx)) {
            return None;
        }
        rx.recv_timeout(timeout).ok()
    }

    /// Wake the driver to flush queued OSC 5377 output.
    #[cfg(feature = "osc-5377")]
    pub(crate) fn poke(&self) {
        let _ = self.inbox.push_ctl(Msg::Tick);
    }

    /// The viewers or the active claim changed (OSC 5377 presence).
    #[cfg(feature = "osc-5377")]
    pub(crate) fn note_presence(&self, reason: osc_5377::PresenceReason) {
        {
            // Read under the engine's lock: two changes racing each other
            // report in the order they took it, the last one last.
            let mut e = self.osc.lock();
            let viewers = self.viewer_count.load(Ordering::Acquire) as u32;
            let active = self.shared.active.load(Ordering::Acquire) != 0;
            e.presence(viewers, active, reason);
        }
        self.poke();
    }

    /// A viewer asked to be brought back in step (OSC 5377 repaint).
    #[cfg(feature = "osc-5377")]
    pub(crate) fn note_repaint(&self, reason: osc_5377::RepaintReason) {
        self.osc.lock().repaint(reason);
        self.poke();
    }

    /// The session ended for this controller (exited, or detached).
    pub(crate) fn ended(&self) -> bool {
        self.child_exited.load(Ordering::Acquire) || self.detached.load(Ordering::Acquire)
    }

    fn kill(&self) -> Result<(), Error> {
        if self.detached.load(Ordering::Acquire) || self.killed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        if self.child_exited.load(Ordering::Acquire) {
            return Ok(());
        }
        self.control.kill(self.opts.kill_grace)
    }

    pub(crate) fn dims(&self) -> (u16, u16) {
        let t = self.term.lock();
        (t.columns() as u16, t.screen_lines() as u16)
    }

    fn sync_meta(&self) {
        let (label, source) = self.shared.label.lock().clone();
        let pin = {
            let p = self.pin.lock();
            // An ephemeral pin's owner can't outlive this controller: never
            // kept.
            if p.ephemeral_owner == 0 {
                p.dims.map(|d| (d, p.set_by.clone()))
            } else {
                None
            }
        };
        let mut meta = self.meta.lock();
        #[cfg(feature = "osc-5377")]
        let osc = Some(self.osc.lock().saved().to_json());
        #[cfg(not(feature = "osc-5377"))]
        let osc = None;
        *meta = with_state(&meta, &label, source, pin.as_ref().map(|(d, by)| (d, by.as_ref())), osc);
        self.control.update_meta(&meta);
    }

    /// The size a request becomes: the pin if any, then within
    /// 1..=[`crate::screen::MAX_COLS`] by 1..=[`crate::screen::MAX_ROWS`].
    fn clamp(&self, cols: u16, rows: u16) -> (u16, u16) {
        let (c, r) = self.pin.lock().dims.unwrap_or((cols, rows));
        let t = TermSize::new(c as usize, r as usize);
        (t.cols as u16, t.rows as u16)
    }

    /// Resize the PTY and the screen now (pin-clamped). On a real change the
    /// visible screen is cleared first (unless kept): the program repaints
    /// at its new size, and stale content above it would stay otherwise.
    pub(crate) fn resize(&self, cols: u16, rows: u16) {
        use alacritty_terminal::vte::ansi::{ClearMode, Handler};
        let (cols, rows) = self.clamp(cols, rows);
        let mut term = self.term.lock();
        // Ended (a detach is saving this screen): leave it as it is.
        if self.ended() {
            return;
        }
        let changed = term.columns() as u16 != cols || term.screen_lines() as u16 != rows;
        if !changed {
            // The same size: no SIGWINCH (a program doesn't repaint for it).
            return;
        }
        self.resizes_applied.fetch_add(1, Ordering::Relaxed);
        // Announced inside the Term lock, before the clear: an emitter
        // reading the generation under this lock sees the old screen with
        // the old generation or the cleared one with the new.
        let generation = self.resize_generation.fetch_add(1, Ordering::AcqRel) + 1;
        let shown: Vec<String> = visible_rows_of(&*term).into_iter().map(|r| r.text.trim_end().to_string()).collect();
        {
            let mut before = self.before_resize.lock();
            if shown.iter().any(|r| !r.trim().is_empty()) {
                *before = Some((generation, shown));
            } else if let Some((g, _)) = before.as_mut() {
                *g = generation;
            }
        }
        if !self.keep_screen_on_resize.load(Ordering::Acquire) {
            term.goto(0, 0);
            term.clear_screen(ClearMode::Below);
        }
        term.resize(TermSize::new(cols as usize, rows as usize));
        drop(term);
        if let Err(e) = self.control.resize(cols, rows) {
            log::debug!("session {}: resize: {e}", self.id);
        }
        self.shared.events.send(SessionEvent::Resized { cols, rows });
        self.shared.wake();
    }

    pub(crate) fn request_resize(core: &Arc<Core>, cols: u16, rows: u16) {
        if core.ended() {
            return;
        }
        let target = core.clamp(cols, rows);
        let mut gate = core.gate.lock();
        match gate.request(core.clock.now(), target, core.dims()) {
            GateDecision::Skip => {}
            GateDecision::Apply => {
                core.resize(target.0, target.1);
            }
            GateDecision::Deferred { start_flusher } => {
                if start_flusher {
                    let weak: Weak<Core> = Arc::downgrade(core);
                    let spawned = std::thread::Builder::new().name("kt-resize".into()).spawn(move || loop {
                        let wait = {
                            let Some(c) = weak.upgrade() else { return };
                            if c.ended() {
                                return;
                            }
                            let mut gate = c.gate.lock();
                            match gate.flush(c.clock.now(), c.dims()) {
                                Flush::Wait(d) => d,
                                Flush::Apply(cols, rows) => {
                                    c.resize(cols, rows);
                                    return;
                                }
                                Flush::Done => return,
                            }
                        };
                        std::thread::sleep(wait.max(Duration::from_millis(1)));
                    });
                    if spawned.is_err() {
                        // No thread: apply the newest size now instead.
                        let now = core.clock.now();
                        gate.flusher_live = false;
                        if let Some((c, r)) = gate.pending.take() {
                            if gate.apply_now(now, (c, r), core.dims()) {
                                core.resize(c, r);
                            }
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn apply_resize_now(&self, cols: u16, rows: u16) -> (u16, u16) {
        if self.ended() {
            return self.dims();
        }
        let target = self.clamp(cols, rows);
        let mut gate = self.gate.lock();
        if gate.apply_now(self.clock.now(), target, self.dims()) {
            self.resize(target.0, target.1);
        }
        self.dims()
    }

    /// Record (or refresh) a viewer's declared viewport; `eligible`: it
    /// may claim now.
    pub(crate) fn note_viewport(&self, viewer: u64, cols: u16, rows: u16, eligible: bool) {
        let stamp = self.viewport_clock.fetch_add(1, Ordering::Relaxed) + 1;
        self.viewports.lock().insert(viewer, Viewport { cols, rows, eligible, last_seen: stamp });
    }

    /// A viewer's claim eligibility changed (its mode).
    pub(crate) fn set_viewport_eligible(&self, viewer: u64, eligible: bool) {
        if let Some(vp) = self.viewports.lock().get_mut(&viewer) {
            vp.eligible = eligible;
        }
    }

    /// A viewer left: forget its viewport, clear an ephemeral pin it owned,
    /// and when it held the active claim promote the most recent survivor
    /// with known dims and resize to theirs (else release the claim).
    pub(crate) fn detach_viewer(core: &Arc<Core>, viewer: u64) {
        let successor = {
            let mut reg = core.viewports.lock();
            reg.remove(&viewer);
            elect_on_detach(&reg, viewer, core.shared.active.load(Ordering::Acquire))
        };
        // Its ephemeral pin goes, checked and cleared under one lock (a
        // plain pin set meanwhile is left alone).
        let owned = {
            let mut p = core.pin.lock();
            let owned = p.ephemeral_owner == viewer && viewer != 0;
            if owned {
                *p = Pin::default();
            }
            owned
        };
        if owned {
            Core::after_unpin(core);
        }
        match successor {
            Some((id, vp)) => {
                if core.shared.active.compare_exchange(viewer, id, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                    Core::request_resize(core, vp.cols, vp.rows);
                }
            }
            None => {
                let _ = core.shared.active.compare_exchange(viewer, 0, Ordering::AcqRel, Ordering::Acquire);
            }
        }
    }

    /// Pin or unpin. `ephemeral_owner` != 0: the pin belongs to that viewer
    /// and goes when it leaves. Any plain pin or unpin replaces an
    /// ephemeral one. Re-pinning to the current pin refreshes who set it
    /// only (no event).
    pub(crate) fn set_pinned(core: &Arc<Core>, dims: Option<(u16, u16)>, set_by: Option<String>, ephemeral_owner: u64) {
        match dims {
            Some((c, r)) => {
                let t = TermSize::new(c as usize, r as usize);
                let dims = (t.cols as u16, t.rows as u16);
                let same = {
                    let mut p = core.pin.lock();
                    let same = p.dims == Some(dims);
                    p.dims = Some(dims);
                    p.set_by = set_by;
                    p.ephemeral_owner = ephemeral_owner;
                    same
                };
                if !same {
                    core.shared.events.send(SessionEvent::PinChanged(Some(dims)));
                }
                Core::request_resize(core, dims.0, dims.1);
            }
            None => {
                *core.pin.lock() = Pin::default();
                Core::after_unpin(core);
                return;
            }
        }
        core.sync_meta();
    }

    /// The pin went: say so, and restore the active claimer's size, else
    /// the most recently seen claimer's.
    fn after_unpin(core: &Arc<Core>) {
        core.shared.events.send(SessionEvent::PinChanged(None));
        let restore = {
            let reg = core.viewports.lock();
            let active = core.shared.active.load(Ordering::Acquire);
            let usable = |vp: &&Viewport| vp.eligible && vp.cols > 0 && vp.rows > 0;
            reg.get(&active)
                .filter(usable)
                .map(|vp| (vp.cols, vp.rows))
                .or_else(|| reg.iter().filter(|(_, vp)| usable(vp)).max_by_key(|(id, vp)| (vp.last_seen, **id)).map(|(_, vp)| (vp.cols, vp.rows)))
        };
        if let Some((c, r)) = restore {
            Core::request_resize(core, c, r);
        }
        core.sync_meta();
    }
}

// ---------------------------------------------------------------------------
// The driver

struct Driver {
    core: Arc<Core>,
    parser: Processor,
    shadow: Shadow,
    feeder: SafeFeeder,
    /// An adoption replay until the output goes live.
    replay: bool,
    /// The restore (and whether it was exact): an exact one that turns out
    /// to sit before a gap is redone as `past_a_gap`.
    restore: Option<(Snapshot, bool)>,
    seen_data: bool,
    /// After the replay went live: its live offset, until nothing begun
    /// below it can still take effect.
    history: Option<u64>,
    ckpt_at: Instant,
    ckpt_pos: u64,
    ckpt_writer: Option<JoinHandle<()>>,
    /// The restore was exact (an adoption that lost nothing so far).
    exact: bool,
    /// A gap came during the adoption replay.
    replay_gapped: bool,
}

/// Can a byte from below `until` still take effect? While a sequence that
/// began there is unfinished, or a synchronized update that began there is
/// still buffered.
fn history_pending(shadow: &Shadow, sync_active: bool, until: u64) -> bool {
    shadow.partial_start() < until || (sync_active && shadow.sync_start().is_some_and(|s| s < until))
}

impl Driver {
    fn new(core: Arc<Core>, at: u64, replay: bool, restore: Option<(Snapshot, bool)>) -> Driver {
        let limits = core.opts.osc_limits;
        let exact = matches!(restore, Some((_, true)));
        Driver {
            core,
            parser: Processor::new(),
            shadow: Shadow::at(at),
            feeder: SafeFeeder::new(limits),
            replay,
            restore,
            seen_data: false,
            history: None,
            ckpt_at: Instant::now(),
            ckpt_pos: at,
            ckpt_writer: None,
            exact,
            replay_gapped: false,
        }
    }

    fn sync_active(&self) -> bool {
        self.parser.sync_timeout().sync_timeout().is_some()
    }

    fn run(&mut self) {
        loop {
            // Nothing goes to the program while bytes it already had are
            // replayed.
            #[cfg(feature = "osc-5377")]
            if !self.replay {
                self.osc_flush();
            }
            let mut deadline = self.parser.sync_timeout().sync_timeout();
            if self.core.opts.snapshots.is_some() && self.shadow.pos() != self.ckpt_pos && !self.replay {
                let due = self.ckpt_at.checked_add(self.core.opts.checkpoint_every).unwrap_or_else(|| self.ckpt_at + Duration::from_secs(365 * 86_400));
                deadline = Some(deadline.map_or(due, |d| d.min(due)));
            }
            #[cfg(feature = "osc-5377")]
            if let Some(d) = self.osc_deadline().filter(|_| !self.replay) {
                deadline = Some(deadline.map_or(d, |x| x.min(d)));
            }
            match self.core.inbox.next(deadline) {
                Next::Out(ev) => {
                    if let Some(status) = self.output(ev) {
                        self.finish_exit(status.0, status.1);
                        return;
                    }
                }
                Next::Ctl(Msg::Stop(reply)) => {
                    let r = self.finish_stop();
                    let _ = reply.send(Some(r));
                    return;
                }
                Next::Ctl(Msg::Checkpoint(reply)) => {
                    let _ = reply.send(self.checkpoint(true));
                }
                #[cfg(feature = "osc-5377")]
                Next::Ctl(Msg::Tick) => {}
                Next::Timeout => {
                    if self.parser.sync_timeout().sync_timeout().is_some_and(|d| d <= Instant::now()) {
                        {
                            let mut t = self.core.term.lock();
                            self.parser.stop_sync(&mut *t);
                        }
                        self.maybe_history_done();
                        self.core.shared.wake();
                    }
                    self.checkpoint(false);
                }
            }
        }
    }

    /// Bytes were lost before `at`: every parser and scanner state from
    /// before them is void (a sequence cut by the gap never completes). A
    /// synchronized update in progress is applied first.
    fn restart_at(&mut self, at: u64) {
        {
            let mut t = self.core.term.lock();
            self.parser.stop_sync(&mut *t);
        }
        self.parser = Processor::new();
        self.shadow = Shadow::at(at);
        self.feeder = SafeFeeder::new(self.core.opts.osc_limits);
    }

    /// One output event. `Some` ends the session.
    fn output(&mut self, ev: OutputEvent) -> Option<(ExitStatus, Option<String>)> {
        match ev {
            OutputEvent::Gap { wanted, first } => {
                self.gap(wanted, first);
                None
            }
            OutputEvent::Data { offset, bytes } => {
                let pos = self.shadow.pos();
                let bytes = if offset < pos {
                    // Overlap after a re-attach from earlier: skip what was fed.
                    let skip = (pos - offset) as usize;
                    if skip >= bytes.len() {
                        return None;
                    }
                    bytes[skip..].to_vec()
                } else {
                    if offset > pos {
                        // Bytes went missing without a gap event: the same
                        // (before the first data counts as seen, so the
                        // saved screen is kept).
                        self.gap(pos, offset);
                    }
                    bytes
                };
                self.seen_data = true;
                self.feed(&bytes);
                None
            }
            OutputEvent::Live { .. } => {
                self.go_live();
                None
            }
            OutputEvent::Exited(st) => Some((st, None)),
            OutputEvent::HostLost(why) => Some((ExitStatus::signal(1), Some(why))),
        }
    }

    /// Bytes from `wanted` up to `first` are gone.
    fn gap(&mut self, wanted: u64, first: u64) {
        for t in &self.core.opts.taps {
            t.on_gap(wanted, first);
        }
        if self.replay {
            self.replay_gapped = true;
        } else {
            for t in &self.core.opts.taps {
                t.on_reattach(true, first);
            }
        }
        #[cfg(feature = "osc-5377")]
        {
            let (cols, rows) = self.core.dims();
            let mut e = self.core.osc.lock();
            let _ = e.gap();
            if !self.replay {
                e.attached(osc_5377::AttachEvent::Reconnect, osc_5377::Loss::Gap, cols, rows);
            }
        }
        if self.replay && !self.seen_data {
            // The ring moved past the saved screen between the list and the
            // attach: keep what the saved screen showed.
            if let Some((snap, true)) = self.restore.take() {
                self.rebuild_past_gap(&snap);
            }
        }
        self.exact = false;
        self.restart_at(first);
    }

    fn rebuild_past_gap(&mut self, snap: &Snapshot) {
        let mut t = self.core.term.lock();
        let (cols, rows) = (t.columns(), t.screen_lines());
        let listener = Listener { shared: Arc::clone(&self.core.shared) };
        let mut fresh = new_term(cols, rows, listener.clone());
        if let Some(g) = snap.past_a_gap() {
            let mut at = new_term(g.cols, g.rows, listener);
            g.restore_into(&mut at, cols, rows);
            fresh = at;
        }
        *t = fresh;
    }

    fn feed(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let live = !self.replay;
        for t in &self.core.opts.taps {
            t.on_bytes(self.shadow.pos(), bytes, live);
        }
        #[cfg(feature = "osc-5377")]
        {
            let now_ms = {
                let e = self.core.osc.lock();
                e.now_ms(self.core.clock.now())
            };
            let replies = self.core.osc.lock().feed(bytes, live, now_ms);
            for r in replies {
                let _ = self.core.shared.input.push(r);
            }
        }
        {
            let mut t = self.core.term.lock();
            self.feeder.advance(&mut self.parser, &mut *t, bytes);
        }
        self.shadow.feed(bytes);
        self.maybe_history_done();
        // A redraw unless everything went into a synchronized update.
        if self.parser.sync_bytes_count() < bytes.len() {
            self.core.shared.wake();
        }
    }

    fn go_live(&mut self) {
        if !self.replay {
            return;
        }
        self.replay = false;
        self.restore = None;
        self.core.shared.replies_muted.store(false, Ordering::SeqCst);
        for t in &self.core.opts.taps {
            t.on_reattach(self.replay_gapped, self.shadow.pos());
        }
        #[cfg(feature = "osc-5377")]
        {
            let (cols, rows) = self.core.dims();
            let loss = if self.exact && !self.replay_gapped { osc_5377::Loss::None } else { osc_5377::Loss::Gap };
            self.core.osc.lock().attached(osc_5377::AttachEvent::Adopt, loss, cols, rows);
        }
        self.history = Some(self.shadow.pos());
        self.core.live.store(true, Ordering::Release);
        self.ckpt_pos = self.shadow.pos();
        self.maybe_history_done();
    }

    /// The session ends while an adoption replay runs: no taps' re-attach,
    /// no `attached`, no new gen; just nothing replayed any more.
    fn end_replay(&mut self) {
        self.replay = false;
        self.restore = None;
        self.history = None;
    }

    fn maybe_history_done(&mut self) {
        let Some(until) = self.history else { return };
        if history_pending(&self.shadow, self.sync_active(), until) {
            return;
        }
        self.history = None;
        self.core.shared.history_muted.store(false, Ordering::SeqCst);
    }

    /// Save the screen when due (or `force`d): outside a synchronized
    /// update and an adoption replay, one writer at a time. The grid is
    /// captured under the Term lock; encoding and the write run on another
    /// thread.
    fn checkpoint(&mut self, force: bool) -> bool {
        let Some(store) = self.core.opts.snapshots.clone() else { return false };
        let due = force || (self.shadow.pos() != self.ckpt_pos && self.ckpt_at.elapsed() >= self.core.opts.checkpoint_every);
        if !due || self.replay || self.sync_active() || self.ckpt_writer.as_ref().is_some_and(|h| !h.is_finished()) {
            return false;
        }
        let snap = Snapshot::capture(&*self.core.term.lock(), self.shadow.partial_start());
        self.ckpt_at = Instant::now();
        self.ckpt_pos = self.shadow.pos();
        let id = self.core.id.clone();
        let write = move || match snap.encode().map_err(Error::Io).and_then(|b| store.save(&id, &b)) {
            Ok(()) => {}
            Err(e) => log::debug!("session {id}: checkpoint not saved: {e}"),
        };
        if force {
            write();
            return true;
        }
        self.ckpt_writer = std::thread::Builder::new().name("kt-ckpt".into()).spawn(write).ok();
        true
    }

    fn join_checkpoint(&mut self) {
        if let Some(h) = self.ckpt_writer.take() {
            let _ = h.join();
        }
    }

    fn close_taps(&self) {
        for t in &self.core.opts.taps {
            t.on_close();
        }
    }

    /// Write what OSC 5377 may send now; keep `gen` when it moved.
    #[cfg(feature = "osc-5377")]
    fn osc_flush(&mut self) {
        let (out, dirty) = {
            let mut e = self.core.osc.lock();
            let now = e.now_ms(self.core.clock.now());
            (e.pop(now), e.take_dirty())
        };
        // What a crash must not repeat (a gen) is kept before the program
        // can hear it.
        if dirty {
            self.core.sync_meta();
        }
        for b in out {
            let _ = self.core.shared.input.push(b);
        }
    }

    /// When OSC 5377 next has something to send (on the real clock).
    #[cfg(feature = "osc-5377")]
    fn osc_deadline(&self) -> Option<Instant> {
        let e = self.core.osc.lock();
        let clock_now = self.core.clock.now();
        let now = e.now_ms(clock_now);
        let at = e.next_ready(now)?;
        Instant::now().checked_add(std::time::Duration::from_millis(at.saturating_sub(now)))
    }

    fn finish_stop(&mut self) -> DetachResult {
        // The detach saves the screen next; an older checkpoint must not land
        // after it.
        self.join_checkpoint();
        self.close_taps();
        self.end_replay();
        {
            let mut t = self.core.term.lock();
            self.parser.stop_sync(&mut *t);
        }
        self.core.inbox.close();
        DetachResult { safe_offset: self.shadow.partial_start(), reader_pos: self.shadow.pos(), saved: false }
    }

    fn finish_exit(&mut self, status: ExitStatus, host_lost: Option<String>) {
        let core = Arc::clone(&self.core);
        self.close_taps();
        self.end_replay();
        {
            let mut t = core.term.lock();
            self.parser.stop_sync(&mut *t);
            t.exit();
        }
        core.inbox.close();
        core.child_exited.store(true, Ordering::Release);
        *core.exit_status.lock() = Some(status);
        core.shared.input.close();
        if let Some(why) = &host_lost {
            core.shared.events.send(SessionEvent::HostLost(why.clone()));
            if let Some(h) = &core.opts.hooks {
                h.on_host_lost(&core.id, why);
            }
        }
        core.shared.wake();
        core.shared.events.send(SessionEvent::Exited(status));
        // The session ended: its saved screen goes, after any checkpoint in
        // flight so none can re-create it. A lost host may still run the
        // program: keep the screen then.
        self.join_checkpoint();
        if host_lost.is_none() {
            if let Some(store) = &core.opts.snapshots {
                if let Err(e) = store.remove(&core.id) {
                    log::debug!("session {}: saved screen not removed: {e}", core.id);
                }
            }
        }
        if let Some(h) = &core.opts.hooks {
            h.on_exited(&core.id, status);
        }
        core.shared.events.close();
        core.shared.clipboard.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn election_picks_the_most_recent_survivor_with_dims() {
        let mut reg = HashMap::new();
        reg.insert(1, Viewport { cols: 120, rows: 40, eligible: true, last_seen: 5 });
        reg.insert(2, Viewport { cols: 80, rows: 24, eligible: true, last_seen: 7 });
        reg.insert(3, Viewport { cols: 0, rows: 0, eligible: true, last_seen: 9 });
        assert_eq!(elect_on_detach(&reg, 1, 1), Some((2, reg[&2])), "3 has no dims");
        assert_eq!(elect_on_detach(&reg, 1, 2), None, "the departing viewer wasn't active");
        reg.insert(4, Viewport { cols: 100, rows: 30, eligible: true, last_seen: 7 });
        assert_eq!(elect_on_detach(&reg, 1, 1).map(|(id, _)| id), Some(4), "a tie goes to the later connection");
        assert_eq!(elect_on_detach(&HashMap::new(), 1, 1), None);
        // A watcher seen last is never elected.
        reg.insert(5, Viewport { cols: 60, rows: 20, eligible: false, last_seen: 99 });
        assert_eq!(elect_on_detach(&reg, 1, 1).map(|(id, _)| id), Some(4));
    }

    #[test]
    fn the_gate_applies_isolated_requests_and_coalesces_bursts() {
        let t0 = Instant::now();
        let w = Duration::from_millis(120);
        let mut g = ResizeGate::new(w);
        assert_eq!(g.request(t0, (80, 24), (80, 24)), GateDecision::Skip, "same size");
        assert_eq!(g.request(t0, (100, 30), (80, 24)), GateDecision::Apply, "the first fit is instant");
        let t1 = t0 + Duration::from_millis(10);
        assert_eq!(g.request(t1, (90, 30), (100, 30)), GateDecision::Deferred { start_flusher: true });
        let t2 = t0 + Duration::from_millis(50);
        assert_eq!(g.request(t2, (95, 30), (100, 30)), GateDecision::Deferred { start_flusher: false });
        assert_eq!(g.flush(t2, (100, 30)), Flush::Wait(w), "the deadline moved with the newer request");
        assert_eq!(g.flush(t2 + w, (100, 30)), Flush::Apply(95, 30), "only the newest size");
        assert_eq!(g.flush(t2 + w, (95, 30)), Flush::Done);
        let t3 = t2 + w + w + Duration::from_millis(1);
        assert_eq!(g.request(t3, (70, 20), (95, 30)), GateDecision::Apply, "isolated again after the window");
    }

    #[test]
    fn a_pending_size_that_became_current_is_not_applied() {
        let t0 = Instant::now();
        let w = Duration::from_millis(120);
        let mut g = ResizeGate::new(w);
        assert_eq!(g.request(t0, (100, 30), (80, 24)), GateDecision::Apply);
        assert!(matches!(g.request(t0, (90, 30), (100, 30)), GateDecision::Deferred { .. }));
        assert!(g.apply_now(t0, (90, 30), (100, 30)), "an attach applies at once");
        assert_eq!(g.flush(t0 + w, (90, 30)), Flush::Done, "and cancels the pending one");
        assert!(!g.apply_now(t0 + w, (90, 30), (90, 30)), "the current size is a no-op");
    }

    #[test]
    fn history_is_pending_while_a_replayed_sequence_or_sync_is_open() {
        let scanned = |b: &[u8]| {
            let mut s = Shadow::at(0);
            s.feed(b);
            s
        };
        assert!(history_pending(&scanned(b"abc\x1b]52;c;aGk="), false, 10));
        assert!(!history_pending(&scanned(b"abc\x1b]52;c;aGk=\x07zz"), false, 10));
        let sync = scanned(b"\x1b[?2026habcdefgh");
        assert!(history_pending(&sync, true, 10));
        assert!(!history_pending(&sync, false, 10));
        assert!(!history_pending(&scanned(b"0123456789ab\x1b[?2026hxy"), true, 10));
    }

    #[test]
    fn the_input_queue_holds_its_budget() {
        let q = InputQueue::new(200);
        q.push(vec![0; 100]).unwrap();
        assert_eq!(q.used(), 164);
        assert_eq!(q.push(vec![0; 10]), Err(WriteRefused::Busy { queued: 164, budget: 200 }));
        let b = q.pop().unwrap();
        q.release(b.len());
        assert_eq!(q.used(), 0);
        q.close();
        assert_eq!(q.push(vec![1]), Err(WriteRefused::Closed));
        assert_eq!(q.pop(), None);
    }

    #[test]
    fn the_state_goes_under_its_own_key() {
        let m = with_state(&serde_json::json!({"mine": 1}), "lbl", LabelSource::Locked, Some((&(80, 24), None)), None);
        assert_eq!(m["mine"], 1);
        assert_eq!(m[META_KEY]["label"], "lbl");
        assert_eq!(m[META_KEY]["label_source"], "locked");
        assert_eq!(m[META_KEY]["pin"]["cols"], 80);
        let m = with_state(&serde_json::Value::Null, "", LabelSource::Pty, None, Some(serde_json::json!({"gen": 1})));
        assert_eq!(m[META_KEY]["osc5377"]["gen"], 1);
        assert!(m[META_KEY]["pin"].is_null());
    }
}
