//! `pdh models`: the catalog table and `--json`, offline (no `--refresh`)
//! in a fresh `PDH_HOME`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::process::Command;

use tempfile::TempDir;

fn pdh_models(home: &TempDir, extra: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_pdh"))
        .arg("models")
        .args(extra)
        .env("PDH_HOME", home.path())
        // Owned by this test: a daemon it started would stop with it.
        .env("PDH_DAEMON_PARENT_PID", std::process::id().to_string())
        // `profiles/coding.toml` resolves against the workspace root.
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
        .output()
        .unwrap()
}

#[test]
fn pdh_models_json_is_a_json_array_matching_the_table() {
    let home = TempDir::new().unwrap();
    let out = pdh_models(&home, &["--json"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("stdout is JSON");
    let rows = v.as_array().expect("an array");
    assert!(!rows.is_empty());
    for r in rows {
        assert!(r["provider"].is_string() && r["model"].is_string(), "{r}");
        assert!(r["source"].is_string(), "{r}");
    }

    let table = pdh_models(&home, &[]);
    assert!(table.status.success());
    let table = String::from_utf8_lossy(&table.stdout);
    let mut lines = table.lines();
    assert!(lines.next().unwrap().starts_with("provider "), "{table}");
    assert_eq!(lines.count(), rows.len(), "{table}");
}
