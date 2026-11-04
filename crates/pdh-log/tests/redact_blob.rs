//! Secret redaction and the blob store, as seen by the sink.
//!
//! Fake secrets are assembled at runtime from fragments so no string in this
//! file looks like a real credential to secret scanners.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use pdh_log::{
    BlobStore, EventDraft, JsonlSink, LogError, PluginRef, Reader, Redactor, ScopeId, SessionId,
    blob_ref, verify, verify_blobs,
};
use serde_json::{Value, json};
use tempfile::TempDir;

fn fake(prefix: &str, body_len: usize) -> String {
    let alphabet = "AbC1dE2fG3hI4jK5lM6nO7pQ8rS9tU0vWxYz";
    let body: String = alphabet.chars().cycle().take(body_len).collect();
    format!("{prefix}{body}")
}

fn pem() -> String {
    let kind = ["RSA", "PRIVATE", "KEY"].join(" ");
    format!(
        "-----BEGIN {kind}-----\n{}\n{}\n-----END {kind}-----",
        fake("MIIE", 60),
        fake("", 64)
    )
}

fn redactor() -> Arc<Redactor> {
    Arc::new(Redactor::new([7; 32]))
}

fn draft(payload: Value) -> EventDraft {
    EventDraft::new(
        "tool.call.output",
        PluginRef::new("t", "1"),
        ScopeId(1),
        payload,
    )
}

#[test]
fn known_formats_are_redacted() {
    let r = redactor();
    let cases = [
        (
            "anthropic_key",
            [["sk", "ant", "api03"].join("-"), fake("-", 40)].concat(),
        ),
        (
            "openrouter_key",
            ["sk-or-v1-".to_owned(), fake("", 48)].concat(),
        ),
        ("openai_key", fake(&["sk", "proj-"].join("-"), 40)),
        ("github_token", fake(&["gh", "p_"].concat(), 36)),
        ("gitlab_token", fake(&["gl", "pat-"].concat(), 20)),
        ("slack_token", fake(&["xo", "xb-"].concat(), 24)),
        ("aws_key", ["AK", "IA"].concat() + "IOSFODNN7EXAMPL0"),
        ("google_key", fake(&["AI", "za"].concat(), 35)),
        (
            "jwt",
            format!(
                "{}.{}.{}",
                fake(&["ey", "J"].concat(), 20),
                fake("", 24),
                fake("", 30)
            ),
        ),
        ("private_key", pem()),
    ];
    for (kind, secret) in cases {
        let text = format!("before {secret} after");
        let out = r
            .redact_str(&text)
            .unwrap_or_else(|| panic!("{kind} not redacted"));
        assert!(!out.contains(&secret), "{kind}: {out}");
        assert!(out.contains(&format!("[REDACTED:{kind}:")), "{kind}: {out}");
        assert!(
            out.starts_with("before ") && out.ends_with(" after"),
            "{kind}: {out}"
        );
    }
}

#[test]
fn env_files_and_bearer_headers_keep_their_shape() {
    let r = redactor();
    let password = fake("", 10);
    let env = format!(
        "DATABASE_URL=postgres://localhost/db\nDB_PASSWORD={password}\nexport STRIPE_SECRET_KEY=\"{}\"\nDEBUG=1\n",
        fake("", 18)
    );
    let out = r.redact_str(&env).unwrap();
    assert!(
        out.contains("DATABASE_URL=postgres://localhost/db"),
        "{out}"
    );
    assert!(out.contains("DEBUG=1"), "{out}");
    assert!(out.contains("DB_PASSWORD=[REDACTED:env:"), "{out}");
    assert!(out.contains("STRIPE_SECRET_KEY=\"[REDACTED:env:"), "{out}");
    assert!(!out.contains(&password), "{out}");

    let header = format!("Authorization: Bearer {}", fake("", 32));
    let out = r.redact_str(&header).unwrap();
    assert!(
        out.starts_with("Authorization: Bearer [REDACTED:bearer:"),
        "{out}"
    );
    assert_eq!(
        r.redact_str("nothing secret here, just sk- and a Bearer"),
        None
    );
}

#[test]
fn markers_are_stable_per_value_and_key() {
    let r = redactor();
    let a = fake(&["gh", "p_"].concat(), 36);
    let b = fake(&["gh", "p_"].concat(), 37);
    assert_eq!(r.redact_str(&a), r.redact_str(&a));
    assert_ne!(r.redact_str(&a), r.redact_str(&b));
    let other_key = Redactor::new([8; 32]);
    assert_ne!(
        r.redact_str(&a),
        other_key.redact_str(&a),
        "markers depend on the install key"
    );
}

#[test]
fn known_values_are_redacted_anywhere() {
    let r = redactor();
    let token = "pdh-custom-credential-42".to_owned();
    assert_eq!(r.redact_str(&format!("x{token}y")), None);
    r.add_known(token.clone());
    r.add_known("short"); // ignored: too short to redact safely
    let out = r.redact_str(&format!("x{token}y short")).unwrap();
    assert!(
        out.starts_with("x[REDACTED:known:") && out.ends_with("]y short"),
        "{out}"
    );
}

#[test]
fn sink_redacts_before_hashing_and_writing() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("log.jsonl");
    let secret = fake(&["sk", "ant", "api03-"].join("-"), 40);
    let mut sink = JsonlSink::create(&path, SessionId::new())
        .unwrap()
        .with_redactor(redactor());
    let (stored, live) = sink
        .append_full(draft(json!({ "call_id": "c1", "text": format!("key is {secret}"), "nested": [{ "v": secret }] })))
        .unwrap();
    sink.flush().unwrap();
    for event in [&stored, &live] {
        assert!(!event.payload.to_string().contains(&secret));
    }
    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert!(!on_disk.contains(&secret));
    assert!(on_disk.contains("[REDACTED:anthropic_key:"));
    assert_eq!(sink.stats().redactions, 2);
    verify(&path).unwrap();
}

#[test]
fn large_payload_parts_move_to_blobs() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("log.jsonl");
    let big = "line of tool output\n".repeat(2000);
    let mut sink = JsonlSink::create(&path, SessionId::new())
        .unwrap()
        .with_blobs(BlobStore::for_log(&path), 8 * 1024);
    let (stored, live) = sink
        .append_full(draft(json!({ "call_id": "c1", "status": "ok", "output": { "content": big, "path": "a.txt" } })))
        .unwrap();
    sink.append(draft(json!({ "call_id": "c2", "text": "small" })))
        .unwrap();
    sink.flush().unwrap();

    // Small scalars stay inline; the big part became a reference.
    assert_eq!(stored.payload["call_id"], "c1");
    assert_eq!(stored.payload["status"], "ok");
    assert!(
        blob_ref(&stored.payload["output"]).is_some()
            || blob_ref(&stored.payload["output"]["content"]).is_some()
    );
    assert!(stored.payload.to_string().len() < 8 * 1024);
    // Live subscribers get the whole thing.
    assert_eq!(live.payload["output"]["content"], big);
    assert!(sink.stats().blob_bytes > 40_000);

    verify(&path).unwrap();
    assert_eq!(verify_blobs(&path).unwrap(), 1);
    let hydrated: Vec<_> = Reader::open(&path)
        .unwrap()
        .hydrated()
        .map(Result::unwrap)
        .collect();
    assert_eq!(hydrated[0].payload, live.payload);
    assert_eq!(
        hydrated[1].payload,
        json!({ "call_id": "c2", "text": "small" })
    );

    // A tampered or missing blob is caught.
    let hash = pdh_log::refs_of(&stored.payload).remove(0);
    let blob = BlobStore::for_log(&path).path(&hash);
    std::fs::write(&blob, b"\"tampered\"").unwrap();
    assert!(matches!(verify_blobs(&path), Err(LogError::Blob { .. })));
    std::fs::remove_file(&blob).unwrap();
    assert!(matches!(verify_blobs(&path), Err(LogError::Blob { .. })));
}

#[test]
fn redaction_applies_inside_blobs_too() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("log.jsonl");
    let secret = fake(&["gh", "p_"].concat(), 36);
    let big = format!("{}\nTOKEN={secret}\n{}", "x".repeat(9000), "y".repeat(9000));
    let mut sink = JsonlSink::create(&path, SessionId::new())
        .unwrap()
        .with_redactor(redactor())
        .with_blobs(BlobStore::for_log(&path), 8 * 1024);
    sink.append(draft(json!({ "call_id": "c1", "content": big })))
        .unwrap();
    sink.flush().unwrap();
    for entry in walk(&dir.path().join("blobs")) {
        assert!(!std::fs::read_to_string(entry).unwrap().contains(&secret));
    }
}

fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(walk(&path));
        } else {
            out.push(path);
        }
    }
    out
}
