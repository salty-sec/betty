//! Turning an HTML page into readable, Markdown-like text.
//!
//! A model reading a web page wants what a person would read: the headings, paragraphs, lists, code and tables of
//! the page's main content, with links it can follow. It does not want scripts, styles, menus, cookie banners,
//! sidebars and footers, which on many pages outweigh the content and would fill the model's context with noise.
//!
//! The work happens in three steps:
//!
//! 1. The page is parsed the way a browser parses it (html5ever, through the `scraper` crate), so broken markup still
//!    gives a sensible tree.
//! 2. The main content is picked, in the spirit of the "reader view" in browsers: an explicit `<main>` element, a
//!    single `<article>`, or else the element that holds most of the page's paragraph text. Parts that are almost
//!    never content are left out: navigation, headers and footers outside an article, sidebars, hidden elements, and
//!    elements whose class or id names them as menus, banners and the like. That last guess, by class name, is
//!    dropped again for a page where it would remove most of the text.
//! 3. What is left is written out as Markdown-like text: `#` headings, paragraphs, `-` and `1.` lists, `>` quotes,
//!    fenced code blocks, `|` tables, and links as `[text](url)` with addresses made absolute.
//!
//! Nothing here runs scripts or fetches anything: a page that builds its content with JavaScript comes out nearly
//! empty, and the tool says so.

use ego_tree::{NodeId, NodeRef};
use regex::Regex;
use reqwest::Url;
use scraper::{Html, Node, node::Element};
use std::{collections::HashMap, sync::LazyLock};

/// How deep the walk over the page's elements goes before it stops building structure and just takes the text.
/// Pages nested thousands of levels deep (broken or hostile ones) would otherwise use up the stack.
const MAX_DEPTH: usize = 400;

/// A page turned into text.
#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    /// The page's `<title>`, if it has one.
    pub title: Option<String>,
    /// The readable text.
    pub text: String,
}

/// Turn an HTML document into readable text. `url` is the page's own address, used to make links absolute.
pub fn to_text(html: &str, url: &Url) -> Page {
    let doc = Html::parse_document(html);
    let root = doc.tree.root();
    let title = find_element(root, "title")
        .map(|t| collapse(&flat_text(t)))
        .filter(|t| !t.is_empty());
    let base = find_element(root, "base")
        .and_then(|b| element(b).and_then(|e| e.attr("href")))
        .and_then(|h| url.join(h.trim()).ok())
        .unwrap_or_else(|| url.clone());
    let body = find_element(root, "body").unwrap_or(root);

    // Measure the visible text with and without the guess by class name, and keep the guess only when it leaves at
    // least a quarter of the text: a site whose content sits in a wrapper with a class like "has-sidebar" would
    // otherwise come out empty. (A cookie banner or a share bar can easily be half of a short page's words, so the
    // bar can't be set much higher.)
    let with_classes = measure_tree(body, true);
    let without_classes = measure_tree(body, false);
    let len = |m: &HashMap<NodeId, usize>| m.get(&body.id()).copied().unwrap_or(0);
    let use_classes = len(&with_classes) * 4 >= len(&without_classes);
    let lens = if use_classes { with_classes } else { without_classes };

    let main = pick_main(body, &lens);
    let mut text = render(main, &base, use_classes);
    if text.trim().is_empty() && main.id() != body.id() {
        text = render(body, &base, false);
    }
    Page { title, text }
}

fn element<'a>(node: NodeRef<'a, Node>) -> Option<&'a Element> {
    node.value().as_element()
}

fn name_of(node: NodeRef<'_, Node>) -> &str {
    element(node).map(|e| e.name()).unwrap_or("")
}

/// The first element with this name, in document order.
fn find_element<'a>(root: NodeRef<'a, Node>, name: &str) -> Option<NodeRef<'a, Node>> {
    root.descendants().find(|n| name_of(*n) == name)
}

/// All the text under a node, as it is (no structure, nothing dropped but scripts and styles).
fn flat_text(node: NodeRef<'_, Node>) -> String {
    let mut out = String::new();
    for n in node.descendants() {
        if let Node::Text(t) = n.value()
            && !n.ancestors().any(|a| matches!(name_of(a), "script" | "style"))
        {
            out.push_str(t);
            out.push(' ');
        }
    }
    out
}

/// Text with every run of whitespace turned into one space, and trimmed.
fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The number of characters a person would read in this text (whitespace runs count as one).
fn visible_len(text: &str) -> usize {
    text.split_whitespace().map(|w| w.chars().count() + 1).sum()
}

/// Elements that never hold readable content.
fn never_content(name: &str) -> bool {
    matches!(
        name,
        "script"
            | "style"
            | "noscript"
            | "template"
            | "svg"
            | "math"
            | "iframe"
            | "object"
            | "embed"
            | "canvas"
            | "video"
            | "audio"
            | "map"
            | "head"
            | "title"
            | "meta"
            | "link"
            | "button"
            | "input"
            | "select"
            | "option"
            | "textarea"
            | "dialog"
    )
}

/// Class and id names that mark an element as a menu, banner or the like: one of the words below, with at most one
/// word before and one after it ("site-footer", "nav-links", "cookie-notice"). A longer name such as
/// "main-with-sidebar" is left alone, since it more likely describes the content's own wrapper.
static BOILERPLATE_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:[a-z0-9]+[-_])?(?:nav|navbar|navigation|menu|menubar|sidebar|side-bar|footer|breadcrumbs?|cookies?|consent|gdpr|share|sharing|social|advert|advertisement|ads?|promo|newsletter|popup|modal|related|skip-link|skiplink)(?:[-_][a-z0-9]+)?$",
    )
    .expect("the boilerplate pattern is valid")
});

/// The element is boilerplate or hidden, so it is left out (with everything in it).
fn left_out(node: NodeRef<'_, Node>, el: &Element, use_classes: bool) -> bool {
    let name = el.name();
    if never_content(name) {
        return true;
    }
    if matches!(name, "html" | "body" | "main" | "article") {
        return false;
    }
    if el.attr("hidden").is_some() || el.attr("aria-hidden").is_some_and(|v| v.eq_ignore_ascii_case("true")) {
        return true;
    }
    if let Some(style) = el.attr("style") {
        let style: String = style
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
            .to_lowercase();
        if style.contains("display:none") || style.contains("visibility:hidden") {
            return true;
        }
    }
    match name {
        "nav" | "aside" => return true,
        // A page's own header and footer are boilerplate; an article's header holds its title and byline.
        "header" | "footer" if !node.ancestors().any(|a| matches!(name_of(a), "article" | "main")) => return true,
        _ => {}
    }
    if let Some(role) = el.attr("role")
        && matches!(
            role.trim().to_ascii_lowercase().as_str(),
            "navigation" | "banner" | "contentinfo" | "complementary" | "search" | "dialog" | "alertdialog"
        )
    {
        return true;
    }
    if use_classes {
        let id = el.id().into_iter();
        // A wrapper that holds the page's marked main content or an article is never boilerplate, whatever its name
        // says ("nav-layout" around everything, say).
        if el.classes().chain(id).any(|c| BOILERPLATE_NAME.is_match(c))
            && !node
                .descendants()
                .skip(1)
                .any(|d| matches!(name_of(d), "main" | "article"))
        {
            return true;
        }
    }
    false
}

/// The visible text length of every element that isn't left out, keyed by its node id.
fn measure_tree(root: NodeRef<'_, Node>, use_classes: bool) -> HashMap<NodeId, usize> {
    let mut lens = HashMap::new();
    measure(root, 0, use_classes, &mut lens);
    lens
}

fn measure(node: NodeRef<'_, Node>, depth: usize, use_classes: bool, lens: &mut HashMap<NodeId, usize>) -> usize {
    match node.value() {
        Node::Text(t) => visible_len(t),
        Node::Element(el) => {
            if left_out(node, el, use_classes) {
                return 0;
            }
            let len = if depth > MAX_DEPTH {
                visible_len(&flat_text(node))
            } else {
                node.children().map(|c| measure(c, depth + 1, use_classes, lens)).sum()
            };
            lens.insert(node.id(), len);
            len
        }
        Node::Document | Node::Fragment => node.children().map(|c| measure(c, depth + 1, use_classes, lens)).sum(),
        _ => 0,
    }
}

/// Pick the element that holds the page's main content: `<main>`, a single `<article>`, or the element that holds
/// most of the paragraph text, as long as it holds enough of the page's text that little of value is lost. Otherwise
/// the whole body.
fn pick_main<'a>(body: NodeRef<'a, Node>, lens: &HashMap<NodeId, usize>) -> NodeRef<'a, Node> {
    let total = lens.get(&body.id()).copied().unwrap_or(0);
    let len_of = |n: &NodeRef<'_, Node>| lens.get(&n.id()).copied().unwrap_or(0);
    let enough = |len: usize| len >= 200 || len * 10 >= total * 3;
    let visible: Vec<NodeRef<'a, Node>> = body.descendants().filter(|n| lens.contains_key(&n.id())).collect();

    let mains = visible.iter().filter(|n| {
        name_of(**n) == "main"
            || element(**n)
                .and_then(|e| e.attr("role"))
                .is_some_and(|r| r.eq_ignore_ascii_case("main"))
    });
    if let Some(best) = mains.max_by_key(|n| len_of(n))
        && enough(len_of(best))
    {
        return *best;
    }

    let articles: Vec<_> = visible
        .iter()
        .filter(|n| name_of(**n) == "article" && !n.ancestors().any(|a| name_of(a) == "article"))
        .collect();
    if let [only] = articles.as_slice() {
        if len_of(only) * 10 >= total * 3 {
            return **only;
        }
    } else if !articles.is_empty() {
        // Several articles side by side (a list of posts): the whole body is the content.
        return body;
    }

    // Score each element by the paragraph text directly under it (and half of what is under its children), the way
    // reader views find the main column of an unmarked page.
    let mut scores: HashMap<NodeId, usize> = HashMap::new();
    for p in visible.iter().filter(|n| matches!(name_of(**n), "p" | "pre")) {
        let len = len_of(p);
        if len < 25 {
            continue;
        }
        if let Some(parent) = p.parent() {
            *scores.entry(parent.id()).or_default() += len;
            if let Some(grand) = parent.parent() {
                *scores.entry(grand.id()).or_default() += len / 2;
            }
        }
    }
    let best = visible
        .iter()
        .filter(|n| scores.contains_key(&n.id()))
        .max_by_key(|n| scores[&n.id()]);
    match best {
        Some(best) if len_of(best) * 2 >= total => *best,
        _ => body,
    }
}

/// Write `root` and everything in it as text.
fn render(root: NodeRef<'_, Node>, base: &Url, use_classes: bool) -> String {
    let mut w = Writer::new(base, use_classes);
    w.node(root, 0);
    w.out.finish()
}

/// Names of elements that start a block of their own.
fn is_block(name: &str) -> bool {
    matches!(
        name,
        "p" | "div"
            | "section"
            | "article"
            | "main"
            | "header"
            | "footer"
            | "figure"
            | "figcaption"
            | "address"
            | "center"
            | "details"
            | "summary"
            | "fieldset"
            | "legend"
            | "form"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "ul"
            | "ol"
            | "li"
            | "dl"
            | "dt"
            | "dd"
            | "table"
            | "tr"
            | "td"
            | "th"
            | "blockquote"
            | "pre"
            | "hr"
    )
}

/// Turns the tree into text.
struct Writer<'b> {
    out: Out,
    base: &'b Url,
    use_classes: bool,
    /// The lists being written, innermost last: the next number for an ordered list, None for a bulleted one.
    lists: Vec<Option<u64>>,
}

impl<'b> Writer<'b> {
    fn new(base: &'b Url, use_classes: bool) -> Self {
        Writer {
            out: Out::default(),
            base,
            use_classes,
            lists: Vec::new(),
        }
    }

    fn children(&mut self, node: NodeRef<'_, Node>, depth: usize) {
        for c in node.children() {
            self.node(c, depth + 1);
        }
    }

    fn node(&mut self, node: NodeRef<'_, Node>, depth: usize) {
        match node.value() {
            Node::Text(t) => self.out.text(t),
            Node::Element(el) => {
                if left_out(node, el, self.use_classes) {
                    return;
                }
                if depth > MAX_DEPTH {
                    self.out.text(&flat_text(node));
                    return;
                }
                self.element(node, el, depth);
            }
            Node::Document | Node::Fragment => self.children(node, depth),
            _ => {}
        }
    }

    fn element(&mut self, node: NodeRef<'_, Node>, el: &Element, depth: usize) {
        let name = el.name();
        match name {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                let level = usize::from(name.as_bytes()[1] - b'0');
                let text = self.inline(node, depth);
                if !text.is_empty() {
                    self.out.block();
                    self.out.word(&format!("{} {text}", "#".repeat(level)));
                    self.out.block();
                }
            }
            "br" => self.out.line_break(),
            "hr" => {
                self.out.block();
                self.out.word("---");
                self.out.block();
            }
            "ul" | "ol" | "menu" => {
                let start = el.attr("start").and_then(|s| s.trim().parse().ok()).unwrap_or(1);
                self.lists.push((name == "ol").then_some(start));
                self.out.block();
                self.children(node, depth);
                self.out.block();
                self.lists.pop();
            }
            "li" => {
                let marker = match self.lists.last_mut() {
                    Some(Some(n)) => {
                        let m = format!("{n}. ");
                        *n += 1;
                        m
                    }
                    _ => "- ".to_string(),
                };
                self.out.line();
                self.out.push_prefix(" ".repeat(marker.len()), Some(marker));
                self.children(node, depth);
                self.out.pop_prefix();
                self.out.line();
            }
            "blockquote" => {
                self.out.block();
                self.out.push_prefix("> ".into(), None);
                self.children(node, depth);
                self.out.pop_prefix();
                self.out.block();
            }
            "dd" => {
                self.out.line();
                self.out.push_prefix("  ".into(), None);
                self.children(node, depth);
                self.out.pop_prefix();
                self.out.line();
            }
            "dt" | "tr" => {
                self.out.line();
                self.children(node, depth);
                self.out.line();
            }
            "pre" => self.pre(node, el),
            "code" | "kbd" | "samp" | "tt" => {
                let text = collapse(&flat_text(node));
                if !text.is_empty() {
                    self.out.space_if(starts_with_space(node));
                    let ticks = if text.contains('`') { "``" } else { "`" };
                    self.out.word(&format!("{ticks}{text}{ticks}"));
                    self.out.space_if(ends_with_space(node));
                }
            }
            "a" => self.link(node, el, depth),
            "img" => {
                let alt = el.attr("alt").map(collapse).unwrap_or_default();
                if !alt.is_empty() {
                    self.out.word(&format!("[image: {alt}]"));
                }
            }
            "table" => self.table(node, el, depth),
            _ if is_block(name) => {
                self.out.block();
                self.children(node, depth);
                self.out.block();
            }
            _ => self.children(node, depth),
        }
    }

    /// The text of a node written on one line (links and code kept), for headings, link texts and table cells.
    fn inline(&self, node: NodeRef<'_, Node>, depth: usize) -> String {
        let mut sub = Writer::new(self.base, self.use_classes);
        sub.children(node, depth);
        collapse(&sub.out.finish())
    }

    /// A link's address, made absolute; None for links that go nowhere a reader could follow (a place on the same
    /// page, a script).
    fn href(&self, el: &Element) -> Option<Url> {
        let href = el.attr("href")?.trim();
        if href.is_empty() || href.starts_with('#') || href.to_ascii_lowercase().starts_with("javascript:") {
            return None;
        }
        let url = self.base.join(href).ok()?;
        matches!(url.scheme(), "http" | "https" | "mailto" | "ftp").then_some(url)
    }

    fn link(&mut self, node: NodeRef<'_, Node>, el: &Element, depth: usize) {
        let target = self.href(el);
        // A link wrapped around whole blocks (a card with a heading and a paragraph): write the blocks, then the
        // address after them.
        let holds_blocks = node.descendants().skip(1).any(|d| is_block(name_of(d)));
        if holds_blocks {
            self.children(node, depth);
            if let Some(url) = target {
                self.out.word(&format!("[link]({url})"));
            }
            return;
        }
        let text = self.inline(node, depth);
        if text.is_empty() {
            return;
        }
        self.out.space_if(starts_with_space(node));
        match target {
            Some(url) if text == url.as_str() || url.as_str().ends_with(&text) && text.contains('.') => {
                self.out.word(url.as_str())
            }
            Some(url) => self.out.word(&format!("[{}]({url})", text.replace(']', "\\]"))),
            None => self.out.word(&text),
        }
        self.out.space_if(ends_with_space(node));
    }

    fn pre(&mut self, node: NodeRef<'_, Node>, el: &Element) {
        let mut raw = String::new();
        for n in node.descendants() {
            match n.value() {
                Node::Text(t) => raw.push_str(t),
                Node::Element(e) if e.name() == "br" => raw.push('\n'),
                _ => {}
            }
        }
        if raw.trim().is_empty() {
            return;
        }
        let lang = std::iter::once(el)
            .chain(node.descendants().filter_map(element).filter(|e| e.name() == "code"))
            .flat_map(|e| e.classes())
            .find_map(|c| c.strip_prefix("language-").or_else(|| c.strip_prefix("lang-")))
            .unwrap_or("")
            .to_string();
        let raw = raw.trim_end().trim_start_matches(['\n', '\r']);
        let fence = if raw.contains("```") { "````" } else { "```" };
        self.out.block();
        self.out.raw_line(&format!("{fence}{lang}"));
        for line in raw.lines() {
            self.out.raw_line(line.trim_end());
        }
        self.out.raw_line(fence);
        self.out.block();
    }

    fn table(&mut self, node: NodeRef<'_, Node>, el: &Element, depth: usize) {
        let rows: Vec<NodeRef<'_, Node>> = table_rows(node);
        // A table used to lay out a page rather than to hold data: nested tables, a presentation role, or a single
        // column. Its cells are written as ordinary blocks.
        let layout = el.attr("role").is_some_and(|r| r == "presentation" || r == "none")
            || node.descendants().skip(1).any(|d| name_of(d) == "table")
            || rows.iter().all(|r| cells_of(*r).len() <= 1);
        if layout {
            self.out.block();
            self.children(node, depth);
            self.out.block();
            return;
        }
        self.out.block();
        if let Some(caption) = node.children().find(|c| name_of(*c) == "caption") {
            let text = self.inline(caption, depth);
            if !text.is_empty() {
                self.out.raw_line(&text);
            }
        }
        for (i, row) in rows.iter().enumerate() {
            let cells = cells_of(*row);
            let texts: Vec<String> = cells
                .iter()
                .map(|c| self.inline(*c, depth + 1).replace('|', "\\|"))
                .collect();
            if texts.iter().all(String::is_empty) {
                continue;
            }
            self.out.raw_line(&format!("| {} |", texts.join(" | ")));
            let header =
                cells.iter().all(|c| name_of(*c) == "th") || row.parent().is_some_and(|p| name_of(p) == "thead");
            if i == 0 && header {
                self.out.raw_line(&format!("|{}", " --- |".repeat(texts.len())));
            }
        }
        self.out.block();
    }
}

/// A row's cells, header and data alike.
fn cells_of<'a>(row: NodeRef<'a, Node>) -> Vec<NodeRef<'a, Node>> {
    row.children().filter(|c| matches!(name_of(*c), "td" | "th")).collect()
}

/// A table's rows, in order, whether or not they sit in `thead`, `tbody` or `tfoot`.
fn table_rows<'a>(table: NodeRef<'a, Node>) -> Vec<NodeRef<'a, Node>> {
    let mut rows = Vec::new();
    for child in table.children() {
        match name_of(child) {
            "tr" => rows.push(child),
            "thead" | "tbody" | "tfoot" => rows.extend(child.children().filter(|r| name_of(*r) == "tr")),
            _ => {}
        }
    }
    rows
}

fn first_text<'a>(node: NodeRef<'a, Node>) -> Option<&'a str> {
    node.descendants()
        .find_map(|n| n.value().as_text().map(|t| &**t).filter(|t| !t.is_empty()))
}

fn last_text<'a>(node: NodeRef<'a, Node>) -> Option<&'a str> {
    node.descendants()
        .filter_map(|n| n.value().as_text().map(|t| &**t).filter(|t| !t.is_empty()))
        .last()
}

/// The element's text starts with whitespace, so a space goes before it (`foo<a> bar</a>` reads "foo bar").
fn starts_with_space(node: NodeRef<'_, Node>) -> bool {
    first_text(node).is_some_and(|t| t.starts_with(char::is_whitespace))
}

fn ends_with_space(node: NodeRef<'_, Node>) -> bool {
    last_text(node).is_some_and(|t| t.ends_with(char::is_whitespace))
}

/// The text being written, with the bookkeeping for blank lines, spaces between words, and the prefixes that quotes
/// and lists put at the start of each line.
#[derive(Default)]
struct Out {
    buf: String,
    /// Line prefixes, outermost first: "> " for a quote, spaces for a list item's indent.
    prefixes: Vec<String>,
    /// A list item's marker ("- ", "3. "), written in place of the prefix at this index on the item's first line.
    marker: Option<(usize, String)>,
    /// Line breaks owed before the next word: 1 for a new line, 2 for a blank line between blocks.
    newlines: usize,
    /// A space is owed before the next word.
    space: bool,
    /// Something has been written.
    started: bool,
}

impl Out {
    fn block(&mut self) {
        self.newlines = 2;
    }
    fn line(&mut self) {
        self.newlines = self.newlines.max(1);
    }
    fn line_break(&mut self) {
        if self.started {
            self.newlines = (self.newlines + 1).min(2);
        }
    }
    fn space_if(&mut self, yes: bool) {
        if yes {
            self.space = true;
        }
    }
    fn push_prefix(&mut self, prefix: String, marker: Option<String>) {
        if let Some(m) = marker {
            self.marker = Some((self.prefixes.len(), m));
        }
        self.prefixes.push(prefix);
    }
    fn pop_prefix(&mut self) {
        self.prefixes.pop();
        if self.marker.as_ref().is_some_and(|(i, _)| *i >= self.prefixes.len()) {
            self.marker = None;
        }
    }

    /// Write the owed line breaks and the new line's prefix, if a new line is due (or `force`d).
    fn start_line(&mut self, force: bool) -> bool {
        let owed = if force { self.newlines.max(1) } else { self.newlines };
        if self.started && owed == 0 {
            return false;
        }
        if self.started {
            for i in 0..owed {
                if i > 0 {
                    let blank: String = self.prefixes.concat();
                    self.buf.push_str(blank.trim_end());
                }
                self.buf.push('\n');
            }
        }
        for (i, p) in self.prefixes.iter().enumerate() {
            match &self.marker {
                Some((mi, m)) if *mi == i => self.buf.push_str(m),
                _ => self.buf.push_str(p),
            }
        }
        self.marker = None;
        self.newlines = 0;
        self.space = false;
        true
    }

    /// Write one word (or a token such as a link that must stay whole).
    fn word(&mut self, word: &str) {
        if word.is_empty() {
            return;
        }
        let fresh = self.start_line(false);
        if !fresh && self.space {
            self.buf.push(' ');
        }
        self.buf.push_str(word);
        self.space = false;
        self.started = true;
    }

    /// Write running text, with whitespace collapsed the way a browser shows it.
    fn text(&mut self, text: &str) {
        if text.starts_with(char::is_whitespace) {
            self.space = true;
        }
        for (i, w) in text.split_whitespace().enumerate() {
            if i > 0 {
                self.space = true;
            }
            self.word(w);
        }
        if text.ends_with(char::is_whitespace) {
            self.space = true;
        }
    }

    /// Write a whole line as it is (code, table rows), on a line of its own.
    fn raw_line(&mut self, line: &str) {
        self.start_line(true);
        self.buf.push_str(line);
        if line.is_empty() {
            // A blank line inside a code block must not keep a quote's or list's trailing space.
            let trimmed = self.buf.trim_end_matches(' ').len();
            self.buf.truncate(trimmed);
        }
        self.started = true;
        self.space = false;
    }

    fn finish(self) -> String {
        let mut text = self.buf;
        let end = text.trim_end().len();
        text.truncate(end);
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn convert(html: &str) -> Page {
        to_text(html, &Url::parse("https://example.com/docs/page.html").unwrap())
    }

    #[test]
    fn headings_paragraphs_and_links() {
        let page = convert(
            "<html><head><title> My  page </title></head><body><h1>Hello</h1><p>Some <b>bold</b> text and a \
             <a href=\"/other\">link</a>.</p><p>Second   paragraph.</p></body></html>",
        );
        assert_eq!(page.title.as_deref(), Some("My page"));
        assert_eq!(
            page.text,
            "# Hello\n\nSome bold text and a [link](https://example.com/other).\n\nSecond paragraph."
        );
    }

    #[test]
    fn scripts_styles_and_boilerplate_are_dropped() {
        let page = convert(
            "<body><script>alert('x')</script><style>p{}</style><nav><a href=/>Home</a></nav>\
             <header>Site header</header><div class=\"cookie-banner\">We use cookies</div>\
             <p>The content.</p><aside>Sidebar</aside><footer>Copyright</footer></body>",
        );
        assert_eq!(page.text, "The content.");
    }

    #[test]
    fn lists_nest_and_number() {
        let page = convert("<ul><li>one</li><li>two<ol start=3><li>a</li><li>b</li></ol></li></ul>");
        assert_eq!(page.text, "- one\n- two\n\n  3. a\n  4. b");
    }

    #[test]
    fn code_blocks_keep_their_lines() {
        let page = convert(
            "<p>Run <code>cargo test</code>:</p><pre><code class=\"language-rust\">fn main() {\n    \
             println!(\"hi\");\n}\n</code></pre>",
        );
        assert_eq!(
            page.text,
            "Run `cargo test`:\n\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```"
        );
    }

    #[test]
    fn quotes_are_prefixed() {
        let page = convert("<blockquote><p>First</p><p>Second</p></blockquote>");
        assert_eq!(page.text, "> First\n>\n> Second");
    }

    #[test]
    fn data_tables_become_rows() {
        let page = convert(
            "<table><tr><th>Name</th><th>Size</th></tr><tr><td>a|b</td><td>1</td></tr>\
             <tr><td><a href=\"x\">c</a></td><td>2</td></tr></table>",
        );
        assert_eq!(
            page.text,
            "| Name | Size |\n| --- | --- |\n| a\\|b | 1 |\n| [c](https://example.com/docs/x) | 2 |"
        );
    }

    #[test]
    fn layout_tables_become_blocks() {
        let page = convert("<table><tr><td><p>Left column text.</p></td></tr><tr><td>Below</td></tr></table>");
        assert_eq!(page.text, "Left column text.\n\nBelow");
    }

    #[test]
    fn main_element_is_preferred() {
        let filler = "Menu item text that goes on. ".repeat(30);
        let content = "The real content, a paragraph long enough to be worth reading on its own. ".repeat(4);
        let page = convert(&format!(
            "<body><div>{filler}</div><main><h1>Title</h1><p>{content}</p></main></body>"
        ));
        assert_eq!(page.text, format!("# Title\n\n{}", content.trim_end()));
    }

    #[test]
    fn the_paragraph_rich_column_wins_on_an_unmarked_page() {
        let para = "<p>This is a long paragraph of real article text, with enough words to count.</p>".repeat(6);
        let links = "<a href=/a>Link</a> ".repeat(10);
        let page = convert(&format!(
            "<body><div id=x>{links}</div><div class=\"content\">{para}</div><div>{links}</div></body>"
        ));
        assert!(page.text.starts_with("This is a long paragraph"), "{}", page.text);
        assert!(!page.text.contains("[Link]"), "{}", page.text);
    }

    #[test]
    fn a_class_guess_that_would_remove_everything_is_dropped() {
        let page = convert("<body><div class=\"has-sidebar\"><p>All the content lives here.</p></div></body>");
        assert_eq!(page.text, "All the content lives here.");
    }

    #[test]
    fn a_wrapper_named_like_a_menu_keeps_the_main_content_inside_it() {
        let page = convert(
            "<body><div class=\"nav-layout\"><div class=\"nav-links\"><a href=/>Home</a></div>\
             <main><p>The content inside the wrapper.</p></main></div></body>",
        );
        assert_eq!(page.text, "The content inside the wrapper.");
    }

    #[test]
    fn hidden_elements_are_dropped() {
        let page = convert(
            "<p>Shown</p><p hidden>Hidden</p><p style=\"display: none\">Gone</p><span aria-hidden=true>X</span>",
        );
        assert_eq!(page.text, "Shown");
    }

    #[test]
    fn links_that_go_nowhere_keep_their_text() {
        let page = convert(
            "<p><a href=\"#top\">Top</a> and <a href=\"javascript:void(0)\">click</a> and \
             <a href=\"https://example.org/\">https://example.org/</a></p>",
        );
        assert_eq!(page.text, "Top and click and https://example.org/");
    }

    #[test]
    fn base_href_is_used_for_links() {
        let page = convert("<head><base href=\"https://cdn.example.net/root/\"></head><p><a href=\"file\">f</a></p>");
        assert_eq!(page.text, "[f](https://cdn.example.net/root/file)");
    }

    #[test]
    fn spaces_around_inline_elements_are_kept() {
        let page = convert("<p>foo<a href=\"/x\"> bar </a>baz <code>q</code>.</p>");
        assert_eq!(page.text, "foo [bar](https://example.com/x) baz `q`.");
    }

    #[test]
    fn very_deep_nesting_does_not_overflow() {
        let html = format!("{}deep text{}", "<div>".repeat(5_000), "</div>".repeat(5_000));
        let page = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(move || convert(&html))
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(page.text, "deep text");
    }

    #[test]
    fn line_breaks_and_rules() {
        let page = convert("<p>one<br>two<br><br><br>three</p><hr><p>four</p>");
        assert_eq!(page.text, "one\ntwo\n\nthree\n\n---\n\nfour");
    }
}
