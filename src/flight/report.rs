//! Explain each recorded action in one line and count the ways of failing.
use std::collections::{BTreeMap, HashMap};

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::*;

/// Applications rarely repaint in less time than this after a click.
const SETTLE_MS: f64 = 250.;
/// Smaller text cannot be read reliably from the uploaded image.
const LEGIBLE_PX: f64 = 8.;
const AIM_PX: i64 = 2;
const TAKEOVERS: [&str; 5] = [
    "mouse_deadband",
    "key_interrupt",
    "mouse_button",
    "mouse_wheel",
    "escape",
];

pub(super) struct Events {
    events: Vec<Value>,
    /// Snapshots are large, and only a fixture needs them.
    scans: HashMap<u64, String>,
}

impl Events {
    pub fn parse(text: &str) -> Self {
        let mut events = Vec::new();
        let mut scans = HashMap::new();
        for line in text.lines() {
            // The writer puts the identity first.
            let identity = line.get(..160).unwrap_or(line);
            if identity.contains(r#""kind":"uia_scan""#) {
                let id = line
                    .strip_prefix(r#"{"id":"#)
                    .and_then(|rest| rest.split(',').next())
                    .and_then(|id| id.parse().ok());
                if let Some(id) = id {
                    scans.insert(id, line.to_owned());
                }
            } else if let Ok(event) = serde_json::from_str(line) {
                // A followed file can end in the middle of a record.
                events.push(event);
            }
        }
        Self { events, scans }
    }

    fn kind<'a>(&'a self, kind: &'a str) -> impl Iterator<Item = &'a Value> {
        self.events
            .iter()
            .filter(move |event| event["kind"] == kind)
    }

    /// The query and the snapshot of a scan, a resolution or an action.
    pub fn scan(&self, id: u64) -> Result<(String, Value), String> {
        let resolution = |event: &&Value| {
            event["id"] == id
                || self
                    .kind("action")
                    .any(|a| a["id"] == id && a["attempt_id"] == event["attempt_id"])
        };
        let id = if self.scans.contains_key(&id) {
            id
        } else {
            self.kind("uia_resolve")
                .find(resolution)
                .and_then(|event| event["scan_event"].as_u64())
                .ok_or_else(|| format!("Event {id} has no UI Automation scan"))?
        };
        let line = self
            .scans
            .get(&id)
            .ok_or_else(|| format!("Scan {id} was not recorded"))?;
        let mut event: Value = serde_json::from_str(line).map_err(|e| e.to_string())?;
        if event["scan"].is_null() {
            return Err(format!("Scan {id} was omitted ({})", event["omitted"]));
        }
        let query = event["query"].as_str().unwrap_or_default().to_owned();
        Ok((query, event["scan"].take()))
    }
}

#[derive(Default)]
struct Case<'a> {
    action: Option<&'a Value>,
    resolve: Option<&'a Value>,
    rerank: Option<&'a Value>,
    probe: Option<&'a Value>,
    crops: Option<&'a Value>,
    pauses: Vec<&'a Value>,
    flagged: bool,
    /// Uploaded pixels per desktop pixel when the Brain decided.
    scale: Option<f64>,
}

static NULL: Value = Value::Null;

fn rows(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn label(action: &Value) -> String {
    let kind = action["type"].as_str().unwrap_or("?");
    let target = |value: &Value| {
        if let Some(query) = value["query"].as_str() {
            return format!("\"{query}\"");
        }
        let point = &value["point"];
        match (point["x"].as_f64(), point["y"].as_f64()) {
            (Some(x), Some(y)) => format!("({x:.3}, {y:.3})"),
            _ => String::new(),
        }
    };
    match kind {
        "drag" => format!(
            "drag {} to {}",
            target(&action["from"]),
            target(&action["to"])
        ),
        "key" => match action["chord"].as_str() {
            Some(chord) => format!("key {chord}"),
            None => "key (typed)".into(),
        },
        "text" => format!("text ({} chars)", action["char_len"]),
        "semantic_action" => format!(
            "{} {}",
            action["intent"].as_str().unwrap_or("action"),
            action["target"].as_str().unwrap_or("(hidden)")
        ),
        _ => format!("{kind} {}", target(&action["target"]))
            .trim()
            .into(),
    }
}

impl<'a> Case<'a> {
    fn resolve(&self) -> &'a Value {
        self.resolve.unwrap_or(&NULL)
    }

    /// Windows that could have contained the target.
    fn windows(&self) -> Vec<&'a Value> {
        let resolve = self.resolve();
        let hint = &resolve["app_hint"]["windows"];
        rows(&resolve["windows"])
            .iter()
            .enumerate()
            .filter(|(index, _)| hint.is_null() || rows(hint).iter().any(|i| *i == *index))
            .map(|(_, window)| window)
            .collect()
    }

    fn missing(&self, error: &str) -> (&'static str, String) {
        let resolve = self.resolve();
        if let Some(control) = rows(&resolve["filtered_matches"]).first() {
            let mut note = format!(
                "{} was {}",
                control["name"],
                control["reason"].as_str().unwrap_or("dropped")
            );
            if let Some(app) = control["covered_by"].as_str() {
                note.push_str(&format!(" by {app}"));
            }
            return ("filtered_out", note);
        }
        let candidates = rows(&resolve["candidates"]);
        if error == "ambiguous" || resolve["outcome"] == "ambiguous" {
            let names: Vec<_> = candidates
                .iter()
                .take(3)
                .map(|c| format!("{} {}", c["name"], c["score"]["total"]))
                .collect();
            return ("ambiguous", names.join(", "));
        }
        let name = |window: &Value| window["app_name"].as_str().unwrap_or("?").to_owned();
        let windows = self.windows();
        if let Some(window) = windows
            .iter()
            .find(|w| w["elevated"] == true && w["controls_admitted"] == 0)
        {
            return (
                "elevated",
                format!("{} runs as administrator", name(window)),
            );
        }
        let state = |window: &Value| {
            ["not_started", "hit_deadline", "hit_cap"]
                .into_iter()
                .find(|key| window[key] == true)
        };
        let incomplete: Vec<_> = windows
            .iter()
            .filter_map(|w| Some(format!("{} {}", name(w), state(w)?)))
            .collect();
        if !incomplete.is_empty() {
            return ("scan_incomplete", incomplete.join(", "));
        }
        if let (Some(best), Some(scale)) = (candidates.first(), self.scale)
            && let Some(height) = best["bounds"]["height"].as_f64()
            && height * scale < LEGIBLE_PX
        {
            let note = format!(
                "{} is {:.0} px high in the image",
                best["name"],
                height * scale
            );
            return ("image_illegible", note);
        }
        let note = candidates.first().map_or_else(
            || "nothing similar".into(),
            |best| format!("best was {} {}", best["name"], best["score"]["total"]),
        );
        ("target_not_found", note)
    }

    fn classify(&self) -> (&'static str, String) {
        let input = |pause: &&&Value| pause["input"].as_str().unwrap_or_default().to_owned();
        if let Some(pause) = self
            .pauses
            .iter()
            .find(|pause| TAKEOVERS.contains(&input(pause).as_str()))
        {
            let mut note = input(&pause);
            if let Some(distance) = pause["distance_px"].as_f64() {
                note.push_str(&format!(" {distance:.0} px"));
            }
            return ("taken_over", note);
        }
        let action = self.action.unwrap_or(&NULL);
        let status = action["status"].as_str().unwrap_or("unfinished");
        let landed = matches!(status, "executed" | "verified" | "applied_unverified");
        let reviewed = self.pauses.iter().any(|p| p["input"] == "awaiting_review");
        if reviewed && !landed {
            return ("awaiting_review", status.into());
        }
        let error = action["error"].as_str().unwrap_or_default();
        if matches!(error, "target_not_found" | "ambiguous") {
            return self.missing(error);
        }
        if let Some(probe) = self.probe {
            let aim = (rows(&probe["requested"]), rows(&probe["cursor"]));
            if let ([x, y], [cx, cy]) = aim {
                let off = |a: &Value, b: &Value| {
                    (a.as_i64().unwrap_or_default() - b.as_i64().unwrap_or_default()).abs()
                };
                let (dx, dy) = (off(x, cx), off(y, cy));
                if dx.max(dy) > AIM_PX {
                    return ("missed_pixel", format!("pointer was {dx}, {dy} px away"));
                }
            }
            if probe["matches_uia_hwnd"] == false {
                return ("covered_at_click", format!("{} was on top", probe["app"]));
            }
            let window = rows(&self.resolve()["windows"])
                .iter()
                .find(|window| window["hwnd"] == probe["hwnd"]);
            if window.is_some_and(|window| window["elevated"] == true) {
                return (
                    "elevated",
                    format!("{} runs as administrator", probe["app"]),
                );
            }
        }
        if !landed {
            return match status {
                "planned" | "still_exported" => ("ok", status.into()),
                _ if error.is_empty() => ("other", status.into()),
                _ => ("other", error.into()),
            };
        }
        if self.flagged {
            return ("wrong_match", "flagged by voice".into());
        }
        match action["verdict"].as_str() {
            Some("confirmed") => return ("ok", String::new()),
            None if status == "executed" => return ("ok", "not verified".into()),
            _ => {}
        }
        let cause = action["unverified_cause"].as_str().unwrap_or("uncertain");
        if !matches!(cause, "verified_uncertain" | "uncertain") {
            return ("other", cause.into());
        }
        let comparison = &action["comparison"];
        if comparison["dirty_rect"].is_object() {
            return ("ok", "changed outside the target".into());
        }
        if self
            .probe
            .is_some_and(|probe| probe["target_was_foreground"] == false)
        {
            return ("activation_only", "the window was in the background".into());
        }
        let settle = action["ms_from_button_up_to_after_capture"].as_f64();
        if let Some(settle) = settle.filter(|ms| *ms < SETTLE_MS) {
            return (
                "verified_too_early",
                format!("compared after {settle:.0} ms"),
            );
        }
        if comparison["roi_result"] == "inconclusive" || comparison.is_null() {
            return ("other", "no comparison".into());
        }
        let height = self.resolve()["target_px_in_brain_image"]["height"].as_f64();
        if let Some(height) = height.filter(|px| *px < LEGIBLE_PX) {
            let note = format!("target is {height:.0} px high in the image");
            return ("image_illegible", note);
        }
        ("wrong_match", "no visible effect".into())
    }

    fn row(&self, id: u64) -> Value {
        let (class, note) = self.classify();
        let action = self.action.unwrap_or(&NULL);
        let resolve = self.resolve();
        let candidates = rows(&resolve["candidates"]);
        let total = |index: usize| candidates.get(index).map(|c| &c["score"]["total"]);
        let scans: Vec<_> = rows(&resolve["scans"])
            .iter()
            .filter_map(|scan| scan["elapsed_ms"].as_f64())
            .collect();
        let waterfall = &action["waterfall"];
        let start = waterfall["tool_rx_ms"].as_f64();
        let since = |key: &str| Some(round(waterfall[key].as_f64()? - start?));
        json!({
            "attempt_id": id,
            "event": resolve["scan_event"],
            "command_id": action["command_id"],
            "action": label(&action["action"]),
            "class": class,
            "note": note,
            "flagged": self.flagged,
            "status": action["status"],
            "verdict": action["verdict"],
            "resolved_by": action["resolved_by"],
            "score": total(0),
            "runner_up": total(1),
            "scan_ms": (!scans.is_empty()).then(|| round(scans.iter().sum())),
            "click_ms": since("down_ms"),
            "total_ms": start.and_then(|start| Some(round(action["finished_ms"].as_f64()? - start))),
            "waterfall": waterfall,
            "comparison": action["comparison"],
            "candidates": resolve["candidates"],
            "filtered_matches": resolve["filtered_matches"],
            "target_px_in_brain_image": resolve["target_px_in_brain_image"],
            "rerank": self.rerank,
            "click_probe": self.probe,
            "crops": self.crops,
        })
    }
}

pub(super) fn build(events: &Events, last: Option<usize>) -> Value {
    let scales: HashMap<_, _> = events
        .kind("wire_image")
        .filter_map(|e| Some((e["id"].as_u64()?, e["scale"].as_f64()?)))
        .collect();
    let calls: HashMap<_, _> = events
        .kind("tool_call")
        .filter_map(|e| Some((e["command_id"].as_str()?, e)))
        .collect();
    let flagged: Vec<_> = events
        .kind("flag")
        .filter_map(|e| e["attempt_id"].as_u64())
        .collect();
    let mut cases: BTreeMap<u64, (u64, Case<'_>)> = BTreeMap::new();
    let mut found: Vec<(u64, Value)> = Vec::new();
    for event in &events.events {
        let id = event["id"].as_u64().unwrap_or_default();
        let kind = event["kind"].as_str().unwrap_or_default();
        let command = event["command_id"].as_str();
        if matches!(kind, "tool_rejected" | "tool_refused") {
            // The call itself carries the name and arguments.
            let call = command.and_then(|id| calls.get(id)).copied();
            let call = call.unwrap_or(&NULL);
            let note = match kind {
                "tool_rejected" => format!(
                    "{} at {}",
                    event["code"].as_str().unwrap_or("?"),
                    event["stage"].as_str().unwrap_or("?")
                ),
                _ => event["reason"].as_str().unwrap_or("refused").into(),
            };
            let mut described = call["args"].clone();
            if !described.is_object() {
                described = json!({});
            }
            described["type"] = call["tool"].clone();
            found.push((
                id,
                json!({
                    "attempt_id": null, "event": null, "command_id": command,
                    "action": label(&described), "class": "call_rejected", "note": note,
                    "flagged": false, "args": call["args"],
                }),
            ));
            continue;
        }
        let Some(attempt) = event["attempt_id"].as_u64().filter(|_| kind != "flag") else {
            continue;
        };
        let (_, case) = cases.entry(attempt).or_insert_with(|| {
            let scale = command
                .and_then(|id| calls.get(id)?["wire_event"].as_u64())
                .and_then(|id| scales.get(&id).copied());
            let case = Case {
                flagged: flagged.contains(&attempt),
                scale,
                ..Default::default()
            };
            (id, case)
        });
        match kind {
            "action" => case.action = Some(event),
            "uia_resolve" => case.resolve = Some(event),
            "rerank" => case.rerank = Some(event),
            "click_probe" => case.probe = Some(event),
            "crops" => case.crops = Some(event),
            "pause" => case.pauses.push(event),
            _ => {}
        }
    }
    found.extend(
        cases
            .iter()
            .map(|(attempt, (first, case))| (*first, case.row(*attempt))),
    );
    found.sort_by_key(|(id, _)| *id);
    let skip = last.map_or(0, |last| found.len().saturating_sub(last));
    let actions: Vec<_> = found.into_iter().skip(skip).map(|(_, row)| row).collect();
    let mut classes: BTreeMap<String, usize> = BTreeMap::new();
    for row in &actions {
        *classes
            .entry(row["class"].as_str().unwrap_or("other").into())
            .or_default() += 1;
    }
    let count = |kind| events.kind(kind).count();
    let sum = |key: &str| {
        events
            .kind("gap")
            .filter_map(|e| e[key].as_u64())
            .sum::<u64>()
    };
    json!({
        "session": events.events.first().filter(|e| e["kind"] == "session"),
        "actions": actions,
        "classes": classes,
        "images_sent": count("wire_image"),
        "images_unchanged": count("frame_skipped"),
        "dropped_events": sum("dropped_events"),
        "dropped_images": sum("dropped_images"),
    })
}

fn cell(text: &str, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    let fits = text.width() <= width;
    for ch in text.chars().map(|c| if c.is_control() { ' ' } else { c }) {
        let next = ch.width().unwrap_or(0);
        if used + next > if fits { width } else { width - 1 } {
            break;
        }
        out.push(ch);
        used += next;
    }
    if !fits {
        out.push('~');
        used += 1;
    }
    out.push_str(&" ".repeat(width - used));
    out
}

fn number(value: &Value) -> String {
    value.as_f64().map_or("-".into(), |v| format!("{v:.0}"))
}

const COLUMNS: [(&str, usize); 8] = [
    ("event", 6),
    ("action", 34),
    ("class", 18),
    ("by", 6),
    ("score", 7),
    ("scan", 5),
    ("click", 6),
    ("total", 6),
];

pub(super) fn render(report: &Value) -> String {
    let session = &report["session"];
    let mut out = format!(
        "{}  {}  {}  {}\n\n",
        session["session_id"].as_str().unwrap_or("?"),
        session["started_at_utc"].as_str().unwrap_or("?"),
        session["git_sha"]
            .as_str()
            .map_or("?", |sha| sha.get(..9).unwrap_or(sha)),
        session["os_build"].as_str().unwrap_or("?"),
    );
    let actions = rows(&report["actions"]);
    if actions.is_empty() {
        out.push_str("No actions recorded yet.\n");
    } else {
        for (name, width) in COLUMNS {
            out.push_str(&cell(name, width));
            out.push(' ');
        }
        out.push_str("note\n");
    }
    for row in actions {
        let score = match (row["score"].as_i64(), row["runner_up"].as_i64()) {
            (Some(best), Some(next)) => format!("{best}/{next}"),
            (Some(best), None) => best.to_string(),
            _ => "-".into(),
        };
        let class = row["class"].as_str().unwrap_or("other");
        let class = if row["flagged"] == true {
            format!("{class} *")
        } else {
            class.into()
        };
        let cells = [
            number(&row["event"]),
            row["action"].as_str().unwrap_or("?").into(),
            class,
            row["resolved_by"].as_str().unwrap_or("-").into(),
            score,
            number(&row["scan_ms"]),
            number(&row["click_ms"]),
            number(&row["total_ms"]),
        ];
        for (text, (_, width)) in cells.iter().zip(COLUMNS) {
            out.push_str(&cell(text, width));
            out.push(' ');
        }
        out.push_str(row["note"].as_str().unwrap_or_default());
        out.truncate(out.trim_end().len());
        out.push('\n');
    }
    out.push('\n');
    let classes = report["classes"].as_object().into_iter().flatten();
    let mut classes: Vec<_> = classes
        .map(|(name, count)| (name, count.as_u64().unwrap_or_default()))
        .collect();
    classes.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
    for (class, count) in classes {
        let _ = writeln!(out, "{count:>5}  {class}");
    }
    let _ = write!(
        out,
        "\nImages sent {}, unchanged {}. Dropped events {}, dropped images {}.\n{}\n",
        report["images_sent"],
        report["images_unchanged"],
        report["dropped_events"],
        report["dropped_images"],
        report["path"].as_str().unwrap_or_default(),
    );
    out
}

pub(super) fn render_probe(report: &Value) -> String {
    let mut out = format!(
        "{:?}: {}",
        report["query"].as_str().unwrap_or_default(),
        report["outcome"].as_str().unwrap_or("?")
    );
    let target = &report["target"];
    if target.is_object() {
        let _ = write!(
            out,
            " {} {} in {} at {}",
            target["kind"].as_str().unwrap_or("control"),
            target["name"],
            target["app"].as_str().unwrap_or("?"),
            target["point"],
        );
    }
    out.push('\n');
    if let Some(hit) = report["hit_test"].as_object() {
        let _ = writeln!(
            out,
            "Hit test: {} ({} in {})",
            if hit["matches"] == true {
                "matches"
            } else {
                "something else is there"
            },
            hit["element"],
            hit["window_app"].as_str().unwrap_or("?"),
        );
    }
    for run in rows(&report["runs"]) {
        let scans: Vec<_> = rows(&run["scans"])
            .iter()
            .map(|scan| {
                format!(
                    "scan {} {} ms, {} controls in {} windows",
                    scan["attempt"], scan["elapsed_ms"], scan["controls"], scan["windows"]
                )
            })
            .collect();
        let _ = writeln!(
            out,
            "Run {} ({}): {} ms. {}",
            run["run"],
            run["phase"].as_str().unwrap_or_default(),
            run["total_ms"],
            scans.join("; ")
        );
    }
    for (title, key) in [
        ("Candidates", "candidates"),
        ("Filtered out", "filtered_matches"),
    ] {
        let list = rows(&report[key]);
        if list.is_empty() {
            continue;
        }
        let _ = writeln!(out, "\n{title}");
        for item in list {
            let score = &item["score"];
            let parts: Vec<_> = [
                "text",
                "automation_id",
                "role",
                "content",
                "caption",
                "foreground",
            ]
            .into_iter()
            .filter(|part| score[part] != 0)
            .map(|part| format!("{part} {}", score[part]))
            .collect();
            let _ = write!(
                out,
                "{:>5}  {} {} {}  [{}]",
                score["total"].to_string(),
                cell(item["kind"].as_str().unwrap_or("-"), 12),
                cell(item["name"].as_str().unwrap_or_default(), 32),
                cell(item["app"].as_str().unwrap_or_default(), 20),
                parts.join(", ")
            );
            if let Some(reason) = item["reason"].as_str() {
                let _ = write!(out, "  {reason}");
                if let Some(app) = item["covered_by"].as_str() {
                    let _ = write!(out, " by {app}");
                }
            }
            out.push('\n');
        }
    }
    out.push_str("\nWindows\n");
    for window in rows(&report["windows"]) {
        let mut notes = Vec::new();
        for key in [
            "is_foreground",
            "elevated",
            "not_started",
            "hit_deadline",
            "hit_cap",
        ] {
            if window[key] == true {
                notes.push(key.to_owned());
            }
        }
        for key in ["dropped_occluded", "dropped_password", "read_errors"] {
            if window[key].as_u64().is_some_and(|count| count > 0) {
                notes.push(format!("{key} {}", window[key]));
            }
        }
        if let Some(cover) = window["top_cover"]["app"].as_str() {
            notes.push(format!("under {cover}"));
        }
        let _ = writeln!(
            out,
            "{:>5} controls {:>7} ms  {} {} {}",
            window["controls_admitted"].to_string(),
            window["scan_ms"].to_string(),
            cell(window["app_name"].as_str().unwrap_or("?"), 22),
            cell(window["window_title"].as_str().unwrap_or_default(), 40),
            notes.join(", ")
        );
    }
    out
}
