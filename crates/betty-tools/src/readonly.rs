//! Telling whether a command only looks.
//!
//! Plan mode lets the model look around with commands such as `ls`, `git log` or `grep`, but nothing that changes
//! anything. This is the test. It is deliberately strict: a command counts as only looking when every part of it
//! (split at `|`, `&&`, `||` and `;`) starts with a program on the list below, used in a way that only reads, and
//! nothing writes to a file. Anything it isn't sure of counts as a change and is treated as one. Being wrong in that
//! direction costs a question; being wrong in the other direction could cost a file.

/// Programs that only read, whatever their arguments (apart from the exceptions in [`part_only_looks`]).
const READERS: &[&str] = &[
    "ls",
    "ll",
    "dir",
    "cat",
    "head",
    "tail",
    "less",
    "more",
    "wc",
    "grep",
    "egrep",
    "fgrep",
    "rg",
    "ag",
    "ack",
    "pwd",
    "echo",
    "printf",
    "which",
    "whereis",
    "type",
    "file",
    "stat",
    "du",
    "df",
    "tree",
    "realpath",
    "readlink",
    "basename",
    "dirname",
    "sort",
    "uniq",
    "cut",
    "tr",
    "column",
    "nl",
    "diff",
    "cmp",
    "comm",
    "date",
    "cal",
    "uname",
    "hostname",
    "whoami",
    "id",
    "groups",
    "uptime",
    "free",
    "ps",
    "pgrep",
    "lscpu",
    "lsblk",
    "lsusb",
    "lspci",
    "nproc",
    "env",
    "printenv",
    "true",
    "false",
    "test",
    "[",
    "jq",
    "yq",
    "md5sum",
    "sha1sum",
    "sha256sum",
    "sha512sum",
    "b2sum",
    "cksum",
    "hexdump",
    "xxd",
    "od",
    "strings",
    "nm",
    "objdump",
    "readelf",
    "ldd",
    "fd",
    "locate",
    "man",
    "tldr",
    "seq",
    "expr",
    "bc",
    "rev",
    "fold",
    "fmt",
    "look",
    "tac",
    "zcat",
    "bzcat",
    "xzcat",
    "zgrep",
];

/// `git` subcommands that only read.
const GIT_READERS: &[&str] = &[
    "status",
    "log",
    "diff",
    "show",
    "blame",
    "ls-files",
    "ls-tree",
    "rev-parse",
    "describe",
    "shortlog",
    "grep",
    "reflog",
    "cat-file",
    "rev-list",
    "merge-base",
    "name-rev",
    "whatchanged",
    "count-objects",
    "check-ignore",
];

/// Cargo, npm and similar subcommands that only read.
const TOOL_READERS: &[(&str, &[&str])] = &[
    (
        "cargo",
        &[
            "tree",
            "metadata",
            "--version",
            "version",
            "search",
            "pkgid",
            "locate-project",
            "verify-project",
        ],
    ),
    (
        "npm",
        &[
            "ls",
            "list",
            "view",
            "info",
            "outdated",
            "--version",
            "-v",
            "explain",
            "why",
        ],
    ),
    ("pnpm", &["ls", "list", "why", "outdated", "--version"]),
    ("yarn", &["list", "info", "why", "--version"]),
    ("pip", &["list", "show", "freeze", "--version"]),
    ("pip3", &["list", "show", "freeze", "--version"]),
    ("go", &["list", "version", "env", "doc"]),
    ("rustc", &["--version", "-V", "--print"]),
    ("python", &["--version", "-V"]),
    ("python3", &["--version", "-V"]),
    ("node", &["--version", "-v"]),
    ("docker", &["ps", "images", "inspect", "logs", "version", "info"]),
    (
        "systemctl",
        &[
            "status",
            "list-units",
            "list-unit-files",
            "is-active",
            "is-enabled",
            "show",
        ],
    ),
    ("journalctl", &[]),
];

/// The command only looks: it reads files and prints, and changes nothing.
pub fn only_looks(command: &str) -> bool {
    let command = command.trim();
    if command.is_empty() {
        return false;
    }
    // Command substitution, process substitution, here-documents and subshells can hide anything. Text in single
    // quotes is taken literally by the shell, so it is left out of this test; text in double quotes still runs
    // `$(...)` and backticks, so it only counts as literal for brackets.
    let unsingled = without_quoted(command, &['\'']);
    if unsingled.contains('`') || unsingled.contains("$(") || unsingled.contains("<(") || unsingled.contains(">(") {
        return false;
    }
    let bare = without_quoted(command, &['\'', '"']);
    if bare.contains("<<") || bare.contains('(') || bare.contains('{') {
        return false;
    }
    if writes_a_file(command) {
        return false;
    }
    split_parts(command).iter().all(|p| part_only_looks(p))
}

/// The command with the text inside the given kinds of quotes taken out.
fn without_quoted(command: &str, quotes: &[char]) -> String {
    let mut out = String::new();
    let mut open: Option<char> = None;
    for c in command.chars() {
        match open {
            Some(q) if c == q => open = None,
            Some(_) => {}
            None if quotes.contains(&c) => open = Some(c),
            None => out.push(c),
        }
    }
    out
}

/// The command sends output to a file. Sending it to /dev/null, or joining stderr to stdout, doesn't count.
fn writes_a_file(command: &str) -> bool {
    let chars: Vec<char> = command.chars().collect();
    let mut i = 0;
    let mut quote: Option<char> = None;
    while i < chars.len() {
        let c = chars[i];
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '\'' || c == '"' => quote = Some(c),
            None if c == '>' => {
                let rest: String = chars[i + 1..].iter().collect();
                let rest = rest.trim_start_matches('>').trim_start_matches('|');
                let rest = rest.trim_start();
                let ok = rest.starts_with("&1") || rest.starts_with("&2") || rest.starts_with("/dev/null");
                if !ok {
                    return true;
                }
            }
            None => {}
        }
        i += 1;
    }
    false
}

/// Split a command at `|`, `||`, `&&`, `;` and `&`, outside quotes.
pub(crate) fn split_parts(command: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
                cur.push(c);
            }
            None => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    cur.push(c);
                }
                '|' | ';' | '&' | '\n' => {
                    // `2>&1` is a redirection, not a separator.
                    if c == '&' && cur.ends_with('>') {
                        cur.push(c);
                        continue;
                    }
                    if matches!(chars.peek(), Some('|') | Some('&')) {
                        chars.next();
                    }
                    parts.push(std::mem::take(&mut cur));
                }
                _ => cur.push(c),
            },
        }
    }
    parts.push(cur);
    parts
        .into_iter()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect()
}

/// Split one part into words, keeping quoted text together (quotes removed).
fn words(part: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut any = false;
    for c in part.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => cur.push(c),
            None if c == '\'' || c == '"' => {
                quote = Some(c);
                any = true;
            }
            None if c.is_whitespace() => {
                if !cur.is_empty() || any {
                    out.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            None => cur.push(c),
        }
    }
    if !cur.is_empty() || any {
        out.push(cur);
    }
    out
}

fn part_only_looks(part: &str) -> bool {
    let w = words(part);
    // Leading NAME=value settings don't change what the command does to files.
    let w: Vec<&str> = w
        .iter()
        .map(String::as_str)
        .skip_while(|x| x.contains('=') && !x.starts_with('-') && !x.starts_with('='))
        .collect();
    let Some(&program) = w.first() else {
        return true;
    };
    let program = program.rsplit('/').next().unwrap_or(program);
    let rest = &w[1..];
    match program {
        "find" => !rest.iter().any(|a| {
            matches!(
                *a,
                "-delete" | "-exec" | "-execdir" | "-ok" | "-okdir" | "-fprint" | "-fprint0" | "-fprintf" | "-fls"
            )
        }),
        "sed" => {
            rest.iter().any(|a| *a == "-n" || a.starts_with("-n"))
                && !rest
                    .iter()
                    .any(|a| a.starts_with("-i") || *a == "--in-place" || a.contains('w'))
        }
        "sort" => !rest.iter().any(|a| *a == "-o" || a.starts_with("--output")),
        "git" => {
            let sub = rest.iter().find(|a| !a.starts_with('-')).copied().unwrap_or("");
            match sub {
                "branch" | "tag" | "remote" | "stash" | "config" => git_listing(sub, rest),
                _ => GIT_READERS.contains(&sub),
            }
        }
        "env" | "printenv" => rest.iter().all(|a| !a.contains('=') || a.starts_with('-')) && rest.len() <= 1,
        _ => {
            if READERS.contains(&program) {
                return true;
            }
            if let Some((_, subs)) = TOOL_READERS.iter().find(|(p, _)| *p == program) {
                if subs.is_empty() {
                    return true;
                }
                let sub = rest.first().copied().unwrap_or("");
                return subs.contains(&sub);
            }
            false
        }
    }
}

/// `git branch`, `git tag`, `git remote`, `git stash` and `git config` only read when they list.
fn git_listing(sub: &str, rest: &[&str]) -> bool {
    let args: Vec<&str> = rest.iter().copied().skip_while(|a| *a != sub).skip(1).collect();
    match sub {
        "branch" | "tag" => args.iter().all(|a| {
            matches!(
                *a,
                "-a" | "-r" | "-v" | "-vv" | "--all" | "--list" | "-l" | "--show-current" | "--merged" | "--no-merged"
            )
        }),
        "remote" => {
            args.iter()
                .all(|a| matches!(*a, "-v" | "--verbose" | "show" | "get-url"))
                && args.len() <= 2
        }
        "stash" => matches!(args.first(), Some(&"list") | Some(&"show")),
        "config" => args
            .iter()
            .any(|a| matches!(*a, "--get" | "--list" | "-l" | "--get-all")),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::only_looks;

    #[test]
    fn looking_commands_are_recognised() {
        for c in [
            "ls -la",
            "cat src/main.rs | head -50",
            "git status && git diff --stat",
            "git log --oneline -20",
            "grep -rn 'fn main' src 2>/dev/null",
            "find . -name '*.rs' -type f",
            "sed -n '10,20p' file.txt",
            "wc -l *.rs; du -sh .",
            "RUST_LOG=debug cargo tree",
            "git branch -a",
            "rg TODO 2>&1 | sort | uniq -c",
        ] {
            assert!(only_looks(c), "{c} should count as only looking");
        }
    }

    #[test]
    fn anything_that_might_change_something_is_not() {
        for c in [
            "rm -rf build",
            "echo hi > out.txt",
            "cat a >> b",
            "find . -name '*.o' -delete",
            "find . -exec rm {} \\;",
            "sed -i 's/a/b/' f",
            "git commit -am x",
            "git branch new-feature",
            "git checkout main",
            "cargo build",
            "npm install",
            "ls && rm x",
            "echo $(rm x)",
            "cat `whoami`",
            "python3 script.py",
            "sort -o out.txt in.txt",
            "tee out.txt",
            "curl https://example.com",
            "ls; (cd /tmp && rm -rf *)",
            "env FOO=bar make",
            "",
        ] {
            assert!(!only_looks(c), "{c:?} must not count as only looking");
        }
    }

    #[test]
    fn quoted_separators_and_arrows_are_text() {
        assert!(only_looks("grep 'a > b' file"));
        assert!(only_looks("echo 'x; rm -rf /'"));
        assert!(!only_looks("echo \"x\" > f"));
        assert!(only_looks("grep -n 'fn main(' src/main.rs"));
        assert!(!only_looks("echo \"$(rm x)\""));
    }
}
