//! `prompt-assembler` (world `service-plugin`): the system prompt from
//! `prompt-section@1` providers.
//!
//! `prompt@1.assemble {budget_tokens?}` → `{text, tokens, sections,
//! dropped}`. Sections are sorted by `order`; when the estimate (chars / 4)
//! exceeds the budget, optional sections are dropped, lowest `priority`
//! first. Each assembled section is logged as `context.injected {kind:
//! "prompt_section", plugin, section, tokens, order}` (and each drop as
//! `prompt.section.dropped`) whenever the assembled set changes, so the log
//! shows which plugin put which words in front of the model.
//!
//! The only state is a fingerprint of the last prompt, to log only changes.
//! A fresh instance (after a reload) logs the sections once more.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "service-plugin",
});

use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Mutex;

use exports::pdh::core::service::Guest;
use pdh::core::host;
use serde_json::{Value, json};

pub const DEFAULT_BUDGET: u64 = 12_000;

/// The workspace as section plugins see it.
const WORKSPACE: &str = "/workspace";

static LAST: Mutex<Option<u64>> = Mutex::new(None);

struct Assembler;

#[derive(Debug, Clone, PartialEq)]
pub struct Section {
    pub plugin: String,
    pub id: String,
    pub order: i64,
    pub priority: i64,
    pub optional: bool,
    pub text: String,
}

impl Section {
    pub fn tokens(&self) -> u64 {
        (self.text.chars().count() as u64).div_ceil(4)
    }
}

pub fn parse(v: &Value) -> Option<Section> {
    let text = v["text"].as_str()?.to_owned();
    if text.trim().is_empty() {
        return None;
    }
    Some(Section {
        plugin: v["plugin"].as_str().unwrap_or("?").to_owned(),
        id: v["id"].as_str().unwrap_or("section").to_owned(),
        order: v["order"].as_i64().unwrap_or(500),
        priority: v["priority"].as_i64().unwrap_or(50),
        optional: v["optional"].as_bool().unwrap_or(false),
        text,
    })
}

/// Sorts `sections` and drops optional ones, lowest priority first (latest
/// `order` breaking ties), until they fit `budget`. Returns the kept
/// sections, the dropped ones and the kept total.
pub fn fit(mut sections: Vec<Section>, budget: u64) -> (Vec<Section>, Vec<Section>, u64) {
    sections.sort_by(|a, b| (a.order, &a.plugin, &a.id).cmp(&(b.order, &b.plugin, &b.id)));
    let mut dropped = Vec::new();
    let mut total: u64 = sections.iter().map(Section::tokens).sum();
    while total > budget {
        let victim = sections
            .iter()
            .enumerate()
            .filter(|(_, s)| s.optional)
            .min_by_key(|(_, s)| (s.priority, std::cmp::Reverse(s.order)))
            .map(|(i, _)| i);
        let Some(i) = victim else { break };
        let s = sections.remove(i);
        total -= s.tokens();
        dropped.push(s);
    }
    (sections, dropped, total)
}

pub fn fingerprint(kept: &[Section], dropped: &[Section]) -> u64 {
    let mut h = DefaultHasher::new();
    for s in kept {
        (&s.plugin, &s.id, &s.text).hash(&mut h);
    }
    for s in dropped {
        ("dropped", &s.id).hash(&mut h);
    }
    h.finish()
}

fn emit(topic: &str, payload: Value) {
    host::emit(topic, &payload.to_string());
}

async fn assemble(budget: u64) -> Value {
    let context = json!({ "context": { "workspace": WORKSPACE } }).to_string();
    let mut sections = Vec::new();
    for result in
        host::call_service_all("prompt-section@1".into(), "sections".into(), context).await
    {
        match result.map(|text| serde_json::from_str::<Value>(&text)) {
            Ok(Ok(Value::Array(list))) => sections.extend(list.iter().filter_map(parse)),
            Ok(_) => host::log("warn", "a prompt-section provider returned a non-list"),
            Err(error) => emit("prompt.section.failed", json!({ "error": error })),
        }
    }
    let (kept, dropped, total) = fit(sections, budget);
    let print = fingerprint(&kept, &dropped);
    let changed = {
        let mut last = LAST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let changed = *last != Some(print);
        *last = Some(print);
        changed
    };
    if changed {
        for s in &kept {
            emit(
                "context.injected",
                json!({ "kind": "prompt_section", "plugin": s.plugin, "section": s.id, "tokens": s.tokens(), "order": s.order }),
            );
        }
        for s in &dropped {
            emit(
                "prompt.section.dropped",
                json!({ "plugin": s.plugin, "section": s.id, "tokens": s.tokens(), "budget": budget }),
            );
        }
    }
    let text = kept
        .iter()
        .map(|s| s.text.trim_end())
        .collect::<Vec<_>>()
        .join("\n\n");
    json!({
        "text": text,
        "tokens": total,
        "sections": kept.iter().map(|s| json!({ "plugin": s.plugin, "id": s.id, "tokens": s.tokens() })).collect::<Vec<_>>(),
        "dropped": dropped.iter().map(|s| s.id.clone()).collect::<Vec<_>>(),
    })
}

impl Guest for Assembler {
    async fn call(method: String, args: String) -> Result<String, String> {
        if method != "assemble" {
            return Err(format!("unknown method {method}"));
        }
        let args: Value = serde_json::from_str(&args).unwrap_or_default();
        let config: Value = serde_json::from_str(&host::config()).unwrap_or_default();
        let budget = args["budget_tokens"]
            .as_u64()
            .or_else(|| config["budget_tokens"].as_u64())
            .unwrap_or(DEFAULT_BUDGET);
        Ok(assemble(budget).await.to_string())
    }
}

export!(Assembler);

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn section(id: &str, order: i64, priority: i64, optional: bool, chars: usize) -> Section {
        Section {
            plugin: "p".into(),
            id: id.into(),
            order,
            priority,
            optional,
            text: "x".repeat(chars),
        }
    }

    #[test]
    fn sorts_by_order_and_drops_low_priority_optional_sections_first() {
        let sections = vec![
            section("rules", 300, 90, false, 400),
            section("base", 100, 100, false, 400),
            section("skills", 400, 40, true, 400),
            section("tips", 500, 10, true, 400),
        ];
        let (kept, dropped, total) = fit(sections.clone(), 300);
        let ids: Vec<_> = kept.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["base", "rules", "skills"]);
        assert_eq!(dropped[0].id, "tips");
        assert_eq!(total, 300);
        // Required sections stay even over budget.
        let (kept, dropped, _) = fit(sections, 10);
        assert_eq!(kept.len(), 2);
        assert_eq!(dropped.len(), 2);
    }

    #[test]
    fn parse_skips_empty_text_and_fills_defaults() {
        assert_eq!(parse(&json!({ "id": "a", "text": "  " })), None);
        let s = parse(&json!({ "text": "hi" })).unwrap();
        assert_eq!((s.order, s.priority, s.optional), (500, 50, false));
        assert_eq!(s.plugin, "?");
    }

    #[test]
    fn fingerprints_change_with_text_or_drops() {
        let a = [section("a", 1, 1, false, 3)];
        let b = [section("a", 1, 1, false, 4)];
        assert_eq!(fingerprint(&a, &[]), fingerprint(&a, &[]));
        assert_ne!(fingerprint(&a, &[]), fingerprint(&b, &[]));
        assert_ne!(fingerprint(&a, &[]), fingerprint(&a, &b));
    }
}
