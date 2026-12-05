//! A session's plugins load concurrently but mount in profile order: a
//! started and a resumed session's `session.started` slots and the kernel's
//! `plugin.mounted` events follow the profile.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{dist, events, repo_root, workspace};
use pdh_daemon::{Approvals, Session, SessionOptions};
use tempfile::TempDir;

fn options(
    profile: &std::path::Path,
    ws: &std::path::Path,
    log: &std::path::Path,
    resume: bool,
) -> SessionOptions {
    SessionOptions {
        profile: profile.to_owned(),
        workspace: ws.to_owned(),
        log_path: log.to_owned(),
        resume,
        approvals: Approvals::Always(true),
        transcript: None,
        redaction_key: Some([1; 32]),
        replay: None,
        session_id: None,
        env: Default::default(),
        layers: None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn started_and_resumed_sessions_mount_in_profile_order() {
    let ws = workspace("sample-repo");
    let dir = TempDir::new().unwrap();
    let text = std::fs::read_to_string(repo_root().join("profiles/test/mock-coding.toml"))
        .unwrap()
        .replace("../../plugins-dist", &dist().display().to_string());
    let slots: Vec<String> = text
        .lines()
        .filter_map(|l| l.trim().strip_prefix("slot = \""))
        .map(|s| s.trim_end_matches('"').to_owned())
        .collect();
    assert!(slots.len() > 8, "more plugins than load at once");
    let profile = dir.path().join("mock-coding.toml");
    std::fs::write(&profile, text).unwrap();
    let log = dir.path().join("s.jsonl");

    let session = Session::start(options(&profile, ws.path(), &log, false))
        .await
        .unwrap();
    session.shutdown().await.unwrap();
    let session = Session::start(options(&profile, ws.path(), &log, true))
        .await
        .unwrap();
    session.shutdown().await.unwrap();

    let events = events(&log);
    let starts: Vec<usize> = events
        .iter()
        .enumerate()
        .filter(|(_, e)| e.topic == "session.started")
        .map(|(i, _)| i)
        .collect();
    assert_eq!(starts.len(), 2);
    let mut from = 0;
    let mut orders = Vec::new();
    for (n, &at) in starts.iter().enumerate() {
        let started = &events[at].payload["slots"];
        let started_slots: Vec<&str> = started
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["slot"].as_str().unwrap())
            .collect();
        assert_eq!(started_slots, slots, "session.started #{n} slots");
        let plugins: Vec<&str> = started
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["plugin"].as_str().unwrap())
            .collect();
        // `plugin.mounted` is logged when a plugin turns active: those with
        // nothing to wait for at their mount, in mount (profile) order, the
        // rest when what they require shows up. So the ones active before
        // session.started are a subsequence of the profile's order.
        let mounted = |range: std::ops::Range<usize>| -> Vec<&str> {
            events[range]
                .iter()
                .filter(|e| e.topic == "plugin.mounted")
                .filter_map(|e| e.payload["plugin"].as_str())
                .filter(|p| plugins.contains(p))
                .collect()
        };
        // After the previous run's shutdown (its last unmount).
        let begin = (from..at)
            .rev()
            .find(|&i| events[i].topic == "plugin.unmounted")
            .map_or(from, |i| i + 1);
        let early = mounted(begin..at);
        assert!(!early.is_empty());
        let mut rest = plugins.iter();
        for p in &early {
            assert!(
                rest.any(|q| q == p),
                "{p} out of profile order before session.started #{n}: {early:?}"
            );
        }
        // Up to the shutdown (its first unmount).
        let end = (at..events.len())
            .find(|&i| events[i].topic == "plugin.unmounted")
            .unwrap_or(events.len());
        let mut all = mounted(begin..end);
        all.sort_unstable();
        let mut want = plugins.clone();
        want.sort_unstable();
        assert_eq!(all, want, "every slot mounts once in start #{n}");
        orders.push(mounted(begin..end));
        from = at + 1;
    }
    assert_eq!(orders[0], orders[1], "a resume activates in the same order");
}
