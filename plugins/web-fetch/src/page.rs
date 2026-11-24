//! Page helpers independent of WASM: robots.txt and URL joins.

/// `scheme://authority/robots.txt` for `url`.
pub fn robots_url(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    Some(format!("{scheme}://{authority}/robots.txt"))
}

/// Whether robots.txt lets `agent` fetch `url` (an unreadable file allows).
pub fn robots_allow(robots: &[u8], agent: &str, url: &str) -> bool {
    match texting_robots::Robot::new(agent, robots) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn robots_and_urls() {
        let robots = b"User-agent: *\nDisallow: /private/\n";
        assert!(!robots_allow(
            robots,
            "PDH-fetch",
            "https://example.com/private/x"
        ));
        assert!(robots_allow(
            robots,
            "PDH-fetch",
            "https://example.com/docs"
        ));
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
        assert_eq!(join("http://ex.com/a", "//ex.com/b"), "http://ex.com/b");
    }
}
