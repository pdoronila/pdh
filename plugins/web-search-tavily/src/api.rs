//! Tavily search (`POST /search`, bearer key).

use serde_json::{Value, json};
use web_core::{SearchRequest, SearchResponse, SearchResult, snippet, status_error};

pub const NAME: &str = "tavily";
pub const DEFAULT_KEY_ENV: &str = "TAVILY_API_KEY";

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
        .unwrap_or("https://api.tavily.com")
        .trim_end_matches('/')
}

fn s(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_owned()
}

pub fn request(config: &Value, req: &SearchRequest, key: &str) -> Request {
    let mut body = json!({
        "query": req.query,
        "max_results": req.max_results,
        "search_depth": "basic",
        "include_usage": true,
        "include_raw_content": false,
    });
    if !req.allowed_domains.is_empty() {
        body["include_domains"] = json!(req.allowed_domains);
    }
    if !req.blocked_domains.is_empty() {
        body["exclude_domains"] = json!(req.blocked_domains);
    }
    let mut headers = vec![json_ct()];
    headers.push(("authorization".into(), format!("Bearer {key}")));
    Request {
        url: format!("{}/search", base(config)),
        headers,
        body,
    }
}

/// The answer for an HTTP `status` and JSON `body`. Failures are short text
/// with a class word (`rate limited`, `out of credits`, `HTTP <n>`).
pub fn parse(status: u16, body: &Value) -> Result<SearchResponse, String> {
    if status != 200 {
        return Err(status_error(status, &body.to_string()));
    }
    let items = body["results"]
        .as_array()
        .ok_or("no results in the response")?;
    let results = items
        .iter()
        .map(|r| {
            let text = r["content"]
                .as_str()
                .or(r["text"].as_str())
                .unwrap_or_default();
            SearchResult {
                title: s(&r["title"]),
                url: s(&r["url"]),
                snippet: snippet(text),
            }
        })
        .collect();
    Ok(SearchResponse {
        provider: NAME.into(),
        results,
        credits: body["usage"]["credits"].as_f64().unwrap_or(1.0),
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
    fn request_has_domains_and_key() {
        let r = request(&json!({"base_url": "http://127.0.0.1:9"}), &req(), "k");
        assert_eq!(r.url, "http://127.0.0.1:9/search");
        assert_eq!(r.body["max_results"], 3);
        assert_eq!(r.body["include_domains"], json!(["docs.rs"]));
        assert_eq!(r.body["exclude_domains"], json!(["bad.example"]));
        assert!(
            r.headers
                .iter()
                .any(|(h, v)| h == "authorization" && v == "Bearer k")
        );
        assert_eq!(
            request(&json!({}), &SearchRequest::default(), "k").url,
            "https://api.tavily.com/search"
        );
    }

    #[test]
    fn parses_results_and_credits() {
        let long = "x ".repeat(500);
        let t = parse(200, &json!({ "results": [{ "title": "T", "url": "u", "content": long, "raw_content": "FULL PAGE" }], "usage": { "credits": 2 } })).unwrap();
        assert_eq!(t.results[0].title, "T");
        assert!(t.results[0].snippet.chars().count() <= 300);
        assert_eq!(t.credits, 2.0);
        assert!(!serde_json::to_string(&t).unwrap().contains("FULL PAGE"));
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
