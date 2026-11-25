//! The guard's fold (docs/adr/0029, decision 2): plain Rust over log events,
//! tested on the host. `Guard::apply` takes one event at a time, in log
//! order, and returns an [`Escalation`] when a friction signal fires in a
//! turn the implement model drives.

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

/// Topics the fold reads (the manifest subscribes to the same ones).
pub const TOPICS: &[&str] = &[
    "session.user",
    "session.assistant",
    "session.turn.finished",
    "session.turn.failed",
    "session.turn.cancelled",
    "model.routed",
    "tool.call.requested",
    "tool.call.finished",
    "codemax.escalated",
];

/// What the user configured (`[codemax.friction]`, ADR 0029 decision 7).
/// A threshold of `None` turns its signal off.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// `provider/model` of the implement model; `None` watches every model.
    pub implement: Option<String>,
    pub max_steps: u64,
    pub max_handbacks: u32,
    pub repeat: Option<u32>,
    pub churn_edits: Option<u32>,
    pub churn_revert: bool,
    pub same_failure: Option<u32>,
    pub error_streak: Option<u32>,
    pub budget: Option<f64>,
    pub asked: bool,
    pub check_commands: Vec<String>,
}

const CHECK_COMMANDS: &[&str] = &[
    "cargo ", "just ", "make", "npm test", "npm run", "pnpm ", "yarn ", "pytest", "go test",
    "bun test",
];

impl Default for Config {
    fn default() -> Self {
        Config::from_json(&Value::Null)
    }
}

impl Config {
    /// The sensitivity preset, then each threshold set by hand on top. A
    /// threshold of 0 (or `false`) turns its signal off.
    pub fn from_json(v: &Value) -> Config {
        // (repeat, churn_edits, same_failure, error_streak, budget)
        let preset = match v["sensitivity"].as_str() {
            Some("low") => (4, 8, 4, 7, 0.85),
            Some("high") => (2, 4, 2, 3, 0.5),
            _ => (3, 6, 3, 5, 0.7),
        };
        let count = |key: &str, default: u32| -> Option<u32> {
            match &v[key] {
                Value::Bool(false) => None,
                Value::Number(n) => n.as_u64().filter(|n| *n > 0).map(|n| n as u32),
                _ => Some(default),
            }
        };
        let budget = match &v["budget"] {
            Value::Bool(false) => None,
            Value::Number(n) => n.as_f64().filter(|b| *b > 0.0),
            _ => Some(preset.4),
        };
        let implement = v["implement"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let check_commands = match v["check_commands"].as_array() {
            Some(list) => list
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            None => CHECK_COMMANDS.iter().map(|s| (*s).to_owned()).collect(),
        };
        Config {
            implement,
            max_steps: v["max_steps"].as_u64().filter(|n| *n > 0).unwrap_or(40),
            max_handbacks: v["max_handbacks"].as_u64().map_or(2, |n| n as u32),
            repeat: count("repeat", preset.0),
            churn_edits: count("churn_edits", preset.1),
            churn_revert: v["churn_revert"].as_bool().unwrap_or(true),
            same_failure: count("same_failure", preset.2),
            error_streak: count("error_streak", preset.3),
            budget,
            asked: v["asked"].as_bool().unwrap_or(true),
            check_commands,
        }
    }
}

/// A signal that fired: logged as `codemax.escalated`.
#[derive(Debug, Clone, PartialEq)]
pub struct Escalation {
    /// The turn's number in the session (1 for the first).
    pub turn: u64,
    pub signal: &'static str,
    pub evidence: Value,
    /// Implementer steps used in the turn so far.
    pub step: u64,
    /// Seq of the event that fired it; a logged escalation carries it, so a
    /// refold doesn't log it twice.
    pub at: u64,
}

impl Escalation {
    pub fn payload(&self) -> Value {
        json!({
            "turn": self.turn,
            "signal": self.signal,
            "evidence": self.evidence,
            "step": self.step,
            "at": self.at,
        })
    }
}

/// One edit's change to one file, as trimmed text removed and added.
#[derive(Debug, Clone, PartialEq)]
struct Change {
    path: String,
    removed: String,
    added: String,
}

#[derive(Debug, Default)]
struct Turn {
    number: u64,
    steps: u64,
    fired: u32,
    budget_fired: bool,
    /// call_id → (name, input, watched)
    calls: HashMap<String, (String, Value, bool)>,
    /// (name, input hash, result hash) → times, since the last edit
    results: HashMap<(String, u64, u64), u32>,
    changes: Vec<Change>,
    edits_since_pass: HashMap<String, u32>,
    failures: HashMap<u64, u32>,
    errors: Vec<String>,
}

impl Turn {
    /// After a handback the implementer starts over (decision 5).
    fn reset_counters(&mut self) {
        self.results.clear();
        self.changes.clear();
        self.edits_since_pass.clear();
        self.failures.clear();
        self.errors.clear();
    }
}

#[derive(Debug)]
pub struct Guard {
    cfg: Config,
    turns: u64,
    turn: Option<Turn>,
    /// Whether the model driving now is the implement model.
    implementer: bool,
    /// `at` of every escalation already in the log.
    logged: HashSet<u64>,
}

impl Guard {
    pub fn new(cfg: Config) -> Guard {
        let implementer = cfg.implement.is_none();
        Guard {
            cfg,
            turns: 0,
            turn: None,
            implementer,
            logged: HashSet::new(),
        }
    }

    /// The open turn's number, if a turn is running.
    pub fn open_turn(&self) -> Option<u64> {
        self.turn.as_ref().map(|t| t.number)
    }

    /// Whether an escalation fired at `at` is already in the log.
    pub fn is_logged(&self, at: u64) -> bool {
        self.logged.contains(&at)
    }

    /// Records an escalation this plugin just logged (its own events never
    /// come back to it live).
    pub fn mark_logged(&mut self, at: u64) {
        self.logged.insert(at);
    }

    pub fn status(&self) -> Value {
        match &self.turn {
            Some(t) => json!({
                "turn": t.number,
                "steps": t.steps,
                "fired": t.fired,
                "watching": self.watching(t),
                "implementer": self.implementer,
            }),
            None => json!({ "turn": null, "turns": self.turns }),
        }
    }

    fn watching(&self, t: &Turn) -> bool {
        t.fired < self.cfg.max_handbacks
    }

    /// One event `{seq, topic, payload}`.
    pub fn apply(&mut self, e: &Value) -> Option<Escalation> {
        let seq = e["seq"].as_u64().unwrap_or(0);
        let p = &e["payload"];
        match e["topic"].as_str()? {
            "codemax.escalated" => {
                if let Some(at) = p["at"].as_u64() {
                    self.logged.insert(at);
                }
                None
            }
            "session.user" => {
                self.turns += 1;
                self.turn = Some(Turn {
                    number: self.turns,
                    ..Turn::default()
                });
                None
            }
            "session.turn.finished" | "session.turn.failed" | "session.turn.cancelled" => {
                self.turn = None;
                None
            }
            "model.routed" => {
                if let Some(want) = &self.cfg.implement {
                    let got = format!(
                        "{}/{}",
                        p["provider"].as_str().unwrap_or(""),
                        p["model"].as_str().unwrap_or("")
                    );
                    self.implementer = &got == want;
                }
                None
            }
            "session.assistant" => self.step(seq),
            "tool.call.requested" => self.requested(seq, p),
            "tool.call.finished" => self.finished(seq, p),
            _ => None,
        }
    }

    fn fire(&mut self, signal: &'static str, evidence: Value, at: u64) -> Option<Escalation> {
        let t = self.turn.as_mut()?;
        t.fired += 1;
        t.reset_counters();
        Some(Escalation {
            turn: t.number,
            signal,
            evidence,
            step: t.steps,
            at,
        })
    }

    fn step(&mut self, seq: u64) -> Option<Escalation> {
        let (implementer, max_steps, budget) =
            (self.implementer, self.cfg.max_steps, self.cfg.budget);
        let t = self.turn.as_mut()?;
        if !implementer {
            return None;
        }
        t.steps += 1;
        let share = budget?;
        let limit = ((share * max_steps as f64).ceil() as u64).max(1);
        if t.budget_fired || t.steps < limit || t.fired >= self.cfg.max_handbacks {
            return None;
        }
        t.budget_fired = true;
        let evidence = json!({ "steps": t.steps, "max_steps": max_steps, "share": share });
        self.fire("budget", evidence, seq)
    }

    fn requested(&mut self, seq: u64, p: &Value) -> Option<Escalation> {
        let watched = self.implementer;
        let asked = self.cfg.asked;
        let t = self.turn.as_mut()?;
        let name = p["name"].as_str().unwrap_or("").to_owned();
        let id = p["call_id"].as_str().unwrap_or("").to_owned();
        let input = p["input"].clone();
        t.calls.insert(id, (name.clone(), input.clone(), watched));
        if !watched || !self.watching_open() {
            return None;
        }
        if asked && name == "codemax.escalate" {
            let why = input["why"].as_str().unwrap_or("").to_owned();
            return self.fire("asked", json!({ "why": why }), seq);
        }
        None
    }

    fn watching_open(&self) -> bool {
        self.turn.as_ref().is_some_and(|t| self.watching(t))
    }

    fn finished(&mut self, seq: u64, p: &Value) -> Option<Escalation> {
        let id = p["call_id"].as_str().unwrap_or("");
        let (name, input, watched) = self.turn.as_mut()?.calls.remove(id)?;
        if !watched || !self.watching_open() || name == "codemax.escalate" {
            return None;
        }
        let status = p["status"].as_str().unwrap_or("error");
        let result = if p.get("output").is_some_and(|o| !o.is_null()) {
            &p["output"]
        } else {
            &p["message"]
        };
        // The first signal to fire hands back.
        let fired = self
            .error_streak(&name, status, result)
            .or_else(|| self.repeat(&name, &input, status, result))
            .or_else(|| self.churn(&name, &input, status))
            .or_else(|| self.check(&name, &input, status, result));
        let (signal, evidence) = fired?;
        self.fire(signal, evidence, seq)
    }

    fn error_streak(
        &mut self,
        name: &str,
        status: &str,
        result: &Value,
    ) -> Option<(&'static str, Value)> {
        let limit = self.cfg.error_streak;
        let t = self.turn.as_mut()?;
        if !matches!(status, "error" | "blocked") {
            t.errors.clear();
            return None;
        }
        t.errors.push(name.to_owned());
        let limit = limit?;
        (t.errors.len() as u32 >= limit).then(|| {
            let evidence = json!({ "calls": t.errors, "last_error": tail(&text(result), 12) });
            ("error_streak", evidence)
        })
    }

    fn repeat(
        &mut self,
        name: &str,
        input: &Value,
        status: &str,
        result: &Value,
    ) -> Option<(&'static str, Value)> {
        let limit = self.cfg.repeat?;
        let t = self.turn.as_mut()?;
        let key = (
            name.to_owned(),
            hash(&input.to_string()),
            hash(&format!("{status}{result}")),
        );
        let times = t.results.entry(key).or_insert(0);
        *times += 1;
        (*times >= limit).then(|| {
            let evidence = json!({
                "tool": name,
                "input": clip(&input.to_string(), 400),
                "times": *times,
                "result": tail(&text(result), 12),
            });
            ("repeat", evidence)
        })
    }

    fn churn(&mut self, name: &str, input: &Value, status: &str) -> Option<(&'static str, Value)> {
        if status != "ok" {
            return None;
        }
        let changes = changes(name, input);
        if changes.is_empty() {
            return None;
        }
        let (revert, limit) = (self.cfg.churn_revert, self.cfg.churn_edits);
        let t = self.turn.as_mut()?;
        // The workspace changed: rerunning a call now is not a loop.
        t.results.clear();
        let mut fired = None;
        for c in changes {
            if fired.is_none() && revert && !(c.removed.is_empty() && c.added.is_empty()) {
                let undoes = t.changes.iter().any(|old| {
                    old.path == c.path && old.removed == c.added && old.added == c.removed
                });
                if undoes {
                    let evidence =
                        json!({ "kind": "revert", "path": c.path, "text": clip(&c.added, 400) });
                    fired = Some(("churn", evidence));
                }
            }
            let edits = t.edits_since_pass.entry(c.path.clone()).or_insert(0);
            *edits += 1;
            if fired.is_none() && limit.is_some_and(|l| *edits >= l) {
                let evidence = json!({ "kind": "edits", "path": c.path, "edits": *edits });
                fired = Some(("churn", evidence));
            }
            t.changes.push(c);
        }
        fired
    }

    fn check(
        &mut self,
        name: &str,
        input: &Value,
        status: &str,
        result: &Value,
    ) -> Option<(&'static str, Value)> {
        let limit = self.cfg.same_failure;
        let outcome = check_outcome(&self.cfg.check_commands, name, input, status, result)?;
        let t = self.turn.as_mut()?;
        match outcome {
            Outcome::Pass => {
                t.edits_since_pass.clear();
                None
            }
            Outcome::Fail(fingerprint) => {
                let times = t.failures.entry(hash(&fingerprint)).or_insert(0);
                *times += 1;
                let limit = limit?;
                (*times >= limit).then(|| {
                    let evidence = json!({
                        "check": check_label(name, input),
                        "times": *times,
                        "output": tail(&text(result), 20),
                    });
                    ("same_failure", evidence)
                })
            }
        }
    }
}

enum Outcome {
    Pass,
    /// The normalized failure, so the same failure at another line or time
    /// compares equal.
    Fail(String),
}

fn check_label(name: &str, input: &Value) -> String {
    match input["cmd"].as_str() {
        Some(cmd) if name == "shell.exec" => clip(cmd, 200),
        _ => name.to_owned(),
    }
}

/// Whether a finished call was a check, and how it went. `cargo.*` report
/// `ok`; a `shell.exec` running a check command reports its `exit_code`.
fn check_outcome(
    prefixes: &[String],
    name: &str,
    input: &Value,
    status: &str,
    result: &Value,
) -> Option<Outcome> {
    let ok = if name.starts_with("cargo.") {
        if status != "ok" {
            Some(false)
        } else {
            result["ok"].as_bool()
        }
    } else if name == "shell.exec" {
        let cmd = input["cmd"].as_str().unwrap_or("").trim_start();
        if !prefixes.iter().any(|p| cmd.starts_with(p.as_str())) {
            return None;
        }
        if status != "ok" {
            Some(false)
        } else {
            result["exit_code"].as_i64().map(|code| code == 0)
        }
    } else {
        return None;
    };
    match ok {
        Some(true) => Some(Outcome::Pass),
        Some(false) => {
            let detail = if name == "shell.exec" {
                format!(
                    "{} {}",
                    result["exit_code"],
                    tail(&text(&result["output"]), 20)
                )
            } else {
                text(result)
            };
            Some(Outcome::Fail(format!(
                "{} {}",
                check_label(name, input),
                normalize(&detail)
            )))
        }
        // Unknown (a `$blob` ref too big to inline, say): not counted.
        None => None,
    }
}

/// The files an edit changed, with what it removed and added.
fn changes(name: &str, input: &Value) -> Vec<Change> {
    let s = |k: &str| input[k].as_str().unwrap_or("").to_owned();
    match name {
        "edit.replace" => vec![Change {
            path: s("path"),
            removed: trim_lines(&s("old")),
            added: trim_lines(&s("new")),
        }],
        "edit.create" => vec![Change {
            path: s("path"),
            removed: String::new(),
            added: trim_lines(&s("content")),
        }],
        "fs.write" => vec![Change {
            path: s("path"),
            removed: String::new(),
            added: trim_lines(&s("content")),
        }],
        "edit.patch" => patch_changes(&s("diff")),
        _ => Vec::new(),
    }
}

/// One `Change` per file in a unified diff.
fn patch_changes(diff: &str) -> Vec<Change> {
    let mut out: Vec<Change> = Vec::new();
    let mut cur: Option<(String, Vec<&str>, Vec<&str>)> = None;
    let flush = |cur: &mut Option<(String, Vec<&str>, Vec<&str>)>, out: &mut Vec<Change>| {
        if let Some((path, removed, added)) = cur.take() {
            out.push(Change {
                path,
                removed: trim_lines(&removed.join("\n")),
                added: trim_lines(&added.join("\n")),
            });
        }
    };
    for line in diff.lines() {
        if let Some(path) = line.strip_prefix("+++ ") {
            flush(&mut cur, &mut out);
            let path = path.split('\t').next().unwrap_or(path).trim();
            let path = path.strip_prefix("b/").unwrap_or(path);
            cur = Some((path.to_owned(), Vec::new(), Vec::new()));
        } else if line.starts_with("--- ") || line.starts_with("@@") {
            continue;
        } else if let Some((_, removed, added)) = cur.as_mut() {
            if let Some(l) = line.strip_prefix('-') {
                removed.push(l);
            } else if let Some(l) = line.strip_prefix('+') {
                added.push(l);
            }
        }
    }
    flush(&mut cur, &mut out);
    out
}

fn trim_lines(s: &str) -> String {
    s.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Digit runs become `#` and whitespace collapses, so line numbers and
/// timings don't make one failure look like two.
fn normalize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let (mut digit, mut space) = (false, false);
    for c in s.chars() {
        if c.is_ascii_digit() {
            if !digit {
                out.push('#');
            }
            digit = true;
            space = false;
        } else if c.is_whitespace() {
            if !space {
                out.push(' ');
            }
            space = true;
            digit = false;
        } else {
            out.push(c);
            digit = false;
            space = false;
        }
    }
    out.trim().to_owned()
}

fn tail(s: &str, lines: usize) -> String {
    let all: Vec<&str> = s.lines().collect();
    let start = all.len().saturating_sub(lines);
    clip(&all[start..].join("\n"), 2000)
}

fn clip(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// FNV-1a: stable, no dependency.
fn hash(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

#[cfg(test)]
mod tests;
