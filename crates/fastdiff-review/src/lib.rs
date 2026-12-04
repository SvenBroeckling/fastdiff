//! The review layer of fastdiff, without a GUI: what counts as a changed line and a review unit,
//! how much reading each one needs, the coverage tracker, the detectors for noise and smells,
//! reading orders and the Markdown report.
//!
//! Everything here is a pure function of texts, diffs and syntax items handed in by the caller,
//! so it can be tested headless and used by `fastdiff --review-status` without a window.

pub mod buffer;
pub mod noise;
pub mod guide;
pub mod order;
pub mod report;
pub mod smells;
pub mod text;
pub mod tracker;
pub mod units;

use serde::{Deserialize, Serialize};

pub use units::{analyze, analyze_file};

/// A side of a two-way comparison.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Old,
    New,
}

impl Side {
    pub fn index(self) -> usize {
        match self {
            Side::Old => 0,
            Side::New => 1,
        }
    }
}

/// A syntax item of one side of a file (function, struct, impl, class, ...), as found by the
/// caller's tree-sitter tags query.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub name: String,
    /// `function`, `method`, `class`, `module`, `interface`, ...
    pub kind: String,
    /// 0-based lines, end exclusive.
    pub lines: std::ops::Range<u32>,
}

/// One file of a comparison, as the caller has it.
pub struct FileInput<'a> {
    /// Path in the comparison (the new path for a rename).
    pub path: &'a str,
    /// The old path, when it differs (rename).
    pub old_path: Option<&'a str>,
    pub old: Option<&'a fastdiff_core::TextFile>,
    pub new: Option<&'a fastdiff_core::TextFile>,
    pub diff: &'a fastdiff_core::FileDiff,
    /// Items of the old and the new side.
    pub items: [&'a [Item]; 2],
    /// The language name, for comment and keyword rules (`rust`, `python`, ...).
    pub lang: Option<&'a str>,
}

/// One changed line: a line that is not equal on the other side (inserted, deleted, or part
/// of a replace). Removed lines count: reading what was deleted is part of the review.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChangedLine {
    pub side: Side,
    /// 0-based line on its side.
    pub line: u32,
    /// Stable identity: path, side, enclosing symbol, normalized text, occurrence. Survives
    /// edits elsewhere in the file and line shifts.
    pub hash: u64,
    /// Reading effort in "average lines" (about 1 for a typical line of code).
    pub cost: f32,
    /// Index of the unit in `FileReview::units`.
    pub unit: u32,
}

/// Why a unit costs (almost) nothing to read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Noise {
    /// Only whitespace or layout changed.
    Format,
    /// Only comments changed.
    Comment,
    /// A lockfile, generated or vendored file.
    Generated,
    /// Moved unchanged from or to another place.
    Moved { path: String, line: u32 },
    /// Only an identifier was renamed (`from` → `to`), the same as elsewhere.
    Rename { from: String, to: String },
    /// The same edit as in other places (systematic edit group `group`).
    Systematic { group: u32 },
    /// A whole file was deleted.
    DeletedFile,
    /// A whole item (function, struct, ...) was deleted.
    DeletedItem,
}

/// The smallest thing that can be read: a hunk, split at syntax item boundaries.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Unit {
    /// Enclosing symbol path, outermost first, e.g. `Settings › load`; empty at top level.
    pub symbol: String,
    /// Line ranges on the old and the new side (0-based, end exclusive; empty if none).
    pub old: std::ops::Range<u32>,
    pub new: std::ops::Range<u32>,
    /// Identity of the whole unit (for "confirmed", which resets when anything in it changes).
    pub hash: u64,
    /// Indices into `FileReview::lines`.
    pub lines: Vec<u32>,
    pub cost: f32,
    pub noise: Option<Noise>,
    /// Names this unit defines or changes the definition of.
    pub defines: Vec<String>,
    /// Identifiers this unit uses.
    pub uses: Vec<String>,
    /// Part of a test (test file, test module or test function).
    pub test: bool,
}

/// The review view of one file.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FileReview {
    pub path: String,
    pub old_path: Option<String>,
    pub lines: Vec<ChangedLine>,
    pub units: Vec<Unit>,
    /// Lockfile, generated or vendored: left out of the total.
    pub generated: bool,
}

impl FileReview {
    /// Total reading cost of the file (0 for generated files).
    pub fn cost(&self) -> f32 {
        if self.generated { 0.0 } else { self.lines.iter().map(|l| l.cost).sum() }
    }
}

/// Severity of a finding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Low,
    Medium,
    High,
}

/// Something the tool found on its own (as opposed to the reader's flags).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Finding {
    /// `weakened_test`, `swallowed_error`, `placeholder`, `unsafe`, `dead_code`, `duplicate`,
    /// `dangling_reference`, `outlier`, `signature_change`.
    pub kind: String,
    pub severity: Severity,
    /// Index of the file in `Analysis::files`.
    pub file: u32,
    pub side: Side,
    /// 0-based line.
    pub line: u32,
    /// One sentence.
    pub message: String,
    /// Another place this finding is about (duplicate original, the other end of a move).
    pub related: Option<(String, u32)>,
}

/// The review view of a whole comparison.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Analysis {
    pub files: Vec<FileReview>,
    pub findings: Vec<Finding>,
    /// Groups of units that belong together (def-use clusters), as (file, unit) pairs.
    pub groups: Vec<order::Group>,
}

impl Analysis {
    /// Total reading cost of the comparison.
    pub fn cost(&self) -> f32 {
        self.files.iter().map(FileReview::cost).sum()
    }

    /// Every changed line with its file index.
    pub fn all_lines(&self) -> impl Iterator<Item = (usize, &ChangedLine)> {
        self.files.iter().enumerate().flat_map(|(f, fr)| fr.lines.iter().map(move |l| (f, l)))
    }
}
