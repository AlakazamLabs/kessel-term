//! One viewer of a session: [`ViewerHandle`], what a connected client (a
//! websocket, a local window) holds.
//!
//! The handle is transport-agnostic: the embedder reads frames off it
//! ([`ViewerHandle::next_outbound`]) and writes them to its client, and
//! feeds the client's messages in ([`ViewerHandle::handle_inbound`]).
//!
//! - **Claimers and watchers.** A viewer in claimer mode that may claim
//!   drives the PTY: its input claims the active slot, and the active
//!   claimer's size is the PTY's. Other viewers see the same screen at that
//!   size and scale or letterbox it themselves. When the active viewer
//!   leaves, the most recently seen survivor with a known size takes over
//!   and the PTY takes its size.
//! - **Pacing** (on by default for k1 viewers). The viewer acknowledges the
//!   frames it rendered ([`ViewerInbound::Ack`]). Past
//!   [`UNACKED_FRAMES_MAX`] frames or [`UNACKED_BYTES_MAX`] bytes not yet
//!   acknowledged, frames to this viewer pause (never to the others, never
//!   the PTY's reads). The next acknowledgement resumes quietly when
//!   nothing was dropped, else with one fresh snapshot.
//! - **Settle fence.** For [`ATTACH_SETTLE_FENCE`] after attaching or an
//!   applied resize, frames past the pacing limit are dropped instead of
//!   pausing, and one snapshot follows at the fence's end if any were.
//! - **Refresh on request** ([`ViewerInbound::Resync`]): coalesced, paced,
//!   byte-bounded and held while a resize settles.
//! - **Clipboard writes** (OSC 52) go only to the viewer that held the
//!   active claim when the program wrote them, while it still holds it and
//!   may act, at most [`CLIPBOARD_MAX_BYTES`].
//! - **Access** is asked of the [`Authorizer`] whenever its generation
//!   moves and on [`ViewerHandle::check_auth`]; a refusal ends the viewer.
//!
//! Dropping the handle detaches the viewer.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kessel_grid::grid_snapshot::{drain_damage, snapshot_term};

use crate::auth::{AuthRevoked, Authorizer, ViewerCapabilities};
use crate::backend::ExitStatus;
use crate::emitter::{self, GridFrame};
use crate::error::{Error, WriteRefused};
use crate::events::{ClipboardCopy, Notify, RecvError, SessionEvent, Subscription};
use crate::resync_gate::{ResyncBudget, ResyncGate, ResyncPoll};
use crate::session::{Core, Session};

/// Frames a paced viewer may have unacknowledged before it pauses.
pub const UNACKED_FRAMES_MAX: usize = 32;
/// Bytes a paced viewer may have unacknowledged before it pauses.
pub const UNACKED_BYTES_MAX: usize = 2 << 20;
/// The settle fence after attaching or an applied resize.
pub const ATTACH_SETTLE_FENCE: Duration = Duration::from_millis(400);
/// The largest clipboard write a viewer is given (decoded bytes).
pub const CLIPBOARD_MAX_BYTES: usize = 1 << 20;
/// Pin bounds for [`ViewerInbound::ClaimPin`].
pub const PIN_COLS: std::ops::RangeInclusive<u16> = 20..=500;
/// Pin bounds for [`ViewerInbound::ClaimPin`].
pub const PIN_ROWS: std::ops::RangeInclusive<u16> = 5..=200;

static NEXT_VIEWER: AtomicU64 = AtomicU64::new(1);

/// How a viewer wants its frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireFormat {
    /// JSON text ([`GridFrame::json`]).
    Json,
    /// k1 binary ([`GridFrame::k1`], feature `wire`).
    #[cfg(feature = "wire")]
    K1,
    /// The typed frames only; the embedder encodes.
    Typed,
}

/// What a viewer attaches with.
#[derive(Debug, Clone)]
pub struct ViewerOptions<C> {
    /// What the embedder knows about this viewer (its [`Authorizer`]
    /// context).
    pub context: C,
    /// The frame encoding.
    pub format: WireFormat,
    /// Ack-gated pacing. `None`: on for k1, off otherwise.
    pub ack_pacing: Option<bool>,
    /// The viewer's viewport, if known at attach.
    pub cols: Option<u16>,
    /// The viewer's viewport, if known at attach.
    pub rows: Option<u16>,
    /// Who a pin this viewer sets is attributed to.
    pub pin_set_by: Option<String>,
}

impl<C> ViewerOptions<C> {
    /// A viewer with `context`, JSON frames, no viewport yet.
    pub fn new(context: C) -> ViewerOptions<C> {
        ViewerOptions { context, format: WireFormat::Json, ack_pacing: None, cols: None, rows: None, pin_set_by: None }
    }

    /// The same, with this encoding.
    pub fn format(mut self, format: WireFormat) -> ViewerOptions<C> {
        self.format = format;
        self
    }

    /// The same, with this viewport.
    pub fn viewport(mut self, cols: u16, rows: u16) -> ViewerOptions<C> {
        self.cols = Some(cols);
        self.rows = Some(rows);
        self
    }
}

/// What a viewer's client sends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewerInbound {
    /// Keystrokes or a paste (the bytes they stand for). Claims the active
    /// slot for a viewer that may type.
    Input(Vec<u8>),
    /// The viewer's viewport. Applies when it may claim and holds the
    /// active slot (or nobody does); always remembered for the successor
    /// election.
    Resize {
        /// Columns.
        cols: u16,
        /// Rows.
        rows: u16,
    },
    /// Take (`true`) or release the active slot, with the viewport.
    SetActive {
        /// Take or release.
        active: bool,
        /// Columns.
        cols: Option<u16>,
        /// Rows.
        rows: Option<u16>,
    },
    /// Claimer (`true`) or watcher mode for this viewer.
    SetMode {
        /// Claimer mode.
        claimer: bool,
    },
    /// Pin the PTY to this size for as long as this viewer stays (and take
    /// the active slot).
    ClaimPin {
        /// Columns.
        cols: u16,
        /// Rows.
        rows: u16,
    },
    /// Frames up to this version were rendered.
    Ack {
        /// The highest rendered version.
        version: u64,
    },
    /// Send a fresh snapshot of the screen.
    Resync,
}

#[derive(serde::Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum JsonInbound {
    Input {
        text: String,
    },
    Resize {
        cols: u16,
        rows: u16,
    },
    SetActive {
        active: bool,
        #[serde(default)]
        cols: Option<u16>,
        #[serde(default)]
        rows: Option<u16>,
    },
    SetMode {
        mode: String,
    },
    ClaimPin {
        cols: u16,
        rows: u16,
    },
    Ack {
        version: u64,
    },
    Resync,
}

impl ViewerInbound {
    /// Parse the JSON text a client sends: `{"action":"input","text":…}`,
    /// `resize` (`cols`, `rows`), `set_active` (`active`, optional `cols`,
    /// `rows`), `set_mode` (`mode`: `"claimer"` or `"viewer"`),
    /// `claim_pin` (`cols`, `rows`), `ack` (`version`), `resync`. `None`
    /// for anything else (an unknown mode too).
    pub fn from_json(text: &str) -> Option<ViewerInbound> {
        Some(match serde_json::from_str::<JsonInbound>(text).ok()? {
            JsonInbound::Input { text } => ViewerInbound::Input(text.into_bytes()),
            JsonInbound::Resize { cols, rows } => ViewerInbound::Resize { cols, rows },
            JsonInbound::SetActive { active, cols, rows } => ViewerInbound::SetActive { active, cols, rows },
            JsonInbound::SetMode { mode } => match mode.as_str() {
                "claimer" => ViewerInbound::SetMode { claimer: true },
                "viewer" => ViewerInbound::SetMode { claimer: false },
                _ => return None,
            },
            JsonInbound::ClaimPin { cols, rows } => ViewerInbound::ClaimPin { cols, rows },
            JsonInbound::Ack { version } => ViewerInbound::Ack { version },
            JsonInbound::Resync => ViewerInbound::Resync,
        })
    }
}

/// Why input was dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputDenyReason {
    /// The viewer may not type here (a watcher, or no right to): told once.
    Viewer,
    /// The input queue is full (the program isn't reading).
    Busy,
}

/// What a viewer's client is sent.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum ViewerOutbound {
    /// A grid frame (a snapshot or a delta).
    Grid(GridFrame),
    /// The viewer's stored mode and whether it may act as a claimer.
    Mode {
        /// Claimer mode.
        claimer: bool,
        /// May claim.
        capable: bool,
    },
    /// The session's label.
    Label {
        /// The label.
        label: String,
        /// The attach-time value.
        initial: bool,
    },
    /// The pin (`None`: unpinned). At attach only when pinned.
    Pin {
        /// The pinned size.
        dims: Option<(u16, u16)>,
        /// Who pinned.
        set_by: Option<String>,
        /// The attach-time value.
        initial: bool,
    },
    /// The program set its title.
    Title(String),
    /// A clipboard write for this viewer (decoded text).
    Clipboard(Arc<str>),
    /// The program rang the bell.
    Bell,
    /// Input was dropped.
    InputDenied(InputDenyReason),
    /// The requested refresh comes in about this long.
    ResyncDeferred {
        /// Milliseconds.
        retry_after_ms: u64,
    },
    /// The requested refresh is too large to send in place: attach again.
    ResyncRefused,
    /// The program exited (after its last frame). Nothing follows.
    Exited(ExitStatus),
    /// The controller let go of the session. Nothing follows.
    Detached,
}

/// The settle fence of one viewer.
#[derive(Debug, Clone, Default)]
pub(crate) struct SettleFence {
    until: Option<Instant>,
    dropped: bool,
}

impl SettleFence {
    pub(crate) fn arm(now: Instant) -> SettleFence {
        SettleFence { until: Some(now + ATTACH_SETTLE_FENCE), dropped: false }
    }

    /// Again after an applied resize, keeping a prior drop.
    pub(crate) fn rearm(&mut self, now: Instant) {
        self.until = Some(now + ATTACH_SETTLE_FENCE);
    }

    /// A pause in progress becomes a fence coalesce.
    pub(crate) fn rearm_clearing_pause(&mut self, now: Instant) {
        self.rearm(now);
        self.dropped = true;
    }

    pub(crate) fn is_active(&self, now: Instant) -> bool {
        self.until.is_some_and(|u| now < u)
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.until
    }

    pub(crate) fn note_dropped(&mut self) {
        self.dropped = true;
    }

    pub(crate) fn clear_dropped(&mut self) {
        self.dropped = false;
    }

    /// The fence ended: whether one snapshot is owed.
    pub(crate) fn on_deadline(&mut self, now: Instant) -> bool {
        match self.until {
            Some(u) if now >= u => {
                self.until = None;
                std::mem::take(&mut self.dropped)
            }
            _ => false,
        }
    }
}

/// One frame's fate under pacing and the fence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameFwd {
    /// Paused: drop it; the next ack sends one snapshot.
    DropPaused,
    /// Fence active and out of credit: drop it; one snapshot at the end.
    DropFence,
    /// Send it.
    Forward,
}

pub(crate) fn decide_frame(paused: bool, fence_active: bool, frames: usize, bytes: usize) -> FrameFwd {
    if paused {
        return FrameFwd::DropPaused;
    }
    if frames >= UNACKED_FRAMES_MAX || bytes >= UNACKED_BYTES_MAX {
        return if fence_active { FrameFwd::DropFence } else { FrameFwd::DropPaused };
    }
    FrameFwd::Forward
}

/// After sending a frame: pause now? Never inside the fence.
pub(crate) fn trips_pause(fence_active: bool, frames: usize, bytes: usize) -> bool {
    !fence_active && (frames >= UNACKED_FRAMES_MAX || bytes >= UNACKED_BYTES_MAX)
}

/// Pause and acknowledgement state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PauseAck {
    paused: bool,
    dropped_while_paused: bool,
}

/// What an acknowledgement does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AckCatchup {
    /// Not paused.
    None,
    /// Paused, nothing dropped, all acknowledged: resume, no snapshot.
    UnpauseQuiet,
    /// Paused and something was dropped: one snapshot, then resume.
    Snapshot,
    /// Paused, nothing dropped, frames still unacknowledged.
    StayPaused,
}

impl PauseAck {
    pub(crate) fn is_paused(&self) -> bool {
        self.paused
    }

    pub(crate) fn note_drop_paused(&mut self) {
        self.paused = true;
        self.dropped_while_paused = true;
    }

    pub(crate) fn note_trip_pause(&mut self) {
        self.paused = true;
    }

    pub(crate) fn on_ack(&mut self, all_acked: bool) -> AckCatchup {
        if !self.paused {
            return AckCatchup::None;
        }
        if self.dropped_while_paused {
            *self = PauseAck::default();
            return AckCatchup::Snapshot;
        }
        if all_acked {
            self.paused = false;
            return AckCatchup::UnpauseQuiet;
        }
        AckCatchup::StayPaused
    }

    /// Input, resize or a claim while paused: resume without a snapshot
    /// (the fence coalesces); returns whether it was paused.
    pub(crate) fn unpause_for_fence(&mut self) -> bool {
        let was = self.paused;
        *self = PauseAck::default();
        was
    }

    pub(crate) fn clear(&mut self) {
        *self = PauseAck::default();
    }
}

/// Ends a [`ViewerHandle::next_outbound`] wait from another thread: the
/// wait returns at once (`Ok(None)` if nothing is ready). A wake while the
/// viewer isn't waiting ends its next wait. Cheap to clone and send.
#[derive(Clone)]
pub struct ViewerWaker {
    notify: Arc<Notify>,
    woken: Arc<AtomicBool>,
}

impl ViewerWaker {
    /// Wake the viewer's wait.
    pub fn wake(&self) {
        self.woken.store(true, Ordering::Release);
        self.notify.bump();
    }
}

impl std::fmt::Debug for ViewerWaker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ViewerWaker")
    }
}

/// A connected viewer. See the module docs.
pub struct ViewerHandle<A: Authorizer> {
    session: Session,
    id: u64,
    auth: Arc<A>,
    ctx: A::Context,
    caps: ViewerCapabilities,
    auth_gen: u64,
    format: WireFormat,
    pacing: bool,
    mode_claimer: bool,
    my_cols: u16,
    my_rows: u16,
    notify: Arc<Notify>,
    woken: Arc<AtomicBool>,
    frames: Subscription<GridFrame>,
    events: Subscription<SessionEvent>,
    clipboard: Subscription<ClipboardCopy>,
    frame_floor: u64,
    unacked: VecDeque<(u64, usize)>,
    unacked_bytes: usize,
    pause: PauseAck,
    fence: SettleFence,
    resync: ResyncGate,
    input_denied_sent: bool,
    pending: VecDeque<ViewerOutbound>,
    ending: Option<ViewerOutbound>,
    frames_closed: bool,
    done: bool,
    pin_set_by: Option<String>,
    /// Access ended: latched, every later call fails with it.
    revoked: Option<AuthRevoked>,
}

/// A viewport dimension a viewer may declare: 1 to the screen's bound
/// (larger is clamped, 0 means none).
fn bounded_cols(c: u16) -> Option<u16> {
    (c > 0).then(|| c.min(crate::screen::MAX_COLS as u16))
}

fn bounded_rows(r: u16) -> Option<u16> {
    (r > 0).then(|| r.min(crate::screen::MAX_ROWS as u16))
}

impl<A: Authorizer> std::fmt::Debug for ViewerHandle<A> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ViewerHandle").field("id", &self.id).field("claimer", &self.mode_claimer).finish_non_exhaustive()
    }
}

impl Session {
    /// Attach a viewer. Its first frames (a snapshot of the screen, the
    /// label, the pin when pinned, its mode) are queued
    /// ([`ViewerHandle::initial_frames`]). Counts as a viewer until the
    /// handle is dropped.
    pub fn attach_viewer<A: Authorizer>(&self, opts: ViewerOptions<A::Context>, auth: Arc<A>) -> Result<ViewerHandle<A>, Error> {
        // The generation first: a revocation after this read moves it, and
        // the viewer's first frame asks again.
        let auth_gen = auth.auth_generation();
        auth.still_authorized(&opts.context).map_err(|e| Error::Unauthorized(e.reason))?;
        let caps = auth.capabilities(&opts.context).normalized();
        let core = Arc::clone(self.core());
        if core.ended() {
            return Err(Error::Closed);
        }
        let id = NEXT_VIEWER.fetch_add(1, Ordering::Relaxed);
        core.viewer_count.fetch_add(1, Ordering::AcqRel);
        core.ever_attached.store(true, Ordering::Release);
        match opts.format {
            WireFormat::Json => {
                core.emitter.json_subs.fetch_add(1, Ordering::AcqRel);
            }
            #[cfg(feature = "wire")]
            WireFormat::K1 => {
                core.emitter.k1_subs.fetch_add(1, Ordering::AcqRel);
            }
            WireFormat::Typed => {}
        }
        let notify = Arc::new(Notify::default());
        // Subscribe to frames first, then stamp the snapshot under the
        // emitter's locks: nothing between can be missed or repeated.
        let frames = core.emitter.frames.subscribe_with(Arc::clone(&notify));
        let events = core.shared.events.subscribe_with(Arc::clone(&notify));
        let clipboard = core.shared.clipboard.subscribe_with(Arc::clone(&notify));
        let (snap, floor, start) = {
            let mut st = core.emit.lock();
            let mut term = core.term.lock();
            let snap = snapshot_term(&core.pane_id, &*term, st.version);
            // The first viewer (claimed under these locks, so exactly one):
            // everything so far is in its snapshot, so the emitter starts with
            // deltas from here, from this change count and resize
            // generation.
            let start = core.emitter.claim_start().then(|| {
                drain_damage(&mut *term, &mut st);
                st.has_emitted = true;
                (*core.shared.dirty.lock(), core.resize_generation.load(Ordering::Acquire))
            });
            (snap, st.version, start)
        };
        if let Some((dirty, gen)) = start {
            emitter::start(&core, dirty, gen);
        }
        let now = core.clock.now();
        let (cols, rows) = (opts.cols.and_then(bounded_cols), opts.rows.and_then(bounded_rows));
        if let (Some(c), Some(r)) = (cols, rows) {
            core.note_viewport(id, c, r, caps.initial_claimer);
        }
        let (label, _) = self.label();
        let mut pending = VecDeque::new();
        pending.push_back(ViewerOutbound::Grid(GridFrame::snapshot(snap)));
        pending.push_back(ViewerOutbound::Label { label, initial: true });
        if let Some(dims) = self.pinned() {
            pending.push_back(ViewerOutbound::Pin { dims: Some(dims), set_by: self.pinned_set_by(), initial: true });
        }
        pending.push_back(ViewerOutbound::Mode { claimer: caps.initial_claimer, capable: caps.can_claim });
        #[cfg(feature = "wire")]
        let k1 = opts.format == WireFormat::K1;
        #[cfg(not(feature = "wire"))]
        let k1 = false;
        #[cfg(feature = "osc-5377")]
        core.note_presence(osc_5377::PresenceReason::Attach);
        Ok(ViewerHandle {
            session: self.clone(),
            id,
            auth_gen,
            auth,
            ctx: opts.context,
            caps,
            format: opts.format,
            pacing: opts.ack_pacing.unwrap_or(k1),
            mode_claimer: caps.initial_claimer,
            my_cols: cols.unwrap_or(0),
            my_rows: rows.unwrap_or(0),
            notify,
            woken: Arc::new(AtomicBool::new(false)),
            frames,
            events,
            clipboard,
            frame_floor: floor,
            unacked: VecDeque::new(),
            unacked_bytes: 0,
            pause: PauseAck::default(),
            fence: SettleFence::arm(now),
            resync: ResyncGate::default(),
            input_denied_sent: false,
            pending,
            ending: None,
            frames_closed: false,
            done: false,
            pin_set_by: opts.pin_set_by,
            revoked: None,
        })
    }
}

impl<A: Authorizer> ViewerHandle<A> {
    fn core(&self) -> &Arc<Core> {
        self.session.core()
    }

    /// This viewer's id (unique in the process, never 0).
    pub fn id(&self) -> u64 {
        self.id
    }

    /// The session.
    pub fn session(&self) -> &Session {
        &self.session
    }

    /// What it may do.
    pub fn capabilities(&self) -> ViewerCapabilities {
        self.caps
    }

    /// It holds the active claim now.
    pub fn is_active(&self) -> bool {
        self.core().shared.active.load(Ordering::Acquire) == self.id
    }

    /// Its frames are paused (pacing).
    pub fn is_paused(&self) -> bool {
        self.pause.is_paused()
    }

    /// The attach frames not yet taken (a snapshot, the label, the pin when
    /// pinned, the mode). [`ViewerHandle::next_outbound`] returns them too.
    pub fn initial_frames(&mut self) -> Vec<ViewerOutbound> {
        self.pending.drain(..).collect()
    }

    fn claimer_ok(&self) -> bool {
        self.mode_claimer && self.caps.can_claim
    }

    /// Access ended: latch it, and give up the active claim and an
    /// ephemeral pin at once (the viewer still counts until it is dropped).
    fn revoke(&mut self, e: AuthRevoked) -> AuthRevoked {
        if self.revoked.is_none() {
            self.revoked = Some(e.clone());
            Core::detach_viewer(self.session.core(), self.id);
            #[cfg(feature = "osc-5377")]
            self.session.core().note_presence(osc_5377::PresenceReason::Switch);
        }
        e
    }

    fn ask(&mut self) -> Result<(), AuthRevoked> {
        if let Some(r) = &self.revoked {
            return Err(r.clone());
        }
        // The generation before the question: a revocation after the read
        // moves it, and the next frame asks again.
        let gen = self.auth.auth_generation();
        match self.auth.still_authorized(&self.ctx) {
            Ok(()) => {
                self.auth_gen = gen;
                Ok(())
            }
            Err(e) => Err(self.revoke(e)),
        }
    }

    fn fast_auth(&mut self) -> Result<(), AuthRevoked> {
        if let Some(r) = &self.revoked {
            return Err(r.clone());
        }
        if self.auth.auth_generation() != self.auth_gen {
            self.ask()?;
        }
        Ok(())
    }

    /// Ask the authorizer now (the embedder's timer, every few seconds).
    pub fn check_auth(&mut self) -> Result<(), AuthRevoked> {
        self.ask()
    }

    /// The active claim moved (OSC 5377 presence).
    fn note_switch(&self) {
        #[cfg(feature = "osc-5377")]
        self.core().note_presence(osc_5377::PresenceReason::Switch);
    }

    fn rearm_fence(&mut self) {
        let now = self.core().clock.now();
        if self.pause.unpause_for_fence() {
            self.fence.rearm_clearing_pause(now);
        } else {
            self.fence.rearm(now);
        }
    }

    /// Take the active slot; with a known viewport, size the PTY to it.
    fn take_active(&mut self) {
        let core = Arc::clone(self.core());
        core.shared.active.store(self.id, Ordering::Release);
        self.note_switch();
        if self.my_cols > 0 && self.my_rows > 0 {
            core.note_viewport(self.id, self.my_cols, self.my_rows, true);
            Core::request_resize(&core, self.my_cols, self.my_rows);
            self.rearm_fence();
        }
    }

    /// Handle one message from the client. Returns what to send back now
    /// (often nothing). A revoked viewer gets `Err` and must be dropped.
    pub fn handle_inbound(&mut self, msg: ViewerInbound) -> Result<Vec<ViewerOutbound>, AuthRevoked> {
        self.fast_auth()?;
        let core = Arc::clone(self.core());
        let mut out = Vec::new();
        match msg {
            ViewerInbound::Input(bytes) => {
                if !(self.claimer_ok() && self.caps.can_type) {
                    if !self.input_denied_sent {
                        self.input_denied_sent = true;
                        out.push(ViewerOutbound::InputDenied(InputDenyReason::Viewer));
                    }
                    return Ok(out);
                }
                if !self.is_active() {
                    self.take_active();
                }
                match self.session.try_write(&bytes) {
                    Ok(()) => {}
                    Err(WriteRefused::Busy { .. }) => out.push(ViewerOutbound::InputDenied(InputDenyReason::Busy)),
                    Err(_) => {}
                }
            }
            ViewerInbound::Resize { cols, rows } => {
                let (Some(cols), Some(rows)) = (bounded_cols(cols), bounded_rows(rows)) else { return Ok(out) };
                self.my_cols = cols;
                self.my_rows = rows;
                core.note_viewport(self.id, cols, rows, self.claimer_ok());
                if !self.claimer_ok() {
                    return Ok(out);
                }
                let active = core.shared.active.load(Ordering::Acquire);
                if active == 0 || active == self.id {
                    Core::request_resize(&core, cols, rows);
                    self.rearm_fence();
                }
            }
            ViewerInbound::SetActive { active, cols, rows } => {
                let (cols, rows) = (cols.and_then(bounded_cols), rows.and_then(bounded_rows));
                if let (Some(c), Some(r)) = (cols, rows) {
                    self.my_cols = c;
                    self.my_rows = r;
                    core.note_viewport(self.id, c, r, self.claimer_ok());
                }
                if active && !self.claimer_ok() {
                    return Ok(out);
                }
                let current = core.shared.active.load(Ordering::Acquire);
                let dims = cols.zip(rows);
                if active {
                    if current != self.id {
                        core.shared.active.store(self.id, Ordering::Release);
                        self.note_switch();
                    }
                    if let Some((c, r)) = dims {
                        Core::request_resize(&core, c, r);
                        self.rearm_fence();
                    }
                } else if current == self.id && core.shared.active.compare_exchange(self.id, 0, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                    self.note_switch();
                }
            }
            ViewerInbound::SetMode { claimer } => {
                self.mode_claimer = claimer;
                core.set_viewport_eligible(self.id, self.claimer_ok());
                out.push(ViewerOutbound::Mode { claimer: self.mode_claimer, capable: self.caps.can_claim });
            }
            ViewerInbound::ClaimPin { cols, rows } => {
                if !(self.claimer_ok() && self.caps.can_pin) || !PIN_COLS.contains(&cols) || !PIN_ROWS.contains(&rows) {
                    return Ok(out);
                }
                self.my_cols = cols;
                self.my_rows = rows;
                core.note_viewport(self.id, cols, rows, true);
                if core.shared.active.swap(self.id, Ordering::AcqRel) != self.id {
                    self.note_switch();
                }
                Core::set_pinned(&core, Some((cols, rows)), self.pin_set_by.clone(), self.id);
            }
            ViewerInbound::Ack { version } => {
                if !self.pacing {
                    return Ok(out);
                }
                while self.unacked.front().is_some_and(|(v, _)| *v <= version) {
                    if let Some((_, n)) = self.unacked.pop_front() {
                        self.unacked_bytes -= n;
                    }
                }
                if self.pause.on_ack(self.unacked.is_empty()) == AckCatchup::Snapshot {
                    out.push(self.fresh_snapshot());
                }
            }
            ViewerInbound::Resync => {
                let now = core.clock.now();
                if self.resync.request(now) {
                    // The program may redraw too (when it asked to be told).
                    #[cfg(feature = "osc-5377")]
                    core.note_repaint(osc_5377::RepaintReason::Resync);
                }
            }
        }
        Ok(out)
    }

    /// A read-only snapshot for this viewer alone, stamped so later frames
    /// continue it exactly; clears pacing.
    fn fresh_snapshot(&mut self) -> ViewerOutbound {
        let core = Arc::clone(self.core());
        let snap = {
            let st = core.emit.lock();
            let term = core.term.lock();
            self.frame_floor = st.version;
            snapshot_term(&core.pane_id, &*term, st.version)
        };
        self.unacked.clear();
        self.unacked_bytes = 0;
        self.pause.clear();
        self.fence.clear_dropped();
        self.resync.answered_by_snapshot();
        ViewerOutbound::Grid(GridFrame::snapshot(snap))
    }

    fn wire_len(&self, f: &GridFrame) -> usize {
        match self.format {
            #[cfg(feature = "wire")]
            WireFormat::K1 => f.k1().len(),
            _ => f.json().len(),
        }
    }

    fn forward(&mut self, f: GridFrame) -> Option<ViewerOutbound> {
        if f.version <= self.frame_floor {
            return None;
        }
        let now = self.core().clock.now();
        let fence_active = self.fence.is_active(now);
        if !self.pacing {
            if f.full {
                self.resync.answered_by_snapshot();
            }
            return Some(ViewerOutbound::Grid(f));
        }
        match decide_frame(self.pause.is_paused(), fence_active, self.unacked.len(), self.unacked_bytes) {
            FrameFwd::DropPaused => {
                self.pause.note_drop_paused();
                None
            }
            FrameFwd::DropFence => {
                self.fence.note_dropped();
                None
            }
            FrameFwd::Forward => {
                let n = self.wire_len(&f);
                if f.full {
                    self.resync.answered_by_snapshot();
                }
                self.unacked.push_back((f.version, n));
                self.unacked_bytes += n;
                if trips_pause(fence_active, self.unacked.len(), self.unacked_bytes) {
                    self.pause.note_trip_pause();
                }
                Some(ViewerOutbound::Grid(f))
            }
        }
    }

    fn map_event(&mut self, ev: SessionEvent) -> Option<ViewerOutbound> {
        match ev {
            SessionEvent::LabelChanged(label) => Some(ViewerOutbound::Label { label, initial: false }),
            SessionEvent::PinChanged(dims) => Some(ViewerOutbound::Pin { dims, set_by: self.session.pinned_set_by(), initial: false }),
            SessionEvent::Title(t) => Some(ViewerOutbound::Title(t)),
            // A reset is an empty title for the viewer.
            SessionEvent::ResetTitle => Some(ViewerOutbound::Title(String::new())),
            SessionEvent::Bell => Some(ViewerOutbound::Bell),
            SessionEvent::Exited(st) => {
                self.ending = Some(ViewerOutbound::Exited(st));
                None
            }
            SessionEvent::Detached => {
                self.ending = Some(ViewerOutbound::Detached);
                None
            }
            _ => None,
        }
    }

    fn clipboard_ok(&self, c: &ClipboardCopy) -> bool {
        c.target == self.id && self.is_active() && self.claimer_ok() && self.caps.can_type && self.caps.can_clipboard && c.text.len() <= CLIPBOARD_MAX_BYTES
    }

    /// A requested refresh, when due and allowed. `Ok(None)`: not now.
    fn poll_resync(&mut self, now: Instant) -> Result<Option<ViewerOutbound>, AuthRevoked> {
        match self.resync.poll(now) {
            ResyncPoll::Idle => Ok(None),
            ResyncPoll::WaitUntil(_) => Ok(self.resync.take_defer_notice(now).map(|ms| ViewerOutbound::ResyncDeferred { retry_after_ms: ms })),
            ResyncPoll::Due => {
                // A refresh that waited reads the screen only for a viewer
                // that may still watch.
                self.ask()?;
                let core = Arc::clone(self.core());
                let snap = {
                    let st = core.emit.lock();
                    let term = core.term.lock();
                    let live_gen = core.resize_generation.load(Ordering::Acquire);
                    if !self.resync.settle_verdict(core.emitter.settle.state(live_gen), now) {
                        return Ok(None);
                    }
                    (snapshot_term(&core.pane_id, &*term, st.version), st.version)
                };
                let frame = GridFrame::snapshot(snap.0);
                let bytes = self.wire_len(&frame);
                match self.resync.budget(now, bytes) {
                    ResyncBudget::Fits => {
                        self.resync.note_sent(now, bytes);
                        self.frame_floor = snap.1;
                        self.unacked.clear();
                        self.unacked_bytes = 0;
                        self.pause.clear();
                        self.fence.clear_dropped();
                        Ok(Some(ViewerOutbound::Grid(frame)))
                    }
                    ResyncBudget::WaitUntil(t) => {
                        self.resync.block_until(t);
                        Ok(self.resync.take_defer_notice(now).map(|ms| ViewerOutbound::ResyncDeferred { retry_after_ms: ms }))
                    }
                    ResyncBudget::TooLarge => {
                        self.resync.refused();
                        Ok(Some(ViewerOutbound::ResyncRefused))
                    }
                }
            }
        }
    }

    /// The next frame for the client, waiting at most `timeout`. `Ok(None)`
    /// when nothing came in time, and for good after
    /// [`ViewerOutbound::Exited`] or [`ViewerOutbound::Detached`]. A revoked
    /// viewer gets `Err` and must be dropped.
    pub fn next_outbound(&mut self, timeout: Duration) -> Result<Option<ViewerOutbound>, AuthRevoked> {
        let deadline = Instant::now().checked_add(timeout).unwrap_or_else(|| Instant::now() + Duration::from_secs(365 * 86_400));
        loop {
            if self.done {
                return Ok(None);
            }
            self.fast_auth()?;
            let seen = self.notify.seq();
            if let Some(o) = self.pending.pop_front() {
                return Ok(Some(o));
            }
            match self.events.try_recv() {
                Ok(ev) => {
                    if let Some(o) = self.map_event(ev) {
                        return Ok(Some(o));
                    }
                    continue;
                }
                Err(RecvError::Lagged(_)) => {
                    // Missed events: the label and pin as they are now.
                    let (label, _) = self.session.label();
                    self.pending.push_back(ViewerOutbound::Label { label, initial: false });
                    self.pending.push_back(ViewerOutbound::Pin { dims: self.session.pinned(), set_by: self.session.pinned_set_by(), initial: false });
                    continue;
                }
                Err(RecvError::Closed) => {
                    // The session ended before (or as) this viewer attached:
                    // its end may never have been queued for it.
                    if self.ending.is_none() {
                        self.ending = Some(match self.session.exit_status() {
                            Some(st) => ViewerOutbound::Exited(st),
                            None => ViewerOutbound::Detached,
                        });
                    }
                }
                Err(_) => {}
            }
            match self.clipboard.try_recv() {
                Ok(c) => {
                    if self.clipboard_ok(&c) {
                        // Each copy asks the authorizer first.
                        self.ask()?;
                        return Ok(Some(ViewerOutbound::Clipboard(c.text)));
                    }
                    continue;
                }
                Err(RecvError::Lagged(_)) => continue,
                Err(_) => {}
            }
            let now = self.core().clock.now();
            if self.fence.on_deadline(now) {
                return Ok(Some(self.fresh_snapshot()));
            }
            if !self.frames_closed {
                match self.frames.try_recv() {
                    Ok(f) => {
                        if let Some(o) = self.forward(f) {
                            return Ok(Some(o));
                        }
                        continue;
                    }
                    Err(RecvError::Lagged(_)) => return Ok(Some(self.fresh_snapshot())),
                    Err(RecvError::Closed) => self.frames_closed = true,
                    Err(RecvError::Empty) => {}
                }
            }
            if let Some(o) = self.poll_resync(now)? {
                return Ok(Some(o));
            }
            // The end goes out after the last frame.
            if self.frames_closed || (self.core().ended() && !self.core().emitter.running()) {
                if let Some(end) = self.ending.take() {
                    self.done = true;
                    return Ok(Some(end));
                }
            }
            let real_now = Instant::now();
            if real_now >= deadline {
                return Ok(None);
            }
            let mut wake = deadline;
            let clock_now = self.core().clock.now();
            for t in [
                self.fence.deadline(),
                match self.resync.poll(clock_now) {
                    ResyncPoll::WaitUntil(t) => Some(t),
                    _ => None,
                },
            ]
            .into_iter()
            .flatten()
            {
                wake = wake.min(real_now + t.saturating_duration_since(clock_now));
            }
            // A manual clock that moves while we wait: look again soon.
            wake = wake.min(real_now + Duration::from_millis(50));
            // A wake from another thread ends the wait, with nothing.
            if self.woken.swap(false, Ordering::AcqRel) {
                return Ok(None);
            }
            self.notify.wait_past(seen, wake);
            if self.woken.swap(false, Ordering::AcqRel) {
                return Ok(None);
            }
        }
    }

    /// A handle another thread uses to end this viewer's
    /// [`next_outbound`](Self::next_outbound) wait at once (for example
    /// when it has inbound frames to hand over).
    pub fn waker(&self) -> ViewerWaker {
        ViewerWaker { notify: Arc::clone(&self.notify), woken: Arc::clone(&self.woken) }
    }

    /// The next frame if one is ready now.
    pub fn try_next_outbound(&mut self) -> Result<Option<ViewerOutbound>, AuthRevoked> {
        self.next_outbound(Duration::ZERO)
    }
}

impl<A: Authorizer> Drop for ViewerHandle<A> {
    fn drop(&mut self) {
        let core = Arc::clone(self.core());
        match self.format {
            WireFormat::Json => {
                core.emitter.json_subs.fetch_sub(1, Ordering::AcqRel);
            }
            #[cfg(feature = "wire")]
            WireFormat::K1 => {
                core.emitter.k1_subs.fetch_sub(1, Ordering::AcqRel);
            }
            WireFormat::Typed => {}
        }
        core.viewer_count.fetch_sub(1, Ordering::AcqRel);
        Core::detach_viewer(&core, self.id);
        #[cfg(feature = "osc-5377")]
        core.note_presence(osc_5377::PresenceReason::Detach);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fence_drops_over_credit_and_owes_one_snapshot() {
        let t0 = Instant::now();
        let mut f = SettleFence::arm(t0);
        assert!(f.is_active(t0));
        assert_eq!(decide_frame(false, true, UNACKED_FRAMES_MAX, 0), FrameFwd::DropFence);
        f.note_dropped();
        assert!(!f.on_deadline(t0 + Duration::from_millis(10)), "not yet");
        assert!(f.on_deadline(t0 + ATTACH_SETTLE_FENCE), "one snapshot owed");
        assert!(!f.on_deadline(t0 + ATTACH_SETTLE_FENCE * 2), "once");
        let mut g = SettleFence::arm(t0);
        assert!(!g.on_deadline(t0 + ATTACH_SETTLE_FENCE), "nothing dropped: nothing owed");
    }

    #[test]
    fn pacing_pauses_past_the_limit_and_resumes_on_ack() {
        assert_eq!(decide_frame(false, false, 0, 0), FrameFwd::Forward);
        assert!(trips_pause(false, UNACKED_FRAMES_MAX, 0));
        assert!(trips_pause(false, 1, UNACKED_BYTES_MAX));
        assert!(!trips_pause(true, UNACKED_FRAMES_MAX, 0), "never inside the fence");
        let mut p = PauseAck::default();
        assert_eq!(p.on_ack(true), AckCatchup::None);
        p.note_trip_pause();
        assert_eq!(p.on_ack(false), AckCatchup::StayPaused);
        assert_eq!(p.on_ack(true), AckCatchup::UnpauseQuiet, "nothing dropped: no snapshot");
        p.note_trip_pause();
        assert_eq!(decide_frame(p.is_paused(), false, 0, 0), FrameFwd::DropPaused);
        p.note_drop_paused();
        assert_eq!(p.on_ack(false), AckCatchup::Snapshot, "dropped: one snapshot");
        assert!(!p.is_paused());
        p.note_drop_paused();
        assert!(p.unpause_for_fence());
        assert_eq!(p.on_ack(true), AckCatchup::None, "the fence owes the snapshot instead");
    }

    #[test]
    fn json_messages_parse() {
        assert_eq!(ViewerInbound::from_json(r#"{"action":"input","text":"ls\r"}"#), Some(ViewerInbound::Input(b"ls\r".to_vec())));
        assert_eq!(ViewerInbound::from_json(r#"{"action":"resize","cols":80,"rows":24}"#), Some(ViewerInbound::Resize { cols: 80, rows: 24 }));
        assert_eq!(
            ViewerInbound::from_json(r#"{"action":"set_active","active":true}"#),
            Some(ViewerInbound::SetActive { active: true, cols: None, rows: None })
        );
        assert_eq!(ViewerInbound::from_json(r#"{"action":"set_mode","mode":"viewer"}"#), Some(ViewerInbound::SetMode { claimer: false }));
        assert_eq!(ViewerInbound::from_json(r#"{"action":"set_mode","mode":"pilot"}"#), None);
        assert_eq!(ViewerInbound::from_json(r#"{"action":"claim_pin","cols":80,"rows":24}"#), Some(ViewerInbound::ClaimPin { cols: 80, rows: 24 }));
        assert_eq!(ViewerInbound::from_json(r#"{"action":"ack","version":9}"#), Some(ViewerInbound::Ack { version: 9 }));
        assert_eq!(ViewerInbound::from_json(r#"{"action":"resync"}"#), Some(ViewerInbound::Resync));
        assert_eq!(ViewerInbound::from_json("not json"), None);
    }
}
