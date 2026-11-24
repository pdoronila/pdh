//! The Settings page's **Test** for a provider key (ADR 0024): list the
//! models it can reach. The key is read in the daemon (keychain, then the
//! daemon's env) and never leaves it; the answer is a count, a few model
//! names, or the provider's error.
//!
//! - OpenRouter, Command Code: OpenAI-compatible `GET /models`;
//! - Anthropic (API key or setup-token): `GET /v1/models`;
//! - AWS Bedrock: `ListFoundationModels`, signed with SigV4, with the key
//!   pair saved in Settings or else the standard AWS chain (profile, SSO).

use serde_json::{Value, json};

#[path = "../../../plugins/model-bedrock/src/sigv4.rs"]
#[allow(dead_code, clippy::unwrap_used)]
mod sigv4;

/// The providers Settings can test, with the key each needs.
pub const PROVIDERS: [(&str, &str, &str); 6] = [
    ("local", "Local model (OpenAI-compatible)", "LOCAL_API_KEY"),
    ("openrouter", "OpenRouter", "OPENROUTER_API_KEY"),
    ("commandcode", "Command Code", "COMMAND_CODE_API_KEY"),
    ("bedrock", "AWS Bedrock", "AWS_ACCESS_KEY_ID"),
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
    /// `https://bedrock.<region>.amazonaws.com` by default.
    pub bedrock: Option<String>,
    /// The local model server (Settings → Local model).
    pub local: Option<String>,
}

/// Lists `provider`'s models with its stored key: `{ok, count, sample}` or
/// `{ok: false, error}`. `key` looks a name up (keychain, then env).
pub async fn test(
    provider: &str,
    key: impl Fn(&str) -> Option<String>,
    aws: &crate::user_settings::Aws,
    at: &Endpoints,
) -> Value {
    match list(provider, key, aws, at).await {
        Ok(models) => json!({ "ok": true, "count": models.len(),
                              "sample": models.iter().take(5).collect::<Vec<_>>() }),
        Err(error) => json!({ "ok": false, "error": error }),
    }
}

/// The slot (model-id prefix) a Settings provider's models route under.
pub fn slot(provider: &str) -> &str {
    if provider == "anthropic-oauth" {
        "anthropic"
    } else {
        provider
    }
}

/// Every model id `provider` reaches with its stored key. `claude-plan`
/// (Claude Code on your plan) has no list endpoint: its shipped catalog
/// entries are its list.
pub async fn list(
    provider: &str,
    key: impl Fn(&str) -> Option<String>,
    aws: &crate::user_settings::Aws,
    at: &Endpoints,
) -> Result<Vec<String>, String> {
    let client = reqwest::Client::new();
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
        "bedrock" => bedrock(&client, &key, aws, at.bedrock.as_deref()).await,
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

async fn bedrock(
    client: &reqwest::Client,
    key: &impl Fn(&str) -> Option<String>,
    aws: &crate::user_settings::Aws,
    endpoint: Option<&str>,
) -> Result<Vec<String>, String> {
    let (id, secret, token, chain_region) =
        match (key("AWS_ACCESS_KEY_ID"), key("AWS_SECRET_ACCESS_KEY")) {
            (Some(id), Some(secret)) => (id, secret, key("AWS_SESSION_TOKEN"), None),
            _ => {
                let c = pdh_credentials::aws(aws.profile.as_deref(), aws.region.as_deref())
                    .await
                    .map_err(|e| format!("no AWS keys saved, and the AWS chain has none: {e}"))?;
                (
                    c.access_key_id,
                    c.secret_access_key,
                    c.session_token,
                    c.region,
                )
            }
        };
    let region = aws
        .region
        .clone()
        .or(chain_region)
        .unwrap_or_else(|| "us-east-1".into());
    let base = endpoint.map_or_else(
        || format!("https://bedrock.{region}.amazonaws.com"),
        str::to_owned,
    );
    let host = base
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_owned();
    let path = "/foundation-models";
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let signed = sigv4::sign(
        &sigv4::Request {
            method: "GET",
            host: &host,
            path,
            query: "",
            headers: &[],
            body: b"",
        },
        &sigv4::Credentials {
            access_key_id: &id,
            secret_access_key: &secret,
            session_token: token.as_deref(),
        },
        &region,
        "bedrock",
        &sigv4::amz_date(now),
    );
    let mut get = client
        .get(format!("{}{path}", base.trim_end_matches('/')))
        .timeout(std::time::Duration::from_secs(20));
    for (k, v) in &signed {
        get = get.header(k, v);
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
    Ok(v["modelSummaries"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["modelId"].as_str().map(str::to_owned))
        .collect())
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
        let got = list(
            "local",
            |_| None,
            &crate::user_settings::Aws::default(),
            &at,
        )
        .await;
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
        let aws = crate::user_settings::Aws::default();
        let got = test("openrouter", |_| Some("good-key".into()), &aws, &at).await;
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
        let got = test("commandcode", |_| Some("bad-key".into()), &aws, &at).await;
        assert_eq!(got["ok"], false);
        assert!(got["error"].as_str().unwrap().contains("401"), "{got}");
        let got = test("openrouter", |_| None, &aws, &Endpoints::default()).await;
        assert!(got["error"].as_str().unwrap().contains("no key saved"));
    }

    #[tokio::test]
    async fn bedrock_signs_with_the_saved_key_pair() {
        let list = r#"{"modelSummaries":[{"modelId":"anthropic.claude-opus-5-5-v1:0"}]}"#;
        let (base, seen) = serve(list, "Credential=AKIATEST/").await;
        let at = Endpoints {
            bedrock: Some(base),
            ..Default::default()
        };
        let aws = crate::user_settings::Aws {
            region: Some("us-west-2".into()),
            profile: None,
        };
        let keys = |name: &str| match name {
            "AWS_ACCESS_KEY_ID" => Some("AKIATEST".to_owned()),
            "AWS_SECRET_ACCESS_KEY" => Some("secret-value".to_owned()),
            _ => None,
        };
        let got = test("bedrock", keys, &aws, &at).await;
        assert_eq!(got["ok"], true, "{got}");
        assert_eq!(got["sample"][0], "anthropic.claude-opus-5-5-v1:0");
        let req = seen.await.unwrap();
        assert!(req.contains("/us-west-2/bedrock/aws4_request"), "{req}");
        assert!(!req.contains("secret-value"), "the secret is never sent");
    }
}
