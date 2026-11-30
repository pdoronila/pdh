//! Runs `scripts/sweep-target-test.py`, the stdlib tests of `scripts/sweep-target.py`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::process::Command;

#[test]
fn sweep_target_script_passes_its_tests() {
    let out = Command::new("python3")
        .args(["-I", "scripts/sweep-target-test.py"])
        .current_dir(common::repo_root())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "scripts/sweep-target-test.py failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
