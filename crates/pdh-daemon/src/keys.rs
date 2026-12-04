//! The Settings page's **Test** for a provider key (ADR 0024): list the
//! models it can reach. The key is read in the daemon (keychain, then the
//! daemon's env) and never leaves it; the answer is a count, a few model
//! names, or the provider's error.
//!
//! - Command Code (and OpenRouter, for `pdh auth` users): OpenAI-compatible
//!   `GET /models`;
//! - Anthropic (API key or setup-token), a local Anthropic-style server and
//!   custom providers (`custom:<slot>`, bearer key): `GET /v1/models`.

use std::collections::BTreeMap;

use serde_json::{Value, json};

/// The providers Settings can test, with the key each needs. Custom
/// providers (Settings → Custom providers) are listed from settings.toml.
pub const PROVIDERS: [(&str, &str, &str); 5] = [
    ("local", "Local model (OpenAI-compatible)", "LOCAL_API_KEY"),
    (
        "local-anthropic",
        "Local model (Anthropic Messages)",
        "ANTHROPIC_LOCAL_API_KEY",
    ),
    ("commandcode", "Command Code", "COMMAND_CODE_API_KEY"),
    ("anthropic", "Anthropic API", "ANTHROPIC_API_KEY"),
    (
        "anthropic-oauth",
        "Anthropic setup-token",
        "CLAUDE_CODE_OAUTH_TOKEN",
    ),
];

/// Where a provider is, for tests: the real hosts by default.
#[derive(Debug, Clone, Default)]
pub struct Endpoints {
    pub openrouter: Option<String>,
    pub commandcode: Option<String>,
    pub anthropic: Option<String>,
    /// The local model server (Settings → Local model).
    pub local: Option<String>,
    /// The local Anthropic-style server.
    pub local_anthropic: Option<String>,
    /// Custom providers' base URLs by slot.
    pub custom: BTreeMap<String, String>,
}

/// Lists `provider`'s models with its stored key: `{ok, count, sample}` or
/// `{ok: false, error}`. `key` looks a name up (keychain, then env).
pub async fn test(provider: &str, key: impl Fn(&str) -> Option<String>, at: &Endpoints) -> Value {
    match list(provider, key, at).await {
        Ok(models) => json!({ "ok": true, "count": models.len(),
                              "sample": models.iter().take(5).collect::<Vec<_>>() }),
        Err(error) => json!({ "ok": false, "error": error }),
    }
}

/// The slot (model-id prefix) a Settings provider's models route under.
pub fn slot(provider: &str) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;
    if provider == "anthropic-oauth" {
        Cow::Borrowed("anthropic")
    } else if let Some(slug) = provider.strip_prefix("custom:") {
        Cow::Owned(crate::user_settings::custom_slot(slug))
    } else {
        Cow::Borrowed(provider)
    }
}

/// Every model id `provider` reaches with its stored key. `claude-plan`
/// (Claude Code on your plan) has no list endpoint: its shipped catalog
/// entries are its list.
pub async fn list(
    provider: &str,
    key: impl Fn(&str) -> Option<String>,
    at: &Endpoints,
) -> Result<Vec<String>, String> {
    let client = reqwest::Client::new();
    if let Some(slot) = provider.strip_prefix("custom:") {
        let base = at
            .custom
            .get(slot)
            .ok_or_else(|| format!("no custom provider {slot}"))?;
        let env = crate::user_settings::custom_env(slot);
        let k = key(&env).ok_or_else(|| format!("no {env} saved"))?;
        let info = json!({ "provider": slot, "plugin": "model-anthropic",
                           "base_url": base, "auth": "bearer" });
        return crate::catalog::fetch(&client, &info, Some(k))
            .await
            .map(|m| m.into_iter().map(|m| m.model).collect());
    }
    match provider {
        "claude-plan" => Ok(crate::catalog::Catalog::shipped()
            .list(Some("claude-plan"))
            .into_iter()
            .map(|m| m.model)
            .collect()),
        "openrouter" => {
            openai_compat(
                &client,
                "openrouter",
                at.openrouter
                    .as_deref()
                    .unwrap_or("https://openrouter.ai/api/v1"),
                key("OPENROUTER_API_KEY"),
            )
            .await
        }
        "commandcode" => {
            openai_compat(
                &client,
                "commandcode",
                at.commandcode
                    .as_deref()
                    .unwrap_or("https://api.commandcode.ai/provider/v1"),
                key("COMMAND_CODE_API_KEY"),
            )
            .await
        }
        "anthropic" | "anthropic-oauth" => {
            let (env, auth) = if provider == "anthropic" {
                ("ANTHROPIC_API_KEY", "key")
            } else {
                ("CLAUDE_CODE_OAUTH_TOKEN", "oauth")
            };
            match key(env) {
                None => Err(format!("no {env} saved")),
                Some(k) => {
                    let info = json!({ "provider": "anthropic", "plugin": "model-anthropic",
                                       "base_url": at.anthropic, "auth": auth });
                    crate::catalog::fetch(&client, &info, Some(k))
                        .await
                        .map(|m| m.into_iter().map(|m| m.model).collect())
                }
            }
        }
        // A local server: its key is optional (`api-key=off`).
        "local" => {
            let base = at
                .local
                .as_deref()
                .unwrap_or(crate::user_settings::LOCAL_URL);
            let info =
                json!({ "provider": "local", "plugin": "model-openai-compat", "base_url": base });
            crate::catalog::fetch(&client, &info, key("LOCAL_API_KEY"))
                .await
                .map(|m| m.into_iter().map(|m| m.model).collect())
        }
        "local-anthropic" => {
            let base = at
                .local_anthropic
                .as_deref()
                .unwrap_or(crate::user_settings::LOCAL_ANTHROPIC_URL);
            let info = json!({ "provider": "local-anthropic", "plugin": "model-anthropic",
                               "base_url": base, "auth": "key" });
            crate::catalog::fetch(
                &client,
                &info,
                key(crate::user_settings::LOCAL_ANTHROPIC_ENV),
            )
            .await
            .map(|m| m.into_iter().map(|m| m.model).collect())
        }
        other => Err(format!("no model list for {other}")),
    }
}

async fn openai_compat(
    client: &reqwest::Client,
    provider: &str,
    base: &str,
    key: Option<String>,
) -> Result<Vec<String>, String> {
    let key = key.ok_or_else(|| format!("no key saved for {provider}"))?;
    let info = json!({ "provider": provider, "plugin": "model-openai-compat", "base_url": base });
    crate::catalog::fetch(client, &info, Some(key))
        .await
        .map(|m| m.into_iter().map(|m| m.model).collect())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A one-shot HTTP server: answers `body` with `status` when the
    /// request's headers contain `needle`, else 401. Returns its base URL
    /// and the request it saw.
    async fn serve(
        status_ok: &'static str,
        needle: &'static str,
    ) -> (String, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = s.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let (code, body) = if req.to_lowercase().contains(&needle.to_lowercase()) {
                ("200 OK", status_ok)
            } else {
                ("401 Unauthorized", r#"{"error":"invalid key"}"#)
            };
            let resp = format!(
                "HTTP/1.1 {code}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            s.write_all(resp.as_bytes()).await.unwrap();
            req
        });
        (format!("http://{addr}"), seen)
    }

    #[tokio::test]
    async fn a_local_server_lists_its_models_without_a_key() {
        let (base, _) = serve(r#"{"data":[{"id":"inkling-2-mini"}]}"#, "get /models").await;
        let at = Endpoints {
            local: Some(base),
            ..Default::default()
        };
        let got = list("local", |_| None, &at).await;
        assert_eq!(got.unwrap(), ["inkling-2-mini"]);
    }

    #[tokio::test]
    async fn a_good_key_lists_models_and_a_bad_one_says_why() {
        let models =
            r#"{"data":[{"id":"anthropic/claude-opus-5-5"},{"id":"deepseek/deepseek-v4"}]}"#;
        let (base, _) = serve(models, "authorization: bearer good-key").await;
        let at = Endpoints {
            openrouter: Some(base),
            ..Default::default()
        };
        let got = test("openrouter", |_| Some("good-key".into()), &at).await;
        assert_eq!(got["ok"], true, "{got}");
        assert_eq!(got["count"], 2);
        assert!(
            !got.to_string().contains("good-key"),
            "the key never comes back"
        );
        let (base, _) = serve(models, "authorization: bearer good-key").await;
        let at = Endpoints {
            commandcode: Some(base),
            ..Default::default()
        };
        let got = test("commandcode", |_| Some("bad-key".into()), &at).await;
        assert_eq!(got["ok"], false);
        assert!(got["error"].as_str().unwrap().contains("401"), "{got}");
        let got = test("openrouter", |_| None, &Endpoints::default()).await;
        assert!(got["error"].as_str().unwrap().contains("no key saved"));
    }

    #[tokio::test]
    async fn a_local_anthropic_server_lists_its_models_with_an_optional_key() {
        let models = r#"{"data":[{"id":"claude-local"}]}"#;
        let (base, seen) = serve(models, "get /v1/models").await;
        let at = Endpoints {
            local_anthropic: Some(base),
            ..Default::default()
        };
        let got = list("local-anthropic", |_| None, &at).await;
        assert_eq!(got.unwrap(), ["claude-local"]);
        assert!(
            seen.await
                .unwrap()
                .to_lowercase()
                .contains("anthropic-version")
        );
        let (base, seen) = serve(models, "x-api-key: k1").await;
        let at = Endpoints {
            local_anthropic: Some(format!("{base}/v1")),
            ..Default::default()
        };
        let key = |n: &str| (n == "ANTHROPIC_LOCAL_API_KEY").then(|| "k1".to_owned());
        assert_eq!(
            list("local-anthropic", key, &at).await.unwrap(),
            ["claude-local"]
        );
        assert!(
            seen.await.unwrap().contains("/v1/models"),
            "a /v1 base isn't doubled"
        );
    }

    #[tokio::test]
    async fn a_custom_provider_lists_models_with_its_bearer_key() {
        let models = r#"{"data":[{"id":"claude-sonnet-5-5"}]}"#;
        let (base, seen) = serve(models, "authorization: bearer work-key").await;
        let mut at = Endpoints::default();
        at.custom.insert("work-router".into(), base);
        let key =
            |n: &str| (n == "ANTHROPIC_CUSTOM_WORK_ROUTER_API_KEY").then(|| "work-key".to_owned());
        let got = test("custom:work-router", key, &at).await;
        assert_eq!(got["ok"], true, "{got}");
        let req = seen.await.unwrap().to_lowercase();
        assert!(
            !req.contains("x-api-key") && !req.contains("oauth"),
            "{req}"
        );
        let got = test("custom:work-router", |_| None, &at).await;
        assert!(
            got["error"]
                .as_str()
                .unwrap()
                .contains("no ANTHROPIC_CUSTOM_WORK_ROUTER_API_KEY")
        );
        let got = test("custom:nope", |_| None, &at).await;
        assert_eq!(got["ok"], false);
        assert_eq!(slot("custom:work-router"), "custom-work-router");
    }
}
