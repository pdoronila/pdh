//! The router (`model@1`, world `service-plugin`): picks a provider for each
//! model request from the active agent's model list, falls back on rate
//! limits and outages, prices every call and enforces token and dollar
//! budgets.
//!
//! ```toml
//! [[plugin]]
//! slot = "model"
//! wasm = "../plugins-dist/router"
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
//!   event; one with `by: "codemax"`, a codemax handback (ADR 0029), goes
//!   ahead of it and clearing it brings the `/model` pick back) or
//!   `fallback:<cause>`. A 429 is `rate_limit`, 529 or
//!   "overloaded" is `overloaded`, 5xx/connect/timeout is `outage`: the
//!   provider cools down (`cooldown_s`, or a `retry-after` in the error) and
//!   the next model is tried. Other errors (a 400) fail the request.
//! - **`route`** in a request (`["local/<model>", "local", ...]`) names
//!   candidates tried first (reason `requested`), before the override and
//!   the agent's list; unknown providers are skipped with a `failed` entry,
//!   and cost, budgets and fallback apply as for any candidate. `purpose`
//!   (default `turn`) goes to the provider and into `model.routed` and
//!   `model.cost`.
//! - **After each response** `model.cost {provider, model, agent, usage,
//!   dollars, price_source}`, priced by `model-catalog@1` at API rates
//!   (Claude on the plan too; null when unpriced). `price_source` is where
//!   the price came from (`shipped`, `live`, `slot config`, a reference
//!   price; null without a catalog).
//! - A budget with only `tokens` never limits dollars: dollar limits are
//!   unlimited unless set.
//! - **Budgets:** `budget` (this agent) and `session_budget` (the session,
//!   including what subagents report in `subagent.finished`). Over budget,
//!   the router asks a human (`tool-registry@1` `ask`, a guarded approval
//!   named `budget.extend`) whether to allow one more budget's worth; a yes
//!   is logged as `budget.extended {scope, agent, tokens, dollars}` and
//!   raises that limit. A no, no registry, `ask_to_extend = false` or a
//!   `daily_budget` (always hard) refuses the request and logs
//!   `budget.exceeded`. Spend and extensions are folded from the log
//!   (`model.cost`, `subagent.finished`, `budget.extended`) on every
//!   request, so they survive reloads and resumes.
//! - **Per-day budgets** (`daily_budget`) count every session's spend in a
//!   `budget-ledger@1` ledger (`ledger`, default `self-improvement`).
//! - **Self-improvement runs** (`self_improvement = true`, set by an agent
//!   with `kind = "self-improvement"`) are hard-limited: without both a
//!   `session_budget` (the task) and a `daily_budget`, or without the
//!   ledger, every request is refused.
//!
//! Cooldowns live only in the instance: a reload forgets them.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "service-plugin",
});

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use exports::pdh::core::service::Guest;
use pdh::core::host;
use serde_json::{Value, json};

#[derive(Clone, Debug, Default)]
pub struct Budget {
    pub tokens: Option<u64>,
    pub dollars: Option<f64>,
}

impl Budget {
    fn is_set(&self) -> bool {
        self.tokens.is_some() || self.dollars.is_some()
    }

    /// This budget raised by the `(tokens, dollars)` a human allowed.
    pub fn extended(&self, by: (u64, f64)) -> Self {
        Self {
            tokens: self.tokens.map(|t| t + by.0),
            dollars: self.dollars.map(|d| d + by.1),
        }
    }

    /// How a spend goes over this budget, if it does.
    pub fn over(&self, tokens: u64, dollars: f64) -> Option<Value> {
        match (self.tokens, self.dollars) {
            (Some(t), _) if tokens >= t => Some(json!({ "tokens": t, "spent_tokens": tokens })),
            (_, Some(d)) if dollars >= d => Some(json!({ "dollars": d, "spent_dollars": dollars })),
            _ => None,
        }
    }

    fn from(v: &Value) -> Self {
        Self {
            tokens: v["tokens"].as_u64(),
            dollars: v["dollars"].as_f64(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub models: Vec<String>,
    pub agent: String,
    pub budget: Budget,
    pub session_budget: Budget,
    pub daily_budget: Budget,
    pub ledger: String,
    pub self_improvement: bool,
    /// Ask a human to extend an exhausted agent or session budget instead
    /// of refusing (default true). Daily budgets never ask.
    pub ask_to_extend: bool,
    pub cooldown: Duration,
    pub fallback_on: Vec<String>,
}

impl Settings {
    pub fn from_config(config: &Value) -> Self {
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
            ask_to_extend: config["ask_to_extend"].as_bool().unwrap_or(true),
            cooldown: Duration::from_secs(config["cooldown_s"].as_u64().unwrap_or(60)),
            fallback_on,
        }
    }
}

/// Spend so far: this session's model calls (by agent) and subagents'.
#[derive(Default, Debug, Clone)]
pub struct Spend {
    pub tokens: u64,
    pub dollars: f64,
    pub by_agent: HashMap<String, (u64, f64)>,
    /// What humans allowed on top of each budget, by [`extension_key`].
    pub extended: HashMap<String, (u64, f64)>,
}

/// The key a `budget.extended` scope and agent are kept under: the session
/// budget is shared, an agent budget is per agent.
pub fn extension_key(scope: &str, agent: &str) -> String {
    match scope {
        "agent" => format!("agent:{agent}"),
        other => other.to_owned(),
    }
}

impl Spend {
    fn add(&mut self, agent: &str, tokens: u64, dollars: f64) {
        self.tokens += tokens;
        self.dollars += dollars;
        let a = self.by_agent.entry(agent.to_owned()).or_default();
        a.0 += tokens;
        a.1 += dollars;
    }
}

/// `12.3M`, `450k`, `999`: token counts for people.
pub fn human(n: u64) -> String {
    match n {
        n if n >= 1_000_000 => format!("{:.1}M", n as f64 / 1e6),
        n if n >= 10_000 => format!("{}k", n / 1000),
        n => n.to_string(),
    }
}

/// `(tokens, dollars)` of a ledger answer.
fn totals(v: &Value) -> (u64, f64) {
    (
        v["tokens"].as_u64().unwrap_or(0),
        v["dollars"].as_f64().unwrap_or(0.0),
    )
}

/// Tokens a call counts against budgets: input and output, with prompt
/// cache reads at a tenth (their price ratio). `input_tokens` is the whole
/// prompt, cache reads included (the usage convention), so counting it whole
/// charged every step for the entire cached context again.
pub fn tokens_of(usage: &Value) -> u64 {
    let input = usage["input_tokens"].as_u64().unwrap_or(0);
    let cached = usage["cached_tokens"].as_u64().unwrap_or(0).min(input);
    input - cached + cached.div_ceil(10) + usage["output_tokens"].as_u64().unwrap_or(0)
}

/// `{provider, model}` from an event payload.
fn model_ref(p: &Value) -> Option<String> {
    let provider = p["provider"].as_str()?;
    Some(match p["model"].as_str().filter(|m| !m.is_empty()) {
        Some(m) => format!("{provider}/{m}"),
        None => provider.to_owned(),
    })
}

/// What the log says so far, and the instance's cooldowns.
#[derive(Default, Debug)]
pub struct State {
    pub spend: Spend,
    /// The `/model` override, as `provider/model`.
    pub selected: Option<String>,
    /// A codemax handback's override (`model.selected {by: "codemax"}`),
    /// tried before `selected`.
    pub handback: Option<String>,
    /// Provider → when it may be tried again.
    pub cooling: HashMap<String, Instant>,
    /// The newest seq folded.
    pub last: Option<u64>,
}

impl State {
    /// Folds one event (`{topic, payload}`).
    pub fn fold(&mut self, e: &Value) {
        let p = &e["payload"];
        match e["topic"].as_str().unwrap_or_default() {
            "model.cost" => self.spend.add(
                p["agent"].as_str().unwrap_or("default"),
                tokens_of(&p["usage"]),
                p["dollars"].as_f64().unwrap_or(0.0),
            ),
            // Subagents count toward the session, not the parent's agent.
            "subagent.finished" => {
                self.spend.tokens += p["tokens"].as_u64().unwrap_or(0);
                self.spend.dollars += p["dollars"].as_f64().unwrap_or(0.0);
            }
            "model.selected" if p["by"] == "codemax" => self.handback = model_ref(p),
            "model.selected" => self.selected = model_ref(p),
            "budget.extended" => {
                let key = extension_key(
                    p["scope"].as_str().unwrap_or_default(),
                    p["agent"].as_str().unwrap_or("default"),
                );
                let e = self.spend.extended.entry(key).or_default();
                e.0 += p["tokens"].as_u64().unwrap_or(0);
                e.1 += p["dollars"].as_f64().unwrap_or(0.0);
            }
            _ => {}
        }
    }
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn with_state<T>(f: impl FnOnce(&mut State) -> T) -> T {
    let mut guard = STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    f(guard.get_or_insert_with(State::default))
}

/// Folds what the log has gained since the last call.
fn catch_up() -> Result<(), String> {
    let last = with_state(|s| s.last);
    let topics = [
        "model.cost",
        "subagent.finished",
        "model.selected",
        "budget.extended",
    ]
    .map(String::from);
    let read: Value =
        serde_json::from_str(&host::read_log(last, &topics)?).map_err(|e| e.to_string())?;
    with_state(|s| {
        for e in read["events"].as_array().into_iter().flatten() {
            s.fold(e);
        }
        if let Some(seq) = read["last"].as_u64() {
            s.last = Some(seq);
        }
    });
    Ok(())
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
        Some(_) | None => {}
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
pub fn retry_after(error: &str) -> Option<u64> {
    let lower = error.to_ascii_lowercase();
    let i = lower.find("retry-after")?;
    lower[i + 11..]
        .trim_start_matches([':', ' ', '"', '='])
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

fn emit(topic: &str, payload: Value, cause: Option<u64>) -> Result<u64, String> {
    host::emit_caused(topic, &payload.to_string(), cause)
}

async fn call_async(service: &str, method: &str, args: Value) -> Result<Value, String> {
    let out = host::call_service(service.to_owned(), method.to_owned(), args.to_string()).await?;
    serde_json::from_str(&out).map_err(|e| e.to_string())
}

/// The candidate order for one request: `route` entries first (reason
/// `requested`), then the overrides (a codemax handback, then the `/model`
/// pick), then the agent's models (or every provider), with repeats dropped
/// and cooling providers moved last.
pub fn order_candidates(
    route: &[String],
    overrides: impl IntoIterator<Item = String>,
    models: &[String],
    providers: &[&str],
    cooling: &HashMap<String, Instant>,
    now: Instant,
) -> Vec<(String, &'static str)> {
    let mut candidates: Vec<(String, &'static str)> = Vec::new();
    candidates.extend(route.iter().map(|r| (r.clone(), "requested")));
    candidates.extend(overrides.into_iter().map(|s| (s, "override")));
    if models.is_empty() {
        candidates.extend(providers.iter().map(|p| ((*p).to_owned(), "preferred")));
    } else {
        candidates.extend(models.iter().map(|m| (m.clone(), "preferred")));
    }
    let mut seen = std::collections::HashSet::new();
    candidates.retain(|(c, _)| seen.insert(c.clone()));
    // Cooling providers go last rather than nowhere.
    candidates.sort_by_key(|(c, _)| {
        cooling
            .get(c.split('/').next().unwrap_or_default())
            .is_some_and(|t| *t > now)
    });
    candidates
}

/// `route` from a request: the strings in it.
pub fn route_of(args: &Value) -> Vec<String> {
    args["route"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r.as_str().filter(|r| !r.is_empty()).map(str::to_owned))
        .collect()
}

/// The request's purpose (`turn` when it names none).
pub fn purpose_of(args: &Value) -> String {
    args["purpose"]
        .as_str()
        .filter(|p| !p.is_empty())
        .unwrap_or("turn")
        .to_owned()
}

struct Router {
    settings: Settings,
}

impl Router {
    /// Calls the ledger when per-day accounting is on; `None` when it is
    /// off or no ledger is mounted.
    async fn ledger(&self, method: &str, args: Value) -> Result<Option<Value>, String> {
        if !(self.settings.daily_budget.is_set() || self.settings.self_improvement) {
            return Ok(None);
        }
        match call_async("budget-ledger@1", method, args).await {
            Ok(v) => Ok(Some(v)),
            Err(e) if e.starts_with("no provider for") => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Today's `(tokens, dollars)` in the ledger, if there is one.
    async fn today(&self) -> Result<Option<(u64, f64)>, String> {
        Ok(self
            .ledger("today", json!({ "ledger": self.settings.ledger }))
            .await?
            .map(|v| totals(&v)))
    }

    fn spent(&self) -> (Spend, (u64, f64)) {
        with_state(|s| {
            let agent = s
                .spend
                .by_agent
                .get(&self.settings.agent)
                .copied()
                .unwrap_or_default();
            (s.spend.clone(), agent)
        })
    }

    async fn check_budgets(&self, cause: Option<u64>) -> Result<(), String> {
        let today = self.today().await?;
        let ledger = today.is_some();
        if self.settings.self_improvement {
            let mut missing = Vec::new();
            if !self.settings.session_budget.is_set() {
                missing.push("a task budget (session_budget)");
            }
            if !self.settings.daily_budget.is_set() {
                missing.push("a daily_budget");
            }
            if !ledger {
                missing.push("the budget-ledger@1 service");
            }
            if !missing.is_empty() {
                emit(
                    "budget.exceeded",
                    json!({ "scope": "missing", "agent": self.settings.agent, "missing": missing }),
                    cause,
                )?;
                return Err(format!(
                    "budget missing: self-improvement runs need hard limits; missing {}",
                    missing.join(", ")
                ));
            }
        }
        let day = today.unwrap_or((0, 0.0));
        loop {
            catch_up()?;
            let Some((scope, budget, limit)) = self.first_over(day) else {
                return Ok(());
            };
            // Agent and session budgets may be extended by a human; the
            // daily one is the hard backstop.
            if scope != "day"
                && self.settings.ask_to_extend
                && self.ask_to_extend(scope, &budget, &limit, cause).await?
            {
                continue;
            }
            emit(
                "budget.exceeded",
                json!({ "scope": scope, "agent": self.settings.agent, "limit": limit }),
                cause,
            )?;
            return Err(format!(
                "budget exceeded ({scope} {}): {limit}",
                self.settings.agent
            ));
        }
    }

    /// Each configured budget with what it allows now (extensions included)
    /// and what has been spent against it: `(scope, budget, tokens, dollars)`.
    fn budgets(&self, day: Option<(u64, f64)>) -> Vec<(&'static str, Budget, u64, f64)> {
        let (spend, agent) = self.spent();
        let ext = |scope: &str| {
            spend
                .extended
                .get(&extension_key(scope, &self.settings.agent))
                .copied()
                .unwrap_or_default()
        };
        vec![
            (
                "agent",
                self.settings.budget.extended(ext("agent")),
                agent.0,
                agent.1,
            ),
            (
                "session",
                self.settings.session_budget.extended(ext("session")),
                spend.tokens,
                spend.dollars,
            ),
            (
                "day",
                self.settings.daily_budget.clone(),
                day.map_or(0, |d| d.0),
                day.map_or(0.0, |d| d.1),
            ),
        ]
    }

    /// The first budget the spend has reached, with how.
    fn first_over(&self, day: (u64, f64)) -> Option<(&'static str, Budget, Value)> {
        self.budgets(Some(day))
            .into_iter()
            .find_map(|(scope, b, tokens, dollars)| b.over(tokens, dollars).map(|l| (scope, b, l)))
    }

    /// Asks a human whether to allow one more of the configured budget for
    /// `scope`; logs `budget.extended` on a yes. `false` when nobody can be
    /// asked (no registry) or the answer is no.
    async fn ask_to_extend(
        &self,
        scope: &str,
        now: &Budget,
        limit: &Value,
        cause: Option<u64>,
    ) -> Result<bool, String> {
        let base = match scope {
            "agent" => &self.settings.budget,
            _ => &self.settings.session_budget,
        };
        let more = (base.tokens.unwrap_or(0), base.dollars.unwrap_or(0.0));
        let what = match scope {
            "agent" => format!("agent {}", self.settings.agent),
            _ => format!("this task ({})", self.settings.agent),
        };
        let mut amounts = Vec::new();
        if let (Some(t), Some(_)) = (now.tokens, base.tokens) {
            amounts.push(format!(
                "{} of {} tokens; allow another {}",
                human(limit["spent_tokens"].as_u64().unwrap_or(t)),
                human(t),
                human(more.0)
            ));
        }
        if let (Some(d), Some(_)) = (now.dollars, base.dollars) {
            amounts.push(format!(
                "${:.2} of ${d:.2}; allow another ${:.2}",
                limit["spent_dollars"].as_f64().unwrap_or(d),
                more.1
            ));
        }
        let reason = format!("budget reached for {what}: {}?", amounts.join(", "));
        // Unique per ask: the newest seq folded moves on with every event.
        let call_id = format!("budget-{scope}-{}", with_state(|s| s.last).unwrap_or(0));
        let input = json!({ "scope": scope, "agent": self.settings.agent, "limit": limit,
                            "allow_tokens": base.tokens.map(|_| more.0),
                            "allow_dollars": base.dollars.map(|_| more.1) });
        let answer = call_async(
            "tool-registry@1",
            "ask",
            json!({ "call_id": call_id, "name": "budget.extend", "input": input,
                    "reason": reason, "guarded": true, "cause": cause }),
        )
        .await;
        let approved = match answer {
            Ok(v) => v["approved"] == true,
            Err(e) if e.starts_with("no provider for") => return Ok(false),
            Err(e) => return Err(e),
        };
        if approved {
            emit(
                "budget.extended",
                json!({ "scope": scope, "agent": self.settings.agent,
                        "tokens": base.tokens.map(|_| more.0), "dollars": base.dollars.map(|_| more.1) }),
                cause,
            )?;
        }
        Ok(approved)
    }

    /// `budget.status {agent, scope, limit, spent}` for each configured
    /// budget (the cost panel shows them).
    fn budget_status(&self, cause: u64, day: Option<(u64, f64)>) -> Result<(), String> {
        catch_up()?;
        for (scope, b, tokens, dollars) in self.budgets(day) {
            if !b.is_set() {
                continue;
            }
            emit(
                "budget.status",
                json!({ "agent": self.settings.agent, "scope": scope,
                        "limit": { "tokens": b.tokens, "dollars": b.dollars },
                        "spent": { "tokens": tokens, "dollars": dollars } }),
                Some(cause),
            )?;
        }
        Ok(())
    }

    /// Every provider's `info`, by its index in the collection.
    async fn providers(&self) -> Vec<Value> {
        host::call_service_all(
            "model-provider@1".to_owned(),
            "info".to_owned(),
            "{}".to_owned(),
        )
        .await
        .into_iter()
        .map(|r| {
            r.ok()
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or_else(|| json!({}))
        })
        .collect()
    }

    /// The call's dollars and where its price came from.
    async fn price(&self, provider: &str, model: &str, usage: &Value) -> (Option<f64>, Value) {
        match call_async(
            "model-catalog@1",
            "price",
            json!({ "provider": provider, "model": model, "usage": usage }),
        )
        .await
        {
            Ok(v) => (v["dollars"].as_f64(), v["source"].clone()),
            Err(_) => (None, Value::Null),
        }
    }

    /// The models to try, in order: the caller's `route`, the codemax
    /// handback, the `/model` override, then the agent's list (or every
    /// provider), cooling providers last.
    fn candidates(&self, providers: &[Value], route: &[String]) -> Vec<(String, &'static str)> {
        let (handback, selected, cooling) =
            with_state(|s| (s.handback.clone(), s.selected.clone(), s.cooling.clone()));
        let names: Vec<&str> = providers
            .iter()
            .filter_map(|i| i["provider"].as_str())
            .collect();
        order_candidates(
            route,
            handback.into_iter().chain(selected),
            &self.settings.models,
            &names,
            &cooling,
            Instant::now(),
        )
    }

    async fn complete(&self, args: Value) -> Result<Value, String> {
        let cause = args["cause"].as_u64();
        self.check_budgets(cause).await?;
        let providers = self.providers().await;
        if providers.is_empty() {
            return Err("no model providers (add a slot with as = \"model-provider@1\")".into());
        }
        let mut failures: Vec<Value> = Vec::new();
        let mut fallback_cause: Option<String> = None;
        let purpose = purpose_of(&args);
        let route = route_of(&args);
        for (attempt, (candidate, why)) in self.candidates(&providers, &route).iter().enumerate() {
            let (provider, model) = match candidate.split_once('/') {
                Some((p, m)) => (p.to_owned(), m.to_owned()),
                None => (candidate.clone(), String::new()),
            };
            let Some(index) = providers
                .iter()
                .position(|i| i["provider"] == provider.as_str())
            else {
                failures.push(json!({ "provider": provider, "error": "no such provider" }));
                continue;
            };
            let model = if model.is_empty() {
                providers[index]["model"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            } else {
                model
            };
            let reason = match &fallback_cause {
                Some(c) => format!("fallback:{c}"),
                None => (*why).to_owned(),
            };
            let routed = emit(
                "model.routed",
                json!({ "provider": provider, "model": model, "agent": self.settings.agent, "attempt": attempt + 1,
                        "reason": reason, "purpose": purpose, "failed": failures }),
                cause,
            )?;
            let mut request = args.clone();
            request["model"] = json!(model);
            request["cause"] = json!(routed);
            request["purpose"] = json!(purpose);
            if let Some(obj) = request.as_object_mut() {
                // The route is the router's business, not the provider's.
                obj.remove("route");
            }
            let result = host::call_service_at(
                "model-provider@1".to_owned(),
                index as u32,
                "complete".to_owned(),
                request.to_string(),
            )
            .await;
            match result {
                Ok(text) => {
                    let response: Value =
                        serde_json::from_str(&text).unwrap_or(Value::String(text));
                    let usage = response["usage"].clone();
                    let (dollars, price_source) = self.price(&provider, &model, &usage).await;
                    let cost = emit(
                        "model.cost",
                        json!({ "provider": provider, "model": model, "agent": self.settings.agent,
                                "purpose": purpose, "usage": usage, "dollars": dollars,
                                "price_source": price_source }),
                        Some(routed),
                    )?;
                    let day = self
                        .ledger(
                            "add",
                            json!({ "ledger": self.settings.ledger, "tokens": tokens_of(&usage),
                                    "dollars": dollars.unwrap_or(0.0), "agent": self.settings.agent }),
                        )
                        .await?
                        .map(|v| totals(&v));
                    self.budget_status(cost, day)?;
                    let mut response = response;
                    // A caller that named a route learns which model answered.
                    if !route.is_empty() && response.is_object() {
                        response["routed"] = json!({ "provider": provider, "model": model });
                    }
                    return Ok(response);
                }
                Err(msg) => {
                    let class =
                        classify(&msg).filter(|c| self.settings.fallback_on.iter().any(|f| f == c));
                    failures.push(json!({ "provider": provider, "model": model, "error": msg.chars().take(300).collect::<String>(), "class": class }));
                    let Some(class) = class else {
                        return Err(msg);
                    };
                    let wait = retry_after(&msg)
                        .map(Duration::from_secs)
                        .unwrap_or(self.settings.cooldown);
                    with_state(|s| {
                        s.cooling.insert(provider.clone(), Instant::now() + wait);
                    });
                    fallback_cause = Some(class.to_owned());
                }
            }
        }
        Err(format!("every provider failed: {}", Value::Array(failures)))
    }
}

struct Plugin;

impl Guest for Plugin {
    async fn call(method: String, args: String) -> Result<String, String> {
        let config: Value = serde_json::from_str(&host::config()).unwrap_or_default();
        let router = Router {
            settings: Settings::from_config(&config),
        };
        let args: Value = serde_json::from_str(&args).unwrap_or_default();
        let out = match method.as_str() {
            "complete" => router.complete(args).await?,
            // The provider list (for `/model` pickers and the catalog).
            "providers" => json!({
                "providers": router.providers().await,
                "models": router.settings.models,
                "agent": router.settings.agent,
            }),
            other => return Err(format!("unknown method {other}")),
        };
        Ok(out.to_string())
    }
}

export!(Plugin);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_reads_count_a_tenth_against_budgets() {
        let usage =
            json!({ "input_tokens": 140_000, "cached_tokens": 130_000, "output_tokens": 500 });
        assert_eq!(tokens_of(&usage), 10_000 + 13_000 + 500);
        // No cache field: everything counts; a bad cached value never underflows.
        assert_eq!(
            tokens_of(&json!({ "input_tokens": 10, "output_tokens": 2 })),
            12
        );
        assert_eq!(
            tokens_of(&json!({ "input_tokens": 10, "cached_tokens": 99 })),
            1
        );
    }

    #[test]
    fn extensions_fold_per_scope_and_raise_only_set_limits() {
        let mut st = State::default();
        for e in [
            json!({ "topic": "budget.extended", "payload": { "scope": "session", "agent": "a", "tokens": 10 } }),
            json!({ "topic": "budget.extended", "payload": { "scope": "session", "agent": "b", "tokens": 5 } }),
            json!({ "topic": "budget.extended", "payload": { "scope": "agent", "agent": "a", "dollars": 2.0 } }),
        ] {
            st.fold(&e);
        }
        assert_eq!(st.spend.extended["session"], (15, 0.0));
        assert_eq!(st.spend.extended["agent:a"], (0, 2.0));
        let b = Budget {
            tokens: Some(10),
            dollars: None,
        }
        .extended((15, 2.0));
        assert_eq!((b.tokens, b.dollars), (Some(25), None));
        assert!(b.over(24, 99.0).is_none());
        assert_eq!(b.over(25, 0.0).unwrap()["tokens"], 25);
        assert_eq!(human(10_000_000), "10.0M");
        assert_eq!(human(450_123), "450k");
    }

    #[test]
    fn a_tokens_only_budget_never_limits_dollars() {
        let b = Budget::from(&json!({ "tokens": 1_000 }));
        assert!(b.is_set());
        assert_eq!(b.dollars, None);
        assert!(b.over(999, 1e9).is_none());
        assert!(b.over(1_000, 0.0).is_some());
        // Nothing set: no limit at all.
        let none = Budget::from(&Value::Null);
        assert!(!none.is_set());
        assert!(none.over(u64::MAX, f64::MAX).is_none());
    }

    #[test]
    fn a_route_goes_first_and_repeats_are_dropped() {
        let none = HashMap::new();
        let got = order_candidates(
            &["local/q".to_owned(), "a/x".to_owned()],
            Some("b/y".to_owned()),
            &["a/x".to_owned(), "c/z".to_owned()],
            &[],
            &none,
            Instant::now(),
        );
        assert_eq!(
            got,
            [
                ("local/q".to_owned(), "requested"),
                ("a/x".to_owned(), "requested"),
                ("b/y".to_owned(), "override"),
                ("c/z".to_owned(), "preferred"),
            ]
        );
        // No models: every provider; a cooling route entry still goes last.
        let mut cooling = HashMap::new();
        cooling.insert("local".to_owned(), Instant::now() + Duration::from_secs(30));
        let got = order_candidates(
            &["local".to_owned()],
            None,
            &[],
            &["anthropic"],
            &cooling,
            Instant::now(),
        );
        assert_eq!(
            got,
            [
                ("anthropic".to_owned(), "preferred"),
                ("local".to_owned(), "requested")
            ]
        );
    }

    #[test]
    fn a_handback_goes_after_the_route_and_ahead_of_the_pick() {
        let got = order_candidates(
            &["local/q".to_owned()],
            [Some("big/plan".to_owned()), Some("b/y".to_owned())]
                .into_iter()
                .flatten(),
            &["c/z".to_owned()],
            &[],
            &HashMap::new(),
            Instant::now(),
        );
        assert_eq!(
            got,
            [
                ("local/q".to_owned(), "requested"),
                ("big/plan".to_owned(), "override"),
                ("b/y".to_owned(), "override"),
                ("c/z".to_owned(), "preferred"),
            ]
        );
    }

    #[test]
    fn route_and_purpose_come_from_the_request() {
        let args = json!({ "route": ["local/q", "", 3, "local"], "purpose": "web.extract" });
        assert_eq!(route_of(&args), ["local/q", "local"]);
        assert_eq!(purpose_of(&args), "web.extract");
        assert!(route_of(&json!({})).is_empty());
        assert_eq!(purpose_of(&json!({})), "turn");
    }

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

    #[test]
    fn spend_and_the_override_fold_from_the_log() {
        let mut s = State::default();
        for e in [
            json!({ "topic": "model.cost", "payload": { "agent": "planner", "usage": { "input_tokens": 100, "output_tokens": 20 }, "dollars": 0.5 } }),
            json!({ "topic": "model.cost", "payload": { "usage": { "input_tokens": 10 }, "dollars": null } }),
            json!({ "topic": "subagent.finished", "payload": { "tokens": 1000, "dollars": 2.0 } }),
            json!({ "topic": "model.selected", "payload": { "provider": "bedrock", "model": "m" } }),
        ] {
            s.fold(&e);
        }
        assert_eq!((s.spend.tokens, s.spend.dollars), (1130, 2.5));
        assert_eq!(s.spend.by_agent["planner"], (120, 0.5));
        assert_eq!(s.spend.by_agent["default"], (10, 0.0));
        assert_eq!(s.selected.as_deref(), Some("bedrock/m"));
        s.fold(&json!({ "topic": "model.selected", "payload": { "provider": "anthropic" } }));
        assert_eq!(s.selected.as_deref(), Some("anthropic"));
        // Codemax clears the pick when the mode changes (ADR 0025).
        s.fold(
            &json!({ "topic": "model.selected", "payload": { "provider": null, "cleared": true } }),
        );
        assert_eq!(s.selected, None);
    }

    #[test]
    fn a_codemax_handback_goes_ahead_of_the_pick_and_clearing_it_keeps_the_pick() {
        let mut s = State::default();
        s.fold(&json!({ "topic": "model.selected", "payload": { "provider": "a", "model": "m" } }));
        s.fold(&json!({ "topic": "model.selected", "payload": { "provider": "b", "model": "opus", "by": "codemax" } }));
        assert_eq!(
            (s.handback.as_deref(), s.selected.as_deref()),
            (Some("b/opus"), Some("a/m"))
        );
        s.fold(&json!({ "topic": "model.selected", "payload": { "provider": null, "cleared": true, "by": "codemax" } }));
        assert_eq!((s.handback, s.selected.as_deref()), (None, Some("a/m")));
    }
}
