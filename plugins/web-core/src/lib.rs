//! Pure code shared by the web plugins (ADR 0028). Not a plugin: no manifest,
//! no WIT. Everything here is unit-tested on the host target.
//!
//! - [`SearchRequest`] / [`SearchResponse`]: the `web-search-provider@1`
//!   contract (`search`).
//! - [`FetcherRequest`] / [`FetcherResponse`]: the `web-fetcher@1` contract
//!   (`fetch`).
//! - [`filter_results`]: allow/deny domain matching.
//! - [`format_results`]: the compact text the model reads.
//! - [`ErrorClass`]: the short class word a failure is reported with.
//! - [`fetch`]: token estimate, truncation, URL policy and redirect rules for
//!   `web.fetch`.

mod fetch;

pub use fetch::*;

use serde::{Deserialize, Serialize};

/// The longest snippet a provider returns or the formatter prints.
pub const SNIPPET_MAX: usize = 300;
/// The most results one search returns.
pub const MAX_RESULTS: u64 = 10;
/// Results when the caller doesn't say.
pub const DEFAULT_RESULTS: u64 = 5;

/// One search hit. Provider plugins strip full page content: `snippet` is at
/// most [`SNIPPET_MAX`] characters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

/// `web-search-provider@1` `search` arguments.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchRequest {
    pub query: String,
    pub max_results: u64,
    #[serde(default)]
    pub allowed_domains: Vec<String>,
    #[serde(default)]
    pub blocked_domains: Vec<String>,
}

/// `web-search-provider@1` `search` answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchResponse {
    pub provider: String,
    pub results: Vec<SearchResult>,
    #[serde(default)]
    pub credits: f64,
    #[serde(default)]
    pub cost_dollars: Option<f64>,
}

/// `web-fetcher@1` `fetch` arguments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetcherRequest {
    pub url: String,
}

/// `web-fetcher@1` `fetch` answer. Failures are `Err(text)` with a class word
/// ([`status_error`]: `rate limited`, `out of credits`, `no API key granted`,
/// `HTTP <n>`, `timeout`, `empty response`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetcherResponse {
    pub markdown: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub status: Option<u16>,
}

/// Collapses whitespace and cuts to [`SNIPPET_MAX`] characters (with `…`).
pub fn snippet(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= SNIPPET_MAX {
        return flat;
    }
    let mut cut: String = flat.chars().take(SNIPPET_MAX - 1).collect();
    cut.push('…');
    cut
}

/// A title on one line.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The lowercase host of `url` (no scheme, userinfo, port or path).
pub fn host_of(url: &str) -> Option<String> {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?;
    let host = if let Some(v6) = host.strip_prefix('[') {
        v6.split(']').next()?
    } else {
        host.split(':').next()?
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

/// `host` is `domain` or a subdomain of it (`docs.rs` matches `foo.docs.rs`,
/// not `notdocs.rs`). `domain` may be given as a URL or with a leading `*.`.
pub fn domain_matches(host: &str, domain: &str) -> bool {
    let domain = host_of(domain.trim().trim_start_matches("*."))
        .unwrap_or_else(|| domain.trim().to_ascii_lowercase());
    !domain.is_empty()
        && (host == domain
            || host
                .strip_suffix(domain.as_str())
                .is_some_and(|p| p.ends_with('.')))
}

/// Whether a URL passes the filters: a blocked domain always loses; with a
/// non-empty allow list the host must match one entry.
pub fn url_allowed(url: &str, allowed: &[String], blocked: &[String]) -> bool {
    let Some(host) = host_of(url) else {
        return false;
    };
    if blocked.iter().any(|d| domain_matches(&host, d)) {
        return false;
    }
    allowed.is_empty() || allowed.iter().any(|d| domain_matches(&host, d))
}

/// Keeps the results the filters allow, in order.
pub fn filter_results(
    results: Vec<SearchResult>,
    allowed: &[String],
    blocked: &[String],
) -> Vec<SearchResult> {
    results
        .into_iter()
        .filter(|r| url_allowed(&r.url, allowed, blocked))
        .collect()
}

/// The text the model reads, one entry per result:
///
/// ```text
/// [1] <title>
///     <url>
///     <snippet>
/// ```
///
/// Snippets are cut to [`SNIPPET_MAX`] again here, so a provider that forgot
/// cannot flood the context.
pub fn format_results(results: &[SearchResult]) -> String {
    let mut out = String::new();
    for (i, r) in results.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let title = one_line(&r.title);
        let title = if title.is_empty() {
            "(untitled)"
        } else {
            &title
        };
        out.push_str(&format!("[{}] {}\n    {}", i + 1, title, r.url.trim()));
        let s = snippet(&r.snippet);
        if !s.is_empty() {
            out.push_str("\n    ");
            out.push_str(&s);
        }
        out.push('\n');
    }
    out
}

/// A provider failure, reduced to a short word the model can act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorClass {
    NoKey,
    RateLimited,
    OutOfCredits,
    Http,
    Other,
}

impl ErrorClass {
    /// The class of a provider's error text.
    pub fn of(error: &str) -> Self {
        let e = error.to_ascii_lowercase();
        if e.contains("no api key") {
            Self::NoKey
        } else if e.contains("rate limit") || e.contains("429") {
            Self::RateLimited
        } else if e.contains("out of credits") || e.contains("credit") {
            Self::OutOfCredits
        } else if e.contains("http ") {
            Self::Http
        } else {
            Self::Other
        }
    }

    /// The name used in events.
    pub fn name(self) -> &'static str {
        match self {
            Self::NoKey => "no_key",
            Self::RateLimited => "rate_limited",
            Self::OutOfCredits => "out_of_credits",
            Self::Http => "http",
            Self::Other => "other",
        }
    }
}

/// The error text for an HTTP status that is not success, shared by the
/// provider plugins: `rate limited`, `out of credits`, or `HTTP <n>: <body>`.
pub fn status_error(status: u16, body: &str) -> String {
    match status {
        429 => "rate limited (HTTP 429)".into(),
        402 | 432 | 433 => format!("out of credits (HTTP {status})"),
        s => format!("HTTP {s}: {}", body.chars().take(200).collect::<String>()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(title: &str, url: &str, snippet: &str) -> SearchResult {
        SearchResult {
            title: title.into(),
            url: url.into(),
            snippet: snippet.into(),
        }
    }

    #[test]
    fn formats_one_entry_per_result() {
        let text = format_results(&[
            r("Tabs", "https://docs.rs/t", "A widget."),
            r("Two", "https://b.example/", ""),
        ]);
        assert_eq!(
            text,
            "[1] Tabs\n    https://docs.rs/t\n    A widget.\n\n[2] Two\n    https://b.example/\n"
        );
    }

    #[test]
    fn per_result_size_is_limited() {
        let long = "word ".repeat(400);
        let text = format_results(&[r("T", "https://a.example/", &long)]);
        let snippet_line = text.lines().nth(2).unwrap().trim();
        assert_eq!(snippet_line.chars().count(), SNIPPET_MAX);
        assert!(snippet_line.ends_with('…'));
        assert_eq!(snippet("a  b\n c"), "a b c");
    }

    #[test]
    fn domain_filters() {
        let rs = vec![
            r("a", "https://docs.rs/x", ""),
            r("b", "https://foo.docs.rs/y", ""),
            r("c", "https://notdocs.rs/z", ""),
            r("d", "https://evil.example/", ""),
        ];
        let allowed = vec!["docs.rs".to_owned()];
        let got = filter_results(rs.clone(), &allowed, &[]);
        assert_eq!(
            got.iter().map(|r| r.title.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
        let blocked = vec!["https://evil.example/path".to_owned(), "*.docs.rs".into()];
        let got = filter_results(rs.clone(), &[], &blocked);
        assert_eq!(
            got.iter().map(|r| r.title.as_str()).collect::<Vec<_>>(),
            ["c"]
        );
        // Blocked beats allowed.
        let got = filter_results(rs, &allowed, &["foo.docs.rs".to_owned()]);
        assert_eq!(got.len(), 1);
    }

    #[test]
    fn hosts() {
        assert_eq!(
            host_of("https://User@Docs.RS:443/a?b").as_deref(),
            Some("docs.rs")
        );
        assert_eq!(host_of("https:///x"), None);
        assert!(!url_allowed("junk:///", &[], &[]));
    }

    #[test]
    fn error_classes() {
        assert_eq!(
            ErrorClass::of("rate limited (HTTP 429)"),
            ErrorClass::RateLimited
        );
        assert_eq!(
            ErrorClass::of("out of credits (HTTP 432)"),
            ErrorClass::OutOfCredits
        );
        assert_eq!(ErrorClass::of("no API key granted"), ErrorClass::NoKey);
        assert_eq!(ErrorClass::of("HTTP 500: x"), ErrorClass::Http);
        assert_eq!(ErrorClass::of("boom"), ErrorClass::Other);
        assert!(status_error(500, &"x".repeat(999)).len() < 220);
    }
}
