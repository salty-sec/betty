//! Reading a page as text, with numbered references to the things on it that can be clicked or typed into.
//!
//! Script run in the page walks what is shown (hidden elements are skipped, open shadow roots are entered) and
//! hands back a list of items: lines of text, and the interactive elements (links, buttons, fields, and elements
//! that only look clickable). It keeps the elements themselves in a list on the page, in the same order, so a later
//! `click` or `type` can find element 3 again. This side numbers the elements from 1, in that order, and writes the
//! text the model reads.
//!
//! The list is kept on the page under a symbol, so it is gone as soon as the page is replaced: a number from an
//! earlier page can never point at an element of a new one.

use serde_json::Value;

/// The key the page keeps the element list under. Shared with the script in `act.rs`.
pub(crate) const REFS_KEY: &str = "page-tools.refs";

/// Script helpers used by every piece of script that looks at elements: whether an element is interactive, what
/// role and name to show for it, and a short description of any element. Kept as a macro so it can be glued into
/// other script with `concat!`.
macro_rules! js_helpers {
    () => {
        r#"
const ROLES = new Set(['button','link','checkbox','radio','switch','tab','menuitem','menuitemcheckbox',
  'menuitemradio','option','textbox','searchbox','combobox','slider','spinbutton','treeitem']);
const clean = (s, n) => { const t = String(s == null ? '' : s).replace(/\s+/g, ' ').trim();
  return t.length > n ? t.slice(0, n - 1) + '\u2026' : t; };
const isEditable = (el) => el.isContentEditable && !(el.parentElement && el.parentElement.isContentEditable);
const nativeInteractive = (el) => {
  const tag = el.tagName;
  if (tag === 'A' || tag === 'AREA') return el.hasAttribute('href');
  if (tag === 'BUTTON' || tag === 'SELECT' || tag === 'TEXTAREA' || tag === 'SUMMARY') return true;
  if (tag === 'INPUT') return el.type !== 'hidden';
  if (ROLES.has(el.getAttribute('role'))) return true;
  if (isEditable(el)) return true;
  return el.hasAttribute('onclick');
};
const looksClickable = (el) => {
  if (el.hasAttribute('tabindex') && el.tabIndex >= 0 && el !== document.body) return true;
  const cursor = getComputedStyle(el).cursor;
  if (cursor !== 'pointer') return false;
  const parent = el.parentElement;
  return !parent || getComputedStyle(parent).cursor !== 'pointer';
};
const roleOf = (el) => {
  const r = el.getAttribute('role');
  if (r && ROLES.has(r)) return r;
  const tag = el.tagName;
  if (tag === 'A' || tag === 'AREA') return 'link';
  if (tag === 'BUTTON' || tag === 'SUMMARY') return 'button';
  if (tag === 'SELECT') return el.multiple ? 'listbox' : 'select';
  if (tag === 'TEXTAREA') return 'textbox';
  if (tag === 'INPUT') {
    const t = el.type;
    if (t === 'checkbox' || t === 'radio') return t;
    if (t === 'button' || t === 'submit' || t === 'reset' || t === 'image') return 'button';
    if (t === 'range') return 'slider';
    if (t === 'search') return 'searchbox';
    if (t === 'file') return 'file picker';
    if (['text','email','password','tel','url','number'].includes(t)) return 'textbox';
    return t + ' field';
  }
  if (isEditable(el)) return 'textbox';
  return 'clickable';
};
const nameOf = (el) => {
  const aria = el.getAttribute('aria-label');
  if (aria && aria.trim()) return clean(aria, 100);
  const by = el.getAttribute('aria-labelledby');
  if (by) {
    const t = by.split(/\s+/).map((id) => document.getElementById(id)).filter(Boolean)
      .map((e) => e.innerText || e.textContent).join(' ');
    if (clean(t, 100)) return clean(t, 100);
  }
  if (el.labels && el.labels.length) {
    const t = Array.from(el.labels).map((l) => l.innerText || l.textContent).join(' ');
    if (clean(t, 100)) return clean(t, 100);
  }
  const tag = el.tagName;
  if (tag === 'INPUT') {
    const t = el.type;
    if (t === 'submit' || t === 'reset' || t === 'button')
      return clean(el.value || (t === 'submit' ? 'Submit' : t === 'reset' ? 'Reset' : ''), 100);
    if (t === 'image') return clean(el.alt || el.title, 100);
    return clean(el.placeholder || el.title || el.name, 100);
  }
  if (tag === 'TEXTAREA') return clean(el.placeholder || el.title || el.name, 100);
  if (tag === 'SELECT') return clean(el.title || el.name, 100);
  const text = clean(el.innerText || el.textContent, 100);
  if (text) return text;
  const img = el.querySelector && el.querySelector('img[alt]');
  if (img && img.alt) return clean(img.alt, 100);
  return clean(el.title || el.getAttribute('placeholder'), 100);
};
const describe = (el) => {
  if (!el || el.nodeType !== 1) return 'nothing';
  let d = el.tagName.toLowerCase();
  if (el.id) d += '#' + el.id;
  else if (typeof el.className === 'string' && el.className.trim())
    d += '.' + el.className.trim().split(/\s+/).slice(0, 2).join('.');
  const n = nameOf(el);
  return n ? d + ' "' + clean(n, 40) + '"' : d;
};
const within = (node, el) => {
  while (node) { if (node === el) return true; node = node.parentNode || node.host; }
  return false;
};
"#
    };
}
pub(crate) use js_helpers;

/// The script that reads the page. It returns `{items, truncated}`; each item is `{t: "line", p, s}` (a line of
/// text `s` with a prefix `p`, such as `## ` for a heading) or `{t: "el", p, role, name, ...}` (an interactive
/// element). The elements are kept on the page, in order, under [`REFS_KEY`].
pub(crate) const READ_SCRIPT: &str = concat!(
    "(() => {",
    js_helpers!(),
    r#"
const MAX_ITEMS = 3000;
const items = [];
const refs = [];
let truncated = false;
let line = '';
let listDepth = 0;
let bullet = '';
let heading = '';
const prefix = () => {
  if (heading) return heading;
  if (bullet) { const b = bullet; bullet = ''; return b; }
  return listDepth > 0 ? '  '.repeat(listDepth) : '';
};
const flush = () => {
  const s = clean(line, 2000);
  line = '';
  if (!s) return;
  if (items.length >= MAX_ITEMS) { truncated = true; return; }
  items.push({ t: 'line', p: prefix(), s });
};
const add = (text) => { line += text; };
const BLOCK = /^(block|flex|grid|list-item|table|table-row|table-caption|flow-root|table-row-group|table-header-group|table-footer-group)$/;
const SKIP = new Set(['SCRIPT','STYLE','NOSCRIPT','TEMPLATE','HEAD','META','LINK','TITLE','svg','SVG','OPTION','DATALIST']);
const hasInteractiveInside = (el) => {
  const all = el.querySelectorAll('a[href],button,input:not([type=hidden]),select,textarea,summary,[role],[contenteditable],[onclick],[tabindex]');
  for (const c of all) if (c !== el && nativeInteractive(c)) return true;
  return false;
};
const element = (el) => {
  const role = roleOf(el);
  const item = { t: 'el', p: '', role, name: nameOf(el) };
  const tag = el.tagName;
  if (tag === 'INPUT' && el.type !== 'checkbox' && el.type !== 'radio' && role !== 'button') {
    if (el.type !== 'text' && role === 'textbox') item.kind = el.type;
    if (el.type === 'password') item.secret = el.value.length;
    else if (el.type === 'file') item.value = el.files && el.files.length ? Array.from(el.files).map((f) => f.name).join(', ') : '';
    else item.value = clean(el.value, 200);
  } else if (tag === 'TEXTAREA') {
    item.value = clean(el.value, 200);
  } else if (tag === 'SELECT') {
    item.value = clean(Array.from(el.selectedOptions).map((o) => o.text).join(', '), 100);
    item.options = Array.from(el.options).slice(0, 12).map((o) => clean(o.text, 40));
    item.more = Math.max(0, el.options.length - 12);
  } else if (isEditable(el)) {
    item.value = clean(el.innerText, 200);
  }
  if (tag === 'A' && el.getAttribute('href')) item.href = clean(el.getAttribute('href'), 100);
  const checkable = (tag === 'INPUT' && (el.type === 'checkbox' || el.type === 'radio'));
  if (checkable) item.checked = el.checked;
  else if (el.hasAttribute('aria-checked')) item.checked = el.getAttribute('aria-checked') === 'true';
  if (el.hasAttribute('aria-expanded')) item.expanded = el.getAttribute('aria-expanded') === 'true';
  if (tag === 'DETAILS' || (tag === 'SUMMARY' && el.parentElement && el.parentElement.tagName === 'DETAILS'))
    item.expanded = (tag === 'DETAILS' ? el : el.parentElement).open;
  if (el.disabled || el.getAttribute('aria-disabled') === 'true') item.disabled = true;
  return item;
};
const walk = (node, shown) => {
  if (items.length >= MAX_ITEMS) { truncated = true; return; }
  if (node.nodeType === 3) { if (shown) add(node.data); return; }
  if (node.nodeType !== 1 && node.nodeType !== 11) return;
  if (node.nodeType === 11) { for (const c of node.childNodes) walk(c, shown); return; }
  const el = node;
  if (SKIP.has(el.tagName) || el.hidden || el.getAttribute('aria-hidden') === 'true') return;
  const style = getComputedStyle(el);
  if (style.display === 'none') return;
  const visible = style.visibility === 'visible';
  const tag = el.tagName;
  const block = BLOCK.test(style.display) || tag === 'BR' || tag === 'HR' || tag === 'LI';
  if (tag === 'BR') { flush(); return; }
  if (tag === 'HR') { flush(); if (visible) items.push({ t: 'line', p: '', s: '---' }); return; }
  if (tag === 'IMG') {
    if (visible && el.alt && el.alt.trim()) add(' [image: ' + clean(el.alt, 80) + '] ');
    return;
  }
  if (tag === 'IFRAME' || tag === 'FRAME') { flush(); if (visible) items.push({ t: 'line', p: '', s: '[frame ' + clean(el.getAttribute('src') || '', 80) + ']' }); return; }
  if (tag === 'CANVAS') { flush(); if (visible) items.push({ t: 'line', p: '', s: '[canvas ' + el.width + 'x' + el.height + ']' }); return; }
  if (tag === 'VIDEO' || tag === 'AUDIO') { flush(); if (visible) items.push({ t: 'line', p: '', s: '[' + tag.toLowerCase() + ']' }); return; }
  if ((tag === 'TD' || tag === 'TH') && el.previousElementSibling) add(' | ');
  let interactive = visible && el.getClientRects().length > 0 && (nativeInteractive(el) || looksClickable(el));
  if (interactive && roleOf(el) === 'clickable' && !nameOf(el) ) interactive = false;
  if (interactive) {
    flush();
    if (items.length >= MAX_ITEMS) { truncated = true; return; }
    const item = element(el);
    item.p = prefix();
    items.push(item);
    refs.push(el);
    const descend = tag !== 'SELECT' && tag !== 'TEXTAREA' && tag !== 'INPUT' && !isEditable(el) && hasInteractiveInside(el);
    if (!descend) return;
    // The elements inside are listed on their own, so the container is named by its own text only.
    const own = clean(Array.from(el.childNodes).filter((c) => c.nodeType === 3).map((c) => c.data).join(' '), 100);
    if (own) item.name = own;
  }
  if (tag === 'LABEL' && el.control && el.control.getClientRects().length && getComputedStyle(el.control).visibility === 'visible') {
    // The field it labels carries the label's text as its name, so the text isn't repeated; only the field is listed.
    flush();
    if (el.contains(el.control)) walk(el.control, visible);
    return;
  }
  if (tag === 'PRE' && visible && !interactive) {
    flush();
    for (const l of (el.innerText || '').split('\n').slice(0, 200)) {
      if (items.length >= MAX_ITEMS) { truncated = true; break; }
      if (l.trim()) items.push({ t: 'line', p: '    ', s: l.slice(0, 400) });
    }
    return;
  }
  const isHeading = /^H[1-6]$/.test(tag);
  const savedHeading = heading;
  if (block) flush();
  if (tag === 'UL' || tag === 'OL') listDepth++;
  if (tag === 'LI') bullet = '  '.repeat(Math.max(0, listDepth - 1)) + '- ';
  if (isHeading) heading = '#'.repeat(Number(tag[1])) + ' ';
  const kids = el.shadowRoot ? el.shadowRoot.childNodes
    : tag === 'SLOT' && el.assignedNodes({ flatten: true }).length ? el.assignedNodes({ flatten: true })
    : el.childNodes;
  for (const c of kids) if (!(interactive && c.nodeType === 3)) walk(c, visible);
  if (block || isHeading) flush();
  if (isHeading) heading = savedHeading;
  if (tag === 'UL' || tag === 'OL') listDepth--;
  if (tag === 'LI') bullet = '';
};
if (document.body) walk(document.body, true);
flush();
Object.defineProperty(window, Symbol.for('"#,
    "page-tools.refs",
    r#"'), { value: refs, configurable: true, enumerable: false, writable: true });
return { items, truncated };
})()"#
);

/// What reading a page gave: the text, how many elements were numbered, and whether anything was left out.
#[derive(Debug, PartialEq)]
pub(crate) struct Reading {
    pub text: String,
    pub elements: usize,
    /// Elements numbered but not shown because the text was cut.
    pub hidden_elements: usize,
    pub cut: bool,
}

/// Write the items the page script returned as text, numbering the interactive elements from 1 in order, and cut
/// it at `max_chars` (at a line's end).
pub(crate) fn format(result: &Value, max_chars: usize) -> Reading {
    let items = result["items"].as_array().cloned().unwrap_or_default();
    let mut text = String::new();
    let mut number = 0usize;
    let mut cut = result["truncated"].as_bool().unwrap_or(false);
    let mut hidden_elements = 0usize;
    for item in &items {
        let line = match item["t"].as_str() {
            Some("el") => {
                number += 1;
                format!("{}{}", item["p"].as_str().unwrap_or(""), element_line(number, item))
            }
            _ => format!(
                "{}{}",
                item["p"].as_str().unwrap_or(""),
                item["s"].as_str().unwrap_or("")
            ),
        };
        if text.len() + line.len() + 1 > max_chars {
            cut = true;
            if item["t"].as_str() == Some("el") {
                hidden_elements += 1;
            }
            continue;
        }
        text.push_str(&line);
        text.push('\n');
    }
    Reading {
        text,
        elements: number,
        hidden_elements,
        cut,
    }
}

/// One element as the model sees it: `[3] button "Save"`, `[4] textbox "Email" (email) = "a@b.c"`.
pub(crate) fn element_line(number: usize, item: &Value) -> String {
    let role = item["role"].as_str().unwrap_or("element");
    let mut out = format!("[{number}] {role}");
    if let Some(name) = item["name"].as_str().filter(|n| !n.is_empty()) {
        out.push_str(&format!(" {}", quote(name)));
    }
    if let Some(kind) = item["kind"].as_str() {
        out.push_str(&format!(" ({kind})"));
    }
    if let Some(n) = item["secret"].as_u64() {
        // A password's value is never shown, only whether there is one.
        if n == 0 {
            out.push_str(" (empty)");
        } else {
            out.push_str(&format!(" ({n} characters, hidden)"));
        }
    } else if let Some(value) = item["value"].as_str() {
        if value.is_empty() {
            out.push_str(" (empty)");
        } else {
            out.push_str(&format!(" = {}", quote(value)));
        }
    }
    match item["checked"].as_bool() {
        Some(true) => out.push_str(" checked"),
        Some(false) => out.push_str(" not checked"),
        None => {}
    }
    match item["expanded"].as_bool() {
        Some(true) => out.push_str(" expanded"),
        Some(false) => out.push_str(" collapsed"),
        None => {}
    }
    if item["disabled"].as_bool() == Some(true) {
        out.push_str(" disabled");
    }
    if let Some(href) = item["href"].as_str() {
        out.push_str(&format!(" -> {href}"));
    }
    if let Some(options) = item["options"].as_array().filter(|o| !o.is_empty()) {
        let list: Vec<&str> = options.iter().filter_map(Value::as_str).collect();
        out.push_str(&format!(" options: {}", list.join(", ")));
        let more = item["more"].as_u64().unwrap_or(0);
        if more > 0 {
            out.push_str(&format!(" and {more} more"));
        }
    }
    out
}

/// Text in double quotes, with any double quotes inside it escaped.
fn quote(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample() -> Value {
        json!({"truncated": false, "items": [
            {"t": "line", "p": "# ", "s": "Sign in"},
            {"t": "line", "p": "", "s": "Welcome back."},
            {"t": "el", "p": "", "role": "textbox", "name": "Email", "kind": "email", "value": "a@b.c"},
            {"t": "el", "p": "", "role": "textbox", "name": "Password", "secret": 8},
            {"t": "el", "p": "", "role": "checkbox", "name": "Remember me", "checked": false},
            {"t": "el", "p": "", "role": "select", "name": "Language", "value": "English",
             "options": ["English", "Norsk"], "more": 3},
            {"t": "el", "p": "- ", "role": "link", "name": "Forgot \"it\"?", "href": "/reset"},
            {"t": "el", "p": "", "role": "button", "name": "Sign in", "disabled": true},
            {"t": "line", "p": "  ", "s": "Footer"}
        ]})
    }

    #[test]
    fn elements_are_numbered_in_order() {
        let reading = format(&sample(), 10_000);
        assert_eq!(reading.elements, 6);
        assert!(!reading.cut);
        let expected = "\
# Sign in
Welcome back.
[1] textbox \"Email\" (email) = \"a@b.c\"
[2] textbox \"Password\" (8 characters, hidden)
[3] checkbox \"Remember me\" not checked
[4] select \"Language\" = \"English\" options: English, Norsk and 3 more
- [5] link \"Forgot \\\"it\\\"?\" -> /reset
[6] button \"Sign in\" disabled
  Footer
";
        assert_eq!(reading.text, expected);
    }

    #[test]
    fn long_pages_are_cut_at_a_line_and_say_how_many_elements_were_left_out() {
        let reading = format(&sample(), 60);
        assert!(reading.cut);
        assert!(reading.text.len() <= 60);
        assert!(reading.text.ends_with('\n'));
        assert!(reading.text.starts_with("# Sign in\nWelcome back.\n"));
        // The numbers stay the same as on the uncut page, so a number still finds its element.
        assert_eq!(reading.elements, 6);
        assert!(reading.hidden_elements >= 4);
    }

    #[test]
    fn empty_and_unknown_fields_are_shown_plainly() {
        let item = json!({"role": "textbox", "name": "", "value": ""});
        assert_eq!(element_line(9, &item), "[9] textbox (empty)");
        let item = json!({"role": "textbox", "name": "Pin", "secret": 0});
        assert_eq!(element_line(1, &item), "[1] textbox \"Pin\" (empty)");
        assert_eq!(element_line(2, &json!({})), "[2] element");
    }

    #[test]
    fn the_script_keeps_its_element_list_under_the_shared_key() {
        assert!(READ_SCRIPT.contains(&format!("Symbol.for('{REFS_KEY}')")));
    }
}
