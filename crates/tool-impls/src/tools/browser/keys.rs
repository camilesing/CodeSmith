//! Key specs (`Enter`, `ArrowDown`, `cmd+a`, `ctrl+shift+Tab`) to DevTools
//! `Input.dispatchKeyEvent` parameters, after Puppeteer's keyboard: a
//! `keyDown` carrying `text` when the key produces one, `rawKeyDown`
//! otherwise, then `keyUp`. Modifiers: alt/option, ctrl/control,
//! meta/cmd/command/super, shift.

use serde_json::{Value, json};

const ALT: u32 = 1;
const CTRL: u32 = 2;
const META: u32 = 4;
const SHIFT: u32 = 8;

/// One DevTools key event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyEvent {
    pub kind: &'static str,
    pub key: String,
    pub code: String,
    pub vk: u32,
    pub modifiers: u32,
    pub text: Option<String>,
}

impl KeyEvent {
    /// The `Input.dispatchKeyEvent` parameters.
    pub fn to_params(&self) -> Value {
        let mut params = json!({
            "type": self.kind,
            "key": self.key,
            "code": self.code,
            "windowsVirtualKeyCode": self.vk,
            "nativeVirtualKeyCode": self.vk,
            "modifiers": self.modifiers,
        });
        if let Some(text) = &self.text {
            params["text"] = json!(text);
            params["unmodifiedText"] = json!(text);
        }
        params
    }
}

/// The down/up pair for a key spec.
pub fn key_sequence(spec: &str) -> Result<Vec<KeyEvent>, String> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Err("empty key".into());
    }
    let mut parts: Vec<&str> = spec.split('+').map(str::trim).collect();
    let mut key_part = parts.pop().unwrap_or_default().to_string();
    if key_part.is_empty() && spec.ends_with('+') {
        key_part = "+".to_string();
    }
    // The split's empty parts ahead of the key (`cmd++`, a bare `+`) are
    // not modifiers.
    parts.retain(|part| !part.is_empty());
    let mut modifiers = 0u32;
    for modifier in parts {
        modifiers |= match modifier.to_ascii_lowercase().as_str() {
            "alt" | "option" => ALT,
            "ctrl" | "control" => CTRL,
            "meta" | "cmd" | "command" | "super" => META,
            "shift" => SHIFT,
            other => return Err(format!("unknown modifier {other:?} in key {spec:?}")),
        };
    }
    let (key, code, vk, produced) = describe_key(&key_part)?;
    let text = match produced {
        Some(base) if modifiers & (CTRL | META) == 0 => Some(if modifiers & SHIFT != 0 {
            base.to_uppercase()
        } else {
            base
        }),
        _ => None,
    };
    let key = if modifiers & SHIFT != 0 && key.len() == 1 {
        key.to_uppercase()
    } else {
        key
    };
    Ok(vec![
        KeyEvent {
            kind: if text.is_some() {
                "keyDown"
            } else {
                "rawKeyDown"
            },
            key: key.clone(),
            code: code.clone(),
            vk,
            modifiers,
            text,
        },
        KeyEvent {
            kind: "keyUp",
            key,
            code,
            vk,
            modifiers,
            text: None,
        },
    ])
}

/// `(key, code, virtual key, text the bare key produces)`.
fn describe_key(name: &str) -> Result<(String, String, u32, Option<String>), String> {
    let lower = name.to_ascii_lowercase();
    Ok(match lower.as_str() {
        "enter" | "return" => ("Enter".into(), "Enter".into(), 13, Some("\r".into())),
        "tab" => ("Tab".into(), "Tab".into(), 9, None),
        "escape" | "esc" => ("Escape".into(), "Escape".into(), 27, None),
        "backspace" => ("Backspace".into(), "Backspace".into(), 8, None),
        "delete" | "del" => ("Delete".into(), "Delete".into(), 46, None),
        "insert" => ("Insert".into(), "Insert".into(), 45, None),
        "home" => ("Home".into(), "Home".into(), 36, None),
        "end" => ("End".into(), "End".into(), 35, None),
        "pageup" => ("PageUp".into(), "PageUp".into(), 33, None),
        "pagedown" => ("PageDown".into(), "PageDown".into(), 34, None),
        "arrowup" | "up" => ("ArrowUp".into(), "ArrowUp".into(), 38, None),
        "arrowdown" | "down" => ("ArrowDown".into(), "ArrowDown".into(), 40, None),
        "arrowleft" | "left" => ("ArrowLeft".into(), "ArrowLeft".into(), 37, None),
        "arrowright" | "right" => ("ArrowRight".into(), "ArrowRight".into(), 39, None),
        "space" => (" ".into(), "Space".into(), 32, Some(" ".into())),
        "shift" => ("Shift".into(), "ShiftLeft".into(), 16, None),
        "control" | "ctrl" => ("Control".into(), "ControlLeft".into(), 17, None),
        "alt" | "option" => ("Alt".into(), "AltLeft".into(), 18, None),
        "meta" | "cmd" | "command" => ("Meta".into(), "MetaLeft".into(), 91, None),
        other if other.len() == 1 => {
            let ch = other.chars().next().expect("one char");
            let (code, vk) = if ch.is_ascii_alphabetic() {
                (
                    format!("Key{}", ch.to_ascii_uppercase()),
                    ch.to_ascii_uppercase() as u32,
                )
            } else if ch.is_ascii_digit() {
                (format!("Digit{ch}"), ch as u32)
            } else {
                (punctuation_code(ch).to_string(), ch as u32)
            };
            (ch.to_string(), code, vk, Some(ch.to_string()))
        }
        other if function_key(other).is_some() => {
            let number = function_key(other).expect("checked");
            (
                format!("F{number}"),
                format!("F{number}"),
                111 + number,
                None,
            )
        }
        other => return Err(format!("unknown key {other:?}")),
    })
}

fn function_key(lower: &str) -> Option<u32> {
    let digits = lower.strip_prefix('f')?;
    let number = digits.parse::<u32>().ok()?;
    (1..=24).contains(&number).then_some(number)
}

fn punctuation_code(ch: char) -> &'static str {
    match ch {
        '-' => "Minus",
        '=' => "Equal",
        '[' => "BracketLeft",
        ']' => "BracketRight",
        '\\' => "Backslash",
        ';' => "Semicolon",
        '\'' => "Quote",
        ',' => "Comma",
        '.' => "Period",
        '/' => "Slash",
        '`' => "Backquote",
        '+' => "NumpadAdd",
        _ => "Unidentified",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enter_produces_text_and_tab_does_not() {
        let enter = key_sequence("Enter").expect("enter");
        assert_eq!(enter[0].kind, "keyDown");
        assert_eq!(enter[0].text.as_deref(), Some("\r"));
        assert_eq!(enter[0].vk, 13);
        assert_eq!(enter[1].kind, "keyUp");
        let tab = key_sequence("Tab").expect("tab");
        assert_eq!(tab[0].kind, "rawKeyDown");
        assert_eq!(tab[0].text, None);
    }

    #[test]
    fn combos_carry_the_modifier_mask_and_no_text_under_meta() {
        let combo = key_sequence("cmd+a").expect("combo");
        assert_eq!(combo[0].modifiers, META);
        assert_eq!(combo[0].code, "KeyA");
        assert_eq!(combo[0].kind, "rawKeyDown");
        assert_eq!(combo[0].text, None);
        let shifted = key_sequence("shift+Tab").expect("shift tab");
        assert_eq!(shifted[0].modifiers, SHIFT);
        let ctrl_shift = key_sequence("Control+Shift+Tab").expect("triple");
        assert_eq!(ctrl_shift[0].modifiers, CTRL | SHIFT);
        let letter = key_sequence("a").expect("letter");
        assert_eq!(letter[0].text.as_deref(), Some("a"));
        let upper = key_sequence("shift+a").expect("upper");
        assert_eq!(upper[0].key, "A");
        assert_eq!(upper[0].text.as_deref(), Some("A"));
    }

    /// A bare `+` (and `cmd++`) names the plus key: the split's empty parts
    /// are not modifiers. They used to be read as one and refused as unknown.
    #[test]
    fn plus_is_a_key_not_an_empty_modifier() {
        let plus = key_sequence("+").expect("bare plus");
        assert_eq!(plus[0].code, "NumpadAdd");
        assert_eq!(plus[0].text.as_deref(), Some("+"));
        assert_eq!(plus[0].modifiers, 0);
        let combo = key_sequence("cmd++").expect("cmd and plus");
        assert_eq!(combo[0].modifiers, META);
        assert_eq!(combo[0].code, "NumpadAdd");
        assert_eq!(combo[0].text, None);
        assert_eq!(combo[0].kind, "rawKeyDown");
    }

    #[test]
    fn unknown_keys_and_modifiers_are_errors() {
        assert!(key_sequence("hyper+a").is_err());
        assert!(key_sequence("NoSuchKey").is_err());
        assert!(key_sequence("").is_err());
        assert!(key_sequence("F5").is_ok());
    }
}
