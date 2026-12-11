//! Notes that agents and the user attach to lines of files.
//!
//! Annotations live in one SQLite database that several fastdiff processes
//! share (WAL mode, busy timeout). [`Store`] reads and writes them,
//! [`locate`] finds an annotation's line again after the file changed.
//! Every note belongs to a comparison ([`comparisons`]) and shows only there.

pub mod comparisons;
mod locate;
mod paths;
pub mod review;
mod store;

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

pub use comparisons::{Comparison, ComparisonKey, Worktree};
pub use locate::{Located, locate};
pub use paths::{default_path, normalize_path, project_name};
pub use store::{SCHEMA_VERSION, Store};

/// Errors of this crate.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("annotation database: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("annotation {0} not found")]
    NotFound(i64),
    #[error("invalid annotation: {0}")]
    Invalid(String),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// What sort of note an annotation is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[default]
    Note,
    Explanation,
    Question,
    Issue,
    Suggestion,
}

impl Kind {
    pub const ALL: [Kind; 5] = [
        Kind::Note,
        Kind::Explanation,
        Kind::Question,
        Kind::Issue,
        Kind::Suggestion,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Note => "note",
            Kind::Explanation => "explanation",
            Kind::Question => "question",
            Kind::Issue => "issue",
            Kind::Suggestion => "suggestion",
        }
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Kind {
    type Err = Error;

    /// Parses a kind name, case-insensitive.
    fn from_str(s: &str) -> Result<Kind> {
        let s = s.trim();
        Kind::ALL
            .into_iter()
            .find(|k| k.as_str().eq_ignore_ascii_case(s))
            .ok_or_else(|| {
                Error::Invalid(format!(
                    "unknown kind {s:?} (expected note, explanation, question, issue or suggestion)"
                ))
            })
    }
}

/// Which side of a comparison of the same path a note is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    /// The base revision (left side).
    Old,
    /// The other side (right side).
    New,
}

impl Side {
    pub fn as_str(self) -> &'static str {
        match self {
            Side::Old => "old",
            Side::New => "new",
        }
    }
}

impl fmt::Display for Side {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Side {
    type Err = Error;

    fn from_str(s: &str) -> Result<Side> {
        match s.trim().to_ascii_lowercase().as_str() {
            "old" => Ok(Side::Old),
            "new" => Ok(Side::New),
            _ => Err(Error::Invalid(format!(
                "unknown side {s:?} (expected old or new)"
            ))),
        }
    }
}

/// A stored annotation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Annotation {
    pub id: i64,
    /// Id of the comparison the note was made in ([`Comparison`]).
    pub comparison: String,
    /// Absolute, normalized path.
    pub path: PathBuf,
    /// `None`: shown on whichever side shows this path.
    pub side: Option<Side>,
    /// First line, 1-based.
    pub line: u32,
    /// Last line, 1-based, `>= line`.
    pub end_line: u32,
    /// Text of `line` when the note was made; may be empty.
    pub anchor: String,
    pub body: String,
    pub kind: Kind,
    pub author: String,
    /// Optional grouping key, e.g. one per agent task.
    pub topic: Option<String>,
    /// Unix seconds.
    pub created: i64,
    /// Unix seconds.
    pub updated: i64,
    pub resolved: bool,
    /// Position in the tour of its topic (1-based); `None`: not part of a tour.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<u32>,
}

impl Annotation {
    /// Whether the note belongs on `side` of a comparison.
    pub fn shows_on(&self, side: Side) -> bool {
        self.side.is_none_or(|s| s == side)
    }
}

/// Input for [`Store::add`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewAnnotation {
    /// Id of a stored comparison ([`Store::comparison`]); required.
    pub comparison: String,
    /// Made absolute and normalized by the store.
    pub path: PathBuf,
    pub side: Option<Side>,
    /// First line, 1-based.
    pub line: u32,
    /// Last line; `None` means `line`.
    pub end_line: Option<u32>,
    /// Text of `line` as the author sees it now; may be empty.
    pub anchor: String,
    pub body: String,
    pub kind: Kind,
    pub author: String,
    pub topic: Option<String>,
    /// Position in the tour of `topic` (1-based).
    #[serde(default)]
    pub step: Option<u32>,
}

/// Changes for [`Store::update`]; `None` keeps the stored value.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub body: Option<String>,
    pub kind: Option<Kind>,
    /// New first line. Without `end_line` the range keeps its length.
    pub line: Option<u32>,
    pub end_line: Option<u32>,
    /// New anchor text, usually given together with `line`.
    pub anchor: Option<String>,
    pub resolved: Option<bool>,
    /// New tour step; `Some(0)` takes the note out of the tour.
    pub step: Option<u32>,
}

/// Selects annotations for [`Store::list`] and [`Store::delete_where`].
/// All set fields must match.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Filter {
    /// Notes of this comparison (id).
    pub comparison: Option<String>,
    /// Exactly this file.
    pub path: Option<PathBuf>,
    /// Files below this directory (whole path components only).
    pub under: Option<PathBuf>,
    pub topic: Option<String>,
    pub author: Option<String>,
    /// Without this only unresolved notes match.
    pub include_resolved: bool,
    /// Only resolved notes match (overrides `include_resolved`).
    #[serde(default)]
    pub only_resolved: bool,
    /// Case-insensitive substring of the body.
    pub text: Option<String>,
    pub limit: Option<usize>,
}
