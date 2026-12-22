//! An in-memory PTY host, for tests: no process, no PTY, no timing.
//!
//! [`FakePtyBackend`] behaves like a hosting backend (its sessions outlive
//! a controller and can be listed and re-attached, with a ring that drops
//! old output), and the test drives it: [`FakePtyBackend::output`] is what
//! the "program" writes, [`FakePtyBackend::input`] what it was sent,
//! [`FakePtyBackend::exit`] ends it, [`FakePtyBackend::stall_input`] makes
//! it stop reading, [`FakePtyBackend::lose_host`] makes the host vanish.
//! Clones share the same host.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::{Condvar, Mutex};

use super::{ExitStatus, HostedSession, OutputEvent, PtyBackend, PtyControl, PtyOutput, SpawnSpec, SpawnedPty};
use crate::config::SessionId;
use crate::error::Error;

#[derive(Debug, Default)]
struct FakeSession {
    /// Ring contents: bytes from `start` to `end`.
    ring: Vec<u8>,
    start: u64,
    cols: u16,
    rows: u16,
    meta: serde_json::Value,
    exit: Option<ExitStatus>,
    input: Vec<u8>,
    resizes: Vec<(u16, u16)>,
    /// Bumped by every attach: an older output sees it and ends.
    attach_gen: u64,
    stalled: bool,
    killed: bool,
    pid: i32,
}

impl FakeSession {
    fn end(&self) -> u64 {
        self.start + self.ring.len() as u64
    }
}

#[derive(Debug, Default)]
struct Host {
    sessions: HashMap<SessionId, FakeSession>,
    lost: bool,
    next_pid: i32,
    ring_cap: usize,
}

#[derive(Debug, Default)]
struct Shared {
    host: Mutex<Host>,
    cv: Condvar,
}

/// The in-memory host. See the module docs.
#[derive(Debug, Clone)]
pub struct FakePtyBackend {
    shared: Arc<Shared>,
}

impl Default for FakePtyBackend {
    fn default() -> Self {
        FakePtyBackend::new()
    }
}

impl FakePtyBackend {
    /// A host with a 4 MiB ring per session.
    pub fn new() -> FakePtyBackend {
        let shared = Shared::default();
        shared.host.lock().ring_cap = 4 << 20;
        shared.host.lock().next_pid = 1000;
        FakePtyBackend { shared: Arc::new(shared) }
    }

    /// Keep at most `bytes` of each session's output (older output falls
    /// out of the ring, and an attach from before it reports a gap).
    pub fn set_ring_capacity(&self, bytes: usize) {
        self.shared.host.lock().ring_cap = bytes.max(1);
    }

    /// The program of session `id` writes `bytes`.
    pub fn output(&self, id: &SessionId, bytes: &[u8]) {
        let mut h = self.shared.host.lock();
        let cap = h.ring_cap;
        let s = h.sessions.get_mut(id).expect("fake: no such session");
        assert!(s.exit.is_none(), "fake: the program has exited");
        s.ring.extend_from_slice(bytes);
        if s.ring.len() > cap {
            let drop = s.ring.len() - cap;
            s.ring.drain(..drop);
            s.start += drop as u64;
        }
        drop(h);
        self.shared.cv.notify_all();
    }

    /// The program of session `id` exits.
    pub fn exit(&self, id: &SessionId, status: ExitStatus) {
        let mut h = self.shared.host.lock();
        if let Some(s) = h.sessions.get_mut(id) {
            s.exit.get_or_insert(status);
        }
        drop(h);
        self.shared.cv.notify_all();
    }

    /// Everything session `id`'s program was sent.
    pub fn input(&self, id: &SessionId) -> Vec<u8> {
        self.shared.host.lock().sessions.get(id).map(|s| s.input.clone()).unwrap_or_default()
    }

    /// Clear what session `id`'s program was sent so far.
    pub fn clear_input(&self, id: &SessionId) {
        if let Some(s) = self.shared.host.lock().sessions.get_mut(id) {
            s.input.clear();
        }
    }

    /// Wait until session `id`'s program was sent something containing
    /// `needle` (or `timeout` passes); returns whether it was.
    pub fn wait_input(&self, id: &SessionId, needle: &[u8], timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let mut h = self.shared.host.lock();
        loop {
            if h.sessions.get(id).is_some_and(|s| s.input.windows(needle.len().max(1)).any(|w| w == needle)) {
                return true;
            }
            if self.shared.cv.wait_until(&mut h, deadline).timed_out() {
                return false;
            }
        }
    }

    /// The sizes session `id` was resized to, in order.
    pub fn resizes(&self, id: &SessionId) -> Vec<(u16, u16)> {
        self.shared.host.lock().sessions.get(id).map(|s| s.resizes.clone()).unwrap_or_default()
    }

    /// Session `id`'s size now.
    pub fn size(&self, id: &SessionId) -> Option<(u16, u16)> {
        self.shared.host.lock().sessions.get(id).map(|s| (s.cols, s.rows))
    }

    /// Session `id`'s meta now.
    pub fn meta(&self, id: &SessionId) -> Option<serde_json::Value> {
        self.shared.host.lock().sessions.get(id).map(|s| s.meta.clone())
    }

    /// The program stops (`true`) or resumes (`false`) reading its input:
    /// writes block meanwhile.
    pub fn stall_input(&self, id: &SessionId, stalled: bool) {
        if let Some(s) = self.shared.host.lock().sessions.get_mut(id) {
            s.stalled = stalled;
        }
        self.shared.cv.notify_all();
    }

    /// Whether session `id` was killed through its control.
    pub fn was_killed(&self, id: &SessionId) -> bool {
        self.shared.host.lock().sessions.get(id).is_some_and(|s| s.killed)
    }

    /// The host vanishes: every output reports [`OutputEvent::HostLost`].
    pub fn lose_host(&self) {
        self.shared.host.lock().lost = true;
        self.shared.cv.notify_all();
    }

    fn attach_at(&self, id: &SessionId, from: u64) -> Result<SpawnedPty, Error> {
        let mut h = self.shared.host.lock();
        if h.lost {
            return Err(Error::Backend("fake host is gone".into()));
        }
        let s = h.sessions.get_mut(id).ok_or_else(|| Error::Backend(format!("fake: no session {id}")))?;
        if from > s.end() {
            return Err(Error::Backend(format!("fake: offset {from} is past the end {}", s.end())));
        }
        s.attach_gen += 1;
        let out = FakeOutput { shared: Arc::clone(&self.shared), id: id.clone(), gen: s.attach_gen, pos: from, end_at_attach: s.end(), live_told: false };
        let control = FakeControl { shared: Arc::clone(&self.shared), id: id.clone(), pid: s.pid };
        let (cols, rows, meta) = (s.cols, s.rows, s.meta.clone());
        drop(h);
        self.shared.cv.notify_all();
        Ok(SpawnedPty { output: Box::new(out), control: Arc::new(control), cols, rows, meta })
    }
}

impl PtyBackend for FakePtyBackend {
    fn name(&self) -> &'static str {
        "fake"
    }

    fn spawn(&self, id: &SessionId, spec: &SpawnSpec) -> Result<SpawnedPty, Error> {
        {
            let mut h = self.shared.host.lock();
            if h.lost {
                return Err(Error::Backend("fake host is gone".into()));
            }
            if h.sessions.contains_key(id) {
                return Err(Error::Backend(format!("fake: session {id} exists")));
            }
            h.next_pid += 1;
            let pid = h.next_pid;
            h.sessions
                .insert(id.clone(), FakeSession { cols: spec.cols.max(1), rows: spec.rows.max(1), meta: spec.meta.clone(), pid, ..FakeSession::default() });
        }
        self.attach_at(id, 0)
    }

    fn list(&self) -> Result<Vec<HostedSession>, Error> {
        let h = self.shared.host.lock();
        if h.lost {
            return Err(Error::Backend("fake host is gone".into()));
        }
        let mut v: Vec<HostedSession> = h
            .sessions
            .iter()
            .map(|(id, s)| HostedSession {
                id: id.clone(),
                running: s.exit.is_none(),
                start: s.start,
                end: s.end(),
                cols: s.cols,
                rows: s.rows,
                meta: s.meta.clone(),
                pid: Some(s.pid),
            })
            .collect();
        v.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(v)
    }

    fn attach(&self, id: &SessionId, from: u64) -> Result<SpawnedPty, Error> {
        self.attach_at(id, from)
    }
}

struct FakeOutput {
    shared: Arc<Shared>,
    id: SessionId,
    gen: u64,
    pos: u64,
    end_at_attach: u64,
    live_told: bool,
}

impl PtyOutput for FakeOutput {
    fn next(&mut self) -> Result<OutputEvent, Error> {
        let mut h = self.shared.host.lock();
        loop {
            if h.lost {
                return Ok(OutputEvent::HostLost("fake host is gone".into()));
            }
            let Some(s) = h.sessions.get(&self.id) else {
                return Ok(OutputEvent::HostLost("fake: the session is gone".into()));
            };
            if s.attach_gen != self.gen {
                // A newer attach took over: this controller's stream ends.
                return Ok(OutputEvent::HostLost("fake: replaced by a newer attach".into()));
            }
            if self.pos < s.start {
                // The ring wrapped past what this stream still wanted.
                let (wanted, first) = (self.pos, s.start);
                self.pos = first;
                return Ok(OutputEvent::Gap { wanted, first });
            }
            if !self.live_told && self.pos >= self.end_at_attach {
                self.live_told = true;
                return Ok(OutputEvent::Live { next: self.pos });
            }
            if self.pos < s.end() {
                let from = (self.pos - s.start) as usize;
                let mut to = s.ring.len();
                // Backlog stops exactly at the attach-time end.
                if self.pos < self.end_at_attach {
                    to = to.min((self.end_at_attach - s.start) as usize);
                }
                let bytes = s.ring[from..to].to_vec();
                let offset = self.pos;
                self.pos += bytes.len() as u64;
                return Ok(OutputEvent::Data { offset, bytes });
            }
            if let Some(st) = s.exit {
                return Ok(OutputEvent::Exited(st));
            }
            self.shared.cv.wait(&mut h);
        }
    }
}

struct FakeControl {
    shared: Arc<Shared>,
    id: SessionId,
    pid: i32,
}

impl PtyControl for FakeControl {
    fn write(&self, bytes: &[u8]) -> Result<(), Error> {
        let mut h = self.shared.host.lock();
        loop {
            if h.lost {
                return Err(Error::Backend("fake host is gone".into()));
            }
            let s = h.sessions.get_mut(&self.id).ok_or(Error::Closed)?;
            if s.exit.is_some() {
                return Err(Error::Closed);
            }
            if !s.stalled {
                s.input.extend_from_slice(bytes);
                drop(h);
                self.shared.cv.notify_all();
                return Ok(());
            }
            self.shared.cv.wait(&mut h);
        }
    }

    fn resize(&self, cols: u16, rows: u16) -> Result<(), Error> {
        let mut h = self.shared.host.lock();
        let s = h.sessions.get_mut(&self.id).ok_or(Error::Closed)?;
        s.cols = cols;
        s.rows = rows;
        s.resizes.push((cols, rows));
        Ok(())
    }

    fn kill(&self, _grace: Duration) -> Result<(), Error> {
        let mut h = self.shared.host.lock();
        if let Some(s) = h.sessions.get_mut(&self.id) {
            s.killed = true;
            // SIGHUP.
            s.exit.get_or_insert(ExitStatus::signal(1));
        }
        drop(h);
        self.shared.cv.notify_all();
        Ok(())
    }

    fn release(&self) {
        // The controller let go: end its output, as a new attach would.
        if let Some(s) = self.shared.host.lock().sessions.get_mut(&self.id) {
            s.attach_gen += 1;
        }
        self.shared.cv.notify_all();
    }

    fn update_meta(&self, meta: &serde_json::Value) {
        if let Some(s) = self.shared.host.lock().sessions.get_mut(&self.id) {
            s.meta = meta.clone();
        }
    }

    fn pid(&self) -> Option<i32> {
        Some(self.pid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(s: &str) -> SessionId {
        SessionId::new(s).unwrap()
    }

    fn drain(out: &mut Box<dyn PtyOutput>, n: usize) -> Vec<OutputEvent> {
        (0..n).map(|_| out.next().unwrap()).collect()
    }

    #[test]
    fn a_fresh_spawn_is_live_then_streams_then_exits() {
        let b = FakePtyBackend::new();
        let mut p = b.spawn(&id("a"), &SpawnSpec::new(["sh"])).unwrap();
        assert_eq!(p.output.next().unwrap(), OutputEvent::Live { next: 0 });
        b.output(&id("a"), b"hi");
        assert_eq!(p.output.next().unwrap(), OutputEvent::Data { offset: 0, bytes: b"hi".to_vec() });
        b.exit(&id("a"), ExitStatus::code(3));
        assert_eq!(p.output.next().unwrap(), OutputEvent::Exited(ExitStatus::code(3)));
    }

    #[test]
    fn an_attach_replays_the_backlog_then_goes_live_and_reports_a_gap() {
        let b = FakePtyBackend::new();
        b.set_ring_capacity(4);
        let first = b.spawn(&id("a"), &SpawnSpec::new(["sh"])).unwrap();
        b.output(&id("a"), b"abcdef");
        let mut q = b.attach(&id("a"), 0).unwrap();
        let ev = drain(&mut q.output, 3);
        assert_eq!(ev[0], OutputEvent::Gap { wanted: 0, first: 2 });
        assert_eq!(ev[1], OutputEvent::Data { offset: 2, bytes: b"cdef".to_vec() });
        assert_eq!(ev[2], OutputEvent::Live { next: 6 });
        let mut old = first;
        assert!(matches!(old.output.next().unwrap(), OutputEvent::HostLost(_)), "the older attach ended");
    }

    #[test]
    fn input_resize_meta_and_kill() {
        let b = FakePtyBackend::new();
        let p = b.spawn(&id("a"), &SpawnSpec::new(["sh"]).size(100, 30)).unwrap();
        assert_eq!((p.cols, p.rows), (100, 30));
        p.control.write(b"ls\r").unwrap();
        assert_eq!(b.input(&id("a")), b"ls\r");
        p.control.resize(90, 20).unwrap();
        assert_eq!(b.resizes(&id("a")), vec![(90, 20)]);
        p.control.update_meta(&serde_json::json!({"k": 1}));
        assert_eq!(b.list().unwrap()[0].meta, serde_json::json!({"k": 1}));
        p.control.kill(Duration::ZERO).unwrap();
        assert!(b.was_killed(&id("a")));
        assert!(p.control.write(b"x").is_err());
    }
}
