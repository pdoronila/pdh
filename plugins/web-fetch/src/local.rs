//! The `local` fetcher: GET the page ourselves, honour robots.txt, follow
//! same-host redirects, convert HTML to Markdown. Over an [`Http`] trait, so
//! the whole flow is tested with a mock and no network.

use web_core::{redirect_message, same_host};

use crate::chain::{FailClass, FetchFail, Fetched, Fetcher, Page};
use crate::convert::{convert, looks_empty};
use crate::page::{join, robots_allow, robots_url};

/// The token robots.txt rules are matched against.
pub const ROBOTS_AGENT: &str = "PDH-fetch";
/// Same-host redirects followed before giving up.
pub const MAX_REDIRECTS: usize = 5;

/// A response with its whole body (at most the byte cap).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    /// Names lowercased.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// One GET, redirects not followed. A body over `max_bytes`, a timeout and
/// transport errors are failures.
#[allow(async_fn_in_trait)]
pub trait Http {
    async fn get(
        &self,
        url: &str,
        headers: &[(String, String)],
        max_bytes: usize,
    ) -> Result<HttpResponse, FetchFail>;
}

pub struct Local<H> {
    pub http: H,
    pub user_agent: String,
    pub max_bytes: usize,
    pub check_robots: bool,
}

/// What a response body is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    Html,
    /// Markdown, plain text, JSON, XML and the like: passed on unchanged.
    Text,
    Pdf,
    Other(String),
}

/// The kind of a response from its `content-type` (the start of the body
/// settles a missing one).
pub fn kind_of(content_type: Option<&str>, body: &[u8]) -> Kind {
    let ct = content_type
        .map(|c| c.split(';').next().unwrap_or(c).trim().to_ascii_lowercase())
        .unwrap_or_default();
    if ct.contains("html") {
        Kind::Html
    } else if ct == "application/pdf" {
        Kind::Pdf
    } else if ct.starts_with("text/")
        || ct.contains("json")
        || ct.contains("xml")
        || ct == "application/javascript"
        || ct == "application/yaml"
        || ct == "application/x-yaml"
    {
        Kind::Text
    } else if ct.is_empty() || ct == "application/octet-stream" {
        let head = String::from_utf8_lossy(&body[..body.len().min(512)]).to_ascii_lowercase();
        let head = head.trim_start();
        if body.starts_with(b"%PDF-") {
            Kind::Pdf
        } else if head.starts_with("<!doctype html") || head.starts_with("<html") {
            Kind::Html
        } else if !body[..body.len().min(4096)].contains(&0) {
            Kind::Text
        } else {
            Kind::Other(if ct.is_empty() { "unknown".into() } else { ct })
        }
    } else {
        Kind::Other(ct)
    }
}

impl<H: Http> Local<H> {
    fn headers(&self) -> Vec<(String, String)> {
        vec![
            ("user-agent".into(), self.user_agent.clone()),
            (
                "accept".into(),
                "text/markdown, text/html;q=0.9, text/plain;q=0.8, */*;q=0.1".into(),
            ),
            ("accept-language".into(), "en".into()),
        ]
    }

    async fn robots_ok(&self, url: &str) -> bool {
        let Some(robots) = robots_url(url) else {
            return true;
        };
        match self.http.get(&robots, &self.headers(), 512 * 1024).await {
            Ok(r) if r.status == 200 => robots_allow(&r.body, ROBOTS_AGENT, url),
            _ => true,
        }
    }
}

impl<H: Http> Fetcher for Local<H> {
    fn name(&self) -> &str {
        "local"
    }

    async fn fetch(&self, url: &str) -> Result<Fetched, FetchFail> {
        if self.check_robots && !self.robots_ok(url).await {
            return Err(FetchFail::new(
                FailClass::Robots,
                "robots.txt disallows fetching this page",
            ));
        }
        let headers = self.headers();
        let mut current = url.to_owned();
        let mut response = None;
        for _ in 0..=MAX_REDIRECTS {
            let r = self.http.get(&current, &headers, self.max_bytes).await?;
            if (300..400).contains(&r.status)
                && let Some(location) = r.header("location")
            {
                let next = join(&current, location);
                if !same_host(&current, &next) {
                    return Ok(Fetched::Redirect {
                        url: next,
                        status: r.status,
                    });
                }
                current = next;
                continue;
            }
            response = Some(r);
            break;
        }
        let Some(r) = response else {
            return Err(FetchFail::new(FailClass::Network, "too many redirects"));
        };
        let bytes = r.body.len() as u64;
        if !(200..300).contains(&r.status) {
            return Err(FetchFail::status(r.status, bytes));
        }
        let page = |title: Option<String>, markdown: String| {
            Fetched::Page(Page {
                final_url: current.clone(),
                title,
                markdown,
                status: Some(r.status),
                bytes,
            })
        };
        let unsupported = |message: String| FetchFail {
            class: FailClass::Unsupported,
            message,
            status: Some(r.status),
            bytes,
        };
        match kind_of(r.header("content-type"), &r.body) {
            Kind::Html => {
                let html = String::from_utf8_lossy(&r.body);
                let c = convert(&html, &current);
                if looks_empty(&c.markdown, &html) {
                    return Err(FetchFail {
                        class: FailClass::JsShell,
                        message: "the page needs JavaScript (almost no text without it)".into(),
                        status: Some(r.status),
                        bytes,
                    });
                }
                Ok(page(c.title, c.markdown))
            }
            Kind::Text => Ok(page(None, String::from_utf8_lossy(&r.body).into_owned())),
            // TODO(ADR 0028): extract text from PDFs (a later phase).
            Kind::Pdf => Err(unsupported(
                "PDF pages are not supported yet (TODO); look for an HTML version".into(),
            )),
            Kind::Other(ct) => Err(unsupported(format!("unsupported content type {ct}"))),
        }
    }
}

/// The text the tool answers with for a redirect that leaves the host.
pub fn redirect_text(url: &str) -> String {
    redirect_message(url)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::HashMap;

    use super::*;
    use crate::chain::tests::block_on;

    #[derive(Default)]
    struct MockHttp {
        routes: HashMap<String, HttpResponse>,
        seen: RefCell<Vec<String>>,
    }

    impl Http for MockHttp {
        async fn get(
            &self,
            url: &str,
            headers: &[(String, String)],
            _: usize,
        ) -> Result<HttpResponse, FetchFail> {
            assert!(
                headers
                    .iter()
                    .any(|(k, v)| k == "user-agent" && v.contains("PDH-fetch")),
                "a real User-Agent is sent"
            );
            self.seen.borrow_mut().push(url.to_owned());
            self.routes
                .get(url)
                .cloned()
                .ok_or_else(|| FetchFail::new(FailClass::Network, format!("no route {url}")))
        }
    }

    fn resp(status: u16, ct: &str, body: &str) -> HttpResponse {
        HttpResponse {
            status,
            headers: vec![("content-type".into(), ct.into())],
            body: body.as_bytes().to_vec(),
        }
    }

    fn redirect(status: u16, to: &str) -> HttpResponse {
        HttpResponse {
            status,
            headers: vec![("location".into(), to.into())],
            body: Vec::new(),
        }
    }

    fn local(routes: Vec<(&str, HttpResponse)>) -> Local<MockHttp> {
        Local {
            http: MockHttp {
                routes: routes.into_iter().map(|(u, r)| (u.to_owned(), r)).collect(),
                ..Default::default()
            },
            user_agent: "Mozilla/5.0 PDH-fetch/0.1".into(),
            max_bytes: 10 << 20,
            check_robots: true,
        }
    }

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/../../fixtures/web/pages/{name}.html",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("fixture")
    }

    #[test]
    fn content_kinds() {
        assert_eq!(kind_of(Some("text/html; charset=utf-8"), b""), Kind::Html);
        assert_eq!(kind_of(Some("application/xhtml+xml"), b""), Kind::Html);
        for t in [
            "text/markdown",
            "text/plain",
            "application/json",
            "application/ld+json",
            "application/xml",
        ] {
            assert_eq!(kind_of(Some(t), b"x"), Kind::Text, "{t}");
        }
        assert_eq!(kind_of(Some("application/pdf"), b""), Kind::Pdf);
        assert_eq!(kind_of(None, b"%PDF-1.7"), Kind::Pdf);
        assert_eq!(kind_of(None, b"  <!DOCTYPE html><p>"), Kind::Html);
        assert_eq!(kind_of(None, b"plain words"), Kind::Text);
        assert_eq!(
            kind_of(Some("image/png"), b"\x89PNG"),
            Kind::Other("image/png".into())
        );
        assert_eq!(
            kind_of(Some("application/octet-stream"), &[0xff, 0xfe, 0, 1]),
            Kind::Other("application/octet-stream".into())
        );
    }

    #[test]
    fn html_becomes_markdown_with_a_title() {
        let l = local(vec![
            ("https://e.com/robots.txt", resp(404, "text/plain", "")),
            (
                "https://e.com/docs",
                resp(200, "text/html", &fixture("docs")),
            ),
        ]);
        let Ok(Fetched::Page(p)) = block_on(l.fetch("https://e.com/docs")) else {
            panic!("expected a page");
        };
        assert_eq!(p.title.as_deref(), Some("Tabs - Ratatui Widgets Guide"));
        assert!(p.markdown.contains("## Creating tabs") && !p.markdown.contains("FOOTER_MARKER"));
        assert_eq!(p.final_url, "https://e.com/docs");
        assert_eq!(p.status, Some(200));
    }

    #[test]
    fn markdown_and_json_pass_through_unchanged() {
        let md = "# Title\n\n| a | b |\n|---|---|\n| 1 | 2 |\n";
        let l = local(vec![
            ("https://e.com/robots.txt", resp(404, "text/plain", "")),
            (
                "https://e.com/a.md",
                resp(200, "text/markdown; charset=utf-8", md),
            ),
            (
                "https://e.com/a.json",
                resp(200, "application/json", "{\"a\":1}"),
            ),
        ]);
        let Ok(Fetched::Page(p)) = block_on(l.fetch("https://e.com/a.md")) else {
            panic!("page");
        };
        assert_eq!(p.markdown, md);
        let Ok(Fetched::Page(p)) = block_on(l.fetch("https://e.com/a.json")) else {
            panic!("page");
        };
        assert_eq!(p.markdown, "{\"a\":1}");
    }

    #[test]
    fn binaries_and_pdfs_get_clear_messages() {
        let l = local(vec![
            ("https://e.com/robots.txt", resp(404, "text/plain", "")),
            ("https://e.com/x.png", resp(200, "image/png", "\u{89}PNG")),
            (
                "https://e.com/x.pdf",
                resp(200, "application/pdf", "%PDF-1.4"),
            ),
        ]);
        let png = block_on(l.fetch("https://e.com/x.png")).expect_err("png");
        assert_eq!(
            (png.class, png.message.as_str()),
            (FailClass::Unsupported, "unsupported content type image/png")
        );
        let pdf = block_on(l.fetch("https://e.com/x.pdf")).expect_err("pdf");
        assert_eq!(pdf.class, FailClass::Unsupported);
        assert!(
            pdf.message.contains("PDF") && pdf.message.contains("TODO"),
            "{}",
            pdf.message
        );
    }

    #[test]
    fn js_shell_and_http_errors_are_classified() {
        let l = local(vec![
            ("https://e.com/robots.txt", resp(404, "text/plain", "")),
            (
                "https://e.com/app",
                resp(200, "text/html", &fixture("js-shell")),
            ),
            ("https://e.com/no", resp(403, "text/html", "denied")),
            ("https://e.com/busy", resp(429, "text/html", "slow down")),
            ("https://e.com/err", resp(502, "text/html", "bad gateway")),
            ("https://e.com/gone", resp(404, "text/html", "nope")),
        ]);
        let class = |u: &str| block_on(l.fetch(u)).expect_err(u).class;
        assert_eq!(class("https://e.com/app"), FailClass::JsShell);
        assert_eq!(class("https://e.com/no"), FailClass::Blocked);
        assert_eq!(class("https://e.com/busy"), FailClass::Blocked);
        assert_eq!(class("https://e.com/err"), FailClass::Server);
        assert_eq!(class("https://e.com/gone"), FailClass::NotFound);
    }

    #[test]
    fn robots_txt_is_respected_and_only_asked_once_per_fetch() {
        let l = local(vec![
            (
                "https://e.com/robots.txt",
                resp(200, "text/plain", "User-agent: *\nDisallow: /blocked/\n"),
            ),
            (
                "https://e.com/blocked/x",
                resp(200, "text/html", "<p>secret</p>"),
            ),
        ]);
        let e = block_on(l.fetch("https://e.com/blocked/x")).expect_err("robots");
        assert_eq!(e.class, FailClass::Robots);
        assert!(e.message.contains("robots.txt"));
        assert_eq!(
            l.http.seen.borrow().as_slice(),
            ["https://e.com/robots.txt"]
        );
    }

    #[test]
    fn same_host_redirects_are_followed_including_http_to_https() {
        let l = local(vec![
            ("http://e.com/robots.txt", resp(404, "text/plain", "")),
            ("http://e.com/a", redirect(301, "https://e.com/b")),
            ("https://e.com/b", redirect(302, "/c")),
            ("https://e.com/c", resp(200, "text/plain", "arrived")),
        ]);
        let Ok(Fetched::Page(p)) = block_on(l.fetch("http://e.com/a")) else {
            panic!("page");
        };
        assert_eq!(
            (p.markdown.as_str(), p.final_url.as_str()),
            ("arrived", "https://e.com/c")
        );
    }

    #[test]
    fn a_redirect_to_another_host_is_returned_not_followed() {
        let l = local(vec![
            ("https://e.com/robots.txt", resp(404, "text/plain", "")),
            ("https://e.com/a", redirect(302, "https://www.e.com/a")),
        ]);
        let got = block_on(l.fetch("https://e.com/a")).expect("redirect");
        assert_eq!(
            got,
            Fetched::Redirect {
                url: "https://www.e.com/a".into(),
                status: 302
            }
        );
        assert_eq!(
            redirect_text("https://www.e.com/a"),
            "Redirected to https://www.e.com/a; call web.fetch again with that URL."
        );
        assert_eq!(l.http.seen.borrow().len(), 2); // robots + the page, no hop
    }

    #[test]
    fn redirect_loops_stop() {
        let l = local(vec![
            ("https://e.com/robots.txt", resp(404, "text/plain", "")),
            ("https://e.com/a", redirect(302, "/b")),
            ("https://e.com/b", redirect(302, "/a")),
        ]);
        let e = block_on(l.fetch("https://e.com/a")).expect_err("loop");
        assert_eq!(e.message, "too many redirects");
    }
}
