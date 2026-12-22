//! kessel-term's frame encodings against kessel-wire's shared k1 vectors
//! (`../kessel-wire/tests/vectors/k1.json`, read from the source tree, so
//! a missing file fails the test), and a k1 viewer's frames decoding to the
//! same content as the JSON a JSON viewer gets.

#![cfg(feature = "wire")]

use std::sync::Arc;

use kessel_grid::grid_snapshot::{TermGridDelta, TermGridSnapshot};
use kessel_term::backend::fake::FakePtyBackend;
use kessel_term::{AllowAll, GridFrame, Session, SessionId, SessionOptions, SpawnSpec, ViewerOptions, ViewerOutbound, WireFormat};
use serde_json::Value;

fn vectors() -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../kessel-wire/tests/vectors/k1.json");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("the k1 vectors must be at {}: {e}", path.display()));
    let v: Value = serde_json::from_str(&text).expect("the vectors are JSON");
    assert_eq!(v["format"], "k1");
    v
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Every vector frame, built from its JSON as a kessel-term frame, encodes
/// to the vector's exact bytes, and its JSON text carries the same object.
#[test]
fn frames_encode_to_the_shared_vectors() {
    let v = vectors();
    let frames = v["frames"].as_array().expect("a frames list");
    assert!(!frames.is_empty());
    let mut checked = 0;
    for f in frames {
        let name = f["name"].as_str().unwrap();
        let kind = f["kind"].as_str().unwrap();
        let frame = match kind {
            "snapshot" => GridFrame::from_snapshot(serde_json::from_value::<TermGridSnapshot>(f["json"].clone()).unwrap()),
            "delta" => GridFrame::from_delta(serde_json::from_value::<TermGridDelta>(f["json"].clone()).unwrap()),
            other => panic!("vector {name}: unknown kind {other}"),
        };
        assert_eq!(hex(&frame.k1()), f["hex"].as_str().unwrap(), "vector {name}: k1 bytes");
        let json: Value = serde_json::from_str(&frame.json()).unwrap();
        assert_eq!(json["event"], kind, "vector {name}");
        assert_eq!(json["payload"], f["json"], "vector {name}: JSON payload");
        checked += 1;
    }
    assert_eq!(checked, frames.len());
}

/// The same session seen by a k1 viewer and a JSON viewer: the first
/// snapshot and the next delta decode to the same content.
#[test]
fn a_k1_viewer_and_a_json_viewer_see_the_same_frames() {
    let b = FakePtyBackend::new();
    let id = SessionId::new(format!("w-{}", std::process::id())).unwrap();
    let s = Session::spawn(id.clone(), SpawnSpec::new(["prog"]).size(30, 5), Arc::new(b.clone()), SessionOptions::default()).unwrap();
    b.output(&id, "héllo \x1b[1;31mwörld\x1b[0m\r\n".as_bytes());
    let t = std::time::Instant::now();
    while !s.visible_text_rows()[0].contains("wörld") {
        assert!(t.elapsed() < std::time::Duration::from_secs(10));
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let mut k1 = s.attach_viewer(ViewerOptions::new(()).format(WireFormat::K1), Arc::new(AllowAll)).unwrap();
    let mut js = s.attach_viewer(ViewerOptions::new(()).format(WireFormat::Json), Arc::new(AllowAll)).unwrap();
    let first = |v: Vec<ViewerOutbound>| match v.into_iter().next() {
        Some(ViewerOutbound::Grid(f)) => f,
        other => panic!("no snapshot first: {other:?}"),
    };
    let fk = first(k1.initial_frames());
    let fj = first(js.initial_frames());
    let decoded = match kessel_wire::k1::decode_frame(&fk.k1()).unwrap() {
        kessel_wire::k1::WireFrame::Snapshot(s) => serde_json::to_value(s).unwrap(),
        _ => panic!("a snapshot"),
    };
    let json: Value = serde_json::from_str(&fj.json()).unwrap();
    assert_eq!(decoded, json["payload"]);

    b.output(&id, b"next line");
    let next = |v: &mut kessel_term::ViewerHandle<AllowAll>| loop {
        match v.next_outbound(std::time::Duration::from_secs(5)).unwrap() {
            Some(ViewerOutbound::Grid(f)) if !f.full => return f,
            Some(_) => continue,
            None => panic!("no delta"),
        }
    };
    let dk = next(&mut k1);
    let dj = next(&mut js);
    assert_eq!(dk.version, dj.version, "one frame, shared");
    let decoded = match kessel_wire::k1::decode_frame(&dk.k1()).unwrap() {
        kessel_wire::k1::WireFrame::Delta(d) => serde_json::to_value(d).unwrap(),
        _ => panic!("a delta"),
    };
    let json: Value = serde_json::from_str(&dj.json()).unwrap();
    assert_eq!(decoded, json["payload"]);
}
