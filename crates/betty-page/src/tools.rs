//! The four page tools the model calls.
//!
//! `look_at_page` and `read_page` only look (they load a page and report on it), so they run without asking, like
//! `read`. `click` and `type` act on a page, and what a page does when clicked is up to the page: a button may
//! delete a record or post a form to the local server. So they change things, and ask first in the default mode
//! (an allow rule such as `click(http://localhost:5173/*)` lets them through for one site).

use crate::{
    Pages, Session,
    act::{self, Target},
    rules, snapshot,
    tab::{Counts, Entry, Kind, Tab},
};
use betty_core::{BoxFuture, Image, Tool, ToolCtx, ToolKind, ToolOutput, ToolSpec};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::sync::MutexGuard;
use url::Url;

/// The longest extra wait a call may ask for.
const MAX_WAIT_MS: u64 = 10_000;
/// A picture larger than this (in base64 characters) is taken again as a JPEG, which is far smaller for photographs
/// and gradients, so one picture doesn't flood the model's context.
const MAX_PNG: usize = 4_000_000;
/// The most problems listed after a call; the rest are counted.
const MAX_PROBLEMS: usize = 25;

/// Script that sums up the page's text, to tell whether an action changed it.
pub(crate) const TEXT_DIGEST: &str = "(() => { const t = document.body ? document.body.innerText : ''; let h = 0; \
     for (let i = 0; i < t.length; i++) h = (h * 31 + t.charCodeAt(i)) | 0; return t.length + ':' + h; })()";

/// The browser, locked for one tool call: started if need be, and where the page to open is.
struct Ready<'a> {
    guard: MutexGuard<'a, Option<Session>>,
    /// The address to open, when the call gave one.
    address: Option<Url>,
    /// What to tell the model when the browser had stopped.
    restarted: Option<String>,
}

async fn session<'a>(pages: &'a Pages, url: Option<&str>) -> Result<Ready<'a>, String> {
    let address = match url.map(str::trim).filter(|u| !u.is_empty()) {
        Some(url) => Some(rules::resolve(url, &pages.project)?),
        None => None,
    };
    let mut guard = pages.session.lock().await;
    let place = match &address {
        Some(address) => {
            let running = guard.as_ref().map(|s| s.place);
            pages.find_place(address, running).await
        }
        None => None,
    };
    let restarted = pages.ensure(&mut guard, place).await?.map(String::from);
    if let Some(why) = address.as_ref().and_then(|a| pages.out_of_reach(a)) {
        return Err(why);
    }
    Ok(Ready {
        guard,
        address,
        restarted,
    })
}

/// Open `address` in the tab when one is given; otherwise make sure a page is open. Either way, check that the page the
/// tab shows is one it may show ([`check_page`]). Returns the log position to report problems from, and a note when the
/// page was slow to load.
async fn open(pages: &Pages, s: &mut Session, address: Option<&Url>) -> Result<(u64, Option<String>), String> {
    match address {
        Some(address) => {
            let mark = s.tab.mark();
            // What the page may reach follows from where it is; set before the load, which is judged by it too.
            s.tab.policy.set_scope(rules::Scope::of(address));
            let in_time = s.tab.navigate(address.as_str(), pages.config.load_timeout).await?;
            check_page(pages, s).await?;
            let slow = (!in_time).then(|| {
                format!(
                    "The page was still loading after {} seconds; this is what it showed then.",
                    pages.config.load_timeout.as_secs()
                )
            });
            Ok((mark, slow))
        }
        None => {
            if !has_page(&s.tab) {
                return Err("No page is open yet. Give url: a file in the project or a local address.".into());
            }
            check_page(pages, s).await?;
            Ok((s.reported, None))
        }
    }
}

/// Check that the page the tab shows is still one it may show ([`Tab::check_page`]). When it isn't, the tab has
/// been emptied: forget the page for permission rules too, and count what it logged as reported, so none of it comes
/// out with the next call.
async fn check_page(pages: &Pages, s: &mut Session) -> Result<(), String> {
    let checked = s.tab.check_page().await;
    if checked.is_err() {
        pages.set_current(String::new());
        s.reported = s.tab.mark();
    }
    checked
}

fn has_page(tab: &Tab) -> bool {
    tab.snapshot(|s| !s.url.is_empty() && s.url != "about:blank")
}

/// The first lines of every report: the page's address and title, and anything unusual about how it loaded.
async fn heading(pages: &Pages, s: &Session, notes: &[Option<String>]) -> String {
    let url = s.tab.snapshot(|st| st.url.clone());
    let shown = rules::display_url(&url, &pages.project);
    pages.set_current(shown.clone());
    let title = s.tab.eval("document.title").await.ok();
    let title = title
        .as_ref()
        .and_then(Value::as_str)
        .map(|t| crate::tab::clip(t, 120))
        .unwrap_or_default();
    let mut out = if title.is_empty() {
        format!("Page: {shown}")
    } else {
        format!("Page: {shown} \"{title}\"")
    };
    if s.tab.snapshot(|st| st.crashed) {
        out.push_str("\nThe page crashed. Look at it again to reload it.");
    }
    if let Some((code, text)) = s.tab.snapshot(|st| st.document_status.clone()) {
        out.push_str(&format!("\nThe server answered {code} {text}.").replace(" .", "."));
    }
    for note in notes.iter().flatten() {
        out.push('\n');
        out.push_str(note);
    }
    out
}

/// The problems logged since `mark`, as lines for the model, and mark them reported.
fn problems(pages: &Pages, s: &mut Session, mark: u64, empty: &str) -> String {
    let (entries, url) = s.tab.snapshot(|st| (st.since(mark), st.url.clone()));
    s.reported = s.tab.mark();
    let mut out = problem_lines(&entries, empty);
    if url.starts_with("file:") && entries.iter().any(|e| needs_a_server(&e.text)) {
        out.push_str(pages.file_hint());
    }
    out
}

/// Said when a page opened as a file fails the way such pages do: browsers refuse module scripts and `fetch()` from
/// pages opened from files.
pub(crate) const FILE_CORS_HINT: &str = "\nPages opened as files can't load modules or use fetch(). Serve the folder \
     instead (for example python3 -m http.server 8000, left running in the background) and open \
     http://localhost:8000/.";

/// The same where a server the model starts can't be opened.
pub(crate) const FILE_NO_SERVER_HINT: &str = "\nPages opened as files can't load modules or use fetch(), and a server \
     you start can't be opened on this computer. Unless the page can do without them, finish it and say that it \
     wasn't checked in a browser, and why.";

/// Said instead of "start the server" where that can't help.
pub(crate) const NO_SERVERS: &str = "A server you start can't be opened on this computer: the system doesn't let the \
     sandbox give your commands a localhost of their own, so each has an empty network. Open the page as a file \
     instead (index.html, say). If it only works from a server, finish it and say that it wasn't checked in a browser, \
     and why.";

/// Whether a problem on a page opened as a file is one of those, in the words of either kind of browser.
pub(crate) fn needs_a_server(problem: &str) -> bool {
    [
        "CORS",
        "URL scheme \"file\" is not supported",
        "NetworkError when attempting to fetch",
    ]
    .iter()
    .any(|words| problem.contains(words))
}

pub(crate) fn problem_lines(entries: &[Entry], empty: &str) -> String {
    if entries.is_empty() {
        return empty.to_string();
    }
    let mut out = String::from("Problems:");
    for e in entries.iter().take(MAX_PROBLEMS) {
        let kind = match e.kind {
            Kind::Error => "error",
            Kind::Warning => "warning",
            Kind::Exception => "uncaught",
            Kind::Failed => "failed request",
            Kind::Blocked => "blocked (not local)",
            Kind::OffSite => "blocked (not this page's own files or server)",
            Kind::Dialog => "dialog",
        };
        out.push_str(&format!("\n- {kind}: {}", e.text));
    }
    if entries.len() > MAX_PROBLEMS {
        out.push_str(&format!("\n- and {} more", entries.len() - MAX_PROBLEMS));
    }
    out
}

/// A number argument, kept within `min..=max`.
fn number(args: &Value, key: &str, min: u64, max: u64) -> Option<u64> {
    args.get(key)
        .and_then(Value::as_f64)
        .map(|n| (n.max(0.0) as u64).clamp(min, max))
}

fn url_arg(args: &Value) -> Option<&str> {
    args.get("url").and_then(Value::as_str).filter(|u| !u.trim().is_empty())
}

/// What a permission rule matches a call against: the address given, or the page already open.
fn page_subject(pages: &Pages, args: &Value) -> Option<String> {
    let url = url_arg(args)
        .map(str::trim)
        .map(str::to_string)
        .unwrap_or_else(|| pages.current_page());
    (!url.is_empty()).then_some(url)
}

/// Run a tool call's body, turning its error into the tool's error output.
async fn run<F>(body: F) -> ToolOutput
where
    F: Future<Output = Result<ToolOutput, String>>,
{
    body.await.unwrap_or_else(ToolOutput::err)
}

/// `look_at_page`: a picture of a page, with what went wrong on it.
pub struct LookAtPageTool {
    pages: Arc<Pages>,
}

impl LookAtPageTool {
    pub fn new(pages: Arc<Pages>) -> Self {
        LookAtPageTool { pages }
    }

    async fn look(&self, args: &Value) -> Result<ToolOutput, String> {
        let pages = &*self.pages;
        let mut ready = session(pages, url_arg(args)).await?;
        let s = ready.guard.as_mut().ok_or("The browser isn't running.")?;
        let width = number(args, "width", 200, 3840).unwrap_or(u64::from(pages.config.width)) as u32;
        let height = number(args, "height", 200, 2400).unwrap_or(u64::from(pages.config.height)) as u32;
        if s.size != (width, height) {
            s.tab.set_size(width, height).await?;
            s.size = (width, height);
        }
        let (mark, slow) = open(pages, s, ready.address.as_ref()).await?;
        if let Some(ms) = number(args, "wait_ms", 0, MAX_WAIT_MS).filter(|ms| *ms > 0) {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
        s.tab.settle(Duration::from_secs(1)).await;
        let full_page = args.get("full_page").and_then(Value::as_bool).unwrap_or(false);
        let mut shot = s
            .tab
            .screenshot(full_page, pages.config.max_picture_height, false)
            .await?;
        if shot.data.len() > MAX_PNG {
            shot = s
                .tab
                .screenshot(full_page, pages.config.max_picture_height, true)
                .await?;
        }
        // The page may have moved itself while waiting; the picture is only returned if it is still allowed.
        check_page(pages, s).await?;
        let mut text = heading(pages, s, &[ready.restarted, slow]).await;
        text.push_str(&format!("\nPicture: {}x{}", shot.width, shot.height));
        if shot.taller {
            text.push_str(if full_page {
                " (cut: the page is taller than that)"
            } else {
                " (the page goes on below; full_page shows all of it)"
            });
        }
        text.push('\n');
        text.push_str(&problems(
            pages,
            s,
            mark,
            "No console errors, exceptions or failed requests.",
        ));
        Ok(ToolOutput::ok(text).with_image(Image {
            media_type: shot.media_type.to_string(),
            data: shot.data,
        }))
    }
}

impl Tool for LookAtPageTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "look_at_page".into(),
            description: "Screenshot a project file or localhost page, with its console errors and failed requests. \
                          Without url, the page already open."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "A project file (index.html) or local address (http://localhost:3000)."},
                    "width": {"type": "integer", "description": "Window width in pixels."},
                    "height": {"type": "integer", "description": "Window height in pixels."},
                    "full_page": {"type": "boolean", "description": "Capture the whole page, not just the window."},
                    "wait_ms": {"type": "integer", "description": "Extra wait before the picture."}
                }
            }),
        }
    }
    fn changes_things(&self) -> bool {
        false
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Read
    }
    fn subject(&self, args: &Value) -> Option<String> {
        page_subject(&self.pages, args)
    }
    fn call<'a>(&'a self, args: &'a Value, _ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(run(self.look(args)))
    }
}

/// `read_page`: a page as text, with its interactive elements numbered.
pub struct ReadPageTool {
    pages: Arc<Pages>,
}

impl ReadPageTool {
    pub fn new(pages: Arc<Pages>) -> Self {
        ReadPageTool { pages }
    }

    async fn read(&self, args: &Value, ctx: &ToolCtx) -> Result<ToolOutput, String> {
        let pages = &*self.pages;
        let mut ready = session(pages, url_arg(args)).await?;
        let s = ready.guard.as_mut().ok_or("The browser isn't running.")?;
        let (mark, slow) = open(pages, s, ready.address.as_ref()).await?;
        let result = s.tab.eval(snapshot::READ_SCRIPT).await?;
        check_page(pages, s).await?;
        // Leave room in the tool's output for the heading and the problems.
        let max = pages
            .config
            .max_text
            .min(ctx.max_output.saturating_sub(2_000))
            .max(1_000);
        let reading = snapshot::format(&result, max);
        let mut text = heading(pages, s, &[ready.restarted, slow]).await;
        text.push_str("\n\n");
        if reading.text.trim().is_empty() {
            text.push_str("(The page shows no text and nothing to click.)\n");
        } else {
            text.push_str(&reading.text);
        }
        if reading.cut {
            text.push_str("[The page goes on but the text was cut here");
            if reading.hidden_elements > 0 {
                text.push_str(&format!(
                    "; {} more numbered elements are below (up to [{}])",
                    reading.hidden_elements, reading.elements
                ));
            }
            text.push_str(". A selector reaches anything further down.]\n");
        }
        let found = problems(pages, s, mark, "");
        if !found.is_empty() {
            text.push('\n');
            text.push_str(&found);
        }
        Ok(ToolOutput::ok(text.trim_end().to_string()))
    }
}

impl Tool for ReadPageTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_page".into(),
            description: "Read a project file or localhost page as text, with clickable elements numbered like \
                          [3] for click and type. Without url, the page already open."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "A project file (index.html) or local address (http://localhost:3000)."}
                }
            }),
        }
    }
    fn changes_things(&self) -> bool {
        false
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Read
    }
    fn subject(&self, args: &Value) -> Option<String> {
        page_subject(&self.pages, args)
    }
    fn call<'a>(&'a self, args: &'a Value, ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(run(self.read(args, ctx)))
    }
}

/// What a page looked like before an action, to say afterwards what changed.
struct Before {
    url: String,
    title: Value,
    digest: Value,
    counts: Counts,
    mark: u64,
}

async fn before(s: &Session) -> Before {
    Before {
        url: s.tab.snapshot(|st| st.url.clone()),
        title: s.tab.eval("document.title").await.unwrap_or(Value::Null),
        digest: s.tab.eval(TEXT_DIGEST).await.unwrap_or(Value::Null),
        counts: s.tab.counts(),
        mark: s.tab.mark(),
    }
}

/// Wait for what an action set off, then say what changed: the address, the title, the text, new problems. An error
/// when the action took the page somewhere it may not be ([`check_page`]).
async fn what_changed(pages: &Pages, s: &mut Session, was: Before) -> Result<String, String> {
    let in_time = s.tab.after_action(was.counts, pages.config.load_timeout).await;
    check_page(pages, s).await?;
    let url = s.tab.snapshot(|st| st.url.clone());
    let title = s.tab.eval("document.title").await.unwrap_or(Value::Null);
    let digest = s.tab.eval(TEXT_DIGEST).await.unwrap_or(Value::Null);
    let loaded = s.tab.snapshot(|st| st.loads > was.counts.loads);
    let shown = rules::display_url(&url, &pages.project);
    pages.set_current(shown.clone());
    let mut out = Vec::new();
    if url != was.url || loaded {
        let title = title.as_str().map(|t| crate::tab::clip(t, 120)).unwrap_or_default();
        let verb = if url == was.url { "reloaded" } else { "moved to" };
        out.push(if title.is_empty() {
            format!("The page {verb} {shown}.")
        } else {
            format!("The page {verb} {shown} \"{title}\".")
        });
        if loaded {
            out.push("Element numbers from before no longer apply; call read_page for new ones.".into());
        }
        if !in_time {
            out.push("It was still loading when this was written.".into());
        }
    } else if title != was.title {
        out.push(format!("The title is now {title}."));
    }
    if !loaded {
        out.push(if digest != was.digest {
            "The page's text changed.".to_string()
        } else {
            "The page's text didn't change.".to_string()
        });
    }
    let found = problems(pages, s, was.mark, "");
    if !found.is_empty() {
        out.push(found);
    }
    Ok(out.join("\n"))
}

/// `click`: click an element.
pub struct ClickTool {
    pages: Arc<Pages>,
}

impl ClickTool {
    pub fn new(pages: Arc<Pages>) -> Self {
        ClickTool { pages }
    }

    async fn click(&self, args: &Value) -> Result<ToolOutput, String> {
        let target = Target::from_args(args)?;
        let pages = &*self.pages;
        let mut ready = session(pages, url_arg(args)).await?;
        let s = ready.guard.as_mut().ok_or("The browser isn't running.")?;
        let (_, slow) = open(pages, s, ready.address.as_ref()).await?;
        let found = act::find(&s.tab, &target).await?;
        let was = before(s).await;
        act::click(&s.tab, &found).await?;
        let mut text = String::new();
        for note in [ready.restarted, slow].into_iter().flatten() {
            text.push_str(&note);
            text.push('\n');
        }
        text.push_str(&format!("Clicked {}.\n", found.label));
        text.push_str(&what_changed(pages, s, was).await?);
        Ok(ToolOutput::ok(text))
    }
}

impl Tool for ClickTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "click".into(),
            description: "Click an element on the open page: ref from read_page, or a CSS selector. Says what changed."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "ref": {"type": "integer", "description": "Element number from read_page."},
                    "selector": {"type": "string", "description": "CSS selector (first match)."},
                    "url": {"type": "string", "description": "Open this page first."}
                }
            }),
        }
    }
    fn changes_things(&self) -> bool {
        true
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Other
    }
    fn subject(&self, args: &Value) -> Option<String> {
        page_subject(&self.pages, args)
    }
    fn call<'a>(&'a self, args: &'a Value, _ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(run(self.click(args)))
    }
}

/// `type`: replace what a field holds, and optionally press Enter.
pub struct TypeTool {
    pages: Arc<Pages>,
}

impl TypeTool {
    pub fn new(pages: Arc<Pages>) -> Self {
        TypeTool { pages }
    }

    async fn type_text(&self, args: &Value) -> Result<ToolOutput, String> {
        let target = Target::from_args(args)?;
        let text = match args.get("text") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            _ => return Err("text is missing: give the text to put in the field.".into()),
        };
        let submit = args.get("submit").and_then(Value::as_bool).unwrap_or(false);
        let pages = &*self.pages;
        let mut ready = session(pages, None).await?;
        let s = ready.guard.as_mut().ok_or("The browser isn't running.")?;
        if !has_page(&s.tab) {
            return Err("No page is open yet. Open one with read_page first.".into());
        }
        check_page(pages, s).await?;
        let found = act::find(&s.tab, &target).await?;
        let was = before(s).await;
        act::type_text(&s.tab, &found, &text).await?;
        let mut out = String::new();
        if let Some(note) = ready.restarted {
            out.push_str(&note);
            out.push('\n');
        }
        out.push_str(&format!(
            "Typed into {}; it {}.",
            found.label,
            act::value_phrase(&s.tab, &found).await
        ));
        if submit {
            s.tab.press_enter().await?;
            out.push_str("\nPressed Enter.");
        }
        out.push('\n');
        out.push_str(&what_changed(pages, s, was).await?);
        Ok(ToolOutput::ok(out))
    }
}

impl Tool for TypeTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "type".into(),
            description: "Replace the text in a field on the open page (ref from read_page, or a CSS selector); \
                          for a list, pick an option. submit presses Enter."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "ref": {"type": "integer", "description": "Element number from read_page."},
                    "selector": {"type": "string", "description": "CSS selector (first match)."},
                    "text": {"type": "string"},
                    "submit": {"type": "boolean", "description": "Press Enter afterwards."}
                },
                "required": ["text"]
            }),
        }
    }
    fn changes_things(&self) -> bool {
        true
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Other
    }
    fn subject(&self, args: &Value) -> Option<String> {
        page_subject(&self.pages, args)
    }
    fn call<'a>(&'a self, args: &'a Value, _ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(run(self.type_text(args)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PageConfig;

    #[test]
    fn problems_are_listed_and_bounded() {
        let entries: Vec<Entry> = (0..30)
            .map(|i| Entry {
                seq: i,
                kind: if i == 0 { Kind::Blocked } else { Kind::Error },
                text: format!("e{i}"),
            })
            .collect();
        let text = problem_lines(&entries, "none");
        assert!(text.starts_with("Problems:\n- blocked (not local): e0\n- error: e1"));
        assert!(text.ends_with("- and 5 more"));
        assert_eq!(problem_lines(&[], "none"), "none");
    }

    #[test]
    fn numbers_are_kept_in_range() {
        let args = json!({"width": 50, "height": 99999, "wait_ms": -5, "x": "no"});
        assert_eq!(number(&args, "width", 200, 3840), Some(200));
        assert_eq!(number(&args, "height", 200, 2400), Some(2400));
        assert_eq!(number(&args, "wait_ms", 0, 10), Some(0));
        assert_eq!(number(&args, "x", 0, 10), None);
        assert_eq!(number(&args, "missing", 0, 10), None);
    }

    #[test]
    fn tools_have_the_right_kinds_and_subjects() {
        let pages = Arc::new(Pages::new(PageConfig::new("/tmp")));
        let tools = crate::tools(pages.clone());
        let names: Vec<String> = tools.iter().map(|t| t.spec().name).collect();
        assert_eq!(names, ["look_at_page", "read_page", "click", "type"]);
        let kinds: Vec<(ToolKind, bool)> = tools.iter().map(|t| (t.kind(), t.changes_things())).collect();
        assert_eq!(
            kinds,
            [
                (ToolKind::Read, false),
                (ToolKind::Read, false),
                (ToolKind::Other, true),
                (ToolKind::Other, true)
            ]
        );
        assert_eq!(
            tools[0].subject(&json!({"url": " index.html "})).as_deref(),
            Some("index.html")
        );
        assert_eq!(tools[2].subject(&json!({"ref": 1})), None);
        pages.set_current("http://localhost:3000/".into());
        assert_eq!(
            tools[2].subject(&json!({"ref": 1})).as_deref(),
            Some("http://localhost:3000/")
        );
        for tool in &tools {
            let spec = tool.spec();
            assert!(spec.description.len() < 160, "{} has a long description", spec.name);
            assert!(!spec.description.to_lowercase().contains("betty"));
        }
    }

    #[tokio::test]
    async fn without_a_browser_the_tools_say_how_to_get_one() {
        let dir = std::env::temp_dir();
        let mut config = PageConfig::new(&dir);
        config.browser = Some(dir.join("no-such-browser-here"));
        let pages = Arc::new(Pages::new(config));
        let tools = crate::tools(pages.clone());
        let out = tools[1]
            .call(&json!({"url": "http://localhost:3000"}), &ToolCtx::default())
            .await;
        assert!(out.is_error);
        assert!(out.text.contains("doesn't exist"), "{}", out.text);
        assert!(!pages.is_running().await);
        let out = tools[2].call(&json!({}), &ToolCtx::default()).await;
        assert!(out.is_error && out.text.contains("ref"));
    }
}
