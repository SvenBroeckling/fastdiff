//! Directory / git tree comparison: the streaming change tree (the navigator in the sidebar).
//! The file diff of the selected entry is its preview, shown by the workspace in the
//! comparison's own tab.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use fastdiff_core::DiffOptions;
use fastdiff_tree::{
    CompareLevel, CompareOptions, CompareSession, CompareTree, EntryKind, NodeId, Status,
};
use gpui::{
    AppContext as _,
    App, Context, Entity, FocusHandle, Focusable, Hsla, InteractiveElement, IntoElement,
    MouseButton, ParentElement, Render, ScrollStrategy, SharedString, StatefulInteractiveElement as _,
    Styled, Subscription, Task, UniformListScrollHandle, Window, div, prelude::FluentBuilder as _,
    px, rems, uniform_list,
};
use gpui_component::{
    Disableable as _,
    ActiveTheme as _, Icon, IconName, Sizable as _,
    Selectable as _,
    button::{Button, ButtonGroup, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{DropdownMenu as _, PopupMenu, PopupMenuItem},
    v_flex,
};

use super::actions::*;
use super::file_view::FileDiffView;
use super::state;
use crate::config::{CompareBy, Origin};
use crate::input::{FileSpec, TreeSpec};

#[derive(Clone, Copy, Debug)]
struct TreeRow {
    id: NodeId,
    depth: u16,
}

/// The longest text of each optional column over all listed rows, in characters (0: the
/// column is empty for every row and takes no width). Over all rows, not only the ones on
/// screen, so the columns don't jump while scrolling.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct ColumnStats {
    notes: usize,
    changed: usize,
    added: usize,
    removed: usize,
}

/// The widths of the optional columns for this frame (None: not shown), shared by the header
/// and the rows so they stay aligned.
#[derive(Clone, Copy, Debug)]
struct ColumnLayout {
    notes: Option<gpui::Pixels>,
    changed: Option<gpui::Pixels>,
    coverage: Option<gpui::Pixels>,
    added: Option<gpui::Pixels>,
    removed: Option<gpui::Pixels>,
    bar: bool,
    sizes: bool,
}

impl ColumnLayout {
    fn lines(&self) -> bool {
        self.added.is_some() || self.removed.is_some() || self.bar
    }
}

/// Width of the change bar column.
const BAR_W: f32 = 26.0;
/// Width of a size column.
const SIZE_W: f32 = 64.0;

/// The width of a small (text_xs) right-aligned column for `chars` characters.
fn text_col_width(chars: usize, rem: gpui::Pixels) -> Option<gpui::Pixels> {
    (chars > 0).then(|| rem * (0.5 * chars as f32 + 0.3))
}

fn notes_text(n: usize) -> String {
    if n > 1 { format!("◆{n}") } else { "◆".to_string() }
}

pub enum TreeEvent {
    /// Keep a file of the comparison open in a tab of its own (middle click, Alt+Enter).
    OpenInTab { files: Vec<FileSpec>, labels: Vec<String>, origin: Option<Origin>, path: String },
    /// The preview shows another file: the workspace switches to the comparison's tab.
    Previewed,
}

impl gpui::EventEmitter<TreeEvent> for TreeView {}

pub struct TreeView {
    spec: TreeSpec,
    opts: CompareOptions,
    session: Arc<CompareSession>,
    seen_version: u64,
    rows: Vec<TreeRow>,
    expanded: HashMap<NodeId, bool>,
    /// Set by Expand all / Collapse all: overrides the automatic expansion for folders the
    /// user has not toggled since (also for folders the running scan finds later).
    expand_default: Option<bool>,
    /// Go to definition across files: (path, pane and line) to go back / forward to.
    jumps_back: Vec<(String, Option<(usize, u32)>)>,
    jumps_fwd: Vec<(String, Option<(usize, u32)>)>,
    /// Every place go to definition and the review lists led to, oldest first (Review › Trail).
    pub trail: Vec<(String, usize, u32)>,
    flat: bool,
    show_same: bool,
    /// Set by an agent (MCP `show_diff` with `files`): only these paths (files, or folders
    /// with everything below) are listed until the user shows all again.
    only: Option<Vec<String>>,
    /// Why files are hidden, after "N files hidden": "by the agent", "(read)", ….
    only_why: String,
    /// Files the `only` set hides (for the "N files hidden" bar).
    hidden: usize,
    /// Unresolved annotations per file path of the comparison (badges in the list).
    note_counts: HashMap<String, usize>,
    col_stats: ColumnStats,
    filter_input: Entity<InputState>,
    filter: String,
    selected: Option<NodeId>,
    file_view: Option<Entity<FileDiffView>>,
    /// The overview, shown instead of the previewed file until a file is selected.
    overview: Option<Entity<super::overview::OverviewView>>,
    file_opts: DiffOptions,
    scroll: UniformListScrollHandle,
    focus: FocusHandle,
    origin: Option<Origin>,
    /// A file to select once the scan has found it, with the line to show (pane, line).
    pending_reveal: Option<(String, Option<(usize, u32)>)>,
    /// Review state of this comparison (shared with its file views).
    pub review: Entity<super::review::Review>,
    _poll: Task<()>,
    _subs: Vec<Subscription>,
}

impl Focusable for TreeView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

fn compare_options(s: &crate::config::Settings) -> CompareOptions {
    let patterns = s.exclude_patterns();
    CompareOptions {
        filter: fastdiff_tree::NameFilter::new(&patterns).unwrap_or_else(|e| {
            log::warn!("exclude patterns: {e}");
            fastdiff_tree::NameFilter::new(&fastdiff_tree::NameFilter::default_patterns()).unwrap_or_default()
        }),
        level: match s.compare_by {
            CompareBy::Content => CompareLevel::Content,
            CompareBy::SizeMtime => CompareLevel::SizeMtime { tolerance_ns: 0 },
            CompareBy::Size => CompareLevel::Size,
        },
        detect_renames: s.detect_renames,
        text: s.folder_ignore_eol_ws.then(|| DiffOptions {
            ignore_eol: true,
            whitespace: fastdiff_core::WhitespaceMode::Change,
            ..Default::default()
        }),
        ..Default::default()
    }
}

impl TreeView {
    pub fn new(
        spec: TreeSpec,
        origin: Option<Origin>,
        quick: bool,
        file_opts: DiffOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let settings = state::settings(cx).clone();
        let mut opts = compare_options(&settings);
        if quick {
            opts.level = CompareLevel::SizeMtime { tolerance_ns: 0 };
        }
        let session = CompareSession::start(spec.sources.clone(), opts.clone());
        let filter_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Filter files…  (Ctrl+F)"));
        let sub = cx.subscribe(&filter_input, |this: &mut Self, input, ev: &InputEvent, cx| {
            if let InputEvent::Change = ev {
                this.filter = input.read(cx).value().to_string();
                this.rebuild_rows();
                cx.notify();
            }
        });
        let review = super::review::get(origin.as_ref(), &spec.title, cx);
        let mut this = Self {
            review: review.clone(),
            spec,
            opts,
            session,
            seen_version: u64::MAX,
            rows: Vec::new(),
            expanded: HashMap::new(),
            expand_default: None,
            jumps_back: Vec::new(),
            jumps_fwd: Vec::new(),
            trail: Vec::new(),
            flat: settings.flat_list,
            show_same: settings.show_identical,
            only: None,
            only_why: String::new(),
            hidden: 0,
            note_counts: HashMap::new(),
            col_stats: ColumnStats::default(),
            filter_input,
            filter: String::new(),
            selected: None,
            file_view: None,
            overview: None,
            file_opts,
            scroll: UniformListScrollHandle::new(),
            focus: cx.focus_handle(),
            origin,
            pending_reveal: None,
            _poll: Task::ready(()),
            _subs: vec![sub],
        };
        if cx.has_global::<super::annotations::Notes>() {
            this._subs.push(cx.observe_global::<super::annotations::Notes>(|this, cx| {
                this.refresh_note_counts(cx);
                cx.notify();
            }));
        }
        this.refresh_note_counts(cx);
        this._subs.push(cx.observe(&review, |_, _, cx| cx.notify()));
        let weak = cx.entity().downgrade();
        let opts = this.file_opts.clone();
        review.update(cx, |r, cx| {
            r.set_source(std::sync::Arc::new(move |cx: &App| weak.upgrade().and_then(|t| t.read(cx).review_jobs())), opts, cx)
        });
        this.start_polling(cx);
        this
    }

    /// The changed files for the review analysis; None while scanning (2-way only).
    fn review_jobs(&self) -> Option<Vec<super::review::Job>> {
        if !self.session.is_done() || self.spec.sources.len() != 2 {
            return None;
        }
        let tree = self.session.tree();
        let ids: Vec<NodeId> = (0..tree.nodes.len())
            .map(|i| i as NodeId)
            .filter(|&id| {
                let n = tree.node(id);
                !n.is_dir() && matches!(n.status, Status::Modified | Status::Added | Status::Removed | Status::Renamed)
            })
            .collect();
        drop(tree);
        Some(
            ids.into_iter()
                .filter_map(|id| {
                    let (mut specs, _, path) = self.file_specs(id)?;
                    let new = specs.pop()?;
                    let old = specs.pop()?;
                    let old_path = self.session.tree().node(id).rename_from.clone();
                    Some(super::review::Job { path, old_path, old, new })
                })
                .collect(),
        )
    }

    /// Where this comparison came from (paths and repository), for the review report.
    pub fn origin(&self) -> Option<&Origin> {
        self.origin.as_ref()
    }

    /// The sides' names, short: the last path parts that tell them apart (`syn-3.0.6`, not
    /// `~/.cargo/registry/src/…/syn-3.0.6`). Git revisions keep their names.
    pub fn short_labels(&self) -> Vec<String> {
        let full: Vec<String> = self.spec.sources.iter().map(|s| s.label()).collect();
        let parts: Vec<Vec<&str>> = full.iter().map(|l| l.split(['/', '\\']).filter(|p| !p.is_empty()).collect()).collect();
        let longest = parts.iter().map(Vec::len).max().unwrap_or(0);
        for n in 1..=longest {
            let tail = |p: &Vec<&str>| p[p.len().saturating_sub(n)..].join("/");
            let names: Vec<String> = parts.iter().map(tail).collect();
            let distinct = names.iter().collect::<std::collections::HashSet<_>>().len() == names.len();
            if distinct || n == longest {
                return names.into_iter().zip(&full).map(|(n, f)| if n.is_empty() { f.clone() } else { n }).collect();
            }
        }
        full
    }

    /// The files both sides have unchanged: (path, the new side's file), for "callers outside
    /// the diff". Empty while scanning.
    pub fn unchanged_files(&self) -> Vec<(String, FileSpec)> {
        if !self.session.is_done() || self.spec.sources.len() != 2 {
            return Vec::new();
        }
        let tree = self.session.tree();
        let ids: Vec<NodeId> = (0..tree.nodes.len())
            .map(|i| i as NodeId)
            .filter(|&id| {
                let n = tree.node(id);
                !n.is_dir() && !matches!(n.status, Status::Modified | Status::Added | Status::Removed | Status::Renamed)
            })
            .collect();
        drop(tree);
        ids.into_iter().filter_map(|id| {
            let (mut specs, _, path) = self.file_specs(id)?;
            Some((path, specs.pop()?))
        }).collect()
    }

    /// Per pane, the folder on disk its paths are relative to; the working tree for git
    /// revisions (annotations are kept by path in the working tree).
    pub fn note_roots(&self) -> Vec<Option<std::path::PathBuf>> {
        let workdir = self.spec.repo.as_ref().and_then(|r| r.workdir());
        self.spec.sources.iter().map(|s| s.local_path("").or_else(|| workdir.clone())).collect()
    }

    /// The path in this comparison of `abs` (a file on disk) and the pane it is on, if any.
    pub fn rel_path(&self, abs: &std::path::Path, side: Option<fastdiff_annotations::Side>) -> Option<(String, usize)> {
        let roots = self.note_roots();
        let last = roots.len().saturating_sub(1);
        let mut found = None;
        for (pane, root) in roots.iter().enumerate() {
            let Some(root) = root.as_ref().and_then(|r| fastdiff_annotations::normalize_path(r).ok()) else { continue };
            if let Ok(rel) = abs.strip_prefix(&root) {
                let rel = rel.to_string_lossy().replace('\\', "/");
                found.get_or_insert((rel.clone(), pane));
                let wanted = match side {
                    Some(fastdiff_annotations::Side::Old) => 0,
                    _ => last,
                };
                if pane == wanted {
                    return Some((rel, pane));
                }
            }
        }
        found
    }

    /// The folders of this comparison on disk (annotation list: these notes first).
    pub fn note_dirs(&self) -> Vec<std::path::PathBuf> {
        self.note_roots().into_iter().flatten().collect()
    }

    #[cfg(test)]
    pub fn note_count(&self, path: &str) -> Option<usize> {
        self.note_counts.get(path).copied()
    }

    fn refresh_note_counts(&mut self, cx: &mut Context<Self>) {
        self.note_counts.clear();
        let Some(store) = super::annotations::store(cx).filter(|_| state::settings(cx).show_annotations) else { return };
        let mut roots = self.note_roots().into_iter().flatten().collect::<Vec<_>>();
        roots.dedup();
        for root in roots {
            let Ok(root) = fastdiff_annotations::normalize_path(&root) else { continue };
            for (path, n) in store.counts_under(&root).unwrap_or_default() {
                if let Ok(rel) = path.strip_prefix(&root) {
                    *self.note_counts.entry(rel.to_string_lossy().replace('\\', "/")).or_default() += n;
                }
            }
        }
        self.update_column_stats();
    }

    pub fn title(&self) -> String {
        self.spec.title.clone()
    }

    fn start_polling(&mut self, cx: &mut Context<Self>) {
        self._poll = cx.spawn(async move |this, cx| {
            loop {
                let done = match this.update(cx, |this, cx| this.poll(cx)) {
                    Ok(done) => done,
                    Err(_) => break,
                };
                let wait = if done { 400 } else { 60 };
                cx.background_executor().timer(Duration::from_millis(wait)).await;
            }
        });
    }

    /// Returns true when the session is done (slower polling).
    fn poll(&mut self, cx: &mut Context<Self>) -> bool {
        let v = self.session.version();
        if v != self.seen_version {
            self.seen_version = v;
            self.rebuild_rows();
            if self.pending_reveal.is_some() {
                self.try_reveal(cx);
            }
            if self.selected.is_none() && self.pending_reveal.is_none() && self.session.is_done() {
                self.select_first_change(cx);
            }
            cx.notify();
        }
        self.session.is_done()
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.session.cancel();
        self.session = CompareSession::start(self.spec.sources.clone(), self.opts.clone());
        self.seen_version = u64::MAX;
        self.selected = None;
        self.rows.clear();
        if let Some(fv) = &self.file_view {
            fv.update(cx, |fv, cx| fv.reload(cx));
        }
        cx.notify();
    }

    /// Select `path` and show `line` (pane, line) if given, as soon as the scan has found it.
    pub fn reveal(&mut self, path: String, line: Option<(usize, u32)>, cx: &mut Context<Self>) {
        // A file the agent's subset hides joins the subset instead of staying hidden.
        if let Some(only) = &mut self.only {
            let under = |p: &str, dir: &str| p.len() > dir.len() && p.starts_with(dir) && p.as_bytes()[dir.len()] == b'/';
            if !only.iter().any(|e| path == *e || under(&path, e)) {
                only.push(path.clone());
                self.rebuild_rows();
            }
        }
        self.pending_reveal = Some((path, line));
        self.try_reveal(cx);
    }

    /// Every file of the comparison (for Ctrl+P), in tree order.
    pub fn file_entries(&self) -> Vec<super::goto_file::FileEntry> {
        let tree = self.session.tree();
        let mut out = Vec::new();
        let mut stack = vec![CompareTree::ROOT];
        while let Some(id) = stack.pop() {
            let n = tree.node(id);
            if id == CompareTree::ROOT || n.is_dir() {
                stack.extend(n.children.iter().rev().copied());
            } else if n.status != Status::RenamedAway {
                out.push(super::goto_file::FileEntry { path: n.path.clone(), status: n.status });
            }
        }
        out
    }

    /// Move the keyboard focus to the file comparison, if one is open.
    pub fn focus_file(&self, window: &mut Window, cx: &mut App) {
        if let Some(fv) = &self.file_view {
            window.focus(&fv.focus_handle(cx), cx);
        }
    }

    fn try_reveal(&mut self, cx: &mut Context<Self>) {
        let Some((path, line)) = self.pending_reveal.clone() else { return };
        let tree = self.session.tree();
        let found = tree.find(&path);
        // Open the folders on the way; identical folders are only listed when opened.
        let mut ancestors = Vec::new();
        let mut lazy = Vec::new();
        let mut prefix = String::new();
        for comp in path.split('/').filter(|c| !c.is_empty()) {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(comp);
            if let Some(id) = tree.find(&prefix)
                && tree.node(id).is_dir() {
                    ancestors.push(id);
                    if tree.node(id).lazy {
                        lazy.push(id);
                    }
                }
        }
        let same = found.is_some_and(|id| !tree.node(id).status.is_different());
        drop(tree);
        for id in ancestors {
            self.expanded.insert(id, true);
        }
        for id in lazy {
            self.session.expand_lazy(id);
        }
        match found {
            Some(id) => {
                self.pending_reveal = None;
                if same && !self.show_same {
                    self.show_same = true;
                }
                self.rebuild_rows();
                self.select(id, true, cx);
                if let (Some(fv), Some((pane, line))) = (&self.file_view, line) {
                    fv.update(cx, |fv, cx| fv.goto_line(pane, line, cx));
                }
            }
            None if self.session.is_done() && !self.session.tree().nodes.iter().any(|n| n.lazy && path.starts_with(&n.path)) => {
                self.pending_reveal = None;
            }
            None => {}
        }
    }

    fn is_expanded(&self, tree: &CompareTree, id: NodeId) -> bool {
        if let Some(&e) = self.expanded.get(&id) {
            return e;
        }
        let n = tree.node(id);
        if self.only.is_some() {
            return !n.lazy;
        }
        match self.expand_default {
            // Unloaded folders (lazy git trees) stay closed: opening them all could load the
            // whole repository.
            Some(open) => open && !n.lazy,
            // Auto-expand directories that exist on all sides and contain differences.
            None => n.status == Status::Modified || n.status == Status::Pending,
        }
    }

    /// Expand or collapse every folder, keeping the selection in view.
    fn set_all_expanded(&mut self, open: bool, cx: &mut Context<Self>) {
        self.expanded.clear();
        self.expand_default = Some(open);
        if !open && let Some(sel) = self.selected {
            // Keep the folders above the selected file open, so it stays visible.
            let tree = self.session.tree();
            let mut p = tree.node(sel).parent;
            while let Some(id) = p.filter(|&id| id != CompareTree::ROOT) {
                self.expanded.insert(id, true);
                p = tree.node(id).parent;
            }
        }
        self.rebuild_rows();
        if let Some(i) = self.selected.and_then(|id| self.rows.iter().position(|r| r.id == id)) {
            self.scroll.scroll_to_item(i, gpui::ScrollStrategy::Center);
        }
        cx.notify();
    }

    /// Whether the `only` set lets `n` be listed (always, without one).
    fn in_only(&self, n: &fastdiff_tree::Node) -> bool {
        let Some(only) = &self.only else { return true };
        let under = |p: &str, dir: &str| p.len() > dir.len() && p.starts_with(dir) && p.as_bytes()[dir.len()] == b'/';
        only.iter().any(|e| n.path == *e || under(&n.path, e) || (n.is_dir() && under(e, &n.path)))
    }

    /// Show only `paths` (files, or folders with everything below), None for all files.
    pub fn set_only(&mut self, paths: Option<Vec<String>>, cx: &mut Context<Self>) {
        self.set_only_why(paths, "by the agent", cx);
    }

    /// The reason the "files hidden" bar gives, e.g. Review › Show › Unread Only.
    pub fn only_why(&self) -> Option<&str> {
        self.only.as_ref().map(|_| self.only_why.as_str())
    }

    pub fn set_only_why(&mut self, paths: Option<Vec<String>>, why: &str, cx: &mut Context<Self>) {
        self.only_why = why.to_string();
        self.only = paths.map(|v| v.into_iter().map(|p| p.trim_matches('/').to_string()).collect());
        self.rebuild_rows();
        if let Some(only) = &self.only {
            // Select the first listed file, so the comparison shows something of the subset.
            let tree = self.session.tree();
            let first = self.rows.iter().find(|r| !tree.node(r.id).is_dir()).map(|r| r.id);
            drop(tree);
            if let Some(id) = first.filter(|_| !only.is_empty()) {
                self.select(id, true, cx);
            }
        }
        cx.notify();
    }

    fn visible(&self, n: &fastdiff_tree::Node) -> bool {
        if n.status == Status::RenamedAway {
            return false;
        }
        if self.only.is_some() {
            // The agent picked these: listed even when identical.
            return self.in_only(n);
        }
        self.show_same || n.status.is_different() || n.status == Status::Pending
    }

    fn rebuild_rows(&mut self) {
        let tree = self.session.tree();
        let mut rows = Vec::with_capacity(self.rows.len().max(64));
        let filter = self.filter.to_lowercase();
        if tree.nodes.is_empty() {
            self.rows = rows;
            self.col_stats = ColumnStats::default();
            return;
        }
        if self.flat {
            let mut stack = vec![CompareTree::ROOT];
            while let Some(id) = stack.pop() {
                let n = tree.node(id);
                if id == CompareTree::ROOT || n.is_dir() {
                    stack.extend(n.children.iter().rev().copied());
                } else if self.visible(n) && (filter.is_empty() || n.path.to_lowercase().contains(&filter)) {
                    rows.push(TreeRow { id, depth: 0 });
                }
            }
        } else {
            self.flatten(&tree, CompareTree::ROOT, 0, &filter, &mut rows);
        }
        self.hidden = match &self.only {
            Some(_) => tree
                .nodes
                .iter()
                .filter(|n| {
                    !n.is_dir() && n.status != Status::RenamedAway && (self.show_same || n.status.is_different()) && !self.in_only(n)
                })
                .count(),
            None => 0,
        };
        drop(tree);
        self.rows = rows;
        self.update_column_stats();
    }

    /// What the optional columns hold over all listed rows (after the rows or the notes change).
    fn update_column_stats(&mut self) {
        let tree = self.session.tree();
        let mut st = ColumnStats::default();
        if !tree.nodes.is_empty() {
            for r in &self.rows {
                let n = tree.node(r.id);
                let (a, rm) = if n.is_dir() {
                    let changed = n.stats.modified + n.stats.added + n.stats.removed + n.stats.renamed;
                    if changed > 0 {
                        st.changed = st.changed.max(changed.to_string().len());
                    }
                    (n.stats.lines_added, n.stats.lines_removed)
                } else {
                    if let Some(&c) = self.note_counts.get(&n.path) {
                        st.notes = st.notes.max(notes_text(c).chars().count());
                    }
                    n.lines.map(|l| (u64::from(l.added), u64::from(l.removed))).unwrap_or((0, 0))
                };
                if a > 0 {
                    st.added = st.added.max(1 + short_count(a).len());
                }
                if rm > 0 {
                    st.removed = st.removed.max(1 + short_count(rm).len());
                }
            }
        }
        self.col_stats = st;
    }

    /// The columns to show: the user's choice (settings), minus those empty for every row.
    fn column_layout(&self, rem: gpui::Pixels, cx: &App) -> ColumnLayout {
        let c = state::settings(cx).file_columns;
        let st = self.col_stats;
        ColumnLayout {
            notes: text_col_width(st.notes, rem).filter(|_| c.notes),
            changed: text_col_width(st.changed, rem).filter(|_| c.changed),
            coverage: (c.coverage && self.review.read(cx).mode()).then(|| rem * 1.4),
            added: text_col_width(st.added, rem).filter(|_| c.lines),
            removed: text_col_width(st.removed, rem).filter(|_| c.lines),
            bar: c.bar && (st.added > 0 || st.removed > 0),
            sizes: c.sizes && self.show_sizes(),
        }
    }

    /// "N files hidden · Show all", while an agent shows a subset.
    fn render_hidden_bar(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        self.only.as_ref()?;
        let theme = cx.theme();
        let n = self.hidden;
        Some(
            h_flex()
                .id("hidden-bar")
                .px_2()
                .py_1()
                .gap_2()
                .text_xs()
                .bg(theme.accent.opacity(0.5))
                .border_b_1()
                .border_color(theme.border)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(theme.muted_foreground)
                        .child(format!("{n} file{} hidden {}", if n == 1 { "" } else { "s" }, self.only_why)),
                )
                .child(
                    Button::new("show-all-files")
                        .debug_selector(|| "show-hidden-files".into())
                        .label("Show all")
                        .xsmall()
                        .ghost()
                        .on_click(cx.listener(|this, _, _, cx| this.set_only(None, cx))),
                ),
        )
    }

    /// Appends visible descendants of `id`; returns true if anything below matched the filter.
    fn flatten(&self, tree: &CompareTree, id: NodeId, depth: u16, filter: &str, out: &mut Vec<TreeRow>) -> bool {
        let mut any = false;
        for &c in &tree.node(id).children {
            let n = tree.node(c);
            if !self.visible(n) {
                continue;
            }
            if n.is_dir() {
                let at = out.len();
                out.push(TreeRow { id: c, depth });
                let open = self.is_expanded(tree, c) || !filter.is_empty();
                let matched = if open {
                    self.flatten(tree, c, depth + 1, filter, out)
                } else {
                    filter.is_empty()
                };
                if !filter.is_empty() && !matched && !n.name.to_lowercase().contains(filter) {
                    out.truncate(at);
                } else {
                    any = true;
                }
            } else if filter.is_empty() || n.path.to_lowercase().contains(filter) {
                out.push(TreeRow { id: c, depth });
                any = true;
            }
        }
        any
    }

    fn row_index(&self, id: NodeId) -> Option<usize> {
        self.rows.iter().position(|r| r.id == id)
    }

    fn select_first_change(&mut self, cx: &mut Context<Self>) {
        // A change only inside collapsed folders (a new `.github/`): open the first changed
        // folder until a changed file shows. Lazy folders finish later and come back here.
        for _ in 0..32 {
            let tree = self.session.tree();
            // The first changed file, or the first changed folder that is still closed.
            let first = self
                .rows
                .iter()
                .find(|r| {
                    let n = tree.node(r.id);
                    n.status.is_different() && (!n.is_dir() || !self.is_expanded(&tree, r.id))
                })
                .map(|r| r.id);
            let Some(id) = first else { return };
            let dir = tree.node(id).is_dir();
            let lazy = tree.node(id).lazy;
            drop(tree);
            if !dir {
                self.select(id, true, cx);
                return;
            }
            self.expanded.insert(id, true);
            if lazy {
                self.session.expand_lazy(id);
            }
            self.rebuild_rows();
        }
    }

    fn select(&mut self, id: NodeId, open: bool, cx: &mut Context<Self>) {
        self.selected = Some(id);
        if let Some(ix) = self.row_index(id) {
            self.scroll.scroll_to_item(ix, ScrollStrategy::Nearest);
        }
        if open {
            self.open_node(id, cx);
        }
        cx.notify();
    }

    fn open_node(&mut self, id: NodeId, cx: &mut Context<Self>) {
        let Some((specs, labels, file_path)) = self.file_specs(id) else { return };
        let opts = self.file_opts.clone();
        let origin = self.origin.clone();
        let roots = self.note_roots();
        let review = self.review.clone();
        self.overview = None;
        self.file_view = Some(cx.new(|cx| {
            let mut v = FileDiffView::new(specs, labels, opts, cx);
            v.set_bookmark_key(origin, Some(file_path));
            v.set_note_roots(roots, cx);
            v.set_review(review, cx);
            v
        }));
        cx.emit(TreeEvent::Previewed);
    }

    /// Middle click, Alt+Enter: the file in a tab of its own.
    fn open_in_tab(&mut self, id: NodeId, cx: &mut Context<Self>) {
        if let Some((files, labels, path)) = self.file_specs(id) {
            cx.emit(TreeEvent::OpenInTab { files, labels, origin: self.origin.clone(), path });
        }
    }

    /// Ctrl+Enter in Go to file: keep `path` open in a tab of its own.
    pub fn keep_open_path(&mut self, path: &str, cx: &mut Context<Self>) {
        let found = self.session.tree().find(path);
        if let Some(id) = found {
            self.open_in_tab(id, cx);
        }
    }

    /// The panes of the file at `path` (for a tab of its own) and the comparison it is from.
    #[allow(clippy::type_complexity)]
    pub fn kept_file(&self, path: &str) -> Option<(Vec<FileSpec>, Vec<String>, String, Option<Origin>)> {
        let id = self.session.tree().find(path)?;
        let (specs, labels, path) = self.file_specs(id)?;
        Some((specs, labels, path, self.origin.clone()))
    }

    /// The panes of file `id`: specs, labels and the path (None for folders).
    fn file_specs(&self, id: NodeId) -> Option<(Vec<FileSpec>, Vec<String>, String)> {
        let tree = self.session.tree();
        let n = tree.node(id);
        if n.is_dir() {
            return None;
        }
        let panes = self.spec.sources.len();
        let reference = if panes == 3 { 1 } else { 0 };
        let mut specs = Vec::with_capacity(panes);
        let mut labels = Vec::with_capacity(panes);
        let names = self.short_labels();
        for i in 0..panes {
            let src = self.spec.sources[i].clone();
            let entry = n.entries[i].as_ref();
            let path = if entry.is_none() && i == reference {
                n.rename_from.clone()
            } else if entry.is_some() {
                tree.pane_path(id, i)
            } else {
                None
            };
            let is_file = |k: EntryKind| matches!(k, EntryKind::File | EntryKind::Symlink);
            match path {
                Some(p) if entry.is_none_or(|e| is_file(e.kind)) => {
                    labels.push(format!("{}  ·  {}", names[i], p));
                    specs.push(FileSpec::Source { src, path: p });
                }
                _ => {
                    labels.push(format!("{}  ·  (missing)", names[i]));
                    specs.push(FileSpec::Blank);
                }
            }
        }
        Some((specs, labels, n.path.clone()))
    }

    /// The previewed file and its cursor, for the jump list.
    pub fn here(&self, cx: &App) -> Option<(String, Option<(usize, u32)>)> {
        let path = self.session.tree().node(self.selected?).path.clone();
        let pos = self.file_view.as_ref().and_then(|fv| fv.read(cx).cursor_location()).map(|(p, l, _)| (p, l));
        Some((path, pos))
    }

    /// Go to definition found `path`: preview it at `line` of file pane `pane`. `from` is where
    /// the lookup started (the file and cursor of the tab), for going back.
    pub fn reveal_definition(
        &mut self,
        from: Option<(String, Option<(usize, u32)>)>,
        path: String,
        pane: usize,
        line: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(here) = from {
            if let (p, Some((hp, hl))) = &here {
                self.add_trail(p.clone(), *hp, *hl);
            }
            self.jumps_back.push(here);
            self.jumps_fwd.clear();
        }
        self.add_trail(path.clone(), pane, line);
        self.reveal(path, Some((pane, line)), cx);
        self.focus_comparison_later(window, cx);
    }

    fn add_trail(&mut self, path: String, pane: usize, line: u32) {
        if self.trail.last() != Some(&(path.clone(), pane, line)) {
            self.trail.push((path, pane, line));
            if self.trail.len() > 200 {
                self.trail.remove(0);
            }
        }
    }

    /// Back (or forward) across files after go to definition; `here` is the tab's file and
    /// cursor.
    pub fn jump(&mut self, forward: bool, here: Option<(String, Option<(usize, u32)>)>, window: &mut Window, cx: &mut Context<Self>) {
        let (from, to) = if forward { (&mut self.jumps_fwd, &mut self.jumps_back) } else { (&mut self.jumps_back, &mut self.jumps_fwd) };
        let Some((path, pos)) = from.pop() else { return };
        to.extend(here);
        self.reveal(path, pos, cx);
        self.focus_comparison_later(window, cx);
    }

    /// Focus the comparison once `reveal` has opened it.
    fn focus_comparison_later(&self, window: &mut Window, cx: &mut Context<Self>) {
        cx.defer_in(window, |this, window, cx| {
            if let Some(fv) = &this.file_view {
                window.focus(&fv.focus_handle(cx), cx);
            }
        });
    }

    fn toggle(&mut self, id: NodeId, cx: &mut Context<Self>) {
        let tree = self.session.tree();
        let open = self.is_expanded(&tree, id);
        let lazy = tree.node(id).lazy;
        drop(tree);
        self.expanded.insert(id, !open);
        if !open && lazy {
            self.session.expand_lazy(id);
        }
        self.rebuild_rows();
        cx.notify();
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.rows.is_empty() {
            return;
        }
        let cur = self.selected.and_then(|s| self.row_index(s));
        let next = match cur {
            Some(i) => (i as isize + delta).clamp(0, self.rows.len() as isize - 1) as usize,
            None => 0,
        };
        let id = self.rows[next].id;
        self.select(id, true, cx);
    }

    /// Select the next/previous file with differences. Returns false at the end.
    pub fn step_file(&mut self, forward: bool, cx: &mut Context<Self>) -> bool {
        let tree = self.session.tree();
        let cur = self.selected.and_then(|s| self.row_index(s));
        let is_change = |r: &TreeRow| {
            let n = tree.node(r.id);
            !n.is_dir() && n.status.is_different()
        };
        let found = if forward {
            let start = cur.map_or(0, |c| c + 1);
            self.rows[start.min(self.rows.len())..].iter().find(|r| is_change(r)).map(|r| r.id)
        } else {
            let end = cur.unwrap_or(self.rows.len());
            self.rows[..end].iter().rev().find(|r| is_change(r)).map(|r| r.id)
        };
        drop(tree);
        match found {
            Some(id) => {
                self.select(id, true, cx);
                true
            }
            None => false,
        }
    }

    /// Tests: let the scan finish and show its rows.
    #[cfg(test)]
    pub fn wait_for_scan(&mut self) {
        self.session.wait();
        self.rebuild_rows();
    }

    pub fn file_view(&self) -> Option<&Entity<FileDiffView>> {
        self.file_view.as_ref()
    }

    /// The folders or revisions are still being compared.
    pub fn is_scanning(&self) -> bool {
        !self.session.progress().done
    }

    pub fn overview(&self) -> Option<&Entity<super::overview::OverviewView>> {
        self.overview.as_ref()
    }

    /// Show the overview in the comparison's own tab.
    pub fn show_overview(&mut self, workspace: gpui::WeakEntity<super::Workspace>, cx: &mut Context<Self>) {
        let review = self.review.clone();
        self.overview = Some(cx.new(|cx| super::overview::OverviewView::new(review, workspace, cx)));
        cx.emit(TreeEvent::Previewed);
        cx.notify();
    }

    fn render_rows(&mut self, range: Range<usize>, window: &mut Window, cx: &mut Context<Self>) -> Vec<gpui::AnyElement> {
        let cols = self.column_layout(window.rem_size(), cx);
        // Coverage of the rows in view (review mode only).
        let review_mode = cols.coverage.is_some();
        let mut review_shares: HashMap<(String, bool), Option<super::review::Share>> = HashMap::new();
        if review_mode {
            let keys: Vec<(String, bool)> = {
                let tree = self.session.tree();
                range.clone().filter_map(|ix| self.rows.get(ix)).map(|r| { let n = tree.node(r.id); (n.path.clone(), n.is_dir()) }).collect()
            };
            self.review.update(cx, |r, _| {
                for (p, d) in keys {
                    let s = r.share(&p, d);
                    review_shares.insert((p, d), s);
                }
            });
        }
        let tree = self.session.tree();
        let theme = cx.theme();
        let panes = self.spec.sources.len();
        let mut out = Vec::with_capacity(range.len());
        for ix in range {
            let Some(row) = self.rows.get(ix).copied() else { continue };
            let n = tree.node(row.id);
            let is_dir = n.is_dir();
            let selected = self.selected == Some(row.id);
            let (glyph, color) = status_style(n.status, theme);
            let name: SharedString = if self.flat {
                n.path.clone().into()
            } else {
                n.name.clone().into()
            };
            let open = is_dir && self.is_expanded(&tree, row.id);
            let id = row.id;
            let lines = if is_dir {
                (n.stats.lines_added, n.stats.lines_removed)
            } else {
                n.lines.map(|l| (u64::from(l.added), u64::from(l.removed))).unwrap_or((0, 0))
            };
            let notes = (!is_dir).then(|| self.note_counts.get(&n.path).copied()).flatten();
            let changed = if is_dir { n.stats.modified + n.stats.added + n.stats.removed + n.stats.renamed } else { 0 };
            let detail: Option<String> = (!is_dir)
                .then(|| {
                    n.rename_from.as_ref().map(|f| {
                        if n.similarity < 100 { format!("← {f} ({}%)", n.similarity) } else { format!("← {f}") }
                    })
                })
                .flatten();
            let coverage = review_mode.then(|| review_shares.get(&(n.path.clone(), is_dir)).copied().flatten()).flatten();
            let sizes: Vec<String> = (0..if cols.sizes { panes } else { 0 })
                .map(|i| match &n.entries[i] {
                    Some(e) if !is_dir => e.size.map(human_size).unwrap_or_default(),
                    Some(_) => String::new(),
                    None => "—".into(),
                })
                .collect();
            // Like an IDE's VCS colors: the name's color is the status.
            let name_color = if is_dir {
                theme.foreground
            } else {
                match n.status {
                    Status::Same | Status::SameFiltered | Status::DodgySame | Status::Pending => theme.foreground,
                    _ => color,
                }
            };
            let removed = n.status == Status::Removed;
            let debug_path = &n.path;
            out.push(
                h_flex()
                    .id(("row", ix))
                    .debug_selector(|| format!("tree-row:{debug_path}"))
                    .h(rems(1.9))
                    .w_full()
                    .px_2()
                    .gap_1p5()
                    .text_size(rems(0.93))
                    .when(selected, |el| el.bg(theme.list_active))
                    .when(!selected, |el| el.hover(|s| s.bg(theme.list_hover)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &gpui::MouseDownEvent, window, cx| {
                            window.focus(&this.focus, cx);
                            if is_dir && (ev.click_count >= 2 || this.selected == Some(id)) {
                                this.toggle(id, cx);
                            }
                            this.select(id, !is_dir, cx);
                        }),
                    )
                    .when(!is_dir, |el| {
                        el.on_mouse_down(
                            MouseButton::Middle,
                            cx.listener(move |this, _: &gpui::MouseDownEvent, _, cx| this.open_in_tab(id, cx)),
                        )
                    })
                    .child(div().w(rems(row.depth as f32 * 1.15)).flex_none())
                    .child(
                        div()
                            .id(("chevron", ix))
                            .debug_selector(|| format!("tree-chevron:{debug_path}"))
                            .w(rems(1.0))
                            .h_full()
                            .flex()
                            .items_center()
                            .flex_none()
                            .when(is_dir, |el| {
                                // One click on the chevron opens or closes the folder.
                                el.cursor_pointer().on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _: &gpui::MouseDownEvent, window, cx| {
                                        cx.stop_propagation();
                                        window.focus(&this.focus, cx);
                                        this.toggle(id, cx);
                                        this.select(id, false, cx);
                                    }),
                                )
                            })
                            .when(is_dir, |el| {
                                el.child(
                                    Icon::new(if open { IconName::ChevronDown } else { IconName::ChevronRight })
                                        .small()
                                        .text_color(theme.muted_foreground),
                                )
                            }),
                    )
                    .child(
                        Icon::new(if is_dir {
                            if open { gpui_kit_assets::IconName::FolderOpen } else { gpui_kit_assets::IconName::Folder }
                        } else {
                            gpui_kit_assets::IconName::File
                        })
                        .small()
                        .flex_none()
                        .text_color(if is_dir { theme.muted_foreground } else { name_color.opacity(0.8) }),
                    )
                    .when(glyph == "!", |el| el.child(div().text_color(color).child(glyph)))
                    .child(
                        h_flex()
                            .debug_selector(|| format!("tree-namebox:{debug_path}"))
                            .flex_1()
                            // Names stay readable in a narrow sidebar (the columns overflow instead).
                            .min_w(rems(6.0))
                            .gap_2()
                            .overflow_hidden()
                            .child(
                                div()
                                    .debug_selector(|| format!("tree-name:{debug_path}"))
                                    .flex_shrink_0()
                                    .min_w(rems(5.0))
                                    .max_w_full()
                                    .truncate()
                                    .text_color(name_color)
                                    .when(removed, |el| el.line_through())
                                    .child(name),
                            )
                            .when_some(detail, |el, d| {
                                el.child(div().min_w_0().truncate().text_sm().text_color(theme.muted_foreground).child(d))
                            }),
                    )
                    // The optional columns, right-aligned: notes · changed files · coverage · +/− · bar
                    // · sizes (only those chosen and not empty for every row: see column_layout).
                    .when_some(cols.notes, |el, w| {
                        el.child(
                            div()
                                .debug_selector(|| format!("tree-col-notes:{debug_path}"))
                                .w(w)
                                .flex_none()
                                .text_xs()
                                .text_right()
                                .text_color(theme.blue)
                                .when_some(notes, |el, n| el.child(notes_text(n))),
                        )
                    })
                    .when_some(cols.changed, |el, w| {
                        el.child(
                            div()
                                .debug_selector(|| format!("tree-col-changed:{debug_path}"))
                                .w(w)
                                .flex_none()
                                .text_xs()
                                .text_right()
                                .text_color(theme.muted_foreground)
                                .when(changed > 0, |el| el.child(changed.to_string())),
                        )
                    })
                    .when_some(cols.coverage, |el, w| {
                        el.child(
                            div()
                                .id(("coverage", ix))
                                .w(w)
                                .flex_none()
                                .flex()
                                .justify_center()
                                .when_some(coverage, |el, share| {
                                    let pct = share.percent().unwrap_or(0);
                                    el.child(coverage_ring(share.ratio().unwrap_or(0.0), theme.primary, theme.muted_foreground.opacity(0.5)))
                                        .tooltip(move |window, cx| {
                                            gpui_component::tooltip::Tooltip::new(format!("{pct} % read")).build(window, cx)
                                        })
                                }),
                        )
                    })
                    .when(cols.lines(), |el| {
                        el.child(line_cells(lines, &cols, theme.green, theme.red).debug_selector(|| format!("tree-col-lines:{debug_path}")))
                    })
                    .children(sizes.into_iter().enumerate().map(|(i, s)| {
                        div()
                            .debug_selector(|| format!("tree-col-size{i}:{debug_path}"))
                            .w(px(SIZE_W))
                            .flex_none()
                            .text_xs()
                            .text_right()
                            .text_color(theme.muted_foreground)
                            .child(s)
                    }))
                    .into_any_element(),
            );
        }
        out
    }

    fn render_summary(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let review_status = super::review_ui::status_text(&self.review, cx).map(|t| {
            let ratio = if self.review.read(cx).analysis.is_some() { self.review.update(cx, |r, _| r.total()).ratio().unwrap_or(1.0) } else { 0.0 };
            (t, ratio)
        });
        let theme = cx.theme();
        let p = self.session.progress();
        let tree = self.session.tree();
        let s = tree.nodes.first().map(|n| n.stats).unwrap_or_default();
        drop(tree);
        let state = if p.done {
            format!("{} entries in {:.0} ms", p.entries_seen, p.elapsed.as_secs_f64() * 1e3)
        } else {
            format!("Scanning… {} entries, {} dirs", p.entries_seen, p.dirs_scanned)
        };
        h_flex()
            .gap_3()
            .px_2()
            .py_1()
            .text_xs()
            .border_t_1()
            .border_color(theme.border)
            .child(div().text_color(theme.blue).child(format!("{} modified", s.modified)))
            .child(div().text_color(theme.green).child(format!("{} added", s.added)))
            .child(div().text_color(theme.red).child(format!("{} removed", s.removed)))
            .when(s.renamed > 0, |el| {
                el.child(div().text_color(theme.magenta).child(format!("{} renamed", s.renamed)))
            })
            .when(s.errors > 0, |el| el.child(div().text_color(theme.danger).child(format!("{} errors", s.errors))))
            .child(
                h_flex()
                    .gap_1()
                    .child(div().text_color(theme.green).child(format!("+{}", s.lines_added)))
                    .child(div().text_color(theme.red).child(format!("−{}", s.lines_removed))),
            )
            .child(div().flex_1())
            .when_some(review_status, |el, (text, ratio)| {
                el.child(
                    h_flex()
                        .id("review-status")
                        .gap_1()
                        .cursor_pointer()
                        .child(coverage_ring(ratio, theme.accent, theme.border))
                        .child(text)
                        .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("Review coverage of this comparison; click for the breakdown and how it is measured").build(window, cx))
                        .on_click(|_, window, cx| window.dispatch_action(Box::new(super::actions::ReviewCoverage), cx)),
                )
            })
            .child(div().text_color(theme.muted_foreground).child(state))
    }

    fn set_level(&mut self, level: CompareLevel, cx: &mut Context<Self>) {
        if self.opts.level != level {
            self.opts.level = level;
            self.refresh(cx);
        }
    }

    fn toggle_text_opts(&mut self, cx: &mut Context<Self>) {
        self.opts.text = match self.opts.text {
            Some(_) => None,
            None => Some(DiffOptions {
                ignore_eol: true,
                whitespace: fastdiff_core::WhitespaceMode::Change,
                ..Default::default()
            }),
        };
        self.refresh(cx);
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        use gpui_kit_assets::IconName as K;
        let level = match self.opts.level {
            CompareLevel::Content => "Content",
            CompareLevel::SizeMtime { .. } => "Size + time",
            CompareLevel::Size => "Size",
        };
        let current = self.opts.level;
        let this = cx.entity().downgrade();
        v_flex()
            .gap_1p5()
            .px_2()
            .py_1p5()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(Input::new(&self.filter_input).small().prefix(Icon::new(IconName::Search).small()))
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .justify_end()
                    // Layout: tree or flat list.
                    .child(
                        ButtonGroup::new("layout")
                            .outline()
                            .xsmall()
                            .child(Button::new("tree").icon(Icon::new(K::ListTree)).tooltip("Tree (Ctrl+Shift+L)").selected(!self.flat))
                            .child(Button::new("flat").icon(Icon::new(K::List)).tooltip("Flat list (Ctrl+Shift+L)").selected(self.flat))
                            .on_click(cx.listener(|this, ixs: &Vec<usize>, _, cx| {
                                let flat = ixs.first() == Some(&1);
                                if flat != this.flat {
                                    this.flat = flat;
                                    this.rebuild_rows();
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        ButtonGroup::new("expand")
                            .outline()
                            .xsmall()
                            .disabled(self.flat)
                            .child(Button::new("expand-all").icon(Icon::new(K::ChevronsUpDown)).tooltip("Expand all (Ctrl+Shift+])"))
                            .child(Button::new("collapse-all").icon(Icon::new(K::ChevronsDownUp)).tooltip("Collapse all (Ctrl+Shift+[)"))
                            .on_click(cx.listener(|this, ixs: &Vec<usize>, _, cx| {
                                this.set_all_expanded(ixs.first() != Some(&1), cx);
                            })),
                    )
                    // Which files are listed.
                    .child(
                        Button::new("same")
                            .icon(Icon::new(if self.show_same { K::Eye } else { K::EyeOff }))
                            .label("Identical")
                            .outline()
                            .xsmall()
                            .selected(self.show_same)
                            .tooltip("Show identical files (Ctrl+Shift+S)")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_same = !this.show_same;
                                this.rebuild_rows();
                                cx.notify();
                            })),
                    )
                    // How files are compared.
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                Button::new("level")
                                    .icon(Icon::new(K::Scale))
                                    .label(level)
                                    .dropdown_caret(true)
                                    .outline()
                                    .xsmall()
                                    .tooltip("How files are compared")
                                    .dropdown_menu(move |menu, _, _| {
                                        let item = |menu: PopupMenu, label: &'static str, l: CompareLevel| {
                                            let this = this.clone();
                                            menu.item(
                                                PopupMenuItem::new(label)
                                                    .checked(std::mem::discriminant(&current) == std::mem::discriminant(&l))
                                                    .on_click(move |_, _, cx| {
                                                        let _ = this.update(cx, |t, cx| t.set_level(l, cx));
                                                    }),
                                            )
                                        };
                                        let menu = item(menu, "Content", CompareLevel::Content);
                                        let menu = item(menu, "Size and modification time", CompareLevel::SizeMtime { tolerance_ns: 0 });
                                        item(menu, "Size only", CompareLevel::Size)
                                    }),
                            )
                            .child(
                                Button::new("textopts")
                                    .icon(Icon::new(K::Pilcrow))
                                    .label("Ignore EOL + space")
                                    .outline()
                                    .xsmall()
                                    .selected(self.opts.text.is_some())
                                    .tooltip("Treat files that differ only in line endings or whitespace as equal")
                                    .on_click(cx.listener(|this, _, _, cx| this.toggle_text_opts(cx))),
                            ),
                    )
                    .child(self.render_columns_button(cx))
                    .child(
                        Button::new("refresh")
                            .icon(Icon::new(K::RefreshCw))
                            .outline()
                            .xsmall()
                            .tooltip("Refresh (F5)")
                            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                    ),
            )
    }

    /// The Columns menu: which optional columns the file list shows (saved for all comparisons).
    fn render_columns_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity().downgrade();
        let has_sizes = self.show_sizes();
        Button::new("columns")
            .icon(Icon::new(gpui_kit_assets::IconName::Columns3Cog))
            .outline()
            .xsmall()
            .tooltip("Columns")
            .dropdown_menu(move |menu, _, cx| {
                let c = state::settings(cx).file_columns;
                let item = |menu: PopupMenu, label: &'static str, on: bool, enabled: bool, set: fn(&mut crate::config::FileColumns)| {
                    let this = this.clone();
                    menu.item(PopupMenuItem::new(label).checked(on).disabled(!enabled).on_click(move |_, _, cx| {
                        state::update_settings(cx, |s| set(&mut s.file_columns));
                        let _ = this.update(cx, |_, cx| cx.notify());
                    }))
                };
                let menu = item(menu, "Notes", c.notes, true, |c| c.notes = !c.notes);
                let menu = item(menu, "Changed files (folders)", c.changed, true, |c| c.changed = !c.changed);
                let menu = item(menu, "Coverage (review mode)", c.coverage, true, |c| c.coverage = !c.coverage);
                let menu = item(menu, "Lines (+/−)", c.lines, true, |c| c.lines = !c.lines);
                let menu = item(menu, "Change bar", c.bar, true, |c| c.bar = !c.bar);
                item(menu, "Sizes", c.sizes, has_sizes, |c| c.sizes = !c.sizes)
            })
    }

    /// Size columns only make sense when sizes are known (not for git trees).
    fn show_sizes(&self) -> bool {
        self.spec.repo.is_none()
    }

    /// The column titles, with the same widths and gaps as the rows (see `render_rows`).
    fn render_columns_header(&self, window: &Window, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let cols = self.column_layout(window.rem_size(), cx);
        let sources = &self.spec.sources;
        // gap_1 of the line cells.
        let gap = window.rem_size() * 0.25;
        // The +/− cells and the bar under one title.
        let lines_w = [cols.added, cols.removed, cols.bar.then_some(px(BAR_W))].into_iter().flatten().fold(None, |acc: Option<gpui::Pixels>, w| {
            Some(acc.map_or(w, |a| a + gap + w))
        });
        h_flex()
            .px_2()
            .gap_1p5()
            .h(px(22.0))
            .text_xs()
            .text_color(theme.muted_foreground)
            .border_b_1()
            .border_color(theme.border)
            .child(div().flex_1().min_w_0().truncate().child("Name"))
            .when_some(cols.notes, |el, w| {
                el.child(div().debug_selector(|| "tree-head-notes".into()).w(w).flex_none().text_right().child("◆"))
            })
            .when_some(cols.changed, |el, w| el.child(div().debug_selector(|| "tree-head-changed".into()).w(w).flex_none()))
            .when_some(cols.coverage, |el, w| el.child(div().debug_selector(|| "tree-head-coverage".into()).w(w).flex_none()))
            .when_some(lines_w, |el, w| {
                el.child(div().debug_selector(|| "tree-head-lines".into()).w(w).flex_none().text_right().truncate().child("Lines"))
            })
            .children(self.short_labels().into_iter().zip(sources.iter()).filter(|_| cols.sizes).enumerate().map(|(i, (name, s))| {
                div().id(SharedString::from(format!("col-{name}"))).debug_selector(move || format!("tree-head-size{i}")).w(px(SIZE_W)).flex_none().text_right().truncate().child(SharedString::from(name)).tooltip({
                    let full = s.label();
                    move |window, cx| gpui_component::tooltip::Tooltip::new(full.clone()).build(window, cx)
                })
            }))
    }
}

/// The +/− cells and the change bar, those of `cols` that are shown.
fn line_cells(lines: (u64, u64), cols: &ColumnLayout, green: Hsla, red: Hsla) -> gpui::Div {
    let (a, r) = lines;
    let total = a + r;
    // Bar length grows with the size of the change (1..=5 blocks), split by added/removed.
    let blocks: usize = match total {
        0 => 0,
        1..=4 => 1,
        5..=19 => 2,
        20..=99 => 3,
        100..=499 => 4,
        _ => 5,
    };
    let ga = if total == 0 {
        0
    } else {
        let mut g = ((a as f64 / total as f64) * blocks as f64).round() as usize;
        if a > 0 && g == 0 {
            g = 1;
        }
        if r > 0 && g == blocks && blocks > 1 {
            g -= 1;
        }
        g
    };
    let rb = blocks - ga;
    h_flex()
        .flex_none()
        .gap_1()
        .text_xs()
        .when_some(cols.added, |el, w| el.child(div().w(w).text_right().text_color(green).when(a > 0, |el| el.child(format!("+{}", short_count(a))))))
        .when_some(cols.removed, |el, w| el.child(div().w(w).text_right().text_color(red).when(r > 0, |el| el.child(format!("−{}", short_count(r))))))
        .when(cols.bar, |el| {
            el.child(div().w(px(BAR_W)).flex().justify_end().when(total > 0, |el| {
                el.child(
                    h_flex()
                        .w(px(24.0))
                        .gap(px(1.0))
                        .children((0..ga).map(move |_| div().w(px(4.0)).h(px(8.0)).bg(green)))
                        .children((0..rb).map(move |_| div().w(px(4.0)).h(px(8.0)).bg(red))),
                )
            }))
        })
}

/// 1234 → "1234", 12439 → "12.4k", 124390 → "124k", 1.2M.
pub fn short_count(n: u64) -> String {
    match n {
        0..10_000 => n.to_string(),
        10_000..100_000 => format!("{:.1}k", n as f64 / 1e3),
        100_000..1_000_000 => format!("{}k", n / 1000),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

/// A small ring that fills up with the read share (a pie wedge inside a circle).
pub fn coverage_ring(ratio: f32, fill: Hsla, track: Hsla) -> impl IntoElement {
    gpui::canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let d = bounds.size.width.min(bounds.size.height);
            let r = d / 2.0 - px(0.75);
            let c = bounds.center();
            let pt = |a: f32, rr: gpui::Pixels| gpui::point(c.x + rr * a.sin(), c.y - rr * a.cos());
            let mut ring = gpui::PathBuilder::stroke(px(1.2));
            ring.move_to(pt(0.0, r));
            ring.arc_to(gpui::point(r, r), px(0.0), false, true, pt(std::f32::consts::PI, r));
            ring.arc_to(gpui::point(r, r), px(0.0), false, true, pt(0.0, r));
            if let Ok(p) = ring.build() {
                window.paint_path(p, if ratio >= 0.9995 { fill } else { track });
            }
            if ratio > 0.0 && ratio < 0.9995 {
                let inner = r - px(1.6);
                let a = ratio * std::f32::consts::TAU;
                let mut pie = gpui::PathBuilder::fill();
                pie.move_to(c);
                pie.line_to(pt(0.0, inner));
                pie.arc_to(gpui::point(inner, inner), px(0.0), a > std::f32::consts::PI, true, pt(a, inner));
                pie.close();
                if let Ok(p) = pie.build() {
                    window.paint_path(p, fill);
                }
            } else if ratio >= 0.9995 {
                let mut dot = gpui::PathBuilder::fill();
                let inner = r - px(1.6);
                dot.move_to(pt(0.0, inner));
                dot.arc_to(gpui::point(inner, inner), px(0.0), false, true, pt(std::f32::consts::PI, inner));
                dot.arc_to(gpui::point(inner, inner), px(0.0), false, true, pt(0.0, inner));
                if let Ok(p) = dot.build() {
                    window.paint_path(p, fill);
                }
            }
        },
    )
    .size(px(12.0))
}

pub(super) fn status_style(s: Status, theme: &gpui_component::Theme) -> (&'static str, Hsla) {
    match s {
        Status::Modified => ("M", theme.blue),
        Status::Added => ("A", theme.green),
        Status::Removed => ("D", theme.red),
        Status::Renamed => ("R", theme.magenta),
        Status::RenamedAway => ("R", theme.muted_foreground),
        Status::TypeChanged => ("T", theme.yellow),
        Status::Error => ("!", theme.danger),
        Status::Same => ("", theme.muted_foreground),
        Status::SameFiltered => ("≈", theme.muted_foreground),
        Status::DodgySame => ("~", theme.muted_foreground),
        Status::Pending => ("…", theme.muted_foreground),
    }
}

pub fn human_size(n: u64) -> String {
    const U: [&str; 5] = ["B", "K", "M", "G", "T"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{n} B") } else if v < 10.0 { format!("{v:.1} {}", U[i]) } else { format!("{v:.0} {}", U[i]) }
}

impl Render for TreeView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let count = self.rows.len();
        let list = uniform_list("tree-rows", count, cx.processor(Self::render_rows))
            .track_scroll(&self.scroll)
            .flex_1()
            .min_h_0();
        v_flex()
            .id("tree-panel")
            .key_context(if state::settings(cx).vim_mode { "TreeCompare vim" } else { "TreeCompare" })
            .track_focus(&self.focus)
            .size_full()
            .overflow_hidden()
            .on_action(cx.listener(|this, _: &SelectDown, _, cx| this.move_selection(1, cx)))
            .on_action(cx.listener(|this, _: &SelectUp, _, cx| this.move_selection(-1, cx)))
            .on_action(cx.listener(|this, _: &SelectFirst, _, cx| this.move_selection(isize::MIN / 2, cx)))
            .on_action(cx.listener(|this, _: &ExpandAll, _, cx| this.set_all_expanded(true, cx)))
            .on_action(cx.listener(|this, _: &CollapseAll, _, cx| this.set_all_expanded(false, cx)))
            .on_action(cx.listener(|this, _: &SelectLast, _, cx| this.move_selection(isize::MAX / 2, cx)))
            .on_action(cx.listener(|this, _: &FocusList, window, cx| {
                window.focus(&this.focus, cx);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &KeepOpen, _, cx| {
                if let Some(id) = this.selected {
                    this.open_in_tab(id, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &Collapse, _, cx| {
                if let Some(id) = this.selected {
                    let tree = this.session.tree();
                    let n = tree.node(id);
                    let (is_dir, open, parent) = (n.is_dir(), this.is_expanded(&tree, id), n.parent);
                    drop(tree);
                    if is_dir && open {
                        this.toggle(id, cx);
                    } else if let Some(p) = parent.filter(|&p| p != CompareTree::ROOT) {
                        this.select(p, false, cx);
                    }
                }
            }))
            .on_action(cx.listener(|this, _: &Expand, _, cx| {
                if let Some(id) = this.selected {
                    let tree = this.session.tree();
                    let (is_dir, open) = (tree.node(id).is_dir(), this.is_expanded(&tree, id));
                    drop(tree);
                    if is_dir && !open {
                        this.toggle(id, cx);
                    }
                }
            }))
            .on_action(cx.listener(|this, _: &OpenSelected, window, cx| {
                if let Some(id) = this.selected {
                    this.open_node(id, cx);
                    this.focus_comparison_later(window, cx);
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &FocusFilter, window, cx| {
                this.filter_input.update(cx, |s, cx| s.focus(window, cx));
            }))
            .on_action(cx.listener(|this, _: &ToggleFlat, _, cx| {
                this.flat = !this.flat;
                this.rebuild_rows();
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleShowSame, _, cx| {
                this.show_same = !this.show_same;
                this.rebuild_rows();
                cx.notify();
            }))
            .child(self.render_toolbar(cx))
            .children(self.render_hidden_bar(cx))
            .child(self.render_columns_header(window, cx))
            .child(if count == 0 && self.session.is_done() {
                div()
                    .flex_1()
                    .p_4()
                    .text_color(theme.muted_foreground)
                    .child(if self.filter.is_empty() { "No differences" } else { "No matches" })
                    .into_any_element()
            } else {
                list.into_any_element()
            })
            .child(self.render_summary(cx))
    }
}

#[cfg(test)]
mod ui_tests {
    use super::*;
    use gpui::TestAppContext;

    /// A folder comparison of `files` (path, left text, right text) in a window of its own.
    fn tree_window<'a>(cx: &'a mut TestAppContext, name: &str, files: &[(&str, &str, &str)]) -> (Entity<TreeView>, &'a mut gpui::VisualTestContext, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("fastdiff-tree-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (path, a, b) in files {
            for (side, text) in [("a", a), ("b", b)] {
                let p = dir.join(side).join(path);
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(p, text).unwrap();
            }
        }
        // The default columns, whatever another test saved to the shared settings file.
        crate::ui::test_app(cx, |s| s.file_columns = crate::config::FileColumns::default());
        let spec = TreeSpec {
            sources: vec![Arc::new(fastdiff_tree::FsSource::new(dir.join("a"))), Arc::new(fastdiff_tree::FsSource::new(dir.join("b")))],
            repo: None,
            title: "test".into(),
        };
        let (view, cx) = cx.add_window_view(|window, cx| TreeView::new(spec, None, false, DiffOptions::default(), window, cx));
        // Draw again: the frame so far may be from before the scan was done (the poll's timer
        // doesn't run on the test clock).
        cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.wait_for_scan();
                cx.notify();
            })
        });
        cx.run_until_parked();
        (view, cx, dir)
    }

    fn bounds(cx: &mut gpui::VisualTestContext, sel: String) -> Option<gpui::Bounds<gpui::Pixels>> {
        cx.run_until_parked();
        cx.debug_bounds(Box::leak(sel.into_boxed_str()))
    }

    #[gpui::test]
    fn empty_columns_take_no_width(cx: &mut TestAppContext) {
        let long = "00 Plot 81 Spielleitung mit einem sehr langen Namen.md";
        let files = [(long, "a\nb\n", "a\nc\n"), ("d/f.txt", "1\n", "2\n")];
        let (view, cx, dir) = tree_window(cx, "cols-empty", &files);
        let rem = cx.update(|window, _| window.rem_size());
        // Notes: none in this comparison, so no notes column in the rows or the header.
        assert!(bounds(cx, format!("tree-col-notes:{long}")).is_none());
        assert!(bounds(cx, "tree-head-notes".into()).is_none());
        // Changed files: only folders have them; the column is there for the folder.
        assert!(bounds(cx, "tree-col-changed:d".into()).is_some());
        assert!(bounds(cx, format!("tree-col-changed:{long}")).is_some(), "a column is in every row");
        // A flat list has no folders: the changed files column goes away, and the name
        // reaches the +/− cells (only the row's gap between them).
        cx.update(|_, cx| view.update(cx, |v, cx| {
            v.flat = true;
            v.rebuild_rows();
            cx.notify();
        }));
        assert!(bounds(cx, format!("tree-col-changed:{long}")).is_none());
        let name_box = bounds(cx, format!("tree-namebox:{long}")).unwrap();
        let lines = bounds(cx, format!("tree-col-lines:{long}")).unwrap();
        assert_eq!(name_box.right() + rem * 0.375, lines.left(), "nothing between the name and the +/− cells");
        // The header's title of the +/− cells sits right above them.
        let head = bounds(cx, "tree-head-lines".into()).unwrap();
        assert!((head.left() - lines.left()).abs() <= px(1.0) && head.right() == lines.right(), "{head:?} above {lines:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn columns_are_chosen_and_saved(cx: &mut TestAppContext) {
        let long = "a rather long file name for the list.md";
        let files = [(long, "a\nb\n", "a\nc\n"), ("d/f.txt", "1\n", "2\n")];
        let (view, cx, dir) = tree_window(cx, "cols-choice", &files);
        assert!(bounds(cx, format!("tree-col-lines:{long}")).is_some());
        assert!(bounds(cx, format!("tree-col-size0:{long}")).is_some());
        assert!(bounds(cx, "tree-head-size1".into()).is_some());
        // Hide the line counts, the bar, the sizes and the changed files.
        cx.update(|_, cx| {
            state::update_settings(cx, |s| {
                s.file_columns.lines = false;
                s.file_columns.bar = false;
                s.file_columns.sizes = false;
                s.file_columns.changed = false;
            });
            view.update(cx, |_, cx| cx.notify());
        });
        for sel in [format!("tree-col-lines:{long}"), format!("tree-col-size0:{long}"), "tree-col-changed:d".into(), "tree-head-lines".into(), "tree-head-size0".into(), "tree-head-size1".into(), "tree-head-changed".into()] {
            assert!(bounds(cx, sel.clone()).is_none(), "{sel} is hidden");
        }
        // The name gets the whole row (up to the row's padding).
        let row = bounds(cx, format!("tree-row:{long}")).unwrap();
        let name_box = bounds(cx, format!("tree-namebox:{long}")).unwrap();
        let rem = cx.update(|window, _| window.rem_size());
        assert_eq!(name_box.right(), row.right() - rem * 0.5);
        // Saved for all comparisons: on disk, and a new comparison shows the same columns.
        let saved = crate::config::Settings::load().file_columns;
        assert_eq!((saved.lines, saved.bar, saved.sizes, saved.changed, saved.notes), (false, false, false, false, true));
        let other = cx.update(|window, cx| {
            let spec = view.read(cx).spec.clone();
            let other = cx.new(|cx| TreeView::new(spec, None, false, DiffOptions::default(), window, cx));
            other.update(cx, |v, _| v.wait_for_scan());
            other
        });
        let layout = cx.update(|window, cx| other.read(cx).column_layout(window.rem_size(), cx));
        assert!(layout.added.is_none() && layout.removed.is_none() && !layout.bar && !layout.sizes && layout.changed.is_none(), "{layout:?}");
        // Back to the defaults (the settings file is shared by the tests).
        cx.update(|_, cx| state::update_settings(cx, |s| s.file_columns = crate::config::FileColumns::default()));
        assert!(bounds(cx, format!("tree-col-lines:{long}")).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn expand_and_collapse_all(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!("fastdiff-tree-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (side, text) in [("a", "one\n"), ("b", "two\n")] {
            for f in ["x/y/f.txt", "z/g.txt"] {
                let p = dir.join(side).join(f);
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(p, text).unwrap();
            }
        }
        crate::ui::test_app(cx, |_| {});
        let spec = TreeSpec {
            sources: vec![Arc::new(fastdiff_tree::FsSource::new(dir.join("a"))), Arc::new(fastdiff_tree::FsSource::new(dir.join("b")))],
            repo: None,
            title: "test".into(),
        };
        let (view, cx) = cx.add_window_view(|window, cx| TreeView::new(spec, None, false, DiffOptions::default(), window, cx));
        let names = |view: &Entity<TreeView>, cx: &mut gpui::VisualTestContext| {
            cx.run_until_parked();
            cx.update(|_, cx| {
                view.update(cx, |v, _| {
                    v.session.wait();
                    v.rebuild_rows();
                    let tree = v.session.tree();
                    v.rows.iter().map(|r| tree.node(r.id).path.clone()).collect::<Vec<_>>()
                })
            })
        };
        let all = vec!["x", "x/y", "x/y/f.txt", "z", "z/g.txt"];
        assert_eq!(names(&view, cx), all, "changed folders open by default");
        cx.update(|window, cx| {
            let focus = view.read(cx).focus.clone();
            window.focus(&focus, cx);
            view.update(cx, |v, _| v.selected = None);
        });
        cx.simulate_keystrokes("ctrl-shift-[");
        assert_eq!(names(&view, cx), vec!["x", "z"]);
        cx.simulate_keystrokes("ctrl-shift-]");
        assert_eq!(names(&view, cx), all);
        // Collapsing keeps the selected file visible.
        cx.update(|_, cx| {
            view.update(cx, |v, _| {
                let id = v.session.tree().find("x/y/f.txt").unwrap();
                v.selected = Some(id);
            })
        });
        cx.simulate_keystrokes("ctrl-shift-[");
        assert_eq!(names(&view, cx), vec!["x", "x/y", "x/y/f.txt", "z"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn chevron_click_and_middle_click(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!("fastdiff-tree-test-click-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (side, text) in [("a", "one\n"), ("b", "two\n")] {
            std::fs::create_dir_all(dir.join(side).join("x")).unwrap();
            std::fs::write(dir.join(side).join("x/f.txt"), text).unwrap();
        }
        crate::ui::test_app(cx, |_| {});
        let spec = TreeSpec {
            sources: vec![Arc::new(fastdiff_tree::FsSource::new(dir.join("a"))), Arc::new(fastdiff_tree::FsSource::new(dir.join("b")))],
            repo: None,
            title: "test".into(),
        };
        let (view, cx) = cx.add_window_view(|window, cx| TreeView::new(spec, None, false, DiffOptions::default(), window, cx));
        let opened = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let o = opened.clone();
        let _sub = cx.update(|_, cx| {
            cx.subscribe(&view, move |_, ev: &TreeEvent, _| {
                if let TreeEvent::OpenInTab { path, .. } = ev {
                    o.borrow_mut().push(path.clone());
                }
            })
        });
        cx.update(|_, cx| view.update(cx, |v, _| v.wait_for_scan()));
        let rows = |cx: &mut gpui::VisualTestContext| {
            cx.update(|_, cx| cx.notify(view.entity_id()));
            cx.run_until_parked();
            cx.update(|_, cx| {
                let v = view.read(cx);
                let tree = v.session.tree();
                v.rows.iter().map(|r| tree.node(r.id).path.clone()).collect::<Vec<_>>()
            })
        };
        assert_eq!(rows(cx), vec!["x", "x/f.txt"]);
        let none = gpui::Modifiers::default();
        let chevron = cx.debug_bounds("tree-chevron:x").expect("chevron drawn").center();
        cx.simulate_click(chevron, none);
        assert_eq!(rows(cx), vec!["x"], "one click on the chevron closes the folder");
        cx.simulate_click(chevron, none);
        assert_eq!(rows(cx), vec!["x", "x/f.txt"], "and opens it again");
        let file = cx.debug_bounds("tree-row:x/f.txt").expect("row drawn").center();
        cx.simulate_mouse_down(file, gpui::MouseButton::Middle, none);
        cx.run_until_parked();
        assert_eq!(*opened.borrow(), vec!["x/f.txt".to_string()], "middle click opens a tab");
        let _ = std::fs::remove_dir_all(&dir);
    }

}
