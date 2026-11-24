//! Jina Reader (`GET <base><url>`, `Accept: text/plain`): the page rendered
//! to Markdown. The key is optional.

use serde_json::Value;
use web_core::{FetcherResponse, status_error};

pub const NAME: &str = "jina";
pub const DEFAULT_KEY_ENV: &str = "JINA_API_KEY";
/// Overall limits for one request.
pub const TIMEOUT_S: u64 = 30;
pub const MAX_BYTES: usize = 10 * 1024 * 1024;

/// A request to send: URL and headers (the key is in them: never log).
pub struct Request {
    pub url: String,
    pub headers: Vec<(String, String)>,
}

fn base(config: &Value) -> String {
    let base = config["base_url"].as_str().unwrap_or("https://r.jina.ai/");
    format!("{}/", base.trim_end_matches('/'))
}

pub fn request(config: &Value, url: &str, key: Option<&str>) -> Request {
    let mut headers = vec![("accept".to_owned(), "text/plain".to_owned())];
    if let Some(k) = key {
        headers.push(("authorization".to_owned(), format!("Bearer {k}")));
    }
    Request {
        url: format!("{}{url}", base(config)),
        headers,
    }
}

/// The answer for an HTTP `status` and body text. Failures are short text
/// with a class word (`rate limited`, `out of credits`, `HTTP <n>`).
pub fn parse(status: u16, body: &str) -> Result<FetcherResponse, String> {
    if status != 200 {
        return Err(status_error(status, body));
    }
    if body.trim().is_empty() {
        return Err("empty response".into());
    }
    let title = body
        .lines()
        .next()
        .and_then(|l| l.strip_prefix("Title: "))
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty());
    Ok(FetcherResponse {
        markdown: body.to_owned(),
        title,
        status: Some(200),
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use serde_json::json;

    use super::*;

    #[test]
    fn the_key_is_optional_and_the_url_is_appended() {
        let r = request(&json!({}), "https://e.com/a?b=1", None);
        assert_eq!(r.url, "https://r.jina.ai/https://e.com/a?b=1");
        assert!(!r.headers.iter().any(|(h, _)| h == "authorization"));
        let r = request(
            &json!({ "base_url": "http://127.0.0.1:9/jina" }),
            "u",
            Some("k"),
        );
        assert_eq!(r.url, "http://127.0.0.1:9/jina/u");
        assert!(
            r.headers
                .iter()
                .any(|(h, v)| h == "authorization" && v == "Bearer k")
        );
    }

    #[test]
    fn answers_and_failures() {
        let ok = parse(200, "Title: Tabs\n\nURL Source: x\n\nbody").unwrap();
        assert_eq!(ok.title.as_deref(), Some("Tabs"));
        assert_eq!(ok.status, Some(200));
        assert_eq!(parse(200, "plain").unwrap().title, None);
        assert_eq!(parse(200, " \n").unwrap_err(), "empty response");
        assert!(parse(429, "").unwrap_err().contains("rate limited"));
        assert!(parse(402, "").unwrap_err().contains("out of credits"));
        assert!(parse(500, "x").unwrap_err().starts_with("HTTP 500"));
    }
}
