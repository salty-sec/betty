//! The syntax check for one file: which program reads it, how, and what its complaints mean.
//!
//! Every check here only parses. These checks run by themselves after each edit, without anyone approving them, so
//! none of them may run the project's code: no imports, no build scripts, no annotation processors, no compiler
//! plugins, no tools found inside the project unless the person trusts it.

use crate::{
    lang::{Language, Shell, language_of},
    run::{Job, Ran, RunError, TempDir, run, which},
};
use regex::Regex;
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::LazyLock,
    time::Duration,
};

/// Files larger than this aren't checked: a generated or vendored file that size isn't something the model wrote by
/// hand, and reading it would only slow every edit down.
pub const MAX_FILE: u64 = 5 * 1024 * 1024;

/// The most complaints kept from one check. The first few are the ones that matter; later ones often follow from them.
pub const MAX_ERRORS: usize = 20;

/// The longest one complaint is allowed to be, in characters.
const MAX_LINE: usize = 240;

/// What the syntax check found in a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileCheck {
    /// It parses.
    Clean,
    /// It doesn't. Each entry reads `path:line:col: message`, the path relative to the project when it is inside it.
    Errors(Vec<String>),
    /// No syntax check knows this kind of file.
    Unsupported,
    /// The program that checks this kind of file isn't installed. Holds its name (`javac`, `rustfmt`, `typescript`).
    CheckerMissing(String),
    /// The file wasn't checked, or not fully, for the reason given (too large, a header that couldn't be found, the
    /// checker gave up). Not the file's fault, as far as anyone can tell. The reason reads well after "couldn't be
    /// fully checked:" (`the header foo.h wasn't found`, `it is larger than 5 MB`).
    Skipped(String),
}

/// How checks are run.
#[derive(Clone, Debug)]
pub(crate) struct Settings<'a> {
    pub project: &'a Path,
    pub timeout: Duration,
    /// The person trusts the project, so a TypeScript compiler installed inside it may be used.
    pub trusted: bool,
}

/// Check one file's syntax. `path` may be relative to `project` or absolute; the project is where checkers run and
/// where paths in the result are written relative to. Uses the default time limit (20 seconds) and never runs
/// anything installed inside the project (see [`crate::ChecksConfig::trusted`]).
pub async fn check_file(path: &Path, project: &Path) -> FileCheck {
    let settings = Settings {
        project,
        timeout: crate::DEFAULT_TIMEOUT,
        trusted: false,
    };
    check_with(path, &settings).await
}

pub(crate) async fn check_with(path: &Path, s: &Settings<'_>) -> FileCheck {
    // Always absolute, so a file name can never be read as one of a checker's options (`-x.c`), and paths in
    // checkers' messages can be matched back to the file.
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        s.project.join(path)
    };
    let path = std::path::absolute(&joined).unwrap_or(joined);
    let Some(lang) = language_of(&path) else {
        return FileCheck::Unsupported;
    };
    match std::fs::metadata(&path) {
        Ok(m) if !m.is_file() => return FileCheck::Skipped("it isn't a regular file".into()),
        Ok(m) if m.len() > MAX_FILE => {
            return FileCheck::Skipped(format!("it is larger than {} MB", MAX_FILE / 1024 / 1024));
        }
        Ok(_) => {}
        Err(e) => return FileCheck::Skipped(format!("it couldn't be read: {e}")),
    }
    let shown = shown_path(s.project, &path);
    match lang {
        Language::Python => python(&path, &shown, s).await,
        Language::JavaScript => javascript(&path, &shown, s).await,
        Language::Jsx => typescript(&path, &shown, "JSX", s).await,
        // .mts and .cts are read the same way as .ts.
        Language::TypeScript => typescript(&path, &shown, "TS", s).await,
        Language::Tsx => typescript(&path, &shown, "TSX", s).await,
        Language::C => {
            let cpp = path.extension().is_some_and(|e| e == "h") && header_is_cpp(&path);
            c_family(&path, cpp, s).await
        }
        Language::Cpp => c_family(&path, true, s).await,
        Language::Rust => rust(&path, &shown, s).await,
        Language::Java => java(&path, s).await,
        Language::Shell(shell) => shell_script(&path, &shown, shell, s).await,
        Language::Json => json(&path, &shown),
        // Pages are loaded by the page checker, which `Checks` holds; there is no syntax check for them here.
        Language::Html => FileCheck::Unsupported,
    }
}

/// A path as the model should see it: relative to the project when inside it, in full otherwise.
pub(crate) fn shown_path(project: &Path, path: &Path) -> String {
    betty_tools::paths::relative_to(project, path)
}

/// One complaint, written the way compilers write them.
fn diag(shown: &str, line: u64, col: u64, message: &str) -> String {
    let message = one_line(message);
    match (line, col) {
        (0, _) => format!("{shown}: {message}"),
        (l, 0) => format!("{shown}:{l}: {message}"),
        (l, c) => format!("{shown}:{l}:{c}: {message}"),
    }
}

/// Squeeze a message onto one line and keep it short.
fn one_line(message: &str) -> String {
    let joined = message.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.chars().count() <= MAX_LINE {
        joined
    } else {
        let cut: String = joined.chars().take(MAX_LINE).collect();
        format!("{cut}...")
    }
}

/// What a failure to run a checker means for the result.
fn run_failed(program: &str, e: RunError, timeout: Duration) -> FileCheck {
    match e {
        RunError::Missing => FileCheck::CheckerMissing(program.into()),
        RunError::TimedOut => FileCheck::Skipped(format!("{program} took longer than {} seconds", timeout.as_secs())),
        RunError::Failed(why) => FileCheck::Skipped(format!("{program} couldn't be run: {why}")),
    }
}

fn first_line(text: &str) -> String {
    one_line(
        text.lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("no output"),
    )
}

fn errors_or_clean(errors: Vec<String>) -> FileCheck {
    if errors.is_empty() {
        FileCheck::Clean
    } else {
        FileCheck::Errors(errors)
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Python

/// Parses the file with the `ast` module: nothing is imported or run, and no bytecode is written. The path comes in
/// as an argument, never as part of the program text.
const PYTHON_SCRIPT: &str = r#"
import ast, sys
p = sys.argv[1]
with open(p, "rb") as f:
    src = f.read()
try:
    ast.parse(src, filename=p)
except SyntaxError as e:
    print(f"{e.lineno or 0}\t{e.offset or 0}\t{e.msg}")
    sys.exit(1)
except (ValueError, RecursionError, MemoryError) as e:
    print(f"0\t0\t{e}")
    sys.exit(1)
"#;

async fn python(path: &Path, shown: &str, s: &Settings<'_>) -> FileCheck {
    let Some(python) = which("python3") else {
        return FileCheck::CheckerMissing("python3".into());
    };
    // -I: isolated (the project's folder isn't on the import path, PYTHON* variables are ignored); -B: no bytecode
    // files; -W ignore: warnings about the code (an odd escape in a string) aren't syntax errors.
    let ran = run(Job {
        program: &python,
        args: vec![
            OsStr::new("-I"),
            OsStr::new("-B"),
            OsStr::new("-W"),
            OsStr::new("ignore"),
            OsStr::new("-c"),
            OsStr::new(PYTHON_SCRIPT),
            path.as_os_str(),
        ],
        cwd: s.project,
        stdin: None,
        env_remove: &[],
        timeout: s.timeout,
    })
    .await;
    let ran = match ran {
        Ok(r) => r,
        Err(e) => return run_failed("python3", e, s.timeout),
    };
    if ran.success() {
        return FileCheck::Clean;
    }
    let errors: Vec<String> = ran
        .stdout
        .lines()
        .filter_map(|l| {
            let mut parts = l.splitn(3, '\t');
            let line = parts.next()?.parse().ok()?;
            let col = parts.next()?.parse().ok()?;
            Some(diag(shown, line, col, parts.next()?))
        })
        .collect();
    if errors.is_empty() {
        FileCheck::Skipped(format!("python3 failed: {}", first_line(&ran.stderr)))
    } else {
        FileCheck::Errors(errors)
    }
}

// ---------------------------------------------------------------------------------------------------------------
// JavaScript

async fn javascript(path: &Path, shown: &str, s: &Settings<'_>) -> FileCheck {
    let Some(node) = which("node") else {
        return FileCheck::CheckerMissing("node".into());
    };
    let text = match std::fs::read(path) {
        Ok(t) => t,
        Err(e) => return FileCheck::Skipped(format!("it couldn't be read: {e}")),
    };
    let ext = path.extension().and_then(OsStr::to_str).unwrap_or("");
    // A `.js` file with `import` or `export` statements is an ES module, and is read as one straight away. `node
    // --check` can't be trusted with such a file: when it guesses that a `.js` file is a module (Node 22 and newer
    // do this for files with no `"type"` in package.json), it reports success without reading the file as a module
    // at all, so a broken module passes. Reading it from standard input with `--input-type=module` reads it properly.
    let as_module = ext == "js" && looks_like_module(&String::from_utf8_lossy(&text));
    let ran = if as_module {
        node_check_module(&node, &text, s).await
    } else {
        // `node --check` parses the file and stops; nothing is run or imported.
        run(Job {
            program: &node,
            args: vec![OsStr::new("--check"), path.as_os_str()],
            cwd: s.project,
            stdin: None,
            env_remove: &[],
            timeout: s.timeout,
        })
        .await
    };
    let ran = match ran {
        Ok(r) => r,
        Err(e) => return run_failed("node", e, s.timeout),
    };
    if ran.success() {
        return FileCheck::Clean;
    }
    let Some(found) = node_syntax_error(&ran.stderr) else {
        return FileCheck::Skipped(format!("node failed: {}", first_line(&ran.stderr)));
    };
    // JSX in a `.js` file is common in React projects. Node can't read it, the TypeScript parser can.
    if found.message.contains("Unexpected token '<'") && ext != "mjs" && ext != "cjs" {
        return match typescript(path, shown, "JSX", s).await {
            FileCheck::CheckerMissing(_) => {
                FileCheck::Skipped("it looks like JSX, which needs the TypeScript compiler to check".into())
            }
            other => other,
        };
    }
    // Older versions of Node read a `.js` file as CommonJS unless package.json says otherwise, and so stop at the
    // first `import` that the test above didn't spot. Read it again as a module before calling that an error.
    if !as_module
        && ext == "js"
        && (found.message.contains("Cannot use import statement outside a module")
            || found.message.contains("Unexpected token 'export'"))
    {
        return match node_check_module(&node, &text, s).await {
            Ok(r) if r.success() => FileCheck::Clean,
            Ok(r) => match node_syntax_error(&r.stderr) {
                Some(e) => FileCheck::Errors(vec![diag(shown, e.line, e.col, &e.message)]),
                None => FileCheck::Skipped(format!("node failed: {}", first_line(&r.stderr))),
            },
            Err(e) => run_failed("node", e, s.timeout),
        };
    }
    FileCheck::Errors(vec![diag(shown, found.line, found.col, &found.message)])
}

/// Parse `text` as an ES module, fed on standard input.
async fn node_check_module(node: &Path, text: &[u8], s: &Settings<'_>) -> Result<Ran, RunError> {
    run(Job {
        program: node,
        args: vec![OsStr::new("--input-type=module"), OsStr::new("--check")],
        cwd: s.project,
        stdin: Some(text),
        env_remove: &[],
        timeout: s.timeout,
    })
    .await
}

/// Whether JavaScript source has a static `import` or `export` statement (or `import.meta`), which only a module
/// may have. `import(...)` loads a module from anywhere and doesn't count; nor does CommonJS's `exports.x = ...`.
pub(crate) fn looks_like_module(text: &str) -> bool {
    static MODULE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?m)^[ \t]*(?:import(?:[ \t]+[\w*{"']|[ \t]*[{*"']|\.meta\b)|export(?:[ \t]+[\w*{]|[ \t]*[{*]))"#)
            .unwrap()
    });
    MODULE.is_match(text)
}

struct NodeError {
    line: u64,
    col: u64,
    message: String,
}

/// Read Node's report of a syntax error:
///
/// ```text
/// /path/to/file.js:2
/// let b = a +* 2;
///            ^
///
/// SyntaxError: Unexpected token '*'
///     at ...
/// ```
fn node_syntax_error(stderr: &str) -> Option<NodeError> {
    static WHERE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r":(\d+)$").unwrap());
    static WHAT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:\w*Error): (.+)$").unwrap());
    let lines: Vec<&str> = stderr.lines().collect();
    let message = lines.iter().find_map(|l| WHAT.captures(l.trim_end()))?[1].to_string();
    let mut line = 0;
    let mut col = 0;
    if let Some(i) = lines.iter().position(|l| !l.trim().is_empty())
        && let Some(c) = WHERE.captures(lines[i].trim_end())
    {
        line = c[1].parse().unwrap_or(0);
        // The source line, then a line with a caret under the spot.
        if let Some(caret) = lines.get(i + 2)
            && caret.trim() == "^"
            && let Some(at) = caret.find('^')
        {
            col = caret[..at].chars().count() as u64 + 1;
        }
    }
    Some(NodeError { line, col, message })
}

// ---------------------------------------------------------------------------------------------------------------
// TypeScript (and JSX)

/// Parses the file with the TypeScript compiler's own parser and prints its parse errors, one per line, as
/// `line:col: message`. The compiler's path, the file and the kind of script come in as arguments.
/// `parseDiagnostics` has held a parsed file's syntax errors since TypeScript 1.x; if a future version drops it,
/// `transpileModule`'s diagnostics (syntax errors only) are used instead.
const TS_SCRIPT: &str = r#"
const [tsPath, file, kindName] = process.argv.slice(1);
let ts;
try { ts = require(tsPath); } catch (e) { process.stderr.write(String(e)); process.exit(3); }
const text = require("fs").readFileSync(file, "utf8");
const sf = ts.createSourceFile(file, text, ts.ScriptTarget.Latest, true, ts.ScriptKind[kindName]);
let diags = sf.parseDiagnostics;
if (!Array.isArray(diags)) {
  diags = ts.transpileModule(text, { fileName: file, reportDiagnostics: true }).diagnostics || [];
}
for (const d of diags.slice(0, 50)) {
  const at = d.start === undefined ? { line: -1, character: -1 } : sf.getLineAndCharacterOfPosition(d.start);
  const msg = ts.flattenDiagnosticMessageText(d.messageText, " ").replace(/\s+/g, " ");
  process.stdout.write(`${at.line + 1}\t${at.character + 1}\t${msg}\n`);
}
process.exitCode = diags.length ? 1 : 0;
"#;

async fn typescript(path: &Path, shown: &str, kind: &str, s: &Settings<'_>) -> FileCheck {
    let Some(node) = which("node") else {
        return FileCheck::CheckerMissing("node".into());
    };
    let Some(ts) = find_typescript(path, s.project, s.trusted) else {
        return FileCheck::CheckerMissing("typescript".into());
    };
    let ran = match run(Job {
        program: &node,
        args: vec![
            OsStr::new("-e"),
            OsStr::new(TS_SCRIPT),
            OsStr::new("--"),
            ts.as_os_str(),
            path.as_os_str(),
            OsStr::new(kind),
        ],
        cwd: s.project,
        stdin: None,
        env_remove: &[],
        timeout: s.timeout,
    })
    .await
    {
        Ok(r) => r,
        Err(e) => return run_failed("node", e, s.timeout),
    };
    match ran.code {
        Some(0) => FileCheck::Clean,
        Some(3) => FileCheck::CheckerMissing("typescript".into()),
        _ => {
            let errors: Vec<String> = ran
                .stdout
                .lines()
                .filter_map(|l| {
                    let mut parts = l.splitn(3, '\t');
                    let line: i64 = parts.next()?.parse().ok()?;
                    let col: i64 = parts.next()?.parse().ok()?;
                    Some(diag(shown, line.max(0) as u64, col.max(0) as u64, parts.next()?))
                })
                .take(MAX_ERRORS)
                .collect();
            if errors.is_empty() {
                FileCheck::Skipped(format!("the TypeScript parser failed: {}", first_line(&ran.stderr)))
            } else {
                FileCheck::Errors(errors)
            }
        }
    }
}

/// Find the TypeScript compiler's `lib/typescript.js`.
///
/// When the person trusts the project, the project's own copy comes first (the nearest `node_modules/typescript`
/// from the file's folder up to the project's root), because it matches the syntax the project uses. Otherwise only a
/// copy installed outside the project is used: running a script that came with the project, automatically and
/// without asking, is running the project's code. Outside the project, the copy `tsc` on `PATH` belongs to (links
/// followed: npm installs `bin/tsc` as a link to `.../typescript/bin/tsc`), then the global `node_modules` next to
/// `node` or `tsc`.
pub(crate) fn find_typescript(file: &Path, project: &Path, trusted: bool) -> Option<PathBuf> {
    const LIB: &str = "lib/typescript.js";
    let project = betty_tools::paths::real(project);
    if trusted {
        let mut dir = file.parent().map(betty_tools::paths::real);
        while let Some(d) = dir {
            let candidate = d.join("node_modules/typescript").join(LIB);
            if candidate.is_file() {
                return Some(candidate);
            }
            if d == project || !d.starts_with(&project) {
                break;
            }
            dir = d.parent().map(Path::to_path_buf);
        }
    }
    let outside = |p: &Path| !betty_tools::paths::real(p).starts_with(&project);
    let mut candidates = Vec::new();
    if let Some(tsc) = which("tsc") {
        if let Ok(real) = std::fs::canonicalize(&tsc)
            && let Some(package) = real.parent().and_then(Path::parent)
        {
            // .../typescript/bin/tsc -> .../typescript
            candidates.push(package.join(LIB));
        }
        if let Some(bin) = tsc.parent() {
            candidates.push(bin.join("../lib/node_modules/typescript").join(LIB));
        }
    }
    if let Some(bin) = which("node").as_deref().and_then(Path::parent) {
        candidates.push(bin.join("../lib/node_modules/typescript").join(LIB));
    }
    candidates
        .into_iter()
        .map(|c| betty_tools::paths::normalize(&c))
        .find(|c| c.is_file() && outside(c))
}

// ---------------------------------------------------------------------------------------------------------------
// C and C++

/// How many times a missing header is looked for in the project before giving up on the file.
const HEADER_ROUNDS: usize = 4;

async fn c_family(path: &Path, cpp: bool, s: &Settings<'_>) -> FileCheck {
    let names: &[&str] = if cpp {
        &["c++", "g++", "clang++"]
    } else {
        &["cc", "gcc", "clang"]
    };
    let Some(compiler) = names.iter().find_map(|n| which(n)) else {
        return FileCheck::CheckerMissing(names[0].into());
    };
    let program = compiler
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or(names[0])
        .to_string();
    let mut includes: Vec<PathBuf> = Vec::new();
    if let Some(dir) = path.parent() {
        includes.push(dir.to_path_buf());
    }
    for sub in ["include", "src", "inc"] {
        let d = s.project.join(sub);
        if d.is_dir() && !includes.contains(&d) {
            includes.push(d);
        }
    }
    for _ in 0..HEADER_ROUNDS {
        let include_args: Vec<std::ffi::OsString> = includes
            .iter()
            .map(|d| {
                let mut a = std::ffi::OsString::from("-I");
                a.push(d);
                a
            })
            .collect();
        // -fsyntax-only: parse and check, write nothing. -w: warnings aren't syntax errors. No flags from the
        // project's build files are used: some (-fplugin, -load) would load the project's code.
        let mut args: Vec<&OsStr> = vec![
            OsStr::new("-fsyntax-only"),
            OsStr::new("-w"),
            OsStr::new("-fmax-errors=20"),
            OsStr::new("-fdiagnostics-color=never"),
            OsStr::new("-x"),
            OsStr::new(if cpp { "c++" } else { "c" }),
        ];
        args.extend(include_args.iter().map(|a| a.as_os_str()));
        args.push(path.as_os_str());
        let ran = match run(Job {
            program: &compiler,
            args,
            cwd: s.project,
            stdin: None,
            env_remove: &[],
            timeout: s.timeout,
        })
        .await
        {
            Ok(r) => r,
            Err(e) => return run_failed(&program, e, s.timeout),
        };
        if ran.success() {
            return FileCheck::Clean;
        }
        let parsed = parse_c_output(&ran.stderr, s.project);
        if !parsed.errors.is_empty() {
            return FileCheck::Errors(parsed.errors);
        }
        let Some(header) = parsed.missing_header else {
            if parsed.outside > 0 {
                // What it complained about is outside the project, and isn't shown.
                return FileCheck::Skipped(format!("{program} reported errors only in files outside the project"));
            }
            if parsed.dropped > 0 {
                // Every complaint was about names or types, none about the text.
                return FileCheck::Clean;
            }
            return FileCheck::Skipped(format!("{program} failed: {}", first_line(&ran.stderr)));
        };
        let (project, wanted) = (s.project.to_path_buf(), header.clone());
        let found = tokio::task::spawn_blocking(move || find_header(&project, &wanted))
            .await
            .ok()
            .flatten();
        match found {
            Some(dir) if !includes.contains(&dir) => includes.push(dir),
            _ => {
                return FileCheck::Skipped(format!("the header {header} wasn't found"));
            }
        }
    }
    FileCheck::Skipped("too many of the headers it includes weren't found".into())
}

struct COutput {
    errors: Vec<String>,
    /// How many errors were dropped as not being about the text (see [`C_NOT_SYNTAX`]).
    dropped: usize,
    /// How many errors were in files outside the project, and left out.
    outside: usize,
    missing_header: Option<String>,
}

/// gcc's and clang's complaints that come from looking names up or checking types, not from reading the text. The
/// compiler is run without the project's build flags, so a macro the build defines (`-DVERSION=...`), a type from a
/// generated header or a function from a library the build links can look missing when nothing is wrong. Reporting
/// those would send the model off to "fix" working code, so only errors in the text itself are kept; the project's
/// own build and tests catch the rest. An `#error` line is dropped for the same reason: it usually fires because a
/// setting the build would have passed is missing.
const C_NOT_SYNTAX: &[&str] = &[
    "undeclared",
    "implicit declaration",
    "unknown type name",
    "has no member",
    "no member named",
    "incomplete type",
    "conflicting types",
    "too few arguments",
    "too many arguments",
    "incompatible",
    "redefinition of",
    "redeclaration of",
    "undefined type",
    "not declared",
    "is not a member of",
    "does not name a type",
    "no matching",
    "call to undeclared",
    "cannot convert",
    "invalid conversion",
    "request for member",
    "storage size",
    "#error",
    "is not a namespace",
    "is not a class",
    "is not a type",
    "has not been declared",
];

/// Read gcc's or clang's complaints. Errors in the text are kept; warnings and notes aren't (they come with `-w` off
/// only anyway), nor are the errors listed in [`C_NOT_SYNTAX`]. A header that can't be found stops the compiler; it
/// is reported separately, since it says nothing about the file's syntax.
///
/// Errors in files outside the project are left out too. A compiler quotes the text it complains about, so an
/// `#include` of a file outside the project (`#include "/home/me/.aws/credentials"`) would otherwise put pieces of
/// that file in front of the model, which only ever sees the project's files without asking.
fn parse_c_output(stderr: &str, project: &Path) -> COutput {
    static LINE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(.+?):(\d+):(\d+): (fatal error|error): (.*)$").unwrap());
    static GCC_MISSING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(.+?): No such file or directory$").unwrap());
    static CLANG_MISSING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^'(.+?)' file not found").unwrap());
    let mut out = COutput {
        errors: Vec::new(),
        dropped: 0,
        outside: 0,
        missing_header: None,
    };
    let real_project = std::fs::canonicalize(project).unwrap_or_else(|_| project.to_path_buf());
    for l in stderr.lines() {
        let Some(c) = LINE.captures(l) else { continue };
        let file = Path::new(&c[1]);
        let file = if file.is_absolute() {
            file.to_path_buf()
        } else {
            project.join(file)
        };
        if !inside_project(&real_project, &file) {
            out.outside += 1;
            continue;
        }
        let message = &c[5];
        if &c[4] == "fatal error"
            && let Some(m) = GCC_MISSING
                .captures(message)
                .or_else(|| CLANG_MISSING.captures(message))
        {
            out.missing_header = Some(m[1].to_string());
            continue;
        }
        if C_NOT_SYNTAX.iter().any(|n| message.contains(n)) {
            out.dropped += 1;
            continue;
        }
        if out.errors.len() < MAX_ERRORS {
            out.errors.push(diag(
                &shown_path(project, &file),
                c[2].parse().unwrap_or(0),
                c[3].parse().unwrap_or(0),
                message,
            ));
        }
    }
    out
}

/// Whether `file` is inside the project (`real_project`, with links resolved). The file is resolved too, so neither a
/// link nor `..` can lead out; a file that doesn't exist (or can't be resolved) isn't inside.
fn inside_project(real_project: &Path, file: &Path) -> bool {
    std::fs::canonicalize(file).is_ok_and(|f| f.starts_with(real_project))
}

/// Look for a header in the project (the way git sees it, ignored files skipped) and return the folder to add with
/// `-I` so that `#include "<name>"` finds it. Bounded, so a huge project doesn't stall an edit.
fn find_header(project: &Path, name: &str) -> Option<PathBuf> {
    let wanted = Path::new(name);
    let depth = wanted.components().count();
    let walker = ignore::WalkBuilder::new(project).max_depth(Some(12)).build();
    for entry in walker.take(50_000).flatten() {
        let p = entry.path();
        if p.ends_with(wanted) && entry.file_type().is_some_and(|t| t.is_file()) {
            let mut dir = p.to_path_buf();
            for _ in 0..depth {
                dir.pop();
            }
            return Some(dir);
        }
    }
    None
}

/// Whether a `.h` file is C++: it uses C++ syntax, or the folder it is in has C++ sources and no C ones.
fn header_is_cpp(path: &Path) -> bool {
    static CPP: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?m)^\s*(namespace\s+\w|template\s*<|class\s+\w+[^;]*\{|#include\s*<(iostream|string|vector|memory|map)>|extern\s+\x22C\x22)",
        )
        .unwrap()
    });
    if let Ok(text) = std::fs::read_to_string(path) {
        // `extern "C"` alone is how C headers make themselves usable from C++; only count it with other signs.
        let signs = CPP.find_iter(&text).filter(|m| !m.as_str().contains("extern")).count();
        if signs > 0 {
            return true;
        }
    }
    let Some(dir) = path.parent() else { return false };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    let (mut c, mut cpp) = (false, false);
    for e in entries.flatten().take(2_000) {
        match e.path().extension().and_then(OsStr::to_str) {
            Some("c") => c = true,
            Some("cpp" | "cc" | "cxx") => cpp = true,
            _ => {}
        }
    }
    cpp && !c
}

// ---------------------------------------------------------------------------------------------------------------
// Rust

async fn rust(path: &Path, shown: &str, s: &Settings<'_>) -> FileCheck {
    let Some(rustfmt) = which("rustfmt") else {
        return FileCheck::CheckerMissing("rustfmt".into());
    };
    let text = match std::fs::read(path) {
        Ok(t) => t,
        Err(e) => return FileCheck::Skipped(format!("it couldn't be read: {e}")),
    };
    let edition = rust_edition(path);
    // The text goes in on standard input, so rustfmt reads this file alone and doesn't follow its `mod` lines. It
    // runs in `/`, not in the project: rustup picks the toolchain from a `rust-toolchain.toml` in the working folder
    // or above it, and a project's file could name a toolchain to download or a program of its own to run.
    let ran = match run(Job {
        program: &rustfmt,
        args: vec![
            OsStr::new("--edition"),
            OsStr::new(&edition),
            OsStr::new("--emit"),
            OsStr::new("stdout"),
        ],
        cwd: Path::new("/"),
        stdin: Some(&text),
        env_remove: &[],
        timeout: s.timeout,
    })
    .await
    {
        Ok(r) => r,
        Err(e) => return run_failed("rustfmt", e, s.timeout),
    };
    if ran.success() {
        return FileCheck::Clean;
    }
    if ran.stderr.contains("is not installed") {
        return FileCheck::CheckerMissing("rustfmt".into());
    }
    let errors = parse_rustfmt(&ran.stderr, shown);
    if errors.is_empty() {
        FileCheck::Skipped(format!("rustfmt failed: {}", first_line(&ran.stderr)))
    } else {
        FileCheck::Errors(errors)
    }
}

/// Read rustfmt's parse errors: `error: message` followed by ` --> <stdin>:line:col`. Its own internal complaints
/// (`error[internal]`, about formatting) aren't syntax errors and are skipped.
fn parse_rustfmt(stderr: &str, shown: &str) -> Vec<String> {
    static ERROR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^error(?:\[E\d+\])?: (.*)$").unwrap());
    static AT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*-->\s*<stdin>:(\d+):(\d+)").unwrap());
    let mut errors = Vec::new();
    let mut pending: Option<String> = None;
    for l in stderr.lines() {
        if let Some(c) = ERROR.captures(l) {
            if let Some(m) = pending.take() {
                errors.push(diag(shown, 0, 0, &m));
            }
            pending = Some(c[1].to_string());
        } else if let Some(c) = AT.captures(l)
            && let Some(m) = pending.take()
        {
            errors.push(diag(shown, c[1].parse().unwrap_or(0), c[2].parse().unwrap_or(0), &m));
        }
    }
    if let Some(m) = pending {
        errors.push(diag(shown, 0, 0, &m));
    }
    errors.truncate(MAX_ERRORS);
    errors
}

/// The Rust edition a file is written in: from the nearest `Cargo.toml` above it (following `edition.workspace =
/// true` to the workspace's `Cargo.toml`), or 2021 when none says.
pub(crate) fn rust_edition(file: &Path) -> String {
    const DEFAULT: &str = "2021";
    let mut dir = file.parent();
    let mut from_workspace = false;
    let mut steps = 0;
    while let Some(d) = dir {
        steps += 1;
        if steps > 32 {
            break;
        }
        let manifest = d.join("Cargo.toml");
        if let Ok(text) = std::fs::read_to_string(&manifest)
            && let Ok(table) = text.parse::<toml::Table>()
        {
            if !from_workspace && let Some(package) = table.get("package").and_then(|p| p.as_table()) {
                match package.get("edition") {
                    Some(toml::Value::String(e)) => return valid_edition(e).unwrap_or(DEFAULT).into(),
                    Some(toml::Value::Table(t)) if t.get("workspace").and_then(|w| w.as_bool()) == Some(true) => {
                        from_workspace = true;
                    }
                    // A package with no edition is on 2015, as Cargo reads it.
                    None => return "2015".into(),
                    _ => return DEFAULT.into(),
                }
            }
            if let Some(e) = table
                .get("workspace")
                .and_then(|w| w.get("package"))
                .and_then(|p| p.get("edition"))
                .and_then(|e| e.as_str())
            {
                if from_workspace {
                    return valid_edition(e).unwrap_or(DEFAULT).into();
                }
            } else if from_workspace && table.contains_key("workspace") {
                return DEFAULT.into();
            }
        }
        dir = d.parent();
    }
    DEFAULT.into()
}

fn valid_edition(e: &str) -> Option<&'static str> {
    ["2015", "2018", "2021", "2024"].into_iter().find(|v| *v == e)
}

// ---------------------------------------------------------------------------------------------------------------
// Java

/// javac's complaints that come from looking up names, not from reading the text. With nothing on the class path,
/// any file that uses another class gets these, so they are never reported. With the stop options below, javac never
/// gets that far on JDK 9 and newer; this list is the safety net for older ones.
const JAVA_NOT_SYNTAX: &[&str] = &[
    "cannot find symbol",
    "does not exist",
    "cannot access",
    "is not abstract and does not override",
    "incompatible types",
    "should be declared in a file named",
    "cannot be applied to",
    "has private access",
    "is already defined",
    "unreported exception",
    "might not have been initialized",
    "missing return statement",
    "non-static",
    "cannot be dereferenced",
    "bad operand",
    "no suitable",
    "is not public",
    "unreachable statement",
];

async fn java(path: &Path, s: &Settings<'_>) -> FileCheck {
    let Some(javac) = which("javac") else {
        return FileCheck::CheckerMissing("javac".into());
    };
    let out = match TempDir::new() {
        Ok(d) => d,
        Err(e) => return FileCheck::Skipped(format!("no temporary folder for javac: {e}")),
    };
    // -proc:none: no annotation processors (they are code). -implicit:none: don't compile other files it finds.
    // -d: anything it writes goes to a temporary folder, never next to the source.
    // -XDshould-stop.ifError=PARSE and -XDshould-stop.ifNoError=PARSE (javac's hidden options, JDK 9 and newer):
    // stop after parsing, so a file that uses classes javac can't see isn't reported for that. The JDK 8 names of
    // the same options are passed too; javac ignores -XD options it doesn't know.
    let ran = match run(Job {
        program: &javac,
        args: vec![
            OsStr::new("-proc:none"),
            OsStr::new("-implicit:none"),
            OsStr::new("-nowarn"),
            OsStr::new("-Xlint:none"),
            OsStr::new("-encoding"),
            OsStr::new("UTF-8"),
            OsStr::new("-Xmaxerrs"),
            OsStr::new("20"),
            OsStr::new("-XDshould-stop.ifError=PARSE"),
            OsStr::new("-XDshould-stop.ifNoError=PARSE"),
            OsStr::new("-XDshouldStopPolicyIfError=PARSE"),
            OsStr::new("-XDshouldStopPolicyIfNoError=PARSE"),
            OsStr::new("-d"),
            out.path().as_os_str(),
            path.as_os_str(),
        ],
        cwd: s.project,
        stdin: None,
        env_remove: &[],
        timeout: s.timeout,
    })
    .await
    {
        Ok(r) => r,
        Err(e) => return run_failed("javac", e, s.timeout),
    };
    let errors = parse_javac(&ran, s.project);
    if errors.is_empty() && !ran.success() && !javac_reported_only_lookups(&ran.stderr) {
        return FileCheck::Skipped(format!(
            "javac failed: {}",
            first_line(
                &ran.stderr
                    .lines()
                    .filter(|l| !l.starts_with("Picked up "))
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        ));
    }
    errors_or_clean(errors)
}

fn javac_reported_only_lookups(stderr: &str) -> bool {
    stderr
        .lines()
        .filter(|l| l.contains(": error: "))
        .all(|l| JAVA_NOT_SYNTAX.iter().any(|n| l.contains(n)))
        && stderr.contains(": error: ")
}

/// Read javac's complaints: `File.java:12: error: message`, then the source line, then a caret under the spot.
fn parse_javac(ran: &Ran, project: &Path) -> Vec<String> {
    static ERROR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(.+\.java):(\d+): error: (.*)$").unwrap());
    let lines: Vec<&str> = ran.stderr.lines().collect();
    let mut errors = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        let Some(c) = ERROR.captures(l) else { continue };
        let message = &c[3];
        if JAVA_NOT_SYNTAX.iter().any(|n| message.contains(n)) {
            continue;
        }
        let col = lines
            .get(i + 2)
            .filter(|caret| caret.trim() == "^")
            .and_then(|caret| caret.find('^'))
            .map(|at| lines[i + 2][..at].chars().count() as u64 + 1)
            .unwrap_or(0);
        let file = Path::new(&c[1]);
        let file = if file.is_absolute() {
            file.to_path_buf()
        } else {
            project.join(file)
        };
        errors.push(diag(
            &shown_path(project, &file),
            c[2].parse().unwrap_or(0),
            col,
            message,
        ));
        if errors.len() >= MAX_ERRORS {
            break;
        }
    }
    errors
}

// ---------------------------------------------------------------------------------------------------------------
// Shell

async fn shell_script(path: &Path, shown: &str, shell: Shell, s: &Settings<'_>) -> FileCheck {
    let name = match shell {
        Shell::Bash => "bash",
        Shell::Sh => "sh",
        Shell::Zsh => "zsh",
        Shell::Ksh => "ksh",
    };
    let Some(program) = which(name) else {
        return FileCheck::CheckerMissing(name.into());
    };
    // -n reads the script without running any of it. BASH_ENV and ENV name a file a shell would read first; they
    // are cleared so nothing but the script is read.
    let ran = match run(Job {
        program: &program,
        args: vec![OsStr::new("-n"), path.as_os_str()],
        cwd: s.project,
        stdin: None,
        env_remove: &["BASH_ENV", "ENV"],
        timeout: s.timeout,
    })
    .await
    {
        Ok(r) => r,
        Err(e) => return run_failed(name, e, s.timeout),
    };
    if ran.success() {
        return FileCheck::Clean;
    }
    let errors = parse_shell(&ran.stderr, &path.to_string_lossy(), shown);
    if errors.is_empty() {
        FileCheck::Skipped(format!("{name} -n failed: {}", first_line(&ran.stderr)))
    } else {
        FileCheck::Errors(errors)
    }
}

/// Read a shell's complaints: bash writes `file: line 7: message`, dash `file: 7: message`, zsh `file:7: message`.
fn parse_shell(stderr: &str, given: &str, shown: &str) -> Vec<String> {
    static REST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^:\s*(?:line\s+)?(\d+):\s*(.*)$").unwrap());
    stderr
        .lines()
        .filter_map(|l| {
            let rest = l.strip_prefix(given)?;
            let c = REST.captures(rest)?;
            Some(diag(shown, c[1].parse().unwrap_or(0), 0, &c[2]))
        })
        .take(MAX_ERRORS)
        .collect()
}

// ---------------------------------------------------------------------------------------------------------------
// JSON

/// Check a JSON file in-process. Files that are JSON with comments by convention (tsconfig.json, VS Code's
/// settings, dev containers) have their comments and trailing commas blanked out first.
fn json(path: &Path, shown: &str) -> FileCheck {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => return FileCheck::Skipped(format!("it couldn't be read: {e}")),
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return FileCheck::Errors(vec![diag(
            shown,
            0,
            0,
            "the file isn't valid UTF-8, which JSON must be",
        )]);
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let errors = if allows_comments(path) {
        json_errors(&strip_jsonc(text), shown)
    } else {
        json_errors(text, shown)
    };
    errors_or_clean(errors)
}

pub(crate) fn json_errors(text: &str, shown: &str) -> Vec<String> {
    match serde_json::from_str::<serde::de::IgnoredAny>(text) {
        Ok(_) => Vec::new(),
        Err(e) => {
            static AT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r" at line \d+ column \d+$").unwrap());
            let message = e.to_string();
            let message = AT.replace(&message, "");
            vec![diag(shown, e.line() as u64, e.column() as u64, &message)]
        }
    }
}

/// Files that are JSON with comments by convention, though named `.json`.
fn allows_comments(path: &Path) -> bool {
    let name = path.file_name().and_then(OsStr::to_str).unwrap_or("");
    let in_vscode = path
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|d| d == ".vscode" || d == ".devcontainer");
    in_vscode
        || (name.starts_with("tsconfig") || name.starts_with("jsconfig"))
        || matches!(
            name,
            "devcontainer.json" | ".devcontainer.json" | ".eslintrc.json" | "turbo.json" | "deno.json" | "biome.json"
        )
}

/// Blank out `//` and `/* */` comments and trailing commas with spaces (keeping line breaks), so that line and column
/// numbers in what is left still match the file.
pub(crate) fn strip_jsonc(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out: Vec<char> = Vec::with_capacity(chars.len());
    let mut i = 0;
    let mut in_string = false;
    while i < chars.len() {
        let c = chars[i];
        if in_string {
            out.push(c);
            if c == '\\' && i + 1 < chars.len() {
                out.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if c == '"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                out.push(c);
                i += 1;
            }
            '/' if chars.get(i + 1) == Some(&'/') => {
                while i < chars.len() && chars[i] != '\n' {
                    out.push(' ');
                    i += 1;
                }
            }
            '/' if chars.get(i + 1) == Some(&'*') => {
                out.push(' ');
                out.push(' ');
                i += 2;
                while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                    out.push(if chars[i] == '\n' { '\n' } else { ' ' });
                    i += 1;
                }
                if i < chars.len() {
                    out.push(' ');
                    out.push(' ');
                    i += 2;
                }
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    // Trailing commas: a comma followed only by blanks before `}` or `]`.
    let mut i = 0;
    let mut in_string = false;
    while i < out.len() {
        let c = out[i];
        if in_string {
            if c == '\\' {
                i += 2;
                continue;
            }
            if c == '"' {
                in_string = false;
            }
        } else if c == '"' {
            in_string = true;
        } else if c == ',' {
            let next = out[i + 1..].iter().find(|ch| !ch.is_whitespace());
            if matches!(next, Some('}') | Some(']')) {
                out[i] = ' ';
            }
        }
        i += 1;
    }
    out.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_errors_have_line_and_column() {
        let errs = json_errors("{\n  \"a\": 1,\n  \"b\": }\n", "x.json");
        assert_eq!(errs.len(), 1);
        assert!(errs[0].starts_with("x.json:3:"), "{errs:?}");
        assert!(!errs[0].contains("at line"), "{errs:?}");
        assert!(json_errors("[1, 2, {\"a\": null}]", "x.json").is_empty());
        assert!(!json_errors("", "x.json").is_empty());
    }

    #[test]
    fn comments_and_trailing_commas_are_blanked_where_allowed() {
        let text = "{\n  // a comment\n  \"a\": \"// not a comment\", /* block\n  */ \"b\": [1, 2,],\n}\n";
        let stripped = strip_jsonc(text);
        assert_eq!(stripped.lines().count(), text.lines().count());
        assert!(json_errors(&stripped, "tsconfig.json").is_empty(), "{stripped}");
        assert!(stripped.contains("\"// not a comment\""));
        // A real mistake is still found, on the right line.
        let bad = strip_jsonc("{\n  // ok\n  \"a\": 1\n  \"b\": 2\n}");
        let errs = json_errors(&bad, "tsconfig.json");
        assert!(errs[0].starts_with("tsconfig.json:4:"), "{errs:?}");
    }

    #[test]
    fn which_json_files_allow_comments() {
        assert!(allows_comments(Path::new("tsconfig.json")));
        assert!(allows_comments(Path::new("tsconfig.build.json")));
        assert!(allows_comments(Path::new("proj/.vscode/settings.json")));
        assert!(!allows_comments(Path::new("package.json")));
        assert!(!allows_comments(Path::new("data/settings.json")));
    }

    #[test]
    fn node_errors_are_read() {
        let stderr = "/p/bad.js:2\nlet b = a +* 2;\n           ^\n\nSyntaxError: Unexpected token '*'\n    at wrapSafe \
                      (node:internal)\n\nNode.js v22\n";
        let e = node_syntax_error(stderr).unwrap();
        assert_eq!((e.line, e.col), (2, 12));
        assert_eq!(e.message, "Unexpected token '*'");
        let esm = "file:///p/m.mjs:2\nexport const a = ;\n                 ^\n\nSyntaxError: Unexpected token ';'\n";
        let e = node_syntax_error(esm).unwrap();
        assert_eq!((e.line, e.col), (2, 18));
    }

    #[test]
    fn modules_are_told_apart_from_commonjs() {
        assert!(looks_like_module("import fs from 'node:fs';"));
        assert!(looks_like_module("  import { a } from './a.js'"));
        assert!(looks_like_module("import './side.js';"));
        assert!(looks_like_module("import * as x from 'x';"));
        assert!(looks_like_module("const u = import.meta.url;\nimport.meta.x"));
        assert!(looks_like_module("export default 1;"));
        assert!(looks_like_module("export { a };"));
        assert!(looks_like_module("export * from './b.js';"));
        assert!(!looks_like_module(
            "const fs = require('fs');\nexports.a = 1;\nmodule.exports = {};"
        ));
        assert!(!looks_like_module(
            "const m = await import('./m.js');\nimport('./x.js');"
        ));
        assert!(!looks_like_module("const imports = 1; const exported = 2;"));
    }

    #[test]
    fn c_output_is_read() {
        let dir = TempDir::new().unwrap();
        let project = dir.path();
        for f in ["a.c", "b.c", "b.cpp"] {
            std::fs::write(project.join(f), "").unwrap();
        }
        let stderr = "b.c: In function 'main':\nb.c:2:28: error: expected ',' or ';' before 'return'\nb.c:3:14: \
                      warning: implicit declaration\nb.c:3:37: note: each undeclared identifier\n";
        let out = parse_c_output(stderr, project);
        assert_eq!(out.errors.len(), 1);
        let lookups = "a.c:3:10: error: 'VERSION' undeclared (first use in this function)\na.c:4:1: error: unknown type \
                       name 'gen_t'\na.c:5:2: error: #error \"set CONFIG\"\nb.cpp:2:3: error: 'foo' was not declared \
                       in this scope\nb.cpp:3:3: error: use of undeclared identifier 'bar'\n";
        assert!(parse_c_output(lookups, project).errors.is_empty());
        assert!(
            out.errors[0].ends_with("b.c:2:28: expected ',' or ';' before 'return'"),
            "{:?}",
            out.errors
        );
        let gcc = parse_c_output(
            "a.c:1:10: fatal error: sub/missing.h: No such file or directory\n",
            project,
        );
        assert_eq!(gcc.missing_header.as_deref(), Some("sub/missing.h"));
        assert!(gcc.errors.is_empty());
        let clang = parse_c_output("a.c:1:10: fatal error: 'missing.h' file not found\n", project);
        assert_eq!(clang.missing_header.as_deref(), Some("missing.h"));
    }

    #[test]
    fn c_errors_outside_the_project_are_left_out() {
        let dir = TempDir::new().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("a.c"), "").unwrap();
        let secret = dir.path().join("credentials");
        std::fs::write(&secret, "").unwrap();
        let stderr = format!(
            "In file included from a.c:1:\n{0}:1:1: error: unknown type name 'aws_secret_access_key'\n{0}:1:22: error: \
             expected '=', ',', ';', 'asm' or '__attribute__' before 'hunter2'\nproject/../credentials:1:1: error: \
             expected ';' before 'hunter2'\na.c:3:1: error: expected ';' before '}}' token\n",
            secret.display()
        );
        let out = parse_c_output(&stderr, &project);
        assert_eq!(out.outside, 3);
        assert_eq!(out.errors.len(), 1, "{:?}", out.errors);
        assert!(out.errors[0].starts_with("a.c:3:1:"), "{:?}", out.errors);
        assert!(!out.errors.iter().any(|e| e.contains("hunter2")));
    }

    #[test]
    fn rustfmt_output_is_read() {
        let stderr = "error: expected `;`, found `println`\n --> <stdin>:2:14\n  |\n2 |     let x = 1\n\nerror[internal]: \
                      left behind trailing whitespace\n --> <stdin>:9:1\n";
        let errs = parse_rustfmt(stderr, "src/main.rs");
        assert_eq!(
            errs,
            vec!["src/main.rs:2:14: expected `;`, found `println`".to_string()]
        );
    }

    #[test]
    fn javac_output_is_read_and_lookups_dropped() {
        let ran = Ran {
            code: Some(1),
            stdout: String::new(),
            stderr: "Picked up JAVA_TOOL_OPTIONS: x\n/p/Bad.java:2: error: illegal start of expression\n    int x = \
                     ;\n            ^\n/p/Bad.java:3: error: cannot find symbol\n  Foo f;\n  ^\n2 errors\n"
                .into(),
        };
        let errs = parse_javac(&ran, Path::new("/nonexistent-project"));
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(
            errs[0].ends_with("Bad.java:2:13: illegal start of expression"),
            "{errs:?}"
        );
    }

    #[test]
    fn shell_output_is_read() {
        let bash = parse_shell(
            "/p/a.sh: line 7: syntax error: unexpected end of file\n",
            "/p/a.sh",
            "a.sh",
        );
        assert_eq!(bash, vec!["a.sh:7: syntax error: unexpected end of file".to_string()]);
        let dash = parse_shell("/p/b.sh: 4: Syntax error: \"(\" unexpected\n", "/p/b.sh", "b.sh");
        assert_eq!(dash, vec!["b.sh:4: Syntax error: \"(\" unexpected".to_string()]);
        let zsh = parse_shell("/p/c.zsh:3: parse error near `}'\n", "/p/c.zsh", "c.zsh");
        assert_eq!(zsh, vec!["c.zsh:3: parse error near `}'".to_string()]);
    }

    #[test]
    fn rust_editions_come_from_the_nearest_manifest() {
        let root = std::env::temp_dir().join(format!("edition-test-{}", std::process::id()));
        let krate = root.join("crates/a");
        std::fs::create_dir_all(krate.join("src")).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\n[workspace.package]\nedition = \"2024\"\n",
        )
        .unwrap();
        std::fs::write(
            krate.join("Cargo.toml"),
            "[package]\nname = \"a\"\nedition.workspace = true\n",
        )
        .unwrap();
        assert_eq!(rust_edition(&krate.join("src/lib.rs")), "2024");
        std::fs::write(
            krate.join("Cargo.toml"),
            "[package]\nname = \"a\"\nedition = \"2018\"\n",
        )
        .unwrap();
        assert_eq!(rust_edition(&krate.join("src/lib.rs")), "2018");
        std::fs::write(krate.join("Cargo.toml"), "[package]\nname = \"a\"\n").unwrap();
        assert_eq!(rust_edition(&krate.join("src/lib.rs")), "2015");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn long_messages_are_clipped_to_one_line() {
        let long = format!("first\nsecond {}", "x".repeat(1_000));
        let d = diag("a.py", 1, 2, &long);
        assert!(d.starts_with("a.py:1:2: first second"));
        assert!(!d.contains('\n'));
        assert!(d.chars().count() < MAX_LINE + 20);
    }
}
