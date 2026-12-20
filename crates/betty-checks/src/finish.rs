//! The finish check: before the model may say it is done, the project's own check (its tests) must have run after
//! its last change and passed.

use regex::Regex;
use std::{path::Path, sync::LazyLock};

/// Work out the project's check command from the files at its root. The first that applies wins:
///
/// - `Cargo.toml`: `cargo test`;
/// - `package.json` with a `test` script that isn't npm's placeholder: `npm test` (`pnpm test`, `yarn test` or
///   `bun run test` when that tool's lock file is there);
/// - pytest set up in `pyproject.toml`, `setup.cfg`, `tox.ini` or `pytest.ini`, or a `conftest.py`: `pytest`;
/// - `go.mod`: `go test ./...`;
/// - a `Makefile` with a `check` target: `make check`, or with a `test` target: `make test`.
pub fn detect_check(project: &Path) -> Option<String> {
    let has = |name: &str| project.join(name).is_file();
    let read = |name: &str| std::fs::read_to_string(project.join(name)).ok();
    if has("Cargo.toml") {
        return Some("cargo test".into());
    }
    if let Some(text) = read("package.json")
        && let Ok(json) = serde_json::from_str::<serde_json::Value>(&text)
        && let Some(test) = json.pointer("/scripts/test").and_then(|t| t.as_str())
        && !test.trim().is_empty()
        && !test.contains("no test specified")
    {
        let runner = if has("pnpm-lock.yaml") {
            "pnpm test"
        } else if has("yarn.lock") {
            "yarn test"
        } else if has("bun.lockb") || has("bun.lock") {
            "bun run test"
        } else {
            "npm test"
        };
        return Some(runner.into());
    }
    let pytest = has("pytest.ini")
        || has("conftest.py")
        || read("pyproject.toml").is_some_and(|t| t.contains("[tool.pytest") || t.contains("pytest"))
        || read("setup.cfg").is_some_and(|t| t.contains("[tool:pytest]"))
        || read("tox.ini").is_some_and(|t| t.contains("[pytest]"));
    if pytest {
        return Some("pytest".into());
    }
    if has("go.mod") {
        return Some("go test ./...".into());
    }
    for name in ["Makefile", "makefile", "GNUmakefile"] {
        if let Some(text) = read(name) {
            static TARGET: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^(check|test)\s*:([^=]|$)").unwrap());
            let targets: Vec<&str> = TARGET
                .captures_iter(&text)
                .filter_map(|c| c.get(1))
                .map(|m| m.as_str())
                .collect();
            if targets.contains(&"check") {
                return Some("make check".into());
            }
            if targets.contains(&"test") {
                return Some("make test".into());
            }
        }
    }
    None
}

/// Squeeze runs of spaces and tabs into one space, so `cargo  test` matches `cargo test`. Line breaks are kept: they
/// separate commands.
fn squeeze(text: &str) -> String {
    text.lines()
        .map(|l| {
            l.split([' ', '\t'])
                .filter(|w| !w.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Other spellings of the same check: `npm run test` and `npm t` run what `npm test` runs.
fn spellings(check: &str) -> Vec<String> {
    let check = squeeze(check);
    let mut all = vec![check.clone()];
    for tool in ["npm", "pnpm", "yarn"] {
        if check == format!("{tool} test") {
            all.push(format!("{tool} run test"));
            if tool == "npm" {
                all.push("npm t".into());
            }
        }
    }
    all
}

/// Where in `command` the check runs, if it does: the byte offset just past it, in the command with its runs of
/// spaces squeezed. A command counts when it runs the check, as a whole word (`cargo test -p core` runs `cargo test`;
/// `cd app && npm test` runs `npm test`), and only then: the check named inside quotes (`git commit -m "cargo
/// test"`), as an argument to a command that only shows text (`grep -n "cargo test" README.md`, `echo cargo test`),
/// after a `#`, or with an option that stops it from testing anything (`cargo test --no-run`, `pytest --help`)
/// doesn't count, because the model would otherwise be let off for having merely mentioned the check.
pub(crate) fn find_check(command: &str, check: &str) -> Option<usize> {
    let command = squeeze(command);
    spellings(check).iter().find_map(|c| {
        let step = c.chars().next().map_or(1, char::len_utf8);
        let mut from = 0;
        while let Some(at) = command[from..].find(c.as_str()) {
            let start = from + at;
            let end = start + c.len();
            let before_ok = command[..start].chars().next_back().is_none_or(|ch| !is_word(ch));
            let after_ok = command[end..].chars().next().is_none_or(|ch| !is_word(ch));
            if before_ok && after_ok && runs_here(&command, start, end) {
                return Some(end);
            }
            from = start + step;
        }
        None
    })
}

/// Programs that only show or search text: the check named after one of them is an argument, not a run.
const SHOWS_TEXT: &[&str] = &[
    "echo", "printf", "grep", "egrep", "fgrep", "rg", "ag", "ack", "man", "which", "type", "cat", "less", "more",
    "head", "tail", "sed", "awk", "git", "history", "alias",
];

/// Options that make the check stop before it tests anything: building the tests without running them, listing
/// them, or printing help.
const NO_TESTS: &[&str] = &[
    "--no-run",
    "--help",
    "-h",
    "--version",
    "--collect-only",
    "--co",
    "--list",
];

/// Whether the check found at `start..end` of the squeezed `command` is run there (see [`find_check`]).
fn runs_here(command: &str, start: usize, end: usize) -> bool {
    // Walk up to the match, keeping track of quotes and of where the current simple command began.
    let (mut single, mut double, mut escaped) = (false, false, false);
    let mut segment = 0;
    let mut quote_open = None;
    for (i, ch) in command[..start].char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if !single => escaped = true,
            '\'' if !double => {
                single = !single;
                quote_open = single.then_some(i);
            }
            '"' if !single => {
                double = !double;
                quote_open = double.then_some(i);
            }
            _ if single || double => {}
            ';' | '&' | '|' | '\n' | '(' | '`' | '{' => segment = i + ch.len_utf8(),
            _ => {}
        }
    }
    let prefix = match quote_open.filter(|_| single || double) {
        Some(open) => {
            // Inside quotes, it runs only as the script of `sh -c`, `bash -lc` and the like.
            static SHELL_C: LazyLock<Regex> = LazyLock::new(|| {
                Regex::new(r"(?:^|\s)(?:\S*/)?(?:ba|z|da|k)?sh(?:\s+-\S+)*\s+-[a-zA-Z]*c\s*$").unwrap()
            });
            if !SHELL_C.is_match(&command[segment..open]) {
                return false;
            }
            let inner = &command[open + 1..start];
            let inner_segment = inner.rfind([';', '&', '|', '\n', '(']).map_or(0, |i| i + 1);
            &inner[inner_segment..]
        }
        None => &command[segment..start],
    };
    let mut words = prefix.split_whitespace().peekable();
    // Leading variable assignments (`RUST_LOG=debug cargo test`) don't change what runs.
    while words.peek().is_some_and(|w| is_assignment(w)) {
        words.next();
    }
    if let Some(first) = words.peek()
        && SHOWS_TEXT.contains(&first.rsplit('/').next().unwrap_or(first))
    {
        return false;
    }
    if prefix.split_whitespace().any(|w| w.starts_with('#')) {
        return false;
    }
    // The rest of this simple command, after the check.
    let rest = &command[end..];
    let rest_end = rest.find([';', '&', '|', '\n', ')']).unwrap_or(rest.len());
    !rest[..rest_end].split_whitespace().any(|w| NO_TESTS.contains(&w))
}

/// `NAME=value`, as a shell reads it before a command.
fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            && !name.starts_with(|c: char| c.is_ascii_digit())
    })
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-'
}

/// Whether a command's exit code is the check's: true when nothing after the check could hide how it ended. A pipe
/// (without `set -o pipefail`), `;`, `||`, `&` or a new line after it means the last thing to run decides the exit
/// code instead, so the output has to be read.
pub(crate) fn exit_code_is_the_checks(command: &str, check: &str) -> bool {
    let squeezed = squeeze(command);
    let Some(end) = find_check(command, check) else {
        return false;
    };
    let pipefail = squeezed.contains("pipefail");
    let rest: Vec<char> = squeezed[end..].chars().collect();
    let (mut single, mut double) = (false, false);
    let mut i = 0;
    while i < rest.len() {
        let c = rest[i];
        let next = rest.get(i + 1).copied();
        let prev = if i > 0 { Some(rest[i - 1]) } else { None };
        match c {
            '\'' if !double => single = !single,
            '"' if !single => double = !double,
            _ if single || double => {}
            ';' | '\n' => return false,
            '|' if next == Some('|') => return false,
            '|' if prev == Some('>') => {} // `>|`, a redirection
            '|' if !pipefail => return false,
            '&' if next == Some('&') => i += 1,
            // `2>&1` and `&>file` are redirections, not running in the background.
            '&' if prev == Some('>') || next == Some('>') => {}
            '&' => return false,
            _ => {}
        }
        i += 1;
    }
    true
}

/// How a run of the check ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Passed,
    Failed,
    /// Its exit code was hidden (piped into something else) and its output didn't say.
    Unknown,
}

/// Judge a run of the check from its output, for when its exit code was hidden. Failure signs win over success
/// signs.
pub(crate) fn outcome_from_output(output: &str) -> Outcome {
    static FAILED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?m)test result: FAILED|^FAILED\b|^FAIL\b|\b[1-9]\d* (failed|failing|errors?)\b|^npm ERR!|",
            r"error: could not compile|error\[E\d+\]|panicked at|^Traceback \(most recent call last\)|",
            r"^make(\[\d+\])?: \*\*\*|^ERROR\b|Tests?:\s+\d+ failed"
        ))
        .unwrap()
    });
    static PASSED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?m)test result: ok\.|\b\d+ passed\b|^ok\s|^PASS\b|Tests:\s+\d+ passed|\bAll tests passed")
            .unwrap()
    });
    if FAILED.is_match(output) {
        Outcome::Failed
    } else if PASSED.is_match(output) {
        Outcome::Passed
    } else {
        Outcome::Unknown
    }
}

/// How many times the model is sent back for the same unchanged state. After that it is left to explain itself:
/// some failures can't be fixed from here (a test that needs the network, one that was failing before), and sending
/// it back for ever, turn after turn, would help no one.
const MAX_SENDS: u32 = 2;

/// What the finish check remembers about the session.
#[derive(Debug, Default)]
pub(crate) struct Tracker {
    /// How many changes the model has made to the project's files this session.
    changes: u64,
    /// The last run of the check: how many changes there had been by then, and how it ended.
    last_run: Option<(u64, Outcome)>,
    /// How many times the check has run, so that a new run counts as a new state even with no change between.
    runs: u64,
    /// The state the model was last sent back for, and how many times.
    sent: Option<((u64, u64), u32)>,
}

impl Tracker {
    pub fn changed(&mut self) {
        self.changes += 1;
    }

    pub fn ran(&mut self, outcome: Outcome) {
        self.runs += 1;
        self.last_run = Some((self.changes, outcome));
    }

    /// The message that sends the model back to work, if it must go back. `check` is the project's check command.
    pub fn verdict(&mut self, check: &str) -> Option<String> {
        if self.changes == 0 {
            // Nothing was changed this session (a question answered, a file read): nothing to check.
            return None;
        }
        let message = match self.last_run {
            Some((at, Outcome::Passed)) if at == self.changes => return None,
            Some((at, Outcome::Failed)) if at == self.changes => format!(
                "The project's check (`{check}`) failed on its last run. Fix what fails and run it again, or say why \
                 it can't pass."
            ),
            Some((at, Outcome::Unknown)) if at == self.changes => format!(
                "The project's check (`{check}`) ran with its output piped, so its exit code was lost. Run it again \
                 without the pipe and fix what fails before you finish."
            ),
            _ => format!(
                "The project's check (`{check}`) hasn't run since your last change. Run it and fix what fails before you finish."
            ),
        };
        let state = (self.changes, self.runs);
        let count = match self.sent {
            Some((s, n)) if s == state => n,
            _ => 0,
        };
        if count >= MAX_SENDS {
            return None;
        }
        self.sent = Some((state, count + 1));
        Some(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(files: &[(&str, &str)]) -> std::path::PathBuf {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "detect-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (name, text) in files {
            std::fs::write(dir.join(name), text).unwrap();
        }
        dir
    }

    #[test]
    fn detection() {
        type Files<'a> = &'a [(&'a str, &'a str)];
        let cases: &[(Files, Option<&str>)] = &[
            (&[("Cargo.toml", "[package]")], Some("cargo test")),
            (
                &[("package.json", r#"{"scripts":{"test":"vitest run"}}"#)],
                Some("npm test"),
            ),
            (
                &[
                    ("package.json", r#"{"scripts":{"test":"jest"}}"#),
                    ("pnpm-lock.yaml", ""),
                ],
                Some("pnpm test"),
            ),
            (
                &[(
                    "package.json",
                    r#"{"scripts":{"test":"echo \"Error: no test specified\" && exit 1"}}"#,
                )],
                None,
            ),
            (&[("package.json", r#"{"scripts":{"build":"tsc"}}"#)], None),
            (
                &[("pyproject.toml", "[tool.pytest.ini_options]\naddopts = \"-q\"\n")],
                Some("pytest"),
            ),
            (&[("setup.cfg", "[tool:pytest]\n")], Some("pytest")),
            (&[("tox.ini", "[tox]\n")], None),
            (&[("go.mod", "module x\n")], Some("go test ./...")),
            (
                &[("Makefile", "all:\n\tcc x.c\ntest: all\n\t./t\ncheck: test\n")],
                Some("make check"),
            ),
            (&[("Makefile", "test:\n\t./t\n")], Some("make test")),
            (&[("Makefile", "TEST := 1\ntest_x:\n\t./t\n")], None),
            (&[("README.md", "hi")], None),
        ];
        for (files, want) in cases {
            let dir = project(files);
            assert_eq!(detect_check(&dir).as_deref(), *want, "{files:?}");
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn finding_the_check_in_a_command() {
        assert!(find_check("cargo test", "cargo test").is_some());
        assert!(find_check("cargo  test -p core 2>&1", "cargo test").is_some());
        assert!(find_check("cd web && npm run test", "npm test").is_some());
        assert!(find_check("npm t", "npm test").is_some());
        assert!(find_check("cargo testx", "cargo test").is_none());
        assert!(find_check("cargo build", "cargo test").is_none());
        assert!(find_check("python -m pytest -q", "pytest").is_some());
        assert!(find_check("pytest-watch", "pytest").is_none());
        assert!(find_check("RUST_LOG=debug cargo test", "cargo test").is_some());
        assert!(find_check("timeout 600 cargo test --workspace", "cargo test").is_some());
        assert!(find_check("cargo build && cargo test 2>&1 | tail -30", "cargo test").is_some());
        assert!(find_check("bash -lc 'cd app && cargo test'", "cargo test").is_some());
        assert!(find_check("sh -c \"npm test\"", "npm test").is_some());
        assert!(find_check("(cd web && npm test)", "npm test").is_some());
        // Mentioning the check isn't running it.
        assert!(find_check("grep -n \"cargo test\" README.md", "cargo test").is_none());
        assert!(find_check("grep -rn cargo test docs/", "cargo test").is_none());
        assert!(find_check("echo cargo test", "cargo test").is_none());
        assert!(find_check("git commit -m 'run cargo test first'", "cargo test").is_none());
        assert!(find_check("ls # then cargo test", "cargo test").is_none());
        assert!(find_check("cat log | grep cargo test", "cargo test").is_none());
        assert!(find_check("cargo test --no-run", "cargo test").is_none());
        assert!(find_check("pytest --collect-only -q", "pytest").is_none());
        assert!(find_check("cargo test -- --list", "cargo test").is_none());
        // ...but it is when the same command also runs it.
        assert!(find_check("echo starting; cargo test", "cargo test").is_some());
        assert!(find_check("cargo test --no-run && cargo test", "cargo test").is_some());
    }

    #[test]
    fn when_the_exit_code_is_the_checks() {
        let ok = |c: &str| exit_code_is_the_checks(c, "cargo test");
        assert!(ok("cargo test"));
        assert!(ok("cargo test 2>&1"));
        assert!(ok("cd x && cargo test && echo done"));
        assert!(ok("cargo test --features 'a|b'"));
        assert!(ok("set -o pipefail; cargo test 2>&1 | tail -20"));
        assert!(!ok("cargo test 2>&1 | tail -20"));
        assert!(!ok("cargo test; echo done"));
        assert!(!ok("cargo test || true"));
        assert!(!ok("cargo test &"));
        assert!(!ok("cargo test\necho done"));
        assert!(ok("cargo test &> log.txt"));
    }

    #[test]
    fn reading_outcomes_from_output() {
        assert_eq!(
            outcome_from_output("test result: ok. 5 passed; 0 failed;"),
            Outcome::Passed
        );
        assert_eq!(
            outcome_from_output("test result: FAILED. 4 passed; 1 failed;"),
            Outcome::Failed
        );
        assert_eq!(outcome_from_output("===== 12 passed in 0.3s ====="), Outcome::Passed);
        assert_eq!(
            outcome_from_output("===== 1 failed, 11 passed in 0.3s ====="),
            Outcome::Failed
        );
        assert_eq!(outcome_from_output("ok  \texample.com/x\t0.01s"), Outcome::Passed);
        assert_eq!(
            outcome_from_output("--- FAIL: TestX\nFAIL\texample.com/x"),
            Outcome::Failed
        );
        assert_eq!(outcome_from_output("error[E0425]: cannot find value"), Outcome::Failed);
        assert_eq!(outcome_from_output("all good"), Outcome::Unknown);
    }

    #[test]
    fn tracking() {
        let mut t = Tracker::default();
        // Nothing changed: nothing to check.
        assert_eq!(t.verdict("cargo test"), None);
        // A change, then finishing without a run: sent back.
        t.changed();
        let m = t.verdict("cargo test").unwrap();
        assert!(m.contains("hasn't run since your last change"), "{m}");
        assert!(m.contains("`cargo test`"));
        // A passing run: may finish.
        t.ran(Outcome::Passed);
        assert_eq!(t.verdict("cargo test"), None);
        // Another change after it: sent back again.
        t.changed();
        assert!(t.verdict("cargo test").is_some());
        // A failing run: sent back with that.
        t.ran(Outcome::Failed);
        let m = t.verdict("cargo test").unwrap();
        assert!(m.contains("failed on its last run"), "{m}");
        // The same state a second time: the same message; a third: left alone.
        assert_eq!(t.verdict("cargo test").unwrap(), m);
        assert_eq!(t.verdict("cargo test"), None);
        // A new run that passes clears it.
        t.ran(Outcome::Passed);
        assert_eq!(t.verdict("cargo test"), None);
        // A piped run whose result is unknown.
        t.changed();
        t.ran(Outcome::Unknown);
        assert!(t.verdict("cargo test").unwrap().contains("piped"));
    }
}
