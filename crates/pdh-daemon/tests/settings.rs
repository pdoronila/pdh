//! The Settings page over the protocol (ADR 0024): keys are written to the
//! keychain and never come back; plugins switched off, default patches and
//! budgets land in `settings.toml` and in every profile composed after.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;
use std::sync::Arc;

use common::mock_profile;
use pdh_client::Client;
use pdh_client::pdh_protocol as proto;
use pdh_daemon::server::{Daemon, DaemonConfig, ServeOptions};
use serde_json::{Value, json};
use tempfile::TempDir;

const TOKEN: &str = "test-token";
const SECRET: &str = "sk-or-v1-settings-test-0123456789";

/// Every file under `dir` whose bytes contain `needle`.
fn files_with(dir: &Path, needle: &str) -> Vec<String> {
    let mut hits = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let p = entry.path();
        if p.is_dir() {
            hits.extend(files_with(&p, needle));
        } else if std::fs::read(&p)
            .map(|b| String::from_utf8_lossy(&b).contains(needle))
            .unwrap_or(false)
        {
            hits.push(p.display().to_string());
        }
    }
    hits
}

fn provider<'a>(page: &'a Value, id: &str) -> &'a Value {
    page["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == id)
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn keys_plugins_and_budgets_are_set_from_the_settings_page() {
    let home = TempDir::new().unwrap();
    let creds = pdh_credentials::Credentials::new(
        Arc::new(pdh_credentials::Memory::default()),
        home.path(),
    );
    let socket = home.path().join("d.sock");
    let daemon = Daemon::serve(ServeOptions {
        config: DaemonConfig {
            home: home.path().to_owned(),
            token: TOKEN.to_owned(),
            redaction_key: Some([9; 32]),
            safe: false,
            credentials: Some(creds),
        },
        socket: Some(socket.clone()),
        websocket: false,
        write_runtime_info: false,
    })
    .await
    .unwrap();
    let (client, _notices) = Client::connect(&socket, TOKEN, "test").await.unwrap();

    let page = client.call(proto::SettingsGet {}).await.unwrap();
    assert_eq!(page["keychain"], true);
    assert_eq!(provider(&page, "openrouter")["stored"], false);
    let clis: Vec<&str> = page["clis"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(clis, ["claude", "codex", "devin"]);

    // A key: stored, and its value is nowhere on disk or in the answer.
    let page = client
        .call(proto::SettingsCredential {
            name: "openrouter".into(),
            value: Some(SECRET.into()),
        })
        .await
        .unwrap();
    assert_eq!(provider(&page, "openrouter")["stored"], true);
    assert!(!page.to_string().contains(SECRET));
    assert!(
        files_with(home.path(), SECRET).is_empty(),
        "the key reached a file"
    );
    let page = client
        .call(proto::SettingsCredential {
            name: "openrouter".into(),
            value: None,
        })
        .await
        .unwrap();
    assert_eq!(provider(&page, "openrouter")["stored"], false);

    // Plugins: off for new sessions; the ones every session needs refuse.
    client
        .call(proto::SettingsPlugin {
            slot: "web-search".into(),
            enabled: false,
        })
        .await
        .unwrap();
    client
        .call(proto::SettingsPlugin {
            slot: "budgets".into(),
            enabled: false,
        })
        .await
        .unwrap();
    let refused = client
        .call(proto::SettingsPlugin {
            slot: "model".into(),
            enabled: false,
        })
        .await;
    assert!(refused.is_err(), "the model slot can't be switched off");
    client
        .call(proto::SettingsBudgets {
            budgets: json!({ "daily_budget": { "dollars": 3.5 } }),
        })
        .await
        .unwrap();
    client
        .call(proto::SettingsGeneral {
            general: json!({ "aws": { "region": "us-west-2" } }),
        })
        .await
        .unwrap();
    let page = client.call(proto::SettingsGet {}).await.unwrap();
    assert_eq!(page["budgets"]["daily_budget"]["dollars"], 3.5);
    assert_eq!(page["general"]["aws"]["region"], "us-west-2");

    // A profile composed now: no budgets slot (a built-in, kept off), the
    // budget in the router's config; --safe ignores the settings.
    let profile = mock_profile(home.path());
    let composed = pdh_daemon::profile::compose(&profile, home.path(), &[]).unwrap();
    assert!(
        composed.profile.entry("budgets").is_none(),
        "switched off stays off"
    );
    let model = composed.profile.entry("model").unwrap();
    assert_eq!(model.config["daily_budget"]["dollars"], 3.5);
    assert!(
        composed
            .layers
            .iter()
            .any(|l| l.source.ends_with("settings.toml"))
    );
    let safe = pdh_daemon::profile::compose_with(&profile, home.path(), &[], true).unwrap();
    assert!(
        safe.profile.entry("budgets").is_some(),
        "--safe ignores Settings"
    );
    daemon.shutdown().await;
}
