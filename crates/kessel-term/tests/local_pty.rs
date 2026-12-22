//! The in-process PTY backend with a real program (Unix here; the Windows
//! build is checked by compiling for it).

#![cfg(all(feature = "local-pty", unix))]

use std::sync::Arc;
use std::time::{Duration, Instant};

use kessel_term::backend::local::LocalPtyBackend;
use kessel_term::{AllowAll, Session, SessionId, SessionOptions, SpawnSpec, ViewerOptions, ViewerOutbound};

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

fn spec(script: &str) -> SpawnSpec {
    SpawnSpec::new(["/bin/sh", "-c", script]).size(60, 10)
}

#[test]
fn a_program_runs_reads_input_and_exits() {
    let id = SessionId::new(format!("l-{}-1", std::process::id())).unwrap();
    let s = Session::spawn(
        id,
        spec("printf 'ready\\r\\n'; read x; printf 'got %s\\r\\n' \"$x\"; exit 3"),
        Arc::new(LocalPtyBackend::new()),
        SessionOptions::default(),
    )
    .unwrap();
    assert_eq!(s.backend_name(), "local");
    assert!(s.child_pid().is_some());
    let mut v = s.attach_viewer(ViewerOptions::new(()), Arc::new(AllowAll)).unwrap();
    wait_for("ready", || has(&s, "ready"));
    s.try_write(b"hi\r").unwrap();
    wait_for("got hi", || has(&s, "got hi"));
    wait_for("exit", || !s.is_child_alive());
    assert_eq!(s.exit_status().and_then(|e| e.code), Some(3));
    let mut exited = false;
    while let Some(o) = v.next_outbound(Duration::from_secs(2)).unwrap() {
        exited |= matches!(o, ViewerOutbound::Exited(st) if st.code == Some(3));
    }
    assert!(exited);
}

#[test]
fn resize_reaches_the_program_and_kill_ends_it() {
    let id = SessionId::new(format!("l-{}-2", std::process::id())).unwrap();
    let s = Session::spawn(
        id,
        spec("trap 'printf \"size %s\\r\\n\" \"$(stty size)\"' WINCH; printf 'up\\r\\n'; while :; do sleep 1; done"),
        Arc::new(LocalPtyBackend::new()),
        SessionOptions { kill_grace: Duration::from_millis(300), ..SessionOptions::default() },
    )
    .unwrap();
    wait_for("up", || has(&s, "up"));
    s.apply_resize_now(70, 12);
    wait_for("the new size", || s.scan_rows(50).iter().any(|r| r.text.contains("size 12 70")));
    s.kill().unwrap();
    wait_for("exit", || !s.is_child_alive());
}

/// A program that stops reading fills the input budget: writes are
/// refused as busy instead of growing memory.
#[test]
fn input_to_a_program_that_never_reads_is_bounded() {
    let id = SessionId::new(format!("l-{}-3", std::process::id())).unwrap();
    let s = Session::spawn(
        id,
        spec("stty -icanon -echo; printf 'deaf\\r\\n'; exec sleep 600"),
        Arc::new(LocalPtyBackend::new()),
        SessionOptions { input_budget: 4 << 20, kill_grace: Duration::from_millis(200), ..SessionOptions::default() },
    )
    .unwrap();
    wait_for("deaf", || has(&s, "deaf"));
    let mut refused = false;
    for _ in 0..64 {
        if s.try_write(&[b'x'; 256 << 10]).is_err() {
            refused = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(refused, "16 MiB went into a program that never reads");
    s.kill().unwrap();
}
