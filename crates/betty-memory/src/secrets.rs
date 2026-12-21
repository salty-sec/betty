//! A simple guard against saving passwords and keys in lasting notes.
//!
//! Notes are plain files that stay on disk for months, may be copied into other projects, and go into the prompt of
//! every later session, possibly one that talks to a cloud API. A secret has no place there. The guard is
//! deliberately simple: it looks for the shapes secrets usually have (private key blocks, the prefixes of well-known
//! tokens, `password = ...` lines, and long random-looking strings). It can't catch everything, and it can be fooled
//! on purpose; it is there to stop the honest mistake of a model writing down a key it has just seen.

use regex::Regex;
use std::sync::LazyLock;

/// Patterns for well-known kinds of secret, each with the words the refusal uses for it.
static KNOWN: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    [
        (r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY( BLOCK)?-----", "a private key block"),
        (r"\b(ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}", "a GitHub token"),
        (r"\bgithub_pat_[A-Za-z0-9_]{20,}", "a GitHub token"),
        (r"\bglpat-[A-Za-z0-9_-]{16,}", "a GitLab token"),
        (r"\bsk-[A-Za-z0-9_-]{20,}", "an API key"),
        (r"\b(sk|rk|pk)_(live|test)_[A-Za-z0-9]{16,}", "an API key"),
        (r"\b(AKIA|ASIA)[0-9A-Z]{16}\b", "a cloud access key"),
        (r"\bAIza[0-9A-Za-z_-]{30,}", "an API key"),
        (r"\bxox[abprs]-[A-Za-z0-9-]{10,}", "a chat service token"),
        (r"\bhf_[A-Za-z0-9]{30,}", "an API token"),
        (r"\bnpm_[A-Za-z0-9]{30,}", "a package registry token"),
        (
            r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}",
            "a signed web token",
        ),
    ]
    .into_iter()
    .map(|(pattern, what)| (Regex::new(pattern).expect("the secret patterns are valid"), what))
    .collect()
});

/// `password: hunter22`, `API_KEY=abc123...`: a word that names a secret, then `:` or `=`, then a value. What
/// follows the value is captured too, so [`assigned_secret`] can tell a value from the start of a sentence.
static ASSIGNED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\b(?:password|passwd|passphrase|pwd|secret|api[_-]?key|access[_-]?key|private[_-]?key",
        r"|auth[_-]?token|access[_-]?token|token)\b\s*[:=]\s*(?P<value>\S{6,})(?P<more>[ \t]+[a-z])?",
    ))
    .expect("the assignment pattern is valid")
});

/// What kind of secret `text` seems to hold, in words for the refusal, or None when it looks clean. The secret
/// itself is never part of the answer, so it can't end up in output.
pub fn looks_like_secret(text: &str) -> Option<&'static str> {
    for (pattern, what) in KNOWN.iter() {
        if pattern.is_match(text) {
            return Some(what);
        }
    }
    if assigned_secret(text) {
        return Some("a password or key written as a value");
    }
    text.split(|c: char| !(c.is_ascii_alphanumeric() || "+/=_-".contains(c)))
        .any(random_looking)
        .then_some("a long random-looking string, like a key or token")
}

/// A secret written as a value (`password: hunter22`). Not every such line is one, so these are let through: a
/// value that refers to the secret rather than holding it (`$API_KEY`, `<yours here>`, a path such as
/// `~/.ssh/id_ed25519`, a web address), and a plain word that starts a sentence (`token: stored in the keyring`).
fn assigned_secret(text: &str) -> bool {
    ASSIGNED.captures_iter(text).any(|caps| {
        let value = caps["value"].trim_end_matches(['.', ',', ';', ')', '"', '\'']);
        let refers = value.starts_with(['$', '<', '~', '/', '{'])
            || value.starts_with("./")
            || value.starts_with("../")
            || value.contains("://");
        let prose = caps.name("more").is_some() && value.chars().all(|c| c.is_ascii_alphabetic());
        value.chars().count() >= 6 && !refers && !prose
    })
}

/// A long string that looks random, like a key or token, rather than like words, a path, a model's name or a hash.
///
/// The string is a run of the characters keys are written with (letters, digits, `+/=_-`). Its parts, split at
/// those punctuation marks, are looked at together, leaving out parts that are plain hexadecimal (a commit hash,
/// a checksum, a UUID's pieces), which never count. The run must be 32 characters or more and what's left of it
/// 28; it must mix lower-case letters, upper-case letters and digits, change between those three kinds of character
/// often (random text changes about six times in ten, names written in CamelCase or with version numbers about three
/// in ten), and be varied.
fn random_looking(word: &str) -> bool {
    if word.len() < 32 {
        return false;
    }
    let parts: Vec<&str> = word
        .split(['+', '/', '=', '_', '-'])
        .filter(|p| !(p.len() >= 7 && p.chars().all(|c| c.is_ascii_hexdigit())))
        .collect();
    let kept: String = parts.concat();
    // A little shorter than the run, so a 32-character key that happens to hold a `/` or `=` still counts.
    if kept.len() < 28 {
        return false;
    }
    let has = |f: fn(&char) -> bool| kept.chars().any(|c| f(&c));
    if !(has(char::is_ascii_lowercase) && has(char::is_ascii_uppercase) && has(char::is_ascii_digit)) {
        return false;
    }
    let kind = |c: char| match c {
        'a'..='z' => 0,
        'A'..='Z' => 1,
        _ => 2,
    };
    let (mut pairs, mut changes) = (0usize, 0usize);
    for part in &parts {
        let chars: Vec<char> = part.chars().collect();
        for pair in chars.windows(2) {
            pairs += 1;
            if kind(pair[0]) != kind(pair[1]) {
                changes += 1;
            }
        }
    }
    pairs > 0 && changes * 100 >= pairs * 45 && entropy(&kept) > 4.0
}

/// Shannon entropy in bits per character.
fn entropy(word: &str) -> f64 {
    let mut counts = [0usize; 256];
    for b in word.bytes() {
        counts[b as usize] += 1;
    }
    let n = word.len() as f64;
    counts
        .iter()
        .filter(|&&c| c > 0)
        .map(|&c| {
            let p = c as f64 / n;
            -p * p.log2()
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn well_known_secrets_are_caught() {
        let cases = [
            "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAA\n-----END OPENSSH PRIVATE KEY-----",
            "-----BEGIN RSA PRIVATE KEY-----",
            "-----BEGIN PGP PRIVATE KEY BLOCK-----",
            "my token is ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "github_pat_11ABCDEFG0123456789_abcdefghijklmnop",
            "key sk-proj-abcdefghijklmnopqrstuvwxyz012345",
            "sk-ant-api03-abcdefghijklmnopqrstuvwx",
            "AKIAIOSFODNN7EXAMPLE",
            "xoxb-123456789012-abcdefghij",
            "glpat-abcdefghij0123456789",
            "sk_live_abcdefghijklmnop1234",
            "AIzaSyA-abcdefghijklmnopqrstuvwxyz12345",
            "hf_abcdefghijklmnopqrstuvwxyzABCDEFGH",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
            "password: hunter22",
            "API_KEY=abc123def456",
            "the wifi passphrase = correct-horse-battery",
            "random blob: q8Zt3LmP0xVb7NcR2wYk9HsJ4dFg6TaE1uQi",
            "PIfxIVX6KllGInVMJrKpTwWn4kkBrgBG",
            "secret IEA0oSlbyp5dC5dlM21WOC6iAbHCjCvQ2NjMEqm9 here",
            "jmwvxx93Sr4mbQMhD0D467m3ADWrGnfhuWLjMVe6ycQt",
            "yT2dHwobMOEjCOEALouqOj+bMiqef9DNfweN5cnA",
            "Nyzfr0rVdRrlC3x9UNKnp5w2b+4bJa7IS+RrbO3d",
            "password: letmein",
            "db password = Tr0ub4dor&3",
        ];
        for case in cases {
            assert!(looks_like_secret(case).is_some(), "missed: {case}");
        }
    }

    #[test]
    fn ordinary_notes_pass() {
        let cases = [
            "My favorite color is red.",
            "The user keeps passwords in 1Password; never ask for them.",
            "The deploy key is in ~/.ssh/deploy_ed25519 (never read it).",
            "API_KEY=$OPENAI_API_KEY is set in the shell profile.",
            "token: <put yours here>",
            "Released at commit 3f2a9c1d8e7b6a5f4e3d2c1b0a9f8e7d6c5b4a39.",
            "sha256 e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            "Docs live at https://github.com/salty-sec/betty/blob/main/docs/SPEC.md",
            "Build with CARGO_TARGET_DIR=/home/claude/target-memory cargo test -p betty-memory",
            "Use the Strata server at http://192.168.1.40:8080/v1 with Qwen4-32B-Instruct-Q4_K_M.",
            "Prefers snake_case names like parse_tool_call_arguments_from_text_reply.",
            "The sk- prefix marks keys from that provider.",
            "See https://github.com/salty-sec/Betty/commit/3f2a9c1d8e7b6a5f4e3d2c1b0a9f8e7d6c5b4a39 for the fix.",
            "Model: https://huggingface.co/Qwen/Qwen3-Coder-30B-A3B-Instruct-GGUF/resolve/main/Q4_K_M.gguf",
            "The parser is in src/betty-models/src/ProfileLoader2/ParseToolCallArgumentsFromText.rs",
            "Model file: Qwen2.5-Coder-32B-Instruct-Q4_K_M-00001-of-00002.gguf",
            "Request id 123e4567-e89b-12d3-a456-426614174000 was the failing one.",
            "Auth token: stored in the keyring, never in files.",
            "private_key: ~/.ssh/id_ed25519",
            "api_key: https://console.example.com/keys has the page to make one.",
        ];
        for case in cases {
            assert_eq!(looks_like_secret(case), None, "false alarm: {case}");
        }
    }

    #[test]
    fn the_answer_never_holds_the_secret() {
        let what = looks_like_secret("ghp_abcdefghijklmnopqrstuvwxyz0123456789").unwrap();
        assert!(!what.contains("ghp_"));
    }
}
