//! Reading a tool call's arguments, with errors a model can act on.
//!
//! Local models often send a number as a string ("20") or a yes as "true", so the readers here take either form
//! rather than refusing a call over the type.

use betty_core::ToolOutput;
use serde_json::Value;

/// A required text argument.
pub fn text<'a>(args: &'a Value, name: &str) -> Result<&'a str, ToolOutput> {
    match args.get(name) {
        Some(Value::String(s)) => Ok(s),
        Some(Value::Null) | None => Err(ToolOutput::err(format!("The {name:?} argument is missing."))),
        Some(other) => Err(ToolOutput::err(format!(
            "The {name:?} argument must be text, but it was {other}."
        ))),
    }
}

/// A required path: text that isn't empty.
pub fn path<'a>(args: &'a Value, name: &str) -> Result<&'a str, ToolOutput> {
    let p = text(args, name)?;
    if p.trim().is_empty() {
        Err(ToolOutput::err(format!(
            "The {name:?} argument is empty; give the file's path."
        )))
    } else {
        Ok(p)
    }
}

/// An optional text argument (empty text counts as missing).
pub fn opt_text<'a>(args: &'a Value, name: &str) -> Option<&'a str> {
    args.get(name).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// An optional text argument where anything but text is an error, for an argument that narrows what a call does:
/// leaving it out quietly would do more than was asked.
pub fn only_text<'a>(args: &'a Value, name: &str) -> Result<Option<&'a str>, ToolOutput> {
    match args.get(name) {
        Some(Value::Null) | None => Ok(None),
        _ => text(args, name).map(|s| Some(s).filter(|s| !s.is_empty())),
    }
}

/// An optional whole number, given as a number or as text.
pub fn opt_u64(args: &Value, name: &str) -> Option<u64> {
    match args.get(name)? {
        Value::Number(n) => n
            .as_u64()
            .or_else(|| n.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// An optional yes or no, given as a boolean or as text.
pub fn opt_bool(args: &Value, name: &str) -> Option<bool> {
    match args.get(name)? {
        Value::Bool(b) => Some(*b),
        Value::String(s) => match s.trim().to_lowercase().as_str() {
            "true" | "yes" | "1" => Some(true),
            "false" | "no" | "0" => Some(false),
            _ => None,
        },
        Value::Number(n) => n.as_u64().map(|n| n != 0),
        _ => None,
    }
}

/// An optional list of text, given as a list or as one piece of text.
pub fn opt_list(args: &Value, name: &str) -> Vec<String> {
    match args.get(name) {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|v| match v {
                Value::String(s) => Some(s.clone()),
                Value::Null => None,
                other => Some(other.to_string()),
            })
            .collect(),
        Some(Value::String(s)) if !s.is_empty() => vec![s.clone()],
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn numbers_and_yeses_are_taken_in_either_form() {
        let a = json!({"n": "20", "m": 5, "b": "true", "c": false});
        assert_eq!(opt_u64(&a, "n"), Some(20));
        assert_eq!(opt_u64(&a, "m"), Some(5));
        assert_eq!(opt_bool(&a, "b"), Some(true));
        assert_eq!(opt_bool(&a, "c"), Some(false));
        assert_eq!(opt_u64(&a, "missing"), None);
    }

    #[test]
    fn a_missing_text_argument_is_named() {
        let err = text(&json!({}), "path").unwrap_err();
        assert!(err.is_error && err.text.contains("\"path\""));
    }
}
