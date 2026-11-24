//! `web.fetch` end to end, without WASM: settings, cache, fetcher chain,
//! truncation and the answer's metadata header. The plugin glue supplies the
//! fetchers and emits the events this returns.

use std::cell::RefCell;

use serde_json::Value;
use web_core::{
    UrlPolicy, check_url, effective_max_tokens, estimate_tokens, redact_url, redirect_message,
    slice_tokens, truncate,
};

use crate::cache::{Cache, CachedPage, Clock};
use crate::chain::{self, Attempt, Fetched, Fetcher};
use crate::extract::{self, ExtractSettings, Extractor};

pub const DEFAULT_WINDOW: u64 = 32_000;
pub const MAX_RAW_TOKENS: u64 = 50_000;
pub const TIMEOUT_S: u64 = 20;
pub const MAX_BYTES: usize = 10 * 1024 * 1024;
/// A browser-like User-Agent (some sites refuse anything else) that still
/// names this client, which is what robots.txt rules are matched against.
pub const USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36 PDH-fetch/0.1";
/// Tried in this order when the config has no `fetchers`.
pub const DEFAULT_FETCHERS: [&str; 3] = ["local", "jina", "firecrawl"];

/// The plugin's config, with defaults.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub fetchers: Vec<String>,
    pub policy: UrlPolicy,
    pub default_window: u64,
    pub max_raw_tokens: u64,
    pub user_agent: String,
    pub timeout_s: u64,
    pub max_bytes: usize,
    pub extractor: ExtractSettings,
}

impl Settings {
    pub fn from_config(config: &Value) -> Self {
        let list = |key: &str| -> Option<Vec<String>> {
            config[key].as_array().map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
        };
        let num =
            |key: &str, default: u64| config[key].as_u64().filter(|n| *n > 0).unwrap_or(default);
        Self {
            fetchers: list("fetchers")
                .unwrap_or_else(|| DEFAULT_FETCHERS.iter().map(|s| (*s).to_owned()).collect()),
            policy: UrlPolicy {
                allowed_domains: list("allowed_domains").unwrap_or_default(),
                blocked_domains: list("blocked_domains").unwrap_or_default(),
                reject_local: !config["allow_local"].as_bool().unwrap_or(false),
            },
            default_window: num("default_window", DEFAULT_WINDOW),
            max_raw_tokens: num("max_raw_tokens", MAX_RAW_TOKENS),
            user_agent: config["user_agent"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(USER_AGENT)
                .to_owned(),
            timeout_s: num("timeout_s", TIMEOUT_S),
            max_bytes: usize::try_from(num("max_bytes", MAX_BYTES as u64)).unwrap_or(MAX_BYTES),
            extractor: ExtractSettings::from_config(config),
        }
    }
}

/// A validated tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub url: String,
    pub prompt: Option<String>,
    pub max_tokens: Option<u64>,
}

pub fn parse_input(input: &Value, settings: &Settings) -> Result<Request, String> {
    let url = input["url"]
        .as_str()
        .ok_or("web.fetch needs `url`")?
        .to_owned();
    let url = check_url(&url, &settings.policy)?;
    let prompt = match &input["prompt"] {
        Value::Null => None,
        Value::String(p) if p.trim().is_empty() => None,
        Value::String(p) => Some(p.trim().to_owned()),
        _ => return Err("`prompt` must be a string".into()),
    };
    let max_tokens = match &input["max_tokens"] {
        Value::Null => None,
        v => Some(
            v.as_u64()
                .filter(|n| *n > 0)
                .ok_or("`max_tokens` must be a positive integer")?,
        ),
    };
    Ok(Request {
        url,
        prompt,
        max_tokens,
    })
}

/// A validated `web.fetch_range` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangeRequest {
    pub url: String,
    pub offset: u64,
    pub max_tokens: Option<u64>,
}

/// The least a range read returns, so every read moves forward.
pub const MIN_RANGE_TOKENS: u64 = 16;

pub fn parse_range_input(input: &Value, settings: &Settings) -> Result<RangeRequest, String> {
    let url = input["url"]
        .as_str()
        .ok_or("web.fetch_range needs `url`")?
        .to_owned();
    let url = check_url(&url, &settings.policy)?;
    let offset = input["offset"]
        .as_u64()
        .ok_or("web.fetch_range needs `offset`: a non-negative integer token offset")?;
    let max_tokens = match &input["max_tokens"] {
        Value::Null => None,
        v => Some(
            v.as_u64()
                .filter(|n| *n > 0)
                .ok_or("`max_tokens` must be a positive integer")?,
        ),
    };
    Ok(RangeRequest {
        url,
        offset,
        max_tokens,
    })
}

/// Events a call produces, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Attempt(Attempt),
    Done {
        method: String,
        mode: &'static str,
        cache_hit: bool,
        tokens: u64,
        truncated: bool,
        /// Extract mode: the parts of the page sent to the extractor.
        chunks: Option<u64>,
        /// Extract mode: the model that answered (`provider/model`).
        extractor: Option<String>,
    },
    /// An extraction's model use (no page text).
    Extract {
        model: Option<String>,
        calls: u64,
        in_tokens: u64,
        out_tokens: u64,
    },
}

/// The answer's metadata header, then the content.
pub struct Meta<'a> {
    pub url: &'a str,
    pub final_url: &'a str,
    pub title: Option<&'a str>,
    pub method: &'a str,
    pub tokens: u64,
    pub truncated: bool,
    pub omitted: Option<(u64, u64)>,
    pub cache_hit: bool,
}

pub fn render(meta: &Meta<'_>, content: &str) -> String {
    let mut out = format!("url: {}\n", redact_url(meta.url));
    out.push_str(&format!("final_url: {}\n", redact_url(meta.final_url)));
    if let Some(t) = meta.title.filter(|t| !t.is_empty()) {
        out.push_str(&format!(
            "title: {}\n",
            t.split_whitespace().collect::<Vec<_>>().join(" ")
        ));
    }
    out.push_str(&format!("method: {}\nmode: raw\n", meta.method));
    out.push_str(&format!("tokens: {}\n", meta.tokens));
    out.push_str(&format!("truncated: {}\n", meta.truncated));
    if let Some((from, to)) = meta.omitted {
        out.push_str(&format!("omitted: tokens {from}..{to}\n"));
    }
    if meta.cache_hit {
        out.push_str("cache: hit\n");
    }
    out.push_str("---\n");
    out.push_str(content);
    out
}

/// A page ready to use, or the answer to give instead (a redirect).
enum Got {
    Page {
        page: CachedPage,
        method: String,
        hit: bool,
    },
    Answer(String),
}

/// The cache, then the chain; pushes the attempt events. Shared by raw and
/// extract mode, so both read (and fill) the same cache. The cache is
/// borrowed only between awaits, so calls running side by side share it.
async fn get_page<F: Fetcher, C: Clock>(
    url: &str,
    fetchers: &[F],
    cache: &RefCell<Cache<C>>,
    events: &mut Vec<Event>,
) -> Result<Got, String> {
    let cached = cache.borrow_mut().get(url);
    if let Some(page) = cached {
        let method = page.method.clone();
        return Ok(Got::Page {
            page,
            method,
            hit: true,
        });
    }
    let (result, attempts) = chain::run(fetchers, url).await;
    events.extend(attempts.into_iter().map(Event::Attempt));
    let delivered = result?;
    match delivered.fetched {
        Fetched::Redirect { url: to, .. } => {
            events.push(Event::Done {
                method: delivered.method,
                mode: "redirect",
                cache_hit: false,
                tokens: 0,
                truncated: false,
                chunks: None,
                extractor: None,
            });
            Ok(Got::Answer(redirect_message(&to)))
        }
        Fetched::Page(p) => {
            let page = CachedPage {
                final_url: p.final_url,
                title: p.title,
                method: delivered.method.clone(),
                markdown: p.markdown,
            };
            let mut store = cache.borrow_mut();
            store.put(url, page.clone());
            if page.final_url != url {
                store.put(&page.final_url, page.clone());
            }
            Ok(Got::Page {
                page,
                method: delivered.method,
                hit: false,
            })
        }
    }
}

/// Runs one raw `web.fetch`: cache, then the chain. `window` is the model's
/// context window, if known (used only when the call has no `max_tokens`).
pub async fn run<F: Fetcher, C: Clock>(
    req: &Request,
    settings: &Settings,
    window: Option<u64>,
    fetchers: &[F],
    cache: &RefCell<Cache<C>>,
) -> (Result<String, String>, Vec<Event>) {
    let mut events = Vec::new();
    let max = effective_max_tokens(
        req.max_tokens,
        window,
        settings.default_window,
        settings.max_raw_tokens,
    );
    let (page, method, hit) = match get_page(&req.url, fetchers, cache, &mut events).await {
        Ok(Got::Page { page, method, hit }) => (page, method, hit),
        Ok(Got::Answer(text)) => return (Ok(text), events),
        Err(e) => return (Err(e), events),
    };
    let cut = truncate(&page.markdown, max);
    let tokens = estimate_tokens(&page.markdown);
    events.push(Event::Done {
        method: method.clone(),
        mode: "raw",
        cache_hit: hit,
        tokens,
        truncated: cut.truncated,
        chunks: None,
        extractor: None,
    });
    let text = render(
        &Meta {
            url: &req.url,
            final_url: &page.final_url,
            title: page.title.as_deref(),
            method: &method,
            tokens,
            truncated: cut.truncated,
            omitted: cut.omitted,
            cache_hit: hit,
        },
        &cut.text,
    );
    (Ok(text), events)
}

/// Runs one `web.fetch_range {url, offset, max_tokens?}`: a slice of the
/// page from the cache (no request), or, when the entry expired or was never
/// made, through the chain again (`cache: miss`). Offsets are token offsets
/// into the full Markdown, as the omission marker of `web.fetch` reports.
pub async fn run_range<F: Fetcher, C: Clock>(
    req: &RangeRequest,
    settings: &Settings,
    window: Option<u64>,
    fetchers: &[F],
    cache: &RefCell<Cache<C>>,
) -> (Result<String, String>, Vec<Event>) {
    let mut events = Vec::new();
    let max = effective_max_tokens(
        req.max_tokens,
        window,
        settings.default_window,
        settings.max_raw_tokens,
    )
    .max(MIN_RANGE_TOKENS);
    let (page, method, hit) = match get_page(&req.url, fetchers, cache, &mut events).await {
        Ok(Got::Page { page, method, hit }) => (page, method, hit),
        Ok(Got::Answer(text)) => return (Ok(text), events),
        Err(e) => return (Err(e), events),
    };
    let tokens = estimate_tokens(&page.markdown);
    let (slice, next) = slice_tokens(&page.markdown, req.offset, max);
    let done = |truncated| Event::Done {
        method: method.clone(),
        mode: "range",
        cache_hit: hit,
        tokens,
        truncated,
        chunks: None,
        extractor: None,
    };
    if slice.is_empty() {
        events.push(done(false));
        return (
            Err(format!(
                "offset {} is past the end of the page ({tokens} tokens); read from an offset below {tokens}",
                req.offset
            )),
            events,
        );
    }
    events.push(done(next.is_some()));
    let mut text = format!("url: {}\n", redact_url(&req.url));
    text.push_str(&format!("final_url: {}\n", redact_url(&page.final_url)));
    if let Some(t) = page.title.as_deref().filter(|t| !t.is_empty()) {
        text.push_str(&format!(
            "title: {}\n",
            t.split_whitespace().collect::<Vec<_>>().join(" ")
        ));
    }
    text.push_str(&format!(
        "method: {method}\nmode: range\ntokens: {tokens}\noffset: {}\n",
        req.offset
    ));
    match next {
        Some(n) => text.push_str(&format!("next: {n}\n")),
        None => text.push_str("next: end\n"),
    }
    text.push_str(if hit {
        "cache: hit\n"
    } else {
        "cache: miss (the page was fetched again)\n"
    });
    text.push_str("---\n");
    text.push_str(&slice);
    (Ok(text), events)
}

/// Runs one extract-mode `web.fetch {url, prompt}`: the same fetch and
/// cache, then the page goes to the extractor and only its answer comes
/// back. `window` is the extractor's context window in tokens.
pub async fn run_extract<F: Fetcher, C: Clock, E: Extractor>(
    req: &Request,
    prompt: &str,
    settings: &Settings,
    window: u64,
    fetchers: &[F],
    cache: &RefCell<Cache<C>>,
    extractor: &E,
) -> (Result<String, String>, Vec<Event>) {
    let mut events = Vec::new();
    let (page, method, hit) = match get_page(&req.url, fetchers, cache, &mut events).await {
        Ok(Got::Page { page, method, hit }) => (page, method, hit),
        Ok(Got::Answer(text)) => return (Ok(text), events),
        Err(e) => return (Err(e), events),
    };
    let tokens = estimate_tokens(&page.markdown);
    let out = match extract::run(
        &page.markdown,
        prompt,
        &settings.extractor,
        window,
        extractor,
    )
    .await
    {
        Ok(o) => o,
        Err(e) => return (Err(e), events),
    };
    events.push(Event::Extract {
        model: out.extractor.clone(),
        calls: out.calls,
        in_tokens: out.input_tokens,
        out_tokens: out.output_tokens,
    });
    events.push(Event::Done {
        method: method.clone(),
        mode: "extract",
        cache_hit: hit,
        tokens,
        truncated: false,
        chunks: Some(out.chunks_total),
        extractor: out.extractor.clone(),
    });
    let mut text = format!("url: {}\n", redact_url(&req.url));
    text.push_str(&format!("final_url: {}\n", redact_url(&page.final_url)));
    if let Some(t) = page.title.as_deref().filter(|t| !t.is_empty()) {
        text.push_str(&format!(
            "title: {}\n",
            t.split_whitespace().collect::<Vec<_>>().join(" ")
        ));
    }
    text.push_str(&format!(
        "method: {method}\nmode: extract\ntokens: {tokens}\n"
    ));
    if out.chunks_read < out.chunks_total {
        text.push_str(&format!(
            "chunks: {}/{}\n",
            out.chunks_read, out.chunks_total
        ));
    } else {
        text.push_str(&format!("chunks: {}\n", out.chunks_total));
    }
    text.push_str(&format!(
        "extractor: {}\n",
        out.extractor.as_deref().unwrap_or("model")
    ));
    if hit {
        text.push_str("cache: hit\n");
    }
    text.push_str("---\n");
    text.push_str(&out.text);
    (Ok(text), events)
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::time::Duration;

    use serde_json::json;

    use super::*;
    use crate::chain::tests::{Mock, block_on, page};
    use crate::chain::{FailClass, FetchFail};

    #[derive(Clone, Default)]
    struct Fake(Rc<Cell<u64>>);
    impl Clock for Fake {
        fn now_ms(&self) -> u64 {
            self.0.get()
        }
    }

    fn cache(clock: &Fake) -> RefCell<Cache<Fake>> {
        RefCell::new(Cache::new(clock.clone(), crate::cache::TTL, 8, 1 << 20))
    }

    fn settings() -> Settings {
        Settings::from_config(&json!({}))
    }

    fn req(url: &str) -> Request {
        Request {
            url: url.into(),
            prompt: None,
            max_tokens: None,
        }
    }

    #[test]
    fn config_defaults_and_overrides() {
        let s = settings();
        assert_eq!(s.fetchers, ["local", "jina", "firecrawl"]);
        assert_eq!(
            (s.default_window, s.max_raw_tokens, s.timeout_s, s.max_bytes),
            (32_000, 50_000, 20, 10 << 20)
        );
        assert!(s.policy.reject_local && s.user_agent.contains("PDH-fetch"));
        let s = Settings::from_config(&json!({
            "fetchers": ["local"], "allowed_domains": ["docs.rs"], "blocked_domains": ["x.com"],
            "default_window": 8000, "max_raw_tokens": 4000, "user_agent": "Bot/1",
            "timeout_s": 5, "max_bytes": 1000, "allow_local": true }));
        assert_eq!(s.fetchers, ["local"]);
        assert_eq!(s.policy.allowed_domains, ["docs.rs"]);
        assert!(!s.policy.reject_local);
        assert_eq!(
            (s.default_window, s.max_raw_tokens, s.max_bytes),
            (8000, 4000, 1000)
        );
    }

    #[test]
    fn input_is_validated() {
        let s = settings();
        let ok = parse_input(
            &json!({ "url": "https://docs.rs/x", "max_tokens": 100 }),
            &s,
        )
        .expect("ok");
        assert_eq!(
            (ok.url.as_str(), ok.max_tokens, ok.prompt),
            ("https://docs.rs/x", Some(100), None)
        );
        assert!(parse_input(&json!({}), &s).unwrap_err().contains("`url`"));
        assert!(parse_input(&json!({ "url": "ftp://x/y" }), &s).is_err());
        assert!(
            parse_input(&json!({ "url": "http://127.0.0.1/" }), &s)
                .unwrap_err()
                .starts_with("blocked: ")
        );
        assert!(parse_input(&json!({ "url": "https://a.org", "max_tokens": 0 }), &s).is_err());
        assert!(parse_input(&json!({ "url": "https://a.org", "prompt": 3 }), &s).is_err());
        let p =
            parse_input(&json!({ "url": "https://a.org", "prompt": " why? " }), &s).expect("ok");
        assert_eq!(p.prompt.as_deref(), Some("why?"));
    }

    fn ask(
        r: &Request,
        window: u64,
        fetchers: &[Mock],
        c: &RefCell<Cache<Fake>>,
        ex: &crate::extract::tests::Mock,
    ) -> (Result<String, String>, Vec<Event>) {
        block_on(run_extract(
            r,
            "what?",
            &settings(),
            window,
            fetchers,
            c,
            ex,
        ))
    }

    #[test]
    fn extract_mode_answers_with_a_header_and_no_page() {
        let clock = Fake::default();
        let c = cache(&clock);
        let fetchers = [Mock("local", Ok(page("# Hello\n\nthe secret is 7")))];
        let ex = crate::extract::tests::Mock::saying("7");
        let mut r = req("https://e.com/p");
        r.prompt = Some("what?".into());
        let (res, events) = ask(&r, 8000, &fetchers, &c, &ex);
        assert_eq!(
            res.expect("ok"),
            "url: https://e.com/p\nfinal_url: https://e.com/\ntitle: T\nmethod: local\nmode: extract\ntokens: 7\nchunks: 1\nextractor: local/qwen\n---\n7"
        );
        assert!(matches!(&events[0], Event::Attempt(a) if a.ok));
        assert!(matches!(
            &events[1],
            Event::Extract {
                calls: 1,
                in_tokens: 10,
                out_tokens: 2,
                ..
            }
        ));
        assert_eq!(
            events[2],
            Event::Done {
                method: "local".into(),
                mode: "extract",
                cache_hit: false,
                tokens: 7,
                truncated: false,
                chunks: Some(1),
                extractor: Some("local/qwen".into()),
            }
        );
        // The raw mode shares the cache: it is a hit now, without a fetch.
        let (raw, ev) = block_on(run(&r, &settings(), None, &fetchers, &c));
        assert!(raw.expect("raw").contains("cache: hit"));
        assert_eq!(ev.len(), 1);
        // And extraction after raw is a hit too.
        let (res, ev) = ask(&r, 8000, &fetchers, &c, &ex);
        assert!(res.expect("ok").contains("cache: hit\n---\n"));
        assert!(matches!(
            &ev[1],
            Event::Done {
                cache_hit: true,
                ..
            }
        ));
    }

    #[test]
    fn extract_mode_reports_not_found_and_extractor_failures() {
        let clock = Fake::default();
        let fetchers = [Mock("local", Ok(page("nothing useful")))];
        let r = req("https://e.com/p");
        let ex = crate::extract::tests::Mock::saying("NOT FOUND ON PAGE");
        let (res, _) = ask(&r, 8000, &fetchers, &cache(&clock), &ex);
        assert!(res.expect("ok").ends_with("---\nNOT FOUND ON PAGE"));
        let ex = crate::extract::tests::Mock::new(|_, _| Err("no local provider".into()));
        let (res, events) = ask(&r, 8000, &fetchers, &cache(&clock), &ex);
        let err = res.expect_err("fails");
        assert!(
            err.starts_with("extractor model unavailable: no local provider;"),
            "{err}"
        );
        assert!(err.contains("without prompt"));
        assert!(!events.iter().any(|e| matches!(e, Event::Done { .. })));
    }

    #[test]
    fn extract_mode_on_a_redirect_answers_the_redirect() {
        let clock = Fake::default();
        let fetchers = [Mock(
            "local",
            Ok(Fetched::Redirect {
                url: "https://other.org/".into(),
                status: 301,
            }),
        )];
        let ex = crate::extract::tests::Mock::saying("unused");
        let (res, _) = ask(&req("https://e.com/"), 8000, &fetchers, &cache(&clock), &ex);
        assert!(
            res.expect("ok")
                .starts_with("Redirected to https://other.org/")
        );
        assert!(ex.seen.borrow().is_empty());
    }

    #[test]
    fn output_has_a_header_then_the_content() {
        let clock = Fake::default();
        let c = cache(&clock);
        let fetchers = [Mock("local", Ok(page("# Hello\n\nworld")))];
        let (res, events) = block_on(run(
            &req("https://user:pw@e.com/p?token=abc"),
            &settings(),
            None,
            &fetchers,
            &c,
        ));
        assert_eq!(
            res.expect("ok"),
            "url: https://e.com/p?token=…\nfinal_url: https://e.com/\ntitle: T\nmethod: local\nmode: raw\ntokens: 4\ntruncated: false\n---\n# Hello\n\nworld"
        );
        assert_eq!(events.len(), 2);
        assert!(matches!(&events[0], Event::Attempt(a) if a.ok && a.fetcher == "local"));
        assert_eq!(
            events[1],
            Event::Done {
                method: "local".into(),
                mode: "raw",
                cache_hit: false,
                tokens: 4,
                truncated: false,
                chunks: None,
                extractor: None,
            }
        );
    }

    #[test]
    fn long_pages_are_truncated_to_the_budget() {
        let clock = Fake::default();
        let c = cache(&clock);
        let long: String = (0..2000)
            .map(|i| format!("line {i:04} of the page text\n"))
            .collect();
        let fetchers = [Mock("local", Ok(page(&long)))];
        let mut r = req("https://e.com/long");
        r.max_tokens = Some(300);
        let (res, events) = block_on(run(&r, &settings(), None, &fetchers, &c));
        let text = res.expect("ok");
        assert!(text.contains("truncated: true\nomitted: tokens "), "{text}");
        assert!(text.contains("tokens omitted. Call web.fetch_range(url, offset) to read more.]"));
        assert!(text.contains("line 0000") && text.contains("line 1999"));
        let total = estimate_tokens(&long);
        assert!(text.contains(&format!("tokens: {total}\n")));
        assert!(
            matches!(events.last(), Some(Event::Done { truncated: true, tokens, .. }) if *tokens == total)
        );
    }

    #[test]
    fn the_default_budget_follows_the_window() {
        let clock = Fake::default();
        let long = "word ".repeat(40_000); // ~57k tokens
        let fetchers = [Mock("local", Ok(page(&long)))];
        let get = |window: Option<u64>| {
            let c = cache(&clock);
            let (res, _) = block_on(run(
                &req("https://e.com/w"),
                &settings(),
                window,
                &fetchers,
                &c,
            ));
            let text = res.expect("ok");
            estimate_tokens(text.split_once("---\n").expect("header").1)
        };
        // 25% of an 8k window is 2k tokens; the default window (32k) gives 8k.
        assert!(get(Some(8_000)) <= 2_100);
        let default = get(None);
        assert!((7_900..=8_100).contains(&default), "{default}");
        // A huge window is capped by max_raw_tokens (50k).
        assert!(get(Some(1_000_000)) <= 50_100);
    }

    #[test]
    fn a_second_fetch_is_served_from_the_cache_until_it_expires() {
        let clock = Fake::default();
        let c = cache(&clock);
        struct Counting(RefCell<u32>);
        impl Fetcher for Counting {
            fn name(&self) -> &str {
                "local"
            }
            async fn fetch(&self, _: &str) -> Result<Fetched, FetchFail> {
                *self.0.borrow_mut() += 1;
                Ok(page("cached text"))
            }
        }
        let f = [Counting(RefCell::new(0))];
        let r = req("https://e.com/");
        let (a, ev_a) = block_on(run(&r, &settings(), None, &f, &c));
        let (b, ev_b) = block_on(run(&r, &settings(), None, &f, &c));
        assert_eq!(*f[0].0.borrow(), 1);
        assert!(!a.expect("a").contains("cache: hit"));
        assert!(b.expect("b").contains("cache: hit\n---\ncached text"));
        assert!(matches!(
            ev_a.last(),
            Some(Event::Done {
                cache_hit: false,
                ..
            })
        ));
        assert_eq!(ev_b.len(), 1, "a hit makes no attempt events");
        assert!(matches!(
            ev_b[0],
            Event::Done {
                cache_hit: true,
                ..
            }
        ));
        // The same page is also found under its final URL.
        assert!(c.borrow_mut().get("https://e.com/").is_some());
        clock.0.set(Duration::from_secs(16 * 60).as_millis() as u64);
        let (again, _) = block_on(run(&r, &settings(), None, &f, &c));
        assert!(again.is_ok());
        assert_eq!(*f[0].0.borrow(), 2);
    }

    struct Counting(RefCell<u32>, String);
    impl Fetcher for Counting {
        fn name(&self) -> &str {
            "local"
        }
        async fn fetch(&self, _: &str) -> Result<Fetched, FetchFail> {
            *self.0.borrow_mut() += 1;
            Ok(page(&self.1))
        }
    }

    fn long_page() -> String {
        (0..2000)
            .map(|i| format!("line {i:04} of the page text\n"))
            .collect()
    }

    fn range(url: &str, offset: u64, max_tokens: Option<u64>) -> RangeRequest {
        RangeRequest {
            url: url.into(),
            offset,
            max_tokens,
        }
    }

    fn header_value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
        let head = text.split_once("\n---\n")?.0;
        head.lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix(": "))
    }

    #[test]
    fn range_input_is_validated() {
        let s = settings();
        let ok = parse_range_input(
            &json!({ "url": "https://docs.rs/x", "offset": 10, "max_tokens": 50 }),
            &s,
        )
        .expect("ok");
        assert_eq!((ok.offset, ok.max_tokens), (10, Some(50)));
        for bad in [
            json!({ "offset": 1 }),
            json!({ "url": "https://a.org" }),
            json!({ "url": "https://a.org", "offset": -1 }),
            json!({ "url": "https://a.org", "offset": "3" }),
            json!({ "url": "https://a.org", "offset": 1, "max_tokens": 0 }),
            json!({ "url": "http://127.0.0.1/", "offset": 1 }),
        ] {
            assert!(parse_range_input(&bad, &s).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_range_read_comes_from_the_cache_without_a_request() {
        let clock = Fake::default();
        let c = cache(&clock);
        let f = [Counting(RefCell::new(0), long_page())];
        let mut r = req("https://e.com/long");
        r.max_tokens = Some(300);
        let (raw, _) = block_on(run(&r, &settings(), None, &f, &c));
        let raw = raw.expect("raw");
        assert_eq!(*f[0].0.borrow(), 1);
        let from: u64 = raw
            .split("omitted: tokens ")
            .nth(1)
            .and_then(|s| s.split("..").next())
            .and_then(|s| s.parse().ok())
            .expect("omitted from");
        let (res, events) = block_on(run_range(
            &range("https://e.com/long", from, Some(100)),
            &settings(),
            None,
            &f,
            &c,
        ));
        let text = res.expect("range");
        assert_eq!(*f[0].0.borrow(), 1, "no second request");
        assert_eq!(header_value(&text, "mode"), Some("range"));
        assert_eq!(
            header_value(&text, "offset"),
            Some(from.to_string().as_str())
        );
        assert_eq!(header_value(&text, "cache"), Some("hit"));
        assert!(header_value(&text, "next").is_some_and(|n| n != "end"));
        assert!(header_value(&text, "tokens").is_some());
        assert_eq!(events.len(), 1, "a hit makes no attempt events");
        assert!(matches!(
            &events[0],
            Event::Done {
                mode: "range",
                cache_hit: true,
                truncated: true,
                ..
            }
        ));
    }

    #[test]
    fn an_expired_or_missing_page_is_fetched_again_and_says_so() {
        let clock = Fake::default();
        let c = cache(&clock);
        let f = [Counting(RefCell::new(0), long_page())];
        let ask = || {
            block_on(run_range(
                &range("https://e.com/long", 100, Some(50)),
                &settings(),
                None,
                &f,
                &c,
            ))
        };
        // Nothing cached yet: fetched through the chain.
        let (res, events) = ask();
        let text = res.expect("miss");
        assert_eq!(*f[0].0.borrow(), 1);
        assert_eq!(
            header_value(&text, "cache"),
            Some("miss (the page was fetched again)")
        );
        assert!(matches!(&events[0], Event::Attempt(a) if a.ok));
        assert!(matches!(
            events.last(),
            Some(Event::Done {
                mode: "range",
                cache_hit: false,
                ..
            })
        ));
        // Cached now.
        let (res, _) = ask();
        assert!(res.expect("hit").contains("cache: hit\n"));
        assert_eq!(*f[0].0.borrow(), 1);
        // Expired: fetched again.
        clock.0.set(Duration::from_secs(16 * 60).as_millis() as u64);
        let (res, events) = ask();
        assert!(res.expect("expired").contains("cache: miss"));
        assert_eq!(*f[0].0.borrow(), 2);
        assert!(events.iter().any(|e| matches!(e, Event::Attempt(_))));
    }

    #[test]
    fn an_offset_past_the_end_says_how_long_the_page_is() {
        let clock = Fake::default();
        let c = cache(&clock);
        let f = [Counting(RefCell::new(0), "short page".into())];
        let (res, events) = block_on(run_range(
            &range("https://e.com/s", 5_000, None),
            &settings(),
            None,
            &f,
            &c,
        ));
        let err = res.expect_err("past end");
        assert!(
            err.starts_with("offset 5000 is past the end of the page (3 tokens)"),
            "{err}"
        );
        assert!(matches!(
            events.last(),
            Some(Event::Done { mode: "range", .. })
        ));
    }

    #[test]
    fn range_reads_chain_from_the_truncation_marker_to_the_end() {
        let clock = Fake::default();
        let c = cache(&clock);
        let text = long_page();
        let f = [Counting(RefCell::new(0), text.clone())];
        let mut r = req("https://e.com/long");
        r.max_tokens = Some(300);
        let (raw, _) = block_on(run(&r, &settings(), None, &f, &c));
        let raw = raw.expect("raw");
        assert!(raw.contains("Call web.fetch_range(url, offset) to read more.]"));
        let mut offset: u64 = raw
            .split("omitted: tokens ")
            .nth(1)
            .and_then(|s| s.split("..").next())
            .and_then(|s| s.parse().ok())
            .expect("omitted from");
        // Stitch the reads together (each may repeat a few characters of the
        // last, never skips any): they must rebuild the page from the
        // offset to its end, and the marker's `from` must lie in the head.
        let start0 = web_core::chars_for_tokens(offset) as usize;
        let chars: Vec<char> = text.chars().collect();
        let mut rebuilt: Vec<char> = Vec::new();
        let mut covered = start0;
        let mut reads = 0;
        loop {
            let (res, _) = block_on(run_range(
                &range("https://e.com/long", offset, Some(400)),
                &settings(),
                None,
                &f,
                &c,
            ));
            let out = res.expect("range");
            reads += 1;
            let body: Vec<char> = out
                .split_once("\n---\n")
                .expect("header")
                .1
                .chars()
                .collect();
            let start = web_core::chars_for_tokens(offset) as usize;
            assert!(
                start <= covered,
                "gap: read starts at {start}, covered {covered}"
            );
            rebuilt.extend(&body[covered - start..]);
            covered = start + body.len();
            match header_value(&out, "next").expect("next") {
                "end" => break,
                n => {
                    let n: u64 = n.parse().expect("number");
                    assert!(n > offset);
                    offset = n;
                }
            }
            assert!(reads < 100);
        }
        assert!(reads > 1);
        assert_eq!(
            rebuilt,
            chars[start0..],
            "the reads rebuild the omitted part and the tail"
        );
        // The head shown before the marker ends where the reads begin.
        let body = raw.split_once("\n---\n").expect("header").1;
        let head = body.split("\n\n[...").next().expect("head");
        assert!(text.starts_with(head.trim_end()));
        assert!(head.trim_end().chars().count() >= start0.saturating_sub(3));
        assert_eq!(*f[0].0.borrow(), 1, "the whole walk used one fetch");
    }

    #[test]
    fn the_chain_falls_back_and_reports_every_attempt() {
        let clock = Fake::default();
        let c = cache(&clock);
        let fetchers = [
            Mock(
                "local",
                Err(FetchFail::new(FailClass::JsShell, "needs JavaScript")),
            ),
            Mock("jina", Ok(page("# Rendered"))),
        ];
        let (res, events) = block_on(run(
            &req("https://e.com/app"),
            &settings(),
            None,
            &fetchers,
            &c,
        ));
        assert!(res.expect("ok").contains("method: jina"));
        let attempts: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Event::Attempt(a) => Some((a.fetcher.as_str(), a.ok, a.error_class)),
                Event::Done { .. } | Event::Extract { .. } => None,
            })
            .collect();
        assert_eq!(
            attempts,
            [("local", false, Some("js_shell")), ("jina", true, None)]
        );
        let forbidden = [
            Mock("local", Err(FetchFail::status(403, 12))),
            Mock("jina", Ok(page("ok"))),
        ];
        let (res, _) = block_on(run(
            &req("https://e.com/403"),
            &settings(),
            None,
            &forbidden,
            &cache(&clock),
        ));
        assert!(res.expect("ok").contains("method: jina"));
    }

    #[test]
    fn a_cross_host_redirect_is_the_answer_and_is_not_cached() {
        let clock = Fake::default();
        let c = cache(&clock);
        let fetchers = [Mock(
            "local",
            Ok(Fetched::Redirect {
                url: "https://other.org/x?a=1".into(),
                status: 301,
            }),
        )];
        let (res, events) = block_on(run(
            &req("https://e.com/"),
            &settings(),
            None,
            &fetchers,
            &c,
        ));
        assert_eq!(
            res.expect("ok"),
            "Redirected to https://other.org/x?a=1; call web.fetch again with that URL."
        );
        assert!(matches!(
            events.last(),
            Some(Event::Done {
                mode: "redirect",
                ..
            })
        ));
        assert!(c.borrow().is_empty());
    }

    #[test]
    fn failures_are_short_and_actionable() {
        let clock = Fake::default();
        let c = cache(&clock);
        let fetchers = [Mock("local", Err(FetchFail::status(404, 0)))];
        let (res, events) = block_on(run(
            &req("https://e.com/x"),
            &settings(),
            None,
            &fetchers,
            &c,
        ));
        assert_eq!(res.expect_err("404"), "HTTP 404: not found");
        assert_eq!(events.len(), 1);
    }
}
