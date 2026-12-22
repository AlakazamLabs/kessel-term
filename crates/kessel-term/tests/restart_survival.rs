//! Controller restarts against a real `kessel-ptyd` host.
//!
//! The host is kessel-pty's own server code: this test executable runs it
//! when started with the host's command line (`--launch`, `--serve`, …),
//! so no separately built binary is needed (`CARGO_BIN_EXE_*` names only
//! binaries of the crate under test). `KESSEL_PTYD_BIN` points at another
//! host binary instead. No libtest harness, for that reason: `main` runs
//! the tests one by one and panics on the first failure. Every test has
//! its own state home under `/tmp` (socket paths must stay short), shuts
//! its host down at the end, and bounds every wait.

#[cfg(unix)]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let host_mode = args.get(1).is_some_and(|a| matches!(a.as_str(), "--launch" | "--serve" | "--version" | "--selftest" | "--resume-state-fd" | "--help"));
    if host_mode {
        std::process::exit(kessel_pty::cli::main(&kessel_pty::Names::KESSEL));
    }
    let tests: &[(&str, fn())] = &[
        ("spawn_type_and_exit", tests::spawn_type_and_exit),
        ("detach_drop_the_controller_and_adopt", tests::detach_drop_the_controller_and_adopt),
        ("adopt_without_a_saved_screen_replays_the_ring", tests::adopt_without_a_saved_screen_replays_the_ring),
        ("kill_ends_the_program", tests::kill_ends_the_program),
        ("detach_while_the_program_ignores_its_input", tests::detach_while_the_program_ignores_its_input),
    ];
    // The libtest arguments test runners use: `--list` (`--format terse`;
    // none of these tests is ignored), `--exact`, a name filter; the rest
    // (`--nocapture`, `--test-threads`, …) change nothing here.
    let has = |flag: &str| args.iter().skip(1).any(|a| a == flag);
    if has("--list") {
        if !has("--ignored") {
            for (name, _) in tests {
                println!("{name}: test");
            }
        }
        return;
    }
    let exact = has("--exact");
    let filter = args.iter().skip(1).find(|a| !a.starts_with('-')).cloned();
    let mut ran = 0;
    for (name, f) in tests {
        if filter.as_deref().is_some_and(|f| if exact { *name != f } else { !name.contains(f) }) {
            continue;
        }
        println!("test {name} ...");
        f();
        println!("test {name} ... ok");
        ran += 1;
    }
    println!("\ntest result: ok. {ran} passed; 0 failed");
}

#[cfg(not(unix))]
fn main() {
    if std::env::args().any(|a| a == "--list") {
        return;
    }
    println!("test result: ok. 0 passed; 0 failed (the PTY host is Unix only)");
}

#[cfg(unix)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use kessel_term::backend::env::{child_env, ensure_utf8_locale, ShellUser};
    use kessel_term::backend::ptyd::{HostConfig, PtydBackend, Takeover};
    use kessel_term::{AdoptedScreen, FileSnapshotStore, PtyBackend, Session, SessionId, SessionOptions, SnapshotStore, SpawnSpec};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    /// A state home and a snapshot dir; the host is shut down on drop.
    pub struct Home {
        root: PathBuf,
    }

    impl Home {
        fn new() -> Home {
            let root = PathBuf::from(format!("/tmp/ktr-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::SeqCst)));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            Home { root }
        }

        fn config(&self) -> HostConfig {
            let helper = match std::env::var_os("KESSEL_PTYD_BIN") {
                Some(p) => PathBuf::from(p),
                None => std::env::current_exe().unwrap(),
            };
            let mut c = HostConfig::new(kessel_pty::Names::KESSEL, helper, self.root.join("state"));
            c.takeover = Takeover::Evict;
            c
        }

        fn backend(&self) -> Arc<PtydBackend> {
            Arc::new(PtydBackend::connect_or_launch(self.config()).expect("host"))
        }

        fn store(&self) -> Arc<dyn SnapshotStore> {
            Arc::new(FileSnapshotStore::new(self.root.join("term")))
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            if let Ok(b) = PtydBackend::connect_existing(self.config()) {
                let _ = b.host().shutdown(true);
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn id() -> SessionId {
        SessionId::new(format!("t{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::SeqCst))).unwrap()
    }

    fn spec(script: &str) -> SpawnSpec {
        let mut env = child_env(std::env::vars_os(), &ShellUser::from_env(), Vec::new());
        ensure_utf8_locale(&mut env);
        let mut s = SpawnSpec::new(["/bin/sh", "-c", script]).size(60, 12);
        s.env = env;
        s
    }

    fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
        let t = Instant::now();
        while !cond() {
            assert!(t.elapsed() < Duration::from_secs(20), "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn has(s: &Session, text: &str) -> bool {
        s.visible_text_rows().iter().any(|r| r.contains(text))
    }

    pub fn spawn_type_and_exit() {
        let home = Home::new();
        let s =
            Session::spawn(id(), spec("printf 'ready\\r\\n'; read line; printf 'got %s\\r\\n' \"$line\"; exit 4"), home.backend(), SessionOptions::default())
                .unwrap();
        assert_eq!(s.backend_name(), "ptyd");
        wait_for("ready", || has(&s, "ready"));
        s.try_write(b"hello\r").unwrap();
        wait_for("got hello", || has(&s, "got hello"));
        wait_for("exit", || !s.is_child_alive());
        assert_eq!(s.exit_status().and_then(|e| e.code), Some(4));
    }

    /// Detach, drop the controller and its host connection, then a new
    /// controller (a new connection) adopts: the screen comes back exactly,
    /// the program never noticed, and input works.
    pub fn detach_drop_the_controller_and_adopt() {
        let home = Home::new();
        let id = id();
        let script = "i=0; while [ $i -lt 40 ]; do printf 'line %s\\r\\n' $i; i=$((i+1)); done; printf '\\033]2;my title\\007\\033[?2004h'; exec cat";
        {
            let s = Session::spawn(id.clone(), spec(script), home.backend(), SessionOptions { snapshots: Some(home.store()), ..SessionOptions::default() })
                .unwrap();
            wait_for("line 39", || has(&s, "line 39"));
            wait_for("bracketed paste", || s.bracketed_paste_active());
            let pid = s.child_pid();
            let r = s.detach().unwrap();
            assert!(r.saved, "the screen was saved");
            assert!(pid.is_some());
        }
        // The old controller and its connection are gone; the program runs.
        let b = home.backend();
        let a = Session::adopt(id.clone(), b, SessionOptions { snapshots: Some(home.store()), ..SessionOptions::default() }).unwrap();
        assert_eq!(a.adopted_screen(), Some(AdoptedScreen::Restored));
        assert!(a.is_live());
        assert!(a.is_child_alive());
        assert!(a.bracketed_paste_active(), "modes came back");
        let rows = a.scan_rows(100);
        assert!(rows.iter().any(|r| r.text == "line 0"), "the scrollback came back");
        assert!(rows.iter().any(|r| r.text == "line 39"));
        a.try_write(b"echoed\r").unwrap();
        // Twice: the terminal's echo, then cat's copy (cat read its input).
        wait_for("echo", || a.scan_rows(100).iter().filter(|r| r.text.contains("echoed")).count() >= 2);
        a.kill().unwrap();
        wait_for("exit", || !a.is_child_alive());
    }

    pub fn adopt_without_a_saved_screen_replays_the_ring() {
        let home = Home::new();
        let id = id();
        {
            let s = Session::spawn(id.clone(), spec("printf 'in the ring\\r\\n'; exec cat"), home.backend(), SessionOptions::default()).unwrap();
            wait_for("ring", || has(&s, "in the ring"));
            s.detach().unwrap();
        }
        let a = Session::adopt(id, home.backend(), SessionOptions::default()).unwrap();
        assert_eq!(a.adopted_screen(), Some(AdoptedScreen::Replayed));
        wait_for("replayed", || has(&a, "in the ring"));
        a.kill().unwrap();
    }

    /// A program that never reads its input fills the host's input
    /// queue and blocks the writer; detach must still return (and the
    /// program keep running for the next controller).
    pub fn detach_while_the_program_ignores_its_input() {
        let home = Home::new();
        let id = id();
        let opts = SessionOptions { snapshots: Some(home.store()), input_budget: 64 << 20, ..SessionOptions::default() };
        let s = Session::spawn(id.clone(), spec("stty -icanon -echo; printf 'deaf\\r\\n'; exec sleep 600"), home.backend(), opts).unwrap();
        wait_for("deaf", || has(&s, "deaf"));
        for _ in 0..24 {
            s.try_write(&[b'x'; 1 << 20]).unwrap();
        }
        // Wait until the writer is stuck (input stays queued here).
        let t = Instant::now();
        while s.queued_input() < 8 << 20 {
            assert!(t.elapsed() < Duration::from_secs(20), "the input never backed up ({} queued)", s.queued_input());
            std::thread::sleep(Duration::from_millis(20));
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let s2 = s.clone();
        std::thread::spawn(move || {
            let _ = tx.send(s2.detach());
        });
        let r = rx.recv_timeout(Duration::from_secs(30)).expect("detach returned (no deadlock)");
        assert!(r.expect("detached").saved);
        drop(s);
        let b = home.backend();
        let listed = b.list().unwrap();
        assert!(listed.iter().any(|h| h.id == id && h.running), "the program still runs");
        let a = Session::adopt(id, b, SessionOptions::default()).unwrap();
        a.kill().unwrap();
    }

    pub fn kill_ends_the_program() {
        let home = Home::new();
        let s = Session::spawn(
            id(),
            spec("trap '' TERM; exec cat"),
            home.backend(),
            SessionOptions { kill_grace: Duration::from_millis(300), ..SessionOptions::default() },
        )
        .unwrap();
        s.kill().unwrap();
        wait_for("exit", || !s.is_child_alive());
        let b = home.backend();
        wait_for("gone from the host", || b.list().map(|l| l.is_empty()).unwrap_or(false));
    }
}
