//! Tavily, Exa and Firecrawl: request shapes and response parsing.
//! Firecrawl works without a key (its keyless tier); a key raises limits.

use serde_json::{Value, json};

pub struct Request {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Value,
}

#[derive(Debug)]
pub struct Found {
    pub results: Vec<Value>,
    pub credits: f64,
    pub cost_dollars: Option<f64>,
}

/// The request for `provider`, or `None` without its key (Tavily, Exa).
/// Firecrawl always has a request: the key header is added only if granted.
pub fn request(
    provider: &str,
    config: &Value,
    query: &str,
    max: u64,
    key: impl Fn(&str) -> Option<String>,
) -> Option<Request> {
    let json_ct = ("content-type".to_owned(), "application/json".to_owned());
    match provider {
        "tavily" => Some(Request {
            url: format!(
                "{}/search",
                config["tavily_base"]
                    .as_str()
                    .unwrap_or("https://api.tavily.com")
            ),
            headers: vec![
                json_ct,
                (
                    "authorization".into(),
                    format!("Bearer {}", key("TAVILY_API_KEY")?),
                ),
            ],
            body: json!({ "query": query, "max_results": max, "search_depth": "basic", "include_usage": true }),
        }),
        "exa" => Some(Request {
            url: format!(
                "{}/search",
                config["exa_base"].as_str().unwrap_or("https://api.exa.ai")
            ),
            headers: vec![json_ct, ("x-api-key".into(), key("EXA_API_KEY")?)],
            body: json!({ "query": query, "numResults": max, "contents": { "text": { "maxCharacters": 800 } } }),
        }),
        "firecrawl" => {
            let mut headers = vec![json_ct];
            if let Some(k) = key("FIRECRAWL_API_KEY") {
                headers.push(("authorization".into(), format!("Bearer {k}")));
            }
            Some(Request {
                url: format!(
                    "{}/v2/search",
                    config["firecrawl_base"]
                        .as_str()
                        .unwrap_or("https://api.firecrawl.dev")
                ),
                headers,
                body: json!({ "query": query, "limit": max, "highlights": false }),
            })
        }
        _ => None,
    }
}

fn snippet(s: &str) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    s.chars().take(600).collect()
}

pub fn parse(provider: &str, status: u16, body: &Value) -> Result<Found, String> {
    match status {
        200 => {}
        429 => return Err("rate limited (HTTP 429)".into()),
        402 | 432 | 433 => return Err(format!("out of credits (HTTP {status})")),
        s => {
            return Err(format!(
                "HTTP {s}: {}",
                body.to_string().chars().take(200).collect::<String>()
            ));
        }
    }
    if provider == "firecrawl" {
        let items = body["data"]["web"]
            .as_array()
            .filter(|a| !a.is_empty())
            .ok_or("no results in the response")?;
        let results = items
            .iter()
            .map(|r| {
                let text = r["description"].as_str().unwrap_or_default();
                json!({ "title": r["title"], "url": r["url"], "snippet": snippet(text) })
            })
            .collect();
        return Ok(Found {
            results,
            credits: body["creditsUsed"].as_f64().unwrap_or(1.0),
            cost_dollars: None,
        });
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
                .or(r["summary"].as_str())
                .unwrap_or_default();
            json!({ "title": r["title"], "url": r["url"], "snippet": snippet(text) })
        })
        .collect();
    Ok(match provider {
        "tavily" => Found {
            results,
            credits: body["usage"]["credits"].as_f64().unwrap_or(1.0),
            cost_dollars: None,
        },
        _ => {
            let cost = body["costDollars"]["total"].as_f64();
            Found {
                results,
                credits: 1.0,
                cost_dollars: cost,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn requests_need_keys() {
        let none = |_: &str| None;
        assert!(request("tavily", &json!({}), "q", 5, none).is_none());
        let r = request(
            "exa",
            &json!({ "exa_base": "http://127.0.0.1:9" }),
            "q",
            3,
            |_| Some("k".into()),
        )
        .unwrap();
        assert_eq!(r.url, "http://127.0.0.1:9/search");
        assert_eq!(r.body["numResults"], 3);
    }

    #[test]
    fn responses_and_failures() {
        let t = parse("tavily", 200, &json!({ "results": [{ "title": "T", "url": "u", "content": "a  b\n c" }], "usage": { "credits": 2 } })).unwrap();
        assert_eq!(t.results[0]["snippet"], "a b c");
        assert_eq!(t.credits, 2.0);
        let e = parse("exa", 200, &json!({ "results": [{ "title": "E", "url": "v", "text": "x" }], "costDollars": { "total": 0.005 } })).unwrap();
        assert_eq!(e.cost_dollars, Some(0.005));
        assert!(
            parse("tavily", 429, &json!({}))
                .unwrap_err()
                .contains("rate limited")
        );
        assert!(
            parse("tavily", 432, &json!({}))
                .unwrap_err()
                .contains("out of credits")
        );
    }

    #[test]
    fn firecrawl_request_is_keyless() {
        let r = request("firecrawl", &json!({}), "q", 4, |_| None).unwrap();
        assert_eq!(r.url, "https://api.firecrawl.dev/v2/search");
        assert_eq!(
            r.body,
            json!({ "query": "q", "limit": 4, "highlights": false })
        );
        assert!(!r.headers.iter().any(|(h, _)| h == "authorization"));
    }

    #[test]
    fn firecrawl_request_sends_a_granted_key() {
        let r = request(
            "firecrawl",
            &json!({ "firecrawl_base": "http://127.0.0.1:9/firecrawl" }),
            "q",
            4,
            |name| (name == "FIRECRAWL_API_KEY").then(|| "fc-k".into()),
        )
        .unwrap();
        assert_eq!(r.url, "http://127.0.0.1:9/firecrawl/v2/search");
        assert!(
            r.headers
                .iter()
                .any(|(h, v)| h == "authorization" && v == "Bearer fc-k")
        );
    }

    #[test]
    fn firecrawl_responses_and_failures() {
        let f = parse(
            "firecrawl",
            200,
            &json!({ "success": true, "data": { "web": [{ "title": "F", "url": "w", "description": "d  e\n f", "position": 1 }] }, "creditsUsed": 2 }),
        )
        .unwrap();
        assert_eq!(f.results[0]["title"], "F");
        assert_eq!(f.results[0]["url"], "w");
        assert_eq!(f.results[0]["snippet"], "d e f");
        assert_eq!(f.credits, 2.0);
        assert_eq!(f.cost_dollars, None);
        assert!(
            parse("firecrawl", 200, &json!({ "success": true, "data": {} }))
                .unwrap_err()
                .contains("no results")
        );
        assert!(
            parse("firecrawl", 200, &json!({ "data": { "web": [] } }))
                .unwrap_err()
                .contains("no results")
        );
        assert!(
            parse("firecrawl", 429, &json!({}))
                .unwrap_err()
                .contains("rate limited")
        );
    }
}
