//! What may leave memory. Typed text is reduced to its length, and windows on
//! the denylist lose their names and images.
use serde_json::{Map, Value, json};

use crate::desktop::Rect;

const MAX_TEXT: usize = 200;
const PHRASE_TAIL: usize = 32;

pub(crate) fn denies(denylist: &[String], app: &str, title: &str) -> bool {
    let (app, title) = (app.to_lowercase(), title.to_lowercase());
    denylist
        .iter()
        .any(|entry| app.contains(entry) || title.contains(entry))
}

/// Check the windows themselves. A capture of a whole ultrawide display shows
/// more applications than the active one.
#[cfg(windows)]
pub(super) fn visible_denied(denylist: &[String], area: Rect) -> bool {
    crate::models::motor::visible_windows(area)
        .iter()
        .any(|(title, app)| denies(denylist, app, title))
}

/// Other platforms only report the active window, which the caller has checked.
#[cfg(not(windows))]
pub(super) fn visible_denied(_: &[String], _: Rect) -> bool {
    false
}

#[cfg(windows)]
pub(super) fn foreground_denied(denylist: &[String]) -> bool {
    crate::models::motor::foreground_window()
        .is_some_and(|(title, app)| denies(denylist, &app, &title))
}

#[cfg(not(windows))]
pub(super) fn foreground_denied(_: &[String]) -> bool {
    false
}

fn length(value: &Value) -> Value {
    let count = match value {
        Value::String(text) => text.chars().count(),
        // A model can send a PIN as a number.
        other => other.to_string().chars().count(),
    };
    json!({"char_len": count})
}

fn text(value: &str) -> Value {
    if crate::config::looks_secret(value) {
        return length(&json!(value));
    }
    json!(value.chars().take(MAX_TEXT).collect::<String>())
}

fn address(value: &str) -> Value {
    match url::Url::parse(value) {
        // A query or fragment can carry a token.
        Ok(url) if url.host_str().is_some() => text(&format!(
            "{}://{}{}",
            url.scheme(),
            url.host_str().unwrap_or_default(),
            url.path()
        )),
        _ => length(&json!(value)),
    }
}

/// Named keys and accelerators only. A run of printable keys is typed text.
pub(crate) fn chord(keys: &[String]) -> Value {
    match crate::control::shortcut(keys) {
        Some(name) => json!(name),
        None => json!({"keys": keys.len()}),
    }
}

/// Keep the structure, coordinates and spoken labels of a tool call. Every
/// other string becomes a length, and undeclared fields become a count.
pub(crate) fn args(value: &Value) -> Value {
    fields(value, 0)
}

fn fields(value: &Value, depth: usize) -> Value {
    let object = match value {
        Value::Object(object) => object,
        Value::Array(items) if depth < 6 => {
            return items
                .iter()
                .take(16)
                .map(|item| fields(item, depth + 1))
                .collect();
        }
        Value::Null | Value::Bool(_) => return value.clone(),
        other => return length(other),
    };
    if depth >= 6 {
        return json!({"fields": object.len()});
    }
    let intent = object
        .get("intent")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let mut out = Map::new();
    let mut extra = 0;
    for (key, value) in object {
        let kept = match (key.as_str(), value) {
            (
                "x" | "y" | "width" | "height" | "count" | "delta" | "radius_px" | "ms",
                Value::Number(_),
            )
            | ("finish_on_success", Value::Bool(_)) => value.clone(),
            ("target", Value::String(target)) if !intent.is_empty() => match intent.as_str() {
                "open_url" => address(target),
                "launch_app" | "focus_window" | "click" => text(target),
                _ => length(value),
            },
            ("query" | "target" | "from" | "to" | "intent" | "button", Value::String(label)) => {
                text(label)
            }
            ("chord", Value::Array(keys)) => {
                let keys: Vec<_> = keys
                    .iter()
                    .map(|key| key.as_str().unwrap_or_default().to_owned())
                    .collect();
                chord(&keys)
            }
            (
                "target" | "point" | "bounds" | "from" | "to" | "center" | "at" | "steps"
                | "shapes" | "circle" | "box" | "arrow" | "label" | "move" | "click" | "scroll"
                | "type_text" | "press_key" | "wait",
                Value::Object(_) | Value::Array(_) | Value::Null,
            ) => fields(value, depth + 1),
            (
                "text" | "label" | "expected_effect" | "x" | "y" | "width" | "height" | "count"
                | "delta" | "radius_px" | "ms" | "target" | "point" | "bounds" | "from" | "to"
                | "center" | "at" | "query" | "chord" | "button" | "intent" | "steps" | "shapes",
                _,
            ) => length(value),
            _ => {
                extra += 1;
                continue;
            }
        };
        out.insert(key.clone(), kept);
    }
    if extra > 0 {
        out.insert("extra_fields".into(), json!(extra));
    }
    Value::Object(out)
}

/// Find an explicit bookmark in recent speech and forget what was heard.
pub(super) fn bookmark(heard: &mut String) -> Option<&'static str> {
    let words = heard
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let padded = format!(" {words} ");
    let found = ["flag that", "bookmark that", "flag this", "bookmark this"]
        .into_iter()
        .find(|phrase| padded.contains(&format!(" {phrase} ")));
    if found.is_some() {
        heard.clear();
    } else {
        // Keep the spacing. It decides whether the next packet starts a word.
        let skip = heard.chars().count().saturating_sub(PHRASE_TAIL);
        *heard = heard.chars().skip(skip).collect();
    }
    found
}
