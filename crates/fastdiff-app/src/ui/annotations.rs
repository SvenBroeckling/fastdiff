//! Annotations: notes on lines that agents (over MCP) and the user add. They live in a SQLite
//! database shared by all fastdiff processes; this module holds it for the app, lists the
//! notes (Ctrl+Shift+A) and adds them (Ctrl+Shift+M).

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use fastdiff_annotations::review::YOU;
use fastdiff_annotations::{Annotation, Change, ComparisonKey, Filter, Kind, NewAnnotation, Side, Store};
use gpui::{
    App, AppContext as _, BorrowAppContext as _, Context, Entity, Global, Hsla, InteractiveElement as _, KeyDownEvent, ParentElement as _, Styled as _, Task,
    WeakEntity, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme as _, Icon, IndexPath, Selectable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    input::{InputEvent, Textarea, TextareaState},
    list::{List, ListDelegate, ListItem, ListState},
    menu::{DropdownMenu as _, PopupMenu, PopupMenuItem},
    v_flex,
};

use super::Workspace;
use super::actions::{ClearAgentNotes, ClearComparisonNotes, ClearResolvedNotes};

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

/// The comparison of the active tab (key and label), if a comparison is open.
pub fn active_comparison(ws: &Workspace, cx: &App) -> Option<(ComparisonKey, String)> {
    if let Some(t) = ws.active_tree() {
        let r = t.read(cx).review.read(cx);
        return Some((r.key.clone(), r.label.clone()));
    }
    ws.active_file_view(cx).map(|f| f.read(cx).comparison(cx))
}

/// Which notes the list shows.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// The notes of the active comparison.
    Comparison,
    All,
}

pub struct NotesDelegate {
    workspace: WeakEntity<Workspace>,
    store: Arc<Store>,
    /// The active comparison: its id (None while it has no notes) and label.
    current: Option<(Option<String>, String)>,
    near: Vec<PathBuf>,
    /// Comparison id: label.
    labels: HashMap<String, String>,
    all: Vec<Annotation>,
    shown: Vec<usize>,
    selected: Option<usize>,
    words: Vec<String>,
    scope: Scope,
    author: Option<String>,
    topic: Option<String>,
    /// Marked notes (ids): the commands act on these, else on the selected note.
    marked: HashSet<i64>,
}

impl NotesDelegate {
    /// Read the notes again and filter them.
    fn reload(&mut self) {
        let mut all = self.store.list(&Filter { include_resolved: true, ..Default::default() }).unwrap_or_default();
        // Unresolved before resolved; notes below the open comparisons' folders first.
        all.sort_by_key(|a| (a.resolved, !self.near.iter().any(|d| a.path.starts_with(d))));
        self.all = all;
        self.labels = self.store.comparisons().unwrap_or_default().into_iter().map(|c| (c.id, c.label)).collect();
        let ids: HashSet<i64> = self.all.iter().map(|a| a.id).collect();
        self.marked.retain(|id| ids.contains(id));
        self.refilter();
    }

    fn current_id(&self) -> Option<&str> {
        self.current.as_ref().and_then(|(id, _)| id.as_deref())
    }

    fn in_scope(&self, a: &Annotation) -> bool {
        self.scope == Scope::All || self.current_id() == Some(a.comparison.as_str())
    }

    fn refilter(&mut self) {
        let shown: Vec<usize> = (0..self.all.len())
            .filter(|&i| {
                let a = &self.all[i];
                if !self.in_scope(a) || self.author.as_ref().is_some_and(|x| x != &a.author) || self.topic.is_some() && a.topic != self.topic {
                    return false;
                }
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
                self.words.iter().all(|w| hay.contains(w))
            })
            .collect();
        self.selected = (!shown.is_empty()).then(|| self.selected.unwrap_or(0).min(shown.len() - 1));
        self.shown = shown;
    }

    /// Authors (or topics) of the notes in scope, for the filter menus.
    fn values(&self, f: impl Fn(&Annotation) -> Option<&String>) -> Vec<String> {
        let mut v: Vec<String> = self.all.iter().filter(|a| self.in_scope(a)).filter_map(|a| f(a).cloned()).collect();
        v.sort();
        v.dedup();
        v
    }

    /// The marked notes that are shown, else the selected one.
    fn targets(&self) -> Vec<Annotation> {
        let marked: Vec<Annotation> = self.shown.iter().map(|&i| &self.all[i]).filter(|a| self.marked.contains(&a.id)).cloned().collect();
        if !marked.is_empty() {
            return marked;
        }
        self.selected.and_then(|s| self.shown.get(s)).map(|&i| vec![self.all[i].clone()]).unwrap_or_default()
    }

    fn toggle_mark(&mut self) {
        if let Some(a) = self.selected.and_then(|s| self.shown.get(s)).map(|&i| self.all[i].id)
            && !self.marked.remove(&a)
        {
            self.marked.insert(a);
        }
    }

    fn mark_all(&mut self) {
        let ids: Vec<i64> = self.shown.iter().map(|&i| self.all[i].id).collect();
        if ids.iter().all(|id| self.marked.contains(id)) {
            self.marked.clear();
        } else {
            self.marked.extend(ids);
        }
    }

    /// Resolve the targets, or reopen them when all are resolved.
    fn resolve(&mut self, cx: &mut App) {
        let targets = self.targets();
        let reopen = !targets.is_empty() && targets.iter().all(|a| a.resolved);
        for a in &targets {
            let _ = self.store.update(a.id, Change { resolved: Some(!reopen), ..Default::default() });
        }
        self.reload();
        changed(cx);
    }

    fn delete(&mut self, ids: &[i64], cx: &mut App) {
        for &id in ids {
            let _ = self.store.delete(id);
        }
        self.reload();
        changed(cx);
    }
}

impl ListDelegate for NotesDelegate {
    type Item = ListItem;

    fn perform_search(&mut self, query: &str, _: &mut Window, cx: &mut Context<ListState<Self>>) -> Task<()> {
        self.words = query.to_lowercase().split_whitespace().map(str::to_string).collect();
        self.selected = None;
        self.refilter();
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
        let id = a.id;
        let comparison = match self.scope {
            Scope::All => format!(" · {}", self.labels.get(&a.comparison).map_or(a.comparison.as_str(), String::as_str)),
            Scope::Comparison => String::new(),
        };
        Some(
            ListItem::new(ix.row).selected(self.selected == Some(ix.row)).child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_start()
                    .child(Checkbox::new(("mark", id as usize)).checked(self.marked.contains(&id)).on_click(cx.listener(move |l, on: &bool, _, cx| {
                        let d = l.delegate_mut();
                        if *on {
                            d.marked.insert(id);
                        } else {
                            d.marked.remove(&id);
                        }
                        cx.notify();
                    })))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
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
                                        "{} · {}{}{}{comparison}",
                                        short(&a.path),
                                        a.author,
                                        a.topic.as_ref().map(|t| format!(" · {t}")).unwrap_or_default(),
                                        a.step.map(|n| format!(" · step {n}")).unwrap_or_default()
                                    )),
                            ),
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

/// Delete `ids` from the list after asking (one note goes without asking).
fn delete_marked(list: Entity<ListState<NotesDelegate>>, window: &mut Window, cx: &mut App) {
    let ids: Vec<i64> = list.read(cx).delegate().targets().iter().map(|a| a.id).collect();
    match ids.len() {
        0 => {}
        1 => list.update(cx, |l, cx| {
            l.delegate_mut().delete(&ids, cx);
            cx.notify();
        }),
        n => window.open_alert_dialog(cx, move |d, _, _| {
            let (list, ids) = (list.clone(), ids.clone());
            d.confirm().title(format!("Delete {n} notes?")).description("The marked notes are deleted. This cannot be undone.").on_ok(move |_, _, cx| {
                list.update(cx, |l, cx| {
                    l.delegate_mut().delete(&ids, cx);
                    cx.notify();
                });
                true
            })
        }),
    }
}

/// Ctrl+Shift+A: the notes of the active comparison (`current`), or of all comparisons.
pub fn open_list(workspace: WeakEntity<Workspace>, current: Option<(ComparisonKey, String)>, near: Vec<PathBuf>, window: &mut Window, cx: &mut App) {
    let Some(store) = store(cx) else {
        window.push_notification("The annotation database is not available.", cx);
        return;
    };
    let current = current.map(|(key, label)| (store.find_comparison(&key).ok().flatten().map(|c| c.id), label));
    let mut delegate = NotesDelegate {
        workspace,
        store,
        scope: if current.is_some() { Scope::Comparison } else { Scope::All },
        current,
        near,
        labels: HashMap::new(),
        all: Vec::new(),
        shown: Vec::new(),
        selected: Some(0),
        words: Vec::new(),
        author: None,
        topic: None,
        marked: HashSet::new(),
    };
    delegate.reload();
    let list = cx.new(|cx| ListState::new(delegate, window, cx).searchable(true));
    let focus = list.clone();
    window.open_dialog(cx, move |dialog, _, cx| {
        let d = list.read(cx).delegate();
        let (scope, author, topic) = (d.scope, d.author.clone(), d.topic.clone());
        let current_label = d.current.as_ref().map(|(_, l)| l.clone());
        let (authors, topics) = (d.values(|a| Some(&a.author)), d.values(|a| a.topic.as_ref()));
        // Marks hidden by a filter don't count: the commands leave those notes alone.
        let (count, marked) = (d.shown.len(), d.shown.iter().filter(|&&i| d.marked.contains(&d.all[i].id)).count());
        let targets = d.targets();
        let reopen = !targets.is_empty() && targets.iter().all(|a| a.resolved);
        let set = |list: &Entity<ListState<NotesDelegate>>, f: Box<dyn Fn(&mut NotesDelegate)>| {
            let list = list.clone();
            move |cx: &mut App| {
                list.update(cx, |l, cx| {
                    f(l.delegate_mut());
                    l.delegate_mut().refilter();
                    cx.notify();
                })
            }
        };
        let scope_button = |id: &'static str, label: String, s: Scope| {
            let go = set(&list, Box::new(move |d| d.scope = s));
            Button::new(id).label(label).xsmall().ghost().selected(scope == s).on_click(move |_, _, cx| go(cx))
        };
        let filter_menu = |id: &'static str, what: &'static str, current: Option<String>, values: Vec<String>, topic: bool| {
            let list = list.clone();
            Button::new(id)
                .label(format!("{what}: {}", current.clone().unwrap_or_else(|| "any".into())))
                .xsmall()
                .ghost()
                .dropdown_caret(true)
                .dropdown_menu(move |mut menu: PopupMenu, _, _| {
                    for v in std::iter::once(None).chain(values.iter().cloned().map(Some)) {
                        let list = list.clone();
                        let checked = v == current;
                        let label = v.clone().unwrap_or_else(|| "Any".into());
                        menu = menu.item(PopupMenuItem::new(label).checked(checked).on_click(move |_, _, cx| {
                            list.update(cx, |l, cx| {
                                let d = l.delegate_mut();
                                if topic {
                                    d.topic = v.clone();
                                } else {
                                    d.author = v.clone();
                                }
                                d.refilter();
                                cx.notify();
                            })
                        }));
                    }
                    menu
                })
        };
        let filters = h_flex()
            .gap_1()
            .items_center()
            .when_some(current_label, |el, label| el.child(scope_button("scope-cmp", format!("This Comparison ({label})"), Scope::Comparison)))
            .child(scope_button("scope-all", "All Comparisons".into(), Scope::All))
            .child(div().w(px(12.0)))
            .child(filter_menu("filter-author", "Author", author, authors, false))
            .child(filter_menu("filter-topic", "Topic", topic, topics, true));
        let (l1, l2) = (list.clone(), list.clone());
        let keys = list.clone();
        let clear = Button::new("clear").label("Clear").xsmall().ghost().dropdown_caret(true).dropdown_menu(|menu: PopupMenu, _, _| {
            menu.item(PopupMenuItem::new("Clear Notes of This Comparison…").on_click(|_, window, cx| {
                window.close_dialog(cx);
                window.dispatch_action(Box::new(ClearComparisonNotes), cx);
            }))
            .item(PopupMenuItem::new("Clear Resolved Notes…").on_click(|_, window, cx| {
                window.close_dialog(cx);
                window.dispatch_action(Box::new(ClearResolvedNotes), cx);
            }))
            .item(PopupMenuItem::new("Clear Agent Notes…").on_click(|_, window, cx| {
                window.close_dialog(cx);
                window.dispatch_action(Box::new(ClearAgentNotes), cx);
            }))
        });
        dialog
            .title(format!("Annotations  ·  {count}{}", if marked > 0 { format!("  ·  {marked} marked") } else { String::new() }))
            .w(px(900.0))
            .child(
                v_flex()
                    .gap_2()
                    .capture_key_down(move |ev: &KeyDownEvent, window, cx| {
                        let m = &ev.keystroke.modifiers;
                        if !m.alt || m.control || m.shift || m.platform {
                            return;
                        }
                        match ev.keystroke.key.as_str() {
                            "m" => keys.update(cx, |l, cx| {
                                l.delegate_mut().toggle_mark();
                                cx.notify();
                            }),
                            "a" => keys.update(cx, |l, cx| {
                                l.delegate_mut().mark_all();
                                cx.notify();
                            }),
                            "s" => keys.update(cx, |l, cx| {
                                l.delegate_mut().resolve(cx);
                                cx.notify();
                            }),
                            "d" => delete_marked(keys.clone(), window, cx),
                            "c" => keys.update(cx, |l, cx| {
                                let d = l.delegate_mut();
                                d.scope = if d.scope == Scope::All && d.current.is_some() { Scope::Comparison } else { Scope::All };
                                d.refilter();
                                cx.notify();
                            }),
                            _ => return,
                        }
                        window.refresh();
                        cx.stop_propagation();
                    })
                    .child(filters)
                    .child(
                        div()
                            .h(px(440.0))
                            .child(List::new(&list).search_placeholder("Filter by file, text, kind, author, topic…  (Ctrl+Enter: new tab)")),
                    ),
            )
            .footer(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .child(div().flex_1().text_xs().text_color(cx.theme().muted_foreground).child("Alt+M marks, Alt+A marks all, Alt+C this comparison or all"))
                    .child(clear)
                    .child(Button::new("resolve").label(if reopen { "Reopen" } else { "Resolve" }).tooltip("Alt+S").small().on_click(move |_, window, cx| {
                        l1.update(cx, |l, cx| {
                            l.delegate_mut().resolve(cx);
                            cx.notify();
                        });
                        window.refresh();
                    }))
                    .child(Button::new("delete").label("Delete").tooltip("Alt+D").small().danger().on_click(move |_, window, cx| delete_marked(l2.clone(), window, cx)))
                    .child(Button::new("close").label("Close").small().on_click(|_, window, cx| window.close_dialog(cx))),
            )
    });
    focus.update(cx, |l, cx| l.focus(window, cx));
}

// --- Clear notes ------------------------------------------------------------------------------

/// What a bulk command clears in the active comparison.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Clear {
    /// Every note of the comparison.
    All,
    /// The resolved ones.
    Resolved,
    /// Those by agents (every author but you).
    Agents,
}

/// The notes `what` clears in the comparison `id`.
pub fn to_clear(store: &Store, id: &str, what: Clear) -> Vec<Annotation> {
    let filter = Filter { comparison: Some(id.to_string()), include_resolved: true, only_resolved: what == Clear::Resolved, ..Default::default() };
    let mut notes = store.list(&filter).unwrap_or_default();
    if what == Clear::Agents {
        notes.retain(|a| a.author != YOU);
    }
    notes
}

/// Ask, then delete the notes `what` names in the active comparison `current`.
pub fn confirm_clear(what: Clear, current: Option<(ComparisonKey, String)>, window: &mut Window, cx: &mut App) {
    let Some(store) = store(cx) else {
        window.push_notification("The annotation database is not available.", cx);
        return;
    };
    let Some((key, label)) = current else {
        window.push_notification("Open a comparison first.", cx);
        return;
    };
    let notes = store.find_comparison(&key).ok().flatten().map(|c| to_clear(&store, &c.id, what)).unwrap_or_default();
    let which = match what {
        Clear::All => "notes",
        Clear::Resolved => "resolved notes",
        Clear::Agents => "agent notes",
    };
    if notes.is_empty() {
        window.push_notification(format!("No {which} in {label}."), cx);
        return;
    }
    // Who wrote what goes: "you: 2, claude: 5".
    let mut by: Vec<(String, usize)> = Vec::new();
    for a in &notes {
        match by.iter_mut().find(|(n, _)| *n == a.author) {
            Some(e) => e.1 += 1,
            None => by.push((a.author.clone(), 1)),
        }
    }
    let by = by.iter().map(|(n, c)| format!("{n}: {c}")).collect::<Vec<_>>().join(", ");
    let n = notes.len();
    let ids: Vec<i64> = notes.iter().map(|a| a.id).collect();
    window.open_alert_dialog(cx, move |d, _, _| {
        let (store, ids) = (store.clone(), ids.clone());
        d.confirm()
            .title(format!("Delete {n} {}?", if n == 1 { &which[..which.len() - 1] } else { which }))
            .description(format!("Deletes these {which} of {label} ({by}). Notes of other comparisons stay. This cannot be undone."))
            .on_ok(move |_, _, cx| {
                for &id in &ids {
                    let _ = store.delete(id);
                }
                changed(cx);
                true
            })
    });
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
                author: YOU.into(),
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
    use super::*;

    #[gpui::test]
    fn the_list_filters_marks_and_acts(cx: &mut gpui::TestAppContext) {
        let store = Arc::new(Store::open_in_memory().unwrap());
        let a = store.comparison(&ComparisonKey::View("a".into()), "main..a").unwrap().id;
        let b = store.comparison(&ComparisonKey::View("b".into()), "main..b").unwrap().id;
        let add = |c: &str, line: u32, author: &str, topic: Option<&str>| {
            let n = NewAnnotation { comparison: c.into(), path: "/p/x.rs".into(), line, body: format!("n{line}"), author: author.into(), topic: topic.map(Into::into), ..Default::default() };
            store.add(n).unwrap().id
        };
        let (a1, a2, a3) = (add(&a, 1, YOU, None), add(&a, 2, "claude", Some("t")), add(&a, 3, "claude", None));
        let b1 = add(&b, 1, YOU, None);
        let mut d = NotesDelegate {
            workspace: WeakEntity::new_invalid(),
            store: store.clone(),
            current: Some((Some(a.clone()), "main..a".into())),
            near: Vec::new(),
            labels: HashMap::new(),
            all: Vec::new(),
            shown: Vec::new(),
            selected: Some(0),
            words: Vec::new(),
            scope: Scope::Comparison,
            author: None,
            topic: None,
            marked: HashSet::new(),
        };
        d.reload();
        let shown = |d: &NotesDelegate| d.shown.iter().map(|&i| d.all[i].id).collect::<Vec<_>>();
        assert_eq!(shown(&d), [a1, a2, a3], "a note on main..b does not show on main..a");
        assert_eq!(d.labels[&b], "main..b");
        assert_eq!(d.values(|n| Some(&n.author)), ["claude", "you"]);
        d.author = Some("claude".into());
        d.refilter();
        assert_eq!(shown(&d), [a2, a3]);
        d.topic = Some("t".into());
        d.refilter();
        assert_eq!(shown(&d), [a2]);
        (d.author, d.topic, d.scope) = (None, None, Scope::All);
        d.refilter();
        assert_eq!(shown(&d).len(), 4);
        assert!(shown(&d).contains(&b1));

        d.scope = Scope::Comparison;
        d.refilter();
        assert_eq!(d.targets().iter().map(|n| n.id).collect::<Vec<_>>(), [a1], "without marks: the selected note");
        d.selected = Some(1);
        d.toggle_mark();
        d.marked.insert(a3);
        assert_eq!(d.targets().iter().map(|n| n.id).collect::<Vec<_>>(), [a2, a3]);
        cx.update(|cx| d.resolve(cx));
        assert!(store.get(a2).unwrap().unwrap().resolved && store.get(a3).unwrap().unwrap().resolved);
        assert!(!store.get(a1).unwrap().unwrap().resolved);
        cx.update(|cx| d.resolve(cx));
        assert!(!store.get(a2).unwrap().unwrap().resolved, "all resolved: the command reopens them");
        cx.update(|cx| d.delete(&[a3], cx));
        assert_eq!(shown(&d), [a1, a2]);
        assert_eq!(d.marked, HashSet::from([a2]), "marks of deleted notes go");
        d.mark_all();
        assert_eq!(d.marked.len(), 2);
        d.mark_all();
        assert!(d.marked.is_empty(), "again: none");

        // What the bulk commands take.
        store.update(a1, Change { resolved: Some(true), ..Default::default() }).unwrap();
        let ids = |v: Vec<Annotation>| v.iter().map(|n| n.id).collect::<Vec<_>>();
        assert_eq!(ids(to_clear(&store, &a, Clear::All)), [a1, a2]);
        assert_eq!(ids(to_clear(&store, &a, Clear::Resolved)), [a1]);
        assert_eq!(ids(to_clear(&store, &a, Clear::Agents)), [a2]);
        assert_eq!(ids(to_clear(&store, &b, Clear::Agents)), Vec::<i64>::new());
    }

    #[test]
    fn gist_is_the_first_sentence() {
        assert_eq!(super::gist("Off by one. The loop ends at len."), "Off by one.");
        assert_eq!(super::gist("\nv1.2 is used here\nmore"), "v1.2 is used here");
        assert_eq!(super::gist("Why? Because."), "Why?");
    }
}
