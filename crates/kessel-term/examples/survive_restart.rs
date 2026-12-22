//! A controller restart, for real: a program on a `kessel-ptyd` host
//! prints its scrollback, the controller saves the screen and lets go, a
//! new controller (a new connection) adopts the session, the screen comes
//! back exactly and the program, never interrupted, answers input.
//!
//! Needs the host binary: `cargo install kessel-pty` (or a build of it)
//! and its path in `KESSEL_PTYD_BIN`, then
//! `KESSEL_PTYD_BIN=$(which kessel-ptyd) cargo run --example survive_restart`.
//! Unix only.

#[cfg(unix)]
fn main() {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use kessel_term::backend::env::{child_env, ensure_utf8_locale, ShellUser};
    use kessel_term::backend::ptyd::{HostConfig, Names, PtydBackend, Takeover};
    use kessel_term::{AdoptedScreen, FileSnapshotStore, Session, SessionId, SessionOptions, SnapshotStore, SpawnSpec};

    let helper = std::env::var_os("KESSEL_PTYD_BIN").expect("set KESSEL_PTYD_BIN to the kessel-ptyd binary");
    // Under /tmp, not the temp dir: the host's socket path must stay short
    // (a Unix socket path is at most about 100 bytes).
    let root = std::path::PathBuf::from("/tmp").join(format!("kt-restart-{}", std::process::id()));
    // Removed however the example ends.
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    let config = HostConfig::new(Names::KESSEL, std::path::PathBuf::from(helper), root.join("host"));
    let store: Arc<dyn SnapshotStore> = Arc::new(FileSnapshotStore::new(root.join("screens")));
    let wait = |what: &str, s: &Session, text: &str| {
        let t = Instant::now();
        while !s.scan_rows(100).iter().any(|r| r.text.contains(text)) {
            assert!(t.elapsed() < Duration::from_secs(20), "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    };

    let id = SessionId::new(format!("restart-{}", std::process::id())).unwrap();
    let mut env = child_env(std::env::vars_os(), &ShellUser::from_env(), Vec::new());
    ensure_utf8_locale(&mut env);
    let mut spec = SpawnSpec::new(["/bin/sh", "-c", "i=0; while [ $i -lt 30 ]; do echo \"line $i\"; i=$((i+1)); done; exec cat"]).size(60, 10);
    spec.env = env;

    let pid = {
        let backend = Arc::new(PtydBackend::connect_or_launch(config.clone()).expect("the host"));
        let opts = SessionOptions { snapshots: Some(Arc::clone(&store)), ..SessionOptions::default() };
        let session = Session::spawn(id.clone(), spec, backend, opts).expect("spawn");
        wait("the output", &session, "line 29");
        let r = session.detach().expect("detach");
        println!("controller 1: saved the screen at offset {} (pid {:?}), letting go", r.safe_offset, session.child_pid());
        session.child_pid()
    };

    // A new controller: a new connection to the same host, replacing the
    // old one if it is still connected.
    let mut config = config;
    config.takeover = Takeover::Evict;
    let backend = Arc::new(PtydBackend::connect_or_launch(config).expect("the host"));
    let opts = SessionOptions { snapshots: Some(store), ..SessionOptions::default() };
    let session = Session::adopt(id, Arc::clone(&backend) as Arc<dyn kessel_term::PtyBackend>, opts).expect("adopt");
    assert_eq!(session.adopted_screen(), Some(AdoptedScreen::Restored));
    assert_eq!(session.child_pid(), pid, "the same program");
    let lines = session.scan_rows(100).iter().filter(|r| r.text.starts_with("line ")).count();
    println!("controller 2: adopted pid {:?}, {lines} lines of scrollback back", session.child_pid());
    session.try_write(b"still here\r").expect("input");
    wait("the echo", &session, "still here");
    println!("controller 2: the program answered");
    session.kill().expect("kill");
    let _ = backend.host().shutdown(true);
}

#[cfg(not(unix))]
fn main() {
    eprintln!("survive_restart needs Unix (the kessel-ptyd host)");
}
