//! ADR 0031 decision 5 against the fake `claude`: one process per model, a
//! swap to another model and back reuses the first process (caught up with
//! one message), a resume reseeds and says why, and output tokens settle
//! from `result`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{Value, json};

struct Plugin {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next: u64,
    /// `host.emit` notifications seen so far.
    emitted: Vec<Value>,
}

impl Plugin {
    fn start(journal: &std::path::Path) -> Self {
        Self::start_with(journal, &["--fake-plain"])
    }

    fn start_with(journal: &std::path::Path, extra: &[&str]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_model-claude-sdk"))
            .env("FAKE_CLAUDE_LOG", journal)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut p = Self {
            child,
            stdin,
            stdout,
            next: 1,
            emitted: Vec::new(),
        };
        p.call(
            "initialize",
            json!({ "config": { "claude_bin": env!("CARGO_BIN_EXE_fake-claude"),
                                "model": "opus", "extra_args": extra },
                    "label": "claude-plan" }),
        );
        p
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        let msg = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(self.stdin, "{msg}").unwrap();
        self.stdin.flush().unwrap();
        loop {
            let mut line = String::new();
            assert!(
                self.stdout.read_line(&mut line).unwrap() > 0,
                "plugin exited"
            );
            let v: Value = serde_json::from_str(&line).unwrap();
            if v["method"] == "host.emit" {
                self.emitted.push(v["params"].clone());
            } else if v["id"] == id {
                assert!(v["error"].is_null(), "{v}");
                return v["result"].clone();
            }
        }
    }

    fn complete(&mut self, model: &str, history: &[Value]) -> Value {
        let mut messages = vec![
            json!({ "role": "system", "content": [{ "type": "text", "text": "You are PDH." }] }),
        ];
        messages.extend(history.iter().cloned());
        self.call(
            "service.call",
            json!({ "service": "model@1", "method": "complete",
                    "args": { "model": model, "messages": messages, "tools": [] } }),
        )
    }

    /// A compactor summary request: the conversation plus one instruction.
    fn compact(&mut self, model: &str, history: &[Value], instruction: &str) -> Value {
        let mut messages = vec![
            json!({ "role": "system", "content": [{ "type": "text", "text": "You are PDH." }] }),
        ];
        messages.extend(history.iter().cloned());
        messages.push(user(instruction));
        self.call(
            "service.call",
            json!({ "service": "model@1", "method": "complete",
                    "args": { "model": model, "messages": messages, "tools": [], "purpose": "compaction" } }),
        )
    }

    fn restarts(&self) -> Vec<Value> {
        self.emitted
            .iter()
            .filter(|e| e["topic"] == "model.provider.restarted")
            .map(|e| e["payload"].clone())
            .collect()
    }
}

impl Drop for Plugin {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

fn user(text: &str) -> Value {
    json!({ "role": "user", "content": [{ "type": "text", "text": text }] })
}

fn assistant(text: &str) -> Value {
    json!({ "role": "assistant", "content": [{ "type": "text", "text": text }] })
}

fn journal(path: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn a_swap_and_back_reuses_the_first_process() {
    let dir = tempfile::TempDir::new().unwrap();
    let log = dir.path().join("claude.log");
    let mut p = Plugin::start(&log);

    let mut history = vec![user("plan it")];
    let r = p.complete("opus", &history);
    assert_eq!(r["text"], "ok opus 1");
    // Output tokens settle from `result` (7), not the stream's first 1.
    assert_eq!(r["usage"]["output_tokens"], 7);
    history.push(assistant("ok opus 1"));

    // Codemax hands the turn to another model: its own process, seeded.
    history.push(user("implement it"));
    let r = p.complete("sonnet", &history);
    assert_eq!(r["text"], "ok sonnet 1");
    history.push(assistant("ok sonnet 1"));
    assert_eq!(p.restarts().len(), 1);
    assert_eq!(p.restarts()[0]["reason"], "model_swap");
    assert!(p.restarts()[0]["seeded_tokens"].as_u64().unwrap() > 0);

    // And back: the opus process again, caught up in one message.
    history.push(user("review it"));
    let r = p.complete("opus", &history);
    assert_eq!(r["text"], "ok opus 2", "the first process, its second turn");
    assert_eq!(p.restarts().len(), 1, "no new restart");
    let lines = journal(&log);
    let starts: Vec<&String> = lines.iter().filter(|l| l.starts_with("start ")).collect();
    assert_eq!(starts, ["start opus", "start sonnet"]);
    let caught_up = lines.iter().rfind(|l| l.starts_with("user opus ")).unwrap();
    assert!(
        caught_up.contains("Another model worked on this session"),
        "{caught_up}"
    );
    assert!(
        caught_up.contains("ok sonnet 1") && caught_up.contains("review it"),
        "{caught_up}"
    );
}

#[test]
fn a_compaction_request_runs_aside_and_leaves_the_session_process_alone() {
    let dir = tempfile::TempDir::new().unwrap();
    let log = dir.path().join("claude.log");
    let mut p = Plugin::start(&log);

    let mut history = vec![user("plan it")];
    assert_eq!(p.complete("opus", &history)["text"], "ok opus 1");
    history.push(assistant("ok opus 1"));

    // The summary comes from a process of its own, seeded, not a restart.
    let r = p.compact(
        "opus",
        &history,
        "[Compaction request] summarize the first 1 messages",
    );
    assert_eq!(r["text"], "ok opus 1", "a new process's first answer");
    assert!(p.restarts().is_empty(), "{:?}", p.restarts());
    let response = p
        .emitted
        .iter()
        .rfind(|e| e["topic"] == "model.response")
        .unwrap();
    assert_eq!(response["payload"]["purpose"], "compaction");
    let lines = journal(&log);
    let aside = lines.iter().rfind(|l| l.starts_with("user opus ")).unwrap();
    assert!(
        aside.contains("Conversation so far") && aside.contains("[Compaction request]"),
        "{aside}"
    );

    // The session's process goes on where it was.
    history.push(user("go on"));
    assert_eq!(p.complete("opus", &history)["text"], "ok opus 2");
    assert!(p.restarts().is_empty());
    let starts = journal(&log)
        .into_iter()
        .filter(|l| l.starts_with("start "))
        .count();
    assert_eq!(starts, 2, "the session's process and the one aside");
}

/// ADR 0035: each rate_limit_event becomes model.plan_limits.
#[test]
fn plan_limits_are_emitted() {
    let dir = tempfile::TempDir::new().unwrap();
    let mut p = Plugin::start_with(
        &dir.path().join("claude.log"),
        &["--fake-plain", "--fake-limits"],
    );
    p.complete("opus", &[user("hi")]);
    p.complete("opus", &[user("hi"), assistant("ok opus 1"), user("again")]);
    let limits: Vec<&Value> = p
        .emitted
        .iter()
        .filter(|e| e["topic"] == "model.plan_limits")
        .map(|e| &e["payload"])
        .collect();
    assert_eq!(limits.len(), 2, "one per event");
    let five = |v: &Value| {
        v["limits"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["type"] == "five_hour")
            .unwrap()["utilization"]
            .as_f64()
            .unwrap()
    };
    assert!((five(limits[0]) - 0.1).abs() < 1e-9 && (five(limits[1]) - 0.2).abs() < 1e-9);
    assert_eq!(limits[1]["status"], "allowed_warning");
}

#[test]
fn a_fresh_plugin_with_history_reseeds_as_a_resume_with_big_results_cut() {
    let dir = tempfile::TempDir::new().unwrap();
    let log = dir.path().join("claude.log");
    let mut p = Plugin::start(&log);
    let big = "x".repeat(10_000);
    let history = vec![
        user("read it"),
        json!({ "role": "assistant", "content": [{ "type": "tool_call", "call_id": "c1", "name": "fs.read", "input": { "path": "a" } }] }),
        json!({ "role": "tool", "content": [{ "type": "tool_result", "call_id": "c1", "output": big }] }),
        assistant("read"),
        user("go on"),
    ];
    let r = p.complete("opus", &history);
    assert_eq!(r["text"], "ok opus 1");
    let restarts = p.restarts();
    assert_eq!(restarts.len(), 1);
    assert_eq!(restarts[0]["reason"], "resume");
    // The old turn's 10 KB result was cut to 2,000 bytes in the seed.
    assert!(
        restarts[0]["seeded_tokens"].as_u64().unwrap() < 1_000,
        "{}",
        restarts[0]
    );
    let seed = journal(&log)
        .into_iter()
        .find(|l| l.starts_with("user opus "))
        .unwrap();
    assert!(seed.contains("more bytes cut"), "{seed}");
}
