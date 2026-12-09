//! HTML → indexable text. This is index food, not rendering: headings,
//! paragraphs, list items, and code fences survive; chrome (nav, scripts,
//! footers) is dropped. `pre` blocks become ``` fences so the chunker's
//! fence-awareness and BM25 both see real code.

use scraper::{ElementRef, Html, Selector};

pub fn html_to_text(html: &str) -> String {
    html_to_text_without(html, &[])
}

/// [`html_to_text`] that also leaves out every element matching one of the
/// CSS selectors in `drop`.
///
/// The tag list below removes chrome a page marks up as chrome. Some sites
/// put theirs inside `<article>` as ordinary paragraphs — a breadcrumb, a
/// byline block, a "read the original" link — where no tag distinguishes it
/// from the text. Which elements those are is knowledge about one site, so
/// it arrives from that source's manifest entry rather than living here.
///
/// A selector that does not parse is ignored. The manifest refuses those
/// when it is loaded; one reaching this far must not cost a document.
pub fn html_to_text_without(html: &str, drop: &[String]) -> String {
    let doc = Html::parse_document(html);
    let drop: Vec<Selector> = drop
        .iter()
        .filter_map(|selector| Selector::parse(selector).ok())
        .collect();
    let root = ["article", "main", "body"]
        .iter()
        .find_map(|sel| doc.select(&Selector::parse(sel).unwrap()).next());
    let mut out = String::new();
    if let Some(root) = root {
        walk(root, &drop, &mut out);
    }
    collapse_blank_runs(&out)
}

/// The text of the first element matching a CSS selector, whitespace
/// collapsed — a byline, for a feed that names no author itself. `None`
/// when nothing matches or what matches is empty.
pub fn first_text(html: &str, selector: &str) -> Option<String> {
    let selector = Selector::parse(selector).ok()?;
    let doc = Html::parse_document(html);
    let element = doc.select(&selector).next()?;
    let text = element.text().collect::<Vec<_>>().join(" ");
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    (!text.is_empty()).then_some(text)
}

/// Whether a manifest value is usable as a CSS selector: non-blank, and
/// something the selector parser accepts.
pub fn valid_selector(selector: &str) -> bool {
    !selector.trim().is_empty() && Selector::parse(selector).is_ok()
}

const SKIP: &[&str] = &["script", "style", "nav", "header", "footer", "aside", "noscript"];

fn walk(element: ElementRef, drop: &[Selector], out: &mut String) {
    let name = element.value().name();
    if SKIP.contains(&name) || drop.iter().any(|selector| selector.matches(&element)) {
        return;
    }
    match name {
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
            let level = name[1..].parse::<usize>().unwrap_or(1);
            out.push_str("\n\n");
            out.push_str(&"#".repeat(level));
            out.push(' ');
            push_inline_text(element, drop, out);
            out.push_str("\n\n");
        }
        "pre" => {
            out.push_str("\n\n```\n");
            for piece in element.text() {
                out.push_str(piece);
            }
            if !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str("```\n\n");
        }
        "li" => {
            out.push_str("\n- ");
            push_children(element, drop, out);
        }
        "p" | "div" | "section" | "blockquote" | "ul" | "ol" | "table" | "tr" => {
            out.push_str("\n\n");
            push_children(element, drop, out);
            out.push_str("\n\n");
        }
        "br" => out.push('\n'),
        _ => push_children(element, drop, out),
    }
}

/// Children in order: text nodes verbatim, elements recursively.
fn push_children(element: ElementRef, drop: &[Selector], out: &mut String) {
    for child in element.children() {
        if let Some(text) = child.value().as_text() {
            out.push_str(text);
        } else if let Some(child_el) = ElementRef::wrap(child) {
            walk(child_el, drop, out);
        }
    }
}

/// Flattened text only — used for headings, where nested markup is noise.
/// Dropped elements are left out here too: a heading's permalink anchor is
/// as much page furniture as a breadcrumb.
fn push_inline_text(element: ElementRef, drop: &[Selector], out: &mut String) {
    for child in element.children() {
        if let Some(text) = child.value().as_text() {
            out.push_str(text);
        } else if let Some(child_el) = ElementRef::wrap(child)
            && !drop.iter().any(|selector| selector.matches(&child_el))
        {
            push_inline_text(child_el, drop, out);
        }
    }
}

fn collapse_blank_runs(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut blank_run = 0;
    for line in text.lines() {
        let line = line.trim_end();
        if line.trim().is_empty() {
            blank_run += 1;
            if blank_run > 1 {
                continue;
            }
            out.push('\n');
        } else {
            blank_run = 0;
            out.push_str(line);
            out.push('\n');
        }
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn article_beats_body_and_chrome_is_dropped() {
        let html = r#"<html><body>
            <nav>Home | About</nav>
            <article><h1>Title</h1><p>Real content.</p>
              <script>alert(1)</script></article>
            <footer>© nobody</footer>
        </body></html>"#;
        let text = html_to_text(html);
        assert!(text.contains("# Title"));
        assert!(text.contains("Real content."));
        assert!(!text.contains("Home | About"));
        assert!(!text.contains("alert"));
        assert!(!text.contains("nobody"));
    }

    #[test]
    fn pre_blocks_become_fences_and_lists_become_dashes() {
        let html = "<body><article><p>Before</p><pre>let x = 1;\nlet y = 2;</pre>\
                    <ul><li>one</li><li>two</li></ul></article></body>";
        let text = html_to_text(html);
        assert!(text.contains("```\nlet x = 1;\nlet y = 2;\n```"), "{text}");
        assert!(text.contains("- one"));
        assert!(text.contains("- two"));
    }

    /// Chrome that a site writes as ordinary paragraphs inside its article
    /// is indistinguishable by tag; a selector from the manifest names it.
    #[test]
    fn named_elements_are_dropped_and_a_byline_is_read() {
        let html = r##"<body><article>
              <p class="crumb"><a href="../">&larr; All writings</a></p>
              <div class="who"><span class="name">Ada  Lovelace</span><span class="handle">@ada</span></div>
              <h1><a class="anchor" href="#on-engines">#</a>On <em>engines</em></h1>
              <p>The engine weaves algebraic patterns.</p>
              <p class="foot"><a href="https://example.org/1">Read the original &rarr;</a></p>
            </article></body>"##;
        let untouched = html_to_text(html);
        assert!(untouched.contains("All writings") && untouched.contains("@ada"), "{untouched}");

        assert!(untouched.contains("# #On engines"), "{untouched}");
        let drop = [".crumb", ".who", ".foot", ".anchor"].map(String::from);
        assert_eq!(
            html_to_text_without(html, &drop),
            "# On engines\n\nThe engine weaves algebraic patterns."
        );
        assert_eq!(first_text(html, ".name").as_deref(), Some("Ada Lovelace"));
        assert_eq!(first_text(html, ".who").as_deref(), Some("Ada Lovelace @ada"));
        assert_eq!(first_text(html, ".missing"), None);

        // A selector that does not parse drops nothing and reads nothing.
        assert_eq!(html_to_text_without(html, &["[[".to_string()]), untouched);
        assert_eq!(first_text(html, "[["), None);
        assert!(valid_selector(".name") && valid_selector("article > p.foot"));
        assert!(!valid_selector("[[") && !valid_selector("  "));
    }

    #[test]
    fn falls_back_to_body_when_no_article() {
        let text = html_to_text("<html><body><p>Plain page.</p></body></html>");
        assert_eq!(text, "Plain page.");
    }
}
