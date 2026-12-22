//! A session's life on the in-memory host: spawn, output on the screen,
//! input and its budget, query replies, titles and labels, resizes and
//! pins, detach and adopt (exact, past a gap, replay only), kill and exit.
//! No process, no PTY; every wait is bounded and fails loudly.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kessel_term::backend::fake::FakePtyBackend;
use kessel_term::{
    AdoptedScreen, ExitStatus, LabelSource, MemorySnapshotStore, RecvError, Session, SessionEvent, SessionId, SessionOptions, SnapshotStore, SpawnSpec,
    WriteRefused,
};

static SEQ: AtomicUsize = AtomicUsize::new(0);

fn id() -> SessionId {
    SessionId::new(format!("s-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::SeqCst))).unwrap()
}

fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
    let t = Instant::now();
    while !cond() {
        assert!(t.elapsed() < Duration::from_secs(10), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn screen_has(s: &Session, text: &str) -> bool {
    s.visible_text_rows().iter().any(|r| r.contains(text))
}

fn spawn(b: &FakePtyBackend, opts: SessionOptions) -> (Session, SessionId) {
    let id = id();
    let s = Session::spawn(id.clone(), SpawnSpec::new(["prog"]).size(40, 10), Arc::new(b.clone()), opts).unwrap();
    (s, id)
}

#[test]
fn output_reaches_the_screen_and_input_reaches_the_program() {
    let b = FakePtyBackend::new();
    let (s, id) = spawn(&b, SessionOptions::default());
    assert_eq!(s.backend_name(), "fake");
    assert_eq!(s.dims(), (40, 10));
    b.output(&id, "hello \x1b[1mwörld\x1b[0m\r\n".as_bytes());
    wait_for("hello on screen", || screen_has(&s, "hello wörld"));
    s.try_write(b"ls\r").unwrap();
    assert!(b.wait_input(&id, b"ls\r", Duration::from_secs(10)));
    assert!(s.is_child_alive());
    assert!(!s.is_adopted() && s.is_live());
    let snap = s.snapshot();
    assert_eq!((snap.cols, snap.rows), (40, 10));
    assert_eq!(snap.pane_id, id.as_str());
}

/// A query from the program is answered into its input; the answer is
/// never an event.
#[test]
fn queries_are_answered_into_the_input() {
    let b = FakePtyBackend::new();
    let (s, id) = spawn(&b, SessionOptions::default());
    let ev = s.subscribe_events();
    b.output(&id, b"\x1b[6n");
    assert!(b.wait_input(&id, b"\x1b[1;1R", Duration::from_secs(10)), "cursor position report");
    while let Ok(e) = ev.try_recv() {
        assert!(matches!(e, SessionEvent::Wakeup), "unexpected {e:?}");
    }
}

#[test]
fn titles_set_the_label_unless_it_is_locked() {
    let b = FakePtyBackend::new();
    let (s, id) = spawn(&b, SessionOptions::default());
    let ev = s.subscribe_events();
    b.output(&id, b"\x1b]2;first\x07");
    wait_for("label", || s.label().0 == "first");
    let mut seen = Vec::new();
    while let Ok(e) = ev.recv_timeout(Duration::from_millis(50)) {
        seen.push(e);
    }
    assert!(seen.contains(&SessionEvent::Title("first".into())));
    assert!(seen.contains(&SessionEvent::LabelChanged("first".into())));
    s.set_label("mine".into(), true);
    assert_eq!(s.label(), ("mine".to_string(), LabelSource::Locked));
    b.output(&id, b"\x1b]2;second\x07x");
    wait_for("x", || screen_has(&s, "x"));
    assert_eq!(s.label().0, "mine", "a locked label ignores titles");
    let meta = b.meta(&id).unwrap();
    assert_eq!(meta["kessel_term"]["label"], "mine");
    assert_eq!(meta["kessel_term"]["label_source"], "locked");
}

#[test]
fn bells_are_events() {
    let b = FakePtyBackend::new();
    let (s, id) = spawn(&b, SessionOptions::default());
    let ev = s.subscribe_events();
    b.output(&id, b"\x07");
    let t = Instant::now();
    loop {
        match ev.recv_timeout(Duration::from_secs(10)) {
            Ok(SessionEvent::Bell) => break,
            Ok(_) => {}
            other => panic!("no bell: {other:?}"),
        }
        assert!(t.elapsed() < Duration::from_secs(10));
    }
    drop(s);
}

/// A program that stops reading: input fills the budget and is refused
/// whole, never blocking the caller; it drains when the program reads.
#[test]
fn the_input_budget_refuses_instead_of_blocking() {
    let b = FakePtyBackend::new();
    let opts = SessionOptions { input_budget: 4096, ..SessionOptions::default() };
    let (s, id) = spawn(&b, opts);
    b.stall_input(&id, true);
    let mut refused = None;
    for _ in 0..100 {
        if let Err(e) = s.try_write(&[b'a'; 1000]) {
            refused = Some(e);
            break;
        }
    }
    assert!(matches!(refused, Some(WriteRefused::Busy { budget: 4096, .. })), "{refused:?}");
    assert!(s.queued_input() > 0);
    b.stall_input(&id, false);
    wait_for("drained", || s.queued_input() == 0);
    s.try_write(b"ok").unwrap();
}

/// A real size change clears the screen (the program repaints) but keeps
/// what it showed for a reader; a same-size request does nothing; a pin
/// holds the size.
#[test]
fn resizes_and_pins() {
    let b = FakePtyBackend::new();
    let (s, id) = spawn(&b, SessionOptions::default());
    b.output(&id, b"before resize");
    wait_for("text", || screen_has(&s, "before resize"));
    assert_eq!(s.apply_resize_now(40, 10), (40, 10));
    assert_eq!(s.resizes_applied(), 0, "same size: nothing applied");
    assert_eq!(s.apply_resize_now(60, 20), (60, 20));
    assert_eq!(b.resizes(&id), vec![(60, 20)]);
    assert!(!screen_has(&s, "before resize"), "cleared for the repaint");
    assert_eq!(s.screen_before_resize().unwrap()[0], "before resize");
    s.set_keep_screen_on_resize(true);
    b.output(&id, b"kept");
    wait_for("kept", || screen_has(&s, "kept"));
    s.apply_resize_now(70, 20);
    assert!(screen_has(&s, "kept"), "kept on resize");
    s.set_pinned(Some((50, 15)), Some("owner".into()));
    wait_for("pinned size", || s.dims() == (50, 15));
    assert_eq!(s.apply_resize_now(100, 50), (50, 15), "the pin holds");
    assert_eq!(s.pinned_set_by().as_deref(), Some("owner"));
    assert_eq!(b.meta(&id).unwrap()["kessel_term"]["pin"]["cols"], 50);
    s.set_pinned(None, None);
    assert_eq!(s.pinned(), None);
    assert_eq!(s.apply_resize_now(100, 50), (100, 50));
}

/// A burst of resize requests coalesces into the newest size.
#[test]
fn a_resize_burst_coalesces() {
    let b = FakePtyBackend::new();
    let (s, id) = spawn(&b, SessionOptions::default());
    s.request_resize(80, 24);
    for c in 81..90 {
        s.request_resize(c, 24);
    }
    wait_for("the last size", || s.dims() == (89, 24));
    std::thread::sleep(Duration::from_millis(200));
    let applied = b.resizes(&id);
    assert_eq!(applied.first(), Some(&(80, 24)), "the first request applies at once");
    assert_eq!(applied.last(), Some(&(89, 24)));
    assert!(applied.len() <= 3, "coalesced: {applied:?}");
}

#[test]
fn an_exit_is_reported_after_the_last_output() {
    let b = FakePtyBackend::new();
    let store = Arc::new(MemorySnapshotStore::new());
    let (s, id) = spawn(&b, SessionOptions { snapshots: Some(store.clone()), ..SessionOptions::default() });
    let ev = s.subscribe_events();
    b.output(&id, b"last words");
    wait_for("last words", || screen_has(&s, "last words"));
    assert!(s.checkpoint_now(), "a checkpoint was written");
    assert!(store.load(&id).unwrap().is_some(), "and is in the store");
    b.exit(&id, ExitStatus::code(7));
    wait_for("exit", || !s.is_child_alive());
    assert!(screen_has(&s, "last words"));
    assert_eq!(s.exit_status(), Some(ExitStatus::code(7)));
    let mut got_exit = false;
    loop {
        match ev.recv_timeout(Duration::from_secs(10)) {
            Ok(SessionEvent::Exited(st)) => {
                assert_eq!(st, ExitStatus::code(7));
                got_exit = true;
            }
            Ok(_) => {}
            Err(RecvError::Closed) => break,
            Err(e) => panic!("{e:?}"),
        }
    }
    assert!(got_exit);
    assert!(store.load(&id).unwrap().is_none(), "an ended session's screen is removed");
    assert_eq!(s.try_write(b"x"), Err(WriteRefused::Closed));
}

#[test]
fn kill_ends_the_program_and_dropping_a_session_kills_it() {
    let b = FakePtyBackend::new();
    let (s, id) = spawn(&b, SessionOptions::default());
    s.kill().unwrap();
    s.kill().unwrap();
    assert!(b.was_killed(&id));
    wait_for("exit", || !s.is_child_alive());

    let (s, id) = spawn(&b, SessionOptions::default());
    let ev = s.subscribe_events();
    drop(s);
    assert!(b.was_killed(&id), "dropped without detach: killed");
    drop(ev);
}

/// Detach saves the screen; a new controller adopts it exactly (the whole
/// scrollback even though the ring kept less) and replays only the tail.
#[test]
fn detach_then_adopt_restores_the_screen_exactly() {
    let b = FakePtyBackend::new();
    b.set_ring_capacity(256);
    let store = Arc::new(MemorySnapshotStore::new());
    let opts = || SessionOptions { snapshots: Some(store.clone() as Arc<dyn SnapshotStore>), ..SessionOptions::default() };
    let (s, id) = spawn(&b, opts());
    for i in 0..60 {
        b.output(&id, format!("line {i}\r\n").as_bytes());
    }
    b.output(&id, b"\x1b[?2004hpartial \x1b[3");
    wait_for("line 59", || screen_has(&s, "line 59"));
    s.set_label("agent".into(), true);
    s.set_pinned(Some((40, 10)), None);
    let before = s.scan_rows(1000);
    let r = s.detach().unwrap();
    assert!(r.saved);
    assert_eq!(r.reader_pos - r.safe_offset, 3, "the unfinished CSI is replayed, not saved");
    assert!(s.is_detached());
    s.kill().unwrap();
    assert!(!b.was_killed(&id), "a detached session is never killed");
    drop(s);
    assert!(!b.was_killed(&id));

    // The program goes on while nobody reads.
    b.output(&id, b"1mbold\r\nafter\r\n\x1b[6n");
    let a = Session::adopt(id.clone(), Arc::new(b.clone()), opts()).unwrap();
    assert_eq!(a.adopted_screen(), Some(AdoptedScreen::Restored));
    assert!(a.is_adopted() && a.is_live());
    wait_for("after", || screen_has(&a, "after"));
    let rows = a.scan_rows(1000);
    assert_eq!(
        rows.iter().filter(|r| r.text.starts_with("line ")).count(),
        before.iter().filter(|r| r.text.starts_with("line ")).count(),
        "the whole scrollback came back"
    );
    assert!(rows.iter().any(|r| r.text == "partial bold"), "the split CSI completed: {rows:?}");
    assert!(a.bracketed_paste_active(), "modes restored");
    assert_eq!(a.label(), ("agent".to_string(), LabelSource::Locked));
    assert_eq!(a.pinned(), Some((40, 10)));
    assert!(!b.input(&id).windows(2).any(|w| w == b"\x1b["), "a replayed query is never answered again");
    // Live queries are answered.
    b.output(&id, b"\x1b[6n");
    assert!(b.wait_input(&id, b"R", Duration::from_secs(10)));
}

/// Adopt with no saved screen: the ring replays; replayed bells are not
/// signalled; a ring that moved past the saved screen keeps its text.
#[test]
fn adopt_without_a_screen_and_past_a_gap() {
    let b = FakePtyBackend::new();
    let (s, id) = spawn(&b, SessionOptions::default());
    b.output(&id, b"from the ring\x07\r\n");
    wait_for("ring", || screen_has(&s, "from the ring"));
    s.detach().unwrap();
    drop(s);
    let a = Session::adopt(id.clone(), Arc::new(b.clone()), SessionOptions::default()).unwrap();
    let ev = a.subscribe_events();
    assert_eq!(a.adopted_screen(), Some(AdoptedScreen::Replayed));
    assert!(screen_has(&a, "from the ring"));
    b.output(&id, b"live\x07");
    let mut bells = 0;
    let t = Instant::now();
    while t.elapsed() < Duration::from_millis(300) {
        if let Ok(SessionEvent::Bell) = ev.recv_timeout(Duration::from_millis(20)) {
            bells += 1;
        }
    }
    assert_eq!(bells, 1, "only the live bell");
    a.detach().unwrap();
    drop(a);

    // Past a gap: save, then more output than the ring holds.
    let b = FakePtyBackend::new();
    b.set_ring_capacity(64);
    let store = Arc::new(MemorySnapshotStore::new());
    let opts = || SessionOptions { snapshots: Some(store.clone() as Arc<dyn SnapshotStore>), ..SessionOptions::default() };
    let (s, id) = spawn(&b, opts());
    b.output(&id, b"saved text\r\n");
    wait_for("saved", || screen_has(&s, "saved text"));
    s.detach().unwrap();
    drop(s);
    for i in 0..20 {
        b.output(&id, format!("lost {i:02}\r\n").as_bytes());
    }
    let a = Session::adopt(id.clone(), Arc::new(b.clone()), opts()).unwrap();
    assert_eq!(a.adopted_screen(), Some(AdoptedScreen::Scrollback));
    let rows = a.scan_rows(1000);
    let texts: Vec<&str> = rows.iter().map(|r| r.text.as_str()).collect();
    let saved_at = texts.iter().position(|t| *t == "saved text").expect("the saved text is kept");
    let ring_at = texts.iter().position(|t| t.contains("lost 19")).expect("the ring replayed");
    assert!(saved_at < ring_at, "{texts:?}");
}

#[test]
fn a_lost_host_ends_the_session() {
    let b = FakePtyBackend::new();
    let (s, _id) = spawn(&b, SessionOptions::default());
    let ev = s.subscribe_events();
    b.lose_host();
    wait_for("end", || !s.is_child_alive());
    let mut lost = false;
    while let Ok(e) = ev.recv_timeout(Duration::from_millis(200)) {
        lost |= matches!(e, SessionEvent::HostLost(_));
    }
    assert!(lost);
}

/// Event subscribers never count as viewers.
#[test]
fn subscribers_are_not_viewers() {
    let b = FakePtyBackend::new();
    let (s, _id) = spawn(&b, SessionOptions::default());
    let _a = s.subscribe_events();
    let _b = s.subscribe_events();
    assert_eq!(s.viewer_count(), 0);
    assert!(!s.ever_attached());
}

/// No size from anywhere builds a screen past the bounds.
#[test]
fn sizes_are_bounded() {
    let b = FakePtyBackend::new();
    let (s, id) = spawn(&b, SessionOptions::default());
    assert_eq!(s.apply_resize_now(65535, 65535), (kessel_term::MAX_COLS as u16, kessel_term::MAX_ROWS as u16));
    assert_eq!(b.size(&id), Some((kessel_term::MAX_COLS as u16, kessel_term::MAX_ROWS as u16)));
    s.request_resize(0, 0);
    wait_for("1x1", || s.dims() == (1, 1));
}

/// A tap sees every byte, live or replayed, with its offset, then the
/// close.
#[test]
fn a_tap_sees_the_raw_output() {
    use kessel_term::ByteTap;
    use std::sync::Mutex;
    #[derive(Default)]
    struct Rec {
        seen: Mutex<Vec<(u64, Vec<u8>, bool)>>,
        reattached: Mutex<Vec<(bool, u64)>>,
        closed: Mutex<bool>,
    }
    impl ByteTap for Rec {
        fn on_bytes(&self, offset: u64, bytes: &[u8], is_live: bool) {
            self.seen.lock().unwrap().push((offset, bytes.to_vec(), is_live));
        }
        fn on_reattach(&self, gapped: bool, live_end: u64) {
            self.reattached.lock().unwrap().push((gapped, live_end));
        }
        fn on_close(&self) {
            *self.closed.lock().unwrap() = true;
        }
    }
    let b = FakePtyBackend::new();
    let tap = Arc::new(Rec::default());
    let (s, id) = spawn(&b, SessionOptions { taps: vec![tap.clone()], ..SessionOptions::default() });
    b.output(&id, b"abc");
    b.output(&id, b"de");
    wait_for("de", || screen_has(&s, "abcde"));
    {
        // However the reads fell: contiguous offsets from 0, all live.
        let seen = tap.seen.lock().unwrap();
        let mut at = 0;
        let mut all = Vec::new();
        for (offset, bytes, live) in seen.iter() {
            assert_eq!(*offset, at);
            assert!(*live);
            at += bytes.len() as u64;
            all.extend_from_slice(bytes);
        }
        assert_eq!(all, b"abcde");
    }
    s.detach().unwrap();
    assert!(*tap.closed.lock().unwrap());
    drop(s);
    b.output(&id, b"f");
    let tap2 = Arc::new(Rec::default());
    let a = Session::adopt(id.clone(), Arc::new(b.clone()), SessionOptions { taps: vec![tap2.clone()], ..SessionOptions::default() }).unwrap();
    assert!(screen_has(&a, "abcdef"));
    let seen = tap2.seen.lock().unwrap().clone();
    assert_eq!(seen, vec![(0, b"abcdef".to_vec(), false)], "the replay is not live");
    assert_eq!(*tap2.reattached.lock().unwrap(), vec![(false, 6)]);
}

/// A host that drops bytes without saying so (no gap event): the first
/// data during an adoption is past the saved screen, and the saved text is
/// still kept above what the ring replays.
#[test]
fn an_implicit_gap_on_the_first_data_keeps_the_saved_screen() {
    use kessel_term::backend::{OutputEvent, PtyBackend, PtyOutput, SpawnedPty};
    struct Silent(Box<dyn PtyOutput>);
    impl PtyOutput for Silent {
        fn next(&mut self) -> Result<OutputEvent, kessel_term::Error> {
            loop {
                match self.0.next()? {
                    OutputEvent::Gap { .. } => continue,
                    ev => return Ok(ev),
                }
            }
        }
    }
    struct NoGaps(FakePtyBackend);
    impl PtyBackend for NoGaps {
        fn name(&self) -> &'static str {
            "no-gaps"
        }
        fn spawn(&self, id: &SessionId, spec: &SpawnSpec) -> Result<SpawnedPty, kessel_term::Error> {
            self.0.spawn(id, spec)
        }
        // It also says it still has everything, so the adoption takes the
        // saved screen as exact and learns otherwise only from the offsets.
        fn list(&self) -> Result<Vec<kessel_term::backend::HostedSession>, kessel_term::Error> {
            Ok(self.0.list()?.into_iter().map(|h| kessel_term::backend::HostedSession { start: 0, ..h }).collect())
        }
        fn attach(&self, id: &SessionId, from: u64) -> Result<SpawnedPty, kessel_term::Error> {
            let mut p = self.0.attach(id, from)?;
            p.output = Box::new(Silent(p.output));
            Ok(p)
        }
    }
    let b = FakePtyBackend::new();
    // A short ring: what it replays fits below the saved rows, so only a
    // rebuild moves them off the screen.
    b.set_ring_capacity(32);
    let store = Arc::new(MemorySnapshotStore::new());
    let opts = || SessionOptions { snapshots: Some(store.clone() as Arc<dyn SnapshotStore>), ..SessionOptions::default() };
    let (s, id) = spawn(&b, opts());
    b.output(&id, b"saved text\r\nmark\r\n");
    wait_for("saved", || screen_has(&s, "mark"));
    s.detach().unwrap();
    drop(s);
    for i in 0..20 {
        b.output(&id, format!("lost {i:02}\r\n").as_bytes());
    }
    let a = Session::adopt(id.clone(), Arc::new(NoGaps(b.clone())), opts()).unwrap();
    assert_eq!(a.adopted_screen(), Some(AdoptedScreen::Restored), "the host's lie was believed");
    wait_for("the ring", || a.scan_rows(1000).iter().any(|r| r.text.contains("lost 19")));
    // Past the gap the saved rows went up into the scrollback and the ring
    // starts on a blank screen, as after an explicit gap.
    let visible = a.visible_text_rows();
    assert!(!visible.iter().any(|r| r == "saved text"), "the saved screen was not rebuilt past the gap: {visible:?}");
    let rows = a.scan_rows(1000);
    let texts: Vec<&str> = rows.iter().map(|r| r.text.as_str()).collect();
    let saved_at = texts.iter().position(|t| *t == "saved text").unwrap_or_else(|| panic!("the saved text was lost: {texts:?}"));
    let ring_at = texts.iter().position(|t| t.contains("lost 19")).expect("the ring replayed");
    assert!(saved_at < ring_at, "{texts:?}");
}
