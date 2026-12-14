//! The Settings page over the protocol (ADR 0024): keys are written to the
//! keychain and never come back; plugins switched off, default patches and
//! budgets land in `settings.toml` and in every profile composed after.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;
use std::sync::Arc;

use common::{dist, events, mock_profile, workspace};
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
    assert_eq!(provider(&page, "local-anthropic")["stored"], false);
    // A key: stored, and its value is nowhere on disk or in the answer.
    let page = client
        .call(proto::SettingsCredential {
            name: "local-anthropic".into(),
            value: Some(SECRET.into()),
        })
        .await
        .unwrap();
    assert_eq!(provider(&page, "local-anthropic")["stored"], true);
    assert!(!page.to_string().contains(SECRET));
    assert!(
        files_with(home.path(), SECRET).is_empty(),
        "the key reached a file"
    );
    let page = client
        .call(proto::SettingsCredential {
            name: "local-anthropic".into(),
            value: None,
        })
        .await
        .unwrap();
    assert_eq!(provider(&page, "local-anthropic")["stored"], false);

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
    // Bedrock left the page: an old `aws` setting is still accepted, not shown.
    assert!(page["general"].get("aws").is_none());
    assert!(
        page["providers"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["id"] != "openrouter" && p["id"] != "bedrock")
    );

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

/// ADR 0045 phase 4: the Settings sections are the global host's views, and
/// their forms save what the protocol's calls would.
#[tokio::test(flavor = "multi_thread")]
async fn the_settings_sections_are_views_that_save() {
    let home = TempDir::new().unwrap();
    let socket = home.path().join("d.sock");
    let daemon = Daemon::serve(ServeOptions {
        config: DaemonConfig {
            home: home.path().to_owned(),
            token: TOKEN.to_owned(),
            redaction_key: Some([9; 32]),
            safe: false,
            credentials: Some(pdh_credentials::Credentials::new(
                Arc::new(pdh_credentials::Memory::default()),
                home.path(),
            )),
        },
        socket: Some(socket.clone()),
        websocket: false,
        write_runtime_info: false,
    })
    .await
    .unwrap();
    let (client, _notices) = Client::connect(&socket, TOKEN, "test").await.unwrap();
    let global = client.call(proto::SessionGlobal {}).await.unwrap();
    let press = |command: &str, args: Value| {
        client.call(proto::UiCommand {
            session_id: global.session_id.clone(),
            plugin: "pdh.settings".into(),
            command: command.into(),
            args,
        })
    };
    let tree = |view: &'static str| {
        let (client, session_id) = (&client, global.session_id.clone());
        async move {
            let page = client
                .call(proto::LogRead {
                    session_id,
                    from_seq: 0,
                    limit: None,
                    topics: vec!["ui.view.*".into()],
                    compact: false,
                })
                .await
                .unwrap();
            let last = page
                .events
                .into_iter()
                .rev()
                .find(|e| e.payload["plugin"] == "pdh.settings" && e.payload["view"] == view);
            last.map(|e| e.payload).unwrap_or_default()
        }
    };

    let answer = press(
        "limits",
        json!({ "agent_step_limit": 40, "archive_after_days": "" }),
    )
    .await
    .unwrap();
    assert!(answer.is_null(), "{answer}");
    press(
        "budgets",
        json!({ "daily_budget.dollars": 3.5, "daily_budget.tokens": "" }),
    )
    .await
    .unwrap();
    press(
        "general",
        json!({ "default_mode": "auto", "code_mode": true }),
    )
    .await
    .unwrap();
    let saved = std::fs::read_to_string(home.path().join("settings.toml")).unwrap();
    for want in [
        "agent_step_limit = 40",
        "default_mode = \"auto\"",
        "code_mode = true",
        "dollars = 3.5",
    ] {
        assert!(saved.contains(want), "{want}: {saved}");
    }
    let general = tree("general").await;
    assert_eq!(general["region"], "settings");
    assert!(
        general.to_string().contains("\"value\":\"40\""),
        "{general}"
    );

    // What can't be saved says why, and saves nothing.
    let answer = press("budgets", json!({ "budget.dollars": "lots" }))
        .await
        .unwrap();
    assert!(
        answer["note"].as_str().unwrap().contains("lots"),
        "{answer}"
    );
    let answer = press("limits", json!({ "agent_step_limit": 0 }))
        .await
        .unwrap();
    assert!(
        answer["note"].as_str().unwrap().contains("positive"),
        "{answer}"
    );
    assert_eq!(
        std::fs::read_to_string(home.path().join("settings.toml")).unwrap(),
        saved
    );

    // Opening Settings looks at the agent CLIs, after it answered.
    press("refresh", json!({})).await.unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let clis = tree("clis").await.to_string();
        if ["Claude Code", "Codex", "Devin"]
            .iter()
            .all(|c| clis.contains(c))
        {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "{clis}");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    // A custom provider, then its key: the client gives that to the
    // keychain, the page shows it is saved, and no file has it.
    press(
        "add_custom",
        json!({ "name": "Work router", "base_url": "http://127.0.0.1:9", "context_window": "", "models": "m1 Model one" }),
    )
    .await
    .unwrap();
    let env = "ANTHROPIC_CUSTOM_WORK_ROUTER_API_KEY";
    let drawn = tree("keys").await.to_string();
    assert!(
        drawn.contains(env) && drawn.contains("Work router · http://127.0.0.1:9 · no key"),
        "{drawn}"
    );
    client
        .call(proto::SettingsCredential {
            name: env.into(),
            value: Some(SECRET.into()),
        })
        .await
        .unwrap();
    press("keys_saved", json!({})).await.unwrap();
    let drawn = tree("keys").await.to_string();
    assert!(
        drawn.contains("Work router · http://127.0.0.1:9 · key saved"),
        "{drawn}"
    );
    assert!(
        files_with(home.path(), SECRET).is_empty(),
        "the key reached a file"
    );
    press("remove_key", json!({ "name": env })).await.unwrap();
    assert!(tree("keys").await.to_string().contains("9 · no key"));
    press("remove_custom", json!({ "slug": "work-router" }))
        .await
        .unwrap();
    assert!(!tree("keys").await.to_string().contains(env));

    // A file nobody can read is named, not overwritten.
    std::fs::write(home.path().join("settings.toml"), "nonsense = [").unwrap();
    press("refresh", json!({})).await.unwrap();
    let general = tree("general").await.to_string();
    assert!(
        general.contains("can't be read") && general.contains("pdh auth"),
        "{general}"
    );
    let answer = press("general", json!({ "code_mode": false }))
        .await
        .unwrap();
    assert!(answer["note"].is_string());
    assert_eq!(
        std::fs::read_to_string(home.path().join("settings.toml")).unwrap(),
        "nonsense = ["
    );
    daemon.shutdown().await;
}

/// The mock profile with the model slot replaced by the router over two
/// scripted providers, `a` and `b`.
fn router_profile(dir: &Path) -> std::path::PathBuf {
    let d = dist().display().to_string();
    let base = std::fs::read_to_string(mock_profile(dir)).unwrap();
    let start = base.find("[[plugin]]\nslot = \"model\"").unwrap();
    let end = start + base[start..].find("\n\n").unwrap();
    let models = format!(
        r#"[[plugin]]
slot = "model"
native = "router"
config = {{ models = ["a", "b"] }}

[[plugin]]
slot = "a"
wasm = "{d}/model-mock"
as = "model-provider@1"
config = {{ fixture = ".pdh/a.json", model = "mock-a" }}

[[plugin]]
slot = "b"
wasm = "{d}/model-mock"
as = "model-provider@1"
config = {{ fixture = ".pdh/b.json", model = "mock-b" }}"#
    );
    let path = dir.join("router.toml");
    std::fs::write(&path, format!("{}{models}{}", &base[..start], &base[end..])).unwrap();
    path
}

/// The router's model list in a session's current profile.
fn routed_models(log: &Path) -> Value {
    let text = std::fs::read_to_string(log.parent().unwrap().join("profile.toml")).unwrap();
    let p: pdh_daemon::profile::Profile = toml::from_str(&text).unwrap();
    p.entry("model").unwrap().config["models"].clone()
}

/// Codemax (ADR 0025): plan mode routes to the plan model, approval to the
/// implement model; a model picked by hand is cleared when the mode
/// changes. Ticked models are all the pickers show.
#[tokio::test(flavor = "multi_thread")]
async fn codemax_routes_by_mode_and_pickers_show_ticked_models() {
    let home = TempDir::new().unwrap();
    let ws = workspace("sample-repo");
    let socket = home.path().join("d.sock");
    let daemon = Daemon::serve(ServeOptions {
        config: DaemonConfig {
            home: home.path().to_owned(),
            token: TOKEN.to_owned(),
            redaction_key: Some([9; 32]),
            safe: false,
            credentials: Some(pdh_credentials::Credentials::new(
                Arc::new(pdh_credentials::Memory::default()),
                home.path(),
            )),
        },
        socket: Some(socket.clone()),
        websocket: false,
        write_runtime_info: false,
    })
    .await
    .unwrap();
    let (client, _notices) = Client::connect(&socket, TOKEN, "test").await.unwrap();
    client
        .call(proto::SettingsGeneral {
            general: json!({ "codemax": { "plan": "a/mock-a", "implement": "b/mock-b" } }),
        })
        .await
        .unwrap();
    // claude-plan's models come from the shipped catalog (no key needed).
    let listed = client
        .call(proto::SettingsModels {
            provider: "claude-plan".into(),
        })
        .await
        .unwrap();
    assert!(
        listed["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == "claude-plan/claude-opus-5-5"),
        "{listed}"
    );

    let created = client
        .call(proto::SessionCreate {
            profile: router_profile(home.path()),
            workspace: ws.path().to_owned(),
            env: Default::default(),
            title: None,
            patches: Vec::new(),
            safe: false,
            agent: None,
            codemax: Some(true),
            code_mode: None,
        })
        .await
        .unwrap();
    let id = created.session_id.clone();
    let settings = client
        .call(proto::SessionSettings {
            session_id: id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(
        (settings["mode"].as_str(), settings["codemax"].as_bool()),
        (Some("plan"), Some(true))
    );
    let profile =
        std::fs::read_to_string(created.log.parent().unwrap().join("profile.toml")).unwrap();
    let effective: pdh_daemon::profile::Profile = toml::from_str(&profile).unwrap();
    assert_eq!(
        effective.entry("model").unwrap().config["models"],
        json!(["a/mock-a", "a", "b"]),
        "plan mode: the plan model first"
    );

    // A pick by hand, then approval: the pick is cleared, b leads.
    client
        .call(proto::SessionModel {
            session_id: id.clone(),
            provider: "a".into(),
            model: None,
        })
        .await
        .unwrap();
    client
        .call(proto::SessionConfigure {
            session_id: id.clone(),
            mode: Some("auto".into()),
            patches: None,
            agent: None,
            toggle_patch: None,
            codemax: None,
            code_mode: None,
            refresh: false,
        })
        .await
        .unwrap();
    assert_eq!(routed_models(&created.log)[0], "b/mock-b");

    // Codemax off: a mode change keeps the models and clears nothing.
    client
        .call(proto::SessionConfigure {
            session_id: id.clone(),
            mode: None,
            patches: None,
            agent: None,
            toggle_patch: None,
            codemax: Some(false),
            code_mode: None,
            refresh: false,
        })
        .await
        .unwrap();
    assert_eq!(routed_models(&created.log), json!(["a", "b"]));

    // Pickers: everything, then only what's ticked.
    let all = client
        .call(proto::ModelList {
            session_id: id.clone(),
            refresh: false,
        })
        .await
        .unwrap();
    assert!(all.len() >= 2, "{all:?}");
    client
        .call(proto::SettingsPick {
            ids: vec!["b/unlisted".into(), "zz/elsewhere".into()],
            on: true,
        })
        .await
        .unwrap();
    let ticked = client
        .call(proto::ModelList {
            session_id: id.clone(),
            refresh: false,
        })
        .await
        .unwrap();
    let ids: Vec<String> = ticked
        .iter()
        .map(|m| {
            format!(
                "{}/{}",
                m["provider"].as_str().unwrap(),
                m["model"].as_str().unwrap()
            )
        })
        .collect();
    // What it routes to (a, b), and a ticked model its catalog doesn't
    // list; not a provider the session lacks.
    assert_eq!(ids, ["a/mock-a", "b/mock-b", "b/unlisted"]);
    daemon.shutdown().await;
    let log = events(&created.log);
    let picked = log
        .iter()
        .rposition(|e| e.topic == "model.selected" && e.payload["provider"] == "a")
        .unwrap();
    let cleared = log
        .iter()
        .rposition(|e| e.topic == "model.selected" && e.payload["cleared"] == true);
    assert!(cleared.is_some_and(|c| c > picked), "the pick is cleared");
}

/// Settings → Codemax's stages (ADR 0029 decision 7): plan_first off starts
/// a codemax session in the usual mode; switching off approval's switch
/// reaches an open idle session at once (every mode on the plan model); the
/// page shows the values and the handback stats.
#[tokio::test(flavor = "multi_thread")]
async fn codemax_stages_reach_new_and_open_sessions() {
    let home = TempDir::new().unwrap();
    let ws = workspace("sample-repo");
    let socket = home.path().join("d.sock");
    let daemon = Daemon::serve(ServeOptions {
        config: DaemonConfig {
            home: home.path().to_owned(),
            token: TOKEN.to_owned(),
            redaction_key: Some([9; 32]),
            safe: false,
            credentials: None,
        },
        socket: Some(socket.clone()),
        websocket: false,
        write_runtime_info: false,
    })
    .await
    .unwrap();
    let (client, _notices) = Client::connect(&socket, TOKEN, "test").await.unwrap();
    // A ledger line, as a guard writes it.
    let data = home.path().join("data/pdh.codemax-guard");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(
        data.join("handbacks.jsonl"),
        "{\"turn\":1,\"implement\":\"b/mock-b\",\"handbacks\":[{\"signal\":\"repeat\"}],\"finished_by\":\"planner\",\"date\":\"2026-11-25\"}\n",
    )
    .unwrap();
    let page = client
        .call(proto::SettingsGeneral {
            general: json!({ "codemax": { "plan": "a/mock-a", "implement": "b/mock-b",
                                          "plan_first": false, "max_handbacks": 1,
                                          "friction": { "sensitivity": "high" } } }),
        })
        .await
        .unwrap();
    let cm = &page["codemax"];
    assert_eq!(
        (
            cm["plan_first"].clone(),
            cm["review"].clone(),
            cm["max_handbacks"].clone()
        ),
        (json!(false), json!(true), json!(1)),
        "{cm}"
    );
    assert_eq!(cm["friction"], json!({ "sensitivity": "high" }));
    let stats = pdh_daemon::settings::codemax_stats(home.path(), None);
    assert_eq!(stats["models"][0]["planner_finished"], 1);
    let saved = std::fs::read_to_string(home.path().join("settings.toml")).unwrap();
    assert!(
        saved.contains("plan_first = false") && saved.contains("[codemax.friction]"),
        "{saved}"
    );

    let created = client
        .call(proto::SessionCreate {
            profile: router_profile(home.path()),
            workspace: ws.path().to_owned(),
            env: Default::default(),
            title: None,
            patches: Vec::new(),
            safe: false,
            agent: None,
            codemax: Some(true),
            code_mode: None,
        })
        .await
        .unwrap();
    let id = created.session_id.clone();
    let settings = client
        .call(proto::SessionSettings {
            session_id: id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(settings["mode"], "ask", "plan_first off: no plan mode");
    assert_eq!(routed_models(&created.log)[0], "b/mock-b");
    let profile = |log: &Path| -> pdh_daemon::profile::Profile {
        let text = std::fs::read_to_string(log.parent().unwrap().join("profile.toml")).unwrap();
        toml::from_str(&text).unwrap()
    };
    let guard = profile(&created.log)
        .entry("codemax_guard")
        .map(|e| e.config.clone())
        .expect("the guard");
    assert_eq!(
        (guard["max_handbacks"].clone(), guard["sensitivity"].clone()),
        (json!(1), json!("high"))
    );

    // Approval that doesn't switch: the open (idle) session moves to the
    // plan model now.
    client
        .call(proto::SettingsGeneral {
            general: json!({ "codemax": { "switch_on_approval": false } }),
        })
        .await
        .unwrap();
    assert_eq!(routed_models(&created.log)[0], "a/mock-a");
    let guard = profile(&created.log)
        .entry("codemax_guard")
        .unwrap()
        .config
        .clone();
    assert_eq!(
        (guard["implement"].clone(), guard["handback"].clone()),
        (json!("a/mock-a"), json!(false))
    );
    daemon.shutdown().await;
}

/// The header's mode (ADR 0027): set for every session, open idle ones
/// switch and new ones start in it; plan is per session and refused here.
#[tokio::test(flavor = "multi_thread")]
async fn the_default_mode_applies_to_open_and_new_sessions() {
    let home = TempDir::new().unwrap();
    let ws = workspace("sample-repo");
    let socket = home.path().join("d.sock");
    let daemon = Daemon::serve(ServeOptions {
        config: DaemonConfig {
            home: home.path().to_owned(),
            token: TOKEN.to_owned(),
            redaction_key: Some([9; 32]),
            safe: false,
            credentials: None,
        },
        socket: Some(socket.clone()),
        websocket: false,
        write_runtime_info: false,
    })
    .await
    .unwrap();
    let (client, _notices) = Client::connect(&socket, TOKEN, "test").await.unwrap();
    let create = || proto::SessionCreate {
        profile: mock_profile(home.path()),
        workspace: ws.path().to_owned(),
        env: Default::default(),
        title: None,
        patches: Vec::new(),
        safe: false,
        agent: None,
        codemax: None,
        code_mode: None,
    };
    let mode = |id: String| {
        let client = &client;
        async move {
            client
                .call(proto::SessionSettings { session_id: id })
                .await
                .unwrap()["mode"]
                .as_str()
                .unwrap()
                .to_owned()
        }
    };
    let open = client.call(create()).await.unwrap().session_id;
    assert_eq!(mode(open.clone()).await, "ask");
    let answer = client
        .call(proto::SettingsGeneral {
            general: json!({ "default_mode": "auto" }),
        })
        .await
        .unwrap();
    assert_eq!(answer, json!({ "default_mode": "auto" }), "a short answer");
    assert_eq!(mode(open).await, "auto", "an open session switched");
    let new = client.call(create()).await.unwrap().session_id;
    assert_eq!(mode(new).await, "auto", "a new one starts in it");
    let plan = client
        .call(proto::SettingsGeneral {
            general: json!({ "default_mode": "plan" }),
        })
        .await;
    assert!(plan.is_err(), "plan is per session");
    daemon.shutdown().await;
}

/// A local model server (Settings → Local model): saving it adds a `local`
/// provider to every new session's profile, with its context window in the
/// catalog; a later save of one field keeps the others.
#[tokio::test(flavor = "multi_thread")]
async fn a_local_model_server_becomes_a_provider_for_new_sessions() {
    let home = TempDir::new().unwrap();
    let socket = home.path().join("d.sock");
    let daemon = Daemon::serve(ServeOptions {
        config: DaemonConfig {
            home: home.path().to_owned(),
            token: TOKEN.to_owned(),
            redaction_key: Some([9; 32]),
            safe: false,
            credentials: None,
        },
        socket: Some(socket.clone()),
        websocket: false,
        write_runtime_info: false,
    })
    .await
    .unwrap();
    let (client, _notices) = Client::connect(&socket, TOKEN, "test").await.unwrap();
    client
        .call(proto::SettingsGeneral {
            general: json!({ "local": { "base_url": "http://192.168.1.227:8080/v1",
                                        "model": "inkling-2-mini", "context_window": "128,000" } }),
        })
        .await
        .unwrap();
    let page = client
        .call(proto::SettingsGeneral {
            general: json!({ "local": { "model": "inkling-2-mini" } }),
        })
        .await
        .unwrap();
    assert_eq!(
        page["general"]["local"]["base_url"], "http://192.168.1.227:8080/v1",
        "kept"
    );
    assert_eq!(page["general"]["local"]["context_window"], 128_000);
    let composed = pdh_daemon::profile::compose(
        &common::repo_root().join("profiles/coding.toml"),
        home.path(),
        &[],
    )
    .unwrap();
    let local = composed.profile.entry("local").expect("the local provider");
    assert_eq!(local.config["model"], "inkling-2-mini");
    assert_eq!(local.config["base_url"], "http://192.168.1.227:8080/v1");
    let catalog = composed.profile.entry("catalog").expect("the catalog");
    let models = catalog.config["models"].as_array().unwrap();
    assert!(
        models
            .iter()
            .any(|m| m["provider"] == "local" && m["context_window"] == 128_000),
        "{models:?}"
    );
    daemon.shutdown().await;
}

/// Custom providers (a work router): saved with a bearer key in the
/// keychain, mounted as an Anthropic-plugin slot with catalog entries per
/// model; updating keeps one slot, removing takes slot, models and key.
#[tokio::test(flavor = "multi_thread")]
async fn a_custom_provider_is_added_updated_and_removed() {
    let home = TempDir::new().unwrap();
    let creds = pdh_credentials::Credentials::new(
        Arc::new(pdh_credentials::Memory::default()),
        home.path(),
    );
    let socket = home.path().join("d.sock");
    let daemon = Daemon::serve(ServeOptions {
        config: DaemonConfig {
            home: home.path().to_owned(),
            token: TOKEN.into(),
            redaction_key: Some([9; 32]),
            safe: false,
            credentials: Some(creds.clone()),
        },
        socket: Some(socket.clone()),
        websocket: false,
        write_runtime_info: false,
    })
    .await
    .unwrap();
    let (client, _notices) = Client::connect(&socket, TOKEN, "test").await.unwrap();
    let save = |models: Value| proto::SettingsCustomProvider {
        name: "Work Router".into(),
        base_url: "https://router.example.com/v1".into(),
        models: models.as_array().unwrap().clone(),
        context_window: Some(200_000),
        api_key: Some(SECRET.into()),
        remove: false,
    };
    let page = client
        .call(save(
            json!([{ "id": "claude-sonnet-5-5", "name": "Sonnet (work)" }]),
        ))
        .await
        .unwrap();
    let card = &page["custom_providers"][0];
    assert_eq!(card["slot"], "work-router");
    assert_eq!(card["stored"], true);
    assert!(!page.to_string().contains(SECRET));
    assert!(
        files_with(home.path(), SECRET).is_empty(),
        "the key reached a file"
    );
    assert!(
        creds
            .names()
            .contains("ANTHROPIC_CUSTOM_WORK_ROUTER_API_KEY")
    );

    let page = client
        .call(save(json!([{ "id": "claude-opus-5-5", "name": "" }])))
        .await
        .unwrap();
    assert_eq!(page["custom_providers"].as_array().unwrap().len(), 1);
    let profile = common::repo_root().join("profiles/coding.toml");
    let composed = pdh_daemon::profile::compose(&profile, home.path(), &[]).unwrap();
    let slot = composed
        .profile
        .entry("custom-work-router")
        .expect("the provider slot");
    assert_eq!(slot.config["auth"], "bearer");
    assert_eq!(
        slot.config["api_key_env"],
        "ANTHROPIC_CUSTOM_WORK_ROUTER_API_KEY"
    );
    let models = composed.profile.entry("catalog").unwrap().config["models"].clone();
    let ids: Vec<&str> = models
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["provider"] == "custom-work-router")
        .map(|m| m["model"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["claude-opus-5-5"], "{models}");

    let page = client
        .call(proto::SettingsCustomProvider {
            remove: true,
            api_key: None,
            ..save(json!([]))
        })
        .await
        .unwrap();
    assert_eq!(page["custom_providers"], json!([]));
    assert!(
        !creds
            .names()
            .contains("ANTHROPIC_CUSTOM_WORK_ROUTER_API_KEY")
    );
    let composed = pdh_daemon::profile::compose(&profile, home.path(), &[]).unwrap();
    assert!(composed.profile.entry("custom-work-router").is_none());
    daemon.shutdown().await;
}

/// Code mode (ADR 0030): on in `settings.toml`, a new session starts with
/// it and its profile mounts the code-mode patch; `session.configure
/// {code_mode: false}` takes it out again. The page shows and saves it.
#[tokio::test(flavor = "multi_thread")]
async fn code_mode_from_settings_mounts_the_patch_and_configure_removes_it() {
    let home = TempDir::new().unwrap();
    let ws = workspace("sample-repo");
    // The repo's patch, pointed at the test build.
    let patch = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../profiles/patches/code-mode.toml"),
    )
    .unwrap()
    .replace("../../plugins-dist", &dist().display().to_string());
    std::fs::create_dir_all(home.path().join("patches")).unwrap();
    std::fs::write(home.path().join("patches/code-mode.toml"), patch).unwrap();
    std::fs::write(home.path().join("settings.toml"), "code_mode = true\n").unwrap();
    let socket = home.path().join("d.sock");
    let daemon = Daemon::serve(ServeOptions {
        config: DaemonConfig {
            home: home.path().to_owned(),
            token: TOKEN.into(),
            redaction_key: Some([9; 32]),
            safe: false,
            credentials: None,
        },
        socket: Some(socket.clone()),
        websocket: false,
        write_runtime_info: false,
    })
    .await
    .unwrap();
    let (client, _notices) = Client::connect(&socket, TOKEN, "test").await.unwrap();
    let page = client.call(proto::SettingsGet {}).await.unwrap();
    assert_eq!(page["general"]["code_mode"], true);
    assert!(
        !page["patches"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "code-mode"),
        "its own switch, not a patch to tick"
    );

    let created = client
        .call(proto::SessionCreate {
            profile: mock_profile(home.path()),
            workspace: ws.path().to_owned(),
            env: Default::default(),
            title: None,
            patches: Vec::new(),
            safe: false,
            agent: None,
            codemax: None,
            code_mode: None,
        })
        .await
        .unwrap();
    let id = created.session_id.clone();
    let settings = client
        .call(proto::SessionSettings {
            session_id: id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(settings["code_mode"], true);
    assert_eq!(settings["patches"], json!([]), "not one of its own patches");
    let profile = || -> pdh_daemon::profile::Profile {
        let path = created.log.parent().unwrap().join("profile.toml");
        toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    };
    let p = profile();
    assert!(
        p.entry("code")
            .and_then(|e| e.wasm.as_ref())
            .is_some_and(|w| w.ends_with("code-mode")),
        "the code slot"
    );
    assert_eq!(
        p.entry("registry").unwrap().config["callable"],
        json!(["*"])
    );
    assert_eq!(
        p.entry("policy").unwrap().config["rules"][0],
        json!({ "tool": "code.run", "action": "allow" })
    );
    assert_eq!(p.entry("prompt-base").unwrap().config["code_mode"], true);

    let settings = client
        .call(proto::SessionConfigure {
            session_id: id.clone(),
            code_mode: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(settings["code_mode"], false);
    let p = profile();
    assert!(p.entry("code").is_none(), "unmounted");
    assert_ne!(
        p.entry("policy").unwrap().config["rules"][0]["tool"],
        "code.run"
    );
    assert!(
        p.entry("prompt-base")
            .unwrap()
            .config
            .get("code_mode")
            .is_none()
    );

    // Off for new sessions from the page.
    let page = client
        .call(proto::SettingsGeneral {
            general: json!({ "code_mode": false }),
        })
        .await
        .unwrap();
    assert_eq!(page["general"]["code_mode"], false);
    let saved = std::fs::read_to_string(home.path().join("settings.toml")).unwrap();
    assert!(!saved.contains("code_mode"), "{saved}");
    daemon.shutdown().await;
}

/// Custom Claude CLIs: saved through `settings.general` as the whole list,
/// mounted as `model-claude-sdk` slots with the gateway's variables and a
/// catalog entry per alias; removing takes the slot away.
#[tokio::test(flavor = "multi_thread")]
async fn a_claude_cli_is_added_and_removed() {
    let home = TempDir::new().unwrap();
    let socket = home.path().join("d.sock");
    let daemon = Daemon::serve(ServeOptions {
        config: DaemonConfig {
            home: home.path().to_owned(),
            token: TOKEN.into(),
            redaction_key: Some([9; 32]),
            safe: false,
            credentials: None,
        },
        socket: Some(socket.clone()),
        websocket: false,
        write_runtime_info: false,
    })
    .await
    .unwrap();
    let (client, _notices) = Client::connect(&socket, TOKEN, "test").await.unwrap();
    let page = client
        .call(proto::SettingsGeneral {
            general: json!({ "claude_clis": [ { "name": "promise",
                "base_url": "https://gw.example/sub",
                "opus": "gov.opus[1m]", "sonnet": "gov.sonnet[1m]", "haiku": "gov.haiku[1m]" } ] }),
        })
        .await
        .unwrap();
    assert_eq!(page["claude_clis"][0]["slot"], "claude-promise");
    let profile = common::repo_root().join("profiles/coding.toml");
    let composed = pdh_daemon::profile::compose(&profile, home.path(), &[]).unwrap();
    let slot = composed
        .profile
        .entry("claude-promise")
        .expect("the CLI's slot");
    assert_eq!(
        slot.config["env"]["ANTHROPIC_BASE_URL"],
        "https://gw.example/sub"
    );
    assert_eq!(slot.config["user_api_key_helper"], true);
    let models = composed.profile.entry("catalog").unwrap().config["models"].clone();
    let names: Vec<&str> = models
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["provider"] == "claude-promise")
        .map(|m| m["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["promise-opus", "promise-sonnet", "promise-haiku"]);

    let bad = client
        .call(proto::SettingsGeneral {
            general: json!({ "claude_clis": [ { "name": "plan", "opus": "x" } ] }),
        })
        .await;
    assert!(bad.is_err(), "claude-plan is PDH's own");

    let page = client
        .call(proto::SettingsGeneral {
            general: json!({ "claude_clis": [] }),
        })
        .await
        .unwrap();
    assert_eq!(page["claude_clis"], json!([]));
    let composed = pdh_daemon::profile::compose(&profile, home.path(), &[]).unwrap();
    assert!(composed.profile.entry("claude-promise").is_none());
    daemon.shutdown().await;
}
