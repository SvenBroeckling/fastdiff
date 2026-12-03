//! Ctrl+P: pick a file of the folder or git comparison by fuzzy search.

use std::sync::Arc;

use fastdiff_tree::Status;
use gpui::{
    App, AppContext as _, Context, Entity, ParentElement as _, Styled as _, Task,
    WeakEntity, Window, div, px,
};
use gpui_component::{
    ActiveTheme as _, IndexPath, WindowExt as _, h_flex,
    list::{List, ListDelegate, ListItem, ListState},
};

use super::tree_view::{TreeView, status_style};

/// A file of the comparison.
#[derive(Clone, Debug)]
pub struct FileEntry {
    pub path: String,
    pub status: Status,
}

/// Fuzzy match `query` (lowercase) against `path`: every query character must appear in
/// order. Returns a score (higher is better) and the matched char positions. Matches at the
/// start of a path component or right after the previous match score higher, and so do
/// matches in the file name.
pub fn fuzzy(query: &[char], path: &str) -> Option<(i32, Vec<usize>)> {
    if query.is_empty() {
        return Some((0, Vec::new()));
    }
    let chars: Vec<char> = path.chars().collect();
    let name_start = chars.iter().rposition(|&c| c == '/').map_or(0, |i| i + 1);
    let lower: Vec<char> = chars.iter().map(|c| c.to_lowercase().next().unwrap_or(*c)).collect();
    // Greedy from the end of the file name backwards would miss some; a forward greedy pass that
    // prefers boundary positions is good enough for picking files.
    let mut positions = Vec::with_capacity(query.len());
    let mut from = 0;
    for &q in query {
        let rest = &lower[from..];
        let boundary = rest.iter().enumerate().position(|(i, &c)| {
            let at = from + i;
            c == q && (at == 0 || matches!(chars[at - 1], '/' | '_' | '-' | '.' | ' ') || (chars[at].is_uppercase() && chars[at - 1].is_lowercase()))
        });
        let consecutive = positions.last().map(|&p: &usize| p + 1).filter(|&p| p < lower.len() && lower[p] == q);
        let at = match (consecutive, boundary) {
            (Some(c), _) => c,
            (None, Some(b)) => from + b,
            (None, None) => from + rest.iter().position(|&c| c == q)?,
        };
        positions.push(at);
        from = at + 1;
    }
    let mut score = 0i32;
    for (i, &p) in positions.iter().enumerate() {
        score += 1;
        if p >= name_start {
            score += 2;
        }
        if p == 0 || matches!(chars[p - 1], '/' | '_' | '-' | '.' | ' ') {
            score += 3;
        }
        if i > 0 && positions[i - 1] + 1 == p {
            score += 4;
        }
    }
    score -= (chars.len() as i32) / 16;
    Some((score, positions))
}

pub struct GotoDelegate {
    tree: WeakEntity<TreeView>,
    all: Arc<Vec<FileEntry>>,
    /// Indices into `all` with the matched char positions, best first.
    shown: Vec<(usize, Vec<usize>)>,
    selected: Option<usize>,
}

impl GotoDelegate {
    fn all_shown(all: &[FileEntry]) -> Vec<(usize, Vec<usize>)> {
        // Changed files first, both in tree order.
        let mut v: Vec<(usize, Vec<usize>)> = Vec::with_capacity(all.len());
        v.extend(all.iter().enumerate().filter(|(_, e)| e.status.is_different()).map(|(i, _)| (i, Vec::new())));
        v.extend(all.iter().enumerate().filter(|(_, e)| !e.status.is_different()).map(|(i, _)| (i, Vec::new())));
        v
    }
}

impl ListDelegate for GotoDelegate {
    type Item = ListItem;

    fn perform_search(&mut self, query: &str, window: &mut Window, cx: &mut Context<ListState<Self>>) -> Task<()> {
        let q: Vec<char> = query.to_lowercase().chars().filter(|c| !c.is_whitespace()).collect();
        let all = self.all.clone();
        cx.spawn_in(window, async move |this, cx| {
            let shown = cx
                .background_executor()
                .spawn(async move {
                    if q.is_empty() {
                        return GotoDelegate::all_shown(&all);
                    }
                    let mut hits: Vec<(i32, usize, Vec<usize>)> = all
                        .iter()
                        .enumerate()
                        .filter_map(|(i, e)| {
                            let (mut score, pos) = fuzzy(&q, &e.path)?;
                            if e.status.is_different() {
                                score += 2;
                            }
                            Some((score, i, pos))
                        })
                        .collect();
                    hits.sort_by(|a, b| b.0.cmp(&a.0).then(all[a.1].path.len().cmp(&all[b.1].path.len())));
                    hits.truncate(500);
                    hits.into_iter().map(|(_, i, p)| (i, p)).collect()
                })
                .await;
            let _ = this.update(cx, |state, cx| {
                let d = state.delegate_mut();
                d.shown = shown;
                d.selected = (!d.shown.is_empty()).then_some(0);
                cx.notify();
            });
        })
    }

    fn items_count(&self, _: usize, _: &App) -> usize {
        self.shown.len()
    }

    fn render_item(&mut self, ix: IndexPath, _: &mut Window, cx: &mut Context<ListState<Self>>) -> Option<ListItem> {
        let (i, positions) = self.shown.get(ix.row)?;
        let e = self.all.get(*i)?;
        let theme = cx.theme();
        let (glyph, color) = status_style(e.status, theme);
        let name_color = if e.status.is_different() { color } else { theme.foreground };
        // Path split into runs of matched / unmatched characters, the file name in front.
        let mut runs: Vec<(String, bool)> = Vec::new();
        for (ci, ch) in e.path.chars().enumerate() {
            let hit = positions.contains(&ci);
            match runs.last_mut() {
                Some((s, h)) if *h == hit => s.push(ch),
                _ => runs.push((ch.to_string(), hit)),
            }
        }
        Some(
            ListItem::new(ix.row).selected(self.selected == Some(ix.row)).child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .text_sm()
                    .child(div().w(px(14.0)).flex_none().text_color(color).child(glyph))
                    .child(
                        h_flex().min_w_0().overflow_hidden().whitespace_nowrap().text_color(name_color).children(
                            runs.into_iter().map(|(s, hit)| {
                                let d = div().flex_none().child(s);
                                if hit { d.text_color(theme.primary).font_weight(gpui::FontWeight::BOLD) } else { d }
                            }),
                        ),
                    ),
            ),
        )
    }

    fn set_selected_index(&mut self, ix: Option<IndexPath>, _: &mut Window, cx: &mut Context<ListState<Self>>) {
        self.selected = ix.map(|i| i.row);
        cx.notify();
    }

    /// Enter shows the file; Ctrl+Enter keeps it open in a tab of its own.
    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<ListState<Self>>) {
        let Some(path) = self.selected.and_then(|s| self.shown.get(s)).and_then(|(i, _)| self.all.get(*i)).map(|e| e.path.clone())
        else {
            return;
        };
        window.close_dialog(cx);
        if secondary {
            let _ = self.tree.update(cx, |t, cx| t.keep_open_path(&path, cx));
            return;
        }
        let _ = self.tree.update(cx, |t, cx| t.reveal(path, None, cx));
        if let Some(t) = self.tree.upgrade() {
            t.update(cx, |t, cx| t.focus_file(window, cx));
        }
    }

    fn cancel(&mut self, window: &mut Window, cx: &mut Context<ListState<Self>>) {
        window.close_dialog(cx);
    }
}

pub fn open(tree: Entity<TreeView>, window: &mut Window, cx: &mut App) {
    let all = Arc::new(tree.read(cx).file_entries());
    let shown = GotoDelegate::all_shown(&all);
    let count = all.len();
    let delegate = GotoDelegate { tree: tree.downgrade(), all, selected: (!shown.is_empty()).then_some(0), shown };
    let list = cx.new(|cx| ListState::new(delegate, window, cx).searchable(true));
    let focus = list.clone();
    window.open_dialog(cx, move |dialog, _, _| {
        dialog
            .title(format!("Go to File  ·  {count} files"))
            .w(px(720.0))
            .child(div().h(px(440.0)).child(List::new(&list).search_placeholder("File name or path…  (Ctrl+Enter: new tab)")))
    });
    // After opening: the dialog takes the focus and remembers what had it before.
    focus.update(cx, |l, cx| l.focus(window, cx));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(s: &str) -> Vec<char> {
        s.chars().collect()
    }

    #[test]
    fn fuzzy_prefers_file_names_and_boundaries() {
        assert!(fuzzy(&q("xyz"), "src/main.rs").is_none());
        let (a, pa) = fuzzy(&q("main"), "src/main.rs").unwrap();
        let (b, _) = fuzzy(&q("main"), "docs/m/a/i/n.txt").unwrap();
        assert!(a > b);
        assert_eq!(pa, vec![4, 5, 6, 7]);
        let (c, _) = fuzzy(&q("fv"), "ui/file_view.rs").unwrap();
        let (d, _) = fuzzy(&q("fv"), "ui/fiveview.rs").unwrap();
        assert!(c > d);
    }
}
