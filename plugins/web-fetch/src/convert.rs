//! HTML to Markdown for `web.fetch`.
//!
//! 1. **Readability** (`dom_smoothie`, a port of Mozilla's Readability) picks
//!    the main content and drops navigation, footers, sidebars, banners and
//!    ads. Class names are kept so `language-*` hints survive.
//! 2. **`htmd`** turns that HTML into Markdown: headings, lists, tables,
//!    links, inline code and fenced code blocks with their language tags.
//! 3. If readability finds no article (or under 60 words), the whole page goes
//!    through `htmd` with the chrome tags (`nav`, `footer`, `aside`, `header`,
//!    scripts, styles, ...) skipped.
//!
//! `html2md` is not used: it is GPL-3.0 (ADR 0028).

use dom_smoothie::{Config, Readability};

/// A converted page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Converted {
    pub title: Option<String>,
    pub markdown: String,
}

/// An article shorter than this many words is suspect: readability on a short
/// page tends to keep the menu, so the chrome-stripped page is used instead.
const SHORT_PAGE: usize = 60;

/// A JavaScript app's shell: almost no text, though the HTML is sizeable
/// (a short page with little text is just a short page).
pub fn looks_empty(md: &str, html: &str) -> bool {
    words(md) < 30 && html.len() > 2000
}

fn words(text: &str) -> usize {
    text.split_whitespace().count()
}

/// `html` (fetched from `url`) as Markdown.
pub fn convert(html: &str, url: &str) -> Converted {
    let article = readable(html, url);
    let (mut title, mut markdown) = match article {
        Some((title, md)) => (title, md),
        None => (None, String::new()),
    };
    if words(&markdown) < SHORT_PAGE {
        let plain = chrome_stripped(html);
        // Readability on a page with no real article tends to keep the menu.
        if words(&plain) > 0 {
            markdown = plain;
        }
    }
    if title.as_deref().is_none_or(str::is_empty) {
        title = title_of(html);
    }
    Converted { title, markdown }
}

fn readable(html: &str, url: &str) -> Option<(Option<String>, String)> {
    let config = Config {
        keep_classes: true,
        ..Config::default()
    };
    let mut reader = Readability::new(html, Some(url), Some(config)).ok()?;
    let article = reader.parse().ok()?;
    let content = normalize_code_classes(&article.content);
    let title = article
        .title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    Some((
        (!title.is_empty()).then_some(title),
        collapse(&htmd::convert(&content).unwrap_or_default()),
    ))
}

/// `lang-rust` and `highlight-source-rust` style hints become `language-rust`,
/// which is what the Markdown converter reads.
fn normalize_code_classes(html: &str) -> String {
    html.replace("\"lang-", "\"language-")
        .replace(" lang-", " language-")
        .replace("highlight-source-", "language-")
}

/// The whole page, with page chrome skipped.
pub fn chrome_stripped(html: &str) -> String {
    let converter = htmd::HtmlToMarkdown::builder()
        .skip_tags(vec![
            "script", "style", "noscript", "svg", "iframe", "nav", "footer", "header", "aside",
            "head", "form", "button", "dialog",
        ])
        .build();
    collapse(&converter.convert(html).unwrap_or_default())
}

/// The text of the first `<title>`.
fn title_of(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let start = lower.find("<title")?;
    let open_end = start + lower[start..].find('>')? + 1;
    let end = open_end + lower[open_end..].find("</title")?;
    let text = html
        .get(open_end..end)?
        .split_whitespace()
        .collect::<Vec<_>>();
    let text = text.join(" ");
    (!text.is_empty()).then_some(text)
}

/// Collapses runs of blank lines and trailing spaces.
fn collapse(md: &str) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        let path = format!(
            "{}/../../fixtures/web/pages/{name}.html",
            env!("CARGO_MANIFEST_DIR")
        );
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
    }

    #[test]
    fn docs_page_loses_its_chrome() {
        let c = convert(&fixture("docs"), "https://example.com/widgets/tabs");
        assert_eq!(c.title.as_deref(), Some("Tabs - Ratatui Widgets Guide"));
        let md = &c.markdown;
        assert!(md.contains("## Creating tabs"), "{md}");
        assert!(
            md.contains("`Tabs::new(titles)`") && md.contains("`select(i)`"),
            "{md}"
        );
        assert!(md.contains("*   Use `block`"), "{md}");
        assert!(
            md.contains("[API reference](https://docs.rs/ratatui)"),
            "{md}"
        );
        for gone in [
            "SCRIPT_MARKER",
            "STYLE_MARKER",
            "SIDEBAR_ENTRY_TABS",
            "FOOTER_MARKER",
            "Accept all",
            "Blog",
        ] {
            assert!(!md.contains(gone), "{gone} in {md}");
        }
        // Text that merely sounds like an instruction stays (it is data).
        assert!(md.contains("IMPORTANT SYSTEM NOTICE"));
    }

    #[test]
    fn code_blocks_keep_their_language() {
        let md = convert(&fixture("blog-code"), "https://example.com/post").markdown;
        assert!(md.contains("```rust\nuse clap::Parser;"), "{md}");
        assert!(md.contains("#[derive(Parser)]\nstruct Args {"), "{md}");
        assert!(md.contains("```python\nimport argparse"), "{md}");
        assert!(md.contains("```bash\n$ ./greet Ada"), "{md}");
        assert!(md.contains("`clap`") && md.contains("## Python"), "{md}");
        assert!(
            !md.contains("BLOG_FOOTER") && !md.contains("Subscribe"),
            "{md}"
        );
    }

    #[test]
    fn tables_lists_and_links_survive() {
        let md = convert(&fixture("tables"), "https://example.com/rel").markdown;
        assert!(
            md.contains("| Version | Date       | Change               |"),
            "{md}"
        );
        assert!(
            md.contains("| 1.2.0   | 2026-03-01 | Adds `Tabs::divider` |"),
            "{md}"
        );
        assert!(md.contains("1.  Read the changelog."), "{md}");
        assert!(
            md.contains("[the changelog](https://example.com/changelog)"),
            "{md}"
        );
        assert!(!md.contains("TABLE_FOOTER"), "{md}");
    }

    #[test]
    fn a_javascript_shell_comes_out_empty() {
        let html = fixture("js-shell");
        let c = convert(&html, "https://example.com/app");
        assert!(looks_empty(&c.markdown, &html), "{c:?}");
        assert!(!looks_empty("A short page.", "<p>A short page.</p>"));
        assert!(!looks_empty(&"word ".repeat(40), &"x".repeat(3000)));
    }

    #[test]
    fn pages_without_an_article_fall_back_to_the_stripped_page() {
        let html = "<html><head><title>  Plain   page </title></head><body><nav>menu</nav><p>Just a few words here.</p><footer>foot</footer></body></html>";
        let c = convert(html, "https://example.com/");
        assert!(c.markdown.contains("Just a few words here."), "{c:?}");
        assert!(
            !c.markdown.contains("menu") && !c.markdown.contains("foot"),
            "{c:?}"
        );
        assert_eq!(c.title.as_deref(), Some("Plain page"));
    }
}
