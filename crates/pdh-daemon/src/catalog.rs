//! The model catalog for `pdh models`: [`pdh_catalog`]'s data, live provider
//! lists fetched over HTTP, and the cache in `$PDH_HOME/catalog/catalog.json`
//! (the folder the WASM catalog plugin, `model-catalog@1`, gets as `/data`).

use serde_json::Value;

pub use pdh_catalog::{Catalog, Model, base_name, models_json, models_table};

/// The live-list cache file under `home`.
pub fn cache_path(home: &std::path::Path) -> std::path::PathBuf {
    home.join("catalog").join("catalog.json")
}

pub fn read_cache(path: &std::path::Path) -> Vec<Model> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    pdh_catalog::from_cache(&serde_json::from_str(&text).unwrap_or_default(), now())
}

pub fn write_cache(path: &std::path::Path, models: &[Model]) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(error) = std::fs::write(path, pdh_catalog::to_cache(models, now()).to_string()) {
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
        .ok_or("provider info without a name")?;
    let req = pdh_catalog::list_request(info, key.as_deref())?;
    let mut get = client
        .get(&req.url)
        .timeout(std::time::Duration::from_secs(20));
    for (name, value) in &req.headers {
        get = get.header(name, value);
    }
    let r = get.send().await.map_err(|e| e.to_string())?;
    let status = r.status();
    let text = r.text().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!(
            "HTTP {} {}",
            status.as_u16(),
            text.chars().take(200).collect::<String>()
        ));
    }
    let v: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    Ok(pdh_catalog::parse_list(provider, req.kind, &v))
}
