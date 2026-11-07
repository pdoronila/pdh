//! The router (`model@1`): picks a provider for each model request from the
//! active agent's model list, falls back on rate limits and outages, prices
//! every call and enforces token and dollar budgets.
//!
//! ```toml
//! [[plugin]]
//! slot = "model"
//! native = "router"
//! config = { models = ["anthropic/claude-opus-5-5", "bedrock/anthropic.claude-…"],
//!            agent = "planner", budget = { tokens = 2_000_000, dollars = 5.0 },
//!            session_budget = { dollars = 20.0 }, cooldown_s = 60 }
//! ```
//!
//! - **Providers** are the `model-provider@1` collection: model plugins whose
//!   profile entry says `as = "model-provider@1"`, named by their slot (their
//!   `info.provider`). A model is `<provider>/<model id>`; a bare provider
//!   uses its configured model. With no `models`, every provider is tried in
//!   profile order.
//! - **Each request** emits `model.routed {provider, model, agent, attempt,
//!   reason}`: `preferred`, `override` (from `/model`, a `model.selected`
//!   event) or `fallback:<cause>`. A 429 is `rate_limit`, 529 or
//!   "overloaded" is `overloaded`, 5xx/connect/timeout is `outage`: the
//!   provider cools down (`cooldown_s`, or a `retry-after` in the error) and
//!   the next model is tried. Other errors (a 400) fail the request.
//! - **After each response** `model.cost {provider, model, agent, usage,
//!   dollars}`, priced by `model-catalog@1` (null when unpriced).
//! - **Budgets:** `budget` (this agent) and `session_budget` (the session,
//!   including what subagents report in `subagent.finished`). Over budget,
//!   the request is refused and `budget.exceeded` logged. Spend is folded
//!   from the log at mount, so it survives remounts and resumes.
//! - **Per-day budgets** (`daily_budget`) count every session's spend in a
//!   `budget-ledger@1` ledger (`ledger`, default `self-improvement`).
//! - **Self-improvement runs** (`self_improvement = true`, set by an agent
//!   with `kind = "self-improvement"`) are hard-limited: without both a
//!   `session_budget` (the task) and a `daily_budget`, or without the
//!   ledger, every request is refused.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use pdh_kernel::{
    BoxError, BoxFuture, Context, Event, Kernel, Manifest, Plugin, ServiceError, ServiceObj,
};
use serde_json::{Value, json};

use crate::svc;

#[derive(Clone, Debug, Default)]
struct Budget {
    tokens: Option<u64>,
    dollars: Option<f64>,
}

impl Budget {
    fn is_set(&self) -> bool {
        self.tokens.is_some() || self.dollars.is_some()
    }

    fn from(v: &Value) -> Self {
        Self {
            tokens: v["tokens"].as_u64(),
            dollars: v["dollars"].as_f64(),
        }
    }
}

#[derive(Clone, Debug)]
struct Settings {
    models: Vec<String>,
    agent: String,
    budget: Budget,
    session_budget: Budget,
    daily_budget: Budget,
    ledger: String,
    self_improvement: bool,
    cooldown: Duration,
    fallback_on: Vec<String>,
}

pub struct Router {
    manifest: Manifest,
    settings: Settings,
    kernel: Kernel,
    log_path: PathBuf,
}

impl Router {
    pub fn new(kernel: Kernel, log_path: PathBuf, config: &Value) -> Self {
        let strings = |v: &Value| -> Vec<String> {
            v.as_array()
                .into_iter()
                .flatten()
                .filter_map(|s| s.as_str().map(str::to_owned))
                .collect()
        };
        let fallback_on = match strings(&config["fallback_on"]) {
            v if v.is_empty() => vec!["rate_limit".into(), "overloaded".into(), "outage".into()],
            v => v,
        };
        Self {
            manifest: Manifest::new("pdh.router", env!("CARGO_PKG_VERSION"))
                .provides(svc("model@1"))
                .optionally(svc("model-provider@1"))
                .optionally(svc("model-catalog@1"))
                .optionally(svc("budget-ledger@1")),
            settings: Settings {
                models: strings(&config["models"]),
                agent: config["agent"].as_str().unwrap_or("default").to_owned(),
                budget: Budget::from(&config["budget"]),
                session_budget: Budget::from(&config["session_budget"]),
                daily_budget: Budget::from(&config["daily_budget"]),
                ledger: config["ledger"]
                    .as_str()
                    .unwrap_or("self-improvement")
                    .to_owned(),
                self_improvement: config["self_improvement"].as_bool().unwrap_or(false),
                cooldown: Duration::from_secs(config["cooldown_s"].as_u64().unwrap_or(60)),
                fallback_on,
            },
            kernel,
            log_path,
        }
    }
}

/// Spend so far: this session's model calls (by agent) and subagents'.
#[derive(Default, Debug, Clone)]
struct Spend {
    tokens: u64,
    dollars: f64,
    by_agent: HashMap<String, (u64, f64)>,
}

impl Spend {
    fn add(&mut self, agent: &str, tokens: u64, dollars: f64) {
        self.tokens += tokens;
        self.dollars += dollars;
        let a = self.by_agent.entry(agent.to_owned()).or_default();
        a.0 += tokens;
        a.1 += dollars;
    }

    fn fold(&mut self, e: &Event) {
        match e.topic.as_str() {
            "model.cost" => {
                let p = &e.payload;
                self.add(
                    p["agent"].as_str().unwrap_or("default"),
                    tokens_of(&p["usage"]),
                    p["dollars"].as_f64().unwrap_or(0.0),
                );
            }
            // Subagents count toward the session, not the parent's agent.
            "subagent.finished" => {
                self.tokens += e.payload["tokens"].as_u64().unwrap_or(0);
                self.dollars += e.payload["dollars"].as_f64().unwrap_or(0.0);
            }
            _ => {}
        }
    }
}

fn tokens_of(usage: &Value) -> u64 {
    usage["input_tokens"].as_u64().unwrap_or(0) + usage["output_tokens"].as_u64().unwrap_or(0)
}

impl Plugin for Router {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        // Spend and the `/model` override so far, from the log.
        let mut spend = Spend::default();
        let mut selected = None;
        self.kernel.flush_log()?;
        if self.log_path.exists() {
            for e in pdh_log::Reader::open(&self.log_path)?.filter_map(Result::ok) {
                spend.fold(&e);
                if e.topic == "model.selected" {
                    selected = model_ref(&e.payload);
                }
            }
        }
        let state = Arc::new(Mutex::new(State {
            spend,
            selected,
            cooling: HashMap::new(),
        }));
        // Subagents report their spend as they finish; `/model` picks.
        let s = Arc::clone(&state);
        ctx.on("subagent.finished", move |e| {
            let s = Arc::clone(&s);
            async move {
                s.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .spend
                    .fold(&e)
            }
        })?;
        let s = Arc::clone(&state);
        ctx.on("model.selected", move |e| {
            let s = Arc::clone(&s);
            async move {
                s.lock().unwrap_or_else(PoisonError::into_inner).selected = model_ref(&e.payload)
            }
        })?;
        ctx.provide(
            svc("model@1"),
            Arc::new(Service {
                ctx: ctx.clone(),
                settings: self.settings.clone(),
                state,
            }),
        )?;
        Ok(())
    }
}

/// `{provider, model}` from an event payload.
fn model_ref(p: &Value) -> Option<String> {
    let provider = p["provider"].as_str()?;
    Some(match p["model"].as_str().filter(|m| !m.is_empty()) {
        Some(m) => format!("{provider}/{m}"),
        None => provider.to_owned(),
    })
}

struct State {
    spend: Spend,
    /// The `/model` override, as `provider/model`.
    selected: Option<String>,
    /// Provider → when it may be tried again.
    cooling: HashMap<String, Instant>,
}

struct Service {
    ctx: Context,
    settings: Settings,
    state: Arc<Mutex<State>>,
}

/// Why a provider failed, if it is worth trying the next one.
pub fn classify(error: &str) -> Option<&'static str> {
    let lower = error.to_ascii_lowercase();
    let status = lower
        .split("http ")
        .skip(1)
        .find_map(|rest| rest.get(..3).and_then(|s| s.parse::<u16>().ok()));
    match status {
        Some(429) => return Some("rate_limit"),
        Some(529) => return Some("overloaded"),
        Some(s) if s >= 500 => return Some("outage"),
        Some(_) => {}
        None => {}
    }
    if lower.contains("overloaded") {
        Some("overloaded")
    } else if lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("too many requests")
    {
        Some("rate_limit")
    } else if status.is_none()
        && [
            "connect",
            "timed out",
            "timeout",
            "connection",
            "dns",
            "unreachable",
            "process plugin",
        ]
        .iter()
        .any(|w| lower.contains(w))
    {
        Some("outage")
    } else {
        None
    }
}

/// A `retry-after` hint in an error message, in seconds.
fn retry_after(error: &str) -> Option<u64> {
    let lower = error.to_ascii_lowercase();
    let i = lower.find("retry-after")?;
    lower[i + 11..]
        .trim_start_matches([':', ' ', '"', '='])
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

impl Service {
    fn err(&self, msg: String) -> ServiceError {
        ServiceError::Failed(msg)
    }

    fn emit(&self, topic: &str, payload: Value, cause: Option<u64>) -> Result<u64, ServiceError> {
        match cause {
            Some(c) => self.ctx.emit_caused(topic, payload, c),
            None => self.ctx.emit(topic, payload),
        }
        .map_err(|e| self.err(e.to_string()))
    }

    /// The ledger, when per-day accounting is on.
    fn ledger(&self) -> Option<pdh_kernel::Service> {
        (self.settings.daily_budget.is_set() || self.settings.self_improvement)
            .then(|| self.ctx.inject(&svc("budget-ledger@1")).ok().flatten())
            .flatten()
    }

    /// Today's `(tokens, dollars)` in the ledger.
    async fn today(&self, ledger: &pdh_kernel::Service) -> Result<(u64, f64), ServiceError> {
        let v = ledger
            .call("today", json!({ "ledger": self.settings.ledger }))
            .await?;
        Ok((
            v["tokens"].as_u64().unwrap_or(0),
            v["dollars"].as_f64().unwrap_or(0.0),
        ))
    }

    async fn check_budgets(&self, cause: Option<u64>) -> Result<(), ServiceError> {
        let mut day = (0u64, 0.0f64);
        if self.settings.self_improvement {
            let mut missing = Vec::new();
            if !self.settings.session_budget.is_set() {
                missing.push("a task budget (session_budget)");
            }
            if !self.settings.daily_budget.is_set() {
                missing.push("a daily_budget");
            }
            if self.ledger().is_none() {
                missing.push("the budget-ledger@1 service");
            }
            if !missing.is_empty() {
                self.emit(
                    "budget.exceeded",
                    json!({ "scope": "missing", "agent": self.settings.agent, "missing": missing }),
                    cause,
                )?;
                return Err(self.err(format!(
                    "budget missing: self-improvement runs need hard limits; missing {}",
                    missing.join(", ")
                )));
            }
        }
        if let Some(ledger) = self.ledger() {
            day = self.today(&ledger).await?;
        }
        let (spend, agent_spend) = {
            let s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let a = s
                .spend
                .by_agent
                .get(&self.settings.agent)
                .copied()
                .unwrap_or_default();
            (s.spend.clone(), a)
        };
        let checks = [
            ("agent", &self.settings.budget, agent_spend.0, agent_spend.1),
            (
                "session",
                &self.settings.session_budget,
                spend.tokens,
                spend.dollars,
            ),
            ("day", &self.settings.daily_budget, day.0, day.1),
        ];
        for (scope, b, tokens, dollars) in checks {
            let over = match (b.tokens, b.dollars) {
                (Some(t), _) if tokens >= t => Some(json!({ "tokens": t, "spent_tokens": tokens })),
                (_, Some(d)) if dollars >= d => {
                    Some(json!({ "dollars": d, "spent_dollars": dollars }))
                }
                _ => None,
            };
            if let Some(limit) = over {
                self.emit(
                    "budget.exceeded",
                    json!({ "scope": scope, "agent": self.settings.agent, "limit": limit }),
                    cause,
                )?;
                return Err(self.err(format!(
                    "budget exceeded ({scope} {}): {limit}",
                    self.settings.agent
                )));
            }
        }
        Ok(())
    }

    /// `budget.status {agent, scope, limit, spent}` for each configured
    /// budget (the cost panel shows them).
    fn budget_status(&self, cause: u64, day: Option<(u64, f64)>) -> Result<(), ServiceError> {
        let (spend, agent) = {
            let s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            (
                s.spend.clone(),
                s.spend
                    .by_agent
                    .get(&self.settings.agent)
                    .copied()
                    .unwrap_or_default(),
            )
        };
        for (scope, b, tokens, dollars) in [
            ("agent", &self.settings.budget, agent.0, agent.1),
            (
                "session",
                &self.settings.session_budget,
                spend.tokens,
                spend.dollars,
            ),
            (
                "day",
                &self.settings.daily_budget,
                day.map_or(0, |d| d.0),
                day.map_or(0.0, |d| d.1),
            ),
        ] {
            if b.tokens.is_none() && b.dollars.is_none() {
                continue;
            }
            self.emit(
                "budget.status",
                json!({ "agent": self.settings.agent, "scope": scope,
                        "limit": { "tokens": b.tokens, "dollars": b.dollars },
                        "spent": { "tokens": tokens, "dollars": dollars } }),
                Some(cause),
            )?;
        }
        Ok(())
    }

    /// Every provider's `info`, with its service.
    async fn providers(&self) -> Result<Vec<(Value, pdh_kernel::Service)>, ServiceError> {
        let all = self
            .ctx
            .inject_all(&svc("model-provider@1"))
            .map_err(|e| self.err(e.to_string()))?;
        let mut out = Vec::new();
        for p in all {
            let info = p
                .call("info", json!({}))
                .await
                .unwrap_or_else(|_| json!({}));
            out.push((info, p));
        }
        Ok(out)
    }

    async fn price(&self, provider: &str, model: &str, usage: &Value) -> Option<f64> {
        let catalog = self.ctx.inject(&svc("model-catalog@1")).ok().flatten()?;
        let v = catalog
            .call(
                "price",
                json!({ "provider": provider, "model": model, "usage": usage }),
            )
            .await
            .ok()?;
        v["dollars"].as_f64()
    }

    async fn complete(&self, args: Value) -> Result<Value, ServiceError> {
        let cause = args["cause"].as_u64();
        self.check_budgets(cause).await?;
        let providers = self.providers().await?;
        if providers.is_empty() {
            return Err(
                self.err("no model providers (add a slot with as = \"model-provider@1\")".into())
            );
        }
        // Candidates: the override, then the agent's list (or every provider).
        let mut candidates: Vec<(String, &'static str)> = Vec::new();
        let selected = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .selected
            .clone();
        if let Some(s) = selected {
            candidates.push((s, "override"));
        }
        if self.settings.models.is_empty() {
            for (info, _) in &providers {
                if let Some(p) = info["provider"].as_str() {
                    candidates.push((p.to_owned(), "preferred"));
                }
            }
        } else {
            candidates.extend(
                self.settings
                    .models
                    .iter()
                    .map(|m| (m.clone(), "preferred")),
            );
        }
        let now = Instant::now();
        let cooling: HashMap<String, Instant> = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .cooling
            .clone();
        // Cooling providers go last rather than nowhere.
        candidates.sort_by_key(|(c, _)| {
            cooling
                .get(c.split('/').next().unwrap_or_default())
                .is_some_and(|t| *t > now)
        });

        let mut failures: Vec<Value> = Vec::new();
        let mut fallback_cause: Option<String> = None;
        for (attempt, (candidate, why)) in candidates.iter().enumerate() {
            let (provider, model) = match candidate.split_once('/') {
                Some((p, m)) => (p.to_owned(), m.to_owned()),
                None => (candidate.clone(), String::new()),
            };
            let Some((info, service)) = providers
                .iter()
                .find(|(i, _)| i["provider"] == provider.as_str())
            else {
                failures.push(json!({ "provider": provider, "error": "no such provider" }));
                continue;
            };
            let model = if model.is_empty() {
                info["model"].as_str().unwrap_or_default().to_owned()
            } else {
                model
            };
            let reason = match &fallback_cause {
                Some(c) => format!("fallback:{c}"),
                None => (*why).to_owned(),
            };
            let routed = self.emit(
                "model.routed",
                json!({ "provider": provider, "model": model, "agent": self.settings.agent, "attempt": attempt + 1,
                        "reason": reason, "failed": failures }),
                cause,
            )?;
            let mut request = args.clone();
            request["model"] = json!(model);
            request["cause"] = json!(routed);
            match service.call("complete", request).await {
                Ok(response) => {
                    let usage = response["usage"].clone();
                    let dollars = self.price(&provider, &model, &usage).await;
                    self.state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .spend
                        .add(
                            &self.settings.agent,
                            tokens_of(&usage),
                            dollars.unwrap_or(0.0),
                        );
                    let cost = self.emit(
                        "model.cost",
                        json!({ "provider": provider, "model": model, "agent": self.settings.agent,
                                "usage": usage, "dollars": dollars }),
                        Some(routed),
                    )?;
                    let day = match self.ledger() {
                        Some(ledger) => {
                            let v = ledger
                                .call(
                                    "add",
                                    json!({ "ledger": self.settings.ledger, "tokens": tokens_of(&usage),
                                            "dollars": dollars.unwrap_or(0.0), "agent": self.settings.agent }),
                                )
                                .await?;
                            Some((
                                v["tokens"].as_u64().unwrap_or(0),
                                v["dollars"].as_f64().unwrap_or(0.0),
                            ))
                        }
                        None => None,
                    };
                    self.budget_status(cost, day)?;
                    return Ok(response);
                }
                Err(e) => {
                    let msg = e.to_string();
                    let class =
                        classify(&msg).filter(|c| self.settings.fallback_on.iter().any(|f| f == c));
                    failures.push(json!({ "provider": provider, "model": model, "error": msg.chars().take(300).collect::<String>(), "class": class }));
                    let Some(class) = class else {
                        return Err(self.err(msg));
                    };
                    let wait = retry_after(&msg)
                        .map(Duration::from_secs)
                        .unwrap_or(self.settings.cooldown);
                    self.state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .cooling
                        .insert(provider.clone(), Instant::now() + wait);
                    fallback_cause = Some(class.to_owned());
                }
            }
        }
        Err(self.err(format!("every provider failed: {}", Value::Array(failures))))
    }
}

impl ServiceObj for Service {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            match method {
                "complete" => self.complete(args).await,
                // The provider list (for `/model` pickers and the catalog).
                "providers" => {
                    let list: Vec<Value> = self
                        .providers()
                        .await?
                        .into_iter()
                        .map(|(i, _)| i)
                        .collect();
                    Ok(
                        json!({ "providers": list, "models": self.settings.models, "agent": self.settings.agent }),
                    )
                }
                other => Err(ServiceError::UnknownMethod(other.to_owned())),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_are_classified() {
        assert_eq!(
            classify("HTTP 429 from https://api.anthropic.com/v1/messages: {...}"),
            Some("rate_limit")
        );
        assert_eq!(
            classify("HTTP 529 from x: overloaded_error"),
            Some("overloaded")
        );
        assert_eq!(classify("HTTP 503 from x"), Some("outage"));
        assert_eq!(classify("HTTP 400 from x: invalid model"), None);
        assert_eq!(
            classify("error sending request: connection refused"),
            Some("outage")
        );
        assert_eq!(classify("model said no"), None);
        assert_eq!(retry_after("HTTP 429 from x: retry-after: 7"), Some(7));
        assert_eq!(retry_after("HTTP 429"), None);
    }
}
