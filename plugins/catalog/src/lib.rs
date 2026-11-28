//! The model catalog (`model-catalog@1`, world `service-plugin`): every
//! model a session can use, with its context window, tool and thinking
//! support, and price, so budgets and routing have real numbers.
//!
//! Sources: `catalog/models.toml`, built in; live provider lists cached in
//! `/data/catalog.json` (24 h; the plugin's folder, `$PDH_HOME/catalog`,
//! shared with `pdh models`), from `refresh`: OpenRouter `/models`,
//! Anthropic `/v1/models`, any OpenAI-compatible `/models` (local servers
//! are free). Bedrock is not listed live (it needs SigV4; its Claude models
//! price from the first-party entry). A provider's key is its
//! `info.api_key_env`, which the profile must grant this slot (`env`).
//! `refresh` always fetches OpenRouter's public `/models` too, cached as
//! `openrouter-ref`: reference prices only, never listed.
//!
//! A price comes from the first layer that has it (`pdh_catalog` docs):
//! 1. the slot's config `models = [{provider, model, input, output, ...}]`;
//! 2. the provider's own entry (shipped, then live);
//! 3. the same base name (`us.anthropic.claude-opus-5-5-v1:0`,
//!    `deepseek/deepseek-v4-flash` → `claude-opus-5-5`, `deepseek-v4-flash`)
//!    in the shipped table, else in the OpenRouter reference list. A miss
//!    there while the reference cache is stale refreshes it (once per
//!    instance, quietly) and looks again.
//!
//! Methods: `list {provider?}`, `get {provider, model}`, `price {provider,
//! model, usage}` → `{dollars, source}` (`source`: where the price came
//! from), `refresh {provider?}`.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "service-plugin",
});

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use exports::pdh::core::service::Guest;
use pdh::core::host;
use pdh_catalog::{Catalog, Model};
use pdh_guest::http;
use serde_json::{Value, json};

const CACHE: &str = "/data/catalog.json";

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn read_cache() -> Vec<Model> {
    std::fs::read_to_string(CACHE)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .map(|v| pdh_catalog::from_cache(&v, now()))
        .unwrap_or_default()
}

fn config() -> Value {
    serde_json::from_str(&host::config()).unwrap_or_default()
}

/// The catalog, built once per instance and again after a refresh.
static BUILT: Mutex<Option<Catalog>> = Mutex::new(None);

fn catalog() -> Catalog {
    let mut built = BUILT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    built
        .get_or_insert_with(|| {
            let mut c = Catalog::shipped();
            c.add_cached(read_cache());
            c.insert_overrides(&config()["models"]);
            c
        })
        .clone()
}

async fn fetch(info: &Value) -> Result<Vec<Model>, String> {
    let provider = info["provider"]
        .as_str()
        .ok_or("provider info without a name")?;
    let key = info["api_key_env"]
        .as_str()
        .and_then(|k| std::env::var(k).ok());
    let req = pdh_catalog::list_request(info, key.as_deref())?;
    let r = http::get_with(
        &req.url,
        &req.headers,
        http::Timeouts::all(Duration::from_secs(20)),
    )
    .await?;
    let status = r.status;
    let text = r.text().await;
    if !(200..300).contains(&status) {
        return Err(format!(
            "HTTP {status} {}",
            text.chars().take(200).collect::<String>()
        ));
    }
    let v: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    Ok(pdh_catalog::parse_list(provider, req.kind, &v))
}

async fn refresh(only: Option<&str>) -> Value {
    let infos = host::call_service_all(
        "model-provider@1".to_owned(),
        "info".to_owned(),
        "{}".to_owned(),
    )
    .await;
    let mut fetched = Vec::new();
    let mut report = Vec::new();
    // OpenRouter's public list, for reference prices: always.
    match fetch(&pdh_catalog::reference_info()).await {
        Ok(models) => fetched.extend(models),
        Err(e) => report.push(json!({ "provider": pdh_catalog::REFERENCE, "error": e })),
    }
    for info in infos {
        let info: Value = info
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let name = info["provider"].as_str().unwrap_or_default().to_owned();
        if only.is_some_and(|o| o != name)
            || info["plugin"]
                .as_str()
                .unwrap_or_default()
                .contains("bedrock")
        {
            continue;
        }
        match fetch(&info).await {
            Ok(models) => {
                report.push(json!({ "provider": name, "models": models.len() }));
                fetched.extend(models);
            }
            Err(e) => report.push(json!({ "provider": name, "error": e })),
        }
    }
    store(fetched);
    host::emit(
        "catalog.refreshed",
        &json!({ "providers": report }).to_string(),
    );
    json!({ "providers": report })
}

/// Writes `fetched` into the cache, keeping other providers' entries, and
/// rebuilds the catalog on its next use.
fn store(fetched: Vec<Model>) {
    let refreshed: std::collections::BTreeSet<String> =
        fetched.iter().map(|m| m.provider.clone()).collect();
    let mut cached: Vec<Model> = read_cache()
        .into_iter()
        .filter(|m| !refreshed.contains(&m.provider))
        .collect();
    cached.extend(fetched);
    if let Err(error) = std::fs::write(CACHE, pdh_catalog::to_cache(&cached, now()).to_string()) {
        host::log("warn", &format!("writing {CACHE}: {error}"));
    }
    *BUILT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

/// Whether this instance already tried a lazy reference refresh.
static LAZY_TRIED: AtomicBool = AtomicBool::new(false);

/// `price`: the catalog's price, refreshing a stale reference list once
/// when the lookup reaches it.
async fn price(provider: &str, model: &str, usage: &Value) -> Value {
    let mut found = catalog().lookup(provider, model);
    if found.refresh && !LAZY_TRIED.swap(true, Ordering::SeqCst) {
        match fetch(&pdh_catalog::reference_info()).await {
            Ok(models) => {
                store(models);
                found = catalog().lookup(provider, model);
            }
            Err(e) => host::log(
                "warn",
                &format!("refreshing {}: {e}", pdh_catalog::REFERENCE),
            ),
        }
    }
    match found.model {
        Some(m) => json!({ "dollars": m.price(usage), "source": m.price_source() }),
        None => json!({ "dollars": null, "source": "unknown model" }),
    }
}

struct Plugin;

impl Guest for Plugin {
    async fn call(method: String, args: String) -> Result<String, String> {
        let args: Value = serde_json::from_str(&args).unwrap_or_default();
        let s = |k: &str| args[k].as_str().unwrap_or_default().to_owned();
        let out = match method.as_str() {
            "list" => Value::Array(
                catalog()
                    .list(args["provider"].as_str())
                    .iter()
                    .map(Model::to_json)
                    .collect(),
            ),
            "get" => catalog()
                .get(&s("provider"), &s("model"))
                .map_or(Value::Null, |m| m.to_json()),
            "price" => price(&s("provider"), &s("model"), &args["usage"]).await,
            "refresh" => refresh(args["provider"].as_str()).await,
            other => return Err(format!("unknown method {other}")),
        };
        Ok(out.to_string())
    }
}

export!(Plugin);
