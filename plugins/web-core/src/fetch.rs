//! Pure pieces of `web.fetch` (ADR 0028): the token estimate, truncation that
//! keeps the start and the end of a page, the default budget, URL policy and
//! the redirect rules.

use crate::{host_of, url_allowed};

// ---- tokens ----------------------------------------------------------------

/// `ceil(chars / 3.5)`: a budget guard, deliberately a little high, not an
/// accounting figure.
pub fn tokens_for_chars(chars: u64) -> u64 {
    (chars * 2).div_ceil(7)
}

/// The token estimate of `text`.
pub fn estimate_tokens(text: &str) -> u64 {
    tokens_for_chars(text.chars().count() as u64)
}

/// The char index a token offset stands for (`floor(tokens * 3.5)`), the
/// inverse of [`tokens_for_chars`] up to rounding.
pub fn chars_for_tokens(tokens: u64) -> u64 {
    tokens * 7 / 2
}

/// Page text cut to a token budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Truncated {
    pub text: String,
    /// Tokens in the full text.
    pub total_tokens: u64,
    pub truncated: bool,
    /// The omitted region as token offsets into the full text, `from..to`.
    /// `web.fetch_range(url, from)` reads from its start. `None` if nothing
    /// was cut.
    pub omitted: Option<(u64, u64)>,
}

/// The marker left where text was cut.
pub fn omitted_marker(tokens: u64) -> String {
    format!("[... {tokens} tokens omitted. Call web.fetch_range(url, offset) to read more.]")
}

/// Cuts `text` to about `max_tokens`, keeping its start (two thirds of the
/// budget) and its end (the rest), on line boundaries where one is near, with
/// [`omitted_marker`] in between.
///
/// **Offsets** count tokens of the *full* text (see [`estimate_tokens`]): the
/// omitted region begins at token `from` and ends at token `to`, so
/// `web.fetch_range(url, from)` continues exactly where the head stopped.
pub fn truncate(text: &str, max_tokens: u64) -> Truncated {
    let total_tokens = estimate_tokens(text);
    if total_tokens <= max_tokens {
        return Truncated {
            text: text.to_owned(),
            total_tokens,
            truncated: false,
            omitted: None,
        };
    }
    let chars: Vec<char> = text.chars().collect();
    let total = chars.len();
    let head_budget = (chars_for_tokens(max_tokens) * 2 / 3) as usize;
    let tail_budget = (chars_for_tokens(max_tokens) as usize).saturating_sub(head_budget);
    let head_budget = head_budget.min(total);
    let tail_budget = tail_budget.min(total - head_budget);
    // Snap the head back to a line end, and the tail forward to a line start,
    // when one is within the last/first tenth of the piece.
    let mut head_end = head_budget;
    if let Some(i) = chars[..head_end].iter().rposition(|c| *c == '\n')
        && head_end - i <= head_budget / 10 + 1
    {
        head_end = i + 1;
    }
    let mut tail_start = total - tail_budget;
    if let Some(i) = chars[tail_start..].iter().position(|c| *c == '\n')
        && i <= tail_budget / 10 + 1
    {
        tail_start += i + 1;
    }
    let tail_start = tail_start.max(head_end);
    // Rounded down, so a read from `from` never skips text (it may repeat a
    // few characters).
    let from = head_end as u64 * 2 / 7;
    let to = tokens_for_chars(tail_start as u64);
    let omitted = to.saturating_sub(from).max(1);
    let head: String = chars[..head_end].iter().collect();
    let tail: String = chars[tail_start..].iter().collect();
    Truncated {
        text: format!(
            "{}\n\n{}\n\n{}",
            head.trim_end(),
            omitted_marker(omitted),
            tail.trim_start()
        ),
        total_tokens,
        truncated: true,
        omitted: Some((from, to)),
    }
}

/// The slice of `text` from token `offset` on, at most `max_tokens` long
/// (`web.fetch_range`). Returns the slice and the offset after it, if any
/// text remains.
pub fn slice_tokens(text: &str, offset: u64, max_tokens: u64) -> (String, Option<u64>) {
    let start = usize::try_from(chars_for_tokens(offset)).unwrap_or(usize::MAX);
    let len = usize::try_from(chars_for_tokens(max_tokens)).unwrap_or(usize::MAX);
    let chars: Vec<char> = text.chars().collect();
    if start >= chars.len() {
        return (String::new(), None);
    }
    let end = start.saturating_add(len).min(chars.len());
    let slice: String = chars[start..end].iter().collect();
    // Rounded down, like `omitted: from`: the next read may repeat a few
    // characters but never skips any. It always moves forward.
    let next = (end < chars.len()).then(|| (end as u64 * 2 / 7).max(offset + 1));
    (slice, next)
}

/// How many tokens `web.fetch` returns when the call doesn't say: a quarter of
/// the model's window (`window`, or `default_window` when the catalog doesn't
/// know it), at most `max_raw_tokens`.
pub fn default_max_tokens(window: Option<u64>, default_window: u64, max_raw_tokens: u64) -> u64 {
    (window.unwrap_or(default_window) / 4).clamp(1, max_raw_tokens.max(1))
}

/// A call's `max_tokens`, or the default, never above `max_raw_tokens`.
pub fn effective_max_tokens(
    asked: Option<u64>,
    window: Option<u64>,
    default_window: u64,
    max_raw_tokens: u64,
) -> u64 {
    match asked {
        Some(n) => n.clamp(1, max_raw_tokens.max(1)),
        None => default_max_tokens(window, default_window, max_raw_tokens),
    }
}

// ---- URLs ------------------------------------------------------------------

/// Which URLs `web.fetch` may open.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UrlPolicy {
    pub allowed_domains: Vec<String>,
    pub blocked_domains: Vec<String>,
    /// Refuse localhost and private addresses early, with a clear message.
    /// (The host's `net_public_only` check is the real guard; this saves a
    /// round trip and says why.)
    pub reject_local: bool,
}

/// Whether the host of `url` is localhost, a loopback/private/link-local
/// address or a local-only name.
pub fn is_local(url: &str) -> bool {
    let Some(host) = host_of(url) else {
        return true;
    };
    if host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
    {
        return true;
    }
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(v4)) => {
            let [a, b, ..] = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || (a == 100 && (b & 0xc0) == 64)
        }
        Ok(std::net::IpAddr::V6(v6)) => {
            let s = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || (s[0] & 0xfe00) == 0xfc00
                || (s[0] & 0xffc0) == 0xfe80
                || v6
                    .to_ipv4_mapped()
                    .is_some_and(|v4| v4.is_loopback() || v4.is_private() || v4.is_link_local())
        }
        Err(_) => false,
    }
}

/// Validates a URL for fetching: http(s) only, no credentials in it, a host,
/// not in `blocked_domains`, in `allowed_domains` when that is set, and not a
/// local address when `reject_local`. Returns the URL trimmed.
pub fn check_url(url: &str, policy: &UrlPolicy) -> Result<String, String> {
    let url = url.trim();
    let Some((scheme, rest)) = url.split_once("://") else {
        return Err(format!("`{}` is not a URL: only http(s) URLs", clip(url)));
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(format!("only http and https URLs (got `{scheme}:`)"));
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.contains('@') {
        return Err("URLs with a user name or password are not fetched".into());
    }
    let Some(host) = host_of(url) else {
        return Err(format!("`{}` has no host", clip(url)));
    };
    if policy.reject_local && is_local(url) {
        return Err(format!(
            "blocked: {host} is a local address (only public web pages are fetched)"
        ));
    }
    if !url_allowed(url, &policy.allowed_domains, &policy.blocked_domains) {
        let blocked = policy
            .blocked_domains
            .iter()
            .any(|d| crate::domain_matches(&host, d));
        return Err(if blocked {
            format!("blocked: {host} is in blocked_domains")
        } else {
            format!("blocked: {host} is not in allowed_domains")
        });
    }
    Ok(url.to_owned())
}

fn clip(s: &str) -> String {
    s.chars().take(80).collect()
}

/// `url` as it may be logged or shown: without a user name or password, and
/// with the values of credential-looking query parameters hidden.
pub fn redact_url(url: &str) -> String {
    let base = url.split_once('#').map_or(url, |(b, _)| b);
    let (scheme_rest, query) = match base.split_once('?') {
        Some((b, q)) => (b, Some(q)),
        None => (base, None),
    };
    let mut out = match scheme_rest.split_once("://") {
        Some((scheme, rest)) => {
            let (authority, path) = match rest.find('/') {
                Some(i) => rest.split_at(i),
                None => (rest, ""),
            };
            let authority = authority.rsplit('@').next().unwrap_or(authority);
            format!("{scheme}://{authority}{path}")
        }
        None => scheme_rest.to_owned(),
    };
    if let Some(query) = query {
        let pairs: Vec<String> = query
            .split('&')
            .map(|pair| match pair.split_once('=') {
                Some((k, _)) if sensitive_param(k) => format!("{k}=…"),
                _ => pair.to_owned(),
            })
            .collect();
        out.push('?');
        out.push_str(&pairs.join("&"));
    }
    out
}

fn sensitive_param(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    [
        "key",
        "token",
        "secret",
        "password",
        "passwd",
        "auth",
        "sig",
        "credential",
        "session",
    ]
    .iter()
    .any(|s| n.contains(s))
}

// ---- redirects ---------------------------------------------------------------

/// A redirect from `from` to `to` stays on the same host (compared in
/// lowercase; the scheme and port may change, so `http` → `https` on the same
/// host counts).
pub fn same_host(from: &str, to: &str) -> bool {
    match (host_of(from), host_of(to)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// What the tool answers when a redirect leaves the host.
pub fn redirect_message(new_url: &str) -> String {
    format!(
        "Redirected to {}; call web.fetch again with that URL.",
        redact_url(new_url)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_estimate_is_chars_over_three_and_a_half_rounded_up() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("a"), 1);
        assert_eq!(estimate_tokens(&"a".repeat(7)), 2);
        assert_eq!(estimate_tokens(&"a".repeat(8)), 3);
        assert_eq!(estimate_tokens(&"é".repeat(35)), 10);
        assert_eq!(chars_for_tokens(10), 35);
    }

    fn page(lines: usize) -> String {
        (0..lines)
            .map(|i| format!("line {i:04} of the page text\n"))
            .collect()
    }

    #[test]
    fn short_text_is_untouched() {
        let t = truncate("hello world", 100);
        assert_eq!(
            (t.text.as_str(), t.truncated, t.omitted),
            ("hello world", false, None)
        );
        assert_eq!(t.total_tokens, 4);
    }

    #[test]
    fn truncation_keeps_the_start_and_the_end_with_the_exact_marker() {
        let text = page(1000);
        let total = estimate_tokens(&text);
        let t = truncate(&text, 500);
        assert!(t.truncated);
        assert_eq!(t.total_tokens, total);
        assert!(t.text.starts_with("line 0000 of the page text\n"));
        assert!(t.text.trim_end().ends_with("line 0999 of the page text"));
        let (from, to) = t.omitted.expect("omitted");
        let n = to - from;
        let marker =
            format!("[... {n} tokens omitted. Call web.fetch_range(url, offset) to read more.]");
        assert_eq!(
            t.text.matches(&marker).count(),
            1,
            "{}",
            &t.text[..200.min(t.text.len())]
        );
        assert_eq!(marker, omitted_marker(n));
        // The result fits the budget (plus the marker line).
        assert!(
            estimate_tokens(&t.text) <= 500 + 40,
            "{}",
            estimate_tokens(&t.text)
        );
        // Head, omitted and tail account for the whole page.
        let kept_head = from;
        let kept_tail = total - to;
        assert!(kept_head > kept_tail && kept_tail > 0);
        assert!(kept_head + n + kept_tail <= total + 1);
    }

    #[test]
    fn the_offset_continues_where_the_head_stopped() {
        let text = page(1000);
        let t = truncate(&text, 500);
        let (from, _) = t.omitted.expect("omitted");
        let (slice, next) = slice_tokens(&text, from, 100);
        let head_last = t.text.split("\n\n[...").next().expect("head");
        let head_last = head_last.lines().last().expect("line");
        // The slice starts at most a few characters before the first omitted line.
        let last_n: usize = head_last[5..9].parse().expect("n");
        assert!(
            slice.contains(&format!("line {:04}", last_n + 1)),
            "{slice}"
        );
        assert!(
            !slice.contains(&format!("line {:04}", last_n - 1)),
            "{slice}"
        );
        assert!(next.is_some_and(|n| n > from));
        assert_eq!(slice_tokens(&text, u64::MAX / 8, 10), (String::new(), None));
    }

    #[test]
    fn chained_reads_cover_the_whole_text_without_gaps() {
        let text: String = (0..300).map(|i| format!("é{i} word\n")).collect();
        let chars: Vec<char> = text.chars().collect();
        let (mut offset, mut got, mut reads) = (0, 0usize, 0);
        loop {
            let (slice, next) = slice_tokens(&text, offset, 16);
            let start = chars_for_tokens(offset) as usize;
            // The read starts at or before where the last one ended: no gap.
            assert!(start <= got, "gap at {start} after {got}");
            assert_eq!(
                slice,
                chars[start..start + slice.chars().count()]
                    .iter()
                    .collect::<String>()
            );
            got = start + slice.chars().count();
            reads += 1;
            match next {
                Some(n) => {
                    assert!(n > offset);
                    offset = n;
                }
                None => break,
            }
        }
        assert_eq!(got, chars.len());
        assert!(reads > 10);
    }

    #[test]
    fn budgets_follow_the_window() {
        assert_eq!(default_max_tokens(Some(200_000), 32_000, 50_000), 50_000);
        assert_eq!(default_max_tokens(Some(32_000), 8_000, 50_000), 8_000);
        assert_eq!(default_max_tokens(None, 32_000, 50_000), 8_000);
        assert_eq!(
            effective_max_tokens(Some(1_000_000), None, 32_000, 50_000),
            50_000
        );
        assert_eq!(effective_max_tokens(Some(500), None, 32_000, 50_000), 500);
        assert_eq!(
            effective_max_tokens(None, Some(40_000), 32_000, 50_000),
            10_000
        );
    }

    #[test]
    fn url_policy() {
        let open = UrlPolicy {
            reject_local: true,
            ..Default::default()
        };
        assert_eq!(
            check_url("  https://docs.rs/ratatui ", &open).as_deref(),
            Ok("https://docs.rs/ratatui")
        );
        for bad in [
            "ftp://x.org/a",
            "file:///etc/passwd",
            "docs.rs",
            "javascript:alert(1)",
        ] {
            assert!(check_url(bad, &open).is_err(), "{bad}");
        }
        assert!(
            check_url("https://user:pw@docs.rs/x", &open)
                .unwrap_err()
                .contains("user name")
        );
        for local in [
            "http://localhost:3000/",
            "http://127.0.0.1/",
            "http://[::1]/",
            "http://10.0.0.8/",
            "http://169.254.169.254/latest/meta-data",
            "http://100.64.1.1/",
            "http://box.local/",
        ] {
            let e = check_url(local, &open).unwrap_err();
            assert!(
                e.starts_with("blocked: ") && e.contains("local address"),
                "{local}: {e}"
            );
        }
        let lax = UrlPolicy::default();
        assert!(check_url("http://127.0.0.1:8080/x", &lax).is_ok());
        let lists = UrlPolicy {
            allowed_domains: vec!["docs.rs".into()],
            blocked_domains: vec!["bad.docs.rs".into()],
            reject_local: true,
        };
        assert!(check_url("https://docs.rs/x", &lists).is_ok());
        assert!(check_url("https://foo.docs.rs/x", &lists).is_ok());
        assert!(
            check_url("https://bad.docs.rs/x", &lists)
                .unwrap_err()
                .contains("blocked_domains")
        );
        assert!(
            check_url("https://example.com/", &lists)
                .unwrap_err()
                .contains("allowed_domains")
        );
    }

    #[test]
    fn urls_are_redacted_for_logs() {
        assert_eq!(
            redact_url("https://bob:hunter2@example.com/a?x=1&api_key=SECRET&token=T#frag"),
            "https://example.com/a?x=1&api_key=…&token=…"
        );
        assert_eq!(redact_url("https://example.com/a"), "https://example.com/a");
    }

    #[test]
    fn redirects_stay_on_the_host_or_ask_for_a_new_call() {
        assert!(same_host("http://Example.com/a", "https://example.com/b"));
        assert!(same_host(
            "https://example.com/a",
            "https://EXAMPLE.com:8443/b"
        ));
        assert!(!same_host(
            "https://example.com/a",
            "https://www.example.com/a"
        ));
        assert!(!same_host("https://example.com/a", "https://evil.test/a"));
        assert_eq!(
            redirect_message("https://other.org/x"),
            "Redirected to https://other.org/x; call web.fetch again with that URL."
        );
    }
}
