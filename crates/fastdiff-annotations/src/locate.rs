use serde::{Deserialize, Serialize};

use crate::Annotation;

/// Where an annotation sits in the file as shown now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Located {
    /// 1-based.
    pub line: u32,
    /// 1-based, `>= line`.
    pub end_line: u32,
    /// The anchor text was not found; `line` is the stored line, clamped.
    pub stale: bool,
}

/// Finds `a` in a file of `line_count` lines; `line_text(i)` gives the text
/// of 0-based line `i`.
///
/// Keeps the stored line if its text still equals the anchor (or the anchor
/// is empty). Otherwise takes the nearest line with the anchor text,
/// searching outwards from the stored line through the whole file. If there
/// is none, returns the stored line clamped to the file with `stale: true`.
/// The range keeps its length where the file allows. Trailing `\r`/`\n` are ignored when comparing.
pub fn locate(
    a: &Annotation,
    line_text: impl Fn(u32) -> Option<String>,
    line_count: u32,
) -> Located {
    let len = a.end_line.saturating_sub(a.line);
    let anchor = trim_eol(&a.anchor);
    if line_count == 0 {
        return Located {
            line: 1,
            end_line: 1,
            stale: !anchor.is_empty(),
        };
    }
    let at = |line0: u32, stale: bool| {
        let line = line0.min(line_count - 1) + 1;
        Located {
            line,
            end_line: line.saturating_add(len).min(line_count),
            stale,
        }
    };
    let stored = a.line.saturating_sub(1);
    if anchor.is_empty() {
        return at(stored, false);
    }
    let matches = |i: u32| i < line_count && line_text(i).is_some_and(|t| trim_eol(&t) == anchor);
    if matches(stored) {
        return at(stored, false);
    }
    // Nearest first; on a tie prefer below, since insertions above push lines down.
    let nearest = |from: u32, to: u32| {
        (from..=to).find_map(|d| {
            let below = stored.checked_add(d).filter(|&i| matches(i));
            below.or_else(|| stored.checked_sub(d).filter(|&i| matches(i)))
        })
    };
    match nearest(1, stored.max(line_count)) {
        Some(i) => at(i, false),
        None => at(stored, true),
    }
}

fn trim_eol(s: &str) -> &str {
    s.trim_end_matches(['\r', '\n'])
}
