//! Codemax handback (ADR 0029) through the daemon: the implement model gets
//! stuck, the guard hands the turn to the plan model mid-turn, which either
//! finishes it or delegates back down. Both sides can be any provider.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use common::{FakeServer, dist, events_hydrated, mock_profile, sse, workspace};
use pdh_client::Client;
use pdh_client::pdh_protocol as proto;
use pdh_daemon::server::{Daemon, DaemonConfig, ServeOptions};
use pdh_kernel::Event;
use serde_json::{Value, json};
use tempfile::TempDir;

const TOKEN: &str = "test-token";

/// A model slot for the router's provider `name`.
enum Provider {
    /// The scripted model with these responses.
    Mock(Vec<Value>),
    /// The OpenAI-compatible plugin against a fake server.
    OpenAi(String),
}

struct Rig {
    home: TempDir,
    ws: TempDir,
    daemon: Option<Daemon>,
    client: Client,
    notices: pdh_client::Notices,
}

impl Rig {
    async fn new() -> Rig {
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
        let (client, notices) = Client::connect(&socket, TOKEN, "test").await.unwrap();
        Rig {
            home,
            ws: workspace("sample-repo"),
            daemon: Some(daemon),
            client,
            notices,
        }
    }

    /// A profile whose router has the providers `impl` and `plan`, with a
    /// catalog giving each a context window, and an optional compactor.
    fn profile(
        &self,
        implement: Provider,
        plan: Provider,
        windows: (u64, u64),
        compactor: bool,
    ) -> PathBuf {
        let d = dist().display().to_string();
        let base = std::fs::read_to_string(mock_profile(self.home.path())).unwrap();
        let start = base.find("[[plugin]]\nslot = \"model\"").unwrap();
        let end = start + base[start..].find("\n\n").unwrap();
        let slot = |name: &str, p: Provider| match p {
            Provider::Mock(responses) => {
                let fixture = format!(".pdh/{name}.json");
                std::fs::write(
                    self.ws.path().join(&fixture),
                    json!({ "responses": responses }).to_string(),
                )
                .unwrap();
                format!(
                    "[[plugin]]\nslot = \"{name}\"\nwasm = \"{d}/model-mock\"\nas = \"model-provider@1\"\nconfig = {{ fixture = \"{fixture}\", model = \"m\" }}\n"
                )
            }
            Provider::OpenAi(url) => format!(
                "[[plugin]]\nslot = \"{name}\"\nwasm = \"{d}/model-openai-compat\"\nas = \"model-provider@1\"\nenv = [\"PDH_TEST_API_KEY\"]\nconfig = {{ base_url = \"{url}/v1\", model = \"m\", api_key_env = \"PDH_TEST_API_KEY\" }}\n"
            ),
        };
        let mut models = format!(
            "[[plugin]]\nslot = \"model\"\nnative = \"router\"\nconfig = {{ models = [\"impl\", \"lead\"] }}\n\n{}\n{}\n",
            slot("impl", implement),
            slot("lead", plan)
        );
        models += &format!(
            "[[plugin]]\nslot = \"catalog\"\nwasm = \"{d}/catalog\"\nconfig = {{ models = [{{ provider = \"impl\", model = \"m\", context_window = {} }}, {{ provider = \"lead\", model = \"m\", context_window = {} }}] }}\n",
            windows.0, windows.1
        );
        if compactor {
            models += &format!(
                "\n[[plugin]]\nslot = \"compactor\"\nwasm = \"{d}/compactor\"\nconfig = {{ strategy = \"truncate\", threshold = 0.5, keep_messages = 2 }}\n"
            );
        }
        let path = self.home.path().join("codemax.toml");
        std::fs::write(&path, format!("{}{models}{}", &base[..start], &base[end..])).unwrap();
        path
    }

    /// A codemax session in auto mode (past planning), one turn, its log.
    async fn run(&mut self, profile: PathBuf, prompt: &str) -> PathBuf {
        self.run_turns(profile, prompt, 1).await
    }

    /// Like [`Rig::run`], waiting for `turns` turns (queued reviews and
    /// fixes run after the first).
    async fn run_turns(&mut self, profile: PathBuf, prompt: &str, turns: usize) -> PathBuf {
        self.client
            .call(proto::SettingsGeneral {
                general: json!({ "codemax": { "plan": "lead/m", "implement": "impl/m" } }),
            })
            .await
            .unwrap();
        let created = self
            .client
            .call(proto::SessionCreate {
                profile,
                workspace: self.ws.path().to_owned(),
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
        self.client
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
        self.client
            .call(proto::SessionAttach {
                session_id: id.clone(),
                topics: Vec::new(),
                from_seq: None,
                compact: false,
                env: Default::default(),
            })
            .await
            .unwrap();
        self.client
            .call(proto::TurnSubmit {
                session_id: id,
                text: prompt.into(),
                images: Vec::new(),
                when: None,
            })
            .await
            .unwrap();
        let log = created.log.clone();
        let mut seen = Vec::new();
        let mut ended = 0;
        loop {
            let Ok(notice) =
                tokio::time::timeout(Duration::from_secs(60), self.notices.recv()).await
            else {
                panic!("the turn never ended: {seen:#?}");
            };
            if let Some(proto::Notice::Event { event, .. }) = notice {
                let tail = event.payload.to_string();
                seen.push(format!("{} {}", event.topic, &tail[..tail.len().min(300)]));
                if matches!(
                    event.topic.as_str(),
                    "session.turn.finished" | "session.turn.failed"
                ) {
                    ended += 1;
                    if ended == turns {
                        break;
                    }
                }
            }
        }
        // What the guard logs after the turn, then a flushed log.
        tokio::time::sleep(Duration::from_millis(500)).await;
        if let Some(d) = self.daemon.take() {
            d.shutdown().await;
        }
        log
    }

    fn ledger(&self) -> Vec<Value> {
        let path = self
            .home
            .path()
            .join("data/pdh.codemax-guard/handbacks.jsonl");
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

fn topics(events: &[Event]) -> Vec<String> {
    events.iter().map(|e| e.topic.clone()).collect()
}

fn of<'a>(events: &'a [Event], topic: &str) -> Vec<&'a Value> {
    events
        .iter()
        .filter(|e| e.topic == topic)
        .map(|e| &e.payload)
        .collect()
}

fn routed(events: &[Event]) -> Vec<String> {
    of(events, "model.routed")
        .iter()
        .map(|p| p["provider"].as_str().unwrap().to_owned())
        .collect()
}

fn missing_read() -> Value {
    json!({ "text": "Reading it.", "tool_calls": [{ "name": "fs.read", "input": { "path": "nope.sh" } }] })
}

fn text(t: &str) -> Value {
    json!({ "text": t })
}

/// The view's messages in the first request routed to `provider`.
fn first_request_to(events: &[Event], provider: &str) -> Value {
    let i = events
        .iter()
        .position(|e| e.topic == "model.request" && e.payload["provider"] == provider)
        .unwrap();
    events[i].payload["messages"].clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stuck_implementer_hands_the_turn_to_the_planner_which_finishes_it() {
    let mut rig = Rig::new().await;
    let implement = Provider::Mock(vec![
        missing_read(),
        missing_read(),
        missing_read(),
        text("never asked"),
    ]);
    let mut plan = vec![text("unused"); 3];
    plan.push(json!({ "text": "Let me read the real file.", "tool_calls": [{ "name": "fs.read", "input": { "path": "calc.sh" } }] }));
    plan.push(text("Fixed by the planner."));
    let profile = rig.profile(implement, Provider::Mock(plan), (100_000, 100_000), false);
    let log = rig.run(profile, "Fix the failing test").await;
    let events = events_hydrated(&log);

    assert_eq!(routed(&events), ["impl", "impl", "impl", "lead", "lead"]);
    let escalated = of(&events, "codemax.escalated");
    assert_eq!(escalated.len(), 1);
    assert_eq!(escalated[0]["signal"], "repeat");
    let handoff = of(&events, "codemax.handoff");
    assert_eq!(handoff[0]["to"], "plan");
    // The planner saw the brief, built from the log.
    let seen = first_request_to(&events, "lead").to_string();
    assert!(
        seen.contains("[Codemax handback]") && seen.contains("Fix the failing test"),
        "{seen}"
    );
    // The override is cleared when the turn ends.
    let selected: Vec<&Value> = of(&events, "model.selected")
        .into_iter()
        .filter(|p| p["by"] == "codemax")
        .collect();
    assert_eq!(selected.len(), 2, "{selected:?}");
    assert_eq!(selected[0]["provider"], "lead");
    assert_eq!(selected[1]["cleared"], true);
    let answer = of(&events, "session.assistant").last().unwrap()["text"].clone();
    assert_eq!(answer, "Fixed by the planner.");

    let turn = of(&events, "codemax.turn");
    assert_eq!(turn.len(), 1);
    assert_eq!(turn[0]["finished_by"], "planner");
    assert_eq!(turn[0]["implement"], "impl/m");
    assert_eq!(turn[0]["handbacks"][0]["signal"], "repeat");
    let ledger = rig.ledger();
    assert_eq!(ledger.len(), 1);
    assert_eq!(ledger[0]["finished_by"], "planner");
    assert!(ledger[0]["session"].as_str().is_some_and(|s| !s.is_empty()));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_planner_can_hand_a_narrower_instruction_back_down() {
    let mut rig = Rig::new().await;
    let mut implement = vec![
        missing_read(),
        missing_read(),
        missing_read(),
        text("unused"),
    ];
    implement.push(json!({ "text": "Reading calc.sh as told.", "tool_calls": [{ "name": "fs.read", "input": { "path": "calc.sh" } }] }));
    implement.push(text("Done by the implementer."));
    let mut plan = vec![text("unused"); 3];
    plan.push(json!({ "text": "Wrong file.", "tool_calls": [{ "name": "codemax.delegate", "input": { "instructions": "Read calc.sh, not nope.sh." } }] }));
    let profile = rig.profile(
        Provider::Mock(implement),
        Provider::Mock(plan),
        (100_000, 100_000),
        false,
    );
    let log = rig.run(profile, "Fix the failing test").await;
    let events = events_hydrated(&log);

    assert_eq!(
        routed(&events),
        ["impl", "impl", "impl", "lead", "impl", "impl"]
    );
    assert_eq!(
        of(&events, "codemax.delegated")[0]["instructions"],
        "Read calc.sh, not nope.sh."
    );
    let seen = events
        .iter()
        .filter(|e| e.topic == "model.request" && e.payload["provider"] == "impl")
        .nth(3)
        .unwrap()
        .payload["messages"]
        .to_string();
    assert!(seen.contains("Read calc.sh, not nope.sh."), "{seen}");
    let answer = of(&events, "session.assistant").last().unwrap()["text"].clone();
    assert_eq!(answer, "Done by the implementer.");
    let turn = of(&events, "codemax.turn");
    assert_eq!(turn[0]["finished_by"], "implementer");
    assert_eq!(turn[0]["delegated"], 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_scripted_implementer_hands_to_an_openai_compatible_planner_that_answers_its_tool_calls()
{
    let mut rig = Rig::new().await;
    let server = FakeServer::start(vec![sse::openai_text("Planner here: done.", None)]).await;
    let implement = Provider::Mock(vec![missing_read(), missing_read(), missing_read()]);
    let profile = rig.profile(
        implement,
        Provider::OpenAi(server.url.clone()),
        (100_000, 100_000),
        false,
    );
    let log = rig.run(profile, "Fix the failing test").await;
    let events = events_hydrated(&log);

    assert_eq!(routed(&events), ["impl", "impl", "impl", "lead"]);
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let body = requests[0].body.to_string();
    // The scripted model's tool calls and their results, in OpenAI's shape.
    let call_id = of(&events, "tool.call.requested")[0]["call_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        body.contains(&call_id) && body.contains("\"tool_calls\""),
        "{body}"
    );
    assert!(body.contains("\"role\":\"tool\""), "{body}");
    assert!(body.contains("[Codemax handback]"), "{body}");
    assert_eq!(of(&events, "codemax.turn")[0]["finished_by"], "planner");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_openai_compatible_implementer_hands_to_a_scripted_planner() {
    let mut rig = Rig::new().await;
    let read = |id: &str| sse::openai_tool_call(id, "fs.read", json!({ "path": "nope.sh" }));
    let server = FakeServer::start(vec![read("call_1"), read("call_2"), read("call_3")]).await;
    let mut plan = vec![text("unused"); 3];
    plan.push(text("The scripted planner finished."));
    let profile = rig.profile(
        Provider::OpenAi(server.url.clone()),
        Provider::Mock(plan),
        (100_000, 100_000),
        false,
    );
    let log = rig.run(profile, "Fix the failing test").await;
    let events = events_hydrated(&log);

    assert_eq!(routed(&events), ["impl", "impl", "impl", "lead"]);
    assert_eq!(server.requests().len(), 3);
    let seen = first_request_to(&events, "lead").to_string();
    assert!(
        seen.contains("call_3") && seen.contains("[Codemax handback]"),
        "{seen}"
    );
    let answer = of(&events, "session.assistant").last().unwrap()["text"].clone();
    assert_eq!(answer, "The scripted planner finished.");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_switch_to_a_smaller_window_compacts_before_the_planner_is_asked() {
    let mut rig = Rig::new().await;
    let implement = Provider::Mock(vec![missing_read(), missing_read(), missing_read()]);
    let plan = Provider::Mock(vec![text("Planner done."); 12]);
    // The implementer's window is roomy; the planner's is small.
    let profile = rig.profile(implement, plan, (1_000_000, 400), true);
    let log = rig.run(profile, "Fix the failing test").await;
    let events = events_hydrated(&log);
    let at = |pred: &dyn Fn(&Event) -> bool| events.iter().position(pred);
    // The first compaction: none while the implementer's window held.
    let compacted = at(&|e| e.topic == "context.compacted").expect("compacted");
    let handoff = at(&|e| e.topic == "codemax.handoff").unwrap();
    let asked = at(&|e| e.topic == "model.request" && e.payload["provider"] == "lead").unwrap();
    assert!(
        handoff < compacted && compacted < asked,
        "{:?}",
        topics(&events)
    );
}

fn write(path: &str, content: &str) -> Value {
    json!({ "text": "Writing it.", "tool_calls": [{ "name": "fs.write", "input": { "path": path, "content": content } }] })
}

fn verdict(v: &str, findings: Value) -> Value {
    text(&format!(
        "Checked.\n```json\n{}\n```",
        json!({ "verdict": v, "findings": findings })
    ))
}

fn users(events: &[Event]) -> Vec<String> {
    of(events, "session.user")
        .iter()
        .map(|p| p["text"].as_str().unwrap_or_default().to_owned())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_implemented_turn_is_reviewed_on_the_review_model_and_approved() {
    let mut rig = Rig::new().await;
    let implement = vec![write("notes.md", "hi\n"), text("Wrote notes.md.")];
    let mut lead = vec![text("unused"); 2];
    lead.push(verdict("approve", json!([])));
    let profile = rig.profile(
        Provider::Mock(implement),
        Provider::Mock(lead),
        (100_000, 100_000),
        false,
    );
    let log = rig.run_turns(profile, "Add notes.md", 2).await;
    let events = events_hydrated(&log);

    let asked = users(&events);
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert!(
        asked[1].starts_with("[Codemax review, round 1 of 2]"),
        "{}",
        asked[1]
    );
    assert!(asked[1].contains("Files changed: notes.md"), "{}", asked[1]);
    assert_eq!(routed(&events), ["impl", "impl", "lead"]);
    let reviewed = of(&events, "codemax.reviewed");
    assert_eq!(reviewed.len(), 1);
    assert_eq!(
        (reviewed[0]["verdict"].as_str(), reviewed[0]["of"].as_u64()),
        (Some("approve"), Some(1))
    );
    let selected: Vec<&Value> = of(&events, "model.selected")
        .into_iter()
        .filter(|p| p["by"] == "codemax")
        .collect();
    assert_eq!(selected[0]["purpose"], "review");
    assert_eq!(selected.last().unwrap()["cleared"], true);
    // One record for the implemented turn, one ledger line for the review.
    assert_eq!(of(&events, "codemax.turn").len(), 1);
    let ledger = rig.ledger();
    assert_eq!(ledger.len(), 2, "{ledger:?}");
    assert_eq!(
        (ledger[1]["kind"].as_str(), ledger[1]["verdict"].as_str()),
        (Some("review"), Some("approve"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_review_asking_for_changes_sends_them_to_the_implementer_then_approves() {
    let mut rig = Rig::new().await;
    let implement = vec![
        write("notes.md", "hi\n"),
        text("Wrote notes.md."),
        text("unused"),
        write("notes.md", "hello\n"),
        text("Fixed the greeting."),
    ];
    let mut lead = vec![text("unused"); 2];
    lead.push(verdict(
        "changes",
        json!([{ "file": "notes.md", "line": 1, "text": "say hello, not hi" }]),
    ));
    lead.extend(vec![text("unused"); 2]);
    lead.push(verdict("approve", json!([])));
    let profile = rig.profile(
        Provider::Mock(implement),
        Provider::Mock(lead),
        (100_000, 100_000),
        false,
    );
    let log = rig.run_turns(profile, "Add notes.md", 4).await;
    let events = events_hydrated(&log);

    let asked = users(&events);
    assert_eq!(asked.len(), 4, "{asked:?}");
    assert!(
        asked[2].contains("- notes.md:1: say hello, not hi"),
        "{}",
        asked[2]
    );
    assert!(
        asked[3].starts_with("[Codemax review, round 2 of 2]"),
        "{}",
        asked[3]
    );
    assert_eq!(
        routed(&events),
        ["impl", "impl", "lead", "impl", "impl", "lead"]
    );
    let verdicts: Vec<&str> = of(&events, "codemax.reviewed")
        .iter()
        .map(|p| p["verdict"].as_str().unwrap())
        .collect();
    assert_eq!(verdicts, ["changes", "approve"]);
    assert_eq!(
        std::fs::read_to_string(rig.ws.path().join("notes.md")).unwrap(),
        "hello\n"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_blocked_review_stops_and_leaves_the_findings_with_the_user() {
    let mut rig = Rig::new().await;
    let implement = vec![write("notes.md", "hi\n"), text("Wrote notes.md.")];
    let mut lead = vec![text("unused"); 2];
    lead.push(verdict(
        "block",
        json!([{ "text": "the plan asked for README.md" }]),
    ));
    let profile = rig.profile(
        Provider::Mock(implement),
        Provider::Mock(lead),
        (100_000, 100_000),
        false,
    );
    let log = rig.run_turns(profile, "Add notes.md", 2).await;
    // Nothing else is queued after a block.
    let events = events_hydrated(&log);
    assert_eq!(users(&events).len(), 2);
    assert_eq!(of(&events, "codemax.queued").len(), 1);
    let reviewed = of(&events, "codemax.reviewed");
    assert_eq!(reviewed[0]["verdict"], "block");
    assert_eq!(
        reviewed[0]["findings"][0]["text"],
        "the plan asked for README.md"
    );
    let answer = of(&events, "session.assistant").last().unwrap()["text"].clone();
    assert!(
        answer.as_str().unwrap().contains("README.md"),
        "the user sees the findings: {answer}"
    );
}
