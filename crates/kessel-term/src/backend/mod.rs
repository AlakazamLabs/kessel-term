//! Where a session's PTY lives: a pluggable [`PtyBackend`].
//!
//! A backend starts programs on PTYs ([`PtyBackend::spawn`]) and, when it
//! keeps them in another process, lists and re-attaches the ones that
//! outlived their controller ([`PtyBackend::list`], [`PtyBackend::attach`]).
//! It hands the session two halves:
//!
//! - a [`PtyOutput`], read by the session's reader thread, that delivers the
//!   program's output with stream offsets, in order ([`OutputEvent`]);
//! - a [`PtyControl`], shared, for input, size, signals and metadata.
//!
//! Built in: `ptyd::PtydBackend` (a `kessel-ptyd` host; Unix, feature
//! `ptyd`), `local::LocalPtyBackend` (an in-process PTY; feature
//! `local-pty`) and [`fake::FakePtyBackend`] (in memory, for tests).

use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use crate::config::SessionId;
use crate::error::Error;

pub mod env;
pub mod fake;
#[cfg(all(feature = "local-pty", any(unix, windows)))]
pub mod local;
#[cfg(all(unix, feature = "ptyd"))]
pub mod ptyd;
#[cfg(feature = "local-pty")]
pub mod win_cmd;

/// How a program ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ExitStatus {
    /// Its exit code, if it exited.
    pub code: Option<i32>,
    /// The signal that ended it, if one did (Unix).
    pub signal: Option<i32>,
}

impl ExitStatus {
    /// Exited with `code`.
    pub fn code(code: i32) -> ExitStatus {
        ExitStatus { code: Some(code), signal: None }
    }

    /// Ended by `signal`.
    pub fn signal(signal: i32) -> ExitStatus {
        ExitStatus { code: None, signal: Some(signal) }
    }

    /// Exited with code 0.
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

impl fmt::Display for ExitStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.code, self.signal) {
            (Some(c), _) => write!(f, "exit code {c}"),
            (None, Some(s)) => write!(f, "signal {s}"),
            (None, None) => write!(f, "unknown exit"),
        }
    }
}

/// What to run.
#[derive(Debug, Clone)]
pub struct SpawnSpec {
    /// The program and its arguments. Empty: the backend's default shell.
    pub argv: Vec<String>,
    /// The environment. A backend that runs the program in another process
    /// (`ptyd::PtydBackend`) passes exactly this, nothing inherited; build
    /// it with [`env::child_env`]. The in-process backend layers it over the
    /// controller's own environment.
    pub env: Vec<(String, String)>,
    /// Working directory; `None`: the backend's.
    pub cwd: Option<PathBuf>,
    /// Terminal width.
    pub cols: u16,
    /// Terminal height.
    pub rows: u16,
    /// Opaque, non-secret data a hosting backend keeps with the session and
    /// returns from [`PtyBackend::list`] (what a new controller needs to
    /// adopt it). Never environment values, tokens or keys.
    pub meta: serde_json::Value,
}

impl SpawnSpec {
    /// `argv` on an 80×24 terminal with an empty environment.
    pub fn new<I, S>(argv: I) -> SpawnSpec
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        SpawnSpec { argv: argv.into_iter().map(Into::into).collect(), env: Vec::new(), cwd: None, cols: 80, rows: 24, meta: serde_json::Value::Null }
    }

    /// The same, at `cols`×`rows`.
    pub fn size(mut self, cols: u16, rows: u16) -> SpawnSpec {
        self.cols = cols;
        self.rows = rows;
        self
    }
}

/// One session a hosting backend keeps.
#[derive(Debug, Clone, PartialEq)]
pub struct HostedSession {
    /// Its id.
    pub id: SessionId,
    /// The program still runs (else it exited and the record waits to be
    /// collected).
    pub running: bool,
    /// The oldest stream offset the host still has.
    pub start: u64,
    /// One past the last byte the program wrote.
    pub end: u64,
    /// Terminal width.
    pub cols: u16,
    /// Terminal height.
    pub rows: u16,
    /// The spawn's (or the last update's) meta.
    pub meta: serde_json::Value,
    /// The program's pid, if known.
    pub pid: Option<i32>,
}

/// What a [`PtyOutput`] delivers, in this order: at most one `Gap`, the
/// backlog `Data` (written before the attach), one `Live`, live `Data`,
/// then `Exited` or `HostLost` (and nothing after).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputEvent {
    /// Bytes from `wanted` up to `first` are gone (the host's ring wrapped
    /// while nobody read). Also comes later, after a re-attach that lost
    /// bytes.
    Gap {
        /// The offset asked for.
        wanted: u64,
        /// The next offset delivered.
        first: u64,
    },
    /// Output at `offset` (of `bytes[0]`).
    Data {
        /// The stream offset of the first byte.
        offset: u64,
        /// The bytes.
        bytes: Vec<u8>,
    },
    /// Everything written before the attach was delivered; `next` is the
    /// first offset written after it.
    Live {
        /// The first live offset.
        next: u64,
    },
    /// The program exited and every byte it wrote was delivered.
    Exited(ExitStatus),
    /// The host is gone (or replaced this controller): the program's fate
    /// is unknown to this controller.
    HostLost(String),
}

/// The reading half of a PTY. Moved to the session's reader thread.
pub trait PtyOutput: Send + 'static {
    /// Block for the next event. After `Exited` or `HostLost` it is not
    /// called again.
    fn next(&mut self) -> Result<OutputEvent, Error>;
}

/// The controlling half of a PTY. Shared by the session's threads.
pub trait PtyControl: Send + Sync + 'static {
    /// Write input. May block while the program isn't reading (the
    /// session's writer thread calls it; nothing else waits on it).
    fn write(&self, bytes: &[u8]) -> Result<(), Error>;
    /// Set the terminal size.
    fn resize(&self, cols: u16, rows: u16) -> Result<(), Error>;
    /// End the program: a hangup to its process group, a kill after
    /// `grace`. Returns once it was reaped (or is known gone). Called at
    /// most once.
    fn kill(&self, grace: Duration) -> Result<(), Error>;
    /// The controller lets go without ending the program (a hosting
    /// backend keeps it for the next controller). The output half may stop
    /// delivering. The default does nothing.
    fn release(&self) {}
    /// Replace the meta a hosting backend keeps with the session. The
    /// default does nothing.
    fn update_meta(&self, _meta: &serde_json::Value) {}
    /// The program's pid, if known.
    fn pid(&self) -> Option<i32>;
}

/// A started (or re-attached) PTY.
pub struct SpawnedPty {
    /// The output half.
    pub output: Box<dyn PtyOutput>,
    /// The control half.
    pub control: std::sync::Arc<dyn PtyControl>,
    /// The size the PTY has now.
    pub cols: u16,
    /// The size the PTY has now.
    pub rows: u16,
    /// The meta the backend keeps with it.
    pub meta: serde_json::Value,
}

impl fmt::Debug for SpawnedPty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpawnedPty").field("cols", &self.cols).field("rows", &self.rows).field("pid", &self.control.pid()).finish_non_exhaustive()
    }
}

/// Where PTYs come from.
pub trait PtyBackend: Send + Sync + 'static {
    /// A short name for diagnostics (`"ptyd"`, `"local"`, `"fake"`).
    fn name(&self) -> &'static str;

    /// Start `spec` as session `id`, attached from its first byte.
    fn spawn(&self, id: &SessionId, spec: &SpawnSpec) -> Result<SpawnedPty, Error>;

    /// Sessions this backend keeps for a new controller. The default (a
    /// backend whose PTYs die with their controller) has none.
    fn list(&self) -> Result<Vec<HostedSession>, Error> {
        Ok(Vec::new())
    }

    /// Re-attach session `id` from stream offset `from` (bytes before the
    /// host's oldest are reported as a [`OutputEvent::Gap`]). A new attach
    /// ends any earlier one's output.
    fn attach(&self, _id: &SessionId, _from: u64) -> Result<SpawnedPty, Error> {
        Err(Error::Unsupported("this backend keeps no sessions to attach"))
    }
}
