//! OSC 5377 through a whole session on the in-memory host: consent off by
//! default, live-only answers, presence from real viewers, and `attached`
//! after an adoption, with the counters kept in the host's meta.

#![cfg(feature = "osc-5377")]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kessel_term::backend::fake::FakePtyBackend;
use kessel_term::osc5377::Osc5377Options;
use kessel_term::osc_5377::Features;
use kessel_term::{AllowAll, MemorySnapshotStore, Session, SessionId, SessionOptions, SnapshotStore, SpawnSpec, ViewerInbound, ViewerOptions};

static SEQ: AtomicUsize = AtomicUsize::new(0);

fn id() -> SessionId {
    SessionId::new(format!("o-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::SeqCst))).unwrap()
}

fn wait_input(b: &FakePtyBackend, id: &SessionId, needle: &str) -> String {
    assert!(b.wait_input(id, needle.as_bytes(), Duration::from_secs(10)), "never sent {needle:?}; got {:?}", String::from_utf8_lossy(&b.input(id)));
    String::from_utf8_lossy(&b.input(id)).into_owned()
}

/// Output, then a marker; returns once both were read and any reply written.
fn say(b: &FakePtyBackend, s: &Session, id: &SessionId, text: &str) {
    let marker = format!("[{}]", SEQ.fetch_add(1, Ordering::SeqCst));
    b.output(id, format!("{text}{marker}").as_bytes());
    let t = Instant::now();
    while !s.visible_text_rows().iter().any(|r| r.contains(&marker)) || s.queued_input() > 0 {
        assert!(t.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(2));
    }
    std::thread::sleep(Duration::from_millis(5));
}

const QUERY: &str = "\x1b]5377;query:v=1\x1b\\";
const SUB_ALL: &str = "\x1b]5377;subscribe:features=attached,presence,repaint\x1b\\";

#[test]
fn consent_is_off_until_the_embedder_grants_it() {
    let b = FakePtyBackend::new();
    let id = id();
    let s = Session::spawn(id.clone(), SpawnSpec::new(["p"]), Arc::new(b.clone()), SessionOptions::default()).unwrap();
    say(&b, &s, &id, QUERY);
    assert!(b.input(&id).is_empty(), "no reply without consent");
    assert!(!s.osc5377_state().consent);
    s.grant_osc5377_consent();
    say(&b, &s, &id, QUERY);
    let got = wait_input(&b, &id, "capabilities");
    assert!(got.contains("features=attached,repaint"), "presence withheld by default: {got}");
    say(&b, &s, &id, SUB_ALL);
    assert_eq!(s.osc5377_state().subscribed, Features::ATTACHED | Features::REPAINT);
    s.revoke_osc5377_consent();
    assert_eq!(s.osc5377_state().subscribed, Features::NONE);
    b.clear_input(&id);
    say(&b, &s, &id, QUERY);
    assert!(b.input(&id).is_empty(), "revoked: silent again");
}

#[test]
fn presence_follows_the_viewers_when_offered() {
    let b = FakePtyBackend::new();
    let id = id();
    let opts = SessionOptions { osc5377: Osc5377Options { supported: Features::ALL }, ..SessionOptions::default() };
    let s = Session::spawn(id.clone(), SpawnSpec::new(["p"]), Arc::new(b.clone()), opts).unwrap();
    s.grant_osc5377_consent();
    say(&b, &s, &id, "\x1b]5377;subscribe:features=presence\x1b\\");
    b.clear_input(&id);
    let mut v = s.attach_viewer(ViewerOptions::new(()).viewport(80, 24), Arc::new(AllowAll)).unwrap();
    let got = wait_input(&b, &id, "presence:viewers=1");
    assert!(got.contains("presence:viewers=1:active=0"), "{got}");
    v.handle_inbound(ViewerInbound::SetActive { active: true, cols: Some(80), rows: Some(24) }).unwrap();
    let got = wait_input(&b, &id, "active=1");
    assert!(got.contains("reason=switch"), "{got}");
    drop(v);
    let got = wait_input(&b, &id, "viewers=0");
    assert!(got.contains("presence:viewers=0:active=0"), "{got}");
}

/// A controller restart: the program's subscription survives, `gen` rises,
/// and after the new controller grants consent the program hears
/// `attached` (no loss: the screen was restored exactly). Output replayed
/// during the adoption is never answered.
#[test]
fn an_adoption_sends_attached_once_consent_is_granted() {
    let b = FakePtyBackend::new();
    let store = Arc::new(MemorySnapshotStore::new());
    let opts = || SessionOptions { snapshots: Some(store.clone() as Arc<dyn SnapshotStore>), ..SessionOptions::default() };
    let id = id();
    let s = Session::spawn(id.clone(), SpawnSpec::new(["p"]), Arc::new(b.clone()), opts()).unwrap();
    s.grant_osc5377_consent();
    say(&b, &s, &id, "\x1b]5377;subscribe:features=attached\x1b\\");
    assert_eq!(s.osc5377_state().subscribed, Features::ATTACHED);
    s.detach().unwrap();
    drop(s);
    assert_eq!(b.meta(&id).unwrap()["kessel_term"]["osc5377"]["subscribed"], serde_json::json!(["attached"]));

    // While nobody reads, the program asks again: replayed, never answered.
    b.clear_input(&id);
    b.output(&id, QUERY.as_bytes());
    let a = Session::adopt(id.clone(), Arc::new(b.clone()), opts()).unwrap();
    assert!(a.is_live());
    let st = a.osc5377_state();
    assert_eq!(st.gen, 1, "a new generation");
    assert!(!st.consent);
    let t = Instant::now();
    while b.meta(&id).unwrap()["kessel_term"]["osc5377"]["gen"] != 1 {
        assert!(t.elapsed() < Duration::from_secs(10), "gen 1 was never kept");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(b.input(&id).is_empty(), "nothing before consent, nothing for the replay");
    a.grant_osc5377_consent();
    let got = wait_input(&b, &id, "attached");
    assert_eq!(got, "\x1b]5377;attached:event=adopt:gen=1:loss=none:cols=80:rows=24\x1b\\");
    assert_eq!(a.osc5377_state().subscribed, Features::ATTACHED, "the grant came back");
}

/// Adopted with no saved screen: `attached` says output may be lost.
#[test]
fn an_adoption_without_a_screen_reports_a_gap() {
    let b = FakePtyBackend::new();
    let id = id();
    let s = Session::spawn(id.clone(), SpawnSpec::new(["p"]), Arc::new(b.clone()), SessionOptions::default()).unwrap();
    s.grant_osc5377_consent();
    say(&b, &s, &id, "\x1b]5377;subscribe:features=attached\x1b\\");
    s.detach().unwrap();
    drop(s);
    let a = Session::adopt(id.clone(), Arc::new(b.clone()), SessionOptions::default()).unwrap();
    b.clear_input(&id);
    a.grant_osc5377_consent();
    let got = wait_input(&b, &id, "attached");
    assert!(got.contains("loss=gap"), "{got}");
}

/// During an adoption replay nothing goes to the program
/// (the previous controller's presence grant comes back with consent, but
/// its notice waits for the live output); a detach in the middle of the
/// replay bumps no gen and the taps hear the close last.
#[test]
fn nothing_reaches_the_program_during_a_replay() {
    use kessel_term::ByteTap;
    use std::sync::Mutex;
    let b = FakePtyBackend::new();
    let id = id();
    let opts = || SessionOptions { osc5377: Osc5377Options { supported: Features::ALL }, ..SessionOptions::default() };
    let s = Session::spawn(id.clone(), SpawnSpec::new(["p"]), Arc::new(b.clone()), opts()).unwrap();
    s.grant_osc5377_consent();
    say(&b, &s, &id, "\x1b]5377;subscribe:features=presence\x1b\\");
    s.detach().unwrap();
    drop(s);
    // A long backlog, ending in a marker.
    let line = "x".repeat(200) + "\r\n";
    for _ in 0..15_000 {
        b.output(&id, line.as_bytes());
    }
    b.output(&id, b"END-OF-BACKLOG");
    b.clear_input(&id);
    let a = Session::adopt(id.clone(), Arc::new(b.clone()), SessionOptions { replay_wait: Duration::ZERO, ..opts() }).unwrap();
    a.grant_osc5377_consent();
    // A viewer comes during the replay: its presence notice waits.
    assert!(!a.is_live(), "the replay ended before the test could look at it");
    let _v = a.attach_viewer(ViewerOptions::new(()).viewport(80, 24), Arc::new(AllowAll)).unwrap();
    let got = wait_input(&b, &id, "presence");
    assert!(a.is_live(), "a notice reached the program during the replay: {got:?}");
    assert!(a.visible_text_rows().iter().any(|r| r.contains("END-OF-BACKLOG")), "the replay had not ended when the notice came");
    drop(_v);
    a.detach().unwrap();
    drop(a);

    #[derive(Default)]
    struct Order(Mutex<Vec<&'static str>>);
    impl ByteTap for Order {
        fn on_bytes(&self, _: u64, _: &[u8], _: bool) {}
        fn on_reattach(&self, _: bool, _: u64) {
            self.0.lock().unwrap().push("reattach");
        }
        fn on_close(&self) {
            self.0.lock().unwrap().push("close");
        }
    }
    for _ in 0..15_000 {
        b.output(&id, line.as_bytes());
    }
    let gen_before = b.meta(&id).unwrap()["kessel_term"]["osc5377"]["gen"].clone();
    let tap = Arc::new(Order::default());
    let a = Session::adopt(id.clone(), Arc::new(b.clone()), SessionOptions { replay_wait: Duration::ZERO, taps: vec![tap.clone()], ..opts() }).unwrap();
    let replaying = !a.is_live();
    a.detach().unwrap();
    if replaying {
        assert_eq!(tap.0.lock().unwrap().last(), Some(&"close"), "nothing after the close");
        assert!(!tap.0.lock().unwrap().contains(&"reattach"), "a stop mid-replay is no re-attach");
        assert_eq!(b.meta(&id).unwrap()["kessel_term"]["osc5377"]["gen"], gen_before, "no gen for a session that never went live");
    }
}

/// A revoked viewer stops counting as active at once.
#[test]
fn a_revoked_viewer_leaves_the_presence() {
    use kessel_term::{AuthRevoked, Authorizer, ViewerCapabilities};
    use std::sync::atomic::{AtomicBool, AtomicU64};
    struct Flip(AtomicU64, AtomicBool);
    impl Authorizer for Flip {
        type Context = ();
        fn capabilities(&self, _: &()) -> ViewerCapabilities {
            ViewerCapabilities::FULL
        }
        fn still_authorized(&self, _: &()) -> Result<(), AuthRevoked> {
            if self.1.load(Ordering::SeqCst) {
                Err(AuthRevoked::new("gone"))
            } else {
                Ok(())
            }
        }
        fn auth_generation(&self) -> u64 {
            self.0.load(Ordering::SeqCst)
        }
    }
    let b = FakePtyBackend::new();
    let id = id();
    let s = Session::spawn(
        id.clone(),
        SpawnSpec::new(["p"]),
        Arc::new(b.clone()),
        SessionOptions { osc5377: Osc5377Options { supported: Features::ALL }, ..SessionOptions::default() },
    )
    .unwrap();
    s.grant_osc5377_consent();
    say(&b, &s, &id, "\x1b]5377;subscribe:features=presence\x1b\\");
    let auth = Arc::new(Flip(AtomicU64::new(1), AtomicBool::new(false)));
    let mut v = s.attach_viewer(ViewerOptions::new(()).viewport(80, 24), auth.clone()).unwrap();
    v.handle_inbound(ViewerInbound::Input(b"x".to_vec())).unwrap();
    wait_input(&b, &id, "active=1");
    b.clear_input(&id);
    auth.1.store(true, Ordering::SeqCst);
    assert!(v.check_auth().is_err());
    let got = wait_input(&b, &id, "active=0");
    assert!(got.contains("viewers=1:active=0"), "{got}");
}
