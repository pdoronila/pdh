//! Tavily as a `web-search-provider@1` (world `service-plugin`, ADR 0028).
//!
//! `info {}` → `{name}`; `search {query, max_results, allowed_domains,
//! blocked_domains}` → `{provider, results: [{title, url, snippet}], credits,
//! cost_dollars}`. Holds one key, read from the variable `key_env` names.

pub mod api;

#[cfg(target_arch = "wasm32")]
mod plugin {
    wit_bindgen::generate!({
        path: "../../crates/pdh-wit/wit",
        world: "service-plugin",
    });

    use exports::pdh::core::service::Guest;
    use pdh::core::host;
    use pdh_guest::http;
    use serde_json::{Value, json};
    use web_core::SearchRequest;

    use crate::api;

    struct Provider;

    async fn search(args: Value, config: Value) -> Result<String, String> {
        let req: SearchRequest =
            serde_json::from_value(args).map_err(|e| format!("bad search arguments: {e}"))?;
        let env_name = config["key_env"].as_str().unwrap_or(api::DEFAULT_KEY_ENV);
        let key = std::env::var(env_name)
            .ok()
            .filter(|k| !k.trim().is_empty())
            .ok_or("no API key granted")?;
        let request = api::request(&config, &req, &key);
        let (status, body) = http::post_json(
            &request.url,
            &request.headers,
            &request.body,
            2 * 1024 * 1024,
        )
        .await?;
        let found = api::parse(status, &body)?;
        serde_json::to_string(&found).map_err(|e| e.to_string())
    }

    impl Guest for Provider {
        async fn call(method: String, args: String) -> Result<String, String> {
            let args: Value = serde_json::from_str(&args).unwrap_or_default();
            let config: Value = serde_json::from_str(&host::config()).unwrap_or_default();
            match method.as_str() {
                "info" => Ok(json!({ "name": api::NAME }).to_string()),
                "search" => search(args, config).await,
                other => Err(format!("unknown method {other}")),
            }
        }
    }

    export!(Provider);
}
