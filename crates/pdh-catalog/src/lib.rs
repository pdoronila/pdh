//! The model catalog's data, shared by the daemon (`pdh models`) and the
//! WASM catalog plugin (`model-catalog@1`): every model with its context
//! window, tool and thinking support, and price.
//!
//! - [`Catalog::shipped`]: `catalog/models.toml`, built in (first-party
//!   prices);
//! - [`list_request`] / [`parse_list`]: a provider's live model list
//!   (Anthropic `/v1/models`, OpenRouter and any OpenAI-compatible `/models`);
//!   the HTTP itself is the caller's;
//! - [`from_cache`] / [`to_cache`]: the cached live lists (24 h);
//! - [`reference_info`]: OpenRouter's public `/models`, cached as provider
//!   [`REFERENCE`] and used only for prices, never as a model listing.
//!
//! A price is looked up in layers, the first match winning
//! ([`Catalog::lookup`]):
//! 1. the slot's config `models` ([`Catalog::insert_overrides`]);
//! 2. the provider's own entry: shipped, then its live list;
//! 3. the reference price: the same [`base_name`] in the shipped table
//!    (first-party entries first), else in the OpenRouter reference list.
//!
//! Every call is priced at API rates, Claude on the plan included (plan
//! limits are not per-token billing; the dollars are for visibility).

use std::collections::BTreeMap;

use serde_json::{Value, json};

const SHIPPED: &str = include_str!("../../../catalog/models.toml");

/// How long cached live lists stay fresh, in seconds.
pub const CACHE_TTL_S: u64 = 24 * 3600;

/// The cache's provider name for OpenRouter's public model list, used only
/// as a reference price (layer 3), never listed.
pub const REFERENCE: &str = "openrouter-ref";

/// OpenRouter's public model list (no key needed).
pub const REFERENCE_URL: &str = "https://openrouter.ai/api/v1/models";

/// A provider `info` for the reference list, for [`list_request`].
pub fn reference_info() -> Value {
    json!({ "provider": REFERENCE, "models_url": REFERENCE_URL })
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Model {
    pub provider: String,
    pub model: String,
    pub context_window: Option<u64>,
    pub max_output: Option<u64>,
    pub tools: Option<bool>,
    pub thinking: Option<bool>,
    /// USD per million tokens.
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub cached_input: Option<f64>,
    pub cache_write: Option<f64>,
    /// Where the row came from (`shipped`, `live`, `slot config`).
    pub source: String,
    /// Where its prices came from, when not `source` (a reference price).
    pub price_source: Option<String>,
}

impl Model {
    pub fn from_json(v: &Value, source: &str) -> Option<Self> {
        Some(Self {
            provider: v["provider"].as_str()?.to_owned(),
            model: v["model"].as_str()?.to_owned(),
            context_window: v["context_window"].as_u64(),
            max_output: v["max_output"].as_u64(),
            tools: v["tools"].as_bool(),
            thinking: v["thinking"].as_bool(),
            input: v["input"].as_f64(),
            output: v["output"].as_f64(),
            cached_input: v["cached_input"].as_f64(),
            cache_write: v["cache_write"].as_f64(),
            source: v["source"].as_str().unwrap_or(source).to_owned(),
            price_source: v["price_source"].as_str().map(str::to_owned),
        })
    }

    /// Where the prices came from: [`Model::price_source`] or the row's
    /// own `source`.
    pub fn price_source(&self) -> &str {
        self.price_source.as_deref().unwrap_or(&self.source)
    }

    /// Whether the row has its own input and output price.
    pub fn priced(&self) -> bool {
        self.input.is_some() && self.output.is_some()
    }

    /// This row with `from`'s prices, marked as coming from `source`.
    fn priced_from(self, from: &Model, source: String) -> Model {
        Model {
            input: from.input,
            output: from.output,
            cached_input: from.cached_input,
            cache_write: from.cache_write,
            price_source: Some(source),
            ..self
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "provider": self.provider, "model": self.model, "context_window": self.context_window,
            "max_output": self.max_output, "tools": self.tools, "thinking": self.thinking,
            "input": self.input, "output": self.output, "cached_input": self.cached_input,
            "cache_write": self.cache_write, "source": self.source,
            "price_source": self.price_source(),
        })
    }

    /// Dollars for a usage `{input_tokens, output_tokens, cached_tokens}`.
    pub fn price(&self, usage: &Value) -> Option<f64> {
        let (input, output) = (self.input?, self.output?);
        let tokens = |k: &str| usage[k].as_u64().unwrap_or(0) as f64;
        let cached = tokens("cached_tokens").min(tokens("input_tokens"));
        let uncached = tokens("input_tokens") - cached;
        Some(
            (uncached * input
                + cached * self.cached_input.unwrap_or(input)
                + tokens("output_tokens") * output)
                / 1e6,
        )
    }
}

/// A model id without its provider prefix, vendor path, Bedrock region
/// prefix (`us.`, `eu.`, `apac.`, `global.`), `anthropic.` prefix and
/// version suffix (`-v1:0`; `-v1` after `anthropic.`), for matching the same
/// model across providers: `commandcode/deepseek/deepseek-v4-flash` →
/// `deepseek-v4-flash`, `bedrock/us.anthropic.claude-opus-5-5-v1:0` →
/// `claude-opus-5-5`, `openai/gpt-5.5` → `gpt-5.5`. Variants such as
/// `:free` are kept, so they never borrow the model's price.
pub fn base_name(model: &str) -> &str {
    let mut m = model.rsplit('/').next().unwrap_or(model);
    for region in ["us.", "eu.", "apac.", "global."] {
        if let Some(rest) = m.strip_prefix(region) {
            m = rest;
            break;
        }
    }
    let vendor = m.strip_prefix("anthropic.");
    let bedrock = vendor.is_some();
    m = vendor.unwrap_or(m);
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if let Some((head, tail)) = m.rsplit_once("-v") {
        let versioned = match tail.split_once(':') {
            Some((major, minor)) => digits(major) && digits(minor),
            None => bedrock && digits(tail),
        };
        if versioned {
            m = head;
        }
    }
    m
}

/// `pdh models --json`: a JSON array of [`Model::to_json`], in order.
pub fn models_json(models: &[Model]) -> Value {
    Value::Array(models.iter().map(Model::to_json).collect())
}

/// `pdh models`: a fixed-width table, a header line then one line per model.
pub fn models_table(models: &[Model]) -> String {
    use std::fmt::Write as _;
    let fmt = |v: Option<f64>| v.map_or("-".to_owned(), |x| format!("{x:.2}"));
    let flag = |v: Option<bool>| match v {
        Some(true) => "yes",
        Some(false) => "no",
        None => "-",
    };
    let mut out = format!(
        "{:<14} {:<44} {:>9} {:>5} {:>5} {:>9} {:>9}  source\n",
        "provider", "model", "context", "tools", "think", "in $/M", "out $/M"
    );
    for m in models {
        let _ = writeln!(
            out,
            "{:<14} {:<44} {:>9} {:>5} {:>5} {:>9} {:>9}  {}",
            m.provider,
            m.model,
            m.context_window.map_or("-".into(), |c| c.to_string()),
            flag(m.tools),
            flag(m.thinking),
            fmt(m.input),
            fmt(m.output),
            m.source
        );
    }
    out
}

/// The catalog's entries, keyed by (provider, model), and the reference
/// prices behind them.
#[derive(Debug, Clone, Default)]
pub struct Catalog {
    pub models: BTreeMap<(String, String), Model>,
    /// The shipped rows with prices, for layer 3 by base name.
    shipped: Vec<Model>,
    /// The shipped `[[price]]` rows: a provider's own price (layer 2)
    /// without listing the model.
    prices: BTreeMap<(String, String), Model>,
    /// OpenRouter's reference prices by base name (layer 3, after shipped).
    reference: BTreeMap<String, Model>,
    /// Whether a fresh reference list is loaded ([`Catalog::add_cached`]).
    reference_fresh: bool,
}

/// What [`Catalog::lookup`] found.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Lookup {
    /// The entry, priced when some layer knows the price.
    pub model: Option<Model>,
    /// The lookup missed layers 1 and 2 and the shipped table while the
    /// reference list is stale or missing: refresh it ([`REFERENCE`]) and
    /// look again.
    pub refresh: bool,
}

impl Catalog {
    pub fn shipped() -> Self {
        let mut c = Self::default();
        if let Ok(t) = SHIPPED.parse::<toml::Table>() {
            let v = serde_json::to_value(t).unwrap_or_default();
            for m in v["model"].as_array().into_iter().flatten() {
                if let Some(m) = Model::from_json(m, "shipped") {
                    if m.priced() {
                        c.shipped.push(m.clone());
                    }
                    c.insert(m);
                }
            }
            for m in v["price"].as_array().into_iter().flatten() {
                if let Some(m) = Model::from_json(m, "shipped").filter(Model::priced) {
                    c.shipped.push(m.clone());
                    c.prices.insert((m.provider.clone(), m.model.clone()), m);
                }
            }
        }
        // First-party entries first for a borrowed price.
        c.shipped.sort_by_key(|m| m.provider != "anthropic");
        c
    }

    pub fn insert(&mut self, m: Model) {
        self.models.insert((m.provider.clone(), m.model.clone()), m);
    }

    /// The entry for `provider`/`model`, priced from the first layer that
    /// knows its price (see the crate docs).
    pub fn get(&self, provider: &str, model: &str) -> Option<Model> {
        self.lookup(provider, model).model
    }

    /// [`Catalog::get`], and whether the reference list should be
    /// refreshed for it.
    pub fn lookup(&self, provider: &str, model: &str) -> Lookup {
        let key = (provider.to_owned(), model.to_owned());
        let own = self.models.get(&key).cloned();
        let found = |m: Model| Lookup {
            model: Some(m),
            refresh: false,
        };
        // Layer 1, and layer 2's shipped `[[model]]` price.
        if let Some(m) = own
            .as_ref()
            .filter(|m| m.priced() && matches!(m.price_source(), "slot config" | "shipped"))
        {
            return found(m.clone());
        }
        // Layer 2: a shipped `[[price]]` row, then the live list's price.
        if let Some(p) = self.prices.get(&key) {
            let row = own.unwrap_or_else(|| p.clone());
            return found(row.priced_from(p, "shipped".into()));
        }
        if let Some(m) = own.as_ref().filter(|m| m.priced()) {
            return found(m.clone());
        }
        let base = base_name(model);
        let shipped = self.shipped.iter().find(|m| base_name(&m.model) == base);
        let (found, layer) = match shipped {
            Some(m) => (Some(m), "shipped"),
            None => (self.reference.get(base), REFERENCE),
        };
        let refresh = shipped.is_none() && !self.reference_fresh && !base.is_empty();
        let model = match found {
            Some(r) => {
                let source = format!("{layer} ({}/{})", r.provider, r.model);
                let row = own.unwrap_or_else(|| Model {
                    provider: provider.to_owned(),
                    model: model.to_owned(),
                    source: source.clone(),
                    ..r.clone()
                });
                Some(row.priced_from(r, source))
            }
            None => own,
        };
        Lookup { model, refresh }
    }

    pub fn list(&self, provider: Option<&str>) -> Vec<Model> {
        self.models
            .values()
            .filter(|m| provider.is_none_or(|p| m.provider == p))
            .cloned()
            .collect()
    }
}

impl Catalog {
    /// Adds a live entry, keeping known limits it lacks; a shipped price
    /// wins over a live one (layer 2: shipped, then live).
    pub fn merge_live(&mut self, m: Model) {
        let merged = match self.models.get(&(m.provider.clone(), m.model.clone())) {
            Some(old) => {
                let row = Model {
                    context_window: m.context_window.or(old.context_window),
                    max_output: m.max_output.or(old.max_output),
                    ..m
                };
                if old.priced() {
                    let source = old.price_source().to_owned();
                    row.priced_from(old, source)
                } else {
                    row
                }
            }
            None => m,
        };
        self.insert(merged);
    }

    /// Adds the cache's fresh entries ([`from_cache`]): providers' live
    /// lists, and the [`REFERENCE`] list as reference prices only.
    pub fn add_cached(&mut self, models: Vec<Model>) {
        for m in models {
            if m.provider == REFERENCE {
                // Variants (`:free`, `:thinking`) are not the model's price.
                if m.priced() && !m.model.contains(':') {
                    self.reference
                        .entry(base_name(&m.model).to_owned())
                        .or_insert(m);
                }
            } else {
                self.merge_live(m);
            }
        }
        self.reference_fresh = !self.reference.is_empty();
    }

    /// Adds the profile's `models = [{provider, model, input, ...}]`
    /// (layer 1: they win over every other entry).
    pub fn insert_overrides(&mut self, models: &Value) {
        for m in models.as_array().into_iter().flatten() {
            if let Some(m) = Model::from_json(m, "slot config") {
                let merged = match self.models.get(&(m.provider.clone(), m.model.clone())) {
                    // Limits only: the provider's own price still applies.
                    Some(old) if !m.priced() => {
                        let row = Model {
                            context_window: m.context_window.or(old.context_window),
                            max_output: m.max_output.or(old.max_output),
                            tools: m.tools.or(old.tools),
                            thinking: m.thinking.or(old.thinking),
                            ..m
                        };
                        if old.priced() {
                            let source = old.price_source().to_owned();
                            row.priced_from(old, source)
                        } else {
                            row
                        }
                    }
                    _ => m,
                };
                self.insert(merged);
            }
        }
    }
}

/// Fresh entries of a cache file's JSON (`{fetched_at, models}`).
pub fn from_cache(v: &Value, now: u64) -> Vec<Model> {
    let fresh = v["fetched_at"]
        .as_u64()
        .is_some_and(|t| now < t + CACHE_TTL_S);
    if !fresh {
        return Vec::new();
    }
    v["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| Model::from_json(m, "live"))
        .collect()
}

pub fn to_cache(models: &[Model], now: u64) -> Value {
    json!({ "fetched_at": now, "models": models.iter().map(Model::to_json).collect::<Vec<_>>() })
}

/// Which list format a provider serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListKind {
    Anthropic,
    /// OpenRouter and OpenAI-compatible `/models`; `local` servers are free.
    OpenAi {
        local: bool,
    },
}

/// A GET for a provider's live model list.
#[derive(Debug, Clone, PartialEq)]
pub struct ListRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub kind: ListKind,
}

/// The request for a provider's model list, from its `info` (`plugin`,
/// `base_url`, `models_url`, `auth`) and its key.
pub fn list_request(info: &Value, key: Option<&str>) -> Result<ListRequest, String> {
    let plugin = info["plugin"].as_str().unwrap_or_default();
    let base = info["base_url"]
        .as_str()
        .map(|b| b.trim_end_matches('/').to_owned());
    if plugin.contains("anthropic") {
        let base = base.unwrap_or_else(|| "https://api.anthropic.com".into());
        // A gateway's base URL may already end in /v1.
        let base = base.strip_suffix("/v1").unwrap_or(&base).to_owned();
        let mut headers = vec![("anthropic-version".to_owned(), "2023-06-01".to_owned())];
        if let Some(k) = key {
            if info["auth"] == "bearer" {
                headers.push(("authorization".into(), format!("Bearer {k}")));
            } else if info["auth"] == "oauth" {
                headers.push(("authorization".into(), format!("Bearer {k}")));
                headers.push(("anthropic-beta".into(), "oauth-2025-04-20".into()));
            } else {
                headers.push(("x-api-key".into(), k.to_owned()));
            }
        }
        return Ok(ListRequest {
            url: format!("{base}/v1/models?limit=1000"),
            headers,
            kind: ListKind::Anthropic,
        });
    }
    let local = base
        .as_deref()
        .is_some_and(|b| b.contains("localhost") || b.contains("127.0.0.1"));
    let url = match info["models_url"].as_str() {
        Some(u) => u.to_owned(),
        None => format!("{}/models", base.ok_or("no base_url or models_url")?),
    };
    let headers = key
        .map(|k| vec![("authorization".to_owned(), format!("Bearer {k}"))])
        .unwrap_or_default();
    Ok(ListRequest {
        url,
        headers,
        kind: ListKind::OpenAi { local },
    })
}

/// The models in a provider's list response.
pub fn parse_list(provider: &str, kind: ListKind, v: &Value) -> Vec<Model> {
    let data = v["data"].as_array().into_iter().flatten();
    match kind {
        ListKind::Anthropic => data
            .filter_map(|m| {
                Some(Model {
                    provider: provider.to_owned(),
                    model: m["id"].as_str()?.to_owned(),
                    context_window: m["max_input_tokens"].as_u64(),
                    max_output: m["max_tokens"].as_u64(),
                    tools: Some(true),
                    thinking: m["capabilities"]["thinking"]["supported"].as_bool(),
                    source: "live".into(),
                    ..Model::default()
                })
            })
            .collect(),
        ListKind::OpenAi { local } => {
            let per_token = |p: &Value| {
                p.as_str()
                    .and_then(|s| s.parse::<f64>().ok())
                    .or(p.as_f64())
                    .map(|x| x * 1e6)
            };
            data.filter_map(|m| {
                let params: Vec<&str> = m["supported_parameters"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                Some(Model {
                    provider: provider.to_owned(),
                    model: m["id"].as_str()?.to_owned(),
                    context_window: m["context_length"]
                        .as_u64()
                        .or(m["context_window"].as_u64()),
                    max_output: m["top_provider"]["max_completion_tokens"].as_u64(),
                    tools: (!params.is_empty()).then(|| params.contains(&"tools")),
                    thinking: (!params.is_empty()).then(|| params.contains(&"reasoning")),
                    input: per_token(&m["pricing"]["prompt"]).or(local.then_some(0.0)),
                    output: per_token(&m["pricing"]["completion"]).or(local.then_some(0.0)),
                    cached_input: per_token(&m["pricing"]["input_cache_read"]),
                    cache_write: per_token(&m["pricing"]["input_cache_write"]),
                    source: "live".into(),
                    price_source: None,
                })
            })
            .collect()
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use serde_json::json;

    fn two_models() -> Vec<Model> {
        vec![
            Model {
                provider: "anthropic".into(),
                model: "claude-opus-5-5".into(),
                context_window: Some(200_000),
                tools: Some(true),
                thinking: Some(false),
                input: Some(5.0),
                output: Some(25.0),
                source: "shipped".into(),
                ..Default::default()
            },
            Model {
                provider: "local".into(),
                model: "mystery".into(),
                source: "not in the catalog (pdh models --refresh)".into(),
                ..Default::default()
            },
        ]
    }

    fn priced(provider: &str, model: &str, input: f64, source: &str) -> Model {
        Model {
            provider: provider.into(),
            model: model.into(),
            input: Some(input),
            output: Some(input * 5.0),
            source: source.into(),
            ..Default::default()
        }
    }

    fn reference(models: &[(&str, f64)]) -> Vec<Model> {
        models
            .iter()
            .map(|(m, input)| priced(REFERENCE, m, *input, "live"))
            .collect()
    }

    #[test]
    fn parse_list_reads_the_cached_input_price() {
        let list = json!({ "data": [{ "id": "openai/gpt-5.5",
            "pricing": { "prompt": "0.000005", "completion": "0.00003", "input_cache_read": "0.0000005" } }] });
        let m = &parse_list(REFERENCE, ListKind::OpenAi { local: false }, &list)[0];
        assert_eq!(m.provider, REFERENCE);
        assert!((m.cached_input.unwrap() - 0.5).abs() < 1e-9);
        assert!((m.input.unwrap() - 5.0).abs() < 1e-9);
        let req = list_request(&reference_info(), None).unwrap();
        assert_eq!(req.url, REFERENCE_URL);
        assert!(req.headers.is_empty());
        assert_eq!(req.kind, ListKind::OpenAi { local: false });
    }

    #[test]
    fn lookup_order_slot_config_then_shipped_then_live_then_reference() {
        let mut c = Catalog::shipped();
        c.add_cached(reference(&[
            ("vendor/only-in-ref", 7.0),
            ("anthropic/claude-opus-5-5", 99.0),
        ]));
        // A live row priced differently from the shipped one: shipped wins.
        c.merge_live(priced("anthropic", "claude-opus-5-5", 50.0, "live"));
        let opus = c.get("anthropic", "claude-opus-5-5").unwrap();
        assert_eq!((opus.input, opus.price_source()), (Some(4.0), "shipped"));
        // A live row with no shipped entry keeps its own price.
        c.merge_live(priced("or", "vendor/only-in-ref", 3.0, "live"));
        let live = c.get("or", "vendor/only-in-ref").unwrap();
        assert_eq!((live.input, live.price_source()), (Some(3.0), "live"));
        // No own row: the reference list.
        let r = c.get("x", "only-in-ref").unwrap();
        assert_eq!(
            (r.input, r.price_source()),
            (
                Some(7.0),
                "openrouter-ref (openrouter-ref/vendor/only-in-ref)"
            )
        );
        // The shipped table beats the reference list for the same base name.
        let plan = c.get("claude-plan", "claude-opus-5-5").unwrap();
        assert_eq!(plan.input, Some(4.0));
        assert_eq!(plan.source, "shipped");
        assert_eq!(plan.price_source(), "shipped (anthropic/claude-opus-5-5)");
        // The slot config beats everything.
        c.insert_overrides(&json!([{ "provider": "anthropic", "model": "claude-opus-5-5", "input": 1.0, "output": 2.0 }]));
        let o = c.get("anthropic", "claude-opus-5-5").unwrap();
        assert_eq!((o.input, o.price_source()), (Some(1.0), "slot config"));
        // A slot config row with limits only keeps the provider's price.
        c.insert_overrides(
            &json!([{ "provider": "or", "model": "vendor/only-in-ref", "context_window": 5 }]),
        );
        let l = c.get("or", "vendor/only-in-ref").unwrap();
        assert_eq!((l.input, l.context_window), (Some(3.0), Some(5)));
        // The reference list is never a listing.
        assert!(c.list(Some(REFERENCE)).is_empty());
    }

    #[test]
    fn a_miss_with_a_stale_reference_asks_for_a_refresh() {
        let mut c = Catalog::shipped();
        // Stale: the cache read gives nothing.
        let stale = from_cache(&to_cache(&reference(&[("v/m", 1.0)]), 0), CACHE_TTL_S + 1);
        c.add_cached(stale);
        let miss = c.lookup("x", "mystery-model");
        assert_eq!(
            miss,
            Lookup {
                model: None,
                refresh: true
            }
        );
        // Found in the shipped table: no refresh needed.
        assert!(
            !c.lookup("bedrock", "us.anthropic.claude-opus-5-5-v1:0")
                .refresh
        );
        // A provider's own priced row: no refresh.
        assert!(!c.lookup("anthropic", "claude-haiku-4-5").refresh);
        // A fresh reference list: a miss is final.
        c.add_cached(from_cache(&to_cache(&reference(&[("v/m", 1.0)]), 10), 20));
        assert_eq!(c.lookup("x", "mystery-model"), Lookup::default());
        assert_eq!(c.get("x", "m").unwrap().input, Some(1.0));
    }

    #[test]
    fn an_unknown_base_name_has_no_price() {
        let mut c = Catalog::shipped();
        c.add_cached(reference(&[
            ("openai/gpt-5.5", 5.0),
            ("openai/gpt-5.5:free", 0.0),
        ]));
        assert!(c.get("x", "no-such-model").is_none());
        let usage = json!({ "input_tokens": 10 });
        // A configured model the catalog doesn't price has a null price.
        c.insert(Model {
            provider: "p".into(),
            model: "q".into(),
            source: "live".into(),
            ..Default::default()
        });
        assert_eq!(c.get("p", "q").unwrap().price(&usage), None);
        // `:free` variants are not the model's reference price.
        assert_eq!(c.get("openai", "gpt-5.5").unwrap().input, Some(5.0));
    }

    #[test]
    fn base_names_strip_providers_vendors_regions_and_versions() {
        for (id, base) in [
            (
                "commandcode/deepseek/deepseek-v4-flash",
                "deepseek-v4-flash",
            ),
            ("deepseek/deepseek-v4-flash", "deepseek-v4-flash"),
            ("bedrock/us.anthropic.claude-opus-5-5", "claude-opus-5-5"),
            ("us.anthropic.claude-opus-5-5-v1:0", "claude-opus-5-5"),
            ("eu.anthropic.claude-sonnet-5-5-v1:0", "claude-sonnet-5-5"),
            ("apac.anthropic.claude-haiku-5-5", "claude-haiku-5-5"),
            ("global.anthropic.claude-opus-5-5-v1:0", "claude-opus-5-5"),
            ("anthropic.claude-opus-5-5-v1", "claude-opus-5-5"),
            ("claude-plan/claude-opus-5-5", "claude-opus-5-5"),
            ("anthropic/claude-sonnet-5-5", "claude-sonnet-5-5"),
            ("openai/gpt-5.5", "gpt-5.5"),
            ("gpt-5.3-codex", "gpt-5.3-codex"),
            ("openai/gpt-5.5:free", "gpt-5.5:free"),
            ("deepseek-v4", "deepseek-v4"),
            ("", ""),
        ] {
            assert_eq!(base_name(id), base, "{id}");
        }
    }

    #[test]
    fn shipped_prices_for_commandcode_openai_and_bedrock() {
        let c = Catalog::shipped();
        let price = |p: &str, m: &str| {
            let m = c.get(p, m).unwrap();
            (
                m.input,
                m.output,
                m.cached_input,
                m.price_source().to_owned(),
            )
        };
        let shipped = |i, o, c| (Some(i), Some(o), Some(c), "shipped".to_owned());
        assert_eq!(
            price("commandcode", "deepseek/deepseek-v4-flash"),
            shipped(0.15, 0.60, 0.003)
        );
        assert_eq!(
            price("commandcode", "z-ai/glm-5.3-flash"),
            shipped(0.15, 0.50, 0.03)
        );
        assert_eq!(
            price("commandcode", "thinkingmachines/inkling-2-mini"),
            shipped(0.075, 0.30, 0.015)
        );
        assert_eq!(price("openai", "gpt-5.5"), shipped(5.0, 30.0, 0.50));
        assert_eq!(price("openai", "gpt-5.4"), shipped(2.50, 15.0, 0.25));
        assert_eq!(price("openai", "gpt-5.3-codex"), shipped(1.75, 14.0, 0.175));
        // OpenRouter's id for the same model borrows the shipped price.
        assert_eq!(
            c.get("openrouter", "deepseek/deepseek-v4-flash")
                .unwrap()
                .input,
            Some(0.15)
        );
        // Bedrock and the plan resolve to the first-party Anthropic price.
        for (p, m) in [
            ("bedrock", "us.anthropic.claude-opus-5-5-v1:0"),
            ("bedrock", "global.anthropic.claude-opus-5-5"),
            ("claude-plan", "claude-opus-5-5"),
        ] {
            assert_eq!(
                price(p, m),
                (
                    Some(4.0),
                    Some(20.0),
                    Some(0.20),
                    "shipped (anthropic/claude-opus-5-5)".to_owned()
                ),
                "{p}/{m}"
            );
        }
        let usage = json!({ "input_tokens": 1_000_000, "output_tokens": 1_000_000 });
        let plan = c.get("claude-plan", "claude-sonnet-5-5").unwrap();
        assert_eq!(plan.price(&usage), Some(12.0));
        // `[[price]]` rows price without listing, and beat a live price.
        assert!(c.list(Some("commandcode")).is_empty());
        assert!(c.list(Some("openai")).is_empty());
        let mut live = c.clone();
        live.merge_live(Model {
            context_window: Some(64_000),
            ..priced("commandcode", "z-ai/glm-5.3-flash", 9.0, "live")
        });
        let glm = live.get("commandcode", "z-ai/glm-5.3-flash").unwrap();
        assert_eq!(
            (glm.input, glm.context_window, glm.source.as_str()),
            (Some(0.15), Some(64_000), "live")
        );
        // Unknown models stay unpriced.
        assert!(c.get("commandcode", "nobody/unknown-model").is_none());
        assert!(c.get("openai", "gpt-5.6-sol").is_none());
    }

    #[test]
    fn models_json_lists_every_model() {
        let v = models_json(&two_models());
        let a = v.as_array().unwrap();
        assert_eq!(a.len(), 2);
        assert_eq!(a[0]["provider"], "anthropic");
        assert_eq!(a[0]["model"], "claude-opus-5-5");
        assert_eq!(a[0]["context_window"], 200_000);
        assert_eq!(a[0]["tools"], true);
        assert_eq!(a[0]["input"], 5.0);
        assert_eq!(a[0]["output"], 25.0);
        assert_eq!(a[0]["source"], "shipped");
        assert!(a[0]["max_output"].is_null());
        assert_eq!(a[1]["provider"], "local");
        assert_eq!(a[1]["model"], "mystery");
        assert_eq!(a[1]["source"], "not in the catalog (pdh models --refresh)");
        for k in [
            "context_window",
            "tools",
            "thinking",
            "input",
            "output",
            "cached_input",
        ] {
            assert!(a[1][k].is_null(), "{k} should be null");
        }
        assert_eq!(models_json(&[]), json!([]));
    }

    #[test]
    fn models_table_has_a_header_and_a_row_per_model() {
        let t = models_table(&two_models());
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(t.ends_with('\n'));
        assert_eq!(
            lines[0],
            format!(
                "{:<14} {:<44} {:>9} {:>5} {:>5} {:>9} {:>9}  source",
                "provider", "model", "context", "tools", "think", "in $/M", "out $/M"
            )
        );
        assert!(lines[1].starts_with("anthropic      claude-opus-5-5 "));
        assert!(lines[1].contains("   200000   yes    no      5.00     25.00  shipped"));
        assert!(lines[2].starts_with("local          mystery "));
        assert!(lines[2].ends_with(
            "        -     -     -         -         -  not in the catalog (pdh models --refresh)"
        ));
    }

    #[test]
    fn plan_entries_carry_no_price_of_their_own() {
        let c = Catalog::shipped();
        for model in ["claude-opus-5-5", "claude-sonnet-5-5"] {
            let plan = &c.models[&("claude-plan".to_owned(), model.to_owned())];
            assert_eq!(plan.context_window, Some(1_000_000));
            assert_eq!(
                (plan.input, plan.output, plan.cached_input),
                (None, None, None)
            );
        }
    }

    #[test]
    fn shipped_prices_and_cross_provider_lookup() {
        let c = Catalog::shipped();
        let opus = c.get("anthropic", "claude-opus-5-5").unwrap();
        assert_eq!(
            (opus.input, opus.output, opus.context_window),
            (Some(4.0), Some(20.0), Some(1_000_000))
        );
        // 1M input (200k of it cached) + 100k output.
        let usage = json!({ "input_tokens": 1_000_000, "cached_tokens": 200_000, "output_tokens": 100_000 });
        let dollars = opus.price(&usage).unwrap();
        assert!(
            (dollars - (0.8 * 4.0 + 0.2 * 0.2 + 0.1 * 20.0)).abs() < 1e-9,
            "{dollars}"
        );
        let bedrock = c
            .get("bedrock", "us.anthropic.claude-opus-5-5-v1:0")
            .unwrap();
        assert_eq!(bedrock.input, Some(4.0));
        assert_eq!(
            bedrock.price_source(),
            "shipped (anthropic/claude-opus-5-5)"
        );
        assert_eq!(
            c.get("openrouter", "anthropic/claude-sonnet-5-5")
                .unwrap()
                .output,
            Some(10.0)
        );
        assert!(c.get("x", "unknown-model").is_none());
        assert!(
            Model {
                input: None,
                ..opus
            }
            .price(&usage)
            .is_none()
        );
    }

    #[test]
    fn live_lists_parse_and_keep_shipped_prices() {
        let info = json!({ "provider": "or", "plugin": "pdh.model-openai-compat", "base_url": "https://openrouter.ai/api/v1/" });
        let req = list_request(&info, Some("k")).unwrap();
        assert_eq!(req.url, "https://openrouter.ai/api/v1/models");
        assert_eq!(
            req.headers,
            [("authorization".to_owned(), "Bearer k".to_owned())]
        );
        let list = json!({ "data": [{ "id": "anthropic/claude-sonnet-5-5", "context_length": 200000,
            "pricing": { "prompt": "0.000003", "completion": "0.000015" }, "supported_parameters": ["tools"] }] });
        let models = parse_list("or", req.kind, &list);
        assert_eq!(models[0].input, Some(3.0));
        assert_eq!(
            (models[0].tools, models[0].thinking),
            (Some(true), Some(false))
        );

        let anthropic = list_request(
            &json!({ "plugin": "pdh.model-anthropic", "auth": "oauth" }),
            Some("t"),
        )
        .unwrap();
        assert_eq!(anthropic.kind, ListKind::Anthropic);
        assert!(
            anthropic
                .headers
                .contains(&("authorization".to_owned(), "Bearer t".to_owned()))
        );
        let mut c = Catalog::shipped();
        let live = parse_list(
            "anthropic",
            ListKind::Anthropic,
            &json!({ "data": [{ "id": "claude-opus-5-5", "max_input_tokens": 1 }] }),
        );
        c.merge_live(live[0].clone());
        let opus = c.get("anthropic", "claude-opus-5-5").unwrap();
        assert_eq!(
            (opus.input, opus.context_window, opus.source.as_str()),
            (Some(4.0), Some(1), "live")
        );
        assert_eq!(
            from_cache(&to_cache(&live, 100), 100 + CACHE_TTL_S - 1).len(),
            1
        );
        assert!(from_cache(&to_cache(&live, 100), 100 + CACHE_TTL_S).is_empty());
    }
}
