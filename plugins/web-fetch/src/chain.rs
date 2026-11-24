//! The fetcher chain: try each [`Fetcher`] in order until one delivers.
//! Free of WASM: the plugin supplies real fetchers, tests supply mocks.

use std::time::Instant;

/// A converted page from one fetcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    pub final_url: String,
    pub title: Option<String>,
    pub markdown: String,
    pub status: Option<u16>,
    /// Bytes read from the network.
    pub bytes: u64,
}

/// What a fetcher returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fetched {
    Page(Page),
    /// The server sent the client to another host. Not a failure: the model
    /// decides whether to follow.
    Redirect {
        url: String,
        status: u16,
    },
}

/// Why a fetcher failed, which decides whether the next one is tried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailClass {
    /// robots.txt disallows the local fetch; a reader may still be allowed.
    Robots,
    /// HTTP 401/403/429: the site refuses this client.
    Blocked,
    /// HTTP 5xx.
    Server,
    /// A JavaScript app shell: almost no text without scripts.
    JsShell,
    Timeout,
    /// Connection, TLS, DNS or protocol trouble.
    Network,
    TooLarge,
    /// No key, no service: this fetcher cannot run.
    Unavailable,
    /// HTTP 404/410: the page is not there; no other fetcher will find it.
    NotFound,
    /// HTTP 4xx other than the above.
    Client,
    /// A content type nobody here converts (binaries, PDF).
    Unsupported,
    /// The request was refused before it left (policy, SSRF guard).
    Denied,
}

impl FailClass {
    /// The word used in events.
    pub fn name(self) -> &'static str {
        match self {
            Self::Robots => "robots",
            Self::Blocked => "blocked",
            Self::Server => "server_error",
            Self::JsShell => "js_shell",
            Self::Timeout => "timeout",
            Self::Network => "network",
            Self::TooLarge => "too_large",
            Self::Unavailable => "unavailable",
            Self::NotFound => "not_found",
            Self::Client => "client_error",
            Self::Unsupported => "unsupported",
            Self::Denied => "denied",
        }
    }

    /// Whether the next fetcher is worth trying.
    pub fn falls_through(self) -> bool {
        !matches!(
            self,
            Self::NotFound | Self::Client | Self::Unsupported | Self::Denied
        )
    }
}

/// A failed fetch: short text for the model, a class for the chain and events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchFail {
    pub class: FailClass,
    pub message: String,
    pub status: Option<u16>,
    pub bytes: u64,
}

impl FetchFail {
    pub fn new(class: FailClass, message: impl Into<String>) -> Self {
        Self {
            class,
            message: message.into(),
            status: None,
            bytes: 0,
        }
    }

    /// The failure for a non-success HTTP status.
    pub fn status(status: u16, bytes: u64) -> Self {
        let class = match status {
            401 | 403 | 429 => FailClass::Blocked,
            404 | 410 => FailClass::NotFound,
            400..=499 => FailClass::Client,
            500..=599 => FailClass::Server,
            _ => FailClass::Network,
        };
        let message = match status {
            403 | 401 => format!("HTTP {status}: the site refuses this client"),
            429 => "HTTP 429: rate limited".to_owned(),
            404 => "HTTP 404: not found".to_owned(),
            410 => "HTTP 410: gone".to_owned(),
            s => format!("HTTP {s}"),
        };
        Self {
            class,
            message,
            status: Some(status),
            bytes,
        }
    }
}

impl FetchFail {
    /// The failure for the error text of a `web-fetcher@1` provider
    /// (`rate limited (HTTP 429)`, `out of credits (HTTP 432)`,
    /// `no API key granted`, `HTTP 500: ...`, `timeout after 20s`, ...).
    pub fn from_service(error: &str) -> Self {
        let e = error.to_ascii_lowercase();
        let msg: String = error.chars().take(200).collect();
        if e.contains("no api key") || e.contains("credit") {
            return Self::new(FailClass::Unavailable, msg);
        }
        if let Some(status) = e
            .split_once("http ")
            .and_then(|(_, rest)| {
                let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
                digits.parse::<u16>().ok()
            })
            .filter(|s| (100..=599).contains(s))
        {
            return Self::status(status, 0);
        }
        if e.contains("rate limit") {
            return Self::status(429, 0);
        }
        if e.starts_with("timeout") {
            return Self::new(FailClass::Timeout, msg);
        }
        Self::new(FailClass::Network, msg)
    }
}

/// A `web-fetcher@1` answer as a page of `url`.
pub fn page_from_service(
    url: &str,
    answer: &web_core::FetcherResponse,
    bytes: u64,
) -> Result<Fetched, FetchFail> {
    if answer.markdown.trim().is_empty() {
        return Err(FetchFail::new(FailClass::Network, "empty response"));
    }
    Ok(Fetched::Page(Page {
        final_url: url.to_owned(),
        title: answer.title.clone().filter(|t| !t.trim().is_empty()),
        markdown: answer.markdown.clone(),
        status: answer.status.or(Some(200)),
        bytes,
    }))
}

/// One way of getting a page.
#[allow(async_fn_in_trait)]
pub trait Fetcher {
    /// `local`, `jina`, `firecrawl`: the name `fetchers` in the config uses.
    fn name(&self) -> &str;
    async fn fetch(&self, url: &str) -> Result<Fetched, FetchFail>;
}

/// What happened with one fetcher (becomes a `web.fetch.attempt` event).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attempt {
    pub fetcher: String,
    pub ok: bool,
    pub status: Option<u16>,
    pub error_class: Option<&'static str>,
    pub latency_ms: u64,
    pub bytes: u64,
}

/// A fetcher's answer, with the fetcher's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivered {
    pub method: String,
    pub fetched: Fetched,
}

/// Tries `fetchers` in order. A failure that [`FailClass::falls_through`]
/// moves on to the next; any other stops the chain with that failure. If
/// every fetcher fails, the error lists each in a line.
pub async fn run<F: Fetcher>(
    fetchers: &[F],
    url: &str,
) -> (Result<Delivered, String>, Vec<Attempt>) {
    let mut attempts = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    for f in fetchers {
        let started = Instant::now();
        let result = f.fetch(url).await;
        let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        match result {
            Ok(fetched) => {
                let (status, bytes) = match &fetched {
                    Fetched::Page(p) => (p.status, p.bytes),
                    Fetched::Redirect { status, .. } => (Some(*status), 0),
                };
                attempts.push(Attempt {
                    fetcher: f.name().to_owned(),
                    ok: true,
                    status,
                    error_class: None,
                    latency_ms,
                    bytes,
                });
                return (
                    Ok(Delivered {
                        method: f.name().to_owned(),
                        fetched,
                    }),
                    attempts,
                );
            }
            Err(fail) => {
                attempts.push(Attempt {
                    fetcher: f.name().to_owned(),
                    ok: false,
                    status: fail.status,
                    error_class: Some(fail.class.name()),
                    latency_ms,
                    bytes: fail.bytes,
                });
                if !fail.class.falls_through() {
                    let error = if failures.is_empty() {
                        fail.message
                    } else {
                        format!("{}; {}: {}", failures.join("; "), f.name(), fail.message)
                    };
                    return (Err(error), attempts);
                }
                failures.push(format!("{}: {}", f.name(), fail.message));
            }
        }
    }
    let error = if failures.is_empty() {
        "no fetchers configured".to_owned()
    } else {
        format!("could not fetch the page: {}", failures.join("; "))
    };
    (Err(error), attempts)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::task::{Context, Poll, Waker};

    use super::*;

    pub fn block_on<F: Future>(f: F) -> F::Output {
        let mut cx = Context::from_waker(Waker::noop());
        let mut f = std::pin::pin!(f);
        loop {
            if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
                return v;
            }
        }
    }

    pub struct Mock(pub &'static str, pub Result<Fetched, FetchFail>);

    impl Fetcher for Mock {
        fn name(&self) -> &str {
            self.0
        }
        async fn fetch(&self, _: &str) -> Result<Fetched, FetchFail> {
            self.1.clone()
        }
    }

    pub fn page(md: &str) -> Fetched {
        Fetched::Page(Page {
            final_url: "https://e.com/".into(),
            title: Some("T".into()),
            markdown: md.into(),
            status: Some(200),
            bytes: md.len() as u64,
        })
    }

    #[test]
    fn provider_errors_are_classified_for_the_chain() {
        let class = |e: &str| FetchFail::from_service(e).class;
        assert_eq!(class("no API key granted"), FailClass::Unavailable);
        assert_eq!(class("out of credits (HTTP 432)"), FailClass::Unavailable);
        assert_eq!(class("rate limited (HTTP 429)"), FailClass::Blocked);
        assert_eq!(class("HTTP 500: boom"), FailClass::Server);
        assert_eq!(class("HTTP 404: x"), FailClass::NotFound);
        assert_eq!(class("timeout after 20s"), FailClass::Timeout);
        assert_eq!(class("host not found"), FailClass::Network);
        assert_eq!(FetchFail::from_service("HTTP 503: x").status, Some(503));
        assert!(FetchFail::from_service(&"x".repeat(999)).message.len() <= 200);
        // Every class the chain can see falls through or stops as designed.
        assert!(FetchFail::from_service("HTTP 500").class.falls_through());
        assert!(!FetchFail::from_service("HTTP 404").class.falls_through());
    }

    #[test]
    fn service_answers_become_pages() {
        let ok = web_core::FetcherResponse {
            markdown: "# Hi".into(),
            title: Some("T".into()),
            status: None,
        };
        let Ok(Fetched::Page(p)) = page_from_service("https://e.com/x", &ok, 4) else {
            panic!("page")
        };
        assert_eq!(
            (p.final_url.as_str(), p.status, p.title.as_deref()),
            ("https://e.com/x", Some(200), Some("T"))
        );
        let empty = web_core::FetcherResponse {
            markdown: "  \n".into(),
            title: None,
            status: None,
        };
        assert_eq!(
            page_from_service("u", &empty, 0).unwrap_err().message,
            "empty response"
        );
    }

    #[test]
    fn a_js_shell_falls_back_to_the_next_fetcher() {
        let fetchers = [
            Mock(
                "local",
                Err(FetchFail::new(FailClass::JsShell, "needs JavaScript")),
            ),
            Mock("jina", Ok(page("# Rendered"))),
        ];
        let (r, attempts) = block_on(run(&fetchers, "https://e.com/"));
        let d = r.expect("delivered");
        assert_eq!(d.method, "jina");
        let names: Vec<_> = attempts
            .iter()
            .map(|a| (a.fetcher.as_str(), a.ok, a.error_class))
            .collect();
        assert_eq!(
            names,
            [("local", false, Some("js_shell")), ("jina", true, None)]
        );
        assert_eq!(attempts[1].bytes, 10);
    }

    #[test]
    fn blocks_rate_limits_and_server_errors_fall_through() {
        for status in [403, 429, 500, 503] {
            let fetchers = [
                Mock("local", Err(FetchFail::status(status, 7))),
                Mock("jina", Ok(page("ok"))),
            ];
            let (r, attempts) = block_on(run(&fetchers, "https://e.com/"));
            assert_eq!(r.expect("delivered").method, "jina", "{status}");
            assert_eq!(attempts[0].status, Some(status));
            assert_eq!(attempts[0].bytes, 7);
        }
    }

    #[test]
    fn robots_falls_through_but_a_missing_page_does_not() {
        let robots = [
            Mock(
                "local",
                Err(FetchFail::new(FailClass::Robots, "robots.txt disallows")),
            ),
            Mock("jina", Ok(page("ok"))),
        ];
        assert_eq!(block_on(run(&robots, "u")).0.expect("ok").method, "jina");
        let gone = [
            Mock("local", Err(FetchFail::status(404, 0))),
            Mock("jina", Ok(page("never"))),
        ];
        let (r, attempts) = block_on(run(&gone, "u"));
        assert_eq!(r.expect_err("terminal"), "HTTP 404: not found");
        assert_eq!(attempts.len(), 1);
        let binary = [
            Mock(
                "local",
                Err(FetchFail::new(
                    FailClass::Unsupported,
                    "unsupported content type image/png",
                )),
            ),
            Mock("jina", Ok(page("never"))),
        ];
        assert_eq!(
            block_on(run(&binary, "u")).0.expect_err("terminal"),
            "unsupported content type image/png"
        );
    }

    #[test]
    fn a_redirect_is_an_answer_not_a_failure() {
        let fetchers = [
            Mock(
                "local",
                Ok(Fetched::Redirect {
                    url: "https://other.org/".into(),
                    status: 301,
                }),
            ),
            Mock("jina", Ok(page("never"))),
        ];
        let (r, attempts) = block_on(run(&fetchers, "u"));
        assert!(matches!(
            r.expect("ok").fetched,
            Fetched::Redirect { status: 301, .. }
        ));
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].status, Some(301));
    }

    #[test]
    fn when_everything_fails_one_short_error_lists_each() {
        let fetchers = [
            Mock(
                "local",
                Err(FetchFail::new(FailClass::Robots, "robots.txt disallows")),
            ),
            Mock("jina", Err(FetchFail::status(500, 0))),
        ];
        let (r, attempts) = block_on(run(&fetchers, "u"));
        assert_eq!(
            r.expect_err("all failed"),
            "could not fetch the page: local: robots.txt disallows; jina: HTTP 500"
        );
        assert_eq!(attempts.len(), 2);
        let none: [Mock; 0] = [];
        assert_eq!(
            block_on(run(&none, "u")).0.expect_err("none"),
            "no fetchers configured"
        );
    }
}
