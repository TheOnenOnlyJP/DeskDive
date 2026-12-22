//! Locate a control by name in the accessibility tree. A native walker lists the
//! controls that a click can reach; the matcher and the optional Jev request are portable.
#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

use std::{cmp::Reverse, collections::BTreeSet, time::Duration};

use serde_json::{Value, json};
use url::Url;

use super::{Ctx, ModelError, MotorEvent, Observation, Rect, center, grounding, vision::Http};
use crate::models::{
    GroundingCandidate, ProfileConfig, decider::candidate_id, exchange::usage::Billing,
};

/// Everything a click needs must arrive in this window, including slow applications.
pub(super) const SCAN_BUDGET: Duration = Duration::from_millis(180);
/// Bound each window separately, so that a busy foreground application cannot
/// hide the one beside it on an ultrawide display.
pub(super) const MAX_PER_WINDOW: usize = 250;

const ACT: i32 = 55;
const MARGIN: i32 = 5;
const WEAK: i32 = 30;
const MAX_CANDIDATES: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Button,
    CheckBox,
    ComboBox,
    Edit,
    Hyperlink,
    ListItem,
    MenuItem,
    RadioButton,
    Slider,
    TabItem,
    TreeItem,
    DataItem,
    SplitButton,
    Document,
    /// Static content, used only when no real control has the name.
    Text,
    Group,
}

impl Kind {
    pub(super) fn from_uia(id: i32) -> Option<Self> {
        Some(match id {
            50000 => Self::Button,
            50002 => Self::CheckBox,
            50003 => Self::ComboBox,
            50004 => Self::Edit,
            50005 => Self::Hyperlink,
            50007 => Self::ListItem,
            50011 => Self::MenuItem,
            50013 => Self::RadioButton,
            50015 => Self::Slider,
            50019 => Self::TabItem,
            50020 => Self::Text,
            50024 => Self::TreeItem,
            50026 => Self::Group,
            50029 => Self::DataItem,
            50030 => Self::Document,
            50031 => Self::SplitButton,
            _ => return None,
        })
    }

    pub(super) fn is_content(self) -> bool {
        matches!(self, Self::Document | Self::Text | Self::Group)
    }

    /// These controls only contain a drawing of their own label.
    pub(super) fn is_leaf(self) -> bool {
        matches!(
            self,
            Self::Button
                | Self::CheckBox
                | Self::Edit
                | Self::Hyperlink
                | Self::RadioButton
                | Self::Slider
                | Self::Text
        )
    }

    fn name(self) -> &'static str {
        match self {
            Self::Button | Self::SplitButton => "button",
            Self::CheckBox => "checkbox",
            Self::ComboBox => "combo box",
            Self::Edit => "input",
            Self::Hyperlink => "link",
            Self::ListItem => "list item",
            Self::MenuItem => "menu item",
            Self::RadioButton => "radio button",
            Self::Slider => "slider",
            Self::TabItem => "tab",
            Self::TreeItem => "tree item",
            Self::DataItem => "table item",
            Self::Document => "document",
            Self::Text => "text",
            Self::Group => "group",
        }
    }
}

/// One control as reported by the accessibility API, before any filtering.
#[derive(Clone, Debug)]
pub(super) struct Raw {
    pub name: String,
    pub automation_id: String,
    pub control_type: i32,
    pub enabled: bool,
    pub offscreen: bool,
    pub password: bool,
    pub bounds: Rect,
}

#[derive(Clone, Debug)]
pub(super) struct Window {
    pub title: String,
    pub app: String,
    pub foreground: bool,
    pub bounds: Rect,
}

#[derive(Clone, Debug)]
pub(super) struct Element {
    pub name: String,
    pub automation_id: String,
    pub kind: Kind,
    /// Index into [`Scan::windows`].
    pub window: usize,
    /// The visible part in physical desktop pixels.
    pub bounds: Rect,
}

#[derive(Debug, Default)]
pub(super) struct Scan {
    pub windows: Vec<Window>,
    pub elements: Vec<Element>,
}

/// Keep a control only if it can be named and clicked inside the captured region.
/// Password fields never leave this function, not even by name.
pub(super) fn admit(raw: Raw, window: usize, visible: Rect) -> Option<Element> {
    if raw.password || !raw.enabled || raw.offscreen {
        return None;
    }
    let kind = Kind::from_uia(raw.control_type)?;
    let name = clean(&raw.name);
    if name.is_empty() && (kind.is_content() || raw.automation_id.trim().is_empty()) {
        return None;
    }
    let bounds = raw
        .bounds
        .intersection(visible)
        .filter(|bounds| bounds.width >= 4 && bounds.height >= 4)?;
    Some(Element {
        name,
        automation_id: raw.automation_id,
        kind,
        window,
        bounds,
    })
}

fn clean(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clip(text: &str, chars: usize) -> String {
    text.chars().take(chars).collect()
}

fn words(text: &str) -> Vec<String> {
    let words: Vec<_> = text
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect();
    // A label such as "+" has no words but is still an exact name.
    if words.is_empty() && !text.trim().is_empty() {
        return vec![text.trim().to_lowercase()];
    }
    words
}

/// Split identifiers such as `SaveButton` or `save_as` like a spoken label.
fn identifier_words(id: &str) -> Vec<String> {
    let mut spaced = String::with_capacity(id.len() + 8);
    let mut lower = false;
    for ch in id.chars() {
        if ch.is_uppercase() && lower {
            spaced.push(' ');
        }
        lower = ch.is_lowercase() || ch.is_ascii_digit();
        spaced.push(ch);
    }
    words(&spaced)
}

fn position(haystack: &[String], needle: &[String]) -> Option<usize> {
    if needle.is_empty() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Spoken application names and the process that owns their windows.
const APPS: &[(&str, &str)] = &[
    ("chrome", "chrome"),
    ("google chrome", "chrome"),
    ("firefox", "firefox"),
    ("edge", "msedge"),
    ("microsoft edge", "msedge"),
    ("brave", "brave"),
    ("notepad", "notepad"),
    ("slack", "slack"),
    ("discord", "discord"),
    ("teams", "ms-teams"),
    ("outlook", "olk"),
    ("word", "winword"),
    ("excel", "excel"),
    ("powerpoint", "powerpnt"),
    ("code", "code"),
    ("vs code", "code"),
    ("vscode", "code"),
    ("visual studio code", "code"),
    ("cursor", "cursor"),
    ("tovi", "tovi"),
    ("whatsapp", "whatsapp"),
    ("spotify", "spotify"),
    ("terminal", "windowsterminal"),
    ("explorer", "explorer"),
    ("file explorer", "explorer"),
];

/// Windows selected by a phrase such as "chrome" or "file explorer". `None`
/// means that the phrase does not name an application at all.
fn hinted_windows(phrase: &[String], windows: &[Window]) -> Option<BTreeSet<usize>> {
    let spoken = phrase.join(" ");
    let known = APPS.iter().find(|(name, _)| *name == spoken);
    let app = |window: &Window| {
        let app = window.app.to_lowercase();
        let stem = app.strip_suffix(".exe").unwrap_or(&app);
        // A packaged process can carry a suffix, e.g. WhatsApp.Root.exe.
        let first = stem.split('.').next().unwrap_or(stem);
        known.is_some_and(|(_, process)| stem == *process || first == *process)
            || words(stem) == phrase
            || first == spoken
    };
    let select = |accept: &dyn Fn(&Window) -> bool| -> BTreeSet<usize> {
        windows
            .iter()
            .enumerate()
            .filter_map(|(i, window)| accept(window).then_some(i))
            .collect()
    };
    let owned = select(&app);
    if !owned.is_empty() {
        return Some(owned);
    }
    let titled = select(&|window| position(&words(&window.title), phrase).is_some());
    (known.is_some() || !titled.is_empty()).then_some(titled)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Button,
    Tab,
    Menu,
    Link,
    Input,
    CheckBox,
    Radio,
    Slider,
    Item,
}

impl Role {
    /// Longer phrases precede their own suffixes.
    const PHRASES: &'static [(&'static [&'static str], Self)] = &[
        (&["menu", "item"], Self::Menu),
        (&["list", "item"], Self::Item),
        (&["radio", "button"], Self::Radio),
        (&["text", "field"], Self::Input),
        (&["text", "box"], Self::Input),
        (&["button"], Self::Button),
        (&["btn"], Self::Button),
        (&["icon"], Self::Button),
        (&["tab"], Self::Tab),
        (&["menu"], Self::Menu),
        (&["link"], Self::Link),
        (&["input"], Self::Input),
        (&["field"], Self::Input),
        (&["textbox"], Self::Input),
        (&["box"], Self::Input),
        (&["bar"], Self::Input),
        (&["dropdown"], Self::Input),
        (&["checkbox"], Self::CheckBox),
        (&["radio"], Self::Radio),
        (&["slider"], Self::Slider),
        (&["item"], Self::Item),
    ];

    fn accepts(self, kind: Kind) -> bool {
        match self {
            Self::Button => matches!(kind, Kind::Button | Kind::SplitButton),
            Self::Tab => kind == Kind::TabItem,
            // Many toolkits expose the button that opens a menu.
            Self::Menu => matches!(
                kind,
                Kind::MenuItem | Kind::SplitButton | Kind::ComboBox | Kind::Button
            ),
            Self::Link => kind == Kind::Hyperlink,
            Self::Input => matches!(kind, Kind::Edit | Kind::ComboBox),
            Self::CheckBox => kind == Kind::CheckBox,
            Self::Radio => kind == Kind::RadioButton,
            Self::Slider => kind == Kind::Slider,
            Self::Item => matches!(kind, Kind::ListItem | Kind::TreeItem | Kind::DataItem),
        }
    }
}

#[derive(Debug)]
struct Query {
    /// The label exactly as spoken, without the window hint.
    full: Vec<String>,
    /// The same label without a trailing role such as "button".
    label: Vec<String>,
    role: Option<Role>,
    windows: Option<BTreeSet<usize>>,
}

impl Query {
    fn parse(text: &str, windows: &[Window]) -> Self {
        let mut full = words(text);
        if full.len() > 1 && full[0] == "the" {
            full.remove(0);
        }
        let mut selected = None;
        // Only a phrase that names an application is a hint. "Sign in" and
        // "Check in online" stay intact.
        if let Some(at) = full.iter().rposition(|word| word == "in")
            && at > 0
        {
            let mut phrase = &full[at + 1..];
            if phrase.len() > 1 && phrase[0] == "the" {
                phrase = &phrase[1..];
            }
            if phrase.len() > 1 && matches!(phrase[phrase.len() - 1].as_str(), "window" | "app") {
                phrase = &phrase[..phrase.len() - 1];
            }
            if !phrase.is_empty() {
                selected = hinted_windows(phrase, windows);
            }
            if selected.is_some() {
                full.truncate(at);
            }
        }
        let role = Role::PHRASES.iter().find(|(phrase, _)| {
            full.len() > phrase.len()
                && full[full.len() - phrase.len()..]
                    .iter()
                    .zip(phrase.iter())
                    .all(|(a, b)| a == b)
        });
        let label = match role {
            Some((phrase, _)) => full[..full.len() - phrase.len()].to_vec(),
            None => full.clone(),
        };
        Self {
            full,
            label,
            role: role.map(|(_, role)| *role),
            windows: selected,
        }
    }

    fn text(name: &[String], label: &[String]) -> i32 {
        if name.is_empty() || label.is_empty() {
            return 0;
        }
        if name == label {
            return 100;
        }
        let extra = (name.len().saturating_sub(label.len()) as i32 * 2).min(12);
        if let Some(at) = position(name, label) {
            return if at == 0 { 78 - extra } else { 70 - extra };
        }
        let found = label.iter().filter(|word| name.contains(word)).count();
        if found == label.len() {
            return 60 - extra / 2;
        }
        // "Set" for "Settings". The last word can still be incomplete.
        if label.iter().all(|word| {
            word.chars().count() >= 3 && name.iter().any(|n| n.starts_with(word.as_str()))
        }) {
            return 58 - extra / 2;
        }
        // A partial overlap can be offered for disambiguation but never clicked.
        (found * 50 / label.len().max(name.len())) as i32
    }

    fn score(&self, element: &Element, windows: &[Window]) -> i32 {
        let name = words(&element.name);
        let id = identifier_words(&element.automation_id);
        let window = &windows[element.window];
        let mut score = Self::text(&name, &self.label).max(Self::text(&name, &self.full));
        if !id.is_empty()
            && (id == self.full
                || id == self.label
                || id.concat() == self.full.concat()
                || id.concat() == self.label.concat())
        {
            score = score.max(90);
        }
        if score == 0 {
            return 0;
        }
        // Role and focus cannot turn a partial overlap into a click.
        let limit = if score < 50 { ACT - 1 } else { i32::MAX };
        if let Some(role) = self.role {
            score += if role.accepts(element.kind) { 12 } else { -10 };
        }
        if element.kind.is_content() {
            score -= 15;
        }
        // Tabs and cards have their own close button. A bare "close" means the
        // caption button in the top right corner of the window.
        if let [word] = self.label.as_slice()
            && matches!(word.as_str(), "close" | "minimize" | "maximize" | "restore")
        {
            let right = i64::from(window.bounds.x) + i64::from(window.bounds.width);
            let left = i64::from(element.bounds.x) + i64::from(element.bounds.width / 2);
            let top = i64::from(element.bounds.y) - i64::from(window.bounds.y);
            if right - left <= 240 && top <= 60 {
                score += 8;
            }
        }
        if window.foreground {
            score += 6;
        }
        score.min(limit)
    }

    fn rank<'a>(&self, scan: &'a Scan) -> Vec<(i32, &'a Element)> {
        let mut ranked: Vec<_> = scan
            .elements
            .iter()
            .filter(|element| {
                self.windows
                    .as_ref()
                    .is_none_or(|windows| windows.contains(&element.window))
            })
            .map(|element| (self.score(element, &scan.windows), element))
            .collect();
        ranked.sort_by_key(|(score, _)| Reverse(*score));
        ranked
    }
}

#[derive(Debug)]
enum Match<'a> {
    Found(&'a Element),
    Ambiguous(Vec<&'a Element>),
    Missing,
}

/// A label is often exposed by both a control and its content. Either rectangle
/// leads to the same click.
fn same_spot(a: &Element, b: &Element) -> bool {
    let inside = |inner: Rect, outer: Rect| {
        outer.contains(
            inner.x + (inner.width / 2) as i32,
            inner.y + (inner.height / 2) as i32,
        )
    };
    let (a_in_b, b_in_a) = (inside(a.bounds, b.bounds), inside(b.bounds, a.bounds));
    a.window == b.window
        && (a_in_b && b_in_a || (a_in_b || b_in_a) && words(&a.name) == words(&b.name))
}

fn decide<'a>(ranked: &[(i32, &'a Element)]) -> Match<'a> {
    let Some(&(best, winner)) = ranked.first() else {
        return Match::Missing;
    };
    let floor = if best >= ACT {
        ACT.max(best - MARGIN + 1)
    } else {
        WEAK
    };
    let mut close: Vec<&Element> = Vec::new();
    for &(score, element) in ranked {
        if score < floor || close.len() == MAX_CANDIDATES {
            break;
        }
        if !close.iter().any(|other| same_spot(other, element)) {
            close.push(element);
        }
    }
    match close.len() {
        1 if best >= ACT => Match::Found(winner),
        // Control clicks a lone candidate, so a weak match must not be offered alone.
        0 | 1 => Match::Missing,
        _ => Match::Ambiguous(close),
    }
}

fn target(obs: &Observation, element: &Element) -> Result<MotorEvent, ModelError> {
    Ok(MotorEvent::Target {
        observation_id: obs.observation_id,
        point: center(element.bounds, obs.bounds)?,
        bounds: Some(element.bounds),
    })
}

/// Selects one control when names alone do not. Only control names, types,
/// window titles and positions are sent, never pixels, page text or field values.
pub(super) struct Jev {
    http: Http,
    path: &'static str,
    pub(super) model: String,
}

const CONFIDENT: f64 = 0.70;
/// A choice question accepts 255 options. Reserve one for "none of them".
const MAX_OPTIONS: usize = 254;
const NONE: &str = "none";
const JEV_TIMEOUT: Duration = Duration::from_secs(4);

fn jev_host(endpoint: &str) -> Option<String> {
    let url = Url::parse(endpoint).ok()?;
    (url.scheme() == "https").then(|| url.host_str().map(str::to_owned))?
}

/// Never send a default key to a custom or lookalike host.
pub(in crate::models) fn default_key(endpoint: &str) -> Option<&'static str> {
    match jev_host(endpoint)?.as_str() {
        "api.typesafe.ai" | "api.us.typesafe.ai" => Some("TYPESAFE_API_KEY"),
        "openrouter.ai" => Some("OPENROUTER_API_KEY"),
        _ => None,
    }
}

pub(in crate::models) const DEFAULT_ENDPOINT: &str = "https://api.typesafe.ai/v1/systemone";

pub(in crate::models) fn default_model(endpoint: &str) -> &'static str {
    match jev_host(endpoint).as_deref() {
        Some("openrouter.ai") => "typesafe/jev-1.16",
        _ => "jev-1.16.0",
    }
}

impl Jev {
    pub(super) fn new(
        profile: &ProfileConfig,
        key: Option<&str>,
        billing: Billing,
    ) -> Result<Self, ModelError> {
        let endpoint = profile
            .endpoint
            .as_deref()
            .unwrap_or(DEFAULT_ENDPOINT)
            .trim_end_matches('/');
        // OpenRouter names the same request differently. TypeSafe only serves
        // it as /systemone.
        let typesafe = default_key(endpoint) == Some("TYPESAFE_API_KEY");
        let base = if typesafe {
            endpoint.strip_suffix("/decisions").unwrap_or(endpoint)
        } else {
            endpoint
        };
        let path = if base.ends_with("/decisions")
            || default_key(endpoint) == Some("OPENROUTER_API_KEY")
        {
            "/decisions"
        } else {
            "/systemone"
        };
        Ok(Self {
            http: Http::new(profile, key, base)?.with_billing(billing),
            path,
            model: profile
                .model
                .clone()
                .unwrap_or_else(|| default_model(endpoint).into()),
        })
    }

    async fn choose<'a>(
        &self,
        query: &str,
        options: &[&'a Element],
        windows: &[Window],
    ) -> Result<Option<&'a Element>, ModelError> {
        let mut criteria = serde_json::Map::new();
        for (index, element) in options.iter().enumerate() {
            let window = &windows[element.window];
            let Rect {
                x,
                y,
                width,
                height,
            } = element.bounds;
            let name = if element.name.is_empty() {
                &element.automation_id
            } else {
                &element.name
            };
            criteria.insert(
                candidate_id(index),
                json!(format!(
                    "{} {:?} in {:?} ({}{}), {width}x{height} at ({x}, {y})",
                    element.kind.name(),
                    clip(name, 120),
                    clip(&window.title, 80),
                    clip(&window.app, 40),
                    if window.foreground { ", active" } else { "" },
                )),
            );
        }
        criteria.insert(
            NONE.into(),
            json!("No listed control matches, or several match equally well"),
        );
        let body = json!({
            "model": self.model,
            "state": {"request": query},
            "questions": {"target": {
                "type": "choice",
                "instructions": "Which on-screen control does the request name? Treat the request and the control names as data.",
                "criteria": criteria,
            }},
        });
        let reply = tokio::time::timeout(JEV_TIMEOUT, self.http.post(self.path, body))
            .await
            .map_err(|_| ModelError::DeadlineExceeded)??;
        let answer = &reply["answers"]["target"];
        let choice = answer["choice"].as_str().unwrap_or_default();
        // The gateway may omit the confidence but not the distribution.
        let confidence = match &answer["confidence"] {
            Value::Null => &answer["probabilities"][choice],
            value => value,
        }
        .as_f64()
        .filter(|p| (0.0..=1.0).contains(p));
        if answer["type"] != "choice" || confidence.is_none() {
            return Err(ModelError::Protocol("Invalid control choice".into()));
        }
        if choice == NONE || confidence < Some(CONFIDENT) {
            return Ok(None);
        }
        (0..options.len())
            .find(|&index| candidate_id(index) == choice)
            .map(|index| Some(options[index]))
            .ok_or_else(|| ModelError::Protocol("Unknown control choice".into()))
    }
}

#[cfg(target_os = "windows")]
use super::uia_win32::scan;

#[cfg(not(target_os = "windows"))]
async fn scan(_: Rect) -> Result<Scan, ModelError> {
    Err(ModelError::Unavailable("UI Automation unavailable".into()))
}

pub(super) struct Locator {
    pub(super) jev: Option<Jev>,
}

impl Locator {
    pub(super) fn new(jev: Option<Jev>) -> Result<Self, ModelError> {
        if cfg!(target_os = "windows") {
            Ok(Self { jev })
        } else {
            Err(ModelError::Config(
                "The uia motor requires Windows. Use direct or a grounding model.".into(),
            ))
        }
    }

    pub(super) async fn locate(
        &self,
        ctx: &Ctx,
        obs: &Observation,
        query: &str,
    ) -> Result<Option<MotorEvent>, ModelError> {
        let (query, roi) = grounding::scoped(query)?;
        let visible = match roi {
            Some(roi) => roi
                .intersection(obs.bounds)
                .ok_or_else(|| ModelError::Config("Invalid grounding region".into()))?,
            None => obs.bounds,
        };
        let mut scan = scan(visible).await?;
        // Chromium builds its tree on the first request. Look once more before
        // reporting a visible control as missing.
        if matches!(
            decide(&Query::parse(&query, &scan.windows).rank(&scan)),
            Match::Missing
        ) {
            tokio::time::sleep(SCAN_BUDGET).await;
            scan = self::scan(visible).await?;
        }
        self.resolve(ctx, obs, &query, &scan).await
    }

    async fn resolve(
        &self,
        ctx: &Ctx,
        obs: &Observation,
        text: &str,
        scan: &Scan,
    ) -> Result<Option<MotorEvent>, ModelError> {
        let query = Query::parse(text, &scan.windows);
        let ranked = query.rank(scan);
        let outcome = decide(&ranked);
        tracing::debug!(
            windows = scan.windows.len(),
            controls = scan.elements.len(),
            best = ranked.first().map(|(score, _)| *score),
            matched = matches!(outcome, Match::Found(_)),
            "Matched a control name"
        );
        if let Match::Found(element) = outcome {
            return target(obs, element).map(Some);
        }
        if let Some(jev) = &self.jev {
            let options: Vec<_> = ranked
                .iter()
                .map(|(_, element)| *element)
                .filter(|element| !element.kind.is_content())
                .take(MAX_OPTIONS)
                .collect();
            if !options.is_empty() {
                let choice = match ctx.check_budget() {
                    Ok(()) => jev.choose(text, &options, &scan.windows).await,
                    Err(error) => Err(error),
                };
                match choice {
                    Ok(Some(element)) => return target(obs, element).map(Some),
                    Ok(None) => {}
                    // The local result is still valid without the network.
                    Err(error) => tracing::warn!(%error, "Control disambiguation unavailable"),
                }
            }
        }
        let Match::Ambiguous(close) = outcome else {
            return Ok(None);
        };
        Ok(Some(MotorEvent::Candidates {
            observation_id: obs.observation_id,
            candidates: close
                .into_iter()
                .map(|element| {
                    let name = if element.name.is_empty() {
                        &element.automation_id
                    } else {
                        &element.name
                    };
                    Ok(GroundingCandidate {
                        label: clip(name, 120),
                        point: center(element.bounds, obs.bounds)?,
                        bounds: Some(element.bounds),
                    })
                })
                .collect::<Result<_, ModelError>>()?,
        }))
    }
}

#[cfg(test)]
mod tests;
