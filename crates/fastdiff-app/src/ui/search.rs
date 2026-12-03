//! Text search in a file comparison: matching, and the Ctrl+F dialog that lists all matches.
//! The vim find bar (`/`, `?`) and `*`/`#` live in the file view and use the same matching.

use std::ops::Range;
use std::sync::Arc;

use fastdiff_core::TextFile;
use gpui::{
    App, AppContext as _, Context, Entity, IntoElement, ParentElement as _, Styled as _, Task,
    WeakEntity, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme as _, IndexPath, WindowExt as _, h_flex,
    list::{List, ListDelegate, ListItem, ListState},
};
use regex::Regex;

use super::file_view::FileDiffView;

/// Stop collecting after this many matches (the rest is not highlighted or listed).
pub const MAX_MATCHES: usize = 100_000;

/// One match: pane, 0-based line and byte range in that line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Match {
    pub pane: usize,
    pub line: u32,
    pub range: Range<usize>,
}

impl Match {
    fn key(&self) -> (usize, u32, usize, usize) {
        (self.pane, self.line, self.range.start, self.range.end)
    }
}

impl Ord for Match {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.key().cmp(&other.key())
    }
}

impl PartialOrd for Match {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// How a query is turned into a pattern.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pattern {
    /// Plain text (Ctrl+F).
    Literal,
    /// A regular expression (vim `/` and `?`); falls back to plain text when it does not parse.
    Regex,
    /// A whole word, case-sensitive (vim `*` and `#`).
    Word,
}

/// Compile `query`. Smart case: case-insensitive unless the query has an uppercase letter
/// (whole-word searches are always case-sensitive, like vim's `*`).
pub fn compile(query: &str, pattern: Pattern) -> Option<Regex> {
    if query.is_empty() {
        return None;
    }
    let insensitive = pattern != Pattern::Word && !query.chars().any(char::is_uppercase);
    let body = match pattern {
        Pattern::Literal => regex::escape(query),
        Pattern::Word => format!(r"\b{}\b", regex::escape(query)),
        Pattern::Regex => {
            if Regex::new(query).is_ok() {
                query.to_string()
            } else {
                regex::escape(query)
            }
        }
    };
    regex::RegexBuilder::new(&body).case_insensitive(insensitive).build().ok()
}

/// All non-empty matches of `re` in `files`, sorted by pane, line and position.
pub fn find_all(files: &[Arc<TextFile>], re: &Regex) -> Vec<Match> {
    let mut out = Vec::new();
    for (pane, f) in files.iter().enumerate() {
        if f.is_binary() {
            continue;
        }
        for line in 0..f.line_count() {
            for m in re.find_iter(f.line(line)) {
                if m.start() == m.end() {
                    continue;
                }
                out.push(Match { pane, line, range: m.range() });
                if out.len() >= MAX_MATCHES {
                    return out;
                }
            }
        }
    }
    out
}

/// The matches on `line` of `pane` (`matches` sorted as `find_all` returns them).
pub fn on_line(matches: &[Match], pane: usize, line: u32) -> &[Match] {
    let start = matches.partition_point(|m| (m.pane, m.line) < (pane, line));
    let end = start + matches[start..].partition_point(|m| (m.pane, m.line) == (pane, line));
    &matches[start..end]
}

/// The search a file view shows: highlighted matches and the one the cursor is on.
#[derive(Clone)]
pub struct Search {
    pub query: String,
    pub matches: Arc<Vec<Match>>,
    /// Direction of `/` (false) or `?` (true); `n` follows it, `N` goes the other way.
    pub backward: bool,
}

impl Search {
    pub fn new(query: &str, pattern: Pattern, files: &[Arc<TextFile>], backward: bool) -> Option<Self> {
        let regex = compile(query, pattern)?;
        let matches = Arc::new(find_all(files, &regex));
        Some(Self { query: query.to_string(), matches, backward })
    }
}

// ---------------------------------------------------------------------------------------------
// The Ctrl+F dialog.

pub struct FindDelegate {
    view: WeakEntity<FileDiffView>,
    files: Vec<Arc<TextFile>>,
    /// Short pane names shown in front of each match.
    panes: Vec<String>,
    query: String,
    matches: Arc<Vec<Match>>,
    selected: Option<usize>,
}

impl ListDelegate for FindDelegate {
    type Item = ListItem;

    fn perform_search(&mut self, query: &str, window: &mut Window, cx: &mut Context<ListState<Self>>) -> Task<()> {
        self.query = query.to_string();
        let files = self.files.clone();
        let q = query.to_string();
        cx.spawn_in(window, async move |this, cx| {
            let found = cx
                .background_executor()
                .spawn(async move { compile(&q, Pattern::Literal).map(|re| find_all(&files, &re)).unwrap_or_default() })
                .await;
            let _ = this.update(cx, |state, cx| {
                let d = state.delegate_mut();
                d.matches = Arc::new(found);
                d.selected = (!d.matches.is_empty()).then_some(0);
                cx.notify();
            });
        })
    }

    fn items_count(&self, _: usize, _: &App) -> usize {
        self.matches.len().min(5000)
    }

    fn render_item(&mut self, ix: IndexPath, _: &mut Window, cx: &mut Context<ListState<Self>>) -> Option<ListItem> {
        let m = self.matches.get(ix.row)?;
        let theme = cx.theme();
        let text = self.files[m.pane].line(m.line);
        // Some text before the match, the match, and the rest, on char boundaries.
        let mut from = m.range.start.saturating_sub(48);
        while !text.is_char_boundary(from) {
            from -= 1;
        }
        let mut to = (m.range.end + 120).min(text.len());
        while !text.is_char_boundary(to) {
            to += 1;
        }
        let before = format!("{}{}", if from > 0 { "…" } else { "" }, text[from..m.range.start].trim_start());
        let hit = text[m.range.clone()].to_string();
        let after = text[m.range.end..to].to_string();
        Some(
            ListItem::new(ix.row).selected(self.selected == Some(ix.row)).child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .text_sm()
                    .child(
                        div()
                            .w(px(64.0))
                            .flex_none()
                            .text_color(theme.muted_foreground)
                            .child(format!("{} {}", self.panes.get(m.pane).cloned().unwrap_or_default(), m.line + 1)),
                    )
                    .child(
                        h_flex()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .font_family(theme.mono_font_family.clone())
                            .child(div().flex_none().child(before))
                            .child(div().flex_none().bg(theme.yellow.opacity(0.35)).rounded_sm().child(hit))
                            .child(div().truncate().child(after)),
                    ),
            ),
        )
    }

    fn render_empty(&mut self, _: &mut Window, cx: &mut Context<ListState<Self>>) -> impl IntoElement {
        div()
            .p_4()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .child(if self.query.is_empty() { "Type to search both files." } else { "No matches." })
            .when(self.matches.len() >= MAX_MATCHES, |el| el.child(" (stopped at 100 000)"))
    }

    fn set_selected_index(&mut self, ix: Option<IndexPath>, _: &mut Window, cx: &mut Context<ListState<Self>>) {
        self.selected = ix.map(|i| i.row);
        cx.notify();
    }

    /// Enter jumps to the match; Ctrl+Enter opens the file at the match in a new tab (files of
    /// a folder or git comparison).
    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<ListState<Self>>) {
        let Some(m) = self.selected.and_then(|i| self.matches.get(i)).cloned() else { return };
        let (query, matches) = (self.query.clone(), self.matches.clone());
        window.close_dialog(cx);
        let Some(v) = self.view.upgrade() else { return };
        let path = v.read(cx).file_path().map(str::to_string);
        v.update(cx, |v, cx| {
            v.set_search_results(&query, Pattern::Literal, matches, cx);
            v.focus_view(window, cx);
            match path.filter(|_| secondary) {
                Some(path) => window.dispatch_action(Box::new(super::actions::OpenTabAt { path, pane: m.pane, line: m.line }), cx),
                None => v.goto_match(&m, cx),
            }
        });
    }

    fn cancel(&mut self, window: &mut Window, cx: &mut Context<ListState<Self>>) {
        window.close_dialog(cx);
    }
}

/// Open the find dialog for `view`, prefilled with its current search.
pub fn open(view: Entity<FileDiffView>, window: &mut Window, cx: &mut App) {
    let Some((files, panes, query)) = view.read(cx).search_seed() else {
        return;
    };
    let delegate = FindDelegate {
        view: view.downgrade(),
        files,
        panes,
        query: String::new(),
        matches: Arc::new(Vec::new()),
        selected: None,
    };
    let list = cx.new(|cx| ListState::new(delegate, window, cx).searchable(true));
    list.update(cx, |l, cx| {
        if !query.is_empty() {
            l.set_query(&query, window, cx);
        }
    });
    let focus = list.clone();
    window.open_dialog(cx, move |dialog, _, _| {
        dialog
            .title("Find in Files")
            .w(px(820.0))
            .child(div().h(px(460.0)).child(List::new(&list).search_placeholder("Find text…  (Enter jumps to the match, Ctrl+Enter opens a new tab)")))
    });
    // After opening: the dialog takes the focus and remembers what had it before.
    focus.update(cx, |l, cx| l.focus(window, cx));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(texts: &[&str]) -> Vec<Arc<TextFile>> {
        texts.iter().map(|t| Arc::new(TextFile::from_string(t.to_string()))).collect()
    }

    #[test]
    fn smart_case_and_lines() {
        let f = files(&["Foo bar\nfoo\n", "x foo\n"]);
        let re = compile("foo", Pattern::Literal).unwrap();
        let m = find_all(&f, &re);
        assert_eq!(m.len(), 3);
        assert_eq!(m[2], Match { pane: 1, line: 0, range: 2..5 });
        let re = compile("Foo", Pattern::Literal).unwrap();
        assert_eq!(find_all(&f, &re).len(), 1);
        assert_eq!(on_line(&m, 0, 1).len(), 1);
        assert!(on_line(&m, 1, 3).is_empty());
    }

    #[test]
    fn word_and_regex() {
        let f = files(&["food foo foo_bar\n"]);
        assert_eq!(find_all(&f, &compile("foo", Pattern::Word).unwrap()).len(), 1);
        assert_eq!(find_all(&f, &compile("fo+d", Pattern::Regex).unwrap()).len(), 1);
        // Invalid regex: searched as text.
        assert!(compile("foo(", Pattern::Regex).is_some());
    }
}
