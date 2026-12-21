//! Which language a file is in, from its name and, for scripts without an extension, its first line.

use std::{io::Read, path::Path};

/// A language the syntax check knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Language {
    Python,
    JavaScript,
    /// JavaScript with JSX (`.jsx`), read with the TypeScript compiler's parser.
    Jsx,
    TypeScript,
    /// TypeScript with JSX (`.tsx`).
    Tsx,
    C,
    Cpp,
    Rust,
    Java,
    Shell(Shell),
    Json,
    /// A web page: checked by loading it, when a page checker was given.
    Html,
}

/// Which shell a script is written for, so it is read by the shell that will run it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Shell {
    Bash,
    /// `#!/bin/sh`: read by the system's own `sh`, which is what runs it (dash on Debian and Ubuntu, bash elsewhere).
    Sh,
    Zsh,
    Ksh,
}

impl Language {
    /// The name used in the note the model reads.
    pub fn name(self) -> &'static str {
        match self {
            Language::Python => "python",
            Language::JavaScript | Language::Jsx => "javascript",
            Language::TypeScript | Language::Tsx => "typescript",
            Language::C => "c",
            Language::Cpp => "c++",
            Language::Rust => "rust",
            Language::Java => "java",
            Language::Shell(Shell::Bash) => "bash",
            Language::Shell(Shell::Sh) => "sh",
            Language::Shell(Shell::Zsh) => "zsh",
            Language::Shell(Shell::Ksh) => "ksh",
            Language::Json => "json",
            Language::Html => "page",
        }
    }
}

/// The language of the file at `path`, or None when the syntax check doesn't know it. Reads the file's first line
/// only for a `.sh` file and a name without an extension, to find a script's `#!` line.
pub fn language_of(path: &Path) -> Option<Language> {
    let name = path.file_name()?.to_str()?;
    let ext = path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
    let lang = match ext.as_deref() {
        Some("py" | "pyi") => Language::Python,
        Some("js" | "mjs" | "cjs") => Language::JavaScript,
        Some("jsx") => Language::Jsx,
        Some("ts" | "mts" | "cts") => Language::TypeScript,
        Some("tsx") => Language::Tsx,
        Some("c") => Language::C,
        // A `.h` file may be C or C++; the checker decides from the files around it.
        Some("h") => Language::C,
        Some("cpp" | "cc" | "cxx" | "c++" | "hpp" | "hh" | "hxx" | "h++") => Language::Cpp,
        Some("rs") => Language::Rust,
        Some("java") => Language::Java,
        Some("sh") => match shebang_language(path) {
            Some(Language::Shell(shell)) => Language::Shell(shell),
            _ => Language::Shell(Shell::Bash),
        },
        Some("bash") => Language::Shell(Shell::Bash),
        Some("zsh") => Language::Shell(Shell::Zsh),
        Some("ksh") => Language::Shell(Shell::Ksh),
        Some("json") => Language::Json,
        Some("html" | "htm") => Language::Html,
        _ => match name {
            ".bashrc" | ".bash_profile" | ".bash_aliases" | ".bash_logout" => Language::Shell(Shell::Bash),
            ".profile" => Language::Shell(Shell::Sh),
            ".zshrc" | ".zprofile" | ".zshenv" => Language::Shell(Shell::Zsh),
            // Only a name with no extension at all is looked inside: `notes.txt` with a `#!` line is still text.
            _ if ext.is_none() => shebang_language(path)?,
            _ => return None,
        },
    };
    Some(lang)
}

/// The language named on a file's `#!` line, if it has one naming a shell, Python or Node.
fn shebang_language(path: &Path) -> Option<Language> {
    let mut first = [0u8; 256];
    let mut file = std::fs::File::open(path).ok()?;
    let n = file.read(&mut first).ok()?;
    let head = &first[..n];
    let line = head.split(|&b| b == b'\n').next()?;
    let line = std::str::from_utf8(line).ok()?.strip_prefix("#!")?;
    language_from_shebang(line)
}

/// Read the part of a `#!` line after the `#!`: `/bin/bash`, `/usr/bin/env bash`, `/usr/bin/env -S bash -e`.
pub(crate) fn language_from_shebang(line: &str) -> Option<Language> {
    let mut words = line.split_whitespace();
    let mut program = words.next()?;
    if program.rsplit('/').next() == Some("env") {
        program = words.find(|w| !w.starts_with('-') && !w.contains('='))?;
    }
    let shell = match program.rsplit('/').next()? {
        "bash" => Shell::Bash,
        "sh" | "dash" | "ash" => Shell::Sh,
        "zsh" => Shell::Zsh,
        "ksh" | "mksh" | "ksh93" => Shell::Ksh,
        "node" | "nodejs" => return Some(Language::JavaScript),
        p if p == "python3"
            || p == "python"
            || (p.starts_with("python3.") && p[8..].chars().all(|c| c.is_ascii_digit())) =>
        {
            return Some(Language::Python);
        }
        _ => return None,
    };
    Some(Language::Shell(shell))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn languages_from_names() {
        assert_eq!(language_of(Path::new("a/b.py")), Some(Language::Python));
        assert_eq!(language_of(Path::new("x.MJS")), Some(Language::JavaScript));
        assert_eq!(language_of(Path::new("x.tsx")), Some(Language::Tsx));
        assert_eq!(language_of(Path::new("x.cts")), Some(Language::TypeScript));
        assert_eq!(language_of(Path::new("x.hpp")), Some(Language::Cpp));
        assert_eq!(language_of(Path::new("x.rs")), Some(Language::Rust));
        assert_eq!(language_of(Path::new("X.java")), Some(Language::Java));
        assert_eq!(language_of(Path::new("x.json")), Some(Language::Json));
        assert_eq!(language_of(Path::new("index.htm")), Some(Language::Html));
        assert_eq!(language_of(Path::new("x.bash")), Some(Language::Shell(Shell::Bash)));
        assert_eq!(
            language_of(Path::new("/home/u/.bashrc")),
            Some(Language::Shell(Shell::Bash))
        );
        assert_eq!(language_of(Path::new("notes.txt")), None);
        assert_eq!(language_of(Path::new("Makefile")), None);
    }

    #[test]
    fn shebangs() {
        let shell = |s| Some(Language::Shell(s));
        assert_eq!(language_from_shebang("/bin/bash"), shell(Shell::Bash));
        assert_eq!(language_from_shebang(" /bin/sh -e"), shell(Shell::Sh));
        assert_eq!(language_from_shebang("/usr/bin/env bash"), shell(Shell::Bash));
        assert_eq!(language_from_shebang("/usr/bin/env -S zsh -f"), shell(Shell::Zsh));
        assert_eq!(language_from_shebang("/usr/bin/env FOO=1 sh"), shell(Shell::Sh));
        assert_eq!(language_from_shebang("/usr/bin/env python3"), Some(Language::Python));
        assert_eq!(language_from_shebang("/usr/bin/python3.12"), Some(Language::Python));
        assert_eq!(language_from_shebang("/usr/bin/env node"), Some(Language::JavaScript));
        assert_eq!(language_from_shebang("/usr/bin/perl"), None);
    }

    #[test]
    fn scripts_without_an_extension_are_read_by_their_first_line() {
        let dir = std::env::temp_dir().join(format!("lang-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("deploy");
        std::fs::write(&script, "#!/usr/bin/env bash\necho hi\n").unwrap();
        let sh = dir.join("run.sh");
        std::fs::write(&sh, "#!/bin/sh\necho hi\n").unwrap();
        let py = dir.join("tool");
        std::fs::write(&py, "#!/usr/bin/env python3\nprint(1)\n").unwrap();
        let perl = dir.join("old");
        std::fs::write(&perl, "#!/usr/bin/perl\nprint 1;\n").unwrap();
        assert_eq!(language_of(&script), Some(Language::Shell(Shell::Bash)));
        assert_eq!(language_of(&sh), Some(Language::Shell(Shell::Sh)));
        assert_eq!(language_of(&py), Some(Language::Python));
        assert_eq!(language_of(&perl), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
