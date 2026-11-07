//! The model catalog (`model-catalog@1`, native): every model a session can
//! use, with its context window, tool and thinking support, and price, so
//! budgets and routing have real numbers.
//!
//! Layers, later winning:
//! 1. `catalog/models.toml`, shipped in the binary (Anthropic first-party
//!    prices);
//! 2. live provider lists cached in `$PDH_HOME/catalog.json` (24 h), from
//!    `refresh`: OpenRouter `/models` (context, pricing, tools/reasoning),
//!    Anthropic `/v1/models`, any OpenAI-compatible `/models` (Command Code,
//!    Ollama, LM Studio; local servers are free). Bedrock is not listed live
//!    (it needs SigV4; its Claude models price from the first-party entry).
//! 3. the slot's config `models = [{provider, model, input, output, ...}]`.
//!
//! Methods: `list {provider?}`, `get {provider, model}`, `price {provider,
//! model, usage}` → `{dollars, source}`, `refresh {provider?}`. A model
//! without its own entry is matched across providers by its base name
//! (`anthropic.claude-opus-5-5`, `anthropic/claude-opus-5-5` →
//! `claude-opus-5-5`), marked `source: "first-party price"`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use pdh_kernel::{
    BoxError, BoxFuture, Context, Manifest, Plugin, ServiceError, ServiceName, ServiceObj,
};
use serde_json::{Value, json};

const SHIPPED: &str = include_str!("../../../catalog/models.toml");
const CACHE_TTL_S: u64 = 24 * 3600;

/// Looks up a granted secret by env name (the session's env, keychain, process env).
pub type KeyLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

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
    fn from_json(v: &Value, source: &str) -> Option<Self> {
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

/// The live-list cache in `$PDH_HOME/catalog.json`.
pub fn read_cache(path: &std::path::Path) -> Vec<Model> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let v: Value = serde_json::from_str(&text).unwrap_or_default();
    let fresh = v["fetched_at"]
        .as_u64()
        .is_some_and(|t| now() < t + CACHE_TTL_S);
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

pub fn write_cache(path: &std::path::Path, models: &[Model]) {
    let v = json!({ "fetched_at": now(), "models": models.iter().map(Model::to_json).collect::<Vec<_>>() });
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(error) = std::fs::write(path, v.to_string()) {
        tracing::warn!(%error, "writing the catalog cache");
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Fetches one provider's live model list from its `info`.
pub async fn fetch(
    client: &reqwest::Client,
    info: &Value,
    key: Option<String>,
) -> Result<Vec<Model>, String> {
    let provider = info["provider"]
        .as_str()
        .ok_or("provider info without a name")?
        .to_owned();
    let plugin = info["plugin"].as_str().unwrap_or_default();
    let base = info["base_url"]
        .as_str()
        .map(|b| b.trim_end_matches('/').to_owned());
    let local = base
        .as_deref()
        .is_some_and(|b| b.contains("localhost") || b.contains("127.0.0.1"));
    if plugin.contains("anthropic") {
        let base = base.unwrap_or_else(|| "https://api.anthropic.com".into());
        let mut req = client
            .get(format!("{base}/v1/models?limit=1000"))
            .header("anthropic-version", "2023-06-01");
        if let Some(k) = key {
            req = if info["auth"] == "oauth" {
                req.bearer_auth(k)
                    .header("anthropic-beta", "oauth-2025-04-20")
            } else {
                req.header("x-api-key", k)
            };
        }
        let v: Value = get_json(req).await?;
        return Ok(v["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| {
                Some(Model {
                    provider: provider.clone(),
                    model: m["id"].as_str()?.to_owned(),
                    context_window: m["max_input_tokens"].as_u64(),
                    max_output: m["max_tokens"].as_u64(),
                    tools: Some(true),
                    thinking: m["capabilities"]["thinking"]["supported"].as_bool(),
                    source: "live".into(),
                    ..Model::default()
                })
            })
            .collect());
    }
    let url = match info["models_url"].as_str() {
        Some(u) => u.to_owned(),
        None => format!("{}/models", base.ok_or("no base_url or models_url")?),
    };
    let mut req = client.get(url);
    if let Some(k) = key {
        req = req.bearer_auth(k);
    }
    let v: Value = get_json(req).await?;
    let per_token = |p: &Value| {
        p.as_str()
            .and_then(|s| s.parse::<f64>().ok())
            .or(p.as_f64())
            .map(|x| x * 1e6)
    };
    Ok(v["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let params: Vec<&str> = m["supported_parameters"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            Some(Model {
                provider: provider.clone(),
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
        .collect())
}

async fn get_json(req: reqwest::RequestBuilder) -> Result<Value, String> {
    let r = req
        .timeout(std::time::Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = r.status();
    let text = r.text().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!(
            "HTTP {} {}",
            status.as_u16(),
            text.chars().take(200).collect::<String>()
        ));
    }
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

pub struct CatalogPlugin {
    manifest: Manifest,
    home: PathBuf,
    keys: KeyLookup,
    config: Value,
}

fn svc(name: &str) -> ServiceName {
    ServiceName::new(name).unwrap_or_else(|e| unreachable!("{e}"))
}

impl CatalogPlugin {
    pub fn new(home: PathBuf, keys: KeyLookup, config: Value) -> Self {
        Self {
            manifest: Manifest::new("pdh.catalog", env!("CARGO_PKG_VERSION"))
                .provides(svc("model-catalog@1"))
                .optionally(svc("model-provider@1")),
            home,
            keys,
            config,
        }
    }
}

impl Plugin for CatalogPlugin {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        let cache = self.config["cache"]
            .as_str()
            .map(PathBuf::from)
            .unwrap_or_else(|| self.home.join("catalog.json"));
        let mut catalog = Catalog::shipped();
        for m in read_cache(&cache) {
            catalog.insert(m);
        }
        for m in self.config["models"].as_array().into_iter().flatten() {
            if let Some(m) = Model::from_json(m, "profile") {
                catalog.insert(m);
            }
        }
        ctx.provide(
            svc("model-catalog@1"),
            Arc::new(Service {
                ctx: ctx.clone(),
                catalog: Mutex::new(catalog),
                cache,
                keys: Arc::clone(&self.keys),
                overrides: self.config["models"].clone(),
            }),
        )?;
        Ok(())
    }
}

struct Service {
    ctx: Context,
    catalog: Mutex<Catalog>,
    cache: PathBuf,
    keys: KeyLookup,
    overrides: Value,
}

impl Service {
    fn catalog(&self) -> std::sync::MutexGuard<'_, Catalog> {
        self.catalog.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn refresh(&self, only: Option<&str>) -> Result<Value, ServiceError> {
        let providers = self
            .ctx
            .inject_all(&svc("model-provider@1"))
            .map_err(|e| ServiceError::Failed(e.to_string()))?;
        let client = reqwest::Client::new();
        let mut fetched = Vec::new();
        let mut report = Vec::new();
        for p in providers {
            let info = p.call("info", json!({})).await.unwrap_or_default();
            let name = info["provider"].as_str().unwrap_or_default().to_owned();
            if only.is_some_and(|o| o != name)
                || info["plugin"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("bedrock")
            {
                continue;
            }
            let key = info["api_key_env"].as_str().and_then(|k| (self.keys)(k));
            match fetch(&client, &info, key).await {
                Ok(models) => {
                    report.push(json!({ "provider": name, "models": models.len() }));
                    fetched.extend(models);
                }
                Err(e) => report.push(json!({ "provider": name, "error": e })),
            }
        }
        // Keep cached entries from other providers; replace refreshed ones.
        let refreshed: std::collections::BTreeSet<String> =
            fetched.iter().map(|m| m.provider.clone()).collect();
        let mut cached: Vec<Model> = read_cache(&self.cache)
            .into_iter()
            .filter(|m| !refreshed.contains(&m.provider))
            .collect();
        cached.extend(fetched.iter().cloned());
        write_cache(&self.cache, &cached);
        {
            let mut c = self.catalog();
            for m in fetched {
                // A live entry without prices keeps shipped prices.
                let merged = match c.models.get(&(m.provider.clone(), m.model.clone())) {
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
                c.insert(merged);
            }
            for m in self.overrides.as_array().into_iter().flatten() {
                if let Some(m) = Model::from_json(m, "profile") {
                    c.insert(m);
                }
            }
        }
        let _ = self
            .ctx
            .emit("catalog.refreshed", json!({ "providers": report }));
        Ok(json!({ "providers": report }))
    }
}

impl ServiceObj for Service {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            let s = |k: &str| args[k].as_str().unwrap_or_default().to_owned();
            match method {
                "list" => Ok(Value::Array(
                    self.catalog()
                        .list(args["provider"].as_str())
                        .iter()
                        .map(Model::to_json)
                        .collect(),
                )),
                "get" => Ok(self
                    .catalog()
                    .get(&s("provider"), &s("model"))
                    .map_or(Value::Null, |m| m.to_json())),
                "price" => {
                    let m = self.catalog().get(&s("provider"), &s("model"));
                    Ok(match m {
                        Some(m) => {
                            json!({ "dollars": m.price(&args["usage"]), "source": m.source })
                        }
                        None => json!({ "dollars": null, "source": "unknown model" }),
                    })
                }
                "refresh" => self.refresh(args["provider"].as_str()).await,
                other => Err(ServiceError::UnknownMethod(other.to_owned())),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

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
}
