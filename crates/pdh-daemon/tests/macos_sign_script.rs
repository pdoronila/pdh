//! Runs `scripts/macos-sign-test.sh`: `scripts/sign.sh` signing ad-hoc and
//! `scripts/notarize.sh` against a fake `xcrun` (macOS only; offline).

#![cfg(target_os = "macos")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::process::Command;

#[test]
fn sign_and_notarize_scripts_pass_their_tests() {
    let out = Command::new("bash")
        .arg("scripts/macos-sign-test.sh")
        .current_dir(common::repo_root())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "scripts/macos-sign-test.sh failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
