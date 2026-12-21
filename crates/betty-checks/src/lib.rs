//! Work checks: catching mistakes while the model works, rather than after it says it is done.
//!
//! Two checks, both run as [hooks](betty_core::Hooks), so the loop needs nothing new:
//!
//! - **After each edit**, the file the model wrote or edited is read by its language's parser (Python, JavaScript,
//!   TypeScript, C and C++, Rust, Java, shell, JSON) and any syntax errors are added to what the model is shown, so
//!   it fixes them straight away instead of three steps later. A web page is loaded by a page checker, when one is
//!   given, and its console errors and failed loads are reported the same way. See [`syntax`] for how each language
//!   is checked; none of those runs the project's code. Loading a page does run its scripts, in the page checker's
//!   browser and under its rules for what a page may load.
//! - **When the model finishes**, if it changed the project's files since the project's own check (its tests: `cargo
//!   test`, `npm test`, and so on) last ran and passed, it is sent back to run it and fix what fails.
//!
//! [`Checks`] is the hook; [`check_file`] and [`detect_check`] are there for anyone else who wants them.

mod finish;
mod lang;
mod run;
pub mod syntax;

pub use finish::{Outcome, detect_check};
pub use lang::{Language, Shell, language_of};
pub use syntax::{FileCheck, check_file};

use betty_core::{BoxFuture, Hooks, message::ToolCall, tool::ToolOutput};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

/// How long one checker may run before it is stopped and the file is left unchecked.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);

/// The longest note the model is shown after an edit, in characters.
const MAX_NOTE: usize = 4_000;

/// The tools whose successful calls change a file, and whose `path` argument names it.
const CHANGING_TOOLS: &[&str] = &["write", "edit"];

/// The tool that runs commands, whose `command` argument may run the project's check.
const COMMAND_TOOL: &str = "bash";

/// Loads a web page and reports what went wrong in it: console errors, uncaught exceptions and resources that failed
/// to load. Implemented by the page tools, which own the browser, and handed to [`Checks::new`].
pub trait PageErrors: Send + Sync {
    /// The problems found loading `file`, one per entry, each a short line. An empty list means the page loaded
    /// cleanly. `Err` means the page couldn't be checked (no browser, say), with the reason for the person.
    fn errors<'a>(&'a self, file: &'a Path) -> BoxFuture<'a, Result<Vec<String>, String>>;
}

/// When the model finishes, which check must have passed since its last change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Finish {
    /// No finish check.
    Off,
    /// The check found in the project's files by [`detect_check`] (`cargo test` for a Cargo project, and so on), or
    /// none when nothing is found. Looked for again each time, so a project created during the session is found.
    Auto,
    /// This command, as the person wrote it.
    Command(String),
}

impl Finish {
    /// Read the setting's text: `"auto"`, `"off"`, or a command. An empty command means off.
    pub fn from_setting(text: &str) -> Finish {
        match text.trim() {
            "auto" => Finish::Auto,
            "off" | "" => Finish::Off,
            command => Finish::Command(command.to_string()),
        }
    }
}

/// What the checks do in one session.
#[derive(Clone, Debug)]
pub struct ChecksConfig {
    /// The project's folder: relative paths in tool calls start here, checkers run here, only changes inside it count
    /// for the finish check, and the check command is looked for here.
    pub project: PathBuf,
    /// Check each file's syntax after a write or an edit (and load web pages, when a page checker is given).
    pub syntax: bool,
    /// The finish check.
    pub finish: Finish,
    /// The person trusts the project (see `docs/decisions/0009`). Only then may a checker use a program installed
    /// inside the project: today, that is the project's own copy of the TypeScript compiler in `node_modules`.
    pub trusted: bool,
    /// How long one checker may run.
    pub timeout: Duration,
}

impl ChecksConfig {
    /// Everything on, the check command found automatically, the project not trusted, the default time limit.
    pub fn new(project: impl Into<PathBuf>) -> Self {
        ChecksConfig {
            project: project.into(),
            syntax: true,
            finish: Finish::Auto,
            trusted: false,
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

type Notify = Arc<dyn Fn(String) + Send + Sync>;

/// The work checks for one session, as a hook. Add it to the agent's [`HookList`](betty_core::hooks::HookList).
pub struct Checks {
    config: ChecksConfig,
    pages: Option<Arc<dyn PageErrors>>,
    notify: Option<Notify>,
    tracker: Mutex<finish::Tracker>,
    /// Notices already given to the person, so each is given once a session.
    told: Mutex<HashSet<String>>,
    /// Languages (and pages) the model has been told it gets no check for, so it is told once a session.
    told_model: Mutex<HashSet<&'static str>>,
}

impl Checks {
    pub fn new(config: ChecksConfig, pages: Option<Arc<dyn PageErrors>>) -> Self {
        Checks {
            config,
            pages,
            notify: None,
            tracker: Mutex::new(finish::Tracker::default()),
            told: Mutex::new(HashSet::new()),
            told_model: Mutex::new(HashSet::new()),
        }
    }

    /// Where to tell the person about checks that couldn't run (a checker that isn't installed, a page that couldn't
    /// be loaded, a file too large to check). Each notice is given once a session. The model hears only that a kind
    /// of file goes unchecked, once, so that it doesn't take silence for a clean result; the rest would only cost it
    /// words, since it can't install anything.
    pub fn with_notices(mut self, notify: impl Fn(String) + Send + Sync + 'static) -> Self {
        self.notify = Some(Arc::new(notify));
        self
    }

    /// The project's check command, as the finish check uses it now: the person's own, the one found in the project,
    /// or None.
    pub fn check_command(&self) -> Option<String> {
        match &self.config.finish {
            Finish::Off => None,
            Finish::Command(c) => Some(c.trim().to_string()).filter(|c| !c.is_empty()),
            Finish::Auto => detect_check(&self.config.project),
        }
    }

    fn tell(&self, message: String) {
        let Some(notify) = &self.notify else { return };
        let first = self.told.lock().map(|mut t| t.insert(message.clone())).unwrap_or(false);
        if first {
            notify(message);
        }
    }

    /// True the first time it is asked about `key` in this session.
    fn first_for_model(&self, key: &'static str) -> bool {
        self.told_model.lock().map(|mut t| t.insert(key)).unwrap_or(false)
    }

    fn tracker(&self) -> std::sync::MutexGuard<'_, finish::Tracker> {
        // A panic elsewhere while holding the lock leaves the counts as they were, which is still usable.
        self.tracker.lock().unwrap_or_else(|e| e.into_inner())
    }

    async fn after_change(&self, call: &ToolCall) -> Option<String> {
        let given = call.args.get("path")?.as_str()?;
        let path = betty_tools::paths::resolve(&self.config.project, given);
        if betty_tools::paths::inside(&self.config.project, &path) && counts_as_change(&path) {
            self.tracker().changed();
        }
        if !self.config.syntax {
            return None;
        }
        let lang = language_of(&path)?;
        if lang == Language::Html {
            return self.page(&path).await;
        }
        let settings = syntax::Settings {
            project: &self.config.project,
            timeout: self.config.timeout,
            trusted: self.config.trusted,
        };
        let shown = syntax::shown_path(&self.config.project, &path);
        match syntax::check_with(&path, &settings).await {
            FileCheck::Clean | FileCheck::Unsupported => None,
            FileCheck::Errors(errors) => Some(syntax_note(lang.name(), &errors)),
            FileCheck::CheckerMissing(program) => {
                let name = lang.name();
                self.tell(format!(
                    "{name} files aren't syntax-checked after edits: {program} isn't installed (see docs/checks.md)."
                ));
                self.first_for_model(name).then(|| {
                    format!(
                        "Syntax check ({name}): not available here ({program} isn't installed), so {name} files go \
                         unchecked."
                    )
                })
            }
            FileCheck::Skipped(why) => {
                self.tell(format!("{shown} couldn't be fully syntax-checked: {why}."));
                None
            }
        }
    }

    async fn page(&self, path: &Path) -> Option<String> {
        let pages = self.pages.as_ref()?;
        let shown = syntax::shown_path(&self.config.project, path);
        // The page checker drives a browser; a page that never settles mustn't hold the turn up. That is about this
        // page (a script stuck in a loop, say), so the model hears about it every time.
        let Ok(found) = tokio::time::timeout(self.config.timeout, pages.errors(path)).await else {
            return Some(format!(
                "Page check: {shown} didn't finish loading within {} seconds. A script on it may be stuck.",
                self.config.timeout.as_secs()
            ));
        };
        match found {
            Ok(errors) if errors.is_empty() => None,
            Ok(errors) => Some(page_note(&shown, &errors)),
            Err(why) => {
                let why: String = why
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(200)
                    .collect();
                self.tell(format!("Pages aren't checked for errors after edits: {why}"));
                self.first_for_model("page")
                    .then(|| format!("Page check: not available here ({why}), so pages go unchecked."))
            }
        }
    }

    fn after_command(&self, call: &ToolCall, output: &ToolOutput) {
        // A command started in the background has only started: how it ends isn't known yet.
        if call.args.get("background").is_some_and(truthy) {
            return;
        }
        let Some(command) = call.args.get("command").and_then(|c| c.as_str()) else {
            return;
        };
        let Some(check) = self.check_command() else {
            return;
        };
        if finish::find_check(command, &check).is_none() {
            return;
        }
        let outcome = if finish::exit_code_is_the_checks(command, &check) {
            if output.is_error {
                Outcome::Failed
            } else {
                Outcome::Passed
            }
        } else {
            finish::outcome_from_output(&output.text)
        };
        self.tracker().ran(outcome);
    }
}

/// A `true` the way local models write it: `true`, `"true"`, `1`.
fn truthy(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Bool(b) => *b,
        serde_json::Value::String(s) => matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "yes" | "1"),
        serde_json::Value::Number(n) => n.as_u64().is_some_and(|n| n != 0),
        _ => false,
    }
}

/// Whether changing this file means the project's check must run again. Prose (notes, the readme, the licence)
/// doesn't: making the model run a long test suite after fixing a typo in the readme wastes the person's time. (A
/// project whose tests read its prose, such as Rust doctests pulled in from the readme, is the rare exception; the
/// model still runs the check after any code change.)
///
/// Prose is a file with a prose extension (`.md`, `.rst` and the like), or a file whose name, before its first dot,
/// is exactly one of the usual prose names (`README`, `LICENSE`, `TODO`, `LICENSE-MIT` and the like) with no
/// extension or `.txt`. Comparing whole names matters: `todo.rs`, `notes.py`, `changes.ts` and `readme_gen.py` are
/// code, and a file with any other extension always counts.
fn counts_as_change(path: &Path) -> bool {
    let ext = path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
    if matches!(ext.as_deref(), Some("md" | "markdown" | "rst" | "adoc" | "org")) {
        return false;
    }
    // `.txt` isn't prose as such (CMakeLists.txt, requirements.txt), so only the names below are.
    if !matches!(ext.as_deref(), None | Some("txt")) {
        return true;
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_uppercase();
    let stem = name.split('.').next().unwrap_or("");
    let prose = [
        "README",
        "LICENSE",
        "LICENCE",
        "COPYING",
        "AUTHORS",
        "CONTRIBUTORS",
        "CONTRIBUTING",
        "CHANGELOG",
        "CHANGES",
        "NEWS",
        "NOTES",
        "TODO",
    ];
    // Licences often come in several files named after the licence: LICENSE-MIT, LICENSE-APACHE.
    let licence_variant = ["LICENSE-", "LICENCE-", "COPYING-"]
        .iter()
        .any(|p| stem.strip_prefix(p).is_some_and(|rest| !rest.is_empty()));
    !(prose.contains(&stem) || licence_variant)
}

/// The note the model reads when a file has syntax errors.
pub(crate) fn syntax_note(language: &str, errors: &[String]) -> String {
    let note = match errors {
        [one] => format!(
            "Syntax check ({language}): {}. Fix it before going on.",
            one.trim_end_matches('.')
        ),
        many => format!(
            "Syntax check ({language}) found {} errors:\n{}\nFix them before going on.",
            many.len(),
            many.join("\n")
        ),
    };
    betty_core::tool::clip_middle(&note, MAX_NOTE)
}

/// The note the model reads when a page had errors. The lines come from the page (its console), so they are kept
/// short and few.
pub(crate) fn page_note(shown: &str, errors: &[String]) -> String {
    let lines: Vec<String> = errors
        .iter()
        .take(syntax::MAX_ERRORS)
        .map(|e| {
            let line = e.split_whitespace().collect::<Vec<_>>().join(" ");
            let clipped: String = line.chars().take(240).collect();
            if clipped.len() < line.len() {
                format!("- {clipped}...")
            } else {
                format!("- {clipped}")
            }
        })
        .collect();
    let more = errors.len().saturating_sub(lines.len());
    let more = if more > 0 {
        format!("\n(and {more} more)")
    } else {
        String::new()
    };
    let note = format!(
        "Page check: {shown} loaded with errors:\n{}{more}\nFix them before going on.",
        lines.join("\n")
    );
    betty_core::tool::clip_middle(&note, MAX_NOTE)
}

impl Hooks for Checks {
    fn after_tool<'a>(&'a self, call: &'a ToolCall, output: &'a ToolOutput) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let name = call.name.as_str();
            if CHANGING_TOOLS.contains(&name) {
                if output.is_error {
                    return None;
                }
                return self.after_change(call).await;
            }
            if name == COMMAND_TOOL {
                self.after_command(call, output);
            }
            None
        })
    }

    fn on_finish<'a>(&'a self, _final_text: &'a str) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let check = self.check_command()?;
            self.tracker().verdict(&check)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_project(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("checks-lib-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(path: &str) -> ToolCall {
        ToolCall::new("1", "write", json!({"path": path, "content": "x"}))
    }

    fn bash(command: &str) -> ToolCall {
        ToolCall::new("2", "bash", json!({"command": command}))
    }

    #[test]
    fn notes_are_short_and_say_what_to_do() {
        let one = syntax_note("python", &["src/app.py:12:5: invalid syntax".into()]);
        assert_eq!(
            one,
            "Syntax check (python): src/app.py:12:5: invalid syntax. Fix it before going on."
        );
        let dotted = syntax_note("typescript", &["b.ts:1:10: Property assignment expected.".into()]);
        assert_eq!(
            dotted,
            "Syntax check (typescript): b.ts:1:10: Property assignment expected. Fix it before going on."
        );
        let two = syntax_note("rust", &["a.rs:1:1: x".into(), "a.rs:2:1: y".into()]);
        assert!(two.starts_with("Syntax check (rust) found 2 errors:\na.rs:1:1: x\na.rs:2:1: y\n"));
        assert!(two.ends_with("Fix them before going on."));
        let page = page_note(
            "index.html",
            &vec!["Uncaught ReferenceError: x is not defined".to_string(); 25],
        );
        assert!(page.contains("(and 5 more)"));
        assert!(page.lines().count() < 25);
    }

    #[test]
    fn settings_text() {
        assert_eq!(Finish::from_setting("auto"), Finish::Auto);
        assert_eq!(Finish::from_setting(" off "), Finish::Off);
        assert_eq!(Finish::from_setting(""), Finish::Off);
        assert_eq!(Finish::from_setting("make ci"), Finish::Command("make ci".into()));
    }

    #[test]
    fn prose_doesnt_count_as_a_change() {
        assert!(!counts_as_change(Path::new("README.md")));
        assert!(!counts_as_change(Path::new("LICENSE")));
        assert!(counts_as_change(Path::new("src/main.rs")));
        assert!(counts_as_change(Path::new("Cargo.toml")));
        assert!(counts_as_change(Path::new("CMakeLists.txt")));
        assert!(counts_as_change(Path::new("requirements.txt")));
        assert!(!counts_as_change(Path::new("docs/guide.rst")));
        assert!(!counts_as_change(Path::new("NOTES.txt")));
        assert!(!counts_as_change(Path::new("TODO")));
        assert!(!counts_as_change(Path::new("LICENSE-MIT")));
        assert!(!counts_as_change(Path::new("docs/CHANGELOG")));
        // Code whose name starts like a prose name is still code.
        for code in [
            "src/todo.rs",
            "notes.py",
            "changes.ts",
            "authors.js",
            "license_check.go",
            "readme_gen.py",
            "README.py",
            "LICENSE.rs",
            "todo_list",
        ] {
            assert!(counts_as_change(Path::new(code)), "{code}");
        }
    }

    #[tokio::test]
    async fn finish_check_follows_changes_and_runs() {
        let dir = temp_project("finish");
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        let mut config = ChecksConfig::new(&dir);
        config.syntax = false;
        let checks = Checks::new(config, None);
        assert_eq!(checks.check_command().as_deref(), Some("cargo test"));
        // Nothing changed yet.
        assert_eq!(checks.on_finish("done").await, None);

        // write → check passes → may finish.
        checks
            .after_tool(&write("src/lib.rs"), &ToolOutput::ok("Wrote it."))
            .await;
        assert!(checks.on_finish("done").await.unwrap().contains("hasn't run"));
        checks
            .after_tool(&bash("cargo test 2>&1"), &ToolOutput::ok("test result: ok. 3 passed"))
            .await;
        assert_eq!(checks.on_finish("done").await, None);

        // A write after the check: sent back.
        checks
            .after_tool(&write("src/lib.rs"), &ToolOutput::ok("Wrote it."))
            .await;
        assert!(checks.on_finish("done").await.is_some());

        // A failing check: sent back with that.
        checks
            .after_tool(
                &bash("cargo test"),
                &ToolOutput::err("test result: FAILED\n[exit code 101]"),
            )
            .await;
        assert!(
            checks
                .on_finish("done")
                .await
                .unwrap()
                .contains("failed on its last run")
        );

        // A failed write doesn't count, nor does a write outside the project or to the readme, nor another command.
        checks.after_tool(&bash("cargo test"), &ToolOutput::ok("ok")).await;
        checks
            .after_tool(&write("src/lib.rs"), &ToolOutput::err("Couldn't write."))
            .await;
        checks
            .after_tool(&write("/tmp/scratch.rs"), &ToolOutput::ok("Wrote it."))
            .await;
        checks
            .after_tool(&write("README.md"), &ToolOutput::ok("Wrote it."))
            .await;
        checks.after_tool(&bash("ls"), &ToolOutput::ok("src")).await;
        assert_eq!(checks.on_finish("done").await, None);

        // A piped run that hides the exit code is judged by its output.
        checks
            .after_tool(&write("src/lib.rs"), &ToolOutput::ok("Wrote it."))
            .await;
        checks
            .after_tool(
                &bash("cargo test 2>&1 | tail -5"),
                &ToolOutput::ok("test result: FAILED. 1 failed"),
            )
            .await;
        assert!(checks.on_finish("done").await.unwrap().contains("failed"));

        // A background run tells nothing yet.
        checks
            .after_tool(&write("src/lib.rs"), &ToolOutput::ok("Wrote it."))
            .await;
        checks
            .after_tool(
                &ToolCall::new("3", "bash", json!({"command": "cargo test", "background": true})),
                &ToolOutput::ok("Started job1."),
            )
            .await;
        assert!(checks.on_finish("done").await.unwrap().contains("hasn't run"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn no_check_command_means_no_finish_check() {
        let dir = temp_project("nocheck");
        let checks = Checks::new(ChecksConfig::new(&dir), None);
        checks.after_tool(&write("a.txt"), &ToolOutput::ok("Wrote it.")).await;
        checks.after_tool(&write("a.cfg"), &ToolOutput::ok("Wrote it.")).await;
        assert_eq!(checks.on_finish("done").await, None);
        let mut off = ChecksConfig::new(&dir);
        off.finish = Finish::Off;
        std::fs::write(dir.join("go.mod"), "module x\n").unwrap();
        assert_eq!(Checks::new(off, None).check_command(), None);
        let mut own = ChecksConfig::new(&dir);
        own.finish = Finish::Command("make ci".into());
        assert_eq!(Checks::new(own, None).check_command().as_deref(), Some("make ci"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn json_errors_reach_the_model_after_a_write() {
        let dir = temp_project("json");
        std::fs::write(dir.join("data.json"), "{\"a\": 1,}\n").unwrap();
        let checks = Checks::new(ChecksConfig::new(&dir), None);
        let note = checks
            .after_tool(&write("data.json"), &ToolOutput::ok("Wrote it."))
            .await
            .unwrap();
        assert!(note.starts_with("Syntax check (json): data.json:1:"), "{note}");
        std::fs::write(dir.join("data.json"), "{\"a\": 1}\n").unwrap();
        assert_eq!(
            checks
                .after_tool(&write("data.json"), &ToolOutput::ok("Wrote it."))
                .await,
            None
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_missing_checker_is_mentioned_to_the_model_once() {
        let dir = temp_project("missing");
        std::fs::write(dir.join("a.zsh"), "echo hi\n").unwrap();
        if !matches!(check_file(Path::new("a.zsh"), &dir).await, FileCheck::CheckerMissing(_)) {
            eprintln!("skipping: zsh is installed here, so there is no missing checker to test with");
            std::fs::remove_dir_all(&dir).unwrap();
            return;
        }
        let told = Arc::new(Mutex::new(Vec::new()));
        let t = told.clone();
        let checks = Checks::new(ChecksConfig::new(&dir), None).with_notices(move |m| t.lock().unwrap().push(m));
        let first = checks
            .after_tool(&write("a.zsh"), &ToolOutput::ok("Wrote it."))
            .await
            .unwrap();
        assert_eq!(
            first,
            "Syntax check (zsh): not available here (zsh isn't installed), so zsh files go unchecked."
        );
        assert_eq!(
            checks.after_tool(&write("a.zsh"), &ToolOutput::ok("Wrote it.")).await,
            None
        );
        assert_eq!(told.lock().unwrap().len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    struct SlowPages;
    impl PageErrors for SlowPages {
        fn errors<'a>(&'a self, _file: &'a Path) -> BoxFuture<'a, Result<Vec<String>, String>> {
            Box::pin(async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok(Vec::new())
            })
        }
    }

    #[tokio::test]
    async fn a_page_that_never_settles_doesnt_hold_the_turn_up() {
        let dir = temp_project("slowpage");
        let mut config = ChecksConfig::new(&dir);
        config.timeout = Duration::from_millis(200);
        let checks = Checks::new(config, Some(Arc::new(SlowPages)));
        let started = std::time::Instant::now();
        let note = checks
            .after_tool(&write("slow.html"), &ToolOutput::ok("Wrote it."))
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(
            note,
            "Page check: slow.html didn't finish loading within 0 seconds. A script on it may be stuck."
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    struct FakePages;
    impl PageErrors for FakePages {
        fn errors<'a>(&'a self, file: &'a Path) -> BoxFuture<'a, Result<Vec<String>, String>> {
            Box::pin(async move {
                if file.ends_with("broken.html") {
                    Ok(vec!["Uncaught TypeError: x is undefined (app.js:3)".into()])
                } else if file.ends_with("nobrowser.html") {
                    Err("no browser is installed".into())
                } else {
                    Ok(Vec::new())
                }
            })
        }
    }

    #[tokio::test]
    async fn pages_are_checked_when_a_checker_is_given() {
        let dir = temp_project("pages");
        let told = Arc::new(Mutex::new(Vec::new()));
        let t = told.clone();
        let checks = Checks::new(ChecksConfig::new(&dir), Some(Arc::new(FakePages)))
            .with_notices(move |m| t.lock().unwrap().push(m));
        let note = checks
            .after_tool(&write("broken.html"), &ToolOutput::ok("Wrote it."))
            .await
            .unwrap();
        assert!(note.contains("broken.html loaded with errors"), "{note}");
        assert!(note.contains("Uncaught TypeError"));
        assert_eq!(
            checks
                .after_tool(&write("fine.html"), &ToolOutput::ok("Wrote it."))
                .await,
            None
        );
        // The model hears once that pages go unchecked, then nothing more.
        let first = checks
            .after_tool(&write("nobrowser.html"), &ToolOutput::ok("Wrote it."))
            .await
            .unwrap();
        assert!(
            first.contains("not available here (no browser is installed)"),
            "{first}"
        );
        for _ in 0..3 {
            assert_eq!(
                checks
                    .after_tool(&write("nobrowser.html"), &ToolOutput::ok("Wrote it."))
                    .await,
                None
            );
        }
        // The person is told once, not on every edit.
        assert_eq!(told.lock().unwrap().len(), 1);
        // Without a page checker, pages are left alone.
        let plain = Checks::new(ChecksConfig::new(&dir), None);
        assert_eq!(
            plain
                .after_tool(&write("broken.html"), &ToolOutput::ok("Wrote it."))
                .await,
            None
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
