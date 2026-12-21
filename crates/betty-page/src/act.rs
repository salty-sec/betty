//! Clicking and typing: finding the element the model means (by its number from `read_page`, or a CSS selector),
//! checking that it can be acted on, and acting on it the way a person would.
//!
//! A click is a real mouse press and release at the middle of the element, after scrolling it into view, so the
//! page's own handlers run as they would for a person. Before pressing, the element at that point is checked: when
//! something else covers it (a dialog, an overlay), the click would land on that instead, and the model is told so
//! rather than clicking the wrong thing.
//!
//! Typing replaces what a field holds, through the browser's own text input, which fires the same events as typing.

use crate::{
    snapshot::{REFS_KEY, js_helpers},
    tab::Tab,
};
use serde_json::{Value, json};

/// What to act on.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Target {
    /// An element's number from the last `read_page`.
    Ref(u64),
    /// A CSS selector; the first match is used.
    Selector(String),
}

impl Target {
    /// The target named in a tool call's arguments: `ref` (a number, or text such as "3" or "[3]") or `selector`.
    pub(crate) fn from_args(args: &Value) -> Result<Target, String> {
        let selector = args["selector"].as_str().map(str::trim).filter(|s| !s.is_empty());
        let reference = match &args["ref"] {
            Value::Number(n) => n.as_u64().map(Some).ok_or_else(bad_ref)?,
            Value::String(s) if !s.trim().is_empty() => {
                let digits = s.trim().trim_start_matches('[').trim_end_matches(']').trim();
                Some(digits.parse::<u64>().map_err(|_| bad_ref())?)
            }
            _ => None,
        };
        match (reference, selector) {
            (Some(0), _) => Err(bad_ref()),
            (Some(n), _) => Ok(Target::Ref(n)),
            (None, Some(s)) => Ok(Target::Selector(s.to_string())),
            (None, None) => Err("Say which element: give ref (a number from read_page) or selector (CSS).".into()),
        }
    }
}

fn bad_ref() -> String {
    "ref must be an element's number from read_page, like 3.".into()
}

/// An element found on the page: a handle to it and how to name it to the model.
pub(crate) struct Found {
    pub handle: String,
    pub label: String,
}

/// How an element is named in what the model reads: `[3] button "Save"`, or `button "Save" (#save)` for a selector.
pub(crate) const LABEL_FN: &str = concat!(
    "function(prefix) {",
    js_helpers!(),
    "return prefix + roleOf(this) + (nameOf(this) ? ' \"' + clean(nameOf(this), 60) + '\"' : ''); }"
);

/// Find the element a target names.
pub(crate) async fn find(tab: &Tab, target: &Target) -> Result<Found, String> {
    match target {
        Target::Ref(n) => {
            let key = serde_json::to_string(REFS_KEY).unwrap_or_default();
            let count = tab
                .eval(&format!(
                    "(() => {{ const r = window[Symbol.for({key})]; return r ? r.length : -1; }})()"
                ))
                .await?
                .as_i64()
                .unwrap_or(-1);
            if count < 0 {
                return Err(
                    "There are no element numbers for this page: it was never read, or a new page has \
                            loaded since. Call read_page to number the elements, then use the new numbers."
                        .into(),
                );
            }
            if *n > count as u64 {
                return Err(format!(
                    "There is no element [{n}]; the last read_page numbered {count}. Call read_page again to see the \
                     page as it is now."
                ));
            }
            let handle = tab
                .eval_handle(&format!("window[Symbol.for({key})][{}]", n - 1))
                .await?
                .ok_or_else(|| format!("Element [{n}] is gone. Call read_page again."))?;
            let connected = tab
                .call_on(&handle, "function() { return this.isConnected; }", &[])
                .await?;
            if connected != Value::Bool(true) {
                return Err(format!(
                    "Element [{n}] is no longer on the page (the page changed since read_page). Call read_page again \
                     for fresh numbers."
                ));
            }
            let label = tab.call_on(&handle, LABEL_FN, &[json!(format!("[{n}] "))]).await?;
            Ok(Found {
                handle,
                label: label.as_str().unwrap_or("the element").to_string(),
            })
        }
        Target::Selector(selector) => {
            let quoted = serde_json::to_string(selector).unwrap_or_default();
            let count = tab
                .eval(&format!(
                    "(() => {{ try {{ return document.querySelectorAll({quoted}).length; }} catch (e) {{ return -1; }} }})()"
                ))
                .await?
                .as_i64()
                .unwrap_or(-1);
            if count < 0 {
                return Err(format!("{selector:?} isn't a valid CSS selector."));
            }
            if count == 0 {
                return Err(format!(
                    "Nothing on the page matches {selector:?}. Call read_page to see what is there."
                ));
            }
            let handle = tab
                .eval_handle(&format!("document.querySelector({quoted})"))
                .await?
                .ok_or_else(|| format!("Nothing on the page matches {selector:?}."))?;
            let label = tab.call_on(&handle, LABEL_FN, &[json!("")]).await?;
            let mut label = format!("{} ({selector})", label.as_str().unwrap_or("element"));
            if count > 1 {
                label.push_str(&format!(", the first of {count} matches"));
            }
            Ok(Found { handle, label })
        }
    }
}

/// Scroll the element into view and find the point to click, or say why it can't be clicked.
pub(crate) const CLICK_POINT_FN: &str = concat!(
    "function() {",
    js_helpers!(),
    r#"
const el = this;
if (!el.isConnected) return { error: 'gone' };
if (el.disabled || el.getAttribute('aria-disabled') === 'true') return { error: 'disabled' };
el.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
const rects = Array.from(el.getClientRects()).filter((r) => r.width >= 1 && r.height >= 1);
if (!rects.length) return { error: 'hidden' };
const box = rects[0];
const x = Math.min(Math.max(box.left + box.width / 2, 0), innerWidth - 1);
const y = Math.min(Math.max(box.top + box.height / 2, 0), innerHeight - 1);
let hit = document.elementFromPoint(x, y);
while (hit && hit.shadowRoot) {
  const inner = hit.shadowRoot.elementFromPoint(x, y);
  if (!inner || inner === hit) break;
  hit = inner;
}
let ok = !!hit && within(hit, el);
if (!ok && hit) { const label = hit.closest && hit.closest('label'); if (label && label.control === el) ok = true; }
return { x, y, ok, covering: ok ? '' : describe(hit) };
"#,
    "}"
);

/// Press and release the left mouse button on an element.
pub(crate) async fn click(tab: &Tab, found: &Found) -> Result<(), String> {
    let point = tab.call_on(&found.handle, CLICK_POINT_FN, &[]).await?;
    if let Some(error) = point["error"].as_str() {
        return Err(not_actionable(&found.label, error));
    }
    if point["ok"] != Value::Bool(true) {
        return Err(format!(
            "{} is covered by {} at that point, so a click would land on that instead. Close or remove what covers \
             it first (or click that, if it is what you meant).",
            found.label,
            point["covering"].as_str().unwrap_or("another element")
        ));
    }
    let (x, y) = (point["x"].as_f64().unwrap_or(0.0), point["y"].as_f64().unwrap_or(0.0));
    tab.call(
        "Input.dispatchMouseEvent",
        json!({"type": "mouseMoved", "x": x, "y": y}),
    )
    .await?;
    for kind in ["mousePressed", "mouseReleased"] {
        tab.call(
            "Input.dispatchMouseEvent",
            json!({"type": kind, "x": x, "y": y, "button": "left", "buttons": 1, "clickCount": 1}),
        )
        .await?;
    }
    Ok(())
}

/// Get a field ready for typing: check it takes text, focus it and select what it holds, or set the value
/// directly for fields that don't take typed text (a date, a colour, a choice in a list).
pub(crate) const PREPARE_TYPE_FN: &str = concat!(
    "function(text) {",
    js_helpers!(),
    r#"
const el = this;
if (!el.isConnected) return { error: 'gone' };
if (el.disabled || el.getAttribute('aria-disabled') === 'true') return { error: 'disabled' };
if (el.readOnly) return { error: 'readonly' };
el.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
const fire = () => {
  el.dispatchEvent(new Event('input', { bubbles: true }));
  el.dispatchEvent(new Event('change', { bubbles: true }));
};
const tag = el.tagName;
if (tag === 'SELECT') {
  const opts = Array.from(el.options);
  const want = String(text).trim().toLowerCase();
  const pick = opts.find((o) => o.text.trim() === String(text).trim()) || opts.find((o) => o.value === text)
    || opts.find((o) => o.text.trim().toLowerCase() === want)
    || opts.find((o) => o.text.toLowerCase().includes(want) && want);
  if (!pick) return { error: 'no-option', options: opts.slice(0, 20).map((o) => clean(o.text, 40)) };
  pick.selected = true;
  fire();
  return { done: true };
}
if (tag === 'INPUT') {
  const t = el.type;
  if (['checkbox', 'radio', 'button', 'submit', 'reset', 'image', 'file', 'hidden'].includes(t))
    return { error: 'not-text', role: roleOf(el) };
  if (['date', 'time', 'datetime-local', 'month', 'week', 'color', 'range'].includes(t)) {
    const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set;
    setter.call(el, text);
    fire();
    if (el.value !== String(text)) return { error: 'bad-value', kind: t };
    return { done: true };
  }
}
if (tag === 'INPUT' || tag === 'TEXTAREA') {
  el.focus();
  el.select();
  if (text === '') {
    const proto = tag === 'INPUT' ? HTMLInputElement.prototype : HTMLTextAreaElement.prototype;
    Object.getOwnPropertyDescriptor(proto, 'value').set.call(el, '');
    fire();
    return { done: true };
  }
  return { typing: true, field: true };
}
if (el.isContentEditable) {
  el.focus();
  const range = document.createRange();
  range.selectNodeContents(el);
  const sel = getSelection();
  sel.removeAllRanges();
  sel.addRange(range);
  if (text === '') { document.execCommand('delete'); return { done: true }; }
  return { typing: true, field: false };
}
return { error: 'not-text', role: roleOf(el) };
"#,
    "}"
);

/// After typing into a field: tell the page the value changed, as leaving the field would.
pub(crate) const AFTER_TYPE_FN: &str = "function() { this.dispatchEvent(new Event('change', { bubbles: true })); }";

/// What an element holds now, for the report after typing: `= "text"`, or for a password only its length.
pub(crate) const VALUE_FN: &str = concat!(
    "function() {",
    js_helpers!(),
    r#"
const el = this;
if (!el.isConnected) return 'is no longer on the page';
if (el.tagName === 'SELECT') return 'now shows ' + JSON.stringify(clean(Array.from(el.selectedOptions).map((o) => o.text).join(', '), 200));
if (el.type === 'password') return 'now holds ' + el.value.length + ' characters (hidden)';
const v = el.isContentEditable && !('value' in el) ? el.innerText : el.value;
return v ? 'now holds ' + JSON.stringify(clean(v, 300)) : 'is now empty';
"#,
    "}"
);

/// Replace what a field holds with `text`. Returns what it holds afterwards.
pub(crate) async fn type_text(tab: &Tab, found: &Found, text: &str) -> Result<(), String> {
    let prepared = tab.call_on(&found.handle, PREPARE_TYPE_FN, &[json!(text)]).await?;
    if let Some(error) = prepared["error"].as_str() {
        return Err(match error {
            "no-option" => {
                let options: Vec<&str> = prepared["options"]
                    .as_array()
                    .map(|o| o.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                format!(
                    "{} has no option {text:?}. Its options: {}.",
                    found.label,
                    options.join(", ")
                )
            }
            "not-text" => format!(
                "{} doesn't take typed text. Use click for a {}.",
                found.label,
                prepared["role"].as_str().unwrap_or("control")
            ),
            "bad-value" => format!(
                "{} didn't accept {text:?}; a {} field needs its own format (for a date, 2026-12-31).",
                found.label,
                prepared["kind"].as_str().unwrap_or("special")
            ),
            other => not_actionable(&found.label, other),
        });
    }
    if prepared["typing"] == Value::Bool(true) {
        tab.call("Input.insertText", json!({"text": text})).await?;
        if prepared["field"] == Value::Bool(true) {
            tab.call_on(&found.handle, AFTER_TYPE_FN, &[]).await?;
        }
    }
    Ok(())
}

/// What a field holds now, as a phrase: `now holds "a@b.c"`.
pub(crate) async fn value_phrase(tab: &Tab, found: &Found) -> String {
    match tab.call_on(&found.handle, VALUE_FN, &[]).await {
        Ok(Value::String(s)) => s,
        _ => "couldn't be read back".to_string(),
    }
}

/// Press Enter in the focused element (submits a form from a text field).
pub(crate) async fn press_enter(tab: &Tab) -> Result<(), String> {
    let key = json!({"key": "Enter", "code": "Enter", "windowsVirtualKeyCode": 13, "nativeVirtualKeyCode": 13});
    let mut down = key.clone();
    down["type"] = json!("keyDown");
    down["text"] = json!("\r");
    let mut up = key;
    up["type"] = json!("keyUp");
    tab.call("Input.dispatchKeyEvent", down).await?;
    tab.call("Input.dispatchKeyEvent", up).await?;
    Ok(())
}

/// Why an element can't be acted on, for the model.
fn not_actionable(label: &str, why: &str) -> String {
    match why {
        "gone" => format!("{label} is no longer on the page. Call read_page again."),
        "disabled" => format!("{label} is disabled, so it can't be used right now."),
        "readonly" => format!("{label} is read-only."),
        "hidden" => format!("{label} isn't visible (it has no size on the page), so it can't be clicked."),
        other => format!("{label} can't be used ({other})."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_come_from_ref_or_selector() {
        assert_eq!(Target::from_args(&json!({"ref": 3})).unwrap(), Target::Ref(3));
        assert_eq!(Target::from_args(&json!({"ref": "[12]"})).unwrap(), Target::Ref(12));
        assert_eq!(Target::from_args(&json!({"ref": " 4 "})).unwrap(), Target::Ref(4));
        assert_eq!(
            Target::from_args(&json!({"selector": "#save"})).unwrap(),
            Target::Selector("#save".into())
        );
        // A number wins over a selector when both are given.
        assert_eq!(
            Target::from_args(&json!({"ref": 2, "selector": "a"})).unwrap(),
            Target::Ref(2)
        );
        assert!(Target::from_args(&json!({})).unwrap_err().contains("ref"));
        assert!(Target::from_args(&json!({"ref": 0})).is_err());
        assert!(Target::from_args(&json!({"ref": -1})).is_err());
        assert!(Target::from_args(&json!({"ref": "save"})).is_err());
        assert!(Target::from_args(&json!({"selector": "  "})).is_err());
    }

    #[test]
    fn scripts_are_whole_functions() {
        for script in [LABEL_FN, CLICK_POINT_FN, PREPARE_TYPE_FN, VALUE_FN, AFTER_TYPE_FN] {
            assert!(script.starts_with("function("));
            assert!(script.trim_end().ends_with('}'));
        }
    }
}
