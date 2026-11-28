//! The guard's fold (docs/adr/0029, decision 2): plain Rust over log events,
//! tested on the host. `Guard::apply` takes one event at a time, in log
//! order, and returns an [`Escalation`] when a friction signal fires in a
//! turn the implement model drives.

use std::collections::{BTreeSet, HashMap, HashSet};

use serde_json::{Value, json};

/// Topics the fold reads (the manifest subscribes to the same ones).
pub const TOPICS: &[&str] = &[
    "session.user",
    "session.assistant",
    "session.turn.finished",
    "session.turn.incomplete",
    "session.turn.failed",
    "session.turn.cancelled",
    "model.routed",
    "tool.call.requested",
    "tool.call.finished",
    "model.selected",
    "plan.approved",
    "codemax.escalated",
    "codemax.delegated",
    "codemax.turn",
    "codemax.queued",
    "codemax.reviewed",
];

/// What the user configured (`[codemax.friction]`, ADR 0029 decision 7).
/// A threshold of `None` turns its signal off.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// `provider/model` of the implement model; `None` watches every model.
    pub implement: Option<String>,
    /// `provider/model` of the plan model, which takes over on a handback.
    pub plan: Option<String>,
    /// The session's mode; plan mode offers no tools.
    pub mode: String,
    pub max_steps: u64,
    pub max_handbacks: u32,
    pub repeat: Option<u32>,
    pub churn_edits: Option<u32>,
    pub churn_revert: bool,
    pub same_failure: Option<u32>,
    pub error_streak: Option<u32>,
    pub budget: Option<f64>,
    pub asked: bool,
    /// Review a turn the implement model drove that changed files
    /// (decision 6), on `review_model` (the plan model when unset), at most
    /// `review_rounds` rounds per request.
    pub review: bool,
    pub review_model: Option<String>,
    pub review_rounds: u32,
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
        let plan = v["plan"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        // Handback off (decision 7's stage switch): no signal fires and the
        // implementer has no codemax.escalate; reviews still run.
        let on = v["handback"].as_bool().unwrap_or(true);
        let when = |x: Option<u32>| x.filter(|_| on);
        Config {
            implement,
            plan,
            mode: v["mode"].as_str().unwrap_or("ask").to_owned(),
            max_steps: v["max_steps"].as_u64().filter(|n| *n > 0).unwrap_or(40),
            max_handbacks: v["max_handbacks"].as_u64().map_or(2, |n| n as u32),
            repeat: when(count("repeat", preset.0)),
            churn_edits: when(count("churn_edits", preset.1)),
            churn_revert: on && v["churn_revert"].as_bool().unwrap_or(true),
            same_failure: when(count("same_failure", preset.2)),
            error_streak: when(count("error_streak", preset.3)),
            budget: budget.filter(|_| on),
            asked: on && v["asked"].as_bool().unwrap_or(true),
            review: v["review"].as_bool().unwrap_or(true),
            review_model: v["review_model"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            review_rounds: v["review_rounds"].as_u64().map_or(2, |n| n as u32),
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

/// Where a turn came from: the user, or a turn the guard queued.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Kind {
    #[default]
    User,
    /// Reviews turn `of` (round `round`).
    Review { round: u32, of: u64 },
    /// Fixes what review round `round` found.
    Fix { round: u32 },
}

impl Kind {
    fn key(&self, of: u64) -> String {
        match self {
            Kind::User => format!("user:{of}"),
            Kind::Review { round, of } => format!("review:{of}:{round}"),
            Kind::Fix { round } => format!("fix:{of}:{round}"),
        }
    }
}

/// What the plugin does after a turn (it logs, the fold only decides).
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Log `codemax.queued {key, kind, round, of, text}`, then queue `text`
    /// as this session's next turn.
    Queue {
        key: String,
        kind: Kind,
        of: u64,
        text: String,
    },
    /// Log `codemax.reviewed` (and a ledger line).
    Reviewed {
        turn: u64,
        of: u64,
        round: u32,
        verdict: Value,
        date: String,
    },
}

#[derive(Debug, Default)]
struct Turn {
    kind: Kind,
    /// The last answer's text (a review's verdict is in it).
    answer: String,
    number: u64,
    /// The user's request (`session.user` text).
    request: String,
    /// Steps the implement model took.
    steps: u64,
    /// Steps any model took.
    all_steps: u64,
    /// Files edited this turn.
    files: BTreeSet<String>,
    /// `{signal, step, evidence}` of each escalation.
    handbacks: Vec<Value>,
    delegated: u32,
    fired: u32,
    budget_fired: bool,
    /// call_id → (name, input, watched)
    calls: HashMap<String, (String, Value, bool)>,
    /// A nested call's `code.run` (ADR 0030): call_id → parent call_id.
    parents: HashMap<String, String>,
    /// `code.run` calls with a nested call that errored; one error_streak
    /// entry when the script finishes (ADR 0030 decision 6).
    nested_errors: HashSet<String>,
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
        self.nested_errors.clear();
    }
}

#[derive(Debug)]
pub struct Guard {
    cfg: Config,
    turns: u64,
    turn: Option<Turn>,
    /// Whether the model driving now is the implement model.
    implementer: bool,
    /// The planner has the turn (a `model.selected {by: "codemax"}`
    /// override is set).
    handed: bool,
    /// The newest `plan.submit` and the plan the user approved.
    proposed: Option<String>,
    approved: Option<String>,
    /// `at` of every escalation already in the log.
    logged: HashSet<u64>,
    /// Ended turns' records (`codemax.turn`), and the turns already logged.
    records: Vec<Value>,
    logged_turns: HashSet<u64>,
    /// Turns the guard queued and not yet started: text → kind.
    queued: Vec<(String, Kind)>,
    /// What the user asked last (a fix turn's review still checks it).
    task_request: String,
    /// Any codemax override is set (a handback's or a review's).
    overridden: bool,
    actions: Vec<Action>,
    /// Keys of `codemax.queued` and turns of `codemax.reviewed` in the log.
    logged_queued: HashSet<String>,
    logged_reviews: HashSet<u64>,
}

impl Guard {
    pub fn new(cfg: Config) -> Guard {
        let implementer = cfg.implement.is_none();
        Guard {
            cfg,
            turns: 0,
            turn: None,
            implementer,
            handed: false,
            proposed: None,
            approved: None,
            logged: HashSet::new(),
            records: Vec::new(),
            logged_turns: HashSet::new(),
            queued: Vec::new(),
            task_request: String::new(),
            overridden: false,
            actions: Vec::new(),
            logged_queued: HashSet::new(),
            logged_reviews: HashSet::new(),
        }
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// The loop's `max_steps`, for the budget signal.
    pub fn set_max_steps(&mut self, max_steps: u64) {
        if max_steps > 0 {
            self.cfg.max_steps = max_steps;
        }
    }

    /// Whether the planner has the turn.
    pub fn handed(&self) -> bool {
        self.handed
    }

    /// Whether any codemax override is set.
    pub fn overridden(&self) -> bool {
        self.overridden
    }

    /// The open turn is a review the guard queued.
    pub fn reviewing(&self) -> bool {
        self.turn
            .as_ref()
            .is_some_and(|t| matches!(t.kind, Kind::Review { .. }))
    }

    /// The text of the first review queued and not yet taken (tests).
    #[cfg(test)]
    pub fn review_prompt_for_test(&self) -> String {
        self.actions
            .iter()
            .find_map(|a| match a {
                Action::Queue {
                    kind: Kind::Review { .. },
                    text,
                    ..
                } => Some(text.clone()),
                _ => None,
            })
            .unwrap_or_default()
    }

    /// The model a review runs on.
    pub fn review_model(&self) -> Option<String> {
        self.cfg
            .review_model
            .clone()
            .or_else(|| self.cfg.plan.clone())
    }

    /// Actions decided at turn ends and not yet in the log, oldest first;
    /// each is returned once.
    pub fn take_actions(&mut self) -> Vec<Action> {
        let mut out = Vec::new();
        for a in std::mem::take(&mut self.actions) {
            let fresh = match &a {
                Action::Queue { key, .. } => self.logged_queued.insert(key.clone()),
                Action::Reviewed { turn, .. } => self.logged_reviews.insert(*turn),
            };
            if fresh {
                out.push(a);
            }
        }
        out
    }

    /// Whether the implementer may still ask to hand back (`codemax.escalate`).
    pub fn offers_escalate(&self) -> bool {
        self.cfg.asked && self.cfg.mode != "plan" && !self.handed && self.watching_open()
    }

    /// Whether the planner may hand the turn back down: it has the turn and
    /// the cap leaves room for another handback.
    pub fn can_delegate(&self) -> bool {
        self.handed
            && self
                .turn
                .as_ref()
                .is_some_and(|t| t.fired < self.cfg.max_handbacks)
    }

    /// Ended turns' records not yet logged, oldest first; each is returned
    /// once.
    pub fn take_records(&mut self) -> Vec<Value> {
        let records = std::mem::take(&mut self.records);
        let mut out = Vec::new();
        for r in records {
            let turn = r["turn"].as_u64().unwrap_or(0);
            if self.logged_turns.insert(turn) {
                out.push(r);
            }
        }
        out
    }

    /// The handoff message for the plan model (decision 3): built from the
    /// log, not by a model.
    pub fn brief(&self, e: &Escalation) -> String {
        let implement = self
            .cfg
            .implement
            .as_deref()
            .unwrap_or("the implement model");
        let mut out = format!(
            "[Codemax handback] The implement model ({implement}) got stuck on this turn, so you \
             (the plan model) take over from here.\n\nWhat fired: {}\n",
            describe(e)
        );
        out.push_str(&format!(
            "Evidence:\n{}\n",
            serde_json::to_string_pretty(&e.evidence).unwrap_or_default()
        ));
        match (&self.approved, self.turn.as_ref()) {
            (Some(plan), _) => {
                out.push_str(&format!("\nThe approved plan:\n{}\n", clip(plan, 6000)));
            }
            (None, Some(t)) if !t.request.is_empty() => {
                out.push_str(&format!(
                    "\nThe user's request:\n{}\n",
                    clip(&t.request, 6000)
                ));
            }
            _ => {}
        }
        if let Some(t) = &self.turn {
            if !t.files.is_empty() {
                let files: Vec<&str> = t.files.iter().map(String::as_str).collect();
                out.push_str(&format!("\nFiles edited this turn: {}\n", files.join(", ")));
            }
            out.push_str(&format!(
                "Steps used this turn: {} of {}.\n",
                t.all_steps, self.cfg.max_steps
            ));
        }
        out.push_str(
            "\nCheck the work so far, then either finish the task yourself, or call \
             codemax.delegate {instructions} to hand a narrower, concrete instruction back \
             to the implement model.",
        );
        out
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
        t.fired < self.cfg.max_handbacks && !self.handed && !matches!(t.kind, Kind::Review { .. })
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
            "codemax.turn" => {
                if let Some(turn) = p["turn"].as_u64() {
                    self.logged_turns.insert(turn);
                }
                None
            }
            "codemax.delegated" => {
                if let Some(t) = self.turn.as_mut() {
                    t.delegated += 1;
                }
                None
            }
            "model.selected" => {
                if p["by"] == "codemax" {
                    let on = p["cleared"] != true && p["provider"].is_string();
                    self.overridden = on;
                    self.handed = on && p["purpose"] != "review";
                }
                None
            }
            "codemax.queued" => {
                if let Some(key) = p["key"].as_str() {
                    self.logged_queued.insert(key.to_owned());
                }
                let kind = match p["kind"].as_str() {
                    Some("review") => Kind::Review {
                        round: p["round"].as_u64().unwrap_or(1) as u32,
                        of: p["of"].as_u64().unwrap_or(0),
                    },
                    _ => Kind::Fix {
                        round: p["round"].as_u64().unwrap_or(1) as u32,
                    },
                };
                if let Some(text) = p["text"].as_str() {
                    self.queued.push((text.to_owned(), kind));
                }
                None
            }
            "codemax.reviewed" => {
                if let Some(turn) = p["turn"].as_u64() {
                    self.logged_reviews.insert(turn);
                }
                None
            }
            "plan.approved" => {
                self.approved = self.proposed.clone();
                None
            }
            "session.user" => {
                self.turns += 1;
                let request = text(&p["text"]);
                let kind = match self.queued.iter().position(|(t, _)| *t == request) {
                    Some(i) => self.queued.remove(i).1,
                    None => {
                        self.task_request = request.clone();
                        Kind::User
                    }
                };
                self.turn = Some(Turn {
                    number: self.turns,
                    kind,
                    request,
                    ..Turn::default()
                });
                None
            }
            topic @ ("session.turn.finished"
            | "session.turn.failed"
            | "session.turn.cancelled"
            | "session.turn.incomplete") => {
                if let Some(t) = self.turn.take() {
                    self.end(t, topic, p, e["ts"].as_str().unwrap_or(""));
                }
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
            "session.assistant" => {
                if let Some(t) = self.turn.as_mut() {
                    t.answer = text(&p["text"]);
                }
                self.step(seq)
            }
            "tool.call.requested" => self.requested(seq, p),
            "tool.call.finished" => self.finished(seq, p),
            _ => None,
        }
    }

    /// A turn the implement model drove leaves a record (decision 9).
    fn end(&mut self, t: Turn, topic: &str, p: &Value, ts: &str) {
        let status = match topic {
            "session.turn.cancelled" => "cancelled",
            "session.turn.failed" => "failed",
            "session.turn.incomplete" => "incomplete",
            _ if p["error"].is_string() => "failed",
            _ => "finished",
        };
        if let Kind::Review { round, of } = t.kind {
            self.reviewed(&t, round, of, status, ts.get(..10).unwrap_or(""));
            return;
        }
        if t.steps == 0 {
            return;
        }
        // Review what the implement model changed (decision 6).
        let round = match t.kind {
            Kind::Fix { round } => round + 1,
            _ => 1,
        };
        if self.cfg.review
            && status == "finished"
            && !t.files.is_empty()
            && round <= self.cfg.review_rounds
        {
            let text = self.review_prompt(&t, round);
            let kind = Kind::Review {
                round,
                of: t.number,
            };
            self.actions.push(Action::Queue {
                key: kind.key(t.number),
                kind,
                of: t.number,
                text,
            });
        }
        if self.logged_turns.contains(&t.number) {
            return;
        }
        self.records.push(json!({
            "turn": t.number,
            "implement": self.cfg.implement,
            "plan": self.cfg.plan,
            "handbacks": t.handbacks,
            "delegated": t.delegated,
            "finished_by": if self.handed { "planner" } else { "implementer" },
            "review": null,
            "steps": t.all_steps,
            "implement_steps": t.steps,
            "status": status,
            "date": ts.get(..10).unwrap_or(""),
        }));
    }

    /// A review turn ended: its verdict, and a fix turn when it asks for
    /// changes and rounds are left.
    fn reviewed(&mut self, t: &Turn, round: u32, of: u64, status: &str, date: &str) {
        let verdict = match pdh_review::verdict(&t.answer) {
            Some(v) => v,
            None => json!({ "verdict": "none", "findings": [], "status": status }),
        };
        self.actions.push(Action::Reviewed {
            turn: t.number,
            of,
            round,
            verdict: verdict.clone(),
            date: date.to_owned(),
        });
        if verdict["verdict"] == "changes" && round < self.cfg.review_rounds {
            let kind = Kind::Fix { round };
            let text = fix_prompt(&verdict, round, self.cfg.review_rounds);
            self.actions.push(Action::Queue {
                key: kind.key(of),
                kind,
                of,
                text,
            });
        }
    }

    fn review_prompt(&self, t: &Turn, round: u32) -> String {
        let implement = self
            .cfg
            .implement
            .as_deref()
            .unwrap_or("the implement model");
        let mut out = format!(
            "[Codemax review, round {round} of {}] Review the work the implement model ({implement}) \
             did in the last turn. Don't change any files: read them, and the diff (git.diff), to check \
             the work.\n",
            self.cfg.review_rounds
        );
        match &self.approved {
            Some(plan) => out.push_str(&format!("\nThe approved plan:\n{}\n", clip(plan, 6000))),
            None => out.push_str(&format!(
                "\nThe user's request:\n{}\n",
                clip(&self.task_request, 6000)
            )),
        }
        let files: Vec<&str> = t.files.iter().map(String::as_str).collect();
        out.push_str(&format!("\nFiles changed: {}\n", files.join(", ")));
        out.push_str(
            "\nEnd your answer with one JSON block:\n```json\n{\"verdict\": \"approve\" | \"changes\" | \"block\", \
             \"findings\": [{\"file\": \"...\", \"line\": 1, \"text\": \"...\"}]}\n```\napprove: it does what was asked; \
             changes: it needs fixes (list each one); block: it is wrong in a way only the user can decide.",
        );
        out
    }

    fn fire(&mut self, signal: &'static str, evidence: Value, at: u64) -> Option<Escalation> {
        let t = self.turn.as_mut()?;
        t.fired += 1;
        t.reset_counters();
        t.handbacks
            .push(json!({ "signal": signal, "step": t.steps, "evidence": evidence }));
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
        let handed = self.handed;
        let t = self.turn.as_mut()?;
        t.all_steps += 1;
        if !implementer || handed || matches!(t.kind, Kind::Review { .. }) {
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
        let watched = self.implementer && !self.handed;
        let asked = self.cfg.asked;
        let name = p["name"].as_str().unwrap_or("").to_owned();
        let id = p["call_id"].as_str().unwrap_or("").to_owned();
        let input = p["input"].clone();
        if name == "plan.submit"
            && let Some(plan) = input["markdown"].as_str()
        {
            self.proposed = Some(plan.to_owned());
        }
        let t = self.turn.as_mut()?;
        if let Some(parent) = p["parent"].as_str() {
            t.parents.insert(id.clone(), parent.to_owned());
        }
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
        let status = p["status"].as_str().unwrap_or("error");
        let failed = matches!(status, "error" | "blocked");
        let t = self.turn.as_mut()?;
        let (name, input, watched) = t.calls.remove(id)?;
        // A script's nested calls are one error_streak entry, its own
        // (ADR 0030 decision 6): a nested error marks the script, and the
        // script's finish counts it.
        let parent = t.parents.remove(id);
        if let Some(parent) = &parent
            && failed
        {
            t.nested_errors.insert(parent.clone());
        }
        let failed = t.nested_errors.remove(id) || failed;
        if !watched || !self.watching_open() || name == "codemax.escalate" {
            return None;
        }
        let result = if p.get("output").is_some_and(|o| !o.is_null()) {
            &p["output"]
        } else {
            &p["message"]
        };
        // The first signal to fire hands back.
        let streak = match parent {
            Some(_) => None,
            None => self.error_streak(&name, failed, result),
        };
        let fired = streak
            .or_else(|| self.repeat(&name, &input, status, result))
            .or_else(|| self.churn(&name, &input, status))
            .or_else(|| self.check(&name, &input, status, result));
        let (signal, evidence) = fired?;
        self.fire(signal, evidence, seq)
    }

    /// `failed`: the call ended in an error or was blocked, or (a script)
    /// one of its nested calls did.
    fn error_streak(
        &mut self,
        name: &str,
        failed: bool,
        result: &Value,
    ) -> Option<(&'static str, Value)> {
        let limit = self.cfg.error_streak;
        let t = self.turn.as_mut()?;
        if !failed {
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
        t.files.extend(changes.iter().map(|c| c.path.clone()));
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

/// The turn that sends review findings back to the implement model.
fn fix_prompt(verdict: &Value, round: u32, rounds: u32) -> String {
    let mut out = format!(
        "[Codemax review, round {round} of {rounds}] The review asked for changes. Fix these, check the \
         work, then finish:\n"
    );
    for f in verdict["findings"].as_array().into_iter().flatten() {
        let at = match (f["file"].as_str(), f["line"].as_u64()) {
            (Some(file), Some(line)) => format!("{file}:{line}: "),
            (Some(file), None) => format!("{file}: "),
            _ => String::new(),
        };
        out.push_str(&format!(
            "- {at}{}\n",
            f["text"].as_str().unwrap_or_default()
        ));
    }
    out
}

/// One line on what fired, for the brief.
fn describe(e: &Escalation) -> String {
    let ev = &e.evidence;
    match e.signal {
        "repeat" => format!(
            "repeat: {} was called {} times with the same input and the same result.",
            ev["tool"].as_str().unwrap_or("a tool"),
            ev["times"]
        ),
        "churn" if ev["kind"] == "revert" => format!(
            "churn: an edit to {} undid an earlier edit this turn.",
            ev["path"].as_str().unwrap_or("a file")
        ),
        "churn" => format!(
            "churn: {} was edited {} times with no passing check in between.",
            ev["path"].as_str().unwrap_or("a file"),
            ev["edits"]
        ),
        "same_failure" => format!(
            "same_failure: `{}` failed the same way {} times.",
            ev["check"].as_str().unwrap_or("a check"),
            ev["times"]
        ),
        "error_streak" => format!(
            "error_streak: {} tool calls in a row ended in an error.",
            ev["calls"].as_array().map_or(0, Vec::len)
        ),
        "budget" => format!(
            "budget: the implement model used {} of the turn's {} steps.",
            ev["steps"], ev["max_steps"]
        ),
        "asked" => format!(
            "asked: the implement model asked for help: {}",
            ev["why"].as_str().unwrap_or("")
        ),
        other => other.to_owned(),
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
