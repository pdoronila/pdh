//! Pipelines (ADR 0027) over the protocol, with scripted models: a failing
//! check loops back to the implementing session and passes, a reviewer
//! approves, a human approves at the gate (after a daemon restart, the run
//! resumes there), and the change merges. A fan-out runs one worktree per
//! planned task, and a denied gate stops the run.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use common::{mock_profile, repo_root};
use pdh_client::pdh_protocol::{self as proto, Event, Notice};
use pdh_client::{Client, Notices};
use pdh_daemon::server::{Daemon, DaemonConfig, ServeOptions};
use serde_json::{Value, json};
use tempfile::TempDir;

const TOKEN: &str = "test-token";

fn sh(dir: &Path, script: &str) {
    let ok = std::process::Command::new("sh")
        .args(["-c", script])
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .status()
        .is_ok_and(|s| s.success());
    assert!(ok, "{script}");
}

async fn until(notices: &mut Notices, stop: impl Fn(&Event) -> bool) -> Vec<Event> {
    let mut out = Vec::new();
    loop {
        let Ok(notice) = tokio::time::timeout(Duration::from_secs(90), notices.recv()).await else {
            let seen: Vec<String> = out
                .iter()
                .filter(|e: &&Event| {
                    e.topic.starts_with("pipeline.")
                        || e.topic.starts_with("task.")
                        || e.topic.contains("approval")
                })
                .map(|e: &Event| {
                    format!("{} {}", e.topic, e.payload)
                        .chars()
                        .take(600)
                        .collect()
                })
                .collect();
            panic!("timed out; saw:\n{}", seen.join("\n"));
        };
        if let Notice::Event { event, .. } = notice.expect("connection closed") {
            let done = stop(&event);
            out.push(*event);
            if done {
                return out;
            }
        }
    }
}

/// A mock profile answering from `.pdh/<script>.json` in its workspace.
fn scripted(dir: &Path, script: &str) -> PathBuf {
    let d = dir.join(format!("profile-{script}"));
    std::fs::create_dir_all(&d).unwrap();
    let base = mock_profile(&d);
    let text = std::fs::read_to_string(&base)
        .unwrap()
        .replace(".pdh/mock-fix.json", &format!(".pdh/{script}.json"));
    std::fs::write(&base, text).unwrap();
    base
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

struct Rig {
    home: TempDir,
    repo: PathBuf,
    profile: PathBuf,
    socket: PathBuf,
}

impl Rig {
    /// A repo with the stage scripts committed (worktrees get them), its
    /// trusted project file (checks: b says good; review), and a hosting
    /// profile with the factory's plugins.
    fn new() -> Self {
        let home = TempDir::new().unwrap();
        let repo = home.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let fix = |text: &str| json!({ "tool_calls": [{ "name": "fs.write", "input": { "path": "b", "content": text } }] });
        write(
            &repo.join(".pdh/impl.json"),
            &json!({ "responses": [fix("bad\n"), { "text": "wrote b" }, fix("good\n"), { "text": "fixed b" }] }).to_string(),
        );
        write(
            &repo.join(".pdh/good.json"),
            &json!({ "responses": [fix("good\n"), { "text": "wrote b" }] }).to_string(),
        );
        write(
            &repo.join(".pdh/plan.json"),
            &json!({ "responses": [{ "text": "Plan:\n```json\n{\"tasks\": [\"one\", \"two\"]}\n```" }] }).to_string(),
        );
        let verdict = json!({ "verdict": "approve", "findings": [] });
        write(
            &repo.join(".pdh/review.json"),
            &json!({ "responses": [{ "text": format!("Fine.\n```json\n{verdict}\n```") }] })
                .to_string(),
        );
        sh(
            &repo,
            "git init -q -b main && echo a>a && git add . && git commit -qm init",
        );
        let reviewer = scripted(home.path(), "review");
        let agent = repo_root().join("agents/factory/reviewer.toml");
        write(
            &repo.join(".pdh/project.toml"),
            &format!(
                "[checks]\ntest = [[\"sh\", \"-c\", \"grep -q good b\"]]\ntimeout_s = 30\n\n[review]\nagent = {:?}\nprofile = {:?}\n",
                agent.display().to_string(),
                reviewer.display().to_string()
            ),
        );
        let h = home.path().display().to_string();
        // commands-core too: /pipeline joins its command@1 (a collection).
        let commands = common::dist().join("commands-core").display().to_string();
        let patch = home.path().join("factory.patch.toml");
        write(
            &patch,
            &format!(
                "[[plugin]]\nslot = \"tasks\"\nnative = \"tasks\"\nconfig = {{ home = {h:?}, factory = true }}\n\n\
                 [[plugin]]\nslot = \"sessions\"\nnative = \"sessions\"\n\n\
                 [[plugin]]\nslot = \"pipeline\"\nnative = \"pipeline\"\nconfig = {{ home = {h:?} }}\n\n\
                 [[plugin]]\nslot = \"commands\"\nwasm = {commands:?}\n"
            ),
        );
        let composed =
            pdh_daemon::profile::compose(&mock_profile(home.path()), home.path(), &[patch])
                .unwrap();
        let profile = home.path().join("hosting.toml");
        std::fs::write(&profile, toml::to_string(&composed.profile).unwrap()).unwrap();
        let socket = home.path().join("d.sock");
        Self {
            home,
            repo,
            profile,
            socket,
        }
    }

    fn pipeline(&self, name: &str, text: &str) {
        write(
            &self
                .home
                .path()
                .join("pipelines")
                .join(format!("{name}.toml")),
            text,
        );
    }

    async fn daemon(&self) -> Daemon {
        Daemon::serve(ServeOptions {
            config: DaemonConfig {
                home: self.home.path().to_owned(),
                token: TOKEN.to_owned(),
                redaction_key: Some([9; 32]),
                safe: false,
                credentials: None,
            },
            socket: Some(self.socket.clone()),
            websocket: false,
            write_runtime_info: false,
        })
        .await
        .unwrap()
    }

    async fn attach(&self, client: &Client, id: &str) -> proto::Attached {
        client
            .call(proto::SessionAttach {
                session_id: id.to_owned(),
                topics: Vec::new(),
                from_seq: None,
                compact: false,
                env: Default::default(),
            })
            .await
            .unwrap()
    }

    async fn session(&self, client: &Client) -> String {
        let id = client
            .call(proto::SessionCreate {
                profile: self.profile.clone(),
                workspace: self.repo.clone(),
                env: Default::default(),
                title: None,
                patches: Vec::new(),
                safe: false,
                agent: None,
                codemax: None,
                code_mode: None,
            })
            .await
            .unwrap()
            .session_id;
        self.attach(client, &id).await;
        id
    }

    async fn run(&self, client: &Client, id: &str, pipeline: &str) {
        let out = client
            .call(proto::UiCommand {
                session_id: id.to_owned(),
                plugin: "pdh.pipeline".into(),
                command: "run".into(),
                args: json!({ "pipeline": pipeline, "repo": self.repo, "input": "make b good" }),
            })
            .await
            .unwrap();
        assert!(out.to_string().contains("started pipeline run"), "{out}");
    }
}

fn approval(e: &Event) -> bool {
    e.topic == "tool.call.approval.requested" && e.payload["name"] == "pipeline.approve"
}

fn finished(e: &Event) -> bool {
    e.topic == "pipeline.run.finished" || e.topic == "pipeline.run.cancelled"
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_check_loops_back_then_review_gate_restart_and_merge() {
    let rig = Rig::new();
    let implement = scripted(rig.home.path(), "impl");
    rig.pipeline(
        "t",
        &format!(
            "[pipeline]\ndescription = \"test\"\n\n\
             [[stage]]\nid = \"implement\"\nkind = \"implement\"\nprofile = {:?}\nprompt = \"{{{{input}}}}\"\n\n\
             [[stage]]\nid = \"check\"\nkind = \"check\"\non_fail = {{ goto = \"implement\", max = 1, say = \"fix it: {{{{stages.check.failed}}}}\" }}\n\n\
             [[stage]]\nid = \"review\"\nkind = \"review\"\n\n\
             [[stage]]\nid = \"approve\"\nkind = \"gate\"\n\n\
             [[stage]]\nid = \"merge\"\nkind = \"merge\"\n",
            implement.display().to_string()
        ),
    );
    let daemon = rig.daemon().await;
    let (client, mut notices) = Client::connect(&rig.socket, TOKEN, "test").await.unwrap();
    let id = rig.session(&client).await;
    rig.run(&client, &id, "t").await;
    // The check fails on "bad", goes back to the same session, then passes.
    let events = until(&mut notices, approval).await;
    let retry = events
        .iter()
        .find(|e| e.topic == "pipeline.stage.retry")
        .expect("a retry");
    assert_eq!(retry.payload["goto"], "implement");
    let checks: Vec<&Event> = events
        .iter()
        .filter(|e| e.topic == "pipeline.stage.finished" && e.payload["stage"] == "check")
        .collect();
    assert_eq!(checks.len(), 2, "failed, then passed");
    assert_eq!(checks[0].payload["status"], "failed");
    assert_eq!(checks[1].payload["status"], "ok");
    assert!(events.iter().any(|e| e.topic == "pipeline.stage.finished"
        && e.payload["stage"] == "review"
        && e.payload["result"]["verdict"] == "approve"));

    // A restart while it waits at the gate: the run resumes there.
    daemon.shutdown().await;
    drop(client);
    let daemon = rig.daemon().await;
    let (client, mut notices) = Client::connect(&rig.socket, TOKEN, "test").await.unwrap();
    // The resumed run asks again; it may ask before the attach listens,
    // so the attach's pending approvals count too.
    let attached = rig.attach(&client, &id).await;
    let mut call_id = attached
        .pending_approvals
        .iter()
        .find(|a| a.name == "pipeline.approve")
        .map(|a| a.call_id.clone());
    for _ in 0..100 {
        if call_id.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        let again = rig.attach(&client, &id).await;
        call_id = again
            .pending_approvals
            .iter()
            .find(|a| a.name == "pipeline.approve")
            .map(|a| a.call_id.clone());
    }
    let Some(call_id) = call_id else {
        daemon.shutdown().await;
        let wts = rig.home.path().join("worktrees");
        for e in std::fs::read_dir(&wts).unwrap().flatten() {
            let wt = e.path().join("repo");
            let out = std::process::Command::new("sh")
                .args(["-c", "git log --oneline; git status --short; cat b"])
                .current_dir(&wt)
                .output()
                .unwrap();
            eprintln!(
                "worktree {}:\n{}",
                wt.display(),
                String::from_utf8_lossy(&out.stdout)
            );
        }
        let log = rig
            .home
            .path()
            .join("sessions")
            .join(&id)
            .join("session.jsonl");
        let seen: Vec<String> = common::events(&log)
            .iter()
            .filter(|e| {
                e.topic.starts_with("pipeline.")
                    || e.topic.contains("approval")
                    || e.topic.starts_with("plugin.")
            })
            .map(|e| {
                format!("{} {} {}", e.seq, e.topic, e.payload)
                    .chars()
                    .take(300)
                    .collect()
            })
            .collect();
        panic!(
            "the resumed run did not ask at the gate again; the log:\n{}",
            seen.join("\n")
        );
    };
    client
        .call(proto::ApprovalRespond {
            session_id: id.clone(),
            call_id,
            approved: true,
            stop: false,
        })
        .await
        .unwrap();
    let events = until(&mut notices, finished).await;
    let end = events.last().unwrap();
    assert_eq!(end.payload["status"], "ok", "{}", end.payload);
    // Every stage's session (and the review's) nests under this one.
    let children: Vec<proto::SessionInfo> = client
        .call(proto::SessionList {})
        .await
        .unwrap()
        .into_iter()
        .filter(|s| s.parent.as_deref() == Some(id.as_str()))
        .collect();
    assert!(
        children.len() >= 2,
        "implement and review under the run's session: {}",
        children.len()
    );
    assert_eq!(
        std::fs::read_to_string(rig.repo.join("b")).unwrap(),
        "good\n",
        "merged"
    );
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fan_out_makes_a_worktree_per_task_and_a_denied_gate_stops_the_run() {
    let rig = Rig::new();
    let (plan, good) = (
        scripted(rig.home.path(), "plan"),
        scripted(rig.home.path(), "good"),
    );
    rig.pipeline(
        "fan",
        &format!(
            "[[stage]]\nid = \"plan\"\nkind = \"agent\"\noutput = \"json\"\nprofile = {:?}\nprompt = \"plan {{{{input}}}}\"\n\n\
             [[stage]]\nid = \"implement\"\nkind = \"implement\"\nfor_each = \"stages.plan.json.tasks\"\nprofile = {:?}\nprompt = \"{{{{item}}}}\"\n\n\
             [[stage]]\nid = \"check\"\nkind = \"check\"\n\n\
             [[stage]]\nid = \"approve\"\nkind = \"gate\"\n\n\
             [[stage]]\nid = \"merge\"\nkind = \"merge\"\n",
            plan.display().to_string(),
            good.display().to_string()
        ),
    );
    let daemon = rig.daemon().await;
    let (client, mut notices) = Client::connect(&rig.socket, TOKEN, "test").await.unwrap();
    let id = rig.session(&client).await;
    rig.run(&client, &id, "fan").await;
    let events = until(&mut notices, approval).await;
    let lanes: Vec<Value> = events
        .iter()
        .filter(|e| e.topic == "pipeline.stage.finished" && e.payload["stage"] == "check")
        .map(|e| e.payload["item"].clone())
        .collect();
    assert_eq!(lanes.len(), 2, "a check per planned task: {lanes:?}");
    let tasks = std::fs::read_dir(rig.home.path().join("tasks"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".json"))
        .count();
    assert_eq!(tasks, 2, "a task per worktree");
    let call_id = events.last().unwrap().payload["call_id"]
        .as_str()
        .unwrap()
        .to_owned();
    client
        .call(proto::ApprovalRespond {
            session_id: id.clone(),
            call_id,
            approved: false,
            stop: false,
        })
        .await
        .unwrap();
    let events = until(&mut notices, finished).await;
    let end = events.last().unwrap();
    assert_eq!(end.payload["status"], "failed");
    assert!(
        end.payload["reason"]
            .as_str()
            .unwrap()
            .contains("not approved"),
        "{}",
        end.payload
    );
    assert!(!rig.repo.join("b").exists(), "nothing merged");
    daemon.shutdown().await;
}

/// An inline definition: a bad one is refused with the reason; a good one
/// runs, shows in the Pipelines view, and Cancel stops it at its gate.
#[tokio::test(flavor = "multi_thread")]
async fn inline_definitions_are_checked_and_a_run_can_be_cancelled() {
    let rig = Rig::new();
    let daemon = rig.daemon().await;
    let (client, mut notices) = Client::connect(&rig.socket, TOKEN, "test").await.unwrap();
    let id = rig.session(&client).await;
    let run = |definition: Value| proto::UiCommand {
        session_id: id.clone(),
        plugin: "pdh.pipeline".into(),
        command: "run".into(),
        args: json!({ "definition": definition, "repo": rig.repo, "input": "x" }),
    };
    let bad = client
        .call(run(json!({ "stage": [{ "id": "m", "kind": "merge" }] })))
        .await
        .unwrap();
    assert!(bad.to_string().contains("implement stage before"), "{bad}");
    let ok = client
        .call(run(json!({ "pipeline": { "name": "wait-here" }, "stage": [{ "id": "hold", "kind": "gate" }] })))
        .await
        .unwrap();
    assert!(ok.to_string().contains("started pipeline run"), "{ok}");
    let events = until(&mut notices, approval).await;
    let view = events
        .iter()
        .rev()
        .find(|e| e.topic == "ui.view.updated" && e.payload["plugin"] == "pdh.pipeline")
        .expect("the Pipelines view");
    assert_eq!(view.payload["region"], "global", "beside Tasks");
    let tree = view.payload["tree"].to_string();
    assert!(
        tree.contains("wait-here") && tree.contains("badges") && tree.contains("Cancel"),
        "{tree}"
    );
    let started = events
        .iter()
        .find(|e| e.topic == "pipeline.run.started")
        .unwrap();
    let run_id = started.payload["run"].as_str().unwrap().to_owned();
    client
        .call(proto::UiCommand {
            session_id: id.clone(),
            plugin: "pdh.pipeline".into(),
            command: "cancel".into(),
            args: json!({ "run": run_id }),
        })
        .await
        .unwrap();
    let events = until(&mut notices, finished).await;
    assert_eq!(events.last().unwrap().topic, "pipeline.run.cancelled");
    assert!(
        events
            .iter()
            .any(|e| e.topic == "tool.call.approval.resolved" && e.payload["approved"] == false),
        "the gate's approval is closed"
    );
    let attached = rig.attach(&client, &id).await;
    assert!(
        attached.pending_approvals.is_empty(),
        "nothing left to approve"
    );
    // A button in a session the daemon has closed (a finished subagent's,
    // or any session after a restart) loads it first instead of failing.
    client
        .call(proto::SessionClose {
            session_id: id.clone(),
        })
        .await
        .unwrap();
    let out = client
        .call(proto::UiCommand {
            session_id: id.clone(),
            plugin: "pdh.pipeline".into(),
            command: "open".into(),
            args: json!({ "session": id }),
        })
        .await
        .unwrap();
    assert_eq!(out["action"]["kind"], "open-session", "{out}");
    daemon.shutdown().await;
}

/// The global host's Run form (ADR 0038): the run is hosted by a new,
/// ordinary session in the repo ("Pipeline: <name>", top-level), so its
/// gate asks in that session's approval bar and the run finishes; the
/// host's view lists it under Runs with a link to that session.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_from_the_global_form_is_hosted_by_a_new_session_whose_gate_asks() {
    let rig = Rig::new();
    rig.pipeline("gated", "[[stage]]\nid = \"approve\"\nkind = \"gate\"\n");
    let daemon = rig.daemon().await;
    let (client, mut notices) = Client::connect(&rig.socket, TOKEN, "test").await.unwrap();
    let global = client
        .call(proto::SessionGlobal {})
        .await
        .unwrap()
        .session_id;
    rig.attach(&client, &global).await;
    let out = client
        .call(proto::UiCommand {
            session_id: global.clone(),
            plugin: "pdh.pipeline".into(),
            command: "run".into(),
            // `profile`: the scripted hosting profile instead of `coding`.
            args: json!({ "pipeline": "gated", "repo": rig.repo, "input": "ship it",
                          "profile": rig.profile }),
        })
        .await
        .unwrap();
    let run = out["run"]
        .as_str()
        .unwrap_or_else(|| panic!("{out}"))
        .to_owned();
    let host = out["session"].as_str().unwrap().to_owned();
    assert_ne!(host, global, "not the global host");
    assert!(
        out["note"].as_str().unwrap().contains("new session"),
        "{out}"
    );

    // An ordinary, visible, top-level session of yours.
    let listed = client.call(proto::SessionList {}).await.unwrap();
    let info = listed
        .iter()
        .find(|s| s.session_id == host)
        .expect("listed in the sidebar");
    assert_eq!(info.title.as_deref(), Some("Pipeline: gated"));
    assert!(info.parent.is_none(), "top-level");
    assert_eq!(info.turns, 0, "no model turn: it only hosts the run");

    // The host's view lists it with the way to its session.
    let events = until(&mut notices, |e| {
        e.session.to_string() == global
            && e.topic == "ui.view.updated"
            && e.payload["plugin"] == "pdh.pipeline"
            && e.payload["tree"].to_string().contains(run.as_str())
    })
    .await;
    let tree = events.last().unwrap().payload["tree"].to_string();
    assert!(tree.contains("Open the session running it"), "{tree}");
    assert!(tree.contains(host.as_str()), "{tree}");

    // Its gate asks in that session; approving finishes the run there.
    client
        .call(proto::SessionAttach {
            session_id: host.clone(),
            topics: Vec::new(),
            from_seq: Some(0),
            compact: false,
            env: Default::default(),
        })
        .await
        .unwrap();
    let events = until(&mut notices, |e| {
        e.session.to_string() == host && approval(e)
    })
    .await;
    let call_id = events.last().unwrap().payload["call_id"]
        .as_str()
        .unwrap()
        .to_owned();
    client
        .call(proto::ApprovalRespond {
            session_id: host.clone(),
            call_id,
            approved: true,
            stop: false,
        })
        .await
        .unwrap();
    let events = until(&mut notices, |e| {
        finished(e) && e.payload["run"] == run.as_str()
    })
    .await;
    let end = events.last().unwrap();
    assert_eq!(end.session.to_string(), host);
    assert_eq!(end.payload["status"], "ok", "{}", end.payload);
    daemon.shutdown().await;
}

/// A run from the global form whose new host can't start it (its profile
/// has no pipeline plugin): the reason comes back as a note (no run) and the
/// empty "Pipeline:
/// <name>" session is deleted again (sessions@1 `delete`).
#[tokio::test(flavor = "multi_thread")]
async fn a_global_form_run_that_fails_to_start_leaves_no_host_session() {
    let rig = Rig::new();
    rig.pipeline("gated", "[[stage]]\nid = \"approve\"\nkind = \"gate\"\n");
    let plain_dir = rig.home.path().join("plain");
    std::fs::create_dir_all(&plain_dir).unwrap();
    let plain = mock_profile(&plain_dir);
    let daemon = rig.daemon().await;
    let (client, _notices) = Client::connect(&rig.socket, TOKEN, "test").await.unwrap();
    let global = client
        .call(proto::SessionGlobal {})
        .await
        .unwrap()
        .session_id;
    rig.attach(&client, &global).await;
    let out = client
        .call(proto::UiCommand {
            session_id: global.clone(),
            plugin: "pdh.pipeline".into(),
            command: "run".into(),
            args: json!({ "pipeline": "gated", "repo": rig.repo, "input": "ship it",
                          "profile": plain }),
        })
        .await;
    // The form answers with a note (no run): the host's start failed.
    let out = out.unwrap();
    assert_eq!(
        out,
        json!({ "note": "session is not ready: no UI plugin pdh.pipeline" }),
        "the run should fail to start"
    );
    let error = out["note"].to_string();
    let listed = client.call(proto::SessionList {}).await.unwrap();
    let left: Vec<_> = listed
        .iter()
        .filter(|s| s.title.as_deref() == Some("Pipeline: gated"))
        .map(|s| s.session_id.clone())
        .collect();
    assert!(left.is_empty(), "host left behind: {left:?} ({error})");
    daemon.shutdown().await;
}

/// Retry: a run that failed at implement (the session's answer changed
/// nothing) shows as failed in another session's Pipelines view, whose Retry
/// goes to the hosting session. The implementing session is asked to carry
/// on, writes b, and the run goes on through check to the merge.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_run_retries_from_another_session_and_carries_on_in_the_same_session() {
    let rig = Rig::new();
    let fix = json!({ "tool_calls": [{ "name": "fs.write", "input": { "path": "b", "content": "good\n" } }] });
    write(
        &rig.repo.join(".pdh/lazy.json"),
        &json!({ "responses": [{ "text": "done (nothing written)" }, fix, { "text": "wrote b" }] })
            .to_string(),
    );
    sh(&rig.repo, "git add . && git commit -qm lazy");
    let lazy = scripted(rig.home.path(), "lazy");
    rig.pipeline(
        "once",
        &format!(
            "[[stage]]\nid = \"implement\"\nkind = \"implement\"\nprofile = {:?}\nprompt = \"{{{{input}}}}\"\n\n\
             [[stage]]\nid = \"check\"\nkind = \"check\"\n\n[[stage]]\nid = \"merge\"\nkind = \"merge\"\n",
            lazy.display().to_string()
        ),
    );
    let daemon = rig.daemon().await;
    let (client, mut notices) = Client::connect(&rig.socket, TOKEN, "test").await.unwrap();
    let host = rig.session(&client).await;
    rig.run(&client, &host, "once").await;
    let events = until(&mut notices, finished).await;
    let end = events.last().unwrap();
    assert_eq!(end.payload["status"], "failed", "{}", end.payload);
    assert!(
        end.payload["reason"]
            .as_str()
            .unwrap()
            .contains("made no changes"),
        "{}",
        end.payload
    );
    let run = end.payload["run"].as_str().unwrap().to_owned();
    let implementer = events
        .iter()
        .find(|e| e.topic == "pipeline.stage.started" && e.payload["stage"] == "implement")
        .unwrap()
        .payload["session"]
        .as_str()
        .unwrap()
        .to_owned();

    // Another session lists the run as failed, with Retry (its view from
    // when it mounted: replay its log from the start).
    let other = rig.session(&client).await;
    client
        .call(proto::SessionAttach {
            session_id: other.clone(),
            topics: Vec::new(),
            from_seq: Some(0),
            compact: false,
            env: Default::default(),
        })
        .await
        .unwrap();
    let events = until(&mut notices, |e| {
        e.session.to_string() == other
            && e.topic == "ui.view.updated"
            && e.payload["plugin"] == "pdh.pipeline"
            && e.payload["tree"].to_string().contains("Retry")
    })
    .await;
    let tree = events.last().unwrap().payload["tree"].to_string();
    assert!(tree.contains("once · failed"), "{tree}");
    let out = client
        .call(proto::UiCommand {
            session_id: other.clone(),
            plugin: "pdh.pipeline".into(),
            command: "retry".into(),
            args: json!({ "run": run, "session": host }),
        })
        .await
        .unwrap();
    assert!(out.to_string().contains("retrying"), "{out}");

    let events = until(&mut notices, |e| {
        finished(e) && e.payload["run"] == run.as_str()
    })
    .await;
    let end = events.last().unwrap();
    assert_eq!(end.payload["status"], "ok", "{}", end.payload);
    assert!(
        events
            .iter()
            .any(|e| e.topic == "pipeline.run.retried"
                && e.payload["resume"][0]["stage"] == "implement"),
        "implement is picked up, not started over"
    );
    let starts = events
        .iter()
        .filter(|e| e.topic == "pipeline.stage.started" && e.payload["stage"] == "implement")
        .map(|e| e.payload["session"].as_str().unwrap_or_default().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(
        starts,
        vec![implementer.clone()],
        "the same session carries on"
    );
    assert_eq!(
        std::fs::read_to_string(rig.repo.join("b")).unwrap(),
        "good\n",
        "merged"
    );
    daemon.shutdown().await;
}
