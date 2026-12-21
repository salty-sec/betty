//! Progress on a tool call whose arguments are still arriving.
//!
//! A model writing a 2,000-line file sends its arguments for minutes. Without word of it, Betty looks stuck (a lesson
//! from an earlier prototype, where long writes were silent). Each client reports how many characters of a call have
//! arrived, and the file's path as soon as it can be read from the half-written arguments.

use betty_core::Delta;

/// Report again after this many more characters.
const EVERY: usize = 512;

/// Tracks one tool call's arguments as they stream in.
#[derive(Debug, Default)]
pub(crate) struct CallProgress {
    reported_chars: Option<usize>,
    path: Option<String>,
}

impl CallProgress {
    /// The arguments so far are `args`. Returns a delta to send when there is news worth reporting.
    pub(crate) fn update(&mut self, name: &str, args: &str) -> Option<Delta> {
        if name.is_empty() {
            return None;
        }
        let chars = args.len();
        let mut news = match self.reported_chars {
            None => true,
            Some(before) => chars >= before + EVERY,
        };
        if self.path.is_none()
            && let Some(p) = find_path(args)
        {
            self.path = Some(p);
            news = true;
        }
        if !news {
            return None;
        }
        self.reported_chars = Some(chars);
        Some(Delta::ToolProgress {
            name: name.to_string(),
            chars,
            path: self.path.clone(),
        })
    }
}

/// The value of a `"path"` or `"file_path"` key in half-written JSON, once its closing quote has arrived.
pub(crate) fn find_path(partial: &str) -> Option<String> {
    for key in ["\"path\"", "\"file_path\""] {
        let mut from = 0;
        while let Some(at) = partial[from..].find(key) {
            let after = from + at + key.len();
            from = after;
            let rest = partial[after..].trim_start();
            let Some(rest) = rest.strip_prefix(':') else { continue };
            let rest = rest.trim_start();
            if !rest.starts_with('"') {
                continue;
            }
            let end = string_end(rest)?;
            return serde_json::from_str::<String>(&rest[..end]).ok();
        }
    }
    None
}

/// Where the JSON string starting at `s[0]` (a quote) ends, just past its closing quote.
pub(crate) fn string_end(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return Some(i + 1),
            _ => i += 1,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_path_is_found_once_its_string_is_closed() {
        assert_eq!(find_path(r#"{"path": "src/ma"#), None);
        assert_eq!(
            find_path(r#"{"path": "src/main.rs", "content": "fn"#).as_deref(),
            Some("src/main.rs")
        );
        assert_eq!(
            find_path(r#"{"content":"x","file_path" :"a \"b\".txt""#).as_deref(),
            Some("a \"b\".txt")
        );
    }

    #[test]
    fn progress_is_reported_at_the_start_on_the_path_and_every_so_often() {
        let mut p = CallProgress::default();
        assert!(p.update("write", "{").is_some());
        assert!(p.update("write", "{\"pa").is_none());
        let Some(Delta::ToolProgress { path, .. }) = p.update("write", "{\"path\": \"a.txt\"") else {
            panic!("expected progress once the path is known");
        };
        assert_eq!(path.as_deref(), Some("a.txt"));
        let long = format!("{{\"path\": \"a.txt\", \"content\": \"{}", "x".repeat(600));
        assert!(p.update("write", &long).is_some());
        assert!(p.update("write", &format!("{long}y")).is_none());
    }
}
