use serde_json::{Value, json};

use super::{Config, Escalation, Guard};

const IMPL: &str = "local/inkling-2-mini";
const PLAN: &str = "claude-plan/claude-opus-5-5";

/// Feeds events to a guard, numbering them, and keeps what fired.
struct Run {
    guard: Guard,
    seq: u64,
    calls: u64,
    fired: Vec<Escalation>,
}

impl Run {
    fn new(cfg: Value) -> Run {
        let mut cfg = cfg;
        if cfg.get("implement").is_none() {
            cfg["implement"] = json!(IMPL);
        }
        let mut run = Run {
            guard: Guard::new(Config::from_json(&cfg)),
            seq: 0,
            calls: 0,
            fired: Vec::new(),
        };
        run.turn();
        run.routed(IMPL);
        run
    }

    fn event(&mut self, topic: &str, payload: Value) {
        self.seq += 1;
        let e = json!({ "seq": self.seq, "topic": topic, "payload": payload });
        self.fired.extend(self.guard.apply(&e));
    }

    fn turn(&mut self) {
        self.event("session.user", json!({ "text": "fix the test" }));
    }

    fn end(&mut self) {
        self.event("session.turn.finished", json!({ "steps": 3 }));
    }

    fn routed(&mut self, model: &str) {
        let (provider, model) = model.split_once('/').unwrap();
        self.event(
            "model.routed",
            json!({ "provider": provider, "model": model }),
        );
    }

    fn step(&mut self) {
        self.event("session.assistant", json!({ "text": "" }));
    }

    /// One tool call: requested, then finished with `status` and `result`
    /// (as `output` when ok, `message` otherwise).
    fn call(&mut self, name: &str, input: Value, status: &str, result: Value) {
        self.calls += 1;
        let id = format!("c{}", self.calls);
        self.event(
            "tool.call.requested",
            json!({ "call_id": id, "name": name, "input": input }),
        );
        let mut done = json!({ "call_id": id, "name": name, "status": status });
        done[if status == "ok" { "output" } else { "message" }] = result;
        self.event("tool.call.finished", done);
    }

    /// A `code.run` whose script makes `nested` calls (name, input,
    /// status, result), each with the script's call id as `parent`, then
    /// finishes with `status`.
    fn script(&mut self, nested: &[(&str, Value, &str, Value)], status: &str) {
        self.calls += 1;
        let id = format!("c{}", self.calls);
        self.event(
            "tool.call.requested",
            json!({ "call_id": id, "name": "code.run", "input": { "script": "..." } }),
        );
        for (n, (name, input, st, result)) in nested.iter().enumerate() {
            let child = format!("{id}:{n}");
            self.event(
                "tool.call.requested",
                json!({ "call_id": child, "name": name, "input": input, "parent": id }),
            );
            let mut done = json!({ "call_id": child, "name": name, "status": st });
            done[if *st == "ok" { "output" } else { "message" }] = result.clone();
            self.event("tool.call.finished", done);
        }
        let mut done = json!({ "call_id": id, "name": "code.run", "status": status });
        done[if status == "ok" { "output" } else { "message" }] = json!({ "ok": true });
        self.event("tool.call.finished", done);
    }

    fn edit(&mut self, path: &str, old: &str, new: &str) {
        let input = json!({ "path": path, "old": old, "new": new });
        self.call(
            "edit.replace",
            input,
            "ok",
            json!({ "path": path, "replacements": 1 }),
        );
    }

    fn cargo_test(&mut self, failed: Value) {
        let ok = failed.as_array().is_some_and(Vec::is_empty);
        self.call(
            "cargo.test",
            json!({}),
            "ok",
            json!({ "ok": ok, "failed": failed, "passed": 4 }),
        );
    }

    fn signals(&self) -> Vec<&'static str> {
        self.fired.iter().map(|e| e.signal).collect()
    }
}

fn failing_edit(run: &mut Run) {
    let input = json!({ "path": "src/lib.rs", "old": "fn a()", "new": "fn b()" });
    run.call(
        "edit.replace",
        input,
        "error",
        json!("`old` not found in src/lib.rs"),
    );
}

#[test]
fn repeat_fires_on_the_same_call_with_the_same_result() {
    let mut run = Run::new(json!({ "error_streak": 0 }));
    failing_edit(&mut run);
    failing_edit(&mut run);
    assert!(run.fired.is_empty());
    failing_edit(&mut run);
    assert_eq!(run.signals(), ["repeat"]);
    let e = &run.fired[0];
    assert_eq!(e.turn, 1);
    assert_eq!(e.evidence["tool"], "edit.replace");
    assert_eq!(e.evidence["times"], 3);
    assert_eq!(e.at, run.seq, "fired by the third call's finish");
}

#[test]
fn rereading_a_file_that_changed_is_not_a_repeat() {
    let mut run = Run::new(json!({}));
    for n in 0..5 {
        run.call(
            "fs.read",
            json!({ "path": "src/lib.rs" }),
            "ok",
            json!(format!("version {n}")),
        );
    }
    assert!(run.fired.is_empty());
}

#[test]
fn an_edit_that_undoes_an_earlier_one_is_churn() {
    let mut run = Run::new(json!({}));
    run.edit("src/lib.rs", "let x = 1;", "let x = 2;");
    run.edit("src/main.rs", "a", "b");
    assert!(run.fired.is_empty());
    run.edit("src/lib.rs", "  let x = 2;", "let x = 1;  ");
    assert_eq!(run.signals(), ["churn"]);
    assert_eq!(run.fired[0].evidence["kind"], "revert");
    assert_eq!(run.fired[0].evidence["path"], "src/lib.rs");
}

#[test]
fn moving_forward_on_one_line_is_not_a_revert() {
    let mut run = Run::new(json!({}));
    run.edit("src/lib.rs", "let x = 1;", "let x = 2;");
    run.edit("src/lib.rs", "let x = 2;", "let x = 3;");
    run.edit("src/lib.rs", "let x = 3;", "let x = 4;");
    assert!(run.fired.is_empty());
}

#[test]
fn a_patch_that_undoes_a_replace_is_churn() {
    let mut run = Run::new(json!({}));
    run.edit("src/lib.rs", "old line", "new line");
    let diff = "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,1 +1,1 @@\n-new line\n+old line\n";
    run.call(
        "edit.patch",
        json!({ "diff": diff }),
        "ok",
        json!({ "files": 1 }),
    );
    assert_eq!(run.signals(), ["churn"]);
}

#[test]
fn many_edits_to_one_file_without_a_passing_check_is_churn() {
    let mut run = Run::new(json!({}));
    for n in 0..5 {
        run.edit("src/lib.rs", &format!("v{n}"), &format!("v{}", n + 1));
    }
    assert!(run.fired.is_empty());
    run.edit("src/lib.rs", "v5", "v6");
    assert_eq!(run.signals(), ["churn"]);
    assert_eq!(run.fired[0].evidence["kind"], "edits");
    assert_eq!(run.fired[0].evidence["edits"], 6);
}

#[test]
fn a_passing_check_between_edits_resets_the_count() {
    let mut run = Run::new(json!({}));
    for n in 0..12 {
        run.edit("src/lib.rs", &format!("v{n}"), &format!("v{}", n + 1));
        if n % 4 == 3 {
            run.cargo_test(json!([]));
        }
    }
    assert!(run.fired.is_empty());
}

#[test]
fn a_shell_check_that_passes_resets_the_count_too() {
    let mut run = Run::new(json!({}));
    for n in 0..10 {
        run.edit("src/lib.rs", &format!("v{n}"), &format!("v{}", n + 1));
        if n % 5 == 4 {
            let out = json!({ "exit_code": 0, "output": "ok" });
            run.call("shell.exec", json!({ "cmd": "just test" }), "ok", out);
        }
    }
    assert!(run.fired.is_empty());
}

#[test]
fn the_same_failing_test_three_times_is_same_failure() {
    let mut run = Run::new(json!({}));
    for line in [10, 12, 15] {
        // Line numbers and timings differ; the failure is the same.
        run.edit("src/lib.rs", &format!("a{line}"), &format!("b{line}"));
        let failed = json!([{ "name": "parses", "message": format!("panicked at src/lib.rs:{line}: left 1 right 2 ({line}ms)") }]);
        run.cargo_test(failed);
    }
    assert_eq!(run.signals(), ["same_failure"]);
    assert_eq!(run.fired[0].evidence["check"], "cargo.test");
    assert_eq!(run.fired[0].evidence["times"], 3);
}

#[test]
fn a_failure_that_changes_each_time_is_progress() {
    let mut run = Run::new(json!({}));
    for name in ["parses", "renders", "saves", "loads"] {
        run.cargo_test(json!([{ "name": name, "message": "assertion failed" }]));
    }
    assert!(run.fired.is_empty());
}

#[test]
fn a_shell_test_command_failing_the_same_way_is_same_failure() {
    let mut run = Run::new(json!({ "repeat": 0 }));
    for _ in 0..3 {
        let out = json!({ "exit_code": 101, "output": "running 3 tests\ntest a ... FAILED\nerror: test failed" });
        run.call("shell.exec", json!({ "cmd": "cargo test -p x" }), "ok", out);
    }
    assert_eq!(run.signals(), ["same_failure"]);
    assert_eq!(run.fired[0].evidence["check"], "cargo test -p x");
}

#[test]
fn a_command_that_is_not_a_check_never_counts_as_a_failure() {
    let mut run = Run::new(json!({ "repeat": 0 }));
    for _ in 0..5 {
        let out = json!({ "exit_code": 1, "output": "grep: no match" });
        run.call("shell.exec", json!({ "cmd": "grep -r foo ." }), "ok", out);
    }
    assert!(run.fired.is_empty());
}

#[test]
fn errors_in_a_row_are_an_error_streak() {
    let mut run = Run::new(json!({}));
    for n in 0..5 {
        run.call(
            "fs.read",
            json!({ "path": format!("missing{n}.rs") }),
            "error",
            json!("no such file"),
        );
    }
    assert_eq!(run.signals(), ["error_streak"]);
    assert_eq!(
        run.fired[0].evidence["calls"].as_array().map(Vec::len),
        Some(5)
    );
}

#[test]
fn a_success_breaks_the_streak() {
    let mut run = Run::new(json!({}));
    for round in 0..3 {
        for n in 0..4 {
            run.call(
                "fs.read",
                json!({ "path": format!("m{round}{n}.rs") }),
                "error",
                json!("no such file"),
            );
        }
        run.call(
            "fs.list",
            json!({ "path": format!("d{round}") }),
            "ok",
            json!(["a.rs"]),
        );
    }
    assert!(run.fired.is_empty());
}

/// Three missing files probed in one script (ADR 0030 decision 6).
fn probing_script(run: &mut Run, round: u32) {
    let nested: Vec<(&str, Value, &str, Value)> = (0..3)
        .map(|n| {
            (
                "fs.read",
                json!({ "path": format!("missing{round}{n}.rs") }),
                "error",
                json!("no such file"),
            )
        })
        .collect();
    run.script(&nested, "ok");
}

#[test]
fn a_script_with_failing_nested_calls_is_one_error_streak_entry() {
    let mut run = Run::new(json!({ "error_streak": 2, "repeat": 0 }));
    probing_script(&mut run, 0);
    assert!(run.fired.is_empty(), "three nested errors are one entry");
    probing_script(&mut run, 1);
    assert_eq!(run.signals(), ["error_streak"]);
    assert_eq!(
        run.fired[0].evidence["calls"],
        json!(["code.run", "code.run"])
    );
}

#[test]
fn a_clean_script_breaks_the_streak_and_a_failed_one_counts() {
    let mut run = Run::new(json!({ "error_streak": 2, "repeat": 0 }));
    probing_script(&mut run, 0);
    let read = (
        "fs.read",
        json!({ "path": "a.rs" }),
        "ok",
        json!("fn a() {}"),
    );
    run.script(&[read], "ok");
    probing_script(&mut run, 1);
    assert!(run.fired.is_empty(), "the clean script cleared the streak");
    run.script(&[], "error");
    assert_eq!(
        run.signals(),
        ["error_streak"],
        "a failed script is an error"
    );
}

#[test]
fn nested_calls_still_count_toward_repeat() {
    let mut run = Run::new(json!({ "error_streak": 0 }));
    let same = || {
        (
            "fs.read",
            json!({ "path": "missing.rs" }),
            "error",
            json!("no such file"),
        )
    };
    run.script(&[same(), same()], "ok");
    assert!(run.fired.is_empty());
    run.script(&[same()], "ok");
    assert_eq!(run.signals(), ["repeat"]);
    assert_eq!(run.fired[0].evidence["tool"], "fs.read");
}

#[test]
fn the_budget_fires_once_at_its_share_of_max_steps() {
    let mut run = Run::new(json!({ "max_steps": 10, "budget": 0.7, "max_handbacks": 5 }));
    for _ in 0..6 {
        run.step();
    }
    assert!(run.fired.is_empty());
    run.step();
    assert_eq!(run.signals(), ["budget"]);
    assert_eq!(run.fired[0].step, 7);
    for _ in 0..3 {
        run.step();
    }
    assert_eq!(run.signals(), ["budget"], "only once per turn");
}

#[test]
fn the_implementer_asking_hands_back_at_once() {
    let mut run = Run::new(json!({}));
    run.call(
        "codemax.escalate",
        json!({ "why": "the plan's API doesn't exist" }),
        "ok",
        json!({}),
    );
    assert_eq!(run.signals(), ["asked"]);
    assert_eq!(run.fired[0].evidence["why"], "the plan's API doesn't exist");
}

#[test]
fn asking_can_be_turned_off() {
    let mut run = Run::new(json!({ "asked": false }));
    run.call(
        "codemax.escalate",
        json!({ "why": "stuck" }),
        "ok",
        json!({}),
    );
    assert!(run.fired.is_empty());
}

#[test]
fn turns_the_plan_model_drives_are_not_watched() {
    let mut run = Run::new(json!({ "max_steps": 4 }));
    run.routed(PLAN);
    for _ in 0..4 {
        failing_edit(&mut run);
        run.step();
    }
    assert!(run.fired.is_empty(), "the planner is never escalated from");
    run.routed(IMPL);
    for _ in 0..3 {
        failing_edit(&mut run);
    }
    assert_eq!(run.signals(), ["repeat"]);
}

#[test]
fn a_call_counts_for_the_model_that_made_it() {
    let mut run = Run::new(json!({ "repeat": 2 }));
    failing_edit(&mut run);
    // The planner's request is routed while the implementer's call runs.
    run.calls += 1;
    let id = format!("c{}", run.calls);
    let input = json!({ "path": "src/lib.rs", "old": "fn a()", "new": "fn b()" });
    run.event(
        "tool.call.requested",
        json!({ "call_id": id, "name": "edit.replace", "input": input }),
    );
    run.routed(PLAN);
    run.event(
        "tool.call.finished",
        json!({ "call_id": id, "name": "edit.replace", "status": "error", "message": "`old` not found in src/lib.rs" }),
    );
    assert_eq!(run.signals(), ["repeat"]);
}

#[test]
fn a_threshold_of_zero_turns_its_signal_off() {
    let mut run = Run::new(json!({ "repeat": 0, "error_streak": false }));
    for _ in 0..8 {
        failing_edit(&mut run);
    }
    assert!(run.fired.is_empty());
}

#[test]
fn sensitivity_sets_the_thresholds_and_a_hand_set_one_wins() {
    let high = Config::from_json(&json!({ "sensitivity": "high", "same_failure": 5 }));
    assert_eq!(high.repeat, Some(2));
    assert_eq!(high.error_streak, Some(3));
    assert_eq!(high.same_failure, Some(5));
    let low = Config::from_json(&json!({ "sensitivity": "low" }));
    assert_eq!(low.repeat, Some(4));
    assert_eq!(low.churn_edits, Some(8));
    let medium = Config::default();
    assert_eq!(
        (
            medium.repeat,
            medium.churn_edits,
            medium.same_failure,
            medium.error_streak,
            medium.budget
        ),
        (Some(3), Some(6), Some(3), Some(5), Some(0.7))
    );
    assert_eq!(medium.max_handbacks, 2);
    assert!(medium.churn_revert && medium.asked);
}

#[test]
fn after_max_handbacks_the_guard_stops_watching_the_turn() {
    let mut run = Run::new(json!({ "error_streak": 0 }));
    for _ in 0..12 {
        failing_edit(&mut run);
    }
    assert_eq!(
        run.signals(),
        ["repeat", "repeat"],
        "counters restart after each, two at most"
    );
    assert_eq!(run.guard.status()["watching"], false);
}

#[test]
fn each_turn_counts_afresh() {
    let mut run = Run::new(json!({ "error_streak": 0 }));
    failing_edit(&mut run);
    failing_edit(&mut run);
    run.end();
    assert_eq!(run.guard.open_turn(), None);
    run.turn();
    failing_edit(&mut run);
    failing_edit(&mut run);
    assert!(run.fired.is_empty());
    failing_edit(&mut run);
    assert_eq!(run.fired[0].turn, 2);
}

#[test]
fn a_logged_escalation_is_known_on_refold() {
    let mut run = Run::new(json!({}));
    run.call(
        "codemax.escalate",
        json!({ "why": "stuck" }),
        "ok",
        json!({}),
    );
    let at = run.fired[0].at;
    assert!(!run.guard.is_logged(at));
    run.event("codemax.escalated", run.fired[0].payload());
    assert!(run.guard.is_logged(at));
}

#[test]
fn healthy_work_fires_nothing() {
    // Read, edit two files, a failing test, fix it, the test passes.
    let mut run = Run::new(json!({ "max_steps": 40 }));
    run.step();
    run.call(
        "fs.read",
        json!({ "path": "src/lib.rs" }),
        "ok",
        json!("fn a() {}"),
    );
    run.call(
        "search.grep",
        json!({ "pattern": "a()" }),
        "ok",
        json!(["src/lib.rs:1"]),
    );
    run.step();
    run.edit("src/lib.rs", "fn a() {}", "fn a() -> u8 { 1 }");
    run.edit("src/main.rs", "a();", "let _ = a();");
    run.step();
    run.cargo_test(json!([{ "name": "a_is_two", "message": "left 1 right 2" }]));
    run.step();
    run.edit("src/lib.rs", "{ 1 }", "{ 2 }");
    run.cargo_test(json!([]));
    run.step();
    run.end();
    assert!(run.fired.is_empty());
}

fn selected(run: &mut Run, cleared: bool) {
    if cleared {
        run.event(
            "model.selected",
            json!({ "provider": null, "cleared": true, "by": "codemax" }),
        );
    } else {
        run.event(
            "model.selected",
            json!({ "provider": "claude-plan", "model": "claude-opus-5-5", "by": "codemax" }),
        );
    }
}

#[test]
fn the_brief_carries_the_plan_the_signal_and_the_files() {
    let mut run = Run::new(json!({ "plan": PLAN, "error_streak": 0, "max_steps": 30 }));
    run.call(
        "plan.submit",
        json!({ "title": "t", "markdown": "1. Fix add() in calc.sh" }),
        "ok",
        json!("saved"),
    );
    run.event("plan.approved", json!({ "n": 1 }));
    run.step();
    run.edit("calc.sh", "a - b", "a + b");
    for _ in 0..3 {
        failing_edit(&mut run);
    }
    let brief = run.guard.brief(&run.fired[0]);
    for want in [
        "local/inkling-2-mini",
        "repeat: edit.replace was called 3 times",
        "The approved plan:\n1. Fix add() in calc.sh",
        "Files edited this turn: calc.sh",
        "Steps used this turn: 1 of 30.",
        "codemax.delegate",
    ] {
        assert!(brief.contains(want), "{want:?} not in:\n{brief}");
    }
}

#[test]
fn without_a_plan_the_brief_quotes_the_request() {
    let mut run = Run::new(json!({ "error_streak": 0 }));
    for _ in 0..3 {
        failing_edit(&mut run);
    }
    let brief = run.guard.brief(&run.fired[0]);
    assert!(
        brief.contains("The user's request:\nfix the test"),
        "{brief}"
    );
}

#[test]
fn the_planner_is_not_watched_and_a_delegation_watches_again() {
    let mut run = Run::new(json!({ "error_streak": 0, "max_handbacks": 2 }));
    for _ in 0..3 {
        failing_edit(&mut run);
    }
    assert!(run.guard.offers_escalate(), "one handback left");
    selected(&mut run, false);
    assert!(run.guard.handed() && run.guard.can_delegate() && !run.guard.offers_escalate());
    // Same model routing (an override the user kept): still not watched.
    for _ in 0..4 {
        failing_edit(&mut run);
    }
    assert_eq!(run.signals(), ["repeat"]);
    run.event("codemax.delegated", json!({ "instructions": "use b" }));
    selected(&mut run, true);
    assert!(!run.guard.handed());
    for _ in 0..3 {
        failing_edit(&mut run);
    }
    assert_eq!(run.signals(), ["repeat", "repeat"]);
    selected(&mut run, false);
    assert!(!run.guard.can_delegate(), "the cap is reached");
}

#[test]
fn a_turn_the_implementer_drove_leaves_one_record() {
    let mut run = Run::new(json!({ "plan": PLAN, "error_streak": 0 }));
    run.step();
    for _ in 0..3 {
        failing_edit(&mut run);
    }
    selected(&mut run, false);
    run.routed(PLAN);
    run.step();
    run.end();
    let records = run.guard.take_records();
    assert_eq!(records.len(), 1);
    let r = &records[0];
    assert_eq!(r["turn"], 1);
    assert_eq!(r["implement"], IMPL);
    assert_eq!(r["plan"], PLAN);
    assert_eq!(r["finished_by"], "planner");
    assert_eq!(r["handbacks"][0]["signal"], "repeat");
    assert_eq!(r["steps"], 2);
    assert_eq!(r["implement_steps"], 1);
    assert_eq!(r["status"], "finished");
    assert!(run.guard.take_records().is_empty(), "returned once");

    // A turn only the plan model drove (plan mode) leaves none.
    run.turn();
    run.routed(PLAN);
    run.step();
    run.end();
    assert!(run.guard.take_records().is_empty());
}

#[test]
fn a_logged_record_is_not_returned_again_on_refold() {
    let mut run = Run::new(json!({}));
    run.step();
    run.event("session.turn.failed", json!({ "error": "boom" }));
    run.event("codemax.turn", json!({ "turn": 1 }));
    assert!(run.guard.take_records().is_empty());
}

#[test]
fn plan_mode_offers_no_escalate() {
    let run = Run::new(json!({ "mode": "plan" }));
    assert!(!run.guard.offers_escalate());
}

use super::{Action, Kind};

/// Applies a queue action the way the plugin does, and returns its text.
fn queued(run: &mut Run) -> (Kind, String) {
    let actions = run.guard.take_actions();
    let Some(Action::Queue {
        key,
        kind,
        of,
        text,
    }) = actions
        .into_iter()
        .find(|a| matches!(a, Action::Queue { .. }))
    else {
        panic!("nothing queued");
    };
    let (name, round) = match &kind {
        Kind::Review { round, .. } => ("review", *round),
        Kind::Fix { round } => ("fix", *round),
        Kind::User => unreachable!(),
    };
    run.event(
        "codemax.queued",
        json!({ "key": key, "kind": name, "round": round, "of": of, "text": text }),
    );
    (kind, text)
}

fn answer(run: &mut Run, text: &str) {
    run.event("session.assistant", json!({ "text": text }));
}

fn verdict_text(verdict: &str, findings: Value) -> String {
    format!(
        "Checked.\n```json\n{}\n```",
        json!({ "verdict": verdict, "findings": findings })
    )
}

#[test]
fn a_review_that_asks_for_changes_sends_them_back_then_reviews_again() {
    let mut run = Run::new(json!({ "plan": PLAN }));
    run.step();
    run.edit("src/lib.rs", "a", "b");
    run.end();
    let (kind, text) = queued(&mut run);
    assert_eq!(kind, Kind::Review { round: 1, of: 1 });
    assert!(text.starts_with("[Codemax review, round 1 of 2]"), "{text}");
    assert!(
        text.contains("The user's request:\nfix the test")
            && text.contains("Files changed: src/lib.rs"),
        "{text}"
    );

    // The review turn: on the review model, not watched, not recorded.
    run.event("session.user", json!({ "text": text }));
    assert!(run.guard.reviewing());
    assert!(!run.guard.offers_escalate());
    run.step();
    let finding = json!([{ "file": "src/lib.rs", "line": 3, "text": "b should be c" }]);
    answer(&mut run, &verdict_text("changes", finding));
    run.end();
    let actions = run.guard.take_actions();
    let Action::Reviewed {
        round, verdict, of, ..
    } = &actions[0]
    else {
        panic!("{actions:?}")
    };
    assert_eq!(
        (*round, *of, verdict["verdict"].as_str()),
        (1, 1, Some("changes"))
    );
    let Action::Queue { kind, text, .. } = &actions[1] else {
        panic!("{actions:?}")
    };
    assert_eq!(*kind, Kind::Fix { round: 1 });
    assert!(text.contains("- src/lib.rs:3: b should be c"), "{text}");
    let records = run.guard.take_records();
    assert_eq!(
        records.len(),
        1,
        "the review turn leaves no codemax.turn: {records:?}"
    );

    // The fix turn, then round 2 approves.
    let fix = text.clone();
    let Action::Queue { key, of, .. } = &actions[1] else {
        unreachable!()
    };
    run.event(
        "codemax.queued",
        json!({ "key": key, "kind": "fix", "round": 1, "of": of, "text": fix }),
    );
    run.event("session.user", json!({ "text": fix }));
    run.step();
    run.edit("src/lib.rs", "b", "c");
    run.end();
    let (kind, review) = queued(&mut run);
    assert_eq!(kind, Kind::Review { round: 2, of: 3 });
    assert!(
        review.contains("round 2 of 2") && review.contains("fix the test"),
        "{review}"
    );
    run.event("session.user", json!({ "text": review }));
    answer(&mut run, &verdict_text("approve", json!([])));
    run.end();
    let actions = run.guard.take_actions();
    assert_eq!(actions.len(), 1, "approved: nothing queued");
    assert!(matches!(&actions[0], Action::Reviewed { round: 2, .. }));
}

#[test]
fn block_no_verdict_and_the_last_round_stop_with_the_user() {
    for (answer_text, rounds) in [
        (
            verdict_text("block", json!([{ "text": "deletes user data" }])),
            2,
        ),
        ("Looks fine to me.".to_owned(), 2),
        (verdict_text("changes", json!([{ "text": "still off" }])), 1),
    ] {
        let mut run = Run::new(json!({ "review_rounds": rounds }));
        run.step();
        run.edit("a.rs", "x", "y");
        run.end();
        let (_, text) = queued(&mut run);
        run.event("session.user", json!({ "text": text }));
        answer(&mut run, &answer_text);
        run.end();
        let actions = run.guard.take_actions();
        assert_eq!(actions.len(), 1, "{answer_text}: {actions:?}");
        let Action::Reviewed { verdict, .. } = &actions[0] else {
            panic!()
        };
        assert!(["block", "none", "changes"].contains(&verdict["verdict"].as_str().unwrap()));
    }
}

#[test]
fn nothing_is_reviewed_without_changes_failed_turns_or_with_review_off() {
    let mut run = Run::new(json!({}));
    run.step();
    run.call("fs.read", json!({ "path": "a" }), "ok", json!("x"));
    run.end();
    assert!(run.guard.take_actions().is_empty(), "no files changed");

    let mut run = Run::new(json!({ "review": false }));
    run.step();
    run.edit("a.rs", "x", "y");
    run.end();
    assert!(run.guard.take_actions().is_empty(), "review off");

    let mut run = Run::new(json!({}));
    run.step();
    run.edit("a.rs", "x", "y");
    run.event("session.turn.failed", json!({ "error": "boom" }));
    assert!(run.guard.take_actions().is_empty(), "a failed turn");
}

#[test]
fn logged_reviews_and_queued_turns_are_not_redone_on_refold() {
    let mut run = Run::new(json!({}));
    run.step();
    run.edit("a.rs", "x", "y");
    run.end();
    let text = run.guard.review_prompt_for_test();
    run.event(
        "codemax.queued",
        json!({ "key": "review:1:1", "kind": "review", "round": 1, "of": 1, "text": text }),
    );
    assert!(
        run.guard.take_actions().is_empty(),
        "the queue is in the log"
    );
    run.event("session.user", json!({ "text": text }));
    assert!(run.guard.reviewing(), "a queued turn is known by its text");
    answer(&mut run, &verdict_text("approve", json!([])));
    run.end();
    run.event(
        "codemax.reviewed",
        json!({ "turn": 2, "verdict": "approve" }),
    );
    assert!(run.guard.take_actions().is_empty());
}

#[test]
fn the_review_model_is_the_plan_model_unless_set() {
    assert_eq!(
        Run::new(json!({ "plan": PLAN }))
            .guard
            .review_model()
            .as_deref(),
        Some(PLAN)
    );
    let set = Run::new(json!({ "plan": PLAN, "review_model": "openrouter/x" }));
    assert_eq!(set.guard.review_model().as_deref(), Some("openrouter/x"));
}

#[test]
fn handback_off_fires_nothing_and_offers_no_escalate() {
    let cfg = Config::from_json(&json!({ "handback": false, "repeat": 3 }));
    assert_eq!((cfg.repeat, cfg.budget, cfg.asked), (None, None, false));
    assert!(cfg.review, "reviews still run");
    let mut run = Run::new(json!({ "handback": false }));
    for _ in 0..6 {
        failing_edit(&mut run);
    }
    assert!(run.fired.is_empty());
    assert!(!run.guard.offers_escalate());
}
