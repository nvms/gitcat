use std::collections::{HashMap, HashSet};

use percent_encoding::percent_decode_str;
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd, html};

use crate::highlight;
use crate::view::encode_segment;

/// Where relative links in a README should point. Links resolve to the blob
/// view, or the tree view for directories, and images to the raw route, all at
/// the revision being viewed.
pub struct Links {
    pub blob_base: String,
    pub tree_base: String,
    pub raw_base: String,
    /// Directory of the file being rendered, from the repository root.
    pub dir: String,
}

enum Target {
    Page,
    Image,
}

/// Renders README markdown to HTML.
///
/// The source is a file out of a repository anyone with push access controls,
/// so it is treated as hostile: raw HTML is dropped rather than passed through,
/// and any link scheme other than http, https, or mailto is removed.
pub fn render(source: &str, links: &Links) -> String {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_FOOTNOTES);
    options.insert(Options::ENABLE_TASKLISTS);

    let mut events = Vec::new();
    let mut code: Option<CodeBlock> = None;
    let mut budget = highlight::Budget::default();

    for event in Parser::new_ext(source, options) {
        match event {
            Event::Html(_) | Event::InlineHtml(_) => {}

            Event::Start(Tag::CodeBlock(kind)) => {
                let language = match kind {
                    CodeBlockKind::Fenced(info) => info
                        .split_whitespace()
                        .next()
                        .unwrap_or_default()
                        .to_owned(),
                    CodeBlockKind::Indented => String::new(),
                };
                code = Some(CodeBlock {
                    language,
                    source: String::new(),
                });
            }
            Event::End(TagEnd::CodeBlock) => {
                if let Some(block) = code.take() {
                    events.push(Event::Html(block.into_html(&mut budget).into()));
                }
            }
            Event::Text(text) if code.is_some() => {
                if let Some(block) = code.as_mut() {
                    block.source.push_str(&text);
                }
            }

            Event::Start(Tag::Link {
                link_type,
                dest_url,
                title,
                id,
            }) => events.push(Event::Start(Tag::Link {
                link_type,
                dest_url: sanitize(&dest_url, links, Target::Page).into(),
                title,
                id,
            })),
            Event::Start(Tag::Image {
                link_type,
                dest_url,
                title,
                id,
            }) => events.push(Event::Start(Tag::Image {
                link_type,
                dest_url: sanitize(&dest_url, links, Target::Image).into(),
                title,
                id,
            })),

            other => events.push(other),
        }
    }

    assign_heading_ids(&mut events);

    let mut out = String::new();
    html::push_html(&mut out, events.into_iter());
    out
}

/// Gives headings the ids that `#section` links expect, numbering repeats the
/// way GitHub does. Footnotes get ids from their labels, so those are taken.
fn assign_heading_ids(events: &mut [Event]) {
    let mut used: HashSet<String> = events
        .iter()
        .filter_map(|event| match event {
            Event::Start(Tag::FootnoteDefinition(label)) => Some(label.to_string()),
            _ => None,
        })
        .collect();
    let mut repeats: HashMap<String, usize> = HashMap::new();
    let mut heading = None;
    let mut text = String::new();

    for i in 0..events.len() {
        match &events[i] {
            Event::Start(Tag::Heading { .. }) => {
                heading = Some(i);
                text.clear();
            }
            Event::Text(part) | Event::Code(part) if heading.is_some() => text.push_str(part),
            Event::SoftBreak | Event::HardBreak if heading.is_some() => text.push(' '),
            Event::End(TagEnd::Heading(_)) => {
                let slug = slug(&text);
                let Some(start) = heading.take().filter(|_| !slug.is_empty()) else {
                    continue;
                };

                let mut unique = slug.clone();
                while used.contains(&unique) {
                    let count = repeats.entry(slug.clone()).or_default();
                    *count += 1;
                    unique = format!("{slug}-{count}");
                }
                used.insert(unique.clone());

                if let Event::Start(Tag::Heading { id, .. }) = &mut events[start] {
                    *id = Some(unique.into());
                }
            }
            _ => {}
        }
    }
}

/// Only letters, digits, `-`, and `_` survive, so a heading cannot put markup
/// into the attribute.
fn slug(text: &str) -> String {
    text.trim()
        .to_lowercase()
        .chars()
        .filter_map(|c| match c {
            ' ' => Some('-'),
            c if c.is_alphanumeric() || matches!(c, '-' | '_') => Some(c),
            _ => None,
        })
        .collect()
}

struct CodeBlock {
    language: String,
    source: String,
}

impl CodeBlock {
    /// The only HTML this module emits verbatim. Highlighted output comes from
    /// syntect, which escapes as it goes; the fallback is escaped here.
    fn into_html(self, budget: &mut highlight::Budget) -> String {
        let hint = highlight::Hint::Token(&self.language);
        let body =
            highlight::html(&self.source, hint, budget).unwrap_or_else(|| escape(&self.source));

        format!("<pre><code>{body}</code></pre>")
    }
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

fn sanitize(url: &str, links: &Links, target: Target) -> String {
    let trimmed = url.trim();

    if trimmed.is_empty() || trimmed.starts_with('#') {
        return trimmed.to_owned();
    }

    match scheme_of(trimmed) {
        Some(scheme) => {
            if matches!(scheme.as_str(), "http" | "https" | "mailto") {
                trimmed.to_owned()
            } else {
                String::new()
            }
        }
        None => resolve_relative(trimmed, links, target),
    }
}

/// A URL scheme per RFC 3986: a letter followed by letters, digits, `+`, `-`,
/// or `.`, terminated by a colon. Checked explicitly so `javascript:alert(1)`
/// cannot slip through as a relative path.
fn scheme_of(url: &str) -> Option<String> {
    let (candidate, _) = url.split_once(':')?;

    if candidate.is_empty() || !candidate.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return None;
    }
    if !candidate
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return None;
    }

    Some(candidate.to_ascii_lowercase())
}

/// Protocol-relative URLs (`//host/path`) are dropped - they are absolute in
/// practice and would leave the server. So are paths that climb out of the
/// repository. Segments are decoded before they are looked at and encoded again
/// afterwards, because browsers read `%2e%2e` as `..` and `\` as `/`.
///
/// Only a link written as a directory (`docs/`, `..`) is known to be one here;
/// the blob route redirects the rest.
fn resolve_relative(url: &str, links: &Links, target: Target) -> String {
    if url.starts_with("//") {
        return String::new();
    }

    let (path, suffix) = match url.find(['?', '#']) {
        Some(i) => (&url[..i], &url[i..]),
        None => (url, ""),
    };

    if path.is_empty() {
        return String::new();
    }

    let mut segments: Vec<String> = if path.starts_with('/') {
        Vec::new()
    } else {
        links
            .dir
            .split('/')
            .filter(|part| !part.is_empty())
            .map(encode_segment)
            .collect()
    };
    let mut directory = false;

    for part in path.split('/') {
        let part = percent_decode_str(part).decode_utf8_lossy();
        directory = matches!(part.as_ref(), "" | "." | "..");
        match part.as_ref() {
            "" | "." => continue,
            ".." => {
                if segments.pop().is_none() {
                    return String::new();
                }
            }
            other => segments.push(encode_segment(other)),
        }
    }

    let base = match target {
        Target::Image => &links.raw_base,
        Target::Page if directory => &links.tree_base,
        Target::Page => &links.blob_base,
    };
    if segments.is_empty() {
        return match target {
            Target::Image => String::new(),
            Target::Page => format!("{base}{suffix}"),
        };
    }

    format!("{base}/{}{suffix}", segments.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn links() -> Links {
        Links {
            blob_base: "/demo/blob/main".to_owned(),
            tree_base: "/demo/tree/main".to_owned(),
            raw_base: "/demo/raw/main".to_owned(),
            dir: String::new(),
        }
    }

    fn href_in(dir: &str, url: &str) -> String {
        let links = Links {
            dir: dir.to_owned(),
            ..links()
        };
        let html = render(&format!("[x]({url})"), &links);
        let (_, rest) = html.split_once(r#"href=""#).expect("link");
        rest.split_once('"').expect("closing quote").0.to_owned()
    }

    #[test]
    fn renders_basic_markdown() {
        let html = render("# Title\n\nSome *text*.\n", &links());
        assert!(html.contains(r#"<h1 id="title">Title</h1>"#));
        assert!(html.contains("<em>text</em>"));
    }

    #[test]
    fn drops_raw_html() {
        let html = render("<script>alert(1)</script>\n\nafter\n", &links());
        assert!(!html.contains("<script>"));
        assert!(html.contains("after"));
    }

    #[test]
    fn drops_inline_html() {
        let html = render("text with <img src=x onerror=alert(1)> inline\n", &links());
        assert!(!html.contains("onerror"));
    }

    #[test]
    fn strips_dangerous_schemes() {
        for source in [
            "[click](javascript:alert(1))",
            "[click](JaVaScRiPt:alert(1))",
            "[click](data:text/html;base64,PHNjcmlwdD4=)",
            "[click](vbscript:msgbox)",
        ] {
            let html = render(source, &links());
            assert!(html.contains(r#"href="""#), "{source} -> {html}");
        }
    }

    #[test]
    fn keeps_safe_absolute_links() {
        let html = render("[x](https://example.com/a)", &links());
        assert!(html.contains(r#"href="https://example.com/a""#));
    }

    #[test]
    fn rewrites_relative_links_and_images() {
        let html = render(
            "[docs](./docs/guide.md)\n\n![logo](assets/logo.png)",
            &links(),
        );
        assert!(html.contains(r#"href="/demo/blob/main/docs/guide.md""#));
        assert!(html.contains(r#"src="/demo/raw/main/assets/logo.png""#));
    }

    #[test]
    fn refuses_relative_links_that_escape_the_repository() {
        let html = render("[up](../../etc/passwd)", &links());
        assert!(html.contains(r#"href="""#), "{html}");
    }

    #[test]
    fn resolves_links_from_a_subdirectory() {
        for (url, expected) in [
            ("other.md", "/demo/blob/main/docs/api/other.md"),
            ("../guide.md#setup", "/demo/blob/main/docs/guide.md#setup"),
            ("../../README.md", "/demo/blob/main/README.md"),
            ("/src/lib.rs", "/demo/blob/main/src/lib.rs"),
            ("my%20file.md", "/demo/blob/main/docs/api/my%20file.md"),
        ] {
            assert_eq!(href_in("docs/api", url), expected, "{url}");
        }
    }

    #[test]
    fn directory_links_go_to_the_tree_view() {
        for (url, expected) in [
            ("img/", "/demo/tree/main/docs/img"),
            ("../src/", "/demo/tree/main/src"),
            (".", "/demo/tree/main/docs"),
            ("..", "/demo/tree/main"),
            ("/", "/demo/tree/main"),
        ] {
            assert_eq!(href_in("docs", url), expected, "{url}");
        }
    }

    #[test]
    fn disguised_parent_segments_cannot_escape() {
        for url in ["../../x", "/../x", "%2e%2e/%2E./x", "../.%2e/x"] {
            assert_eq!(href_in("docs", url), "", "{url}");
        }
        assert_eq!(
            href_in("docs", r"a\\..\\..\\..\\x"),
            "/demo/blob/main/docs/a%5C..%5C..%5C..%5Cx"
        );
        assert_eq!(
            href_in("docs", "%252e%252e/x"),
            "/demo/blob/main/docs/%252e%252e/x"
        );
    }

    #[test]
    fn headings_get_unique_ids() {
        let html = render(
            "# Getting `started`, now!\n\n## Setup\n\n## Setup\n\n## Setup-1\n\n## ***\n\n## Note\n\nx[^note]\n\n[^note]: y\n",
            &links(),
        );
        for id in [
            "getting-started-now",
            "setup",
            "setup-1",
            "setup-1-1",
            "note-1",
        ] {
            let attribute = format!(r#" id="{id}">"#);
            assert_eq!(html.matches(&attribute).count(), 1, "{id}: {html}");
        }
    }

    #[test]
    fn heading_ids_cannot_carry_markup() {
        let html = render(
            "# a\" onclick=\"alert(1) &quot;><script>x</script>\n",
            &links(),
        );
        assert!(html.contains(r#"<h1 id="a-onclickalert1-x">"#), "{html}");
        assert!(!html.contains("<script"));
    }

    #[test]
    fn keeps_fragment_links() {
        let html = render("[section](#usage)", &links());
        assert!(html.contains(r##"href="#usage""##));
    }
}
