//! Firecrawl `POST /v2/scrape`: the page rendered to Markdown. A key is
//! required; at most [`MAX_IN_FLIGHT`] requests run at once (the plan's limit).

use std::cell::Cell;
use std::rc::Rc;

use serde_json::{Value, json};
use web_core::{FetcherResponse, status_error};

pub const NAME: &str = "firecrawl";
pub const DEFAULT_KEY_ENV: &str = "FIRECRAWL_API_KEY";
pub const MAX_IN_FLIGHT: u32 = 2;
/// Overall limits for one request.
pub const TIMEOUT_S: u64 = 30;
pub const MAX_BYTES: usize = 10 * 1024 * 1024;

/// A request to send: URL, headers (the key is in them: never log) and body.
pub struct Request {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Value,
}

fn base(config: &Value) -> &str {
    config["base_url"]
        .as_str()
        .unwrap_or("https://api.firecrawl.dev")
        .trim_end_matches('/')
}

pub fn request(config: &Value, url: &str, key: &str) -> Request {
    Request {
        url: format!("{}/v2/scrape", base(config)),
        headers: vec![
            ("content-type".to_owned(), "application/json".to_owned()),
            ("authorization".to_owned(), format!("Bearer {key}")),
        ],
        body: json!({ "url": url, "formats": ["markdown"] }),
    }
}

/// The answer for an HTTP `status` and JSON `body`.
pub fn parse(status: u16, body: &Value) -> Result<FetcherResponse, String> {
    if status != 200 {
        return Err(status_error(status, &body.to_string()));
    }
    let markdown = body["data"]["markdown"]
        .as_str()
        .filter(|m| !m.trim().is_empty())
        .ok_or("empty response: no markdown in the answer")?;
    Ok(FetcherResponse {
        markdown: markdown.to_owned(),
        title: body["data"]["metadata"]["title"]
            .as_str()
            .map(str::to_owned)
            .filter(|t| !t.trim().is_empty()),
        status: body["data"]["metadata"]["statusCode"]
            .as_u64()
            .and_then(|s| u16::try_from(s).ok())
            .or(Some(200)),
    })
}

/// Counts requests in flight.
#[derive(Default)]
pub struct Limiter(Cell<u32>);

/// A slot taken from a [`Limiter`]; released when dropped.
pub struct Permit(Rc<Limiter>);

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.0.set(self.0.0.get().saturating_sub(1));
    }
}

impl Limiter {
    /// A slot, or `None` when [`MAX_IN_FLIGHT`] are taken.
    pub fn acquire(this: &Rc<Self>) -> Option<Permit> {
        if this.0.get() >= MAX_IN_FLIGHT {
            return None;
        }
        this.0.set(this.0.get() + 1);
        Some(Permit(Rc::clone(this)))
    }
}

pub const AT_CAPACITY: &str = "rate limited: 2 Firecrawl requests already in flight (plan limit)";
pub const NO_KEY: &str = "no API key granted";

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn the_request_carries_the_key_and_the_url() {
        let r = request(&json!({}), "https://e.com/", "fc-k");
        assert_eq!(r.url, "https://api.firecrawl.dev/v2/scrape");
        assert_eq!(
            r.body,
            json!({ "url": "https://e.com/", "formats": ["markdown"] })
        );
        assert!(
            r.headers
                .iter()
                .any(|(h, v)| h == "authorization" && v == "Bearer fc-k")
        );
        let r = request(&json!({ "base_url": "http://127.0.0.1:9/fc/" }), "u", "k");
        assert_eq!(r.url, "http://127.0.0.1:9/fc/v2/scrape");
    }

    #[test]
    fn answers_and_failures() {
        let ok = parse(
            200,
            &json!({ "success": true, "data": { "markdown": "# A", "metadata": { "title": "A", "statusCode": 200 } } }),
        )
        .unwrap();
        assert_eq!(
            (ok.markdown.as_str(), ok.title.as_deref()),
            ("# A", Some("A"))
        );
        assert!(
            parse(200, &json!({ "data": {} }))
                .unwrap_err()
                .contains("empty response")
        );
        assert!(parse(429, &json!({})).unwrap_err().contains("rate limited"));
        assert!(
            parse(402, &json!({}))
                .unwrap_err()
                .contains("out of credits")
        );
        assert!(parse(500, &json!({})).unwrap_err().starts_with("HTTP 500"));
    }

    #[test]
    fn at_most_two_requests_run_at_once() {
        let l = Rc::new(Limiter::default());
        let a = Limiter::acquire(&l).unwrap();
        let _b = Limiter::acquire(&l).unwrap();
        assert!(Limiter::acquire(&l).is_none());
        drop(a);
        assert!(Limiter::acquire(&l).is_some());
    }
}
