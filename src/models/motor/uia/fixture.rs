//! Turn a recorded scan into an offline regression case. Every name is replaced
//! by a made-up one that compares in the same way, so the ranking is unchanged
//! but nothing from the screen reaches the repository.
use std::collections::{BTreeMap, BTreeSet};

use super::*;

const VERSION: u32 = 1;

/// The control that a query must choose, by position in the fixture.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Expect {
    Element(usize),
    /// Nothing may be clicked.
    None,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Fixture {
    pub version: u32,
    pub query: String,
    pub expect: Expect,
    pub windows: Vec<Window>,
    pub elements: Vec<Element>,
}

pub(crate) struct Exported {
    pub fixture: Fixture,
    /// Whether the matcher already chooses the expected control.
    pub passes: bool,
    /// Words that also occur in the query. They are the only original ones.
    pub kept: BTreeSet<String>,
}

impl Fixture {
    fn scan(&self) -> Scan {
        Scan {
            windows: self.windows.clone(),
            elements: self.elements.clone(),
            ..Default::default()
        }
    }

    /// What the current matcher does with this case.
    pub(crate) fn passes(&self) -> Result<bool, String> {
        if self.version != VERSION {
            return Err(format!("Unsupported fixture version {}", self.version));
        }
        if self.elements.iter().any(|e| e.window >= self.windows.len()) {
            return Err("An element refers to a missing window".into());
        }
        let scan = self.scan();
        let ranked = Query::parse(&self.query, &scan.windows).rank(&scan);
        Ok(match (decide(&ranked), self.expect) {
            (Match::Found(found), Expect::Element(index)) => {
                let expected = scan.elements.get(index).ok_or("Unknown expected element")?;
                // A label and its control lead to the same click.
                std::ptr::eq(found, expected) || same_spot(found, expected)
            }
            (Match::Found(_), Expect::None) | (_, Expect::Element(_)) => false,
            (_, Expect::None) => true,
        })
    }

    /// One element per line keeps a diff readable.
    pub(crate) fn to_json(&self) -> String {
        let list = |items: Vec<String>| items.join(",\n    ");
        let line = |value: Value| value.to_string();
        format!(
            "{{\n  \"version\": {},\n  \"query\": {},\n  \"expect\": {},\n  \"windows\": [\n    {}\n  ],\n  \"elements\": [\n    {}\n  ]\n}}\n",
            self.version,
            json!(self.query),
            json!(self.expect),
            list(self.windows.iter().map(|w| line(json!(w))).collect()),
            list(self.elements.iter().map(|e| line(json!(e))).collect()),
        )
    }
}

struct Scrubber {
    /// Every word of the query. These also decide the role and the window.
    query: BTreeSet<String>,
    /// Identifiers that equal the label without its spaces.
    joined: [String; 2],
    phrase: Vec<String>,
    words: BTreeMap<String, String>,
    symbols: BTreeMap<String, String>,
    apps: BTreeMap<String, String>,
    kept: BTreeSet<String>,
}

impl Scrubber {
    /// A pronounceable word that relates to the query only through `prefix`.
    fn invent(&self, prefix: &str) -> String {
        const SOUNDS: [&str; 20] = [
            "ba", "ce", "di", "fo", "gu", "ha", "je", "ki", "lo", "mu", "na", "pe", "ri", "so",
            "tu", "va", "we", "xi", "yo", "zu",
        ];
        let mut number = self.words.len() + 400;
        loop {
            let mut word = prefix.to_owned();
            let mut rest = number;
            while rest > 0 {
                word.push_str(SOUNDS[rest % SOUNDS.len()]);
                rest /= SOUNDS.len();
            }
            let clashes = |other: &String| {
                word == *other
                    || other.chars().count() >= 3
                        && word.starts_with(other.as_str())
                        && !prefix.starts_with(other.as_str())
            };
            if !self.query.iter().any(clashes) && !self.words.values().any(|w| *w == word) {
                return word;
            }
            number += 1;
        }
    }

    fn word(&mut self, word: &str) -> String {
        if self.query.contains(word) {
            self.kept.insert(word.into());
            return word.into();
        }
        if let Some(known) = self.words.get(word) {
            return known.clone();
        }
        // "Set" can stand for "Settings". Keep that relation and nothing else.
        let prefix = self
            .query
            .iter()
            .filter(|q| q.chars().count() >= 3 && word.starts_with(q.as_str()))
            .max_by_key(|q| q.len())
            .cloned()
            .unwrap_or_default();
        if !prefix.is_empty() {
            self.kept.insert(prefix.clone());
        }
        let invented = self.invent(&prefix);
        self.words.insert(word.into(), invented.clone());
        invented
    }

    fn text(&mut self, text: &str) -> String {
        if text.trim().is_empty() {
            return String::new();
        }
        let parts = words(text);
        // A label without letters, such as "+", is compared as a whole.
        if !text.chars().any(char::is_alphanumeric) {
            let symbol = &parts[0];
            if self.query.contains(symbol) {
                self.kept.insert(symbol.clone());
                return symbol.clone();
            }
            let next = "\u{25a1}".repeat(self.symbols.len() + 1);
            return self.symbols.entry(symbol.clone()).or_insert(next).clone();
        }
        let parts: Vec<_> = parts.iter().map(|word| self.word(word)).collect();
        parts.join(" ")
    }

    /// `SaveButton` becomes `Save` plus an invented word with the same case.
    fn identifier(&mut self, id: &str) -> String {
        let joined = identifier_words(id).concat();
        if joined.is_empty() {
            return String::new();
        }
        if self.joined.contains(&joined) {
            self.kept.insert(joined);
            return id.into();
        }
        if !id.chars().any(char::is_alphanumeric) {
            return self.text(id);
        }
        let mut out = String::new();
        let mut segment = String::new();
        let mut lower = false;
        let flush = |scrubber: &mut Self, segment: &mut String, out: &mut String| {
            if segment.is_empty() {
                return;
            }
            let word = scrubber.word(&segment.to_lowercase());
            if segment.chars().next().is_some_and(char::is_uppercase) {
                let mut chars = word.chars();
                out.extend(chars.next().into_iter().flat_map(char::to_uppercase));
                out.push_str(chars.as_str());
            } else {
                out.push_str(&word);
            }
            segment.clear();
        };
        for ch in id.chars() {
            if !ch.is_alphanumeric() {
                flush(self, &mut segment, &mut out);
                out.push(if ch.is_ascii() { ch } else { '_' });
                lower = false;
                continue;
            }
            if ch.is_uppercase() && lower {
                flush(self, &mut segment, &mut out);
            }
            lower = ch.is_lowercase() || ch.is_ascii_digit();
            segment.push(ch);
        }
        flush(self, &mut segment, &mut out);
        out
    }

    fn app(&mut self, app: &str) -> String {
        let lower = app.to_lowercase();
        let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
        let first = stem.split('.').next().unwrap_or(stem);
        // Widely used programs are part of the matcher itself.
        if APPS
            .iter()
            .any(|(_, process)| stem == *process || first == *process)
        {
            return app.into();
        }
        if !self.phrase.is_empty() && (words(stem) == self.phrase || first == self.phrase.join(" "))
        {
            self.kept.extend(self.phrase.iter().cloned());
            return app.into();
        }
        let next = format!("program{}.exe", self.apps.len() + 1);
        self.apps.entry(lower).or_insert(next).clone()
    }
}

/// The words after the last "in", without "the" and "window".
fn phrase(query: &str) -> Vec<String> {
    let all = words(query);
    let Some(at) = all.iter().rposition(|word| word == "in") else {
        return Vec::new();
    };
    let mut phrase = &all[at + 1..];
    if phrase.len() > 1 && phrase[0] == "the" {
        phrase = &phrase[1..];
    }
    if phrase.len() > 1 && matches!(phrase[phrase.len() - 1].as_str(), "window" | "app") {
        phrase = &phrase[..phrase.len() - 1];
    }
    phrase.to_vec()
}

/// Positions and scores of all elements, best first.
fn ranking(query: &str, scan: &Scan) -> (Vec<(usize, Score)>, String) {
    let query = Query::parse(query, &scan.windows);
    let ranked = query.rank(scan);
    let index = |element: &Element| {
        scan.elements
            .iter()
            .position(|other| std::ptr::eq(other, element))
            .expect("ranked elements come from the scan")
    };
    let outcome = match decide(&ranked) {
        Match::Found(element) => format!("found {}", index(element)),
        Match::Ambiguous(close) => {
            let close: Vec<_> = close.into_iter().map(index).collect();
            format!("ambiguous {close:?}")
        }
        Match::Missing => "missing".into(),
    };
    let order = ranked
        .iter()
        .map(|(_, element)| (index(element), query.score(element, &scan.windows)))
        .collect();
    (order, outcome)
}

/// Build a scrubbed fixture and prove that it ranks exactly like the original.
pub(crate) fn export(query: &str, scan: &Scan, expect: &str) -> Result<Exported, String> {
    let (order, outcome) = ranking(query, scan);
    let expected = if expect.trim().eq_ignore_ascii_case("none") {
        Expect::None
    } else {
        let label = words(expect);
        let named = |element: &Element| {
            words(&element.name) == label || element.automation_id.eq_ignore_ascii_case(expect)
        };
        // The best of several equal names is the one that a person means.
        match order
            .iter()
            .find(|(index, _)| named(&scan.elements[*index]))
        {
            Some((index, _)) => Expect::Element(*index),
            None => {
                let filtered = scan.filtered.iter().find(|control| {
                    words(&control.name) == label
                        || control.automation_id.eq_ignore_ascii_case(expect)
                });
                return Err(match filtered {
                    Some(control) => format!(
                        "{expect:?} was filtered out before ranking ({}). A matcher fixture cannot cover that",
                        json!(control.reason).as_str().unwrap_or_default()
                    ),
                    None => format!(
                        "No scanned control is named {expect:?} in the requested application. Use --expect none if nothing may match"
                    ),
                });
            }
        }
    };
    let parsed = Query::parse(query, &scan.windows);
    let mut scrubber = Scrubber {
        query: words(query).into_iter().collect(),
        joined: [parsed.full.concat(), parsed.label.concat()],
        phrase: phrase(query),
        words: BTreeMap::new(),
        symbols: BTreeMap::new(),
        apps: BTreeMap::new(),
        kept: BTreeSet::new(),
    };
    let windows = scan
        .windows
        .iter()
        .map(|window| Window {
            title: scrubber.text(&window.title),
            app: scrubber.app(&window.app),
            ..window.clone()
        })
        .collect();
    let elements = scan
        .elements
        .iter()
        .map(|element| Element {
            name: scrubber.text(&element.name),
            automation_id: scrubber.identifier(&element.automation_id),
            ..element.clone()
        })
        .collect();
    let fixture = Fixture {
        version: VERSION,
        query: query.into(),
        expect: expected,
        windows,
        elements,
    };
    if ranking(query, &fixture.scan()) != (order, outcome) {
        return Err("The scrubbed scan ranks differently, so no fixture was written".into());
    }
    let passes = fixture.passes()?;
    Ok(Exported {
        fixture,
        passes,
        kept: scrubber.kept,
    })
}
