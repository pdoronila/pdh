//! Jina Reader as a `web-fetcher@1` (world `service-plugin`, ADR 0028).
//!
//! `info {}` → `{name}`; `fetch {url}` → `{markdown, title?, status?}` or an
//! error text with a class word (`rate limited`, `out of credits`,
//! `HTTP <n>`, `timeout after <n>s`, `empty response`). Holds one optional key,
//! read from the variable `key_env` names; it never appears in an answer.

pub mod api;

#[cfg(target_arch = "wasm32")]
mod plugin {
    wit_bindgen::generate!({
        path: "../../crates/pdh-wit/wit",
        world: "service-plugin",
    });

    use std::time::Duration;

    use exports::pdh::core::service::Guest;
    use pdh::core::host;
    use pdh_guest::http::{self, ReadError, Timeouts};
    use serde_json::{Value, json};
    use web_core::FetcherRequest;

    use crate::api;

    struct Fetcher;

    async fn fetch(args: Value, config: Value) -> Result<String, String> {
        let req: FetcherRequest =
            serde_json::from_value(args).map_err(|e| format!("bad fetch arguments: {e}"))?;
        let env_name = config["key_env"].as_str().unwrap_or(api::DEFAULT_KEY_ENV);
        let key = std::env::var(env_name)
            .ok()
            .filter(|k| !k.trim().is_empty());
        let request = api::request(&config, &req.url, key.as_deref());
        let timeouts = Timeouts::all(Duration::from_secs(api::TIMEOUT_S));
        let mut r = http::get_with(&request.url, &request.headers, timeouts).await?;
        let status = r.status;
        let body = match r.read_capped(api::MAX_BYTES).await {
            Ok(b) => b,
            Err(ReadError::TooLarge) => return Err("response too large".into()),
            Err(ReadError::Failed(e)) => return Err(e),
        };
        let answer = api::parse(status, &String::from_utf8_lossy(&body))?;
        serde_json::to_string(&answer).map_err(|e| e.to_string())
    }

    impl Guest for Fetcher {
        async fn call(method: String, args: String) -> Result<String, String> {
            let args: Value = serde_json::from_str(&args).unwrap_or_default();
            let config: Value = serde_json::from_str(&host::config()).unwrap_or_default();
            match method.as_str() {
                "info" => Ok(json!({ "name": api::NAME }).to_string()),
                "fetch" => fetch(args, config).await,
                other => Err(format!("unknown method {other}")),
            }
        }
    }

    export!(Fetcher);
}
