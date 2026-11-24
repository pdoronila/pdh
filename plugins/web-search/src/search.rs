//! `web.search` without WASM: input validation, the fallback loop over
//! [`SearchProvider`]s, domain filtering and output. The plugin glue in
//! `lib.rs` supplies the service-backed provider; tests supply mocks.

use std::time::Instant;

use serde_json::Value;
use web_core::{
    DEFAULT_RESULTS, ErrorClass, MAX_RESULTS, SearchRequest, SearchResponse, filter_results,
    format_results,
};

/// Tried in this order when the tool config has no `providers`.
pub const DEFAULT_ORDER: [&str; 3] = ["tavily", "exa", "firecrawl"];

/// One search backend.
#[allow(async_fn_in_trait)]
pub trait SearchProvider {
    /// The name `providers` in the config matches.
    fn name(&self) -> &str;
    /// Runs the search; the error is short text (`rate limited (HTTP 429)`).
    async fn search(&self, req: &SearchRequest) -> Result<SearchResponse, String>;
}

/// What happened with one provider (becomes a `web.search.attempt` event).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attempt {
    pub provider: String,
    pub ok: bool,
    /// [`ErrorClass::name`] of the failure.
    pub error_class: Option<&'static str>,
    pub latency_ms: u64,
}

/// Validates the tool input.
pub fn parse_input(input: &Value) -> Result<SearchRequest, String> {
    let query = input["query"]
        .as_str()
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .ok_or("web.search needs a non-empty `query`")?;
    let max_results = match &input["max_results"] {
        Value::Null => DEFAULT_RESULTS,
        v => v
            .as_u64()
            .filter(|n| (1..=MAX_RESULTS).contains(n))
            .ok_or_else(|| format!("`max_results` must be an integer from 1 to {MAX_RESULTS}"))?,
    };
    Ok(SearchRequest {
        query: query.to_owned(),
        max_results,
        allowed_domains: domains(input, "allowed_domains")?,
        blocked_domains: domains(input, "blocked_domains")?,
    })
}

fn domains(input: &Value, field: &str) -> Result<Vec<String>, String> {
    match &input[field] {
        Value::Null => Ok(Vec::new()),
        Value::Array(a) => a
            .iter()
            .map(|d| {
                d.as_str()
                    .map(str::trim)
                    .filter(|d| !d.is_empty())
                    .map(str::to_owned)
                    .ok_or_else(|| format!("`{field}` must be a list of domain names"))
            })
            .collect(),
        _ => Err(format!("`{field}` must be a list of domain names")),
    }
}

/// The provider order from the tool config.
pub fn order(config: &Value) -> Vec<String> {
    let named: Vec<String> = config["providers"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|p| p.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    if named.is_empty() {
        DEFAULT_ORDER.iter().map(|s| (*s).to_owned()).collect()
    } else {
        named
    }
}

/// Tries the providers in `order` until one answers. The error lists why
/// each one did not: `every search provider failed: tavily: rate limited;
/// exa: no API key granted`.
pub async fn run<P: SearchProvider>(
    providers: &[P],
    order: &[String],
    req: &SearchRequest,
) -> (Result<SearchResponse, String>, Vec<Attempt>) {
    let mut attempts = Vec::new();
    let mut failures = Vec::new();
    for name in order {
        let Some(p) = providers.iter().find(|p| p.name() == name) else {
            failures.push(format!("{name}: not mounted"));
            continue;
        };
        let started = Instant::now();
        let outcome = p.search(req).await;
        let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        match outcome {
            Ok(mut response) => {
                attempts.push(Attempt {
                    provider: name.clone(),
                    ok: true,
                    error_class: None,
                    latency_ms,
                });
                // Applied again here: a provider that ignores the filter
                // cannot leak a blocked result.
                response.results =
                    filter_results(response.results, &req.allowed_domains, &req.blocked_domains);
                response
                    .results
                    .truncate(usize::try_from(req.max_results).unwrap_or(usize::MAX));
                return (Ok(response), attempts);
            }
            Err(e) => {
                let class = ErrorClass::of(&e);
                attempts.push(Attempt {
                    provider: name.clone(),
                    ok: false,
                    error_class: Some(class.name()),
                    latency_ms,
                });
                failures.push(format!("{name}: {}", short(&e)));
            }
        }
    }
    let why = if failures.is_empty() {
        "none configured (add a slot with as = \"web-search-provider@1\")".to_owned()
    } else {
        failures.join("; ")
    };
    (
        Err(format!("every search provider failed: {why}")),
        attempts,
    )
}

/// An error without its HTTP detail suffix, one line, at most 120 chars.
fn short(e: &str) -> String {
    let line = e.lines().next().unwrap_or_default();
    let line = match ErrorClass::of(line) {
        ErrorClass::RateLimited => "rate limited",
        ErrorClass::OutOfCredits => "out of credits",
        _ => line,
    };
    line.chars().take(120).collect()
}

/// What the tool returns: the formatted results, or a line saying there were
/// none.
pub fn render(query: &str, found: &SearchResponse) -> String {
    if found.results.is_empty() {
        return format!("No results for \"{query}\" (via {}).", found.provider);
    }
    format_results(&found.results)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use serde_json::json;
    use web_core::SearchResult;

    use super::*;

    /// Runs a future that never waits (the mocks answer at once).
    fn block_on<F: Future>(f: F) -> F::Output {
        let mut cx = Context::from_waker(Waker::noop());
        match pin!(f).poll(&mut cx) {
            Poll::Ready(v) => v,
            Poll::Pending => panic!("future was not ready"),
        }
    }

    struct Mock {
        name: &'static str,
        answer: Result<Vec<&'static str>, &'static str>,
    }

    impl SearchProvider for Mock {
        fn name(&self) -> &str {
            self.name
        }
        async fn search(&self, _: &SearchRequest) -> Result<SearchResponse, String> {
            match &self.answer {
                Ok(urls) => Ok(SearchResponse {
                    provider: self.name.into(),
                    results: urls
                        .iter()
                        .map(|u| SearchResult {
                            title: format!("from {}", self.name),
                            url: (*u).into(),
                            snippet: "s".into(),
                        })
                        .collect(),
                    credits: 1.0,
                    cost_dollars: None,
                }),
                Err(e) => Err((*e).into()),
            }
        }
    }

    fn req() -> SearchRequest {
        parse_input(&json!({ "query": "q" })).unwrap()
    }

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn input_validation() {
        let r = parse_input(&json!({ "query": " rust ", "allowed_domains": ["docs.rs"] })).unwrap();
        assert_eq!((r.query.as_str(), r.max_results), ("rust", 5));
        assert_eq!(r.allowed_domains, ["docs.rs"]);
        assert!(
            parse_input(&json!({ "query": "  " }))
                .unwrap_err()
                .contains("query")
        );
        assert!(parse_input(&json!({})).is_err());
        for bad in [json!(0), json!(11), json!("5"), json!(2.5)] {
            let e = parse_input(&json!({ "query": "q", "max_results": bad })).unwrap_err();
            assert!(e.contains("max_results"), "{e}");
        }
        assert!(parse_input(&json!({ "query": "q", "blocked_domains": "x.com" })).is_err());
        assert!(parse_input(&json!({ "query": "q", "blocked_domains": [3] })).is_err());
        assert_eq!(
            parse_input(&json!({ "query": "q", "max_results": 10 }))
                .unwrap()
                .max_results,
            10
        );
    }

    #[test]
    fn falls_back_in_configured_order() {
        let providers = [
            Mock {
                name: "exa",
                answer: Ok(vec!["https://e.example/1"]),
            },
            Mock {
                name: "tavily",
                answer: Err("rate limited (HTTP 429)"),
            },
        ];
        let (res, attempts) = block_on(run(&providers, &names(&["tavily", "exa"]), &req()));
        let found = res.unwrap();
        assert_eq!(found.provider, "exa");
        assert_eq!(
            attempts
                .iter()
                .map(|a| (a.provider.as_str(), a.ok, a.error_class))
                .collect::<Vec<_>>(),
            [("tavily", false, Some("rate_limited")), ("exa", true, None)]
        );
    }

    #[test]
    fn the_first_answer_wins() {
        let providers = [
            Mock {
                name: "tavily",
                answer: Ok(vec!["https://t.example/"]),
            },
            Mock {
                name: "exa",
                answer: Err("never called"),
            },
        ];
        let (res, attempts) = block_on(run(&providers, &names(&["tavily", "exa"]), &req()));
        assert_eq!(res.unwrap().provider, "tavily");
        assert_eq!(attempts.len(), 1);
    }

    #[test]
    fn all_failing_gives_one_actionable_error() {
        let providers = [
            Mock {
                name: "tavily",
                answer: Err("rate limited (HTTP 429)"),
            },
            Mock {
                name: "exa",
                answer: Err("no API key granted"),
            },
        ];
        let (res, attempts) = block_on(run(
            &providers,
            &names(&["tavily", "exa", "firecrawl"]),
            &req(),
        ));
        assert_eq!(
            res.unwrap_err(),
            "every search provider failed: tavily: rate limited; exa: no API key granted; firecrawl: not mounted"
        );
        assert_eq!(attempts.len(), 2);
        let (res, _) = block_on(run::<Mock>(&[], &names(&["tavily"]), &req()));
        assert!(res.unwrap_err().contains("not mounted"));
        let (res, _) = block_on(run::<Mock>(&[], &[], &req()));
        assert!(res.unwrap_err().contains("none configured"));
    }

    #[test]
    fn domain_filter_applies_after_the_provider() {
        let providers = [Mock {
            name: "tavily",
            answer: Ok(vec![
                "https://bad.example/a",
                "https://docs.rs/b",
                "https://foo.docs.rs/c",
            ]),
        }];
        let mut r = req();
        r.blocked_domains = vec!["bad.example".into()];
        let (res, _) = block_on(run(&providers, &names(&["tavily"]), &r));
        let urls: Vec<_> = res.unwrap().results.into_iter().map(|r| r.url).collect();
        assert_eq!(urls, ["https://docs.rs/b", "https://foo.docs.rs/c"]);
        r.blocked_domains.clear();
        r.allowed_domains = vec!["foo.docs.rs".into()];
        let (res, _) = block_on(run(&providers, &names(&["tavily"]), &r));
        assert_eq!(res.unwrap().results.len(), 1);
    }

    #[test]
    fn results_are_cut_to_max_results() {
        let providers = [Mock {
            name: "tavily",
            answer: Ok(vec![
                "https://a.example/",
                "https://b.example/",
                "https://c.example/",
            ]),
        }];
        let mut r = req();
        r.max_results = 2;
        let (res, _) = block_on(run(&providers, &names(&["tavily"]), &r));
        assert_eq!(res.unwrap().results.len(), 2);
    }

    #[test]
    fn order_defaults_and_overrides() {
        assert_eq!(order(&json!({})), ["tavily", "exa", "firecrawl"]);
        assert_eq!(order(&json!({ "providers": ["exa"] })), ["exa"]);
        assert_eq!(order(&json!({ "providers": [] })).len(), 3);
    }

    #[test]
    fn render_is_plain_text() {
        let found = SearchResponse {
            provider: "exa".into(),
            results: vec![SearchResult {
                title: "T".into(),
                url: "https://a.example/".into(),
                snippet: "x".into(),
            }],
            credits: 1.0,
            cost_dollars: None,
        };
        assert_eq!(
            render("q", &found),
            "[1] T\n    https://a.example/\n    x\n"
        );
        let none = SearchResponse {
            results: vec![],
            ..found
        };
        assert_eq!(render("q", &none), "No results for \"q\" (via exa).");
    }
}
