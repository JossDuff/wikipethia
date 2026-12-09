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
    let mut out = String::new();
    if let Some(root) = article_root(&doc) {
        walk(root, &drop, &mut out);
    }
    collapse_blank_runs(&out)
}

/// The element the article is read from: `<article>`, else `<main>`, else
/// the body. One definition, so the text and the byline are looked for in
/// the same place.
fn article_root(doc: &Html) -> Option<ElementRef<'_>> {
    ["article", "main", "body"]
        .iter()
        .find_map(|sel| doc.select(&Selector::parse(sel).unwrap()).next())
}

/// The article's authors, for a feed that names none itself: the text of
/// every element matching a CSS selector, in page order, each name once,
/// joined with ", ". `None` when nothing matches.
///
/// Every match, not the first. A co-authored article lists each author in
/// its own element, and the block they sit in is usually one of the things
/// dropped from the text — so an author this left out would appear nowhere
/// in the document at all.
///
/// Looked for inside the article root only, so a site header or a "related
/// posts" card above the article cannot supply the name. Elements the text
/// extraction drops are deliberately NOT excluded here: the byline block is
/// exactly where the names are.
pub fn byline(html: &str, selector: &str) -> Option<String> {
    let selector = Selector::parse(selector).ok()?;
    let doc = Html::parse_document(html);
    let mut names: Vec<String> = Vec::new();
    for element in article_root(&doc)?.select(&selector) {
        let text = element.text().collect::<Vec<_>>().join(" ");
        let name = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if !name.is_empty() && !names.contains(&name) {
            names.push(name);
        }
    }
    (!names.is_empty()).then(|| names.join(", "))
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
            // The same drop-aware gathering as a heading: a "Copy" button
            // inside a code block is furniture, not code.
            push_inline_text(element, drop, out);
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
        assert_eq!(byline(html, ".name").as_deref(), Some("Ada Lovelace"));
        assert_eq!(byline(html, ".who").as_deref(), Some("Ada Lovelace @ada"));
        assert_eq!(byline(html, ".missing"), None);

        // A selector that does not parse drops nothing and reads nothing.
        assert_eq!(html_to_text_without(html, &["[[".to_string()]), untouched);
        assert_eq!(byline(html, "[["), None);
        assert!(valid_selector(".name") && valid_selector("article > p.foot"));
        assert!(!valid_selector("[[") && !valid_selector("  "));
    }

    /// Every author, each once, and only from inside the article: the block
    /// the names sit in is usually dropped from the text, so a co-author the
    /// byline missed would be nowhere in the document.
    #[test]
    fn a_byline_names_every_author_once_and_only_from_the_article() {
        let html = r##"<body>
            <div class="card"><span class="name">Someone Else</span></div>
            <article>
              <div class="who"><span class="name">Ada Lovelace</span><span class="name">Charles  Babbage</span></div>
              <p class="by"><a href="#a">Ada Lovelace</a>, <a href="#c">Charles Babbage</a> · 1843</p>
              <p>Notes on the engine.</p>
            </article></body>"##;
        assert_eq!(byline(html, ".name").as_deref(), Some("Ada Lovelace, Charles Babbage"));
        // Two layouts naming the same people are still two people.
        assert_eq!(byline(html, ".name, .by a").as_deref(), Some("Ada Lovelace, Charles Babbage"));
        // The names are read even though their block is dropped from the text.
        let drop = [".who", ".by"].map(String::from);
        assert_eq!(html_to_text_without(html, &drop), "Notes on the engine.");
    }

    #[test]
    fn dropped_elements_are_left_out_of_code_blocks_too() {
        let html = r#"<article><pre><button class="copy">Copy</button><code>let x = 1;</code></pre></article>"#;
        assert!(html_to_text(html).contains("Copylet x = 1;"));
        let text = html_to_text_without(html, &[".copy".to_string()]);
        assert_eq!(text, "```\nlet x = 1;\n```");
    }

    #[test]
    fn falls_back_to_body_when_no_article() {
        let text = html_to_text("<html><body><p>Plain page.</p></body></html>");
        assert_eq!(text, "Plain page.");
    }
}
