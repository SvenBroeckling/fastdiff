//! An agent's guide to a comparison: what the change is for (intent), the chapters in reading
//! order, each with the places it covers, and the changes the reader should expect. Agents set
//! it over MCP (`set_review_guide`); it is stored as JSON, one per author.
//!
//! A unit belongs to a chapter when one of the chapter's places overlaps it. Units in no chapter
//! are *unexplained*; expected changes that match no unit are *missing*.

use serde::{Deserialize, Serialize};

use crate::order::UnitRef;
use crate::{Analysis, FileReview, Side, Unit};

/// The guide of one author.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Guide {
    /// What the change is for, in two or three sentences.
    #[serde(default)]
    pub intent: String,
    /// In reading order.
    #[serde(default)]
    pub chapters: Vec<Chapter>,
    /// Changes the reader should find.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expected: Vec<String>,
}

/// One step of the reading order.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Chapter {
    pub title: String,
    /// Why it matters.
    #[serde(default)]
    pub why: String,
    #[serde(default)]
    pub places: Vec<Place>,
}

/// A file of the comparison, or lines of it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Place {
    /// Path in the comparison.
    pub file: String,
    /// First line, 1-based; none: the whole file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    /// Last line, 1-based, inclusive; none: `line`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u32>,
    /// The lines are on this side (default: new).
    #[serde(default = "new_side", skip_serializing_if = "is_new")]
    pub side: Side,
}

fn new_side() -> Side {
    Side::New
}

fn is_new(s: &Side) -> bool {
    *s == Side::New
}

impl Place {
    /// Whether this place overlaps unit `u` of file `fr`.
    pub fn covers(&self, fr: &FileReview, u: &Unit) -> bool {
        let file = self.file.trim_start_matches("./");
        if file != fr.path && fr.old_path.as_deref() != Some(file) {
            return false;
        }
        let Some(line) = self.line else { return true };
        let start = line.saturating_sub(1);
        let end = self.end_line.unwrap_or(line).max(line);
        let r = if self.side == Side::Old { &u.old } else { &u.new };
        !r.is_empty() && r.start < end && start < r.end
    }
}

impl Guide {
    pub fn parse(json: &str) -> Option<Guide> {
        serde_json::from_str(json).ok()
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// The units of each chapter, in chapter order (the input of [`crate::order::order`]).
    pub fn chapter_units(&self, a: &Analysis) -> Vec<Vec<UnitRef>> {
        self.chapters
            .iter()
            .map(|c| {
                let mut v = Vec::new();
                for (fi, fr) in a.files.iter().enumerate() {
                    for (ui, u) in fr.units.iter().enumerate() {
                        if c.places.iter().any(|p| p.covers(fr, u)) {
                            v.push((fi as u32, ui as u32));
                        }
                    }
                }
                v
            })
            .collect()
    }

    /// Units no chapter covers, in tree order (generated files left out).
    pub fn unexplained(&self, a: &Analysis) -> Vec<UnitRef> {
        let mut out = Vec::new();
        for (fi, fr) in a.files.iter().enumerate().filter(|(_, f)| !f.generated) {
            for (ui, u) in fr.units.iter().enumerate() {
                if !self.chapters.iter().any(|c| c.places.iter().any(|p| p.covers(fr, u))) {
                    out.push((fi as u32, ui as u32));
                }
            }
        }
        out
    }

    /// Expected changes that match no unit. A simple text match: the words in backticks (else
    /// all longer words) against the units' paths, symbols and defined names.
    pub fn missing(&self, a: &Analysis) -> Vec<String> {
        let hay: Vec<String> = a
            .files
            .iter()
            .flat_map(|f| {
                std::iter::once(f.path.to_lowercase())
                    .chain(f.old_path.iter().map(|p| p.to_lowercase()))
                    .chain(f.units.iter().map(|u| format!("{} {}", u.symbol, u.defines.join(" ")).to_lowercase()))
            })
            .collect();
        self.expected
            .iter()
            .filter(|e| {
                let words = candidates(e);
                !words.is_empty() && !words.iter().any(|w| hay.iter().any(|h| h.contains(w.as_str())))
            })
            .cloned()
            .collect()
    }
}

const STOP: &[&str] = &[
    "about", "added", "adds", "after", "also", "before", "change", "changed", "changes", "code", "each", "every",
    "file", "files", "from", "function", "functions", "have", "into", "less", "made", "make", "makes", "method",
    "methods", "more", "must", "none", "only", "removed", "removes", "should", "some", "test", "tests", "than",
    "that", "their", "then", "there", "this", "update", "updated", "updates", "what", "when", "where", "which",
    "will", "with",
];

/// The words of an expected item to look for, lowercase.
fn candidates(item: &str) -> Vec<String> {
    let ident = |s: &str| -> Vec<String> {
        s.split(|c: char| !(c.is_alphanumeric() || c == '_')).filter(|w| !w.is_empty()).map(str::to_lowercase).collect()
    };
    let quoted: Vec<String> = item.split('`').skip(1).step_by(2).flat_map(ident).collect();
    if !quoted.is_empty() {
        return quoted;
    }
    ident(item).into_iter().filter(|w| w.chars().count() >= 4 && !STOP.contains(&w.as_str())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::noise::fixture::{item, run, spec};

    fn place(file: &str, line: Option<u32>, end_line: Option<u32>) -> Place {
        Place { file: file.into(), line, end_line, side: Side::New }
    }

    #[test]
    fn chapters_cover_units() {
        let mut a = spec("src/a.rs", "fn one() {\n    1\n}\nfn two() {\n    2\n}\n", "fn one() {\n    10\n}\nfn two() {\n    20\n}\n");
        a.items = [vec![item("one", 0..3), item("two", 3..6)], vec![item("one", 0..3), item("two", 3..6)]];
        let b = spec("src/b.rs", "x\n", "y\n");
        let an = run(&[a, b]);
        assert_eq!(an.files[0].units.len(), 2);
        let g = Guide {
            intent: "Numbers grow.".into(),
            chapters: vec![
                Chapter { title: "Two".into(), why: String::new(), places: vec![place("src/a.rs", Some(5), None)] },
                Chapter { title: "B".into(), why: String::new(), places: vec![place("./src/b.rs", None, None)] },
            ],
            expected: vec!["`one` returns 10".into(), "a new `parse_config`".into(), "Doubles everything in somewhere".into(), "Changes in function two".into()],
        };
        assert_eq!(g.chapter_units(&an), vec![vec![(0, 1)], vec![(1, 0)]]);
        assert_eq!(g.unexplained(&an), vec![(0, 0)], "fn one is in no chapter");
        assert_eq!(g.missing(&an), vec!["a new `parse_config`".to_string(), "Doubles everything in somewhere".into()]);
        // A place on the old side, and a JSON round trip.
        let old = Place { side: Side::Old, ..place("src/a.rs", Some(1), Some(2)) };
        assert!(old.covers(&an.files[0], &an.files[0].units[0]));
        let json = g.to_json();
        assert!(!json.contains("\"side\""), "new is the default: {json}");
        assert_eq!(Guide::parse(&json), Some(g));
        assert_eq!(Guide::parse("{\"chapters\":[{\"title\":\"x\",\"places\":[{\"file\":\"a\",\"side\":\"old\"}]}]}").unwrap().chapters[0].places[0].side, Side::Old);
    }
}
