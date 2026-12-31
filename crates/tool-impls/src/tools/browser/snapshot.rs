//! The page snapshot the `browser` tool hands the model: a DOM walk
//! (ported from ZCode's browser-use snapshot, budgets included) that assigns
//! `e1…eN` refs to the visible interactive elements and stores the
//! element map on `window.__codesmithRefs`, plus a readable outline of the
//! page's text. The scripts run through `Runtime.evaluate`; Rust renders the
//! captured JSON as compact text so the budget logic is testable here.
//!
//! What the snapshot is not: an accessibility tree. Roles are the explicit
//! ARIA role or the tag's implicit one; names come from aria-label / alt /
//! title / placeholder / label / text content. Every snapshot reassigns refs
//! and voids the previous map; a navigation voids them too.

use serde_json::Value;

/// Elements per snapshot (ZCode's budget).
const MAX_ELEMENTS: usize = 200;
/// Text nodes per snapshot.
const MAX_TEXT_NODES: usize = 120;
/// Whole-rendered-snapshot ceiling; the model can widen with `evaluate`.
const RENDER_LIMIT: usize = 20_000;

/// Collects the snapshot (see the module doc). Returns JSON.
pub const SNAPSHOT_SCRIPT: &str = r#"(() => {
  const MAX_ELEMENTS = 200, MAX_TEXT_NODES = 120;
  const NAME_LIMIT = 120, TEXT_LIMIT = 200, ATTR_LIMIT = 200;
  const ACTION = 'a[href],button,input,textarea,select,[role],[onclick],[tabindex],summary,label,[contenteditable]';
  const TEXT = 'h1,h2,h3,h4,h5,h6,p,li,blockquote,pre,td,th,dt,dd,figcaption';
  const refs = new Map();
  window.__codesmithRefs = refs;
  const clean = (s) => (s || '').replace(/\s+/g, ' ').trim();
  const cut = (s, n) => { s = clean(s); return s.length > n ? s.slice(0, n - 1) + '…' : s; };
  const visible = (el) => {
    const r = el.getBoundingClientRect();
    if (r.width === 0 && r.height === 0) return false;
    const s = getComputedStyle(el);
    return s.visibility !== 'hidden' && s.display !== 'none';
  };
  const roleOf = (el) => {
    const explicit = el.getAttribute('role');
    if (explicit) return explicit;
    const tag = el.tagName.toLowerCase();
    if (tag === 'a') return 'link';
    if (tag === 'input') {
      const type = (el.getAttribute('type') || 'text').toLowerCase();
      if (type === 'hidden') return 'hidden';
      if (type === 'checkbox' || type === 'radio') return type;
      if (type === 'button' || type === 'submit' || type === 'reset' || type === 'image') return 'button';
      if (type === 'range') return 'slider';
      if (type === 'file') return 'file';
      return 'textbox';
    }
    if (tag === 'button') return 'button';
    if (tag === 'select') return 'combobox';
    if (tag === 'textarea') return 'textbox';
    if (tag === 'summary') return 'disclosure';
    if (tag === 'label') return 'label';
    if (el.isContentEditable) return 'textbox';
    return 'generic';
  };
  const nameOf = (el) => {
    const aria = el.getAttribute('aria-label') || el.getAttribute('alt') || el.getAttribute('title') || el.getAttribute('placeholder');
    if (aria) return aria;
    const labelled = el.getAttribute('aria-labelledby');
    if (labelled) {
      const by = labelled.split(/\s+/).map((id) => document.getElementById(id)).filter(Boolean).map((n) => n.innerText).join(' ');
      if (by) return by;
    }
    if (el.labels && el.labels.length) return el.labels[0].innerText;
    if (el.tagName === 'INPUT' && (el.type === 'button' || el.type === 'submit' || el.type === 'reset')) return el.value;
    return el.innerText || el.textContent || '';
  };
  const elements = [];
  let seen = 0, truncatedElements = false;
  for (const el of document.querySelectorAll(ACTION)) {
    if (el.closest('[aria-hidden="true"]') || el.closest('[inert]')) continue;
    const role = roleOf(el);
    if (role === 'hidden' || role === 'presentation' || role === 'none') continue;
    if (!visible(el)) continue;
    if (elements.length >= MAX_ELEMENTS) { truncatedElements = true; break; }
    const ref = 'e' + (++seen);
    refs.set(ref, el);
    const item = { ref, role, name: cut(nameOf(el), NAME_LIMIT) };
    const tag = el.tagName.toLowerCase();
    const type = el.getAttribute('type');
    if (tag === 'a' && el.hasAttribute('href')) item.href = el.getAttribute('href');
    if (tag === 'input' || tag === 'textarea') {
      if (el.value && type !== 'checkbox' && type !== 'radio') item.value = cut(el.value, TEXT_LIMIT);
      if (type === 'checkbox' || type === 'radio') item.checked = el.checked;
      if (el.disabled) item.disabled = true;
      if (type) item.attrs = 'type=' + type;
    } else if (tag === 'select') {
      const opt = el.options[el.selectedIndex];
      item.value = opt ? cut(opt.text, TEXT_LIMIT) : '';
      if (el.disabled) item.disabled = true;
    } else if (el.isContentEditable) {
      item.value = cut(el.innerText, TEXT_LIMIT);
    } else if (tag === 'button' && el.disabled) {
      item.disabled = true;
    }
    const extra = [];
    for (const a of ['aria-expanded', 'aria-checked', 'aria-selected', 'aria-disabled', 'aria-current', 'aria-haspopup', 'data-testid', 'id', 'name']) {
      const v = el.getAttribute(a);
      if (v) extra.push(a + '=' + v);
    }
    if (extra.length) item.attrs = cut((item.attrs ? item.attrs + ' ' : '') + extra.join(' '), ATTR_LIMIT);
    elements.push(item);
  }
  const text = [];
  let truncatedText = false;
  for (const el of document.querySelectorAll(TEXT)) {
    if (el.closest('[aria-hidden="true"]') || el.closest('[hidden]') || el.closest('nav') || el.closest('select')) continue;
    if (el.parentElement && el.parentElement.closest(TEXT)) continue;
    if (!visible(el)) continue;
    const body = cut(el.innerText, TEXT_LIMIT);
    if (!body) continue;
    if (text.length >= MAX_TEXT_NODES) { truncatedText = true; break; }
    text.push({ tag: el.tagName.toLowerCase(), text: body });
  }
  return {
    url: location.href,
    title: document.title,
    viewport: { width: innerWidth, height: innerHeight, scrollY: Math.round(scrollY), scrollHeight: document.documentElement.scrollHeight },
    elements,
    text,
    truncated: truncatedElements || truncatedText,
  };
})()"#;

/// Scroll a snapshot ref into view and report its centre in viewport CSS
/// pixels (the coordinate space `Input.dispatchMouseEvent` takes).
pub const RESOLVE_SCRIPT: &str = r#"(ref) => {
  const el = window.__codesmithRefs && window.__codesmithRefs.get(ref);
  if (!el || !el.isConnected) return { error: 'ref_not_found' };
  el.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
  const r = el.getBoundingClientRect();
  return { x: r.left + r.width / 2, y: r.top + r.height / 2 };
}"#;

/// Focus a snapshot ref, optionally selecting its current content so typed
/// text replaces it.
pub const FOCUS_SCRIPT: &str = r#"(ref, selectAll) => {
  const el = window.__codesmithRefs && window.__codesmithRefs.get(ref);
  if (!el || !el.isConnected) return { error: 'ref_not_found' };
  el.focus();
  if (selectAll) {
    if (typeof el.select === 'function') el.select();
    else if (el.isContentEditable) {
      const range = document.createRange();
      range.selectNodeContents(el);
      const selection = window.getSelection();
      selection.removeAllRanges();
      selection.addRange(range);
    }
  }
  return { ok: true };
}"#;

/// Whether the focused element accepts typed text (`type` without a ref).
pub const EDITABLE_SCRIPT: &str = "(() => { const a = document.activeElement; return !!(a && (a.isContentEditable || /^(INPUT|TEXTAREA)$/.test(a.tagName))); })()";

/// URL, title and readiness of the current document.
pub const STATE_SCRIPT: &str =
    "({ url: location.href, title: document.title, ready: document.readyState })";

/// One interactive element of a snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Element {
    pub reference: String,
    pub role: String,
    pub name: String,
    pub href: Option<String>,
    pub value: Option<String>,
    pub checked: Option<bool>,
    pub disabled: bool,
    pub attrs: Option<String>,
}

/// One text node of a snapshot's outline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextNode {
    pub tag: String,
    pub text: String,
}

/// The captured snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub url: String,
    pub title: String,
    pub viewport: (u64, u64, i64, u64),
    pub elements: Vec<Element>,
    pub text: Vec<TextNode>,
    pub truncated: bool,
}

impl Snapshot {
    /// Parse the JSON `SNAPSHOT_SCRIPT` returned.
    pub fn from_value(value: &Value) -> Result<Self, String> {
        let elements = value
            .get("elements")
            .and_then(Value::as_array)
            .ok_or("snapshot without elements")?
            .iter()
            .map(|item| {
                Ok(Element {
                    reference: string(item, "ref"),
                    role: string(item, "role"),
                    name: string(item, "name"),
                    href: item.get("href").and_then(Value::as_str).map(str::to_string),
                    value: item
                        .get("value")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    checked: item.get("checked").and_then(Value::as_bool),
                    disabled: item
                        .get("disabled")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    attrs: item
                        .get("attrs")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                })
            })
            .collect::<Result<Vec<_>, &str>>()?;
        let text = value
            .get("text")
            .and_then(Value::as_array)
            .map(|nodes| {
                nodes
                    .iter()
                    .map(|node| TextNode {
                        tag: string(node, "tag"),
                        text: string(node, "text"),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let viewport = &value["viewport"];
        Ok(Self {
            url: string(value, "url"),
            title: string(value, "title"),
            viewport: (
                number(viewport, "width"),
                number(viewport, "height"),
                number(viewport, "scrollY") as i64,
                number(viewport, "scrollHeight"),
            ),
            elements,
            text,
            truncated: value
                .get("truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
    }

    /// Render as the compact text the model reads.
    pub fn render(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::new();
        let title = if self.title.trim().is_empty() {
            "(untitled)"
        } else {
            self.title.trim()
        };
        let _ = writeln!(out, "# {title}");
        let _ = writeln!(out, "URL: {}", self.url);
        let _ = writeln!(
            out,
            "Viewport: {}x{}, scrollY {} of {}",
            self.viewport.0, self.viewport.1, self.viewport.2, self.viewport.3
        );
        // Ahead of the lists, so the overall cap below can never cut it off.
        if self.truncated {
            out.push_str(&format!(
                "(snapshot truncated at {MAX_ELEMENTS} interactive elements / {MAX_TEXT_NODES} text nodes; scroll or use evaluate for the rest)\n"
            ));
        }
        out.push_str("\n## Interactive elements\n");
        if self.elements.is_empty() {
            out.push_str("(none visible)\n");
        }
        for element in &self.elements {
            let mut line = format!(
                "[{}] {} \"{}\"",
                element.reference, element.role, element.name
            );
            if let Some(href) = &element.href {
                let _ = write!(line, " href={href}");
            }
            if let Some(value) = &element.value {
                let _ = write!(line, " value=\"{value}\"");
            }
            if element.checked == Some(true) {
                line.push_str(" checked");
            }
            if element.disabled {
                line.push_str(" disabled");
            }
            if let Some(attrs) = &element.attrs {
                let _ = write!(line, " {attrs}");
            }
            out.push_str(&line);
            out.push('\n');
        }
        out.push_str("\n## Page text\n");
        if self.text.is_empty() {
            out.push_str("(none)\n");
        }
        for node in &self.text {
            let _ = writeln!(out, "{}: {}", node.tag, node.text);
        }
        out.push_str(
            "\nRefs (e1…) address elements for click/type/press/hover. Every snapshot reassigns them; a navigation voids them.\n",
        );
        // The cap counts characters: cut at the 20 000th one, and only when
        // there are that many. (A byte count against a char index once cut
        // a CJK page mid-character and panicked.)
        if let Some(cut) = out.char_indices().nth(RENDER_LIMIT).map(|(i, _)| i) {
            out.truncate(cut);
            out.push_str("… (snapshot cut at 20 000 chars; use evaluate for the rest)\n");
        }
        out
    }
}

fn string(value: &Value, field: &str) -> String {
    value
        .get(field)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn number(value: &Value, field: &str) -> u64 {
    value
        .get(field)
        .and_then(Value::as_f64)
        .map(|n| n.max(0.0) as u64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn render_lists_elements_with_refs_and_the_text_outline() {
        let captured = json!({
            "url": "https://example.com/page",
            "title": "Example",
            "viewport": { "width": 1280, "height": 800, "scrollY": 0, "scrollHeight": 1600 },
            "elements": [
                { "ref": "e1", "role": "link", "name": "Sign in", "href": "/login" },
                { "ref": "e2", "role": "textbox", "name": "Email", "value": "a@b.c", "attrs": "type=email" },
                { "ref": "e3", "role": "checkbox", "name": "Remember me", "checked": true },
                { "ref": "e4", "role": "button", "name": "Submit", "disabled": true }
            ],
            "text": [ { "tag": "h1", "text": "Welcome" }, { "tag": "p", "text": "Hello there" } ],
            "truncated": false
        });
        let snapshot = Snapshot::from_value(&captured).expect("parse");
        let text = snapshot.render();
        assert!(
            text.starts_with("# Example\nURL: https://example.com/page\n"),
            "{text}"
        );
        assert!(
            text.contains("[e1] link \"Sign in\" href=/login\n"),
            "{text}"
        );
        assert!(
            text.contains("[e2] textbox \"Email\" value=\"a@b.c\" type=email\n"),
            "{text}"
        );
        assert!(
            text.contains("[e3] checkbox \"Remember me\" checked\n"),
            "{text}"
        );
        assert!(text.contains("[e4] button \"Submit\" disabled\n"), "{text}");
        assert!(text.contains("h1: Welcome\np: Hello there\n"), "{text}");
        assert!(!text.contains("snapshot truncated"), "{text}");
    }

    #[test]
    fn render_is_capped_and_names_the_truncation() {
        let mut elements = Vec::new();
        for i in 0..400 {
            elements
                .push(json!({ "ref": format!("e{i}"), "role": "link", "name": "x".repeat(100) }));
        }
        let captured = json!({ "url": "https://e/", "title": "t", "elements": elements, "text": [], "truncated": true });
        let snapshot = Snapshot::from_value(&captured).expect("parse");
        let text = snapshot.render();
        assert!(text.contains("snapshot truncated at 200"), "{text}");
        assert!(text.len() < 21_500, "{}", text.len());
        assert!(
            text.contains("snapshot cut at 20 000 chars"),
            "{}",
            text.len()
        );
    }

    /// Regression: the cap compared `len()` (bytes) but indexed
    /// `char_indices` (chars), so a CJK page past 20 000 bytes with fewer
    /// characters cut at byte 20 000 — mid-character — and `truncate`
    /// panicked. The cap counts characters now: under it, nothing is cut.
    #[test]
    fn render_cuts_multibyte_text_on_a_char_boundary() {
        // ~21 100 bytes, ~7 100 characters: past the byte count, under the cap.
        let captured = json!({
            "url": "https://e/", "title": "t",
            "elements": [],
            "text": [{ "tag": "pp", "text": "汉".repeat(7_000) }],
            "truncated": false
        });
        let text = Snapshot::from_value(&captured).expect("parse").render();
        let tail: String = text.chars().rev().take(40).collect();
        assert!(
            !text.contains("snapshot cut"),
            "a {}-char snapshot is under the 20 000-char cap; tail (reversed): {tail}",
            text.chars().count()
        );
        assert!(
            text.ends_with("a navigation voids them.\n"),
            "tail (reversed): {tail}"
        );
        // 75 000 bytes, 25 000 characters: cut at the 20 000th character.
        let captured = json!({
            "url": "https://e/", "title": "t",
            "elements": [],
            "text": [{ "tag": "p", "text": "汉".repeat(25_000) }],
            "truncated": false
        });
        let text = Snapshot::from_value(&captured).expect("parse").render();
        let tail: String = text.chars().rev().take(40).collect();
        assert!(
            text.ends_with("use evaluate for the rest)\n"),
            "tail (reversed): {tail}"
        );
        assert!(text.chars().count() < 20_100, "{}", text.chars().count());
    }

    #[test]
    fn snapshot_without_elements_is_an_error() {
        assert!(Snapshot::from_value(&json!({ "url": "x" })).is_err());
    }
}
