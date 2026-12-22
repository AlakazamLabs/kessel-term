//! The in-process backend on a Windows ConPTY: a program runs and exits,
//! and input to a program that never reads is bounded without the PTY
//! thread spinning (it still answers a resize and a kill).

#![cfg(all(feature = "local-pty", windows))]

use std::sync::Arc;
use std::time::{Duration, Instant};

use kessel_term::backend::local::LocalPtyBackend;
use kessel_term::{Session, SessionId, SessionOptions, SpawnSpec};

fn wait_for(s: &Session, what: &str, mut cond: impl FnMut() -> bool) {
    let t = Instant::now();
    while !cond() {
        let rows: Vec<String> = s.scan_rows(50).into_iter().map(|r| r.text).filter(|t| !t.trim().is_empty()).collect();
        assert!(t.elapsed() < Duration::from_secs(30), "timed out waiting for {what}; the screen: {rows:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn has(s: &Session, text: &str) -> bool {
    s.scan_rows(200).iter().any(|r| r.text.contains(text))
}

#[test]
fn a_program_runs_and_exits_on_conpty() {
    let id = SessionId::new(format!("w-{}-1", std::process::id())).unwrap();
    let s = Session::spawn(
        id,
        SpawnSpec::new(["cmd.exe", "/c", "echo hello-conpty & exit 3"]).size(80, 20),
        Arc::new(LocalPtyBackend::new()),
        SessionOptions::default(),
    )
    .unwrap();
    wait_for(&s, "the echo", || has(&s, "hello-conpty"));
    wait_for(&s, "the exit", || !s.is_child_alive());
    assert_eq!(s.exit_status().and_then(|e| e.code), Some(3));
}

/// ConPTY's input pipe says "full" as Ok(0). Input to a program that
/// never reads must stop at the budget (refused as busy), and the PTY
/// thread must still resize and end the program.
#[test]
fn input_to_a_conpty_program_that_never_reads_is_bounded() {
    let id = SessionId::new(format!("w-{}-2", std::process::id())).unwrap();
    let opts = SessionOptions { input_budget: 4 << 20, kill_grace: Duration::from_millis(200), ..SessionOptions::default() };
    let s =
        Session::spawn(id, SpawnSpec::new(["cmd.exe", "/c", "echo deaf & ping -n 600 127.0.0.1 >nul"]).size(80, 20), Arc::new(LocalPtyBackend::new()), opts)
            .unwrap();
    wait_for(&s, "deaf", || has(&s, "deaf"));
    let mut refused = false;
    for _ in 0..128 {
        if s.try_write(&[b'x'; 256 << 10]).is_err() {
            refused = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(refused, "32 MiB went into a program that never reads");
    // The PTY thread is not stuck: a resize and a kill still go through.
    assert_eq!(s.apply_resize_now(100, 30), (100, 30));
    let t = Instant::now();
    s.kill().unwrap();
    wait_for(&s, "the end", || !s.is_child_alive());
    assert!(t.elapsed() < Duration::from_secs(15), "the kill took {:?}", t.elapsed());
}
