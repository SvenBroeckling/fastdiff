//! The gutter's icon lane: one generic list of items per file view that any feature can feed
//! (annotations and bookmarks today; findings, moved code and review state later). The view
//! paints the top item of each line, a "more" dot when there are several, ticks in the overview
//! strip, and offers the items of a line as a menu.

use fastdiff_annotations::Kind;
use fastdiff_review::Severity;

use super::review::UnitState;
use gpui::{App, Hsla, SharedString};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GutterKind {
    /// A heuristic finding of review mode.
    Finding(Severity),
    /// The reader's flag: `?` unclear (false) or `!` concern (true).
    Flag(bool),
    Note(Kind),
    /// Moved code (start line of the block).
    Moved,
    /// Looks like another function, or the same edit as elsewhere.
    Duplicate,
    /// A changed signature with users outside the diff.
    Impact,
    Bookmark,
    /// Review mode: the state of the unit starting here.
    Unit(UnitState),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GutterAction {
    /// Open the annotation dialog of the item's lines.
    ShowNote(i64),
    /// Go to the next bookmark of the file.
    NextBookmark(u64),
    /// Confirm the unit (by hash) or take the confirmation back.
    ToggleConfirm(u64),
    /// Remove the reader's flag (line hash, kind).
    RemoveFlag(u64, char),
    /// Show the item's text (a finding) with a way to the related place.
    Explain,
    /// Jump to a place in the comparison (path, 0-based line).
    Jump(String, u32),
}

#[derive(Clone, Debug)]
pub struct GutterItem {
    pub pane: usize,
    /// 0-based; the icon sits here.
    pub line: u32,
    /// Last line the item covers (inclusive); a thin bar in the lane marks the range.
    pub end: u32,
    pub kind: GutterKind,
    /// Higher wins when a line has several items.
    pub priority: u8,
    pub action: GutterAction,
    pub color: Hsla,
    /// One line for the hover list and the menu.
    pub label: String,
}

impl GutterKind {
    /// finding > flag > annotation > moved/duplicate/impact > bookmark > unit state
    pub fn priority(self) -> u8 {
        match self {
            GutterKind::Finding(Severity::High) => 82,
            GutterKind::Finding(Severity::Medium) => 81,
            GutterKind::Finding(Severity::Low) => 80,
            GutterKind::Flag(true) => 71,
            GutterKind::Flag(false) => 70,
            GutterKind::Note(Kind::Issue) => 62,
            GutterKind::Note(Kind::Question) => 61,
            GutterKind::Note(_) => 60,
            GutterKind::Impact => 42,
            GutterKind::Duplicate => 41,
            GutterKind::Moved => 40,
            GutterKind::Bookmark => 20,
            GutterKind::Unit(_) => 10,
        }
    }

    /// Whether F2 stops here: problems (annotations of kind issue now; findings, the reader's
    /// flags and anything with a severity later).
    pub fn is_problem(self) -> bool {
        matches!(self, GutterKind::Note(Kind::Issue) | GutterKind::Finding(_) | GutterKind::Flag(_))
    }

    pub fn icon(self) -> SharedString {
        match self {
            GutterKind::Note(Kind::Issue) => "icons/triangle-alert.svg",
            GutterKind::Note(Kind::Question) => "icons/circle-question-mark.svg",
            GutterKind::Note(Kind::Suggestion) => "icons/lightbulb.svg",
            GutterKind::Note(Kind::Explanation) => "icons/message-square-text.svg",
            GutterKind::Note(Kind::Note) => "icons/message-square.svg",
            GutterKind::Bookmark => "icons/bookmark.svg",
            GutterKind::Finding(_) => "icons/triangle-alert.svg",
            GutterKind::Flag(true) => "icons/flag.svg",
            GutterKind::Flag(false) => "icons/circle-question-mark.svg",
            GutterKind::Moved => "icons/arrow-right-left.svg",
            GutterKind::Duplicate => "icons/copy.svg",
            GutterKind::Impact => "icons/radio-tower.svg",
            GutterKind::Unit(UnitState::Confirmed) => "icons/circle-check.svg",
            GutterKind::Unit(UnitState::Partly) => "icons/circle-dot.svg",
            GutterKind::Unit(_) => "icons/circle.svg",
        }
        .into()
    }
}

pub fn bookmark_color(cx: &App) -> Hsla {
    super::colors::DiffColors::get(cx).accent
}

/// Sort for painting and lookups: by pane and line, the highest priority first.
pub fn sort(items: &mut [GutterItem]) {
    items.sort_by_key(|i| (i.pane, i.line, std::cmp::Reverse(i.priority)));
}

/// The items whose icon is on `line` of `pane`, top first (`items` sorted).
pub fn on_line(items: &[GutterItem], pane: usize, line: u32) -> &[GutterItem] {
    let start = items.partition_point(|i| (i.pane, i.line) < (pane, line));
    let end = items.partition_point(|i| (i.pane, i.line) <= (pane, line));
    &items[start..end]
}

/// The items with their icon on lines `lines` of `pane` (a fold), top first.
pub fn in_lines(items: &[GutterItem], pane: usize, lines: std::ops::Range<u32>) -> Vec<&GutterItem> {
    let start = items.partition_point(|i| (i.pane, i.line) < (pane, lines.start));
    let end = items.partition_point(|i| (i.pane, i.line) < (pane, lines.end));
    let mut v: Vec<&GutterItem> = items[start..end].iter().collect();
    v.sort_by_key(|i| std::cmp::Reverse(i.priority));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(pane: usize, line: u32, kind: GutterKind) -> GutterItem {
        GutterItem {
            pane,
            line,
            end: line,
            kind,
            priority: kind.priority(),
            action: GutterAction::NextBookmark(0),
            color: Hsla::default(),
            label: String::new(),
        }
    }

    #[test]
    fn lookups() {
        let mut v = vec![
            item(1, 5, GutterKind::Bookmark),
            item(0, 9, GutterKind::Note(Kind::Note)),
            item(1, 5, GutterKind::Note(Kind::Issue)),
            item(1, 2, GutterKind::Bookmark),
        ];
        sort(&mut v);
        let five = on_line(&v, 1, 5);
        assert_eq!(five.len(), 2);
        assert_eq!(five[0].kind, GutterKind::Note(Kind::Issue), "the top priority first");
        assert!(on_line(&v, 0, 5).is_empty());
        let fold = in_lines(&v, 1, 0..6);
        assert_eq!(fold[0].kind, GutterKind::Note(Kind::Issue), "a fold shows its top item");
        assert_eq!(fold.len(), 3);
    }
}
