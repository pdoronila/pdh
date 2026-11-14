//! UI plugins: cost-panel renders from session events, rebuilds from the log
//! when remounted, and runs its button command.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;
use std::time::Duration;

use common::{dist, events_hydrated, mock_profile, workspace};
use pdh_client::pdh_protocol::view::Node;
use pdh_daemon::{Approvals, Session, SessionOptions};
use serde_json::json;
use tempfile::TempDir;

fn profile(dir: &Path) -> std::path::PathBuf {
    let base = mock_profile(dir);
    let patch = dir.join("ui.patch.toml");
    std::fs::write(
        &patch,
        format!(
            "[[plugin]]\nslot = \"cost\"\nwasm = \"{}\"\nconfig = {{ prices = {{ unknown = {{ input_per_mtok = 3.0, output_per_mtok = 15.0 }} }} }}\n",
            dist().join("cost-panel").display()
        ),
    )
    .unwrap();
    let composed = pdh_daemon::profile::compose(&base, dir, &[patch]).unwrap();
    let out = dir.join("effective.toml");
    std::fs::write(&out, toml::to_string(&composed.profile).unwrap()).unwrap();
    out
}

async fn start(profile: &Path, ws: &Path, log: &Path, resume: bool) -> Session {
    Session::start(SessionOptions {
        profile: profile.to_owned(),
        workspace: ws.to_owned(),
        log_path: log.to_owned(),
        resume,
        approvals: Approvals::Always(true),
        transcript: None,
        redaction_key: Some([5; 32]),
        replay: None,
        session_id: None,
        env: Default::default(),
        layers: None,
    })
    .await
    .unwrap()
}

/// The last cost-panel tree in the log.
fn last_tree(log: &Path) -> Node {
    let events = events_hydrated(log);
    let e = events
        .iter()
        .rev()
        .find(|e| e.topic == "ui.view.updated" && e.payload["plugin"] == "pdh.ui.cost-panel")
        .expect("a cost-panel view");
    assert_eq!(e.payload["view"], "cost");
    Node::parse(&e.payload["tree"])
}

fn stat(tree: &Node, label: &str) -> String {
    let mut out = None;
    tree.walk(&mut |n| {
        if let Node::Stat { label: l, value } = n
            && l == label
        {
            out = Some(value.clone());
        }
    });
    out.unwrap_or_else(|| panic!("no stat {label} in {tree:?}"))
}

async fn settle() {
    // Renders are debounced (250 ms).
    tokio::time::sleep(Duration::from_millis(600)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cost_panel_counts_rebuilds_and_resets() {
    let ws = workspace("sample-repo");
    let dir = TempDir::new().unwrap();
    let profile = profile(dir.path());
    let log = dir.path().join("session.jsonl");

    let session = start(&profile, ws.path(), &log, false).await;
    session.run_turn("Fix the failing test").await.unwrap();
    settle().await;
    session.kernel().flush_log().unwrap();
    let tree = last_tree(&log);
    let Node::Panel { title, children } = &tree else {
        panic!("{tree:?}")
    };
    assert_eq!(title, "Cost");
    assert_eq!(stat(&tree, "Model calls"), "4");
    assert_eq!(stat(&tree, "Turns"), "1");
    let table = children
        .iter()
        .find_map(|c| match c {
            Node::Table { columns, rows } => Some((columns, rows)),
            _ => None,
        })
        .unwrap();
    assert_eq!(table.0[0], "model");
    assert_eq!(table.1.len(), 1);
    assert!(stat(&tree, "Spend").starts_with('$'), "priced from config");
    assert_eq!(tree.buttons()[0].1, "reset");
    session.shutdown().await.unwrap();

    // Remounted in a resumed session, it rebuilds its totals from the log.
    let session = start(&profile, ws.path(), &log, true).await;
    settle().await;
    session.kernel().flush_log().unwrap();
    assert_eq!(
        stat(&last_tree(&log), "Model calls"),
        "4",
        "rebuilt from history"
    );

    // The button's command runs in the plugin and re-renders.
    session
        .ui_command("pdh.ui.cost-panel", "reset", json!({}))
        .await
        .unwrap();
    session.kernel().flush_log().unwrap();
    let after = last_tree(&log);
    assert_eq!(stat(&after, "Model calls"), "0");
    let mut texts = Vec::new();
    after.walk(&mut |n| {
        if let Node::Text { text } = n {
            texts.push(text.clone());
        }
    });
    assert!(
        texts.iter().any(|t| t.contains("since the last reset")),
        "{texts:?}"
    );
    assert!(
        session
            .ui_command("pdh.ui.other", "reset", json!({}))
            .await
            .is_err()
    );

    // Each update carries the manifest's placement (docs/adr/0014).
    let placed = |log: &Path| {
        events_hydrated(log)
            .into_iter()
            .filter(|e| e.topic == "ui.view.updated")
            .collect::<Vec<_>>()
    };
    let updates = placed(&log);
    let last = updates.last().unwrap();
    assert_eq!(last.payload["region"], "right");
    assert_eq!(last.payload["title"], "Cost");
    // View state from a client re-renders the view (stored per view).
    session
        .ui_state("pdh.ui.cost-panel", "cost", json!({ "expanded": true }))
        .await
        .unwrap();
    session.kernel().flush_log().unwrap();
    assert_eq!(placed(&log).len(), updates.len() + 1, "re-rendered once");
    assert!(
        session
            .ui_state("pdh.ui.other", "cost", json!({}))
            .await
            .is_err()
    );
    session.shutdown().await.unwrap();
}
