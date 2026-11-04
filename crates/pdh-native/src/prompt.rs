//! `prompt-assembler`: the system prompt from `prompt-section@1` providers.
//!
//! `prompt@1.assemble {budget_tokens?}` → `{text, sections, dropped}`.
//! Sections are sorted by `order`; when the estimate (chars / 4) exceeds
//! the budget, optional sections are dropped, lowest `priority` first.
//! Each assembled section is logged as `context.injected {kind:
//! "prompt_section", plugin, section, tokens}` (and each drop as
//! `prompt.section.dropped`) whenever the assembled set changes, so the log
//! shows which plugin put which words in front of the model.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use pdh_kernel::{BoxError, BoxFuture, Context, Manifest, Plugin, ServiceError, ServiceObj};
use serde_json::{Value, json};

use crate::svc;

pub const DEFAULT_BUDGET: u64 = 6_000;

pub struct PromptAssembler {
    manifest: Manifest,
    workspace: PathBuf,
    budget: u64,
}

impl PromptAssembler {
    pub fn new(workspace: PathBuf, config: &Value) -> Self {
        Self {
            manifest: Manifest::new("pdh.prompt-assembler", env!("CARGO_PKG_VERSION"))
                .provides(svc("prompt@1"))
                .optionally(svc("prompt-section@1")),
            workspace,
            budget: config["budget_tokens"].as_u64().unwrap_or(DEFAULT_BUDGET),
        }
    }
}

impl Plugin for PromptAssembler {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        ctx.provide(
            svc("prompt@1"),
            Arc::new(Assembler {
                ctx: ctx.clone(),
                workspace: self.workspace.clone(),
                budget: self.budget,
                last: Mutex::new(None),
            }),
        )?;
        Ok(())
    }
}

struct Assembler {
    ctx: Context,
    workspace: PathBuf,
    budget: u64,
    /// Fingerprint of the last assembled prompt (events only on change).
    last: Mutex<Option<blake3::Hash>>,
}

#[derive(Debug, Clone)]
struct Section {
    plugin: String,
    id: String,
    order: i64,
    priority: i64,
    optional: bool,
    text: String,
}

impl Section {
    fn tokens(&self) -> u64 {
        (self.text.chars().count() as u64).div_ceil(4)
    }
}

impl ServiceObj for Assembler {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            if method != "assemble" {
                return Err(ServiceError::UnknownMethod(method.to_owned()));
            }
            let budget = args["budget_tokens"].as_u64().unwrap_or(self.budget);
            self.assemble(budget).await
        })
    }
}

impl Assembler {
    async fn assemble(&self, budget: u64) -> Result<Value, ServiceError> {
        let context = json!({ "workspace": self.workspace });
        let providers = self
            .ctx
            .inject_all(&svc("prompt-section@1"))
            .map_err(|e| ServiceError::Failed(e.to_string()))?;
        let mut sections = Vec::new();
        for provider in providers {
            match provider
                .call("sections", json!({ "context": context }))
                .await
            {
                Ok(Value::Array(list)) => sections.extend(list.iter().filter_map(parse)),
                Ok(other) => tracing::warn!(?other, "prompt-section provider returned non-list"),
                Err(error) => {
                    let _ = self.ctx.emit(
                        "prompt.section.failed",
                        json!({ "error": error.to_string() }),
                    );
                }
            }
        }
        sections.sort_by(|a, b| (a.order, &a.plugin, &a.id).cmp(&(b.order, &b.plugin, &b.id)));

        // Drop optional sections, lowest priority first, until within budget.
        let mut dropped: Vec<Section> = Vec::new();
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

        let text = sections
            .iter()
            .map(|s| s.text.trim_end())
            .collect::<Vec<_>>()
            .join("\n\n");
        let mut hasher = blake3::Hasher::new();
        for s in &sections {
            hasher.update(s.plugin.as_bytes());
            hasher.update(s.id.as_bytes());
            hasher.update(s.text.as_bytes());
        }
        for s in &dropped {
            hasher.update(b"dropped");
            hasher.update(s.id.as_bytes());
        }
        let fingerprint = hasher.finalize();
        let changed = {
            let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
            let changed = *last != Some(fingerprint);
            *last = Some(fingerprint);
            changed
        };
        if changed {
            for s in &sections {
                let _ = self.ctx.emit(
                    "context.injected",
                    json!({ "kind": "prompt_section", "plugin": s.plugin, "section": s.id, "tokens": s.tokens(), "order": s.order }),
                );
            }
            for s in &dropped {
                let _ = self.ctx.emit(
                    "prompt.section.dropped",
                    json!({ "plugin": s.plugin, "section": s.id, "tokens": s.tokens(), "budget": budget }),
                );
            }
        }
        Ok(json!({
            "text": text,
            "tokens": total,
            "sections": sections.iter().map(|s| json!({ "plugin": s.plugin, "id": s.id, "tokens": s.tokens() })).collect::<Vec<_>>(),
            "dropped": dropped.iter().map(|s| s.id.clone()).collect::<Vec<_>>(),
        }))
    }
}

fn parse(v: &Value) -> Option<Section> {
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
