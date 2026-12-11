//! Annotations: notes on lines that agents (over MCP) and the user add. They live in a SQLite
//! database shared by all fastdiff processes; this module holds it for the app, lists the
//! notes (Ctrl+Shift+A) and adds them (Ctrl+Shift+M).

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use fastdiff_annotations::{Annotation, Change, Filter, Kind, NewAnnotation, Side, Store};
use gpui::{
    App, AppContext as _, BorrowAppContext as _, Context, Global, Hsla, InteractiveElement as _, KeyDownEvent, ParentElement as _, Styled as _, Task,
    WeakEntity, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme as _, Icon, IndexPath, Selectable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{InputEvent, Textarea, TextareaState},
    list::{List, ListDelegate, ListItem, ListState},
    v_flex,
};

use super::Workspace;

pub struct Notes {
    store: Option<Arc<Store>>,
    /// Bumped on every change; views observe this global and read the notes again.
    pub version: u64,
    db_version: i64,
    /// The note a running tour shows in its card (the strip below the comparison leaves it out).
    pub tour_note: Option<i64>,
}

impl Global for Notes {}

pub fn init(cx: &mut App) {
    let path = fastdiff_annotations::default_path();
    let store = match Store::open(&path) {
        Ok(s) => Some(Arc::new(s)),
        Err(e) => {
            log::warn!("annotations: cannot open {}: {e}", path.display());
            None
        }
    };
    let db_version = store.as_ref().and_then(|s| s.data_version().ok()).unwrap_or(0);
    cx.set_global(Notes { store, version: 0, db_version, tour_note: None });
}

pub fn store(cx: &App) -> Option<Arc<Store>> {
    cx.try_global::<Notes>().and_then(|n| n.store.clone())
}

/// The project a file belongs to: the work tree of its git repository, else its folder. Topics
/// (and so tours) are per project, so "explain" in one repository leaves another one alone.
pub fn project_root(path: &std::path::Path) -> std::path::PathBuf {
    let dir = if path.is_dir() { path } else { path.parent().unwrap_or(path) };
    let root = fastdiff_git::Repo::discover(dir).ok().and_then(|r| r.workdir()).unwrap_or_else(|| dir.to_path_buf());
    fastdiff_annotations::normalize_path(&root).unwrap_or(root)
}

/// The note the tour card shows now, or None.
pub fn set_tour_note(id: Option<i64>, cx: &mut App) {
    if cx.try_global::<Notes>().is_some_and(|n| n.tour_note != id) {
        cx.update_global::<Notes, _>(|n, _| n.tour_note = id);
    }
}

pub fn tour_note(cx: &App) -> Option<i64> {
    cx.try_global::<Notes>().and_then(|n| n.tour_note)
}

/// Tell the views that annotations changed.
pub fn changed(cx: &mut App) {
    if cx.has_global::<Notes>() {
        cx.update_global::<Notes, _>(|n, _| n.version += 1);
    }
}

/// Notice notes written by other fastdiff processes (cheap: one pragma).
pub fn poll(cx: &mut App) {
    let Some(store) = store(cx) else { return };
    let Ok(v) = store.data_version() else { return };
    if cx.global::<Notes>().db_version != v {
        cx.update_global::<Notes, _>(|n, _| {
            n.db_version = v;
            n.version += 1;
        });
    }
}

pub fn kind_color(kind: Kind, cx: &App) -> Hsla {
    let theme = cx.theme();
    match kind {
        Kind::Issue => theme.red,
        Kind::Question => theme.yellow,
        Kind::Suggestion => theme.green,
        Kind::Explanation | Kind::Note => theme.blue,
    }
}

/// The first sentence (or line) of a note: what shows next to the line.
pub fn gist(body: &str) -> String {
    let first = body.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    let end = first
        .char_indices()
        .find(|&(i, c)| matches!(c, '.' | '!' | '?') && first[i + c.len_utf8()..].starts_with(' '))
        .map_or(first.len(), |(i, c)| i + c.len_utf8());
    first[..end].to_string()
}

/// `path` for lists: its project's folder name and the path inside it
/// (`fastdiff › crates/app/src/main.rs`), else relative to the home directory.
fn short(path: &Path) -> String {
    use std::collections::HashMap;
    use std::sync::{LazyLock, Mutex};
    // Rows repaint often; the project of a folder is looked up once.
    static ROOTS: LazyLock<Mutex<HashMap<std::path::PathBuf, std::path::PathBuf>>> = LazyLock::new(Default::default);
    let Some(dir) = path.parent() else { return crate::config::display_path(path) };
    let root = {
        let mut roots = ROOTS.lock().unwrap_or_else(|e| e.into_inner());
        roots.entry(dir.to_path_buf()).or_insert_with(|| project_root(path)).clone()
    };
    match (path.strip_prefix(&root), root.file_name()) {
        (Ok(rel), Some(name)) if !rel.as_os_str().is_empty() => format!("{} › {}", name.to_string_lossy(), rel.display()),
        _ => crate::config::display_path(path),
    }
}

// --- List (Ctrl+Shift+A) ---------------------------------------------------------------------

pub struct NotesDelegate {
    workspace: WeakEntity<Workspace>,
    all: Vec<Annotation>,
    shown: Vec<usize>,
    selected: Option<usize>,
}

impl ListDelegate for NotesDelegate {
    type Item = ListItem;

    fn perform_search(&mut self, query: &str, _: &mut Window, cx: &mut Context<ListState<Self>>) -> Task<()> {
        let words: Vec<String> = query.to_lowercase().split_whitespace().map(str::to_string).collect();
        self.shown = (0..self.all.len())
            .filter(|&i| {
                let a = &self.all[i];
                let hay = format!(
                    "{} {} {} {} {} {}",
                    a.path.display(),
                    a.body,
                    a.kind,
                    a.author,
                    a.topic.as_deref().unwrap_or(""),
                    if a.resolved { "resolved" } else { "" }
                )
                .to_lowercase();
                words.iter().all(|w| hay.contains(w))
            })
            .collect();
        self.selected = (!self.shown.is_empty()).then_some(0);
        cx.notify();
        Task::ready(())
    }

    fn items_count(&self, _: usize, _: &App) -> usize {
        self.shown.len()
    }

    fn render_item(&mut self, ix: IndexPath, _: &mut Window, cx: &mut Context<ListState<Self>>) -> Option<ListItem> {
        let a = self.all.get(*self.shown.get(ix.row)?)?;
        let color = kind_color(a.kind, cx);
        let theme = cx.theme();
        let name = a.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let lines = if a.end_line > a.line { format!("{}–{}", a.line, a.end_line) } else { a.line.to_string() };
        let side = match a.side {
            Some(Side::Old) => " (old)",
            _ => "",
        };
        Some(
            ListItem::new(ix.row).selected(self.selected == Some(ix.row)).child(
                v_flex()
                    .w_full()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .gap_2()
                            .text_sm()
                            .child(div().w(px(84.0)).flex_none().text_color(color).child(a.kind.to_string()))
                            .child(div().flex_none().child(format!("{name}:{lines}{side}")))
                            .child(div().min_w_0().truncate().text_color(theme.muted_foreground).child(gist(&a.body)))
                            .when(a.resolved, |el| el.line_through()),
                    )
                    .child(
                        div()
                            .pl(px(92.0))
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .truncate()
                            .child(format!(
                                "{} · {}{}{}",
                                short(&a.path),
                                a.author,
                                a.topic.as_ref().map(|t| format!(" · {t}")).unwrap_or_default(),
                                a.step.map(|n| format!(" · step {n}")).unwrap_or_default()
                            )),
                    ),
            ),
        )
    }

    fn set_selected_index(&mut self, ix: Option<IndexPath>, _: &mut Window, cx: &mut Context<ListState<Self>>) {
        self.selected = ix.map(|i| i.row);
        cx.notify();
    }

    /// Enter shows the note's line; Ctrl+Enter in a tab of its own.
    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<ListState<Self>>) {
        let Some(a) = self.selected.and_then(|s| self.shown.get(s)).and_then(|&i| self.all.get(i)).cloned() else {
            return;
        };
        window.close_dialog(cx);
        let _ = self.workspace.update(cx, |w, cx| w.goto_annotation(&a, secondary, window, cx));
    }

    fn cancel(&mut self, window: &mut Window, cx: &mut Context<ListState<Self>>) {
        window.close_dialog(cx);
    }
}

/// Ctrl+Shift+A: all notes, those of the open comparisons first.
pub fn open_list(workspace: WeakEntity<Workspace>, near: Vec<PathBuf>, window: &mut Window, cx: &mut App) {
    let Some(store) = store(cx) else {
        window.push_notification("The annotation database is not available.", cx);
        return;
    };
    let mut all = store.list(&Filter { include_resolved: true, ..Default::default() }).unwrap_or_default();
    // Unresolved before resolved; notes below the open comparisons' folders first.
    all.sort_by_key(|a| (a.resolved, !near.iter().any(|d| a.path.starts_with(d))));
    let count = all.len();
    let delegate = NotesDelegate { workspace, shown: (0..all.len()).collect(), all, selected: Some(0) };
    let list = cx.new(|cx| ListState::new(delegate, window, cx).searchable(true));
    let focus = list.clone();
    window.open_dialog(cx, move |dialog, _, _| {
        dialog
            .title(format!("Annotations  ·  {count}"))
            .w(px(900.0))
            .child(
                div()
                    .h(px(460.0))
                    .child(List::new(&list).search_placeholder("Filter by file, text, kind, author, topic…  (Ctrl+Enter: new tab)")),
            )
    });
    focus.update(cx, |l, cx| l.focus(window, cx));
}

// --- Annotate a line (Ctrl+Shift+M) -----------------------------------------------------------

/// Where a new note goes: the file, side and lines under the cursor.
#[derive(Clone)]
pub struct Target {
    /// The comparison of the view (key and label); stored when a note is saved.
    pub comparison: (fastdiff_annotations::ComparisonKey, String),
    pub path: PathBuf,
    pub side: Option<Side>,
    /// 1-based.
    pub line: u32,
    pub end_line: u32,
    pub anchor: String,
    /// The notes already on these lines.
    pub existing: Vec<Annotation>,
}

/// The kinds the user picks from when adding a note, in menu order.
pub const ADD_KINDS: [Kind; 5] = [Kind::Note, Kind::Question, Kind::Explanation, Kind::Issue, Kind::Suggestion];

/// A kind's name for menus and buttons: "Question".
pub fn kind_label(kind: Kind) -> &'static str {
    match kind {
        Kind::Note => "Note",
        Kind::Question => "Question",
        Kind::Explanation => "Explanation",
        Kind::Issue => "Issue",
        Kind::Suggestion => "Suggestion",
    }
}

/// The add dialog for `target`, with `kind` chosen (the user can pick another one).
pub fn open_add(target: Target, kind: Kind, window: &mut Window, cx: &mut App) {
    let Some(store) = store(cx) else {
        window.push_notification("The annotation database is not available.", cx);
        return;
    };
    let kind = Rc::new(Cell::new(kind));
    let input = cx.new(|cx| TextareaState::new(window, cx).rows(4).placeholder("Text…  (Ctrl+Enter saves)"));
    let save = {
        let (input, target, store, kind) = (input.clone(), target.clone(), store.clone(), kind.clone());
        move |cx: &mut App| {
            let body = input.read(cx).value().trim().to_string();
            if body.is_empty() {
                return;
            }
            let comparison = match store.comparison(&target.comparison.0, &target.comparison.1) {
                Ok(c) => c.id,
                Err(e) => {
                    log::warn!("annotation: {e}");
                    return;
                }
            };
            let new = NewAnnotation {
                comparison,
                path: target.path.clone(),
                side: target.side,
                line: target.line,
                end_line: Some(target.end_line),
                anchor: target.anchor.clone(),
                body,
                kind: kind.get(),
                author: "you".into(),
                topic: None,
                step: None,
            };
            if let Err(e) = store.add(new) {
                log::warn!("annotation: {e}");
            }
            changed(cx);
        }
    };
    let save_key = save.clone();
    window
        .subscribe(&input, cx, move |_, ev: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { secondary: true, .. } = ev {
                save_key(cx);
                window.close_dialog(cx);
            }
        })
        .detach();
    let where_ = format!(
        "{}:{}{}",
        short(&target.path),
        target.line,
        if target.end_line > target.line { format!("–{}", target.end_line) } else { String::new() }
    );
    let focus = input.clone();
    window.open_dialog(cx, move |dialog, _, cx| {
        let save = save.clone();
        let theme = cx.theme().clone();
        let current = kind.get();
        // The kind: one button each; Alt+1…5 pick it from the keyboard (the text field keeps
        // the focus: Tab indents there).
        let kinds = h_flex().gap_1().children(ADD_KINDS.into_iter().enumerate().map(|(i, k)| {
            let kind = kind.clone();
            Button::new(("kind", k as usize))
                .label(kind_label(k))
                .tooltip(format!("Alt+{}", i + 1))
                .small()
                .ghost()
                .selected(k == current)
                .icon(Icon::empty().path(super::gutter::GutterKind::Note(k).icon()).text_color(kind_color(k, cx)))
                .on_click(move |_, window, _| {
                    kind.set(k);
                    window.refresh();
                })
        }));
        let existing = target.existing.iter().map(|a| {
            let (id, store, resolved) = (a.id, store.clone(), a.resolved);
            let store2 = store.clone();
            h_flex()
                .gap_2()
                .items_start()
                .text_sm()
                .child(div().w(px(84.0)).flex_none().text_color(kind_color(a.kind, cx)).child(a.kind.to_string()))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(div().when(resolved, |el| el.line_through()).child(a.body.clone()))
                        .child(div().text_xs().text_color(theme.muted_foreground).child(a.author.clone())),
                )
                .child(
                    Button::new(("resolve", id as usize))
                        .label(if resolved { "Reopen" } else { "Resolve" })
                        .xsmall()
                        .ghost()
                        .on_click(move |_, window, cx| {
                            let _ = store.update(id, Change { resolved: Some(!resolved), ..Default::default() });
                            changed(cx);
                            window.close_dialog(cx);
                        }),
                )
                .child(Button::new(("delete", id as usize)).label("Delete").xsmall().ghost().on_click(move |_, window, cx| {
                    let _ = store2.delete(id);
                    changed(cx);
                    window.close_dialog(cx);
                }))
        });
        dialog
            .title("Annotate")
            .w(px(640.0))
            .child(
                v_flex()
                    .gap_3()
                    .capture_key_down({
                        let kind = kind.clone();
                        move |ev: &KeyDownEvent, window, cx| {
                            let m = &ev.keystroke.modifiers;
                            if !m.alt || m.control || m.shift || m.platform {
                                return;
                            }
                            let pick = ev.keystroke.key.parse::<usize>().ok().and_then(|n| ADD_KINDS.get(n.wrapping_sub(1)));
                            if let Some(&k) = pick {
                                kind.set(k);
                                window.refresh();
                                cx.stop_propagation();
                            }
                        }
                    })
                    .children(existing)
                    .child(kinds)
                    .child(Textarea::new(&input))
                    .child(div().text_xs().text_color(theme.muted_foreground).child(format!("{where_}  ·  Alt+1…5 picks the kind"))),
            )
            .footer(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap_2()
                    .child(Button::new("cancel").label("Cancel").on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(Button::new("save").label(format!("Add {}", kind_label(current))).primary().on_click(move |_, window, cx| {
                        save(cx);
                        window.close_dialog(cx);
                    })),
            )
    });
    focus.update(cx, |s, cx| s.focus(window, cx));
}

#[cfg(test)]
mod tests {
    #[test]
    fn gist_is_the_first_sentence() {
        assert_eq!(super::gist("Off by one. The loop ends at len."), "Off by one.");
        assert_eq!(super::gist("\nv1.2 is used here\nmore"), "v1.2 is used here");
        assert_eq!(super::gist("Why? Because."), "Why?");
    }
}
