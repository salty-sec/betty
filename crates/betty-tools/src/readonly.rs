//! Telling whether a command only looks.
//!
//! Plan mode lets the model look around with commands such as `ls`, `git log` or `grep`, but nothing that changes
//! anything. This is the test. It is deliberately strict: a command counts as only looking when every part of it
//! (split at `|`, `&&`, `||`, `;`, `&` and new lines) starts with a program on the list below, used in a way that only
//! reads, and nothing writes to a file. Anything it isn't sure of counts as a change and is treated as one. Being wrong
//! in that direction costs a question; being wrong in the other direction could cost a file.
//!
//! The command is read the way the shell reads it: single quotes, double quotes, `$'...'`, backslash escapes and
//! comments are all worked out first (`lex`), so that quoting can't hide a separator or a redirection from the test.
//! A few things are refused outright because they are too easy to get wrong: a backslash outside quotes, `$'...'`,
//! command and process substitution, `${...}`, subshells and here-documents, settings in front of a command other
//! than a handful of harmless ones, and a program named by a path outside the system's own folders.

/// Programs that only read, whatever their arguments, apart from the arguments [`arguments_only_look`] refuses.
const READERS: &[&str] = &[
    "ls",
    "ll",
    "dir",
    "cat",
    "head",
    "tail",
    "wc",
    "grep",
    "egrep",
    "fgrep",
    "rg",
    "ag",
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
];

/// Programs none of whose options write a file or run another program, so that a word such as `*` (which the shell
/// may turn into a file name starting with `-`, and so into an option) can't make them do either.
const ANY_OPTION_IS_SAFE: &[&str] = &[
    "ls",
    "ll",
    "dir",
    "cat",
    "head",
    "tail",
    "wc",
    "grep",
    "egrep",
    "fgrep",
    "du",
    "df",
    "stat",
    "cut",
    "nl",
    "diff",
    "cmp",
    "comm",
    "column",
    "rev",
    "fold",
    "fmt",
    "tac",
    "echo",
    "basename",
    "dirname",
    "realpath",
    "readlink",
    "md5sum",
    "sha1sum",
    "sha256sum",
    "sha512sum",
    "b2sum",
    "cksum",
    "hexdump",
    "od",
    "strings",
    "objdump",
    "readelf",
    "zcat",
    "bzcat",
    "xzcat",
    "true",
    "false",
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

/// Options that may come before a `git` subcommand without changing what it reads or runs. Any other (`-c`, `-C`,
/// `--git-dir`, `--exec-path`, `--config-env`, `-p` and the rest) can point git at other settings or programs.
const GIT_HARMLESS_OPTIONS: &[&str] = &["--no-pager", "-P", "--no-optional-locks", "--literal-pathspecs"];

/// Cargo, npm and similar subcommands that only read. `cargo tree` and `cargo metadata` aren't here because they ask
/// the compiler about the target, and a project's `.cargo/config.toml` can name any program as the compiler; `yarn`
/// and `pnpm` aren't because a project's own settings can make them run code from the project whatever the
/// subcommand.
const TOOL_READERS: &[(&str, &[&str])] = &[
    (
        "cargo",
        &[
            "--version",
            "-V",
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
    ("pip", &["list", "show", "freeze", "--version"]),
    ("pip3", &["list", "show", "freeze", "--version"]),
    ("go", &["list", "version", "env", "doc"]),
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

/// Programs that only look when asked for their version, and then with nothing else on the line.
const VERSION_ONLY: &[(&str, &[&str])] = &[
    ("python", &["--version", "-V"]),
    ("python3", &["--version", "-V"]),
    ("node", &["--version", "-v"]),
    ("rustc", &["--version", "-V", "-vV"]),
];

/// Settings that may come in front of a command (`LANG=C sort`). Any other could change which code runs
/// (`LD_PRELOAD`, `GIT_EXTERNAL_DIFF`, `PAGER`, `GIT_CONFIG_*` and many more), so a command with one doesn't count.
const HARMLESS_SETTINGS: &[&str] = &[
    "LANG",
    "LANGUAGE",
    "TZ",
    "RUST_LOG",
    "RUST_BACKTRACE",
    "NO_COLOR",
    "CLICOLOR",
    "CLICOLOR_FORCE",
    "TERM",
    "COLUMNS",
    "LINES",
];

/// How the shell reads one character of a command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Q {
    /// Outside quotes and not escaped: the shell acts on it (separators, redirections, globs, `$`).
    Plain,
    /// Inside double quotes, where `$` and backticks still act.
    Double,
    /// Taken literally: inside single quotes or `$'...'`, or escaped with a backslash.
    Literal,
    /// Quoting the shell removes: the quote marks themselves, and escaping backslashes.
    Syntax,
    /// Part of a comment, which the shell ignores.
    Comment,
}

/// A command read the way the shell reads it.
struct Lexed {
    chars: Vec<(char, Q)>,
    /// A backslash outside quotes escaped something.
    plain_backslash: bool,
    /// The command uses `$'...'`, whose escapes (`\x2d` and so on) turn into other characters.
    ansi_c: bool,
}

/// Each character of the command with how the shell reads it. None when a quote is left open, or the command ends
/// in a lone backslash: the shell would refuse it, and it can't be judged.
fn lex(command: &str) -> Option<Lexed> {
    #[derive(PartialEq)]
    enum State {
        Plain,
        Single,
        AnsiC,
        Double,
    }
    let src: Vec<char> = command.chars().collect();
    let mut out: Vec<(char, Q)> = Vec::with_capacity(src.len());
    let mut plain_backslash = false;
    let mut ansi_c = false;
    let mut state = State::Plain;
    let mut i = 0;
    while i < src.len() {
        let c = src[i];
        match state {
            State::Plain => match c {
                '\\' => {
                    let next = *src.get(i + 1)?;
                    plain_backslash = true;
                    out.push((c, Q::Syntax));
                    // A backslash before a new line joins the lines; the new line goes too.
                    out.push((next, if next == '\n' { Q::Syntax } else { Q::Literal }));
                    i += 2;
                    continue;
                }
                '\'' => {
                    out.push((c, Q::Syntax));
                    state = State::Single;
                }
                '"' => {
                    out.push((c, Q::Syntax));
                    state = State::Double;
                }
                '$' if src.get(i + 1) == Some(&'\'') => {
                    ansi_c = true;
                    out.push(('$', Q::Syntax));
                    out.push(('\'', Q::Syntax));
                    state = State::AnsiC;
                    i += 2;
                    continue;
                }
                '#' if starts_a_word(&out) => {
                    while i < src.len() && src[i] != '\n' {
                        out.push((src[i], Q::Comment));
                        i += 1;
                    }
                    continue;
                }
                _ => out.push((c, Q::Plain)),
            },
            State::Single => {
                if c == '\'' {
                    out.push((c, Q::Syntax));
                    state = State::Plain;
                } else {
                    out.push((c, Q::Literal));
                }
            }
            State::AnsiC => match c {
                '\\' => {
                    let next = *src.get(i + 1)?;
                    out.push((c, Q::Literal));
                    out.push((next, Q::Literal));
                    i += 2;
                    continue;
                }
                '\'' => {
                    out.push((c, Q::Syntax));
                    state = State::Plain;
                }
                _ => out.push((c, Q::Literal)),
            },
            State::Double => match c {
                '"' => {
                    out.push((c, Q::Syntax));
                    state = State::Plain;
                }
                // Inside double quotes a backslash only escapes these; before anything else it is itself.
                '\\' if matches!(src.get(i + 1), Some('$' | '`' | '"' | '\\' | '\n')) => {
                    let next = src[i + 1];
                    out.push((c, Q::Syntax));
                    out.push((next, if next == '\n' { Q::Syntax } else { Q::Literal }));
                    i += 2;
                    continue;
                }
                _ => out.push((c, Q::Double)),
            },
        }
        i += 1;
    }
    if state != State::Plain {
        return None;
    }
    Some(Lexed {
        chars: out,
        plain_backslash,
        ansi_c,
    })
}

/// A `#` here would start a word, and so a comment.
fn starts_a_word(before: &[(char, Q)]) -> bool {
    match before.last() {
        None => true,
        Some(&(c, Q::Plain)) => c.is_whitespace() || matches!(c, ';' | '|' | '&' | '(' | ')' | '<' | '>'),
        Some(_) => false,
    }
}

/// Split a read command into its parts at `|`, `||`, `&&`, `;`, `&` and new lines outside quotes, leaving out
/// comments. `2>&1`, `&>`, `>&` and `>|` are redirections, not separators.
fn split_lexed(chars: &[(char, Q)]) -> Vec<Vec<(char, Q)>> {
    let mut parts = Vec::new();
    let mut cur: Vec<(char, Q)> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let (c, q) = chars[i];
        if q == Q::Comment {
            i += 1;
            continue;
        }
        if q == Q::Plain && matches!(c, '|' | ';' | '&' | '\n') {
            let after_arrow = matches!(cur.last(), Some(&('>' | '<', Q::Plain)));
            let before_arrow = chars.get(i + 1) == Some(&('>', Q::Plain));
            if (matches!(c, '&' | '|') && after_arrow) || (c == '&' && before_arrow) {
                cur.push((c, q));
                i += 1;
                continue;
            }
            if c != '\n' && matches!(chars.get(i + 1), Some(&('|' | '&', Q::Plain))) {
                i += 1;
            }
            parts.push(std::mem::take(&mut cur));
            i += 1;
            continue;
        }
        cur.push((c, q));
        i += 1;
    }
    parts.push(cur);
    parts
        .into_iter()
        .map(|p| {
            let start = p.iter().position(|&(c, q)| !(q == Q::Plain && c.is_whitespace()));
            let end = p.iter().rposition(|&(c, q)| !(q == Q::Plain && c.is_whitespace()));
            match (start, end) {
                (Some(s), Some(e)) => p[s..=e].to_vec(),
                _ => Vec::new(),
            }
        })
        .filter(|p| !p.is_empty())
        .collect()
}

fn text_of(chars: &[(char, Q)]) -> String {
    chars.iter().map(|&(c, _)| c).collect()
}

/// Split a command into its parts at `|`, `||`, `&&`, `;`, `&` and new lines outside quotes, as written (quotes
/// kept, comments left out). A command the shell couldn't read (a quote left open) comes back whole.
pub(crate) fn split_parts(command: &str) -> Vec<String> {
    match lex(command) {
        Some(lexed) => split_lexed(&lexed.chars).iter().map(|p| text_of(p)).collect(),
        None => Some(command.trim().to_string())
            .filter(|c| !c.is_empty())
            .into_iter()
            .collect(),
    }
}

/// One word of a part, with its quotes and escapes taken out.
struct Word {
    text: String,
    /// It starts with a `*`, `?` or `[` the shell expands, so it may become a file name starting with `-`.
    glob_start: bool,
    /// It has a `*`, `?` or `[` the shell expands somewhere in it.
    glob_any: bool,
}

/// Split a part into words, taking out quotes and escapes.
fn words_of(part: &[(char, Q)]) -> Vec<Word> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut started = false;
    let mut glob_start = false;
    let mut glob_any = false;
    for &(c, q) in part {
        match q {
            Q::Comment => {}
            Q::Plain if c.is_whitespace() => {
                if started {
                    out.push(Word {
                        text: std::mem::take(&mut cur),
                        glob_start,
                        glob_any,
                    });
                    started = false;
                    glob_start = false;
                    glob_any = false;
                }
            }
            Q::Syntax => started = true,
            _ => {
                let glob = q == Q::Plain && matches!(c, '*' | '?' | '[');
                if cur.is_empty() && glob {
                    glob_start = true;
                }
                glob_any |= glob;
                started = true;
                cur.push(c);
            }
        }
    }
    if started {
        out.push(Word {
            text: cur,
            glob_start,
            glob_any,
        });
    }
    out
}

/// Split one part of a command into words, with quotes and escapes taken out. A part the shell couldn't read is
/// split at spaces, with quote marks and backslashes dropped.
pub(crate) fn words(part: &str) -> Vec<String> {
    match lex(part) {
        Some(lexed) => words_of(&lexed.chars).into_iter().map(|w| w.text).collect(),
        None => part
            .split_whitespace()
            .map(|w| w.replace(['\'', '"', '\\'], ""))
            .filter(|w| !w.is_empty())
            .collect(),
    }
}

/// The command may run more than it shows, or is written in a way the part-by-part rule matching can't follow:
/// command or process substitution, `${...}`, a backslash, `$'...'`, or a quote left open.
pub(crate) fn hides_commands(command: &str) -> bool {
    lex(command).is_none()
        || ["$(", "`", "<(", ">(", "${", "$[", "$'", "\\"]
            .iter()
            .any(|s| command.contains(s))
}

/// The command sends output to a file (anything but `/dev/null`, or another stream such as `2>&1`). A command the
/// shell couldn't read counts as one that does.
pub(crate) fn redirects_to_file(command: &str) -> bool {
    lex(command).is_none_or(|l| writes_a_file(&l.chars))
}

/// The command only looks: it reads files and prints, and changes nothing.
pub fn only_looks(command: &str) -> bool {
    let command = command.trim();
    if command.is_empty() {
        return false;
    }
    let Some(lexed) = lex(command) else {
        return false;
    };
    if lexed.plain_backslash || lexed.ansi_c {
        return false;
    }
    let chars = &lexed.chars;
    for (i, &(c, q)) in chars.iter().enumerate() {
        let next = chars.get(i + 1).map(|&(n, _)| n);
        let active = matches!(q, Q::Plain | Q::Double);
        // Command substitution, `${...}` (which can run code through array subscripts and prompt expansion) and
        // the old `$[...]` arithmetic, in or out of double quotes.
        if active && (c == '`' || (c == '$' && matches!(next, Some('(' | '{' | '[')))) {
            return false;
        }
        // `$_` is the last word of the command before, which the model chose, so it can be any option.
        if active && c == '$' && next == Some('_') {
            let after = chars.get(i + 2).map(|&(n, _)| n);
            if !after.is_some_and(|a| a.is_alphanumeric() || a == '_') {
                return false;
            }
        }
        // Subshells, groups, process substitution, here-documents and here-strings.
        if q == Q::Plain && (matches!(c, '(' | '{') || (c == '<' && next == Some('<'))) {
            return false;
        }
    }
    if writes_a_file(chars) {
        return false;
    }
    split_lexed(chars).iter().all(|p| part_only_looks(p))
}

/// The command sends output to a file. Sending it to /dev/null, or joining one stream to another (`2>&1`), doesn't
/// count.
fn writes_a_file(chars: &[(char, Q)]) -> bool {
    let stops = |c: char, q: Q| q == Q::Plain && (c.is_whitespace() || matches!(c, ';' | '|' | '&' | '<' | '>'));
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != ('>', Q::Plain) {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        // `>>` and `>|` write just the same.
        if matches!(chars.get(j), Some(&('>' | '|', Q::Plain))) {
            j += 1;
        }
        while matches!(chars.get(j), Some(&(c, Q::Plain)) if c.is_whitespace()) {
            j += 1;
        }
        let mut target = String::new();
        if chars.get(j) == Some(&('&', Q::Plain)) {
            target.push('&');
            j += 1;
        }
        while let Some(&(c, q)) = chars.get(j) {
            if stops(c, q) {
                break;
            }
            if q != Q::Syntax && q != Q::Comment {
                target.push(c);
            }
            j += 1;
        }
        if !matches!(target.as_str(), "&1" | "&2" | "&-" | "/dev/null") {
            return true;
        }
        i = j.max(i + 1);
    }
    false
}

/// `word` is a `NAME=value` setting. Some(true) when it is one of the harmless ones with a plain value.
fn setting(word: &str) -> Option<bool> {
    let (name, value) = word.split_once('=')?;
    let mut name_chars = name.chars();
    let first = name_chars.next()?;
    if !(first.is_ascii_alphabetic() || first == '_') || !name_chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    let known = HARMLESS_SETTINGS.contains(&name)
        || name
            .strip_prefix("LC_")
            .is_some_and(|r| !r.is_empty() && r.chars().all(|c| c.is_ascii_uppercase()));
    let plain_value = !value.starts_with('-')
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.,:@+=-".contains(c) || (c == '/' && name == "TZ"));
    Some(known && plain_value)
}

fn part_only_looks(part: &[(char, Q)]) -> bool {
    let all = words_of(part);
    let mut w = all.as_slice();
    // Leading NAME=value settings: only the harmless ones, and never a line of settings alone (which would set
    // shell variables for the parts after it).
    while let Some(first) = w.first() {
        match setting(&first.text) {
            Some(true) => w = &w[1..],
            Some(false) => return false,
            None => break,
        }
    }
    let Some(first) = w.first() else {
        return false;
    };
    if first.glob_any && first.text != "[" {
        return false;
    }
    // A program named by a path could be anything; only the system's own folders are trusted.
    let program = match first.text.rsplit_once('/') {
        None => first.text.as_str(),
        Some(("/bin" | "/usr/bin", name)) => name,
        Some(_) => return false,
    };
    let rest = &w[1..];
    // A word the shell may turn into an option: only for programs none of whose options do harm. After a `--`,
    // words are names, not options, for every program on the list but find.
    let ends_options = rest.iter().position(|a| a.text == "--" && !a.glob_any);
    let risky_glob = rest
        .iter()
        .enumerate()
        .any(|(i, a)| a.glob_start && (program == "find" || ends_options.is_none_or(|end| i < end)));
    if risky_glob && !ANY_OPTION_IS_SAFE.contains(&program) {
        return false;
    }
    let args: Vec<&str> = rest.iter().map(|a| a.text.as_str()).collect();
    arguments_only_look(program, &args)
}

/// The options of `args`, up to a `--`.
fn options<'a>(args: &'a [&'a str]) -> impl Iterator<Item = &'a str> + 'a {
    args.iter()
        .copied()
        .take_while(|a| *a != "--")
        .filter(|a| a.starts_with('-'))
}

/// A short option, or a cluster of them (`-uo`), that has one of the letters in it.
fn short_has(arg: &str, letters: &[char]) -> bool {
    arg.starts_with('-') && !arg.starts_with("--") && arg[1..].chars().any(|c| letters.contains(&c))
}

/// The long option `name` in any way it can be written: in full, shortened (many programs take the start of a long
/// option for the whole of it, so `--out` is `--output`), with a value (`--output=x`), or as the start of a longer one
/// (`--vacuum` stands for `--vacuum-size` and the rest).
fn long_is(arg: &str, name: &str) -> bool {
    let given = arg.split('=').next().unwrap_or(arg);
    given.starts_with(name) || (given.len() > 2 && name.starts_with(given))
}

/// The words that aren't options, skipping the value after each option in `with_value`.
fn operands<'a>(args: &[&'a str], with_value: &[&str]) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut i = 0;
    let mut ended = false;
    while i < args.len() {
        let a = args[i];
        if ended || !a.starts_with('-') || a == "-" {
            out.push(a);
        } else if a == "--" {
            ended = true;
        } else if with_value.contains(&a) {
            i += 1;
        }
        i += 1;
    }
    out
}

/// The program, given these arguments, only reads.
fn arguments_only_look(program: &str, args: &[&str]) -> bool {
    let mut opts = options(args);
    match program {
        "find" => !args.iter().any(|a| {
            matches!(
                *a,
                "-delete" | "-exec" | "-execdir" | "-ok" | "-okdir" | "-fprint" | "-fprint0" | "-fprintf" | "-fls"
            )
        }),
        "sed" => sed_only_prints(args),
        "sort" => !opts.any(|a| short_has(a, &['o']) || long_is(a, "--output") || long_is(a, "--compress-program")),
        "uniq" => operands(args, &["-f", "-s", "-w"]).len() <= 1,
        "xxd" => {
            let with_value = [
                "-c",
                "-cols",
                "-g",
                "-groupsize",
                "-l",
                "-len",
                "-n",
                "-name",
                "-o",
                "-offset",
                "-s",
                "-seek",
            ];
            !opts.any(|a| short_has(a, &['r']) || a == "-revert") && operands(args, &with_value).len() <= 1
        }
        "tree" => !opts.any(|a| short_has(a, &['o']) || long_is(a, "--output")),
        // ripgrep takes long options only in full, and `--pretty` and `--pre-glob` do no harm.
        "rg" => !opts.any(|a| a == "--pre" || a.starts_with("--pre=") || long_is(a, "--hostname-bin")),
        "ag" => !opts.any(|a| long_is(a, "--pager")),
        "fd" => !opts.any(|a| short_has(a, &['x', 'X']) || long_is(a, "--exec")),
        // A plugin is a library, whose code runs when it is loaded.
        "nm" => !opts.any(|a| long_is(a, "--plugin")),
        "yq" => !opts.any(|a| {
            short_has(a, &['i', 's']) || long_is(a, "--inplace") || long_is(a, "--in-place") || long_is(a, "--split")
        }),
        "file" => !opts.any(|a| short_has(a, &['C']) || long_is(a, "--compile")),
        "printf" => args.first() != Some(&"-v"),
        "test" | "[" => !args.iter().any(|a| matches!(*a, "-v" | "-R")),
        "date" => !opts.any(|a| long_is(a, "--set") || date_sets(a)),
        "hostname" => args.iter().all(|a| {
            matches!(
                *a,
                "-s" | "--short"
                    | "-f"
                    | "--fqdn"
                    | "--long"
                    | "-d"
                    | "--domain"
                    | "-i"
                    | "--ip-address"
                    | "-I"
                    | "--all-ip-addresses"
                    | "-A"
                    | "--all-fqdns"
                    | "-a"
                    | "--alias"
            )
        }),
        // A manual page by name, not a file, and none of man's options (which pick pagers, browsers and
        // preprocessors).
        "man" => args.iter().all(|a| {
            !a.is_empty() && !a.starts_with('-') && a.chars().all(|c| c.is_ascii_alphanumeric() || "._:+-".contains(c))
        }),
        "tldr" => args.iter().all(|a| !a.starts_with('-')),
        // `env` with a program runs it; only printing the settings counts.
        "env" => args.iter().all(|a| matches!(*a, "-0" | "--null")),
        "printenv" => args
            .iter()
            .all(|a| matches!(*a, "-0" | "--null") || (!a.contains('=') && setting(&format!("{a}=")).is_some())),
        "git" => git_only_looks(args),
        "go" => go_only_looks(args),
        "cargo" => tool_reader("cargo", args) && !args.iter().any(|a| a.starts_with("--config") || a.starts_with("-Z")),
        "journalctl" => !opts.any(|a| {
            [
                "--vacuum",
                "--rotate",
                "--flush",
                "--sync",
                "--relinquish-var",
                "--smart-relinquish-var",
                "--setup-keys",
                "--update-catalog",
            ]
            .iter()
            .any(|w| long_is(a, w))
            // It writes the place it got to into that file. `--cursor` only says where to begin.
                || a.starts_with("--cursor-")
        }),
        _ => {
            if READERS.contains(&program) {
                return true;
            }
            if let Some((_, flags)) = VERSION_ONLY.iter().find(|(p, _)| *p == program) {
                return args.len() == 1 && flags.contains(&args[0]);
            }
            tool_reader(program, args)
        }
    }
}

/// The first argument is one of the program's subcommands that only read.
fn tool_reader(program: &str, args: &[&str]) -> bool {
    match TOOL_READERS.iter().find(|(p, _)| *p == program) {
        Some((_, subs)) => subs.is_empty() || args.first().is_some_and(|s| subs.contains(s)),
        None => false,
    }
}

/// A `date` option that sets the clock: `-s`, or a cluster such as `-us`.
fn date_sets(arg: &str) -> bool {
    if !arg.starts_with('-') || arg.starts_with("--") {
        return false;
    }
    for c in arg[1..].chars() {
        match c {
            's' => return true,
            'u' | 'R' => {}
            // Any other letter takes the rest of the word as its value.
            _ => return false,
        }
    }
    false
}

fn go_only_looks(args: &[&str]) -> bool {
    if !tool_reader("go", args) {
        return false;
    }
    match args.first().copied() {
        // `go env -w` and `-u` change the settings.
        Some("env") => !args.iter().any(|a| matches!(*a, "-w" | "-u")),
        // These build packages, and `-toolexec` runs a program of the caller's choosing.
        Some("list") => !args.iter().any(|a| {
            let a = a.trim_start_matches('-');
            a.starts_with("export") || a.starts_with("compiled") || a.starts_with("toolexec") || a.starts_with("exec")
        }),
        _ => true,
    }
}

/// `git` subcommands and arguments that only read.
fn git_only_looks(args: &[&str]) -> bool {
    let start = args.iter().take_while(|a| GIT_HARMLESS_OPTIONS.contains(a)).count();
    let Some(&sub) = args.get(start) else {
        return false;
    };
    let rest = &args[start + 1..];
    // Arguments that write a file, run a program or open a pager, whatever the subcommand.
    let harmful = rest.iter().take_while(|a| **a != "--").any(|a| {
        // `--text` and `--filter=` are options of their own.
        let own = *a == "--text" || a.starts_with("--filter=");
        let refused = [
            "--output",
            "--open-files-in-pager",
            "--ext-diff",
            "--textconv",
            "--filters",
            "--config-env",
            "--exec",
        ];
        (!own && refused.iter().any(|name| long_is(a, name))) || (sub == "grep" && short_has(a, &['O']))
    });
    if harmful {
        return false;
    }
    match sub {
        "branch" | "tag" | "remote" | "stash" | "config" => git_listing(sub, rest),
        // `git reflog expire` and `git reflog delete` change the reflog.
        "reflog" => rest.first().is_none_or(|a| a.starts_with('-') || *a == "show"),
        _ => GIT_READERS.contains(&sub),
    }
}

/// `git branch`, `git tag`, `git remote`, `git stash` and `git config` only read when they list.
fn git_listing(sub: &str, args: &[&str]) -> bool {
    match sub {
        "branch" | "tag" => {
            let listing = args.iter().any(|a| matches!(*a, "-l" | "--list"));
            args.iter().all(|a| {
                matches!(
                    *a,
                    "-a" | "-r"
                        | "-v"
                        | "-vv"
                        | "--all"
                        | "--remotes"
                        | "--verbose"
                        | "--list"
                        | "-l"
                        | "--show-current"
                        | "--merged"
                        | "--no-merged"
                        | "--no-color"
                ) || a.starts_with("--sort=")
                    || a.starts_with("--format=")
                    || a.starts_with("--color")
                    || a.starts_with("--column")
                    // With --list, other words are patterns of names to list, not names to make.
                    || (listing && !a.starts_with('-'))
            })
        }
        "remote" => {
            args.iter()
                .all(|a| matches!(*a, "-v" | "--verbose" | "show" | "get-url"))
                && args.len() <= 2
        }
        "stash" => matches!(args.first(), Some(&"list") | Some(&"show")),
        "config" => {
            args.iter()
                .any(|a| matches!(*a, "--get" | "--list" | "-l" | "--get-all" | "--get-regexp"))
                && args.iter().filter(|a| a.starts_with('-')).all(|a| {
                    matches!(
                        *a,
                        "--get"
                            | "--list"
                            | "-l"
                            | "--get-all"
                            | "--get-regexp"
                            | "--show-origin"
                            | "--show-scope"
                            | "--global"
                            | "--local"
                            | "--system"
                            | "--name-only"
                            | "--null"
                            | "-z"
                            | "--includes"
                            | "--no-includes"
                    ) || a.starts_with("--type=")
                })
        }
        _ => false,
    }
}

/// `sed` only prints: no option that edits in place or reads a script from a file, and every script made only of
/// the commands that print or move through the input ([`sed_script_only_prints`]).
fn sed_only_prints(args: &[&str]) -> bool {
    let mut scripts: Vec<&str> = Vec::new();
    let mut operands: Vec<&str> = Vec::new();
    let mut i = 0;
    let mut ended = false;
    while i < args.len() {
        let a = args[i];
        if ended || !a.starts_with('-') || a == "-" {
            operands.push(a);
        } else if a == "--" {
            ended = true;
        } else if a == "-e" || a == "--expression" {
            let Some(script) = args.get(i + 1) else {
                return false;
            };
            scripts.push(script);
            i += 1;
        } else if let Some(script) = a.strip_prefix("--expression=") {
            scripts.push(script);
        } else if a == "-l" {
            i += 1;
        } else if a.starts_with("--") {
            let known = a.starts_with("--line-length=")
                || matches!(
                    a,
                    "--quiet"
                        | "--silent"
                        | "--regexp-extended"
                        | "--separate"
                        | "--null-data"
                        | "--zero-terminated"
                        | "--unbuffered"
                        | "--posix"
                        | "--debug"
                        | "--sandbox"
                );
            if !known {
                return false;
            }
        } else if !a[1..].chars().all(|c| "nErsuz".contains(c)) {
            // -i edits in place, -f reads the script from a file; anything else unknown is refused too.
            return false;
        }
        i += 1;
    }
    if scripts.is_empty() {
        let Some(first) = operands.first() else {
            return false;
        };
        scripts.push(first);
    }
    scripts.iter().all(|s| sed_script_only_prints(s))
}

/// A sed script made only of commands that print, delete from the output, or move through the input (`p`, `=`, `l`,
/// `q`, `d`, `n`, `s///` without the `e` and `w` flags, and a few more), each with an optional address. Anything
/// else, such as `w` (write a file), `e` (run a command), `r` or a block, makes it not count.
fn sed_script_only_prints(script: &str) -> bool {
    let c: Vec<char> = script.chars().collect();
    let mut i = 0;
    let skip_spaces = |i: &mut usize| {
        while *i < c.len() && (c[*i] == ' ' || c[*i] == '\t') {
            *i += 1;
        }
    };
    loop {
        while i < c.len() && (c[i].is_whitespace() || c[i] == ';') {
            i += 1;
        }
        if i >= c.len() {
            return true;
        }
        if !sed_address(&c, &mut i, false) {
            return false;
        }
        skip_spaces(&mut i);
        if i < c.len() && c[i] == ',' {
            i += 1;
            skip_spaces(&mut i);
            if !sed_address(&c, &mut i, true) {
                return false;
            }
            skip_spaces(&mut i);
        }
        while i < c.len() && c[i] == '!' {
            i += 1;
            skip_spaces(&mut i);
        }
        let Some(&cmd) = c.get(i) else {
            return false;
        };
        i += 1;
        match cmd {
            'p' | 'P' | '=' | 'd' | 'D' | 'n' | 'N' | 'g' | 'G' | 'h' | 'H' | 'x' | 'z' => {}
            'l' | 'q' | 'Q' => {
                skip_spaces(&mut i);
                while i < c.len() && c[i].is_ascii_digit() {
                    i += 1;
                }
            }
            's' => {
                let Some(&delim) = c.get(i) else {
                    return false;
                };
                if delim == '\\' || delim == '\n' {
                    return false;
                }
                i += 1;
                for _ in 0..2 {
                    if !sed_skip_to(&c, &mut i, delim) {
                        return false;
                    }
                }
                // Flags: only the ones that change what matches and what prints (not `e`, which runs the result,
                // or `w`, which writes it to a file).
                while i < c.len() && (c[i].is_ascii_digit() || "gpiImM".contains(c[i])) {
                    i += 1;
                }
            }
            _ => return false,
        }
        skip_spaces(&mut i);
        if i < c.len() && c[i] != ';' && c[i] != '\n' {
            return false;
        }
    }
}

/// Read a sed address (a line number, `$`, `/regex/` with optional `I` or `M`, or after a comma `+N` and `~N`).
/// Returns false when the text isn't one; an address that is left out is fine unless `required`.
fn sed_address(c: &[char], i: &mut usize, required: bool) -> bool {
    match c.get(*i) {
        Some(d) if d.is_ascii_digit() => {
            while *i < c.len() && c[*i].is_ascii_digit() {
                *i += 1;
            }
            if *i < c.len() && c[*i] == '~' {
                *i += 1;
                while *i < c.len() && c[*i].is_ascii_digit() {
                    *i += 1;
                }
            }
            true
        }
        Some('+' | '~') if required => {
            *i += 1;
            let start = *i;
            while *i < c.len() && c[*i].is_ascii_digit() {
                *i += 1;
            }
            *i > start
        }
        Some('$') => {
            *i += 1;
            true
        }
        Some('/') => {
            *i += 1;
            if !sed_skip_to(c, i, '/') {
                return false;
            }
            while *i < c.len() && (c[*i] == 'I' || c[*i] == 'M') {
                *i += 1;
            }
            true
        }
        _ => !required,
    }
}

/// Move past the next `delim` that isn't escaped with a backslash. False when there is none before the end or a new
/// line.
fn sed_skip_to(c: &[char], i: &mut usize, delim: char) -> bool {
    while *i < c.len() {
        if c[*i] == '\\' {
            *i += 2;
            continue;
        }
        if c[*i] == '\n' {
            return false;
        }
        *i += 1;
        if c[*i - 1] == delim {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::{hides_commands, only_looks, redirects_to_file, split_parts, words};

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
            "RUST_LOG=debug git status",
            "LANG=C LC_ALL=C sort file",
            "git branch -a",
            "rg TODO 2>&1 | sort | uniq -c",
            "sed -n '/start/,/end/p' f",
            "sed -n -e '1p' -e '$p' f",
            "sed 's/foo/bar/g' f",
            "sed -E 's|a/b|c|2' f",
            "grep -n 'foo\\|bar' f",
            "rg \"fn \\w+\" src",
            "echo \"a \\\"quoted\\\" word\"",
            "ls # a comment",
            "git --no-pager log -p",
            "git diff -- *",
            "git tag -l 'v*'",
            "git config --get user.name",
            "uniq -c in",
            "xxd -l 64 f",
            "/usr/bin/ls -la",
            "printenv HOME",
            "env",
            "man 5 crontab",
            "date -u +%F",
            "cat a 2>&1 >/dev/null",
            "head -5 f\ntail -5 f",
            "git log --text -p",
            "git rev-list --filter=blob:none HEAD",
            "git diff --exit-code --color",
            "git log --oneline --topo-order",
            "sort --check a",
            "rg --pretty --pre-glob '*.gz' foo",
            "journalctl --since today --system --reverse --until now",
            "journalctl --cursor=x --unit ssh",
            "file --checking-printout f",
            "nm --print-size a.o",
            "date --rfc-3339=s",
        ] {
            assert!(only_looks(c), "{c:?} should count as only looking");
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

    #[test]
    fn escaped_quotes_cant_hide_a_command() {
        for c in [
            "echo \\'; rm -rf ~; echo \\'",
            "echo \\\"; rm -rf ~; echo \\\"",
            "echo \"\\\"; rm -rf ~; echo \"'",
            "ls \\; rm x",
            "echo $'a\\' ; rm -rf ~ ; echo '",
            "echo $'\\x2d'",
            "ls # '\nrm -rf x\n'",
            "echo 'unclosed",
            "echo hi \\",
            "echo \\> out",
            "ls\\\n> out",
        ] {
            assert!(!only_looks(c), "{c:?} must not count as only looking");
        }
        // Escapes inside double quotes are worked out, so a quoted command is still just text.
        assert!(only_looks("echo \"\\\"; rm -rf ~; echo \\\"\""));
    }

    #[test]
    fn the_split_follows_quotes_escapes_and_comments() {
        assert_eq!(
            split_parts("echo \\'; rm -rf ~; echo \\'"),
            ["echo \\'", "rm -rf ~", "echo \\'"]
        );
        assert_eq!(split_parts("cargo test 2>&1 | tail"), ["cargo test 2>&1", "tail"]);
        assert_eq!(split_parts("a >| b; c &> d & e"), ["a >| b", "c &> d", "e"]);
        assert_eq!(split_parts("ls # x; rm y\nrm z"), ["ls", "rm z"]);
        assert_eq!(split_parts("echo 'open"), ["echo 'open"]);
        assert_eq!(words("echo \\'a' b'\\ c \"d\\\"e\""), ["echo", "'a b c", "d\"e"]);
    }

    #[test]
    fn hidden_commands_and_redirections_are_noticed() {
        assert!(hides_commands("cargo test \\'; evil; \\'"));
        assert!(hides_commands("cargo test <(evil)"));
        assert!(hides_commands("cargo test 'open"));
        assert!(!hides_commands("cargo test --all"));
        assert!(redirects_to_file("make >| log"));
        assert!(redirects_to_file("make &> log"));
        assert!(!redirects_to_file("make 2>&1 >/dev/null"));
    }

    #[test]
    fn settings_in_front_must_be_harmless() {
        for c in [
            "LD_PRELOAD=./x.so ls",
            "GIT_EXTERNAL_DIFF=./x git diff",
            "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.pager GIT_CONFIG_VALUE_0=x git log",
            "PAGER=./x man ls",
            "LANG=../../x ls",
            "X=--pre=sh",
            "X=1; rg foo $X",
            "echo --pre=sh; rg foo $_",
        ] {
            assert!(!only_looks(c), "{c:?} must not count as only looking");
        }
    }

    #[test]
    fn options_that_write_or_run_programs_are_refused() {
        for c in [
            "env ls",
            "env -S 'rm -rf x'",
            "env ./script.sh",
            "printenv FOO=bar",
            "git --config-env=core.pager=X log",
            "git -c core.pager=x log",
            "git -C /tmp status",
            "git --exec-path=. log",
            "git -p log",
            "git diff --output=/tmp/x",
            "git log --output /tmp/x",
            "git grep -Ovim foo",
            "git grep -nO foo",
            "git grep --open-files-in-pager=vim foo",
            "git diff --ext-diff",
            // Shortened, which git, sort and the rest take for the whole option.
            "git grep --open-files=./prog foo",
            "git grep --op=./prog foo",
            "git grep --open-files-in-p foo",
            "git diff --out=/tmp/x",
            "git log --ext",
            "git cat-file --filter HEAD:x",
            "sort --out=x a",
            "sort --o x a",
            "sort --comp=./prog a",
            "file --comp -m x",
            "date --se=12:00",
            "ag --pag=./prog foo",
            "journalctl --vac=1",
            "journalctl --rot",
            "journalctl --cursor-file=x",
            "journalctl --cursor-f x",
            "rg --hostname-bin=./prog foo",
            "nm --plugin ./x.so a.o",
            "nm --plug=./x.so a.o",
            "git log --textconv -p",
            "git cat-file --filters HEAD:x",
            "git reflog expire --all",
            "git reflog delete HEAD@{1}",
            "git config user.name x",
            "git config --get x --edit",
            "git branch -d main",
            "rg --pre ./x foo",
            "rg --pre=./x foo",
            "fd -x rm",
            "fd -X rm",
            "fd -HX rm",
            "fd --exec rm",
            "fd --exec-batch rm",
            "tree -o out",
            "tree -ao out",
            "uniq in out",
            "xxd in out",
            "xxd -r dump",
            "man -P ./x ls",
            "man --pager=./x ls",
            "man ./page.1",
            "yq -i '.a = 1' f.yaml",
            "yq --inplace '.a = 1' f.yaml",
            "yq -s '.a' f.yaml",
            "sed -n 'W out' f",
            "sed -n '1w out' f",
            "sed -n '1e rm -rf x' f",
            "sed 's/a/rm x/e' f",
            "sed 's/a/b/w out' f",
            "sed -n -f script.sed f",
            "sed -ni 1p f",
            "sed -n '1r /etc/passwd' f",
            "sed -n '1{p}' f",
            "sort -uo out in",
            "sort -o out in",
            "sort --output=out in",
            "sort --compress-program=./x in",
            "go env -w GOFLAGS=x",
            "go list -toolexec ./x ./...",
            "go list -export ./...",
            "cargo tree",
            "cargo metadata",
            "cargo --config build.rustc=./x version",
            "yarn --version",
            "less f",
            "more f",
            "ldd ./bin",
            "ag --pager=./x foo",
            "file -C -m magic",
            "printf -v x 1",
            "test -v 'a[$(rm x)]'",
            "date -s 2020-01-01",
            "date -us 2020-01-01",
            "hostname evil",
            "python3 --version extra",
            "rustc --print cfg=out.txt",
            "journalctl --vacuum-size=1",
            "tldr --update",
            "./ls",
            "bin/cat f",
            "l? f",
            "rg foo *",
            "sed -n 1p *",
            "sort *",
            "find * -name x",
            "echo ${x@P}",
            "echo \"${x@P}\"",
            "echo $[1+1]",
            "cat <<< hi",
            "cat <> f",
            "cat >&out",
            "awk '{system(\"rm x\")}' f",
            "xargs rm",
            "ls >| out",
            "ls &> out",
        ] {
            assert!(!only_looks(c), "{c:?} must not count as only looking");
        }
    }
}
