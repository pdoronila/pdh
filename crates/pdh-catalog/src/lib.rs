//! The model catalog's data, shared by the daemon (`pdh models`) and the
//! WASM catalog plugin (`model-catalog@1`): every model with its context
//! window, tool and thinking support, and price.
//!
//! - [`Catalog::shipped`]: `catalog/models.toml`, built in (first-party
//!   prices);
//! - [`list_request`] / [`parse_list`]: a provider's live model list
//!   (Anthropic `/v1/models`, OpenRouter and any OpenAI-compatible `/models`);
//!   the HTTP itself is the caller's;
//! - [`from_cache`] / [`to_cache`]: the cached live lists (24 h).

use std::collections::BTreeMap;

use serde_json::{Value, json};

const SHIPPED: &str = include_str!("../../../catalog/models.toml");

/// How long cached live lists stay fresh, in seconds.
pub const CACHE_TTL_S: u64 = 24 * 3600;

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
    pub source: String,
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
        })
    }

    pub fn to_json(&self) -> Value {
        json!({
            "provider": self.provider, "model": self.model, "context_window": self.context_window,
            "max_output": self.max_output, "tools": self.tools, "thinking": self.thinking,
            "input": self.input, "output": self.output, "cached_input": self.cached_input,
            "cache_write": self.cache_write, "source": self.source,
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

/// `anthropic.claude-opus-5-5`, `us.anthropic.claude-opus-5-5-v1:0`,
/// `anthropic/claude-opus-5-5` → `claude-opus-5-5`.
pub fn base_name(model: &str) -> &str {
    let m = model.rsplit('/').next().unwrap_or(model);
    let m = m.rsplit_once("anthropic.").map_or(m, |(_, rest)| rest);
    let m = m.split(':').next().unwrap_or(m);
    m.strip_suffix("-v1")
        .or_else(|| m.strip_suffix("-v2"))
        .unwrap_or(m)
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

/// The catalog's entries, keyed by (provider, model).
#[derive(Debug, Clone, Default)]
pub struct Catalog {
    pub models: BTreeMap<(String, String), Model>,
}

impl Catalog {
    pub fn shipped() -> Self {
        let mut c = Self::default();
        if let Ok(t) = SHIPPED.parse::<toml::Table>() {
            let v = serde_json::to_value(t).unwrap_or_default();
            for m in v["model"].as_array().into_iter().flatten() {
                if let Some(m) = Model::from_json(m, "shipped") {
                    c.insert(m);
                }
            }
        }
        c
    }

    pub fn insert(&mut self, m: Model) {
        self.models.insert((m.provider.clone(), m.model.clone()), m);
    }

    /// Exact entry, or the same model under another provider (by base name).
    pub fn get(&self, provider: &str, model: &str) -> Option<Model> {
        if let Some(m) = self.models.get(&(provider.to_owned(), model.to_owned())) {
            return Some(m.clone());
        }
        let base = base_name(model);
        let mut found: Vec<&Model> = self
            .models
            .values()
            .filter(|m| base_name(&m.model) == base)
            .collect();
        // Prefer first-party entries for the borrowed price.
        found.sort_by_key(|m| m.provider != "anthropic");
        found.first().map(|m| Model {
            provider: provider.to_owned(),
            model: model.to_owned(),
            source: format!(
                "{} price ({}/{})",
                if m.provider == "anthropic" {
                    "first-party"
                } else {
                    "borrowed"
                },
                m.provider,
                m.model
            ),
            ..(*m).clone()
        })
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
    /// Adds a live entry, keeping known prices and limits it lacks.
    pub fn merge_live(&mut self, m: Model) {
        let merged = match self.models.get(&(m.provider.clone(), m.model.clone())) {
            Some(old) => Model {
                input: m.input.or(old.input),
                output: m.output.or(old.output),
                cached_input: m.cached_input.or(old.cached_input),
                cache_write: m.cache_write.or(old.cache_write),
                context_window: m.context_window.or(old.context_window),
                max_output: m.max_output.or(old.max_output),
                ..m
            },
            None => m,
        };
        self.insert(merged);
    }

    /// Adds the profile's `models = [{provider, model, input, ...}]`.
    pub fn insert_overrides(&mut self, models: &Value) {
        for m in models.as_array().into_iter().flatten() {
            if let Some(m) = Model::from_json(m, "profile") {
                self.insert(m);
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
        let mut headers = vec![("anthropic-version".to_owned(), "2023-06-01".to_owned())];
        if let Some(k) = key {
            if info["auth"] == "oauth" {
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
    fn plan_usage_is_free_but_the_api_is_not() {
        let c = Catalog::shipped();
        let usage = serde_json::json!({ "input_tokens": 1_000_000, "output_tokens": 1_000_000 });
        for model in ["claude-opus-5-5", "claude-sonnet-5-5"] {
            let plan = c.get("claude-plan", model).unwrap();
            assert_eq!(plan.source, "shipped");
            assert_eq!(plan.price(&usage), Some(0.0));
            assert!(c.get("anthropic", model).unwrap().price(&usage).unwrap() > 0.0);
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
        assert!(bedrock.source.starts_with("first-party price"));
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
