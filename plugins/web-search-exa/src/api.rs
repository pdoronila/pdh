//! Exa search (`POST /search`, `x-api-key`).

use serde_json::{Value, json};
use web_core::{SearchRequest, SearchResponse, SearchResult, snippet, status_error};

pub const NAME: &str = "exa";
pub const DEFAULT_KEY_ENV: &str = "EXA_API_KEY";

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
        .unwrap_or("https://api.exa.ai")
        .trim_end_matches('/')
}

fn s(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_owned()
}

pub fn request(config: &Value, req: &SearchRequest, key: &str) -> Request {
    let mut body = json!({
        "query": req.query,
        "numResults": req.max_results,
        "contents": { "text": { "maxCharacters": 400 } },
    });
    if !req.allowed_domains.is_empty() {
        body["includeDomains"] = json!(req.allowed_domains);
    }
    if !req.blocked_domains.is_empty() {
        body["excludeDomains"] = json!(req.blocked_domains);
    }
    let headers = vec![json_ct(), ("x-api-key".into(), key.to_owned())];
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
            let text = r["text"]
                .as_str()
                .or(r["summary"].as_str())
                .or(r["content"].as_str())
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
        credits: 1.0,
        cost_dollars: body["costDollars"]["total"].as_f64(),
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
        assert_eq!(r.body["numResults"], 3);
        assert_eq!(r.body["includeDomains"], json!(["docs.rs"]));
        assert_eq!(r.body["excludeDomains"], json!(["bad.example"]));
        assert!(r.headers.iter().any(|(h, v)| h == "x-api-key" && v == "k"));
    }

    #[test]
    fn parses_results_and_cost() {
        let e = parse(200, &json!({ "results": [{ "title": "E", "url": "v", "text": "a  b\n c" }], "costDollars": { "total": 0.005 } })).unwrap();
        assert_eq!(e.results[0].snippet, "a b c");
        assert_eq!(e.cost_dollars, Some(0.005));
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
