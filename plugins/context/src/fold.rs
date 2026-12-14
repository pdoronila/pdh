//! The context fold (ADR 0035): what the session's next model request
//! carries, from its events. Pure, so it is tested natively.

use std::collections::BTreeMap;

use serde_json::{Value, json};

/// What `claude -p` adds around PDH's prompt (its billing line, SDK line,
/// account and environment blocks): about 1.7 KB, measured 2026-11-28.
pub const CLAUDE_WRAPPER_TOKENS: u64 = 450;

/// One plan window (`five_hour`, `seven_day`).
#[derive(Debug, Clone, PartialEq)]
pub struct Window {
    pub kind: String,
    pub utilization: f64,
    pub status: String,
    pub resets_at: Option<u64>,
}

#[derive(Debug, Default)]
pub struct Fold {
    /// Prompt sections now in the system prompt: `(plugin, section)` →
    /// tokens, from the newest batch of `context.injected`.
    sections: BTreeMap<(String, String), u64>,
    last_section_seq: Option<u64>,
    /// Skills loaded into the conversation: name → bytes.
    skills: BTreeMap<String, u64>,
    /// The last turn request's tool specs, in bytes.
    tool_bytes: u64,
    /// The last turn response: input, cached, provider, model.
    pub input: u64,
    pub cached: u64,
    pub provider: String,
    pub model: String,
    /// The compactor's numbers (`context.limit`).
    pub limit: Option<u64>,
    pub window: Option<u64>,
    pub trim_at: Option<u64>,
    /// What trimming and compaction took out, in tokens, and how often.
    trimmed: (u64, u64),
    compacted: (u64, u64),
    /// The newest plan windows (`model.plan_limits`), with the event's time.
    pub plan: Vec<Window>,
    pub plan_at: String,
}

/// A side call (compaction, extraction) is not the conversation.
fn side_call(p: &Value) -> bool {
    p["purpose"]
        .as_str()
        .is_some_and(|s| !s.is_empty() && s != "turn")
}

fn bytes_of(v: &Value) -> u64 {
    match v {
        Value::Null => 0,
        Value::Object(o) if o.contains_key("$blob") => o["bytes"].as_u64().unwrap_or(0),
        other => other.to_string().len() as u64,
    }
}

impl Fold {
    /// Folds `{seq, ts, topic, payload}`; true if anything shown changed.
    pub fn apply(&mut self, e: &Value) -> bool {
        let p = &e["payload"];
        let seq = e["seq"].as_u64();
        match e["topic"].as_str().unwrap_or_default() {
            "context.injected" if p["kind"] == "prompt_section" => {
                // The assembler logs the whole set in one run of events:
                // a gap since the last one starts a new set.
                let fresh = match (self.last_section_seq, seq) {
                    (Some(last), Some(now)) => now != last + 1,
                    _ => true,
                };
                if fresh {
                    self.sections.clear();
                }
                self.last_section_seq = seq;
                let key = (
                    p["plugin"].as_str().unwrap_or("?").to_owned(),
                    p["section"].as_str().unwrap_or("?").to_owned(),
                );
                self.sections.insert(key, p["tokens"].as_u64().unwrap_or(0));
                true
            }
            "context.injected" if p["kind"] == "skill" => {
                let name = p["name"].as_str().unwrap_or("?").to_owned();
                self.skills.insert(name, p["bytes"].as_u64().unwrap_or(0));
                true
            }
            "prompt.section.dropped" => {
                let key = (
                    p["plugin"].as_str().unwrap_or("?").to_owned(),
                    p["section"].as_str().unwrap_or("?").to_owned(),
                );
                self.sections.remove(&key).is_some()
            }
            "model.request" if !side_call(p) => {
                self.tool_bytes = bytes_of(&p["tools"]);
                true
            }
            "model.response" if !side_call(p) => {
                let u = &p["usage"];
                self.input = u["input_tokens"].as_u64().unwrap_or(0);
                self.cached = u["cached_tokens"].as_u64().unwrap_or(0);
                self.provider = p["provider"].as_str().unwrap_or_default().to_owned();
                self.model = p["model"].as_str().unwrap_or_default().to_owned();
                true
            }
            "context.limit" => {
                self.limit = p["limit"].as_u64();
                self.window = p["window"].as_u64();
                self.trim_at = p["trim_at"].as_u64();
                true
            }
            "context.trimmed" => {
                let saved = p["tokens_before"]
                    .as_u64()
                    .unwrap_or(0)
                    .saturating_sub(p["tokens_after"].as_u64().unwrap_or(0));
                self.trimmed = (self.trimmed.0 + 1, self.trimmed.1 + saved);
                // The view shrank; the next response will say by how much.
                self.input = p["tokens_after"].as_u64().unwrap_or(self.input);
                true
            }
            "context.compacted" => {
                let saved = p["tokens_before"]
                    .as_u64()
                    .unwrap_or(0)
                    .saturating_sub(p["tokens_after"].as_u64().unwrap_or(0));
                self.compacted = (self.compacted.0 + 1, self.compacted.1 + saved);
                self.input = p["tokens_after"].as_u64().unwrap_or(self.input);
                if let Some(l) = p["limit"].as_u64() {
                    self.limit = Some(l);
                }
                true
            }
            "model.plan_limits" => {
                self.plan = p["limits"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|l| Window {
                        kind: l["type"].as_str().unwrap_or("?").to_owned(),
                        utilization: l["utilization"].as_f64().unwrap_or(0.0),
                        status: l["status"].as_str().unwrap_or("?").to_owned(),
                        resets_at: l["resets_at"].as_u64(),
                    })
                    .collect();
                self.plan_at = e["ts"].as_str().unwrap_or_default().to_owned();
                true
            }
            _ => false,
        }
    }

    /// Whether `claude -p` wraps the requests: claude-plan, and the
    /// custom Claude CLIs from Settings (`claude-<name>`).
    fn wrapped(&self) -> bool {
        self.provider.starts_with("claude-") || self.provider == "claude"
    }

    /// The parts of the last request, largest first: `(name, tokens)`.
    /// Messages are what is left of the input once the system prompt,
    /// tools and the `claude -p` wrapper are taken out.
    pub fn parts(&self) -> Vec<(String, u64)> {
        let system: u64 = self.sections.values().sum();
        let tools = self.tool_bytes / 4;
        let wrapper = if self.wrapped() {
            CLAUDE_WRAPPER_TOKENS
        } else {
            0
        };
        let messages = self.input.saturating_sub(system + tools + wrapper);
        let mut parts = vec![
            ("System prompt".to_owned(), system),
            ("Tool definitions".to_owned(), tools),
            ("Conversation".to_owned(), messages),
        ];
        if wrapper > 0 {
            parts.push(("claude -p wrapper (estimate)".to_owned(), wrapper));
        }
        parts.sort_by_key(|a| std::cmp::Reverse(a.1));
        parts
    }

    /// What counts against the limit: the last request's input.
    pub fn used(&self) -> u64 {
        self.input
    }

    /// The limit the ring fills toward: the compaction trigger, else the
    /// model's window.
    pub fn max(&self) -> Option<u64> {
        self.limit.or(self.window)
    }

    pub fn sections(&self) -> Vec<(String, u64)> {
        let mut v: Vec<(String, u64)> = self
            .sections
            .iter()
            .map(|((plugin, section), t)| (format!("{section} ({plugin})"), *t))
            .collect();
        v.sort_by_key(|a| std::cmp::Reverse(a.1));
        v
    }

    pub fn skills(&self) -> Vec<(String, u64)> {
        self.skills.iter().map(|(k, v)| (k.clone(), *v)).collect()
    }

    pub fn trimmed(&self) -> (u64, u64) {
        self.trimmed
    }

    pub fn compacted(&self) -> (u64, u64) {
        self.compacted
    }
}

/// `52k`, `1.2M`, `900`.
pub fn tokens(n: u64) -> String {
    match n {
        n if n >= 1_000_000 => format!("{:.1}M", n as f64 / 1e6),
        n if n >= 10_000 => format!("{}k", n / 1000),
        n if n >= 1000 => format!("{:.1}k", n as f64 / 1e3),
        n => n.to_string(),
    }
}

/// The ring's tone: `ok` below 70%, `warn` to 90%, `error` above.
pub fn tone(share: f64) -> &'static str {
    if share >= 0.9 {
        "error"
    } else if share >= 0.7 {
        "warn"
    } else {
        "ok"
    }
}

/// The `meter` view for the prompt area: one `gauge`.
pub fn meter(f: &Fold) -> Value {
    let Some(max) = f.max().filter(|_| f.input > 0) else {
        return json!({ "type": "gauge", "value": 0, "max": 0, "label": "", "detail": "No model call yet." });
    };
    let share = f.used() as f64 / max as f64;
    let mut detail = format!(
        "{} of {} · compacts at {}",
        tokens(f.used()),
        tokens(max),
        tokens(f.limit.unwrap_or(max))
    );
    for w in &f.plan {
        detail.push_str(&format!(
            " · {} {:.0}%",
            label(&w.kind),
            w.utilization * 100.0
        ));
    }
    json!({ "type": "gauge", "value": f.used(), "max": max, "tone": tone(share),
            "label": format!("{:.0}%", share * 100.0), "detail": detail })
}

/// `five_hour` → "5-hour", `seven_day` → "weekly".
pub fn label(kind: &str) -> String {
    match kind {
        "five_hour" => "5-hour".into(),
        "seven_day" => "weekly".into(),
        "seven_day_opus" => "weekly (Opus)".into(),
        other => other.replace('_', " "),
    }
}

/// The `context` view for the side panel.
pub fn view(f: &Fold) -> Value {
    let mut children = Vec::new();
    match f.max() {
        Some(max) if f.input > 0 => {
            children.push(json!({ "type": "stat", "label": "Context", "value":
                format!("{} of {} ({:.0}%)", tokens(f.used()), tokens(max), f.used() as f64 / max as f64 * 100.0) }));
        }
        _ => {
            children.push(json!({ "type": "stat", "label": "Context", "value": tokens(f.used()) }))
        }
    }
    if f.cached > 0 {
        children.push(json!({ "type": "stat", "label": "Cached", "value":
            format!("{} ({:.0}%)", tokens(f.cached), f.cached as f64 / f.input.max(1) as f64 * 100.0) }));
    }
    if let Some(l) = f.limit {
        children.push(json!({ "type": "stat", "label": "Compacts at", "value": tokens(l) }));
    }
    if let Some(t) = f.trim_at {
        children.push(json!({ "type": "stat", "label": "Trims at", "value": tokens(t) }));
    }
    if let Some(w) = f.window {
        children.push(json!({ "type": "stat", "label": "Window", "value": tokens(w) }));
    }
    if !f.model.is_empty() {
        children.push(
            json!({ "type": "text", "text": format!("Last request: {}/{}", f.provider, f.model) }),
        );
    }
    let rows: Vec<Value> = f
        .parts()
        .iter()
        .map(|(name, t)| {
            let share = if f.input > 0 {
                *t as f64 / f.input as f64 * 100.0
            } else {
                0.0
            };
            json!([name, tokens(*t), format!("{share:.0}%")])
        })
        .collect();
    children.push(json!({ "type": "table", "columns": ["Part", "Tokens", "Share"], "rows": rows }));
    let sections: Vec<Value> = f
        .sections()
        .iter()
        .map(|(name, t)| json!([name, tokens(*t)]))
        .collect();
    if !sections.is_empty() {
        children.push(
            json!({ "type": "panel", "title": "System prompt sections", "children": [
            { "type": "table", "columns": ["Section", "Tokens"], "rows": sections }] }),
        );
    }
    let skills: Vec<Value> = f
        .skills()
        .iter()
        .map(|(name, b)| json!([name, tokens(b / 4)]))
        .collect();
    if !skills.is_empty() {
        children.push(
            json!({ "type": "panel", "title": "Skills loaded", "children": [
            { "type": "table", "columns": ["Skill", "Tokens"], "rows": skills }] }),
        );
    }
    let (tn, ts) = f.trimmed();
    let (cn, cs) = f.compacted();
    if tn + cn > 0 {
        children.push(json!({ "type": "text", "text":
            format!("Trimmed {tn}× (−{}) · compacted {cn}× (−{})", tokens(ts), tokens(cs)) }));
    }
    if !f.plan.is_empty() {
        let mut plan = vec![
            json!({ "type": "text", "text": format!("As of {}", f.plan_at.get(..16).unwrap_or(&f.plan_at).replace('T', " ")) }),
        ];
        for w in &f.plan {
            plan.push(json!({ "type": "gauge", "value": (w.utilization * 1000.0).round() as u64, "max": 1000,
                "tone": tone(w.utilization), "label": format!("{} {:.0}%", label(&w.kind), w.utilization * 100.0),
                "detail": format!("{}{}", w.status, w.resets_at.map(|r| format!(" · resets at unix {r}")).unwrap_or_default()) }));
        }
        children.push(json!({ "type": "panel", "title": "Claude plan", "children": plan }));
    }
    json!({ "type": "panel", "title": "Context", "children": children })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(seq: u64, topic: &str, payload: Value) -> Value {
        json!({ "seq": seq, "ts": "2026-11-29T10:00:00Z", "topic": topic, "payload": payload })
    }

    fn session() -> Fold {
        let mut f = Fold::default();
        for e in [
            ev(
                1,
                "context.injected",
                json!({ "kind": "prompt_section", "plugin": "pdh.prompt.base", "section": "persona", "tokens": 15 }),
            ),
            ev(
                2,
                "context.injected",
                json!({ "kind": "prompt_section", "plugin": "pdh.skills", "section": "skills", "tokens": 2000 }),
            ),
            ev(
                3,
                "context.injected",
                json!({ "kind": "prompt_section", "plugin": "pdh.prompt.project-rules", "section": "project-rules", "tokens": 2700 }),
            ),
            ev(
                4,
                "context.limit",
                json!({ "limit": 160000, "window": 1000000, "trim_at": 100000 }),
            ),
            ev(
                5,
                "model.request",
                json!({ "tools": { "$blob": "x", "bytes": 20000 } }),
            ),
            ev(
                6,
                "model.response",
                json!({ "provider": "claude-plan", "model": "claude-opus-5-5",
                "usage": { "input_tokens": 52000, "cached_tokens": 48000, "output_tokens": 10 } }),
            ),
            ev(
                7,
                "model.request",
                json!({ "purpose": "compaction", "tools": [] }),
            ),
            ev(
                8,
                "model.response",
                json!({ "purpose": "compaction", "usage": { "input_tokens": 9 } }),
            ),
            ev(
                9,
                "context.injected",
                json!({ "kind": "skill", "name": "pdh-self-hosting", "bytes": 4000 }),
            ),
            ev(
                10,
                "model.plan_limits",
                json!({ "limits": [
                { "type": "five_hour", "utilization": 0.37, "status": "allowed", "resets_at": 1 },
                { "type": "seven_day", "utilization": 0.93, "status": "allowed_warning", "resets_at": 2 }] }),
            ),
        ] {
            f.apply(&e);
        }
        f
    }

    #[test]
    fn parts_add_up_to_the_last_input() {
        let f = session();
        let parts = f.parts();
        let total: u64 = parts.iter().map(|(_, t)| t).sum();
        assert_eq!(total, 52000);
        assert_eq!(parts[0].0, "Conversation");
        let get = |n: &str| parts.iter().find(|(k, _)| k == n).unwrap().1;
        assert_eq!(get("System prompt"), 4715);
        assert_eq!(get("Tool definitions"), 5000);
        assert_eq!(get("claude -p wrapper (estimate)"), CLAUDE_WRAPPER_TOKENS);
        assert_eq!(
            (f.used(), f.max()),
            (52000, Some(160000)),
            "side calls don't count"
        );
        assert_eq!(f.skills(), [("pdh-self-hosting".to_owned(), 4000)]);
    }

    #[test]
    fn a_new_section_set_replaces_the_old_and_drops_remove() {
        let mut f = session();
        f.apply(&ev(
            20,
            "context.injected",
            json!({ "kind": "prompt_section", "plugin": "p", "section": "only", "tokens": 7 }),
        ));
        assert_eq!(f.sections(), [("only (p)".to_owned(), 7)]);
        f.apply(&ev(
            21,
            "prompt.section.dropped",
            json!({ "plugin": "p", "section": "only" }),
        ));
        assert!(f.sections().is_empty());
    }

    #[test]
    fn trims_and_compactions_shrink_the_view_and_are_counted() {
        let mut f = session();
        f.apply(&ev(
            30,
            "context.trimmed",
            json!({ "tokens_before": 52000, "tokens_after": 30000 }),
        ));
        assert_eq!(f.used(), 30000);
        f.apply(&ev(
            31,
            "context.compacted",
            json!({ "tokens_before": 30000, "tokens_after": 8000, "limit": 120000 }),
        ));
        assert_eq!((f.used(), f.max()), (8000, Some(120000)));
        assert_eq!((f.trimmed(), f.compacted()), ((1, 22000), (1, 22000)));
    }

    #[test]
    fn the_meter_is_a_gauge_with_tone_and_plan() {
        let f = session();
        let m = meter(&f);
        assert_eq!(
            (m["type"].as_str(), m["value"].as_u64(), m["max"].as_u64()),
            (Some("gauge"), Some(52000), Some(160000))
        );
        assert_eq!(m["tone"], "ok");
        assert_eq!(m["label"], "32%");
        assert_eq!(
            m["detail"],
            "52k of 160k · compacts at 160k · 5-hour 37% · weekly 93%"
        );
        assert_eq!((tone(0.69), tone(0.7), tone(0.95)), ("ok", "warn", "error"));
        assert_eq!(meter(&Fold::default())["max"], 0, "nothing to show yet");
        let v = view(&f).to_string();
        for want in [
            "Conversation",
            "System prompt sections",
            "project-rules",
            "Skills loaded",
            "Claude plan",
            "weekly 93%",
            "Compacts at",
        ] {
            assert!(v.contains(want), "{want}: {v}");
        }
    }

    #[test]
    fn non_claude_providers_have_no_wrapper() {
        let mut f = session();
        f.apply(&ev(
            40,
            "model.response",
            json!({ "provider": "commandcode", "model": "glm", "usage": { "input_tokens": 9000 } }),
        ));
        assert!(!f.parts().iter().any(|(n, _)| n.contains("wrapper")));
        assert_eq!(tokens(1500), "1.5k");
        assert_eq!(tokens(2_500_000), "2.5M");
    }
}
