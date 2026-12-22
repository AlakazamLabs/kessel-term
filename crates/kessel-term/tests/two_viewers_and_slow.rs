//! Several viewers of one session on the in-memory host: claimer
//! arbitration at different sizes, a read-only watcher, pins (ephemeral and
//! manual), successor election, clipboard addressing, a slow viewer that
//! never holds up a fast one, paced refreshes and live revocation.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kessel_term::backend::fake::FakePtyBackend;
use kessel_term::{
    AllowAll, AuthRevoked, Authorizer, Fixed, InputDenyReason, Session, SessionId, SessionOptions, SpawnSpec, ViewerCapabilities, ViewerHandle, ViewerInbound,
    ViewerOptions, ViewerOutbound, WireFormat,
};

static SEQ: AtomicUsize = AtomicUsize::new(0);

fn new_session(b: &FakePtyBackend, opts: SessionOptions) -> (Session, SessionId) {
    let id = SessionId::new(format!("v-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::SeqCst))).unwrap();
    let s = Session::spawn(id.clone(), SpawnSpec::new(["prog"]).size(80, 24), Arc::new(b.clone()), opts).unwrap();
    (s, id)
}

fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
    let t = Instant::now();
    while !cond() {
        assert!(t.elapsed() < Duration::from_secs(10), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Everything a viewer has until it goes quiet for `quiet`.
fn drain<A: Authorizer>(v: &mut ViewerHandle<A>, quiet: Duration) -> Vec<ViewerOutbound> {
    let mut out = Vec::new();
    while let Some(o) = v.next_outbound(quiet).expect("not revoked") {
        out.push(o);
    }
    out
}

fn grids(v: &[ViewerOutbound]) -> Vec<(u64, bool, usize)> {
    v.iter()
        .filter_map(|o| match o {
            ViewerOutbound::Grid(f) => Some((
                f.version,
                f.full,
                match f.payload() {
                    kessel_term::GridPayload::Snapshot(s) => s.cols,
                    kessel_term::GridPayload::Delta(d) => d.cols,
                },
            )),
            _ => None,
        })
        .collect()
}

fn viewer(s: &Session, caps: ViewerCapabilities, format: WireFormat, cols: u16, rows: u16) -> ViewerHandle<Fixed> {
    s.attach_viewer(ViewerOptions::new(caps).format(format).viewport(cols, rows), Arc::new(Fixed)).unwrap()
}

const WATCH: ViewerCapabilities = ViewerCapabilities::READ_ONLY;
const FULL: ViewerCapabilities = ViewerCapabilities::FULL;

#[test]
fn attach_sends_a_snapshot_label_and_mode() {
    let b = FakePtyBackend::new();
    let (s, id) = new_session(&b, SessionOptions { label: "lbl".into(), ..SessionOptions::default() });
    b.output(&id, b"hello");
    wait_for("hello", || s.visible_text_rows()[0] == "hello");
    let mut v = viewer(&s, FULL, WireFormat::Json, 80, 24);
    assert_eq!(s.viewer_count(), 1);
    assert!(s.ever_attached());
    let first = v.initial_frames();
    assert!(matches!(&first[0], ViewerOutbound::Grid(f) if f.full && f.json().contains("hello")));
    assert!(matches!(&first[1], ViewerOutbound::Label { label, initial: true } if label == "lbl"));
    assert!(matches!(&first[2], ViewerOutbound::Mode { claimer: true, capable: true }));
    assert_eq!(first.len(), 3, "no pin frame when unpinned");
    b.output(&id, b" world");
    let more = drain(&mut v, Duration::from_millis(200));
    assert!(more.iter().any(|o| matches!(o, ViewerOutbound::Grid(f) if !f.full && f.json().contains("world"))), "a delta: {more:?}");
    drop(v);
    assert_eq!(s.viewer_count(), 0);
    assert!(s.ever_attached());
}

#[test]
fn claimers_drive_the_size_watchers_never_do_and_the_survivor_takes_over() {
    let b = FakePtyBackend::new();
    let (s, id) = new_session(&b, SessionOptions::default());
    let ev = s.subscribe_events();
    let mut a = viewer(&s, FULL, WireFormat::Json, 120, 40);
    let mut bb = viewer(&s, FULL, WireFormat::Json, 80, 24);
    let mut c = viewer(&s, WATCH, WireFormat::Json, 100, 30);
    assert_eq!(s.viewer_count(), 3, "the event subscriber is not a viewer");
    drop(ev);

    // A claims at 120x40.
    a.handle_inbound(ViewerInbound::SetActive { active: true, cols: Some(120), rows: Some(40) }).unwrap();
    wait_for("120x40", || s.dims() == (120, 40));
    assert!(a.is_active());
    b.output(&id, b"at 120");
    let got = drain(&mut bb, Duration::from_millis(200));
    assert!(grids(&got).iter().any(|g| g.2 == 120), "B sees the 120-column screen: {:?}", grids(&got));

    // C may not type, resize or pin.
    let r = c.handle_inbound(ViewerInbound::Input(b"x".to_vec())).unwrap();
    assert!(matches!(r[..], [ViewerOutbound::InputDenied(InputDenyReason::Viewer)]));
    assert!(c.handle_inbound(ViewerInbound::Input(b"y".to_vec())).unwrap().is_empty(), "told once");
    c.handle_inbound(ViewerInbound::Resize { cols: 50, rows: 10 }).unwrap();
    c.handle_inbound(ViewerInbound::ClaimPin { cols: 50, rows: 10 }).unwrap();
    c.handle_inbound(ViewerInbound::SetActive { active: true, cols: Some(50), rows: Some(10) }).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(s.dims(), (120, 40));
    assert_eq!(s.pinned(), None);
    assert!(!b.input(&id).contains(&b'x'));

    // A resize from a claimer that isn't active is remembered, not applied.
    bb.handle_inbound(ViewerInbound::Resize { cols: 80, rows: 24 }).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(s.dims(), (120, 40));

    // B types: it takes the slot and its size.
    bb.handle_inbound(ViewerInbound::Input(b"ls\r".to_vec())).unwrap();
    assert!(b.wait_input(&id, b"ls\r", Duration::from_secs(10)));
    assert!(bb.is_active() && !a.is_active());
    wait_for("80x24", || s.dims() == (80, 24));

    // The clipboard goes to the active claimer only.
    drain(&mut a, Duration::from_millis(50));
    drain(&mut c, Duration::from_millis(50));
    b.output(&id, b"\x1b]52;c;aGVsbG8=\x07");
    let got_b = drain(&mut bb, Duration::from_millis(300));
    assert!(got_b.iter().any(|o| matches!(o, ViewerOutbound::Clipboard(t) if &**t == "hello")), "{got_b:?}");
    for v in [&mut a, &mut c] {
        let got = drain(v, Duration::from_millis(100));
        assert!(!got.iter().any(|o| matches!(o, ViewerOutbound::Clipboard(_))), "only the active claimer");
    }

    // A pins the PTY for as long as it stays.
    a.handle_inbound(ViewerInbound::ClaimPin { cols: 100, rows: 30 }).unwrap();
    wait_for("pinned 100x30", || s.dims() == (100, 30));
    assert!(a.is_active());
    bb.handle_inbound(ViewerInbound::SetActive { active: true, cols: Some(80), rows: Some(24) }).unwrap();
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(s.dims(), (100, 30), "the pin holds against another claimer");
    let pins: Vec<_> = drain(&mut c, Duration::from_millis(100))
        .into_iter()
        .filter_map(|o| match o {
            ViewerOutbound::Pin { dims, .. } => Some(dims),
            _ => None,
        })
        .collect();
    assert_eq!(pins, vec![Some((100, 30))], "every viewer hears the pin");

    // A leaves: its pin goes, and the most recent claimer (B) takes over.
    a.handle_inbound(ViewerInbound::SetActive { active: true, cols: Some(100), rows: Some(30) }).unwrap();
    drop(a);
    assert_eq!(s.pinned(), None);
    wait_for("B's size", || s.dims() == (80, 24));
    assert!(bb.is_active());

    // A manual pin clamps everyone.
    s.set_pinned(Some((90, 25)), Some("owner".into()));
    wait_for("90x25", || s.dims() == (90, 25));
    bb.handle_inbound(ViewerInbound::Resize { cols: 70, rows: 20 }).unwrap();
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(s.dims(), (90, 25));
    drop(bb);
    assert_eq!(s.pinned(), Some((90, 25)), "a manual pin outlives viewers");
    drop(c);
    assert_eq!(s.viewer_count(), 0);
}

/// A k1 viewer that stops acknowledging pauses; a JSON viewer beside it
/// keeps getting every frame; the PTY keeps being read. The first ack
/// after drops brings one snapshot, then frames flow again.
#[cfg(feature = "wire")]
#[test]
fn a_slow_viewer_pauses_alone_and_catches_up_with_one_snapshot() {
    let b = FakePtyBackend::new();
    let (s, id) = new_session(&b, SessionOptions::default());
    let mut fast = viewer(&s, FULL, WireFormat::Json, 80, 24);
    let mut slow = viewer(&s, WATCH, WireFormat::K1, 80, 24);
    fast.initial_frames();
    let first = slow.initial_frames();
    assert!(matches!(&first[0], ViewerOutbound::Grid(f) if f.full));
    // Past the attach fence, so the slow viewer pauses rather than drops.
    std::thread::sleep(Duration::from_millis(450));
    drain(&mut slow, Duration::from_millis(50));

    let writer = {
        let b = b.clone();
        let id = id.clone();
        std::thread::spawn(move || {
            for i in 0..80 {
                b.output(&id, format!("line {i}\r\n").as_bytes());
                std::thread::sleep(Duration::from_millis(20));
            }
        })
    };
    let mut fast_frames = 0;
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(3) {
        if let Some(ViewerOutbound::Grid(_)) = fast.next_outbound(Duration::from_millis(20)).unwrap() {
            fast_frames += 1;
        }
    }
    writer.join().unwrap();
    wait_for("the last line", || s.visible_text_rows().iter().any(|r| r == "line 79"));
    let slow_got = grids(&drain(&mut slow, Duration::from_millis(200)));
    assert!(slow_got.len() <= kessel_term::viewer::UNACKED_FRAMES_MAX, "the slow viewer stopped at the limit: {}", slow_got.len());
    assert!(slow.is_paused());
    assert!(fast_frames > slow_got.len(), "the fast viewer kept going ({fast_frames} vs {})", slow_got.len());
    assert_eq!(fast.next_outbound(Duration::from_millis(50)).unwrap().map(|_| ()), None, "the fast viewer is current");

    let last = slow_got.last().map(|g| g.0).expect("some frames");
    let caught = slow.handle_inbound(ViewerInbound::Ack { version: last }).unwrap();
    assert!(matches!(&caught[..], [ViewerOutbound::Grid(f)] if f.full), "one snapshot: {caught:?}");
    if let ViewerOutbound::Grid(f) = &caught[0] {
        let k1 = f.k1();
        let back = kessel_wire::k1::decode_frame(&k1).unwrap();
        assert!(matches!(back, kessel_wire::k1::WireFrame::Snapshot(s) if s.grid.iter().any(|row| row.iter().any(|run| run.text.contains("line 79")))));
    }
    assert!(!slow.is_paused());
    b.output(&id, b"after");
    let again = grids(&drain(&mut slow, Duration::from_millis(200)));
    assert!(!again.is_empty(), "frames flow again");
    assert!(again.iter().all(|g| g.0 > caught_version(&caught)), "only frames after the snapshot");
}

#[cfg(feature = "wire")]
fn caught_version(v: &[ViewerOutbound]) -> u64 {
    match &v[0] {
        ViewerOutbound::Grid(f) => f.version,
        _ => unreachable!(),
    }
}

/// Refresh requests: one comes at once, a burst folds into one more
/// after the pacing interval.
#[test]
fn refresh_requests_are_coalesced_and_paced() {
    let b = FakePtyBackend::new();
    let (s, _id) = new_session(&b, SessionOptions::default());
    let mut v = viewer(&s, WATCH, WireFormat::Json, 80, 24);
    v.initial_frames();
    std::thread::sleep(Duration::from_millis(450));
    drain(&mut v, Duration::from_millis(30));
    v.handle_inbound(ViewerInbound::Resync).unwrap();
    let got = grids(&drain(&mut v, Duration::from_millis(50)));
    assert_eq!(got.iter().filter(|g| g.1).count(), 1, "one refresh at once: {got:?}");
    for _ in 0..10 {
        v.handle_inbound(ViewerInbound::Resync).unwrap();
    }
    let soon = grids(&drain(&mut v, Duration::from_millis(50)));
    assert_eq!(soon.iter().filter(|g| g.1).count(), 0, "paced: {soon:?}");
    let later = grids(&drain(&mut v, Duration::from_millis(400)));
    assert_eq!(later.iter().filter(|g| g.1).count(), 1, "the burst folded into one: {later:?}");
}

#[test]
fn input_past_the_budget_is_refused_as_busy() {
    let b = FakePtyBackend::new();
    let (s, id) = new_session(&b, SessionOptions { input_budget: 2048, ..SessionOptions::default() });
    let mut v = viewer(&s, FULL, WireFormat::Json, 80, 24);
    b.stall_input(&id, true);
    let mut busy = false;
    for _ in 0..20 {
        let r = v.handle_inbound(ViewerInbound::Input(vec![b'a'; 500])).unwrap();
        if r.iter().any(|o| matches!(o, ViewerOutbound::InputDenied(InputDenyReason::Busy))) {
            busy = true;
            break;
        }
    }
    assert!(busy);
    b.stall_input(&id, false);
}

/// An authorizer whose access can be taken away.
struct Revocable {
    generation: AtomicU64,
    revoked: AtomicBool,
}

impl Authorizer for Revocable {
    type Context = ();
    fn capabilities(&self, _: &()) -> ViewerCapabilities {
        ViewerCapabilities::FULL
    }
    fn still_authorized(&self, _: &()) -> Result<(), AuthRevoked> {
        if self.revoked.load(Ordering::SeqCst) {
            Err(AuthRevoked::new("revoked"))
        } else {
            Ok(())
        }
    }
    fn auth_generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }
}

#[test]
fn a_revoked_viewer_is_refused_on_its_next_frame() {
    let b = FakePtyBackend::new();
    let (s, _id) = new_session(&b, SessionOptions::default());
    let auth = Arc::new(Revocable { generation: AtomicU64::new(1), revoked: AtomicBool::new(false) });
    let mut v = s.attach_viewer(ViewerOptions::new(()), Arc::clone(&auth)).unwrap();
    v.initial_frames();
    v.handle_inbound(ViewerInbound::Resize { cols: 80, rows: 24 }).unwrap();
    v.check_auth().unwrap();
    // Revoked without a generation bump: only the explicit check sees it.
    auth.revoked.store(true, Ordering::SeqCst);
    assert!(v.handle_inbound(ViewerInbound::Resize { cols: 80, rows: 24 }).is_ok());
    assert!(v.check_auth().is_err());
    // A generation bump: the very next frame is refused.
    auth.generation.store(2, Ordering::SeqCst);
    assert!(v.handle_inbound(ViewerInbound::Resync).is_err());
    assert!(v.next_outbound(Duration::from_millis(10)).is_err());
    assert!(matches!(s.attach_viewer(ViewerOptions::new(()), auth), Err(kessel_term::Error::Unauthorized(_))));
}

/// The last frame goes out before the exit, then nothing.
#[test]
fn viewers_get_the_last_frame_then_the_exit() {
    let b = FakePtyBackend::new();
    let (s, id) = new_session(&b, SessionOptions::default());
    let mut v = viewer(&s, WATCH, WireFormat::Json, 80, 24);
    v.initial_frames();
    b.output(&id, b"goodbye");
    b.exit(&id, kessel_term::ExitStatus::code(0));
    let got = drain(&mut v, Duration::from_secs(2));
    let exit_at = got.iter().position(|o| matches!(o, ViewerOutbound::Exited(st) if st.success())).expect("an exit");
    let bye_at = got.iter().position(|o| matches!(o, ViewerOutbound::Grid(f) if f.json().contains("goodbye"))).expect("the last frame");
    assert!(bye_at < exit_at, "{got:?}");
    assert_eq!(exit_at, got.len() - 1, "nothing after the exit");
    assert!(v.next_outbound(Duration::from_millis(10)).unwrap().is_none());
}

/// One message with a huge size is clamped, never built.
#[test]
fn a_huge_resize_from_a_viewer_is_bounded() {
    let b = FakePtyBackend::new();
    let (s, _id) = new_session(&b, SessionOptions::default());
    let mut v = viewer(&s, FULL, WireFormat::Json, 80, 24);
    v.handle_inbound(ViewerInbound::SetActive { active: true, cols: Some(65535), rows: Some(65535) }).unwrap();
    wait_for("the bound", || s.dims() == (kessel_term::MAX_COLS as u16, kessel_term::MAX_ROWS as u16));
    v.handle_inbound(ViewerInbound::Resize { cols: 0, rows: 0 }).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(s.dims(), (kessel_term::MAX_COLS as u16, kessel_term::MAX_ROWS as u16), "0x0 is no size");
}

/// A watcher's size is remembered but never elected: when the
/// active claimer leaves, the claimer takes over, not the watcher seen
/// last; nor does a viewer that switched itself to watcher mode.
#[test]
fn a_watcher_is_never_elected() {
    let b = FakePtyBackend::new();
    let (s, _id) = new_session(&b, SessionOptions::default());
    let mut a = viewer(&s, FULL, WireFormat::Json, 120, 40);
    let mut claimer = viewer(&s, FULL, WireFormat::Json, 90, 30);
    let mut watcher = viewer(&s, WATCH, WireFormat::Json, 60, 20);
    let mut turned = viewer(&s, FULL, WireFormat::Json, 70, 22);
    a.handle_inbound(ViewerInbound::SetActive { active: true, cols: Some(120), rows: Some(40) }).unwrap();
    wait_for("120x40", || s.dims() == (120, 40));
    claimer.handle_inbound(ViewerInbound::Resize { cols: 90, rows: 30 }).unwrap();
    turned.handle_inbound(ViewerInbound::Resize { cols: 70, rows: 22 }).unwrap();
    turned.handle_inbound(ViewerInbound::SetMode { claimer: false }).unwrap();
    watcher.handle_inbound(ViewerInbound::Resize { cols: 60, rows: 20 }).unwrap();
    drop(a);
    wait_for("the claimer's size", || s.dims() == (90, 30));
    assert!(claimer.is_active());
    assert!(!watcher.is_active() && !turned.is_active());
}

/// An authorizer whose access can be taken away and given back.
struct Flip {
    generation: AtomicU64,
    revoked: AtomicBool,
}

impl Authorizer for Flip {
    type Context = ();
    fn capabilities(&self, _: &()) -> ViewerCapabilities {
        ViewerCapabilities::FULL
    }
    fn still_authorized(&self, _: &()) -> Result<(), AuthRevoked> {
        if self.revoked.load(Ordering::SeqCst) {
            Err(AuthRevoked::new("revoked"))
        } else {
            Ok(())
        }
    }
    fn auth_generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }
}

/// A revocation is latched (access given back later doesn't revive
/// the viewer) and gives up the active claim at once.
#[test]
fn a_revocation_is_latched_and_releases_the_claim() {
    let b = FakePtyBackend::new();
    let (s, _id) = new_session(&b, SessionOptions::default());
    let auth = Arc::new(Flip { generation: AtomicU64::new(1), revoked: AtomicBool::new(false) });
    let mut v = s.attach_viewer(ViewerOptions::new(()).viewport(80, 24), Arc::clone(&auth)).unwrap();
    v.handle_inbound(ViewerInbound::Input(b"x".to_vec())).unwrap();
    assert!(v.is_active());
    auth.revoked.store(true, Ordering::SeqCst);
    auth.generation.store(2, Ordering::SeqCst);
    assert!(v.handle_inbound(ViewerInbound::Resync).is_err());
    assert!(!v.is_active(), "the claim went with the access");
    auth.revoked.store(false, Ordering::SeqCst);
    assert!(v.check_auth().is_err(), "latched");
    assert!(v.next_outbound(Duration::from_millis(10)).is_err(), "latched");
    assert!(v.handle_inbound(ViewerInbound::Input(b"y".to_vec())).is_err(), "latched");
}

/// A viewer can't attach to a session that ended; one attached as
/// it ended gets the end, then nothing, without spinning.
#[test]
fn an_ended_session_takes_no_viewer_and_ends_the_ones_it_has() {
    let b = FakePtyBackend::new();
    let (s, id) = new_session(&b, SessionOptions::default());
    let mut v = viewer(&s, WATCH, WireFormat::Json, 80, 24);
    b.exit(&id, kessel_term::ExitStatus::code(2));
    wait_for("exit", || !s.is_child_alive());
    assert!(matches!(s.attach_viewer(ViewerOptions::new(WATCH), Arc::new(Fixed)), Err(kessel_term::Error::Closed)));
    let t = Instant::now();
    let got = drain(&mut v, Duration::from_secs(2));
    assert!(matches!(got.last(), Some(ViewerOutbound::Exited(st)) if st.code == Some(2)), "{got:?}");
    assert!(v.next_outbound(Duration::from_millis(200)).unwrap().is_none());
    assert!(t.elapsed() < Duration::from_secs(5));
}

/// A viewer's mirror of the visible screen, kept from its frames.
fn mirror(frames: &[ViewerOutbound], rows: &mut Vec<String>) {
    for o in frames {
        let ViewerOutbound::Grid(f) = o else { continue };
        let text = |runs: &[kessel_grid::grid_snapshot::CellRun]| runs.iter().map(|r| r.text.as_str()).collect::<String>().trim_end().to_string();
        match f.payload() {
            kessel_term::GridPayload::Snapshot(s) => *rows = s.grid.iter().map(|r| text(r)).collect(),
            kessel_term::GridPayload::Delta(d) => {
                for dr in &d.damaged_rows {
                    if dr.row < rows.len() {
                        rows[dr.row] = text(&dr.runs);
                    }
                }
            }
        }
    }
}

/// Viewers attaching at once, while output streams in and
/// as the first viewer: every viewer's mirror ends equal to the screen (a
/// second drain of the damage, or a drain racing an attach, would lose a
/// row for one of them). A race test: it runs many rounds.
#[test]
fn viewers_attaching_together_each_see_every_change() {
    for round in 0..30 {
        let b = FakePtyBackend::new();
        let (s, id) = new_session(&b, SessionOptions::default());
        let writer = {
            let (b, id) = (b.clone(), id.clone());
            std::thread::spawn(move || {
                for i in 0..40 {
                    b.output(&id, format!("\x1b[{};1Hrow {i} of {round}", i % 20 + 1).as_bytes());
                    if i % 7 == 0 {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            })
        };
        let handles: Vec<_> = (0..3)
            .map(|_| {
                let s = s.clone();
                std::thread::spawn(move || {
                    let mut v = s.attach_viewer(ViewerOptions::new(()), Arc::new(AllowAll)).unwrap();
                    let mut rows = Vec::new();
                    mirror(&v.initial_frames(), &mut rows);
                    (v, rows)
                })
            })
            .collect();
        writer.join().unwrap();
        let mut viewers: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let last = format!("row 39 of {round}");
        wait_for("the last row on the screen", || s.visible_text_rows().iter().any(|r| r == &last));
        let want = s.visible_text_rows();
        for (v, rows) in viewers.iter_mut() {
            let got = drain(v, Duration::from_millis(150));
            mirror(&got, rows);
            assert_eq!(rows, &want, "round {round}: a viewer's mirror lost a change");
        }
    }
}

/// A wake from another thread ends a viewer's long wait at once.
#[test]
fn a_waker_ends_the_wait() {
    let b = FakePtyBackend::new();
    let (s, _id) = new_session(&b, SessionOptions::default());
    let mut v = viewer(&s, FULL, WireFormat::Json, 80, 24);
    drain(&mut v, Duration::from_millis(300));
    let w = v.waker();
    let t = std::thread::spawn(move || {
        let start = Instant::now();
        let got = v.next_outbound(Duration::from_secs(10)).expect("not revoked");
        (start.elapsed(), got.is_none())
    });
    std::thread::sleep(Duration::from_millis(200));
    let woke_at = Instant::now();
    w.wake();
    let (_, none) = t.join().unwrap();
    assert!(woke_at.elapsed() < Duration::from_millis(500), "the wait went on {:?} after the wake", woke_at.elapsed());
    assert!(none, "nothing was ready");
}

/// A title reset reaches viewers as an empty title and clears an unlocked
/// label; a locked one stays.
#[test]
fn a_title_reset_is_an_empty_title() {
    let b = FakePtyBackend::new();
    let (s, id) = new_session(&b, SessionOptions::default());
    let mut v = viewer(&s, FULL, WireFormat::Json, 80, 24);
    let ev = s.subscribe_events();
    // Push the program's (unset) title, set one, pop: the pop resets it.
    b.output(&id, b"\x1b[22;0t\x1b]2;first\x07");
    wait_for("the title", || s.label().0 == "first");
    drain(&mut v, Duration::from_millis(300));
    b.output(&id, b"\x1b[23;0t");
    let t = Instant::now();
    loop {
        match ev.recv_timeout(Duration::from_millis(50)) {
            Ok(kessel_term::SessionEvent::ResetTitle) => break,
            _ => assert!(t.elapsed() < Duration::from_secs(10), "no title reset"),
        }
    }
    wait_for("the label to clear", || s.label().0.is_empty());
    let out = drain(&mut v, Duration::from_millis(300));
    assert!(out.iter().any(|o| matches!(o, ViewerOutbound::Title(t) if t.is_empty())), "{out:?}");
    assert!(out.iter().any(|o| matches!(o, ViewerOutbound::Label { label, .. } if label.is_empty())), "{out:?}");
    s.set_label("mine".into(), true);
    b.output(&id, b"\x1b[22;0t\x1b]2;x\x07\x1b[23;0tz");
    wait_for("z", || s.visible_text_rows()[0].contains('z'));
    assert_eq!(s.label().0, "mine", "a locked label ignores a reset");
}
