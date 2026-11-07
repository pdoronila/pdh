//! The eval suite (Phase 10): the shipped mock suite reproduces the
//! committed baseline, and a broken plugin build is blocked by the gate.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{dist, repo_root};
use pdh_daemon::eval::{self, EvalOptions, GateConfig, Report, Suite};
use tempfile::TempDir;

fn options(work: &TempDir, dist: &std::path::Path) -> EvalOptions {
    EvalOptions {
        suite: Suite::load(&repo_root().join("evals")).unwrap(),
        agent: None,
        dist: Some(dist.to_owned()),
        patches: Vec::new(),
        filter: None,
        work_dir: work.path().to_owned(),
        home: None,
        credentials: None,
        repeat: 1,
        record_golden: false,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_mock_suite_reproduces_the_committed_baseline() {
    let work = TempDir::new().unwrap();
    let report = eval::run(options(&work, dist())).await.unwrap();
    let baseline = Report::read(&repo_root().join("evals/baseline.json")).unwrap();
    assert!(report.tasks.len() >= 3 && report.golden.len() >= 3);
    for (name, t) in &report.tasks {
        assert!(t.pass, "{name}: {:?}", t.error);
    }
    for (name, g) in &report.golden {
        assert!(g.identical, "golden {name}: {:?}", g.error);
    }
    assert_eq!(
        report.baseline(),
        baseline,
        "{}",
        report.table(Some(&baseline))
    );
    let config = GateConfig::read(&repo_root().join("evals/gate.toml")).unwrap();
    let g = eval::gate(&report, &baseline, &config.mock);
    assert!(g.passed, "{}", g.summary());
    assert_eq!(report.protocol, Some(pdh_protocol::PROTOCOL_VERSION));
    assert!(report.binary_hash.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_build_missing_a_tool_plugin_is_blocked() {
    let work = TempDir::new().unwrap();
    // A candidate plugins-dist that lost tool-fs.
    let bad = work.path().join("bad-dist");
    std::fs::create_dir_all(&bad).unwrap();
    for entry in std::fs::read_dir(dist()).unwrap() {
        let path = entry.unwrap().path();
        if path.file_name().unwrap() != "tool-fs" {
            std::os::unix::fs::symlink(&path, bad.join(path.file_name().unwrap())).unwrap();
        }
    }
    let mut opts = options(&work, &bad);
    opts.filter = Some("bugfix-*".into());
    let report = eval::run(opts).await.unwrap();
    assert!(!report.tasks["bugfix-calc"].pass);
    let baseline = Report::read(&repo_root().join("evals/baseline.json")).unwrap();
    let mut only = baseline.clone();
    only.tasks.retain(|n, _| n == "bugfix-calc");
    only.golden.retain(|n, _| n == "bugfix-calc");
    let g = eval::gate(&report, &only, &GateConfig::default().mock);
    assert!(!g.passed);
    assert!(g.regressions.iter().any(|r| r.rule == "now fails"));
    assert!(g.regressions.iter().any(|r| r.rule == "golden diverged"));
}
