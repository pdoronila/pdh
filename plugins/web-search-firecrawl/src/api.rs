//! Firecrawl search (`POST /v2/search`). Works without a key on its keyless tier; a granted key raises the limits. It has no domain parameters: `web-search` filters afterwards.

use serde_json::{Value, json};
use web_core::{SearchRequest, SearchResponse, SearchResult, snippet, status_error};

pub const NAME: &str = "firecrawl";
pub const DEFAULT_KEY_ENV: &str = "FIRECRAWL_API_KEY";

/// A request to send: URL, headers (the key is in them: never log) and body.
pub struct Request {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Value,
}

fn json_ct() -> (String, String) {
    ("content-type".into(), "application/json".into())
}

fn base(config: &Value) -> &str {
    config["base_url"]
        .as_str()
        .unwrap_or("https://api.firecrawl.dev")
        .trim_end_matches('/')
}

fn s(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_owned()
}

pub fn request(config: &Value, req: &SearchRequest, key: Option<&str>) -> Request {
    let mut headers = vec![json_ct()];
    if let Some(k) = key {
        headers.push(("authorization".into(), format!("Bearer {k}")));
    }
    Request {
        url: format!("{}/v2/search", base(config)),
        headers,
        body: json!({ "query": req.query, "limit": req.max_results, "highlights": false }),
    }
}

/// The answer for an HTTP `status` and JSON `body`. Failures are short text
/// with a class word (`rate limited`, `out of credits`, `HTTP <n>`).
pub fn parse(status: u16, body: &Value) -> Result<SearchResponse, String> {
    if status != 200 {
        return Err(status_error(status, &body.to_string()));
    }
    let items = body["data"]["web"]
        .as_array()
        .filter(|a| !a.is_empty())
        .ok_or("no results in the response")?;
    let results = items
        .iter()
        .map(|r| SearchResult {
            title: s(&r["title"]),
            url: s(&r["url"]),
            snippet: snippet(r["description"].as_str().unwrap_or_default()),
        })
        .collect();
    Ok(SearchResponse {
        provider: NAME.into(),
        results,
        credits: body["creditsUsed"].as_f64().unwrap_or(1.0),
        cost_dollars: None,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn req() -> SearchRequest {
        SearchRequest {
            query: "q".into(),
            max_results: 3,
            allowed_domains: vec!["docs.rs".into()],
            blocked_domains: vec!["bad.example".into()],
        }
    }

    #[test]
    fn request_is_keyless_unless_granted() {
        let r = request(&json!({}), &req(), None);
        assert_eq!(r.url, "https://api.firecrawl.dev/v2/search");
        assert_eq!(
            r.body,
            json!({ "query": "q", "limit": 3, "highlights": false })
        );
        assert!(!r.headers.iter().any(|(h, _)| h == "authorization"));
        let r = request(
            &json!({"base_url": "http://127.0.0.1:9/firecrawl"}),
            &req(),
            Some("fc-k"),
        );
        assert_eq!(r.url, "http://127.0.0.1:9/firecrawl/v2/search");
        assert!(
            r.headers
                .iter()
                .any(|(h, v)| h == "authorization" && v == "Bearer fc-k")
        );
    }

    #[test]
    fn parses_results_and_failures() {
        let f = parse(200, &json!({ "success": true, "data": { "web": [{ "title": "F", "url": "w", "description": "d  e\n f" }] }, "creditsUsed": 2 })).unwrap();
        assert_eq!(f.results[0].snippet, "d e f");
        assert_eq!(f.credits, 2.0);
        assert!(
            parse(200, &json!({ "success": true, "data": {} }))
                .unwrap_err()
                .contains("no results")
        );
        assert!(
            parse(200, &json!({ "data": { "web": [] } }))
                .unwrap_err()
                .contains("no results")
        );
    }

    #[test]
    fn failures_have_class_words() {
        assert!(parse(429, &json!({})).unwrap_err().contains("rate limited"));
        assert!(
            parse(432, &json!({}))
                .unwrap_err()
                .contains("out of credits")
        );
        assert!(parse(500, &json!({})).unwrap_err().starts_with("HTTP 500"));
    }
}
