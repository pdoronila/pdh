//! Tests against the real web. Off by default (needs the network):
//! `cargo test -p web-fetch --features live-web --target <host>`.
#![cfg(feature = "live-web")]

use std::io::Read;
use std::task::{Context, Poll, Waker};

use web_fetch::chain::{FailClass, FetchFail, Fetched, Fetcher};
use web_fetch::fetch::USER_AGENT;
use web_fetch::local::{Http, HttpResponse, Local};

fn block_on<F: Future>(f: F) -> F::Output {
    let mut cx = Context::from_waker(Waker::noop());
    let mut f = std::pin::pin!(f);
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

/// `ureq`, without redirect following (the fetcher does that).
struct Ureq(ureq::Agent);

impl Http for Ureq {
    async fn get(
        &self,
        url: &str,
        headers: &[(String, String)],
        max_bytes: usize,
    ) -> Result<HttpResponse, FetchFail> {
        let mut req = self.0.get(url);
        for (k, v) in headers {
            req = req.header(k, v);
        }
        let mut res = req
            .call()
            .map_err(|e| FetchFail::new(FailClass::Network, e.to_string()))?;
        let status = res.status().as_u16();
        let headers = res
            .headers()
            .iter()
            .map(|(k, v)| {
                (
                    k.as_str().to_owned(),
                    v.to_str().unwrap_or_default().to_owned(),
                )
            })
            .collect();
        let mut body = Vec::new();
        res.body_mut()
            .as_reader()
            .take(max_bytes as u64)
            .read_to_end(&mut body)
            .map_err(|e| FetchFail::new(FailClass::Network, e.to_string()))?;
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }
}

fn local() -> Local<Ureq> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .build()
        .into();
    Local {
        http: Ureq(agent),
        user_agent: USER_AGENT.to_owned(),
        max_bytes: 10 << 20,
        check_robots: true,
    }
}

#[test]
fn example_com_becomes_markdown() {
    let Ok(Fetched::Page(p)) = block_on(local().fetch("https://example.com/")) else {
        panic!("expected a page");
    };
    // Readability moves the page heading into the title.
    assert_eq!(p.title.as_deref(), Some("Example Domain"));
    assert!(
        p.markdown.contains("documentation examples"),
        "{}",
        p.markdown
    );
    assert_eq!(p.status, Some(200));
}

#[test]
fn plain_text_passes_through() {
    let Ok(Fetched::Page(p)) =
        block_on(local().fetch("https://www.rfc-editor.org/rfc/rfc9110.txt"))
    else {
        panic!("expected a page");
    };
    assert!(p.markdown.contains("HTTP Semantics"));
}

#[test]
fn a_missing_page_is_not_found() {
    let e =
        block_on(local().fetch("https://example.com/definitely-not-here-404")).expect_err("404");
    assert_eq!(e.class, FailClass::NotFound);
}
