//! Launching ptyd detached from its caller.
//!
//! `<host> --launch` forks; the child calls `setsid` and forks again into
//! the real server; the middle process exits at once and the launcher
//! reaps it. The launcher itself exits after the server reports
//! listening (`R`) or that another instance owns the home (`B`). The caller
//! (the owner) reaps the launcher, so ptyd is never the owner's child and
//! no zombie is left behind. setsid puts ptyd outside a service manager's
//! process-group kill when the owner's service is restarted or unloaded
//! (verified with launchd on macOS).

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::process::{Command, Stdio};

use crate::names::Names;
use crate::server::{self, Config, Exit};
use crate::sys::{cvt, set_cloexec};

/// Exit codes of the launcher / `--serve`.
pub const EXIT_OK: i32 = 0;
/// The host failed to start (or the command failed).
pub const EXIT_FAILED: i32 = 1;
/// Another host already owns the state home: one is listening.
pub const EXIT_ALREADY_RUNNING: i32 = 3;

/// The launcher body (runs in a fresh, single-threaded host process).
pub fn launcher(cfg_without_ready: Config) -> i32 {
    let prog = cfg_without_ready.paths.names.program;
    let mut p = [0 as RawFd; 2];
    // SAFETY: pipe fills two fds.
    if unsafe { libc::pipe(p.as_mut_ptr()) } != 0 {
        eprintln!("{prog}: pipe: {}", io::Error::last_os_error());
        return EXIT_FAILED;
    }
    // SAFETY: owned from here.
    let r = unsafe { OwnedFd::from_raw_fd(p[0]) };
    let w = p[1];
    let _ = set_cloexec(r.as_raw_fd(), true);
    let _ = set_cloexec(w, true);
    // SAFETY: single-threaded process; both children only run our code.
    let middle = unsafe { libc::fork() };
    if middle < 0 {
        eprintln!("{prog}: fork: {}", io::Error::last_os_error());
        // SAFETY: our copy of the write end, closed once.
        unsafe { libc::close(w) };
        return EXIT_FAILED;
    }
    if middle == 0 {
        // SAFETY: new session, then the real server in a grandchild.
        unsafe {
            libc::setsid();
            let gc = libc::fork();
            if gc != 0 {
                libc::_exit(if gc < 0 { EXIT_FAILED } else { EXIT_OK });
            }
            libc::close(p[0]);
            if !null_stdio() {
                // Without it the server would keep the caller's stderr pipe
                // open for as long as it lives (the caller reads that pipe to
                // its end), and with 0-2 closed instead its next files would
                // take those numbers. The launcher reads the closed ready
                // pipe as a failed start.
                libc::_exit(EXIT_FAILED);
            }
        }
        let cfg = Config { ready_fd: Some(w), ..cfg_without_ready };
        let code = match server::serve(cfg) {
            Ok(Exit::Clean) => EXIT_OK,
            Ok(Exit::AlreadyRunning(_)) => EXIT_ALREADY_RUNNING,
            Err(_) => EXIT_FAILED,
        };
        // SAFETY: leave without running the launcher's atexit state twice.
        unsafe { libc::_exit(code) }
    }
    // SAFETY: close our copy of the write end.
    unsafe { libc::close(w) };
    let mut st = 0;
    // SAFETY: reap the middle process (no zombie).
    unsafe { libc::waitpid(middle, &mut st, 0) };
    let mut b = [0u8; 1];
    loop {
        // SAFETY: blocking read of the status byte.
        let n = unsafe { libc::read(r.as_raw_fd(), b.as_mut_ptr() as *mut libc::c_void, 1) };
        if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return match (n, b[0]) {
            (1, b'R') => EXIT_OK,
            (1, b'B') => {
                eprintln!("{prog}: already running for this state home");
                EXIT_ALREADY_RUNNING
            }
            _ => {
                eprintln!("{prog}: server failed to start (see the log under the state home)");
                EXIT_FAILED
            }
        };
    }
}

/// Point 0, 1 and 2 at `/dev/null`. `false`: it can't be opened or put
/// there.
///
/// # Safety
/// For a forked child: it replaces the process's standard streams. The
/// caller must be the only code using fds 0, 1 and 2 (no other thread, no
/// open `std` handle that writes to them), as in a child just after `fork`.
unsafe fn null_stdio() -> bool {
    // SAFETY: `open` gets a NUL-terminated literal; `dup2` only replaces
    // fds 0-2, which the caller has promised are ours to replace; `dn` is
    // the fd `open` just returned, closed once, and only when it isn't one
    // of 0-2 (then it is the stream itself). No memory is touched.
    let dn = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
    if dn < 0 {
        return false;
    }
    let ok = (0..=2).all(|fd| dn == fd || libc::dup2(dn, fd) == fd);
    if dn > 2 {
        libc::close(dn);
    }
    ok
}

/// What [`launch_detached`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Launched {
    /// This launch started the host now listening.
    Fresh,
    /// A host was already running for the home (started by someone else).
    AlreadyRunning,
}

/// [`launch_detached`] for a caller that doesn't need to know who started
/// the host: `Ok(())` when one is listening for `home` afterwards.
pub fn spawn_detached(names: &Names, exe: &Path, home: &Path, extra: &[(&str, &str)]) -> io::Result<()> {
    launch_detached(names, exe, home, extra).map(|_| ())
}

/// Owner side: run `<exe> --launch` and wait for it (this reaps the
/// launcher), saying whether this launch started the host
/// ([`Launched::Fresh`]) or found one already listening for `home`
/// ([`Launched::AlreadyRunning`]).
///
/// This is no general way to start a detached program. `exe` must be a host
/// built from this crate ([`launcher`] behind `--launch`), because:
///
/// - its exit code is the answer: [`EXIT_OK`] is read as a fresh host,
///   [`EXIT_ALREADY_RUNNING`] as one that was running, anything else is an
///   error with what it wrote to stderr. Another program that exits 0 or 3
///   would be taken for a host;
/// - `names` must be the names it was built with: they say which variable
///   carries `home`;
/// - it blocks, with no limit of its own, until the launcher has exited and
///   its stderr is closed.
///
/// The host gets no environment but the allowlist ([`launch_env`]): an
/// `extra` entry whose name isn't allowed ([`Names::env_allowed`]) is left
/// out without an error, and so is everything else the caller carries. It
/// keeps the caller's current directory for as long as it runs.
pub fn launch_detached(names: &Names, exe: &Path, home: &Path, extra: &[(&str, &str)]) -> io::Result<Launched> {
    let mut cmd = Command::new(exe);
    cmd.arg("--launch").env_clear();
    cmd.envs(launch_env(names, std::env::vars_os(), home, extra));
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    let out = cmd.output()?;
    match out.status.code() {
        Some(EXIT_OK) => Ok(Launched::Fresh),
        Some(EXIT_ALREADY_RUNNING) => Ok(Launched::AlreadyRunning),
        other => Err(io::Error::other(format!("{} --launch exited {:?}: {}", names.program, other, String::from_utf8_lossy(&out.stderr).trim()))),
    }
}

/// The complete environment the host is launched with: the allowlisted
/// names from `parent` ([`Names::env_allowed`]), the home variable =
/// `home`, then allowlisted `extra` entries. Nothing else — whatever the
/// parent carries.
pub fn launch_env(
    names: &Names,
    parent: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
    home: &Path,
    extra: &[(&str, &str)],
) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    let mut env: std::collections::BTreeMap<std::ffi::OsString, std::ffi::OsString> =
        parent.into_iter().filter(|(k, _)| k.to_str().map(|n| names.env_allowed(n) && n != names.home_env).unwrap_or(false)).collect();
    env.insert(names.home_env.into(), home.as_os_str().to_owned());
    for (k, v) in extra {
        if names.env_allowed(k) {
            env.insert((*k).into(), (*v).into());
        }
    }
    env.into_iter().collect()
}

/// `pipe` helper kept for callers that pass a ready fd to `--serve`.
pub fn pipe_cloexec() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut p = [0 as RawFd; 2];
    // SAFETY: pipe fills two fds.
    cvt(unsafe { libc::pipe(p.as_mut_ptr()) })?;
    set_cloexec(p[0], true)?;
    set_cloexec(p[1], true)?;
    // SAFETY: both fresh.
    Ok(unsafe { (OwnedFd::from_raw_fd(p[0]), OwnedFd::from_raw_fd(p[1])) })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// In a forked child, as the launcher does it: 0-2 become `/dev/null`,
    /// whatever was there (a pipe the caller reads to its end).
    #[test]
    fn null_stdio_lets_go_of_the_callers_pipe() {
        let (r, w) = pipe_cloexec().unwrap();
        // SAFETY: the child only makes plain system calls, then exits.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "{}", io::Error::last_os_error());
        if pid == 0 {
            // SAFETY: the child's own streams.
            unsafe {
                libc::dup2(w.as_raw_fd(), 2);
                libc::close(w.as_raw_fd());
                if !null_stdio() {
                    libc::_exit(9);
                }
                // The long-lived server: it must not hold the pipe.
                libc::sleep(20);
                libc::_exit(0);
            }
        }
        drop(w);
        let mut fds = libc::pollfd { fd: r.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one pollfd; then our own child, killed and reaped.
        let (n, st) = unsafe {
            let n = libc::poll(&mut fds, 1, 10_000);
            let mut st = 0;
            libc::kill(pid, libc::SIGKILL);
            libc::waitpid(pid, &mut st, 0);
            (n, st)
        };
        assert!(libc::WIFSIGNALED(st), "the child went on with null streams, not exit {}", libc::WEXITSTATUS(st));
        assert_eq!(n, 1, "the pipe's other end is closed while the child still runs");
        assert_ne!(fds.revents & libc::POLLHUP, 0, "its end, not bytes");
    }
}
