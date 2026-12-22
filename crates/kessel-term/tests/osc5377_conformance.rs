//! The shared OSC 5377 conformance vectors (`../osc-5377/vectors/*.json`,
//! read from the source tree: a missing file fails) against kessel-term's
//! host.
//!
//! - `host.json`: every case through [`Osc5377Host`] (the engine a session
//!   runs), and every case whose input is all live end to end through a
//!   real [`Session`] on the in-memory host (output written by the
//!   "program", replies read from its input, time on a manual clock).
//! - `frames.json` and `stream.json`: every case read in the host's
//!   direction (`to_host`) through the host's own scanning path, whole and
//!   one byte per read. Cases read in the program's direction
//!   (`to_program`) test a program's parser, which a host never runs: they
//!   are counted, not run here (osc-5377's own tests run them).
//! - `mux.json`: the presence a session reports for its viewers is
//!   `combine_views` of them, checked against every case.
//! - `limits.json`: the rate limits and the notice queue the host engine
//!   uses, every case.
//! - `program.json`: the program's side; counted, not run here (a host is
//!   never the program).

#![cfg(feature = "osc-5377")]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kessel_term::backend::fake::FakePtyBackend;
use kessel_term::osc5377::{Osc5377Host, Osc5377Options};
use kessel_term::osc_5377::mux::{combine_views, ClientView};
use kessel_term::osc_5377::{Direction, Error, Features, Message, NoticeQueue, RateLimit, Scanner};
use kessel_term::{ManualClock, Session, SessionId, SessionOptions, SpawnSpec};
use serde_json::{json, Map, Value};

fn load(name: &str, kind: &str) -> Vec<Value> {
    // osc-5377's shared vectors, copied byte for byte from its repository
    // (tag osc-5377-v0.1.0, vectors/) into tests/vectors/osc-5377/.
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/vectors/osc-5377").join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("the OSC 5377 vectors must be at {}: {e}", path.display()));
    let doc: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{name}.json: {e}"));
    assert_eq!(doc["format"], "osc-5377-vectors/1", "{name}.json format");
    assert_eq!(doc["kind"], kind, "{name}.json kind");
    let cases = doc["cases"].as_array().unwrap_or_else(|| panic!("{name}.json: no cases")).clone();
    assert!(!cases.is_empty(), "{name}.json has no cases");
    cases
}

fn s<'a>(v: &'a Value, what: &str) -> &'a str {
    v.as_str().unwrap_or_else(|| panic!("{what} is not a string: {v}"))
}

fn n(v: &Value, what: &str) -> u64 {
    s(v, what).parse().unwrap_or_else(|e| panic!("{what}: {e}"))
}

fn text(v: &Value) -> Vec<u8> {
    s(v, "text").chars().map(|c| u8::try_from(u32::from(c)).expect("ASCII text")).collect()
}

fn hex(v: &Value) -> Vec<u8> {
    let h = s(v, "hex");
    (0..h.len()).step_by(2).map(|i| u8::from_str_radix(&h[i..i + 2], 16).unwrap()).collect()
}

fn features_of(v: &Value) -> Features {
    v.as_array().expect("a features array").iter().map(|t| Features::from_token(s(t, "feature")).expect("a known feature")).fold(Features::NONE, |a, b| a | b)
}

fn message_json(msg: &Message) -> Value {
    let mut m = Map::new();
    m.insert("verb".into(), msg.verb().into());
    let mut put = |k: &str, v: String| {
        m.insert(k.into(), v.into());
    };
    let nonce = match msg {
        Message::Query { nonce }
        | Message::Unsubscribe { nonce }
        | Message::Subscribe { nonce, .. }
        | Message::Capabilities { nonce, .. }
        | Message::Subscribed { nonce, .. } => *nonce,
        _ => None,
    };
    match *msg {
        Message::Attached { event, gen, loss, cols, rows } => {
            put("event", event.token().into());
            put("gen", gen.to_string());
            put("loss", loss.token().into());
            put("cols", cols.to_string());
            put("rows", rows.to_string());
        }
        Message::Presence { viewers, active, pseq, reason } => {
            put("viewers", viewers.to_string());
            put("active", u8::from(active).to_string());
            put("pseq", pseq.to_string());
            if let Some(r) = reason {
                put("reason", r.token().into());
            }
        }
        Message::Repaint { rseq, reason } => {
            put("rseq", rseq.to_string());
            if let Some(r) = reason {
                put("reason", r.token().into());
            }
        }
        _ => {}
    }
    if let Some(nc) = nonce {
        put("nonce", nc.as_str().into());
    }
    if let Message::Subscribe { features, .. } | Message::Capabilities { features, .. } | Message::Subscribed { features, .. } = *msg {
        m.insert("features".into(), Value::from(features.tokens().collect::<Vec<_>>()));
    }
    Value::Object(m)
}

fn outcome(o: &Result<Message, Error>) -> Value {
    match o {
        Ok(m) => json!({ "message": message_json(m) }),
        Err(e) => json!({ "error": e.code() }),
    }
}

#[derive(Clone)]
enum Chunk {
    Data(Vec<u8>, bool),
    Gap,
}

fn chunks(input: &Value) -> Vec<Chunk> {
    input
        .as_array()
        .expect("input array")
        .iter()
        .map(|c| {
            if c.get("gap").is_some() {
                return Chunk::Gap;
            }
            let once = if c.get("hex").is_some() { hex(&c["hex"]) } else { text(&c["text"]) };
            let repeat = c.get("repeat").map_or(1, |r| n(r, "repeat") as usize);
            Chunk::Data(once.repeat(repeat), c.get("live").and_then(Value::as_bool).unwrap_or(true))
        })
        .collect()
}

fn one_byte(c: &[Chunk]) -> Vec<Chunk> {
    c.iter()
        .flat_map(|c| match c {
            Chunk::Gap => vec![Chunk::Gap],
            Chunk::Data(b, live) => b.iter().map(|&x| Chunk::Data(vec![x], *live)).collect(),
        })
        .collect()
}

/// Read `chunks` through a host engine that has consent and offers
/// everything (what it decides doesn't change what the scanner reads).
fn scan_through_host(chunks: &[Chunk]) -> (Vec<Value>, bool) {
    let mut host = Osc5377Host::new(Osc5377Options { supported: Features::ALL }, Instant::now(), None);
    host.grant(0);
    let mut got = Vec::new();
    for c in chunks {
        match c {
            Chunk::Data(b, live) => {
                host.feed_observed(b, *live, 0, |o| got.push(outcome(o)));
            }
            Chunk::Gap => {
                if let Some(e) = host.gap() {
                    got.push(json!({ "error": e.code() }));
                }
            }
        }
    }
    (got, host.in_frame())
}

fn run_scan(name: &str) -> (usize, usize) {
    let (mut ran, mut program_side) = (0, 0);
    for case in load(name, "scan") {
        let id = s(&case["id"], "id");
        if s(&case["direction"], "direction") == "to_program" {
            program_side += 1;
            continue;
        }
        let input = chunks(&case["input"]);
        let want: Vec<Value> = case["expect"].as_array().expect("expect").clone();
        let in_frame = case.get("in_frame").and_then(Value::as_bool).unwrap_or(false);
        for (how, c) in [("whole", input.clone()), ("byte by byte", one_byte(&input))] {
            let (got, inside) = scan_through_host(&c);
            assert_eq!(got, want, "{name} {id} ({how})");
            assert_eq!(inside, in_frame, "{name} {id} ({how}): in_frame");
        }
        ran += 1;
    }
    (ran, program_side)
}

#[test]
fn frames_and_stream_through_the_host() {
    let (f, fp) = run_scan("frames");
    let (st, sp) = run_scan("stream");
    assert!(f > 0 && st > 0, "host-direction cases ran: frames {f}, stream {st}");
    eprintln!("frames: {f} host-direction cases run, {fp} program-direction cases not for a host; stream: {st} run, {sp} not for a host");
}

/// One host case on the engine.
fn host_case_on_engine(case: &Value) {
    let id = s(&case["id"], "id");
    let supported = features_of(&case["supported"]);
    let mut host = Osc5377Host::new(Osc5377Options { supported }, Instant::now(), None);
    for (i, step) in case["steps"].as_array().expect("steps").iter().enumerate() {
        if let Some(c) = step.get("consent") {
            if c.as_bool().expect("consent bool") {
                host.grant(0);
            } else {
                host.revoke();
            }
        } else if let Some(r) = step.get("receive") {
            let at = n(&step["at_ms"], "at_ms");
            let live = step.get("live").and_then(Value::as_bool).unwrap_or(true);
            let replies = host.feed(&text(r), live, at);
            let got: Option<Vec<u8>> = (!replies.is_empty()).then(|| replies.concat());
            let want = step["reply"].as_str().map(|_| text(&step["reply"]));
            assert_eq!(got, want, "host {id} step {i}");
        } else if let Some(c) = step.get("check") {
            assert_eq!(host.state().subscribed, features_of(&c["subscribed"]), "host {id} step {i}: subscribed");
        } else {
            panic!("host {id} step {i}: unknown step {step}");
        }
    }
}

#[test]
fn host_cases_on_the_engine() {
    let cases = load("host", "host");
    for case in &cases {
        host_case_on_engine(case);
    }
    eprintln!("host: {} cases on the engine", cases.len());
}

fn all_live(case: &Value) -> bool {
    case["steps"].as_array().unwrap().iter().all(|st| st.get("live").and_then(Value::as_bool).unwrap_or(true))
}

/// One host case through a session: the program's output on the fake
/// host, the replies read back from what the program was sent.
fn host_case_on_a_session(case: &Value) {
    let id = s(&case["id"], "id");
    let b = FakePtyBackend::new();
    let clock = ManualClock::new();
    let sid = SessionId::new(format!("c-{}-{id}", std::process::id())).unwrap();
    let opts =
        SessionOptions { clock: Arc::new(clock.clone()), osc5377: Osc5377Options { supported: features_of(&case["supported"]) }, ..SessionOptions::default() };
    let session = Session::spawn(sid.clone(), SpawnSpec::new(["prog"]).size(80, 24), Arc::new(b.clone()), opts).unwrap();
    let mut now = 0u64;
    for (i, step) in case["steps"].as_array().unwrap().iter().enumerate() {
        if let Some(c) = step.get("consent") {
            if c.as_bool().unwrap() {
                session.grant_osc5377_consent();
            } else {
                session.revoke_osc5377_consent();
            }
        } else if let Some(r) = step.get("receive") {
            let at = n(&step["at_ms"], "at_ms");
            assert!(at >= now, "host {id}: time goes forward");
            clock.advance(Duration::from_millis(at - now));
            now = at;
            b.clear_input(&sid);
            // The frame, then a visible marker: once the marker is on the
            // screen the frame was read, and once the input queue is empty
            // any reply was written.
            let marker = format!("<{i}>");
            let mut out = text(r);
            out.extend_from_slice(marker.as_bytes());
            b.output(&sid, &out);
            let t = Instant::now();
            while !session.visible_text_rows().iter().any(|row| row.contains(&marker)) || session.queued_input() > 0 {
                assert!(t.elapsed() < Duration::from_secs(10), "host {id} step {i}: the output was never read");
                std::thread::sleep(Duration::from_millis(2));
            }
            std::thread::sleep(Duration::from_millis(5));
            let input = b.input(&sid);
            let got = (!input.is_empty()).then_some(input);
            let want = step["reply"].as_str().map(|_| text(&step["reply"]));
            assert_eq!(got, want, "host {id} step {i} (session)");
        } else if let Some(c) = step.get("check") {
            assert_eq!(session.osc5377_state().subscribed, features_of(&c["subscribed"]), "host {id} step {i} (session): subscribed");
        }
    }
}

#[test]
fn host_cases_through_a_session() {
    let cases = load("host", "host");
    let mut ran = 0;
    for case in cases.iter().filter(|c| all_live(c)) {
        host_case_on_a_session(case);
        ran += 1;
    }
    let replayed = cases.len() - ran;
    assert!(ran > 0);
    // The cases with replayed input run on the engine above, and through a
    // session's adoption replay in osc5377_session.rs.
    eprintln!("host: {ran} cases through a session; {replayed} with replayed input run on the engine and by adoption");
}

#[test]
fn mux_cases_are_how_a_session_counts_its_viewers() {
    let cases = load("mux", "mux");
    for case in &cases {
        let id = s(&case["id"], "id");
        let views: Vec<ClientView> = case["views"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| ClientView { viewers: n(&v["viewers"], "viewers") as u32, active: s(&v["active"], "active") == "1" })
            .collect();
        let got = combine_views(views);
        assert_eq!(got.viewers as u64, n(&case["expect"]["viewers"], "viewers"), "mux {id}");
        assert_eq!(got.active, s(&case["expect"]["active"], "active") == "1", "mux {id}");
    }
    eprintln!("mux: {} cases", cases.len());
}

fn parse_one(t: &[u8]) -> Message {
    let mut sc = Scanner::new(Direction::ToProgram);
    let mut got = None;
    sc.feed(t, true, |m| got = Some(m.expect("a valid frame")));
    got.expect("one frame")
}

#[test]
fn limits_cases_on_the_engines_limits() {
    let cases = load("limits", "limits");
    for case in &cases {
        let id = s(&case["id"], "id");
        if let Some(limit) = case.get("limit") {
            let attempts: Vec<u64> = case["attempts_ms"].as_array().unwrap().iter().map(|v| n(v, "attempt")).collect();
            let allowed: Vec<bool> = case["allowed"].as_array().unwrap().iter().map(|v| v.as_bool().unwrap()).collect();
            let got: Vec<bool> = match s(limit, "limit") {
                "replies" => {
                    let mut l = RateLimit::replies();
                    attempts.iter().map(|&t| l.try_acquire(t)).collect()
                }
                "presence" => {
                    let mut l = RateLimit::presence();
                    attempts.iter().map(|&t| l.try_acquire(t)).collect()
                }
                "repaint" => {
                    let mut l = RateLimit::repaint();
                    attempts.iter().map(|&t| l.try_acquire(t)).collect()
                }
                other => panic!("limits {id}: unknown limit {other}"),
            };
            assert_eq!(got, allowed, "limits {id}");
        } else {
            let mut q = NoticeQueue::new();
            for (i, step) in case["steps"].as_array().unwrap().iter().enumerate() {
                if let Some(p) = step.get("push") {
                    assert_eq!(q.push(parse_one(&text(p))), step["queued"].as_bool().unwrap(), "limits {id} step {i}");
                } else if let Some(t) = step.get("pop_at_ms") {
                    let got = q.pop(n(t, "pop_at_ms")).map(|m| m.to_vec().unwrap());
                    let want = step["expect"].as_str().map(|_| text(&step["expect"]));
                    assert_eq!(got, want, "limits {id} step {i}");
                } else if let Some(t) = step.get("next_ready_at_ms") {
                    let want = step["expect"].as_str().map(|x| x.parse::<u64>().unwrap());
                    assert_eq!(q.next_ready(n(t, "next_ready_at_ms")), want, "limits {id} step {i}");
                } else {
                    panic!("limits {id} step {i}: unknown step {step}");
                }
            }
        }
    }
    eprintln!("limits: {} cases", cases.len());
}

#[test]
fn program_cases_are_present_and_not_a_hosts() {
    let cases = load("program", "program");
    eprintln!("program: {} cases (the program's side: run by osc-5377's own tests)", cases.len());
}
