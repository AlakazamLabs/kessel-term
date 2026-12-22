//! Sessions hosted by a `kessel-ptyd` PTY host ([`kessel_pty`]): the
//! programs run in the host's process, so they outlive this controller,
//! and a new controller lists them and re-attaches where the last one left
//! off.
//!
//! One [`PtydBackend`] holds the owner connection to one host (one state
//! home) and shares it between all its sessions. When a stream ends while
//! its program still runs (an overrun, another attach, the host replacing
//! its own binary in place), the session's reader attaches again at the
//! next unread byte, reconnecting first when the owner connection went
//! with it; bytes the host no longer has come as a gap. A host that is
//! gone, or a newer owner that replaced this one, ends the session's
//! stream with [`OutputEvent::HostLost`].

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kessel_pty::host::{self as kp, Event, Host, SessionKey};
use parking_lot::Mutex;

use super::{ExitStatus, HostedSession, OutputEvent, PtyBackend, PtyControl, PtyOutput, SpawnSpec, SpawnedPty};
use crate::config::SessionId;
use crate::error::Error;

/// How long a reader keeps trying to attach again after its stream ended
/// while the program runs (a host replacing its binary takes a moment).
const REATTACH_WAIT: Duration = Duration::from_secs(25);

fn err(e: kp::Error) -> Error {
    Error::Backend(e.to_string())
}

struct Owner {
    config: HostConfig,
    /// The connection and how many times it was replaced.
    host: Mutex<(Host, u64)>,
}

/// A `kessel-ptyd` host as a [`PtyBackend`]. Clones share the connection.
#[derive(Clone)]
pub struct PtydBackend {
    owner: Arc<Owner>,
}

impl std::fmt::Debug for PtydBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PtydBackend").field("home", &self.owner.config.home).finish_non_exhaustive()
    }
}

impl PtydBackend {
    /// Connect to the host for `config.home`, launching `config.helper`
    /// when none runs.
    pub fn connect_or_launch(config: HostConfig) -> Result<PtydBackend, Error> {
        let host = Host::connect_or_launch(&config).map_err(err)?;
        Ok(PtydBackend { owner: Arc::new(Owner { config, host: Mutex::new((host, 0)) }) })
    }

    /// Connect to the host already running for `config.home` (never
    /// launches one).
    pub fn connect_existing(config: HostConfig) -> Result<PtydBackend, Error> {
        let host = Host::connect_existing(&config).map_err(err)?;
        Ok(PtydBackend { owner: Arc::new(Owner { config, host: Mutex::new((host, 0)) }) })
    }

    /// The owner connection now (for what this crate doesn't wrap:
    /// shutting the host down, its stats, an in-place upgrade).
    pub fn host(&self) -> Host {
        self.owner.host.lock().0.clone()
    }

    fn current(&self) -> (Host, u64) {
        let g = self.owner.host.lock();
        (g.0.clone(), g.1)
    }

    /// Connect again, unless another session already did since `seen`.
    fn reconnect(&self, seen: u64) -> Result<(Host, u64), Error> {
        let mut g = self.owner.host.lock();
        if g.1 != seen {
            return Ok((g.0.clone(), g.1));
        }
        let host = Host::connect_existing(&self.owner.config).map_err(err)?;
        g.0 = host;
        g.1 += 1;
        Ok((g.0.clone(), g.1))
    }

    fn attach_key(&self, key: SessionKey, from: u64, cols: u16, rows: u16, meta: serde_json::Value) -> Result<SpawnedPty, Error> {
        let (host, gen) = self.current();
        let stream = host.attach(&key, from).map_err(err)?;
        let input: Slot = Arc::new(Mutex::new(Some(Arc::new(Mutex::new(stream.input().map_err(err)?)))));
        let released = Arc::new(AtomicBool::new(false));
        let output =
            PtydOutput { backend: self.clone(), key: key.clone(), stream, gen, input: Arc::clone(&input), released: Arc::clone(&released), live_told: false };
        let control = PtydControl { backend: self.clone(), key, input, released };
        Ok(SpawnedPty { output: Box::new(output), control: Arc::new(control), cols, rows, meta })
    }
}

impl PtyBackend for PtydBackend {
    fn name(&self) -> &'static str {
        "ptyd"
    }

    fn spawn(&self, id: &SessionId, spec: &SpawnSpec) -> Result<SpawnedPty, Error> {
        let kid = kp::SessionId::new(id.as_str()).map_err(err)?;
        let mut ks = kp::SpawnSpec::new(spec.argv.clone());
        ks.env = spec.env.clone();
        ks.cwd = spec.cwd.clone();
        ks.cols = spec.cols.max(1);
        ks.rows = spec.rows.max(1);
        ks.meta = spec.meta.clone();
        if ks.argv.is_empty() {
            ks.argv = super::env::default_shell_argv(&super::env::ShellUser::from_env());
        }
        let key = self.current().0.spawn(&kid, &ks).map_err(err)?;
        self.attach_key(key, 0, ks.cols, ks.rows, ks.meta)
    }

    fn list(&self) -> Result<Vec<HostedSession>, Error> {
        let list = self.current().0.list().map_err(err)?;
        Ok(list
            .into_iter()
            .filter_map(|s| {
                Some(HostedSession {
                    id: SessionId::new(s.key.id().as_str()).ok()?,
                    running: matches!(s.state, kp::RunState::Running),
                    start: s.start,
                    end: s.end,
                    cols: s.cols,
                    rows: s.rows,
                    meta: s.meta,
                    pid: Some(s.key.pid()),
                })
            })
            .collect())
    }

    fn attach(&self, id: &SessionId, from: u64) -> Result<SpawnedPty, Error> {
        let kid = kp::SessionId::new(id.as_str()).map_err(err)?;
        let status = self.current().0.find(&kid).map_err(err)?.ok_or_else(|| Error::Backend(format!("the host has no session {id}")))?;
        self.attach_key(status.key, from, status.cols, status.rows, status.meta)
    }
}

/// The current stream's input. The outer lock is only ever held to swap or
/// clone the handle; a write holds the inner one (the writer thread is its
/// only user), so a write blocked on a program that stopped reading never
/// holds up a re-attach or a release.
type Slot = Arc<Mutex<Option<Arc<Mutex<kp::Input>>>>>;

struct PtydOutput {
    backend: PtydBackend,
    key: SessionKey,
    stream: kp::Stream,
    /// The connection generation the stream was attached under.
    gen: u64,
    input: Slot,
    released: Arc<AtomicBool>,
    live_told: bool,
}

impl PtydOutput {
    /// The stream ended while the program may run: attach again at `next`.
    fn reattach(&mut self, next: u64) -> Result<(), String> {
        let deadline = Instant::now().checked_add(REATTACH_WAIT).unwrap_or_else(Instant::now);
        let mut pause = Duration::from_millis(10);
        loop {
            if self.released.load(Ordering::Acquire) {
                return Err("released".into());
            }
            let (host, gen) = self.backend.current();
            let res = if gen == self.gen { host.attach(&self.key, next) } else { Err(kp::Error::Unavailable("reconnected".into())) };
            match res {
                Ok(s) => {
                    // A release that raced this attach wins: the new stream
                    // goes (ending it), and so does this reader.
                    if self.released.load(Ordering::Acquire) {
                        drop(s);
                        return Err("released".into());
                    }
                    *self.input.lock() = s.input().ok().map(|i| Arc::new(Mutex::new(i)));
                    self.stream = s;
                    return Ok(());
                }
                Err(kp::Error::Evicted) => {
                    // Another session of this backend reconnected (which
                    // evicts the connection this one used): use the new one.
                    if self.backend.current().1 != self.gen {
                        continue;
                    }
                    return Err("replaced by a newer owner".into());
                }
                Err(e @ (kp::Error::Unavailable(_) | kp::Error::UnknownOutcome(_))) => {
                    // The owner connection may have gone with the stream (an
                    // in-place upgrade): connect again (once per generation,
                    // shared by every session) and retry.
                    if gen != self.gen {
                        self.gen = gen;
                        continue;
                    }
                    match self.backend.reconnect(self.gen) {
                        Ok((_, g)) => self.gen = g,
                        Err(re) => log::debug!("reattach {}: reconnect: {re}", self.key.id()),
                    }
                    if Instant::now() + pause >= deadline {
                        return Err(format!("no attach held: {e}"));
                    }
                    std::thread::sleep(pause);
                    pause = (pause * 2).min(Duration::from_millis(500));
                }
                // Refused, a limit, no continuity, a future offset: no retry
                // or reconnect helps (and a reconnect would evict this
                // backend's own connection, ending its other sessions).
                Err(e) => return Err(e.to_string()),
            }
        }
    }
}

impl PtyOutput for PtydOutput {
    fn next(&mut self) -> Result<OutputEvent, Error> {
        loop {
            match self.stream.next_event() {
                Ok(Some(Event::Gap { wanted, first })) => return Ok(OutputEvent::Gap { wanted, first }),
                Ok(Some(Event::Output { offset, bytes, .. })) => return Ok(OutputEvent::Data { offset, bytes }),
                Ok(Some(Event::Live { next })) => {
                    // A stream attached again goes live again: one Live.
                    if !self.live_told {
                        self.live_told = true;
                        return Ok(OutputEvent::Live { next });
                    }
                }
                Ok(Some(Event::Exited { status, .. })) => {
                    let (host, _) = self.backend.current();
                    if let Err(e) = host.ack_exit(&self.key) {
                        log::debug!("ack_exit {}: {e}", self.key.id());
                    }
                    return Ok(OutputEvent::Exited(ExitStatus { code: status.code, signal: status.signal }));
                }
                Ok(Some(Event::Detached { next })) => {
                    if let Err(why) = self.reattach(next) {
                        return Ok(OutputEvent::HostLost(why));
                    }
                }
                Ok(None) => return Ok(OutputEvent::HostLost("the stream ended".into())),
                Err(kp::Error::Evicted) if self.backend.current().1 == self.gen => {
                    return Ok(OutputEvent::HostLost("replaced by a newer owner".into()));
                }
                Err(e) => {
                    let next = self.stream.next_offset();
                    if let Err(why) = self.reattach(next) {
                        return Ok(OutputEvent::HostLost(format!("{e}; {why}")));
                    }
                }
            }
        }
    }
}

struct PtydControl {
    backend: PtydBackend,
    key: SessionKey,
    input: Slot,
    released: Arc<AtomicBool>,
}

impl PtyControl for PtydControl {
    fn write(&self, bytes: &[u8]) -> Result<(), Error> {
        let input = self.input.lock().clone();
        match input {
            Some(i) => i.lock().send(bytes).map_err(err),
            None => Err(Error::Closed),
        }
    }

    fn resize(&self, cols: u16, rows: u16) -> Result<(), Error> {
        self.backend.current().0.resize(&self.key, cols, rows).map_err(err)
    }

    fn kill(&self, grace: Duration) -> Result<(), Error> {
        self.backend.current().0.kill(&self.key, grace).map_err(err)
    }

    fn release(&self) {
        if self.released.swap(true, Ordering::AcqRel) {
            return;
        }
        *self.input.lock() = None;
        // End this controller's stream (a new attach ends the previous one)
        // so its reader stops and a write blocked on it fails; the program
        // keeps running. Attached at the live end: nothing is copied.
        let host = self.backend.current().0;
        let end = host.status(&self.key).map(|s| s.end).unwrap_or(0);
        if let Ok(s) = host.attach(&self.key, end) {
            drop(s);
        }
    }

    fn update_meta(&self, meta: &serde_json::Value) {
        if let Err(e) = self.backend.current().0.update_meta(&self.key, meta.clone()) {
            log::debug!("update_meta {}: {e}", self.key.id());
        }
    }

    fn pid(&self) -> Option<i32> {
        Some(self.key.pid())
    }
}

/// Re-exported for embedders: the host's configuration, takeover policy and
/// names.
pub use kessel_pty::host::{HostConfig, Takeover};
pub use kessel_pty::Names;
