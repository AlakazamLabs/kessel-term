//! An in-process PTY (feature `local-pty`): a Unix PTY or a Windows ConPTY
//! from `alacritty_terminal`'s `tty`, read by a thread of its own. The
//! program ends with this process (nothing to list or re-attach); on
//! Windows it is the backend to use.
//!
//! On Windows a program named by its bare name is found the way a shell
//! would (`PATHEXT`, npm `.cmd` shims, `cmd.exe` built-ins) before ConPTY
//! starts it ([`super::win_cmd`]); one whose arguments can't be passed to
//! `cmd.exe` safely is refused.
//!
//! The crate's only `unsafe` code is here, at three sites: registering the
//! PTY with the poller (a guard deregisters it on every way out, panics
//! included, before the PTY is dropped), and on Unix signalling the
//! program's process group and setting the terminal size (`TIOCSWINSZ`,
//! whose failure is logged; `alacritty_terminal`'s own resize would end the
//! process).
//!
//! Input is bounded here too ([`LOCAL_INPUT_CAP`]): a write waits while that
//! much is queued for a program that isn't reading, so the session's own
//! input budget fills and refuses more.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

#[cfg(windows)]
use alacritty_terminal::event::OnResize;
use alacritty_terminal::event::WindowSize;
use alacritty_terminal::tty::{self, ChildEvent, EventedPty, EventedReadWrite, Options, Shell};
use parking_lot::{Condvar, Mutex};
use polling::{Event, Events, PollMode, Poller};

use super::{ExitStatus, OutputEvent, PtyBackend, PtyControl, PtyOutput, SpawnSpec, SpawnedPty};
use crate::config::SessionId;
use crate::error::Error;

#[cfg(unix)]
const RW_TOKEN: usize = 0;
#[cfg(unix)]
const CHILD_TOKEN: usize = 1;
#[cfg(windows)]
const RW_TOKEN: usize = tty::PTY_READ_WRITE_TOKEN;
#[cfg(windows)]
const CHILD_TOKEN: usize = tty::PTY_CHILD_EVENT_TOKEN;

/// In-process PTYs.
#[derive(Debug, Clone, Copy, Default)]
pub struct LocalPtyBackend;

impl LocalPtyBackend {
    /// The backend.
    pub fn new() -> LocalPtyBackend {
        LocalPtyBackend
    }
}

enum Cmd {
    Input(Vec<u8>),
    Resize(u16, u16),
    Kill(Duration),
}

fn window(cols: u16, rows: u16) -> WindowSize {
    // Headless: no pixel metrics; programs that ask get a stand-in cell.
    WindowSize { num_cols: cols.max(1), num_lines: rows.max(1), cell_width: 10, cell_height: 20 }
}

#[cfg(unix)]
fn status_of(st: Option<std::process::ExitStatus>) -> ExitStatus {
    use std::os::unix::process::ExitStatusExt;
    match st {
        Some(s) => ExitStatus { code: s.code(), signal: s.signal() },
        None => ExitStatus::default(),
    }
}

#[cfg(not(unix))]
fn status_of(st: Option<std::process::ExitStatus>) -> ExitStatus {
    ExitStatus { code: st.and_then(|s| s.code()), signal: None }
}

/// Signal the program's process group (the child is its session leader, so
/// its group is its pid: never the controller's).
#[cfg(unix)]
fn signal_group(pid: i32, sig: libc::c_int) {
    if pid <= 0 {
        return;
    }
    // SAFETY: killpg has no memory preconditions; the group is the child's
    // own (setsid), never ours.
    #[allow(unsafe_code)]
    let rc = unsafe { libc::killpg(pid, sig) };
    if rc != 0 {
        log::debug!("killpg({pid}, {sig}): {}", io::Error::last_os_error());
    }
}

struct Exit {
    done: Mutex<bool>,
    cv: Condvar,
}

/// Input bytes the PTY thread may hold for the program before a write
/// waits.
pub const LOCAL_INPUT_CAP: usize = 1 << 20;

/// Input queued between the writers and the PTY thread.
struct InputGate {
    queued: Mutex<(usize, bool)>,
    cv: Condvar,
}

impl InputGate {
    /// Wait for room, then count `n` bytes in. False once the PTY closed.
    fn admit(&self, n: usize) -> bool {
        let mut g = self.queued.lock();
        while !g.1 && g.0 > 0 && g.0 + n > LOCAL_INPUT_CAP {
            self.cv.wait(&mut g);
        }
        if g.1 {
            return false;
        }
        g.0 += n;
        true
    }

    fn written(&self, n: usize) {
        let mut g = self.queued.lock();
        g.0 = g.0.saturating_sub(n);
        drop(g);
        self.cv.notify_all();
    }

    fn close(&self) {
        let mut g = self.queued.lock();
        g.1 = true;
        g.0 = 0;
        drop(g);
        self.cv.notify_all();
    }
}

/// Marks the PTY thread done however it ends (panics included).
struct DoneGuard(Arc<Exit>, Arc<InputGate>);

impl Drop for DoneGuard {
    fn drop(&mut self) {
        self.1.close();
        *self.0.done.lock() = true;
        self.0.cv.notify_all();
    }
}

fn pid_of(raw: u32) -> Option<i32> {
    i32::try_from(raw).ok().filter(|&p| p > 1)
}

impl PtyBackend for LocalPtyBackend {
    fn name(&self) -> &'static str {
        "local"
    }

    fn spawn(&self, id: &SessionId, spec: &SpawnSpec) -> Result<SpawnedPty, Error> {
        let mut env: HashMap<String, String> = spec.env.iter().cloned().collect();
        env.entry("TERM".into()).or_insert_with(|| "xterm-256color".into());
        env.entry("COLORTERM".into()).or_insert_with(|| "truecolor".into());
        let shell = match spec.argv.split_first() {
            Some((program, args)) => Some(shell_for(program, args, &env)?),
            None => None,
        };
        #[cfg(windows)]
        let (shell, escape_args) = match shell {
            Some((s, escape)) => (Some(s), escape),
            None => (None, true),
        };
        #[cfg(not(windows))]
        let shell = shell.map(|(s, _)| s);
        let opts = Options {
            shell,
            working_directory: spec.cwd.clone(),
            drain_on_exit: true,
            env,
            #[cfg(windows)]
            escape_args,
        };
        let size = crate::screen::TermSize::new(spec.cols as usize, spec.rows as usize);
        let (cols, rows) = (size.cols as u16, size.rows as u16);
        let pty = tty::new(&opts, window(cols, rows), 0).map_err(|e| Error::Backend(format!("pty: {e}")))?;
        #[cfg(unix)]
        let pid = pid_of(pty.child().id());
        #[cfg(windows)]
        let pid = pty.child_watcher().pid().and_then(|p| pid_of(p.get()));
        let poller = Arc::new(Poller::new().map_err(|e| Error::Backend(format!("poller: {e}")))?);
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (out_tx, out_rx) = mpsc::channel();
        let exit = Arc::new(Exit { done: Mutex::new(false), cv: Condvar::new() });
        let gate = Arc::new(InputGate { queued: Mutex::new((0, false)), cv: Condvar::new() });
        let io = Io {
            pty: Some(pty),
            registered: false,
            poller: Arc::clone(&poller),
            cmds: cmd_rx,
            out: out_tx,
            wq: VecDeque::new(),
            gate: Arc::clone(&gate),
            pos: 0,
            pid,
            kill_at: None,
            hung_up: false,
        };
        let guard = DoneGuard(Arc::clone(&exit), Arc::clone(&gate));
        std::thread::Builder::new()
            .name(format!("kt-local {id}"))
            .spawn(move || {
                let _guard = guard;
                io.run();
            })
            .map_err(Error::Io)?;
        let control = LocalControl { cmds: Mutex::new(cmd_tx), poller, pid, exit, gate, killed: AtomicBool::new(false) };
        Ok(SpawnedPty { output: Box::new(LocalOutput { rx: out_rx, ended: false }), control: Arc::new(control), cols, rows, meta: spec.meta.clone() })
    }
}

/// What to start for `program args`, and (Windows) whether ConPTY should
/// escape the arguments.
#[cfg(windows)]
fn shell_for(program: &str, args: &[String], env: &HashMap<String, String>) -> Result<(Shell, bool), Error> {
    // Windows names are case-insensitive: `PATH`, `Path`, `path`.
    let path = env.iter().find(|(k, _)| k.eq_ignore_ascii_case("PATH")).map(|(_, v)| v.clone()).or_else(|| std::env::var("PATH").ok()).unwrap_or_default();
    let (p, a) = super::win_cmd::resolve_spawn(program, args, &path).map_err(|e| Error::Backend(e.to_string()))?;
    let (p, a, escape) = super::win_cmd::conpty_command(&p, &a);
    Ok((Shell::new(p, a), escape))
}

#[cfg(not(windows))]
fn shell_for(program: &str, args: &[String], _env: &HashMap<String, String>) -> Result<(Shell, bool), Error> {
    Ok((Shell::new(program.to_string(), args.to_vec()), true))
}

struct Io {
    pty: Option<tty::Pty>,
    /// A registration was attempted (it may have half succeeded).
    registered: bool,
    poller: Arc<Poller>,
    cmds: mpsc::Receiver<Cmd>,
    out: mpsc::Sender<OutputEvent>,
    wq: VecDeque<u8>,
    gate: Arc<InputGate>,
    pos: u64,
    #[cfg_attr(not(unix), allow(dead_code))]
    pid: Option<i32>,
    kill_at: Option<Instant>,
    /// The program's side of the PTY hung up (EOF or EIO): stop reading,
    /// wait for its exit.
    hung_up: bool,
}

/// However the PTY thread ends (a return, a panic), the PTY is taken out
/// of the poller before it is dropped, so no descriptor the poller still
/// watches is closed or reused.
impl Drop for Io {
    fn drop(&mut self) {
        if let Some(mut pty) = self.pty.take() {
            if self.registered {
                // Both sources, each on its own: a half registration leaves
                // one; deleting the one that isn't there just errs.
                let _ = pty.deregister(&self.poller);
            }
            drop(pty);
        }
    }
}

/// Set the terminal size without `alacritty_terminal`'s resize, which ends
/// the process when the ioctl fails.
#[cfg(unix)]
fn set_winsize(pty: &tty::Pty, cols: u16, rows: u16) {
    use std::os::fd::AsRawFd;
    let ws = libc::winsize { ws_row: rows.max(1), ws_col: cols.max(1), ws_xpixel: cols.max(1).saturating_mul(10), ws_ypixel: rows.max(1).saturating_mul(20) };
    // SAFETY: TIOCSWINSZ reads one `winsize` from a valid pointer on the
    // PTY's own open descriptor.
    #[allow(unsafe_code)]
    let rc = unsafe { libc::ioctl(pty.file().as_raw_fd(), libc::TIOCSWINSZ, &ws as *const libc::winsize) };
    if rc < 0 {
        log::debug!("TIOCSWINSZ: {}", io::Error::last_os_error());
    }
}

#[cfg(windows)]
fn set_winsize(pty: &mut tty::Pty, cols: u16, rows: u16) {
    // ConPTY's resize asserts success: a failure must not take the thread
    // (and with it the session) down.
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| pty.on_resize(window(cols, rows))));
    if r.is_err() {
        log::debug!("ConPTY resize to {cols}x{rows} failed");
    }
}

/// The program's side hung up (a read of 0, or EIO on Linux).
fn is_hangup(e: &io::Error) -> bool {
    #[cfg(unix)]
    {
        e.raw_os_error() == Some(libc::EIO)
    }
    #[cfg(not(unix))]
    {
        let _ = e;
        false
    }
}

impl Io {
    fn send(&self, ev: OutputEvent) -> bool {
        self.out.send(ev).is_ok()
    }

    /// Read what there is. `Ok(true)`: the program's side hung up.
    fn read_all(&mut self) -> io::Result<bool> {
        let Some(pty) = self.pty.as_mut() else { return Ok(true) };
        let mut buf = vec![0u8; 64 << 10];
        loop {
            match pty.reader().read(&mut buf) {
                // Unix: the program's side hung up. Windows' pipe reader
                // says "nothing yet" as Ok(0), and posts an event when
                // there is more.
                Ok(0) => return Ok(cfg!(unix)),
                Ok(n) => {
                    let offset = self.pos;
                    self.pos += n as u64;
                    if self.out.send(OutputEvent::Data { offset, bytes: buf[..n].to_vec() }).is_err() {
                        return Ok(false);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if is_hangup(&e) => return Ok(true),
                Err(e) => return Err(e),
            }
        }
    }

    fn write_some(&mut self) -> io::Result<()> {
        let Some(pty) = self.pty.as_mut() else { return Ok(()) };
        while !self.wq.is_empty() {
            let (a, _) = self.wq.as_slices();
            match pty.writer().write(a) {
                // Windows' pipe writer says "full" as Ok(0): wait for the
                // poller to report room, never spin.
                Ok(0) => return Ok(()),
                Ok(n) => {
                    self.wq.drain(..n);
                    self.gate.written(n);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn interest(&self) -> Event {
        let mut e = Event::none(RW_TOKEN);
        e.readable = !self.hung_up;
        e.writable = !self.wq.is_empty();
        e
    }

    fn run(mut self) {
        let mode = PollMode::Level;
        let mut interest = self.interest();
        if let Some(pty) = self.pty.as_mut() {
            self.registered = true;
            // SAFETY: the PTY's sources live in `self.pty` until `Io`'s Drop
            // deregisters them (on every way out of this thread) and only
            // then drops the PTY.
            #[allow(unsafe_code)]
            let r = unsafe { pty.register(&self.poller, interest, mode) };
            if let Err(e) = r {
                self.send(OutputEvent::HostLost(format!("poller: {e}")));
                return;
            }
        }
        if !self.send(OutputEvent::Live { next: 0 }) {
            return;
        }
        let mut events = Events::new();
        let end = loop {
            events.clear();
            let timeout = self.kill_at.map(|t| t.saturating_duration_since(Instant::now()));
            if let Err(e) = self.poller.wait(&mut events, timeout) {
                if e.kind() != io::ErrorKind::Interrupted {
                    break OutputEvent::HostLost(format!("poll: {e}"));
                }
            }
            // The program's exit first: nothing is resized or written after it.
            let mut exited = None;
            if events.iter().any(|ev| ev.key == CHILD_TOKEN) {
                if let Some(ChildEvent::Exited(st)) = self.pty.as_mut().and_then(|p| p.next_child_event()) {
                    exited = Some(status_of(st));
                }
            }
            if let Some(st) = exited {
                // Every byte the program wrote, then the exit.
                let _ = self.read_all();
                break OutputEvent::Exited(st);
            }
            #[cfg_attr(unix, allow(unused_mut))]
            let mut killed_now = false;
            while let Ok(cmd) = self.cmds.try_recv() {
                match cmd {
                    Cmd::Input(b) => self.wq.extend(b),
                    Cmd::Resize(c, r) => {
                        if !self.hung_up {
                            #[cfg(unix)]
                            if let Some(pty) = self.pty.as_ref() {
                                set_winsize(pty, c, r);
                            }
                            #[cfg(windows)]
                            if let Some(pty) = self.pty.as_mut() {
                                set_winsize(pty, c, r);
                            }
                        }
                    }
                    Cmd::Kill(grace) => {
                        #[cfg(unix)]
                        {
                            signal_group(self.pid.unwrap_or(0), libc::SIGHUP);
                            self.kill_at = Instant::now().checked_add(grace).or(Some(Instant::now()));
                        }
                        #[cfg(not(unix))]
                        {
                            let _ = grace;
                            killed_now = true;
                        }
                    }
                }
            }
            if killed_now {
                // Closing the pseudoconsole ends what runs on it.
                break OutputEvent::Exited(ExitStatus::default());
            }
            #[cfg(unix)]
            if self.kill_at.is_some_and(|t| Instant::now() >= t) {
                self.kill_at = None;
                signal_group(self.pid.unwrap_or(0), libc::SIGKILL);
            }
            let mut failed = None;
            for ev in events.iter() {
                if ev.key != RW_TOKEN {
                    continue;
                }
                if ev.readable && !self.hung_up {
                    match self.read_all() {
                        Ok(true) => self.hung_up = true,
                        Ok(false) => {}
                        Err(e) => failed = Some(e),
                    }
                }
                if ev.writable {
                    if let Err(e) = self.write_some() {
                        failed = Some(e);
                    }
                }
            }
            if failed.is_none() && !self.wq.is_empty() {
                if let Err(e) = self.write_some() {
                    failed = Some(e);
                }
            }
            if let Some(e) = failed {
                break OutputEvent::HostLost(format!("pty: {e}"));
            }
            let want = self.interest();
            if want.readable != interest.readable || want.writable != interest.writable {
                interest = want;
                if let Some(pty) = self.pty.as_mut() {
                    let _ = pty.reregister(&self.poller, interest, mode);
                }
            }
        };
        self.gate.close();
        let _ = self.out.send(end);
        // Drop deregisters, then drops the PTY.
    }
}

struct LocalOutput {
    rx: mpsc::Receiver<OutputEvent>,
    ended: bool,
}

impl PtyOutput for LocalOutput {
    fn next(&mut self) -> Result<OutputEvent, Error> {
        if self.ended {
            return Ok(OutputEvent::HostLost("the PTY is closed".into()));
        }
        match self.rx.recv() {
            Ok(ev) => {
                self.ended = matches!(ev, OutputEvent::Exited(_) | OutputEvent::HostLost(_));
                Ok(ev)
            }
            Err(_) => {
                self.ended = true;
                Ok(OutputEvent::HostLost("the PTY thread ended".into()))
            }
        }
    }
}

struct LocalControl {
    cmds: Mutex<mpsc::Sender<Cmd>>,
    poller: Arc<Poller>,
    pid: Option<i32>,
    exit: Arc<Exit>,
    gate: Arc<InputGate>,
    killed: AtomicBool,
}

impl LocalControl {
    fn send(&self, cmd: Cmd) -> Result<(), Error> {
        self.cmds.lock().send(cmd).map_err(|_| Error::Closed)?;
        let _ = self.poller.notify();
        Ok(())
    }
}

impl PtyControl for LocalControl {
    fn write(&self, bytes: &[u8]) -> Result<(), Error> {
        // Waits while the program isn't reading (the contract of
        // `PtyControl::write`): the session's input budget then fills.
        if !self.gate.admit(bytes.len()) {
            return Err(Error::Closed);
        }
        self.send(Cmd::Input(bytes.to_vec()))
    }

    fn resize(&self, cols: u16, rows: u16) -> Result<(), Error> {
        self.send(Cmd::Resize(cols, rows))
    }

    fn kill(&self, grace: Duration) -> Result<(), Error> {
        if self.killed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        if self.send(Cmd::Kill(grace)).is_err() {
            return Ok(()); // already gone
        }
        let deadline = Instant::now().checked_add(grace.saturating_add(Duration::from_secs(5))).unwrap_or_else(|| Instant::now() + Duration::from_secs(5));
        let mut done = self.exit.done.lock();
        while !*done {
            if self.exit.cv.wait_until(&mut done, deadline).timed_out() {
                return Err(Error::Backend("the program did not end".into()));
            }
        }
        Ok(())
    }

    /// The program can't outlive this process: letting go ends it now.
    fn release(&self) {
        let _ = self.kill(Duration::ZERO);
    }

    fn pid(&self) -> Option<i32> {
        self.pid
    }
}
