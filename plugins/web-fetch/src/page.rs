//! Page handling, independent of WASM: robots.txt, URL joins, local-address
//! checks, HTML → Markdown and clipping.

/// `scheme://authority/robots.txt` for `url`.
pub fn robots_url(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    Some(format!("{scheme}://{authority}/robots.txt"))
}

pub fn robots_allow(robots: &[u8], url: &str) -> bool {
    match texting_robots::Robot::new("PDH-fetch", robots) {
        Ok(r) => r.allowed(url),
        Err(_) => true,
    }
}

/// Resolves a redirect `location` against `base`.
pub fn join(base: &str, location: &str) -> String {
    if location.starts_with("http://") || location.starts_with("https://") {
        return location.to_owned();
    }
    let Some((scheme, rest)) = base.split_once("://") else {
        return location.to_owned();
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    if let Some(path) = location.strip_prefix("//") {
        return format!("{scheme}://{path}");
    }
    if location.starts_with('/') {
        return format!("{scheme}://{authority}{location}");
    }
    let dir = match rest.rfind('/') {
        Some(i) if i >= authority.len() => rest[..=i].to_owned(),
        _ => format!("{authority}/"),
    };
    format!("{scheme}://{dir}{location}")
}

/// localhost, loopback, private and link-local addresses.
pub fn is_local(url: &str) -> bool {
    let Some((_, rest)) = url.split_once("://") else {
        return true;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if host.starts_with('[') {
        host.trim_start_matches('[')
            .split(']')
            .next()
            .unwrap_or_default()
    } else {
        host.split(':').next().unwrap_or_default()
    }
    .to_ascii_lowercase();
    if host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
    {
        return true;
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return match ip {
            std::net::IpAddr::V4(v4) => {
                v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_unspecified()
            }
            std::net::IpAddr::V6(v6) => {
                v6.is_loopback()
                    || v6.is_unspecified()
                    || (v6.segments()[0] & 0xfe00) == 0xfc00
                    || (v6.segments()[0] & 0xffc0) == 0xfe80
            }
        };
    }
    false
}

/// HTML → Markdown, without scripts, styles and page chrome.
pub fn markdown(html: &str) -> String {
    let converter = htmd::HtmlToMarkdown::builder()
        .skip_tags(vec![
            "script", "style", "noscript", "svg", "iframe", "nav", "footer", "head",
        ])
        .build();
    let md = converter.convert(html).unwrap_or_default();
    // Collapse runs of blank lines.
    let mut out = String::new();
    let mut blank = 0;
    for line in md.lines() {
        if line.trim().is_empty() {
            blank += 1;
            if blank > 1 {
                continue;
            }
        } else {
            blank = 0;
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out.trim().to_owned()
}

/// A JavaScript app's shell: almost no text, though the HTML is sizeable
/// (a short page with little text is just a short page).
pub fn looks_empty(md: &str, html: &str) -> bool {
    md.split_whitespace().count() < 30 && html.len() > 2000
}

/// At most `max` characters, on a char boundary.
pub fn clip(text: &str, max: usize) -> (String, bool) {
    match text.char_indices().nth(max) {
        Some((i, _)) => (format!("{}\n…(truncated)", &text[..i]), true),
        None => (text.to_owned(), false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn robots_and_urls() {
        let robots = b"User-agent: *\nDisallow: /private/\n";
        assert!(!robots_allow(robots, "https://example.com/private/x"));
        assert!(robots_allow(robots, "https://example.com/docs"));
        assert_eq!(
            robots_url("https://ex.com:8443/a/b?c").as_deref(),
            Some("https://ex.com:8443/robots.txt")
        );
        assert_eq!(join("https://ex.com/a/b", "/c"), "https://ex.com/c");
        assert_eq!(join("https://ex.com/a/b", "c"), "https://ex.com/a/c");
        assert_eq!(join("https://ex.com", "c"), "https://ex.com/c");
        assert_eq!(
            join("https://ex.com/a", "https://other/x"),
            "https://other/x"
        );
    }

    #[test]
    fn local_addresses() {
        for url in [
            "http://localhost:8080/",
            "http://127.0.0.1/",
            "http://10.1.2.3/x",
            "http://192.168.0.1",
            "http://[::1]:80/",
            "http://169.254.169.254/latest",
            "http://db.internal/",
        ] {
            assert!(is_local(url), "{url}");
        }
        for url in ["https://docs.rs/ratatui", "https://8.8.8.8/"] {
            assert!(!is_local(url), "{url}");
        }
    }

    #[test]
    fn html_becomes_markdown() {
        let html = "<html><head><title>T</title><script>evil()</script></head><body><nav>menu</nav><h1>Tabs</h1><p>Use <code>Tabs::new</code> to <a href=\"/x\">render</a>.</p></body></html>";
        let md = markdown(html);
        assert!(md.contains("# Tabs") && md.contains("`Tabs::new`"), "{md}");
        assert!(!md.contains("evil") && !md.contains("menu"), "{md}");
        assert!(looks_empty(
            "Loading",
            &format!("<div id=app></div><script>{}</script>", "x".repeat(3000))
        ));
        assert!(!looks_empty(
            "A short page.",
            "<p>A short page.</p><script>t()</script>"
        ));
        assert_eq!(clip("héllo", 2), ("hé\n…(truncated)".to_owned(), true));
    }
}
