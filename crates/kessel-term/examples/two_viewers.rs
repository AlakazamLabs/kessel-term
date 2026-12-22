//! Two viewers of one session at different sizes, one of them slow.
//!
//! The session runs on the in-memory backend so this runs anywhere (swap
//! in `PtydBackend` or `LocalPtyBackend` for a real program). Viewer A
//! (120×40) claims the session, so the PTY is 120×40; viewer B (80×24)
//! watches the same screen. B then types, takes the active slot and the
//! PTY follows it to 80×24. A k1 viewer C that never acknowledges pauses
//! at the pacing limit while B keeps getting every frame, and one
//! acknowledgement brings C back with a single snapshot.
//!
//! `cargo run --example two_viewers`

use std::sync::Arc;
use std::time::{Duration, Instant};

use kessel_term::backend::fake::FakePtyBackend;
use kessel_term::{AllowAll, Session, SessionId, SessionOptions, SpawnSpec, ViewerInbound, ViewerOptions, ViewerOutbound, WireFormat};

fn wait(what: &str, mut cond: impl FnMut() -> bool) {
    let t = Instant::now();
    while !cond() {
        assert!(t.elapsed() < Duration::from_secs(10), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn frames(v: &mut kessel_term::ViewerHandle<AllowAll>, quiet: Duration) -> Vec<kessel_term::GridFrame> {
    let mut out = Vec::new();
    while let Some(o) = v.next_outbound(quiet).expect("access") {
        if let ViewerOutbound::Grid(f) = o {
            out.push(f);
        }
    }
    out
}

fn main() {
    let host = FakePtyBackend::new();
    let id = SessionId::new("two-viewers").unwrap();
    let session = Session::spawn(id.clone(), SpawnSpec::new(["program"]).size(80, 24), Arc::new(host.clone()), SessionOptions::default()).unwrap();
    let auth = Arc::new(AllowAll);

    let mut a = session.attach_viewer(ViewerOptions::new(()).viewport(120, 40), Arc::clone(&auth)).unwrap();
    let mut b = session.attach_viewer(ViewerOptions::new(()).viewport(80, 24), Arc::clone(&auth)).unwrap();
    a.initial_frames();
    b.initial_frames();

    a.handle_inbound(ViewerInbound::SetActive { active: true, cols: Some(120), rows: Some(40) }).unwrap();
    wait("A's size", || session.dims() == (120, 40));
    host.output(&id, b"hello from the program\r\n");
    let seen = frames(&mut b, Duration::from_millis(100));
    println!("B got {} frame(s) of the {}x{} screen", seen.len(), session.dims().0, session.dims().1);

    b.handle_inbound(ViewerInbound::Input(b"ls\r".to_vec())).unwrap();
    wait("B's size", || session.dims() == (80, 24));
    println!("B typed: it is active ({}), the PTY is {:?}", b.is_active(), session.dims());

    let mut c = session.attach_viewer(ViewerOptions::new(()).format(WireFormat::K1), Arc::clone(&auth)).unwrap();
    c.initial_frames();
    std::thread::sleep(kessel_term::viewer::ATTACH_SETTLE_FENCE + Duration::from_millis(50));
    for i in 0..60 {
        host.output(&id, format!("line {i}\r\n").as_bytes());
        std::thread::sleep(Duration::from_millis(20));
        frames(&mut b, Duration::ZERO);
    }
    let slow = frames(&mut c, Duration::from_millis(200));
    println!("C (never acknowledging) got {} frames and is paused: {}", slow.len(), c.is_paused());
    let last = slow.last().map(|f| f.version).unwrap_or(0);
    let catch_up = c.handle_inbound(ViewerInbound::Ack { version: last }).unwrap();
    let full = catch_up.iter().filter(|o| matches!(o, ViewerOutbound::Grid(f) if f.full)).count();
    println!("C acknowledged: {full} catch-up snapshot, paused: {}", c.is_paused());

    drop(b);
    wait("A takes over", || a.is_active() && session.dims() == (120, 40));
    println!("B left: A took over and the PTY is {:?} again", session.dims());
    drop((a, c));
    println!("viewers now: {}", session.viewer_count());
}
