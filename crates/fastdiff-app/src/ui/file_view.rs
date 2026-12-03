//! Side-by-side file comparison (2 or 3 panes), painted directly for speed.
//!
//! All panes share one vertical scroll position measured in display rows; filler rows keep the
//! panes aligned, so scrolling is always synchronized and costs nothing extra. Only the visible
//! rows are shaped and painted.

use std::cell::Cell;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use fastdiff_core::{
    Alignment, Diff3, DiffOptions, FileDiff, RowKind, TextFile, WhitespaceMode, diff3_texts,
    diff_texts, inline_diff,
};
use gpui::{
    AppContext as _,
    App, Bounds, ClipboardItem, Context, FocusHandle, Focusable, Font, Hsla, InteractiveElement,
    IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels,
    Point, Render, ScrollEvent, Styled, TextAlign,
    TextRun, Window, canvas, div, fill, font, point, prelude::FluentBuilder as _, px, size,
};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};

use super::actions::*;
use super::colors::DiffColors;
use super::syntax;
use gpui_component::highlighter::{HighlightTheme, SyntaxHighlighter};
use super::state;
use crate::config::{Bookmark, Origin};
use crate::input::FileSpec;

const OVERVIEW_W: f32 = 14.0;
const LINK_W: f32 = 22.0;
/// Lines longer than this get no intra-line diff.
const INLINE_MAX: usize = 4000;

/// Loaded files and their diff, computed off the UI thread.
pub struct DiffModel {
    pub files: Vec<Arc<TextFile>>,
    pub diff2: Option<FileDiff>,
    pub diff3: Option<Diff3>,
    pub load_time: Duration,
    pub diff_time: Duration,
}

impl DiffModel {
    pub fn compute(files: Vec<Arc<TextFile>>, opts: &DiffOptions, load_time: Duration) -> Self {
        let t = Instant::now();
        let (diff2, diff3) = if files.len() == 3 {
            (None, Some(diff3_texts(&files[0], &files[1], &files[2], opts)))
        } else {
            (Some(diff_texts(&files[0], &files[1], opts)), None)
        };
        Self { files, diff2, diff3, load_time, diff_time: t.elapsed() }
    }

    pub fn alignment(&self, context: Option<u32>) -> Alignment {
        match (&self.diff2, &self.diff3) {
            (Some(d), _) => Alignment::two_way(d, context),
            (_, Some(d)) => Alignment::three_way(d, context),
            _ => Alignment::default(),
        }
    }
}

/// A run of display rows belonging to one change (for the overview map and navigation).
#[derive(Clone, Copy, Debug)]
struct Span {
    start: u32,
    end: u32,
    kind: RowKind,
}

fn change_spans(align: &Alignment) -> Vec<Span> {
    let mut spans = Vec::with_capacity(align.change_rows.len());
    for &start in &align.change_rows {
        let first = align.rows[start as usize];
        let mut end = start + 1;
        while (end as usize) < align.rows.len() {
            let r = align.rows[end as usize];
            if r.chunk != first.chunk || matches!(r.kind, RowKind::Equal | RowKind::Fold(_)) {
                break;
            }
            end += 1;
        }
        spans.push(Span { start, end, kind: first.kind });
    }
    spans
}

/// Turn a 2-way side-by-side alignment into an inline (unified) one: each change becomes its
/// removed lines followed by its added lines. Returns the alignment, the source row in `base`
/// of every row, and for rows from a replace the partner line on the other side (for the
/// intra-line diff).
fn unify(base: &Alignment) -> (Alignment, Vec<u32>, Vec<Option<u32>>) {
    let n = base.rows.len();
    let mut rows = Vec::with_capacity(n + n / 8);
    let mut src = Vec::with_capacity(n + n / 8);
    let mut partners = Vec::with_capacity(n + n / 8);
    let mut change_rows = Vec::new();
    let is_change = |k: RowKind| matches!(k, RowKind::Replace | RowKind::Insert | RowKind::Delete);
    let mut i = 0;
    while i < n {
        let r = base.rows[i];
        if !is_change(r.kind) {
            rows.push(r);
            src.push(i as u32);
            partners.push(None);
            i += 1;
            continue;
        }
        let start = i;
        while i < n && base.rows[i].chunk == r.chunk && is_change(base.rows[i].kind) {
            i += 1;
        }
        change_rows.push(rows.len() as u32);
        for (side, kind) in [(0usize, RowKind::Delete), (1, RowKind::Insert)] {
            for (j, &br) in base.rows.iter().enumerate().take(i).skip(start) {
                if let Some(l) = br.lines[side] {
                    let mut lines = [None; 3];
                    lines[side] = Some(l);
                    rows.push(fastdiff_core::AlignedRow { lines, kind, chunk: br.chunk });
                    src.push(j as u32);
                    partners.push(if br.kind == RowKind::Replace { br.lines[1 - side] } else { None });
                }
            }
        }
    }
    let mut a = Alignment::default();
    a.panes = 2;
    a.rows = rows;
    a.change_rows = change_rows;
    (a, src, partners)
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Selection {
    pane: usize,
    anchor: u32,
    head: u32,
}

impl Selection {
    fn rows(&self) -> Range<u32> {
        self.anchor.min(self.head)..self.anchor.max(self.head) + 1
    }
}

/// Geometry of the last painted frame, used to map mouse positions.
#[derive(Clone, Copy, Debug, Default)]
struct Metrics {
    bounds: Bounds<Pixels>,
    row_h: f32,
    pane_w: f32,
    panes: usize,
}

impl Metrics {
    fn visible_rows(&self) -> f32 {
        if self.row_h <= 0.0 { 40.0 } else { f32::from(self.bounds.size.height) / self.row_h }
    }
    fn pane_x(&self, pane: usize) -> f32 {
        f32::from(self.bounds.origin.x) + pane as f32 * (self.pane_w + LINK_W)
    }
    fn overview_x(&self) -> f32 {
        f32::from(self.bounds.origin.x) + f32::from(self.bounds.size.width) - OVERVIEW_W
    }
    /// (pane, row) under a point, if inside a pane's text or gutter.
    fn hit(&self, p: Point<Pixels>, scroll_y: f32) -> Option<(usize, f32)> {
        let x = f32::from(p.x);
        let y = f32::from(p.y) - f32::from(self.bounds.origin.y);
        if y < 0.0 || self.row_h <= 0.0 {
            return None;
        }
        let row = scroll_y + y / self.row_h;
        (0..self.panes).find(|&i| x >= self.pane_x(i) && x < self.pane_x(i) + self.pane_w).map(|i| (i, row))
    }
}

pub enum FileViewEvent {
    /// Statistics changed (for tab titles / tree rows).
    Loaded,
}

impl gpui::EventEmitter<FileViewEvent> for FileDiffView {}

pub struct FileDiffView {
    specs: Vec<FileSpec>,
    labels: Vec<String>,
    model: Option<Arc<DiffModel>>,
    align: Arc<Alignment>,
    spans: Arc<Vec<Span>>,
    error: Option<String>,
    loading: bool,
    pub opts: DiffOptions,
    fold: bool,
    context: u32,
    scroll_y: f32,
    scroll_x: f32,
    current: Option<usize>,
    selection: Option<Selection>,
    selecting: bool,
    overview_drag: bool,
    metrics: Rc<Cell<Metrics>>,
    focus: FocusHandle,
    generation: u64,
    highlighters: Rc<Vec<Option<SyntaxHighlighter>>>,
    stamps: Vec<Option<(u64, std::time::SystemTime)>>,
    restore_scroll: Option<f32>,
    /// Inline (unified) layout instead of side by side; 2-way only.
    unified: bool,
    /// The side-by-side alignment; `align` is derived from it in inline mode.
    base_align: Arc<Alignment>,
    /// Inline mode: source row in `base_align` of each row of `align`.
    unified_src: Arc<Vec<u32>>,
    /// Inline mode: partner line on the other side, for rows that come from a replace.
    partners: Arc<Vec<Option<u32>>>,
    /// Comparison and file (inside a tree) this view shows, for bookmarks.
    bookmark_key: Option<(Origin, Option<String>)>,
    /// Line to show once the files are loaded.
    pending_line: Option<(usize, u32)>,
}

/// Size and mtime of the local files behind `specs` (None for non-local sides).
fn file_stamps(specs: &[FileSpec]) -> Vec<Option<(u64, std::time::SystemTime)>> {
    specs
        .iter()
        .map(|s| {
            let m = std::fs::metadata(s.local_path()?).ok()?;
            Some((m.len(), m.modified().ok()?))
        })
        .collect()
}

impl Focusable for FileDiffView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl FileDiffView {
    pub fn new(specs: Vec<FileSpec>, labels: Vec<String>, opts: DiffOptions, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            labels: (0..specs.len())
                .map(|i| labels.get(i).cloned().unwrap_or_else(|| specs[i].label()))
                .collect(),
            specs,
            model: None,
            align: Arc::new(Alignment::default()),
            spans: Arc::new(Vec::new()),
            error: None,
            loading: true,
            opts,
            fold: state::settings(cx).fold_unchanged,
            context: state::settings(cx).context_lines,
            scroll_y: 0.0,
            scroll_x: 0.0,
            current: None,
            selection: None,
            selecting: false,
            overview_drag: false,
            metrics: Rc::new(Cell::new(Metrics::default())),
            focus: cx.focus_handle(),
            generation: 0,
            highlighters: Rc::new(Vec::new()),
            stamps: Vec::new(),
            restore_scroll: None,
            unified: false,
            base_align: Arc::new(Alignment::default()),
            unified_src: Arc::new(Vec::new()),
            partners: Arc::new(Vec::new()),
            bookmark_key: None,
            pending_line: None,
        };
        this.unified = state::settings(cx).inline_view && this.specs.len() == 2;
        this.reload(cx);
        this
    }

    /// Reload files from disk/sources and recompute.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.stamps = file_stamps(&self.specs);
        self.generation += 1;
        let generation = self.generation;
        let specs = self.specs.clone();
        let opts = self.opts.clone();
        self.loading = true;
        let task = cx.background_spawn(async move {
            let t = Instant::now();
            let mut files = Vec::with_capacity(specs.len());
            for s in &specs {
                match s.load() {
                    Ok(bytes) => files.push(Arc::new(TextFile::from_bytes(bytes))),
                    Err(e) => return Err(format!("{}: {e}", s.label())),
                }
            }
            Ok(DiffModel::compute(files, &opts, t.elapsed()))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.loading = false;
                match result {
                    Ok(model) => {
                        this.error = None;
                        this.set_model(Arc::new(model));
                        this.start_highlighting(cx);
                    }
                    Err(e) => this.error = Some(e),
                }
                cx.emit(FileViewEvent::Loaded);
                cx.notify();
            });
        })
        .detach();
    }

    /// Reload (keeping the scroll position) if a file changed on disk since it was loaded.
    pub fn check_external_changes(&mut self, cx: &mut Context<Self>) {
        if self.loading || file_stamps(&self.specs) == self.stamps {
            return;
        }
        if self.model.is_some() {
            self.restore_scroll = Some(self.scroll_y);
        }
        self.reload(cx);
    }

    /// Parse all panes for syntax highlighting in the background.
    fn start_highlighting(&mut self, cx: &mut Context<Self>) {
        let Some(model) = self.model.clone() else { return };
        let generation = self.generation;
        let langs: Vec<Option<&'static str>> = self
            .specs
            .iter()
            .map(|s| match s {
                FileSpec::Path(p) => syntax::language_for(&p.to_string_lossy()),
                FileSpec::Source { path, .. } => syntax::language_for(path),
                FileSpec::Blank => None,
            })
            .collect();
        // Use any detected language for all panes (e.g. a temp file without extension).
        let fallback = langs.iter().flatten().next().copied();
        if fallback.is_none() {
            return;
        }
        let task = cx.background_spawn(async move {
            model
                .files
                .iter()
                .zip(langs)
                .map(|(f, l)| {
                    let lang = l.or(fallback)?;
                    if f.is_binary() { None } else { syntax::parse(lang, f.text(), f.max_line_len()) }
                })
                .collect::<Vec<_>>()
        });
        cx.spawn(async move |this, cx| {
            let hs = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.generation == generation {
                    this.highlighters = Rc::new(hs);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Recompute the diff with new options, reusing the loaded files.
    fn rediff(&mut self, cx: &mut Context<Self>) {
        let Some(model) = self.model.clone() else { return };
        self.generation += 1;
        let generation = self.generation;
        let opts = self.opts.clone();
        let task = cx.background_spawn(async move {
            DiffModel::compute(model.files.clone(), &opts, model.load_time)
        });
        cx.spawn(async move |this, cx| {
            let model = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.generation == generation {
                    let keep = this.scroll_y;
                    this.set_model(Arc::new(model));
                    this.scroll_y = keep.min(this.max_scroll());
                    cx.emit(FileViewEvent::Loaded);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn set_model(&mut self, model: Arc<DiffModel>) {
        self.model = Some(model);
        self.realign();
        if let Some(y) = self.restore_scroll.take() {
            self.current = None;
            self.scroll_y = y.min(self.max_scroll());
            return;
        }
        if let Some((pane, line)) = self.pending_line.take() {
            self.show_line(pane, line);
            return;
        }
        // Jump to the first change.
        self.current = None;
        if !self.spans.is_empty() {
            self.goto_change(0);
        } else {
            self.scroll_y = 0.0;
        }
    }

    fn realign(&mut self) {
        let Some(model) = &self.model else { return };
        self.base_align = Arc::new(model.alignment(self.fold.then_some(self.context)));
        self.derive_display();
    }

    /// Recompute the displayed alignment from `base_align` (inline or side by side).
    fn derive_display(&mut self) {
        if self.is_unified() {
            let (a, src, partners) = unify(&self.base_align);
            self.align = Arc::new(a);
            self.unified_src = Arc::new(src);
            self.partners = Arc::new(partners);
        } else {
            self.align = self.base_align.clone();
            self.unified_src = Arc::new(Vec::new());
            self.partners = Arc::new(Vec::new());
        }
        self.spans = Arc::new(change_spans(&self.align));
    }

    fn is_unified(&self) -> bool {
        self.unified && self.specs.len() == 2
    }

    fn toggle_unified(&mut self, cx: &mut Context<Self>) {
        if self.specs.len() != 2 {
            return;
        }
        let top = self.top_line();
        self.unified = !self.unified;
        self.derive_display();
        if let Some((pane, line)) = top {
            self.scroll_y = self.display_row_for_line(pane, line) as f32;
        }
        self.set_scroll(self.scroll_y);
        self.current = None;
        self.selection = None;
        cx.notify();
    }

    /// Display row showing `line` of `pane` (or the fold that hides it).
    fn display_row_for_line(&self, pane: usize, line: u32) -> usize {
        if !self.is_unified() {
            return self.align.row_for_line(pane, line);
        }
        let rows = &self.align.rows;
        let mut best = 0;
        for (i, r) in rows.iter().enumerate() {
            match (r.kind, r.lines[pane]) {
                (RowKind::Fold(n), Some(l)) if line >= l && line < l + n => return i,
                (_, Some(l)) if l == line => return i,
                (_, Some(l)) if l < line => best = i,
                (_, Some(_)) => break,
                _ => {}
            }
        }
        best
    }

    /// First (pane, line) visible at the top of the viewport.
    fn top_line(&self) -> Option<(usize, u32)> {
        let row = self.align.rows.get(self.scroll_y as usize)?;
        row.lines.iter().enumerate().find_map(|(i, l)| l.map(|l| (i, l)))
    }

    /// (pane, line) a new bookmark points at: the selection, else the line a third down the view.
    fn bookmark_target(&self) -> Option<(usize, u32)> {
        let row_line = |row: u32, prefer: Option<usize>| -> Option<(usize, u32)> {
            let r = self.align.rows.get(row as usize)?;
            if let Some(p) = prefer
                && let Some(l) = r.lines[p] {
                    return Some((p, l));
                }
            r.lines.iter().enumerate().rev().find_map(|(i, l)| l.map(|l| (i, l)))
        };
        if let Some(sel) = self.selection {
            let pane = if self.is_unified() { None } else { Some(sel.pane) };
            return row_line(sel.head, pane);
        }
        let probe = (self.scroll_y + self.metrics.get().visible_rows() / 3.0) as u32;
        row_line(probe.min(self.align.rows.len().saturating_sub(1) as u32), None)
    }

    pub fn set_bookmark_key(&mut self, origin: Option<Origin>, file: Option<String>) {
        self.bookmark_key = origin.map(|o| (o, file));
    }

    /// A bookmark for the current line, named `file:line`; None without a stored comparison.
    pub fn bookmark_draft(&self) -> Option<Bookmark> {
        let (origin, file) = self.bookmark_key.clone()?;
        let (pane, line) = self.bookmark_target()?;
        let shown = file.clone().unwrap_or_else(|| self.labels.get(pane).cloned().unwrap_or_default());
        let short = shown.rsplit(['/', '\\']).next().unwrap_or(&shown).to_string();
        Some(Bookmark { id: crate::config::new_id(), name: format!("{short}:{}", line + 1), origin, file, pane, line })
    }

    /// Lines of this view that carry a bookmark, per pane.
    fn bookmarked_lines(&self, cx: &App) -> Vec<Vec<u32>> {
        let mut out = vec![Vec::new(); self.specs.len()];
        let Some((origin, file)) = &self.bookmark_key else { return out };
        for b in state::bookmarks(cx) {
            if &b.origin == origin && &b.file == file && b.pane < out.len() {
                out[b.pane].push(b.line);
            }
        }
        out
    }

    /// Scroll to `line` of `pane` and select it (now, or once loaded).
    pub fn goto_line(&mut self, pane: usize, line: u32, cx: &mut Context<Self>) {
        if self.model.is_none() || self.loading {
            self.pending_line = Some((pane, line));
            return;
        }
        self.show_line(pane, line);
        cx.notify();
    }

    fn show_line(&mut self, pane: usize, line: u32) {
        let row = self.display_row_for_line(pane, line);
        if matches!(self.align.rows.get(row).map(|r| r.kind), Some(RowKind::Fold(_))) {
            self.expand_fold_row(row);
        }
        let row = self.display_row_for_line(pane, line) as u32;
        let vis = self.metrics.get().visible_rows();
        self.current = None;
        self.selection = Some(Selection { pane: if self.is_unified() { 0 } else { pane }, anchor: row, head: row });
        self.set_scroll(row as f32 - vis / 3.0);
    }

    fn max_scroll(&self) -> f32 {
        let m = self.metrics.get();
        (self.align.rows.len() as f32 - m.visible_rows() + 2.0).max(0.0)
    }

    fn set_scroll(&mut self, y: f32) {
        self.scroll_y = y.clamp(0.0, self.max_scroll());
    }

    fn goto_change(&mut self, idx: usize) {
        let Some(span) = self.spans.get(idx).copied() else { return };
        self.current = Some(idx);
        let vis = self.metrics.get().visible_rows();
        let len = (span.end - span.start) as f32;
        // Center the change, but keep its start visible.
        let target = span.start as f32 - ((vis - len) / 2.0).max(vis * 0.2).max(0.0).min(vis / 2.0);
        self.set_scroll(target);
    }

    fn current_from_scroll(&self) -> usize {
        // The first change at or after the top third of the viewport.
        let probe = (self.scroll_y + self.metrics.get().visible_rows() / 3.0) as u32;
        self.spans.partition_point(|s| s.end <= probe)
    }

    pub fn next_change(&mut self, cx: &mut Context<Self>) -> bool {
        let next = match self.current {
            Some(c) if self.span_visible(c) => c + 1,
            _ => self.current_from_scroll(),
        };
        if next < self.spans.len() {
            self.goto_change(next);
            cx.notify();
            true
        } else {
            false
        }
    }

    pub fn prev_change(&mut self, cx: &mut Context<Self>) -> bool {
        let cur = match self.current {
            Some(c) if self.span_visible(c) => c,
            _ => self.current_from_scroll(),
        };
        if cur > 0 {
            self.goto_change(cur - 1);
            cx.notify();
            true
        } else {
            false
        }
    }

    fn span_visible(&self, idx: usize) -> bool {
        let Some(s) = self.spans.get(idx) else { return false };
        let vis = self.metrics.get().visible_rows();
        (s.end as f32) > self.scroll_y && (s.start as f32) < self.scroll_y + vis
    }

    fn toggle_fold(&mut self, cx: &mut Context<Self>) {
        // Keep the line at the top of the viewport in place.
        let top = self.align.rows.get(self.scroll_y as usize).copied();
        self.fold = !self.fold;
        self.realign();
        if let Some(top) = top
            && let Some((pane, line)) = top.lines.iter().enumerate().find_map(|(i, l)| l.map(|l| (i, l))) {
                self.scroll_y = self.display_row_for_line(pane, line) as f32;
            }
        self.set_scroll(self.scroll_y);
        self.current = None;
        cx.notify();
    }

    fn expand_fold(&mut self, row: usize, cx: &mut Context<Self>) {
        self.expand_fold_row(row);
        cx.notify();
    }

    fn expand_fold_row(&mut self, row: usize) {
        let base_row = if self.is_unified() {
            match self.unified_src.get(row) {
                Some(&r) => r as usize,
                None => return,
            }
        } else {
            row
        };
        Arc::make_mut(&mut self.base_align).expand_fold(base_row);
        self.derive_display();
    }

    fn toggle_option(&mut self, f: impl FnOnce(&mut DiffOptions), cx: &mut Context<Self>) {
        f(&mut self.opts);
        self.rediff(cx);
        cx.notify();
    }

    fn cycle_whitespace(&mut self, cx: &mut Context<Self>) {
        self.opts.whitespace = match self.opts.whitespace {
            WhitespaceMode::Exact => WhitespaceMode::Trailing,
            WhitespaceMode::Trailing => WhitespaceMode::Change,
            WhitespaceMode::Change => WhitespaceMode::All,
            WhitespaceMode::All => WhitespaceMode::Exact,
        };
        self.rediff(cx);
        cx.notify();
    }

    fn copy_selection(&mut self, cx: &mut Context<Self>) {
        let (Some(sel), Some(model)) = (self.selection, &self.model) else { return };
        let mut out = String::new();
        for r in sel.rows() {
            let Some(row) = self.align.rows.get(r as usize) else { break };
            // Inline mode: the side the row shows (removed lines are only on the left).
            let pane = if self.is_unified() {
                if row.lines[1].is_some() && row.kind != RowKind::Delete { 1 } else { 0 }
            } else {
                sel.pane
            };
            let file = &model.files[pane];
            let sel = Selection { pane, ..sel };
            match row.kind {
                RowKind::Fold(n) => {
                    if let Some(l) = row.lines[sel.pane] {
                        for i in l..l + n {
                            out.push_str(file.line(i));
                            out.push('\n');
                        }
                    }
                }
                _ => {
                    if let Some(l) = row.lines[sel.pane] {
                        out.push_str(file.line(l));
                        out.push('\n');
                    }
                }
            }
        }
        cx.write_to_clipboard(ClipboardItem::new_string(out));
    }

    fn on_scroll(&mut self, ev: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        if ev.modifiers.control {
            return;
        }
        let m = self.metrics.get();
        let d = ev.delta.pixel_delta(px(m.row_h.max(1.0)));
        let (mut dx, dy) = (f32::from(d.x), f32::from(d.y));
        if ev.modifiers.shift && dx == 0.0 {
            dx = dy;
        } else {
            self.set_scroll(self.scroll_y - dy / m.row_h.max(1.0));
        }
        if dx != 0.0 {
            self.scroll_x = (self.scroll_x - dx).max(0.0);
        }
        cx.notify();
    }

    fn on_mouse_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        let m = self.metrics.get();
        if f32::from(ev.position.x) >= m.overview_x() {
            self.overview_drag = true;
            self.scroll_to_overview(ev.position.y, cx);
            return;
        }
        if let Some((pane, row)) = m.hit(ev.position, self.scroll_y) {
            let row = row as u32;
            if let Some(r) = self.align.rows.get(row as usize)
                && matches!(r.kind, RowKind::Fold(_)) {
                    self.expand_fold(row as usize, cx);
                    return;
                }
            if row as usize >= self.align.rows.len() {
                self.selection = None;
            } else if ev.modifiers.shift {
                if let Some(sel) = &mut self.selection {
                    sel.head = row;
                }
            } else {
                self.selection = Some(Selection { pane, anchor: row, head: row });
                self.selecting = true;
            }
            cx.notify();
        }
    }

    fn on_mouse_move(&mut self, ev: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if ev.pressed_button != Some(MouseButton::Left) {
            self.selecting = false;
            self.overview_drag = false;
            return;
        }
        if self.overview_drag {
            self.scroll_to_overview(ev.position.y, cx);
        } else if self.selecting {
            let m = self.metrics.get();
            let y = f32::from(ev.position.y) - f32::from(m.bounds.origin.y);
            let row = (self.scroll_y + y / m.row_h.max(1.0)).max(0.0) as u32;
            let row = row.min(self.align.rows.len().saturating_sub(1) as u32);
            if let Some(sel) = &mut self.selection
                && sel.head != row {
                    sel.head = row;
                    cx.notify();
                }
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.selecting = false;
        self.overview_drag = false;
    }

    fn scroll_to_overview(&mut self, y: Pixels, cx: &mut Context<Self>) {
        let m = self.metrics.get();
        let h = f32::from(m.bounds.size.height).max(1.0);
        let frac = ((f32::from(y) - f32::from(m.bounds.origin.y)) / h).clamp(0.0, 1.0);
        let target = frac * self.align.rows.len() as f32 - m.visible_rows() / 2.0;
        self.set_scroll(target);
        cx.notify();
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let changes = self.spans.len();
        let pos = match self.current {
            Some(c) => format!("{}/{}", c + 1, changes),
            None => format!("{changes}"),
        };
        let ws_label = match self.opts.whitespace {
            WhitespaceMode::Exact => "Whitespace: exact",
            WhitespaceMode::Trailing => "Whitespace: ignore trailing",
            WhitespaceMode::Change => "Whitespace: ignore changes",
            WhitespaceMode::All => "Whitespace: ignore all",
        };
        let stats = self.model.as_ref().and_then(|m| m.diff2.as_ref().map(|d| d.stats));
        h_flex()
            .gap_1()
            .px_2()
            .py_1()
            .overflow_hidden()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                Button::new("prev")
                    .icon(gpui_component::IconName::ArrowUp)
                    .ghost()
                    .small()
                    .tooltip("Previous change (Alt+↑)")
                    .disabled(changes == 0)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.prev_change(cx);
                    })),
            )
            .child(
                Button::new("next")
                    .icon(gpui_component::IconName::ArrowDown)
                    .ghost()
                    .small()
                    .tooltip("Next change (Alt+↓)")
                    .disabled(changes == 0)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.next_change(cx);
                    })),
            )
            .child(
                div()
                    .text_sm()
                    .flex_none()
                    .whitespace_nowrap()
                    .min_w(px(70.))
                    .child(if changes == 0 && !self.loading {
                        "no changes".to_string()
                    } else {
                        format!("{pos} changes")
                    }),
            )
            .when_some(stats, |el, s| {
                el.child(
                    h_flex()
                        .gap_1()
                        .text_sm()
                        .child(div().text_color(cx.theme().green).child(format!("+{}", s.added)))
                        .child(div().text_color(cx.theme().red).child(format!("−{}", s.removed))),
                )
            })
            .when_some(self.model.as_ref(), |el, m| {
                el.child(
                    div()
                        .text_xs()
                        .flex_none()
                        .whitespace_nowrap()
                        .text_color(cx.theme().muted_foreground)
                        .child(format!(
                            "load {:.0} ms · diff {:.0} ms",
                            m.load_time.as_secs_f64() * 1e3,
                            m.diff_time.as_secs_f64() * 1e3
                        )),
                )
            })
            .child(div().flex_1())
            .when(self.specs.len() == 2, |el| {
                el.child(
                    Button::new("layout")
                        .label(if self.unified { "Inline" } else { "Side by side" })
                        .icon(if self.unified { gpui_component::IconName::Menu } else { gpui_component::IconName::PanelLeft })
                        .ghost()
                        .small()
                        .tooltip("Side by side or inline view (Ctrl+Shift+I)")
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_unified(cx))),
                )
            })
            .child(
                Button::new("fold")
                    .label(if self.fold { "Show all" } else { "Changes only" })
                    .ghost()
                    .small()
                    .toggled(self.fold)
                    .tooltip("Fold unchanged regions (Ctrl+Shift+Z)")
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_fold(cx))),
            )
            .child(
                Button::new("ws")
                    .label(ws_label)
                    .ghost()
                    .small()
                    .tooltip("Cycle whitespace handling (Ctrl+Shift+W)")
                    .on_click(cx.listener(|this, _, _, cx| this.cycle_whitespace(cx))),
            )
            .child(
                Button::new("eol")
                    .label("Ignore EOL")
                    .ghost()
                    .small()
                    .toggled(self.opts.ignore_eol)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle_option(|o| o.ignore_eol = !o.ignore_eol, cx)
                    })),
            )
            .child(
                Button::new("case")
                    .label("Ignore case")
                    .ghost()
                    .small()
                    .toggled(self.opts.ignore_case)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle_option(|o| o.ignore_case = !o.ignore_case, cx)
                    })),
            )
            .child(
                Button::new("blank")
                    .label("Ignore blank lines")
                    .ghost()
                    .small()
                    .toggled(self.opts.ignore_blank_lines)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle_option(|o| o.ignore_blank_lines = !o.ignore_blank_lines, cx)
                    })),
            )
    }

    fn render_headers(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let mut row = h_flex().w_full().border_b_1().border_color(theme.border).bg(theme.title_bar);
        let unified = self.is_unified();
        for (i, label) in self.labels.iter().enumerate() {
            if i > 0 && !unified {
                row = row.child(div().w(px(LINK_W)).flex_none());
            }
            // "source  ·  path": the source (revision, folder) muted, the path in front.
            let (source, path) = match label.split_once("  ·  ") {
                Some((a, b)) => (Some(a.to_string()), b.to_string()),
                None => (None, label.clone()),
            };
            let info = self.model.as_ref().map(|m| {
                let f = &m.files[i];
                if f.is_binary() {
                    format!("binary, {} bytes", f.byte_len())
                } else {
                    let eol = match f.eol() {
                        fastdiff_core::Eol::Lf => "LF",
                        fastdiff_core::Eol::CrLf => "CRLF",
                        fastdiff_core::Eol::Cr => "CR",
                        fastdiff_core::Eol::Mixed => "mixed EOL",
                        fastdiff_core::Eol::None => "",
                    };
                    let nl = if f.ends_with_newline() || f.line_count() == 0 { "" } else { ", no final newline" };
                    format!("{} lines · {} {}{}", f.line_count(), f.encoding_name(), eol, nl)
                }
            });
            let side_color = if unified { if i == 0 { theme.red } else { theme.green } } else { theme.foreground };
            row = row.child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .px_3()
                    .py_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .min_w_0()
                            .text_sm()
                            .when(unified, |el| el.child(div().text_color(side_color).child(if i == 0 { "−" } else { "+" })))
                            .when_some(source, |el, src| {
                                el.child(div().flex_none().max_w(px(260.0)).truncate().text_color(theme.muted_foreground).child(src))
                            })
                            .child(div().min_w_0().truncate().child(path)),
                    )
                    .when_some(info, |el, info| {
                        el.child(div().text_xs().text_color(theme.muted_foreground).truncate().child(info))
                    }),
            );
        }
        row.child(div().w(px(OVERVIEW_W)).flex_none())
    }
}

impl Render for FileDiffView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = DiffColors::get(cx);
        let settings = state::settings(cx).clone();
        let marks = self.bookmarked_lines(cx);
        let theme = cx.theme();
        let font_family = theme.mono_font_family.clone();
        let font_size = theme.mono_font_size;
        let snapshot = PaintState {
            unified: self.is_unified(),
            partners: self.partners.clone(),
            marks,
            tab_width: settings.tab_width as usize,
            line_height: settings.line_height,
            inline_highlighting: settings.inline_highlighting,
            syntax: settings.syntax_highlighting,
            model: self.model.clone(),
            align: self.align.clone(),
            spans: self.spans.clone(),
            scroll_y: self.scroll_y,
            scroll_x: self.scroll_x,
            current: self.current.and_then(|c| self.spans.get(c).copied()),
            selection: self.selection,
            colors,
            font: font(font_family),
            font_size,
            metrics: self.metrics.clone(),
            panes: self.specs.len(),
            highlighters: self.highlighters.clone(),
            highlight_theme: theme.highlight_theme.clone(),
        };

        let body = if let Some(err) = &self.error {
            div().flex_1().p_4().text_color(theme.danger).child(err.clone()).into_any_element()
        } else if self.model.is_none() {
            div()
                .flex_1()
                .p_4()
                .text_color(theme.muted_foreground)
                .child("Loading…")
                .into_any_element()
        } else if let Some(m) = self.model.as_ref().filter(|m| m.files.iter().any(|f| f.is_binary())) {
            let same = m.files.iter().all(|f| f.byte_len() == m.files[0].byte_len())
                && m.diff2.as_ref().is_some_and(|d| d.identical());
            div()
                .flex_1()
                .p_4()
                .child(format!(
                    "Binary files {}",
                    if same { "are identical" } else { "differ" }
                ))
                .into_any_element()
        } else {
            div()
                .id("diff-body")
                .flex_1()
                .min_h_0()
                .overflow_hidden()
                .on_scroll(cx.listener(Self::on_scroll))
                .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
                .on_mouse_move(cx.listener(Self::on_mouse_move))
                .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
                .child(
                    canvas(|_, _, _| (), move |bounds, (), window, cx| snapshot.paint(bounds, window, cx))
                        .size_full(),
                )
                .into_any_element()
        };
        let _ = window;

        v_flex()
            .id("file-diff")
            .key_context("FileDiff")
            .track_focus(&self.focus)
            .size_full()
            .on_action(cx.listener(|this, _: &NextChange, _, cx| {
                this.next_change(cx);
            }))
            .on_action(cx.listener(|this, _: &PrevChange, _, cx| {
                this.prev_change(cx);
            }))
            .on_action(cx.listener(|this, _: &LineDown, _, cx| {
                this.set_scroll(this.scroll_y + 1.0);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &LineUp, _, cx| {
                this.set_scroll(this.scroll_y - 1.0);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &PageDown, _, cx| {
                let v = this.metrics.get().visible_rows();
                this.set_scroll(this.scroll_y + v - 2.0);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &PageUp, _, cx| {
                let v = this.metrics.get().visible_rows();
                this.set_scroll(this.scroll_y - v + 2.0);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &Top, _, cx| {
                this.set_scroll(0.0);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &Bottom, _, cx| {
                this.set_scroll(f32::MAX);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &CopySelection, _, cx| this.copy_selection(cx)))
            .on_action(cx.listener(|this, _: &ToggleFold, _, cx| this.toggle_fold(cx)))
            .on_action(cx.listener(|this, _: &CycleWhitespace, _, cx| this.cycle_whitespace(cx)))
            .on_action(cx.listener(|this, _: &ToggleIgnoreEol, _, cx| this.toggle_option(|o| o.ignore_eol = !o.ignore_eol, cx)))
            .on_action(cx.listener(|this, _: &ToggleIgnoreCase, _, cx| this.toggle_option(|o| o.ignore_case = !o.ignore_case, cx)))
            .on_action(cx.listener(|this, _: &ToggleIgnoreBlank, _, cx| {
                this.toggle_option(|o| o.ignore_blank_lines = !o.ignore_blank_lines, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleInline, _, cx| this.toggle_unified(cx)))
            .child(self.render_toolbar(cx))
            .child(self.render_headers(cx))
            .child(body)
    }
}

/// Everything the painter needs, captured at render time.
struct PaintState {
    unified: bool,
    partners: Arc<Vec<Option<u32>>>,
    /// Bookmarked lines per pane.
    marks: Vec<Vec<u32>>,
    tab_width: usize,
    line_height: f32,
    inline_highlighting: bool,
    syntax: bool,
    model: Option<Arc<DiffModel>>,
    align: Arc<Alignment>,
    spans: Arc<Vec<Span>>,
    scroll_y: f32,
    scroll_x: f32,
    current: Option<Span>,
    selection: Option<Selection>,
    colors: DiffColors,
    font: Font,
    font_size: Pixels,
    metrics: Rc<Cell<Metrics>>,
    panes: usize,
    highlighters: Rc<Vec<Option<SyntaxHighlighter>>>,
    highlight_theme: Arc<HighlightTheme>,
}

/// A line prepared for display: tabs expanded, cut to the visible column window.
struct DisplayLine {
    text: String,
    /// Highlight ranges in display columns relative to the window start.
    highlights: Vec<Range<usize>>,
    /// Color runs over `text`: (byte length, color).
    runs: Vec<(usize, Hsla)>,
}

/// Expand tabs and cut `line` to columns `[col_start, col_start + cols)`. `ranges` (intra-line
/// changes) and `colors` (syntax) are sorted byte ranges in `line`.
fn display_line(
    line: &str,
    col_start: usize,
    cols: usize,
    ranges: &[Range<usize>],
    colors: &[(Range<usize>, Hsla)],
    default: Hsla,
    tab_width: usize,
) -> DisplayLine {
    let col_end = col_start + cols;
    let mut text = String::with_capacity(cols.min(line.len()) + 8);
    let mut highlights: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    let mut runs: Vec<(usize, Hsla)> = Vec::new();
    let mut col = 0usize;
    let mut ci = 0usize;
    let push = |text: &mut String, runs: &mut Vec<(usize, Hsla)>, ch: char, color: Hsla| {
        text.push(ch);
        let n = ch.len_utf8();
        match runs.last_mut() {
            Some((len, c)) if *c == color => *len += n,
            _ => runs.push((n, color)),
        }
    };
    for (bi, ch) in line.char_indices() {
        if col >= col_end {
            break;
        }
        let w = if ch == '\t' { tab_width - col % tab_width } else { 1 };
        if col + w > col_start {
            while ci < colors.len() && colors[ci].0.end <= bi {
                ci += 1;
            }
            let color = match colors.get(ci) {
                Some((r, c)) if r.start <= bi => *c,
                _ => default,
            };
            match ch {
                '\t' => {
                    for c in col..col + w {
                        if c >= col_start && c < col_end {
                            push(&mut text, &mut runs, ' ', color);
                        }
                    }
                }
                c if c.is_control() => push(&mut text, &mut runs, '·', color),
                c => push(&mut text, &mut runs, c, color),
            }
        }
        col += w;
    }
    if !ranges.is_empty() {
        // Map byte ranges to columns with a second, cheap pass over the line prefix.
        let mut col = 0usize;
        let mut ri = 0usize;
        let mut open: Option<usize> = None;
        let clamp = |c: usize| c.clamp(col_start, col_end) - col_start;
        let close = |s: usize, e: usize, highlights: &mut Vec<Range<usize>>| {
            let (s, e) = (clamp(s), clamp(e));
            if s < e {
                highlights.push(s..e);
            }
        };
        for (bi, ch) in line.char_indices().chain(std::iter::once((line.len(), '\0'))) {
            while ri < ranges.len() {
                if open.is_none() && ranges[ri].start <= bi {
                    open = Some(col);
                }
                if let Some(s) = open
                    && ranges[ri].end <= bi {
                        close(s, col, &mut highlights);
                        open = None;
                        ri += 1;
                        continue;
                    }
                break;
            }
            if ri >= ranges.len() || col >= col_end {
                if let Some(s) = open.take() {
                    close(s, col, &mut highlights);
                }
                break;
            }
            col += if ch == '\t' { tab_width - col % tab_width } else { 1 };
        }
    }
    DisplayLine { text, highlights, runs }
}

impl PaintState {
    fn paint(self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        let Some(model) = self.model.clone() else { return };
        let c = self.colors;
        let text_system = window.text_system().clone();
        let font_id = text_system.resolve_font(&self.font);
        let char_w = text_system
            .advance(font_id, self.font_size, 'm')
            .map(|s| f32::from(s.width))
            .unwrap_or(f32::from(self.font_size) * 0.6);
        let row_h = (f32::from(self.font_size) * self.line_height).round();
        let unified = self.unified;
        let panes = if unified { 1 } else { self.panes };
        let width = f32::from(bounds.size.width);
        let pane_w = ((width - OVERVIEW_W - LINK_W * (panes as f32 - 1.0)) / panes as f32).max(10.0);
        let max_lines = model.files.iter().map(|f| f.line_count()).max().unwrap_or(0);
        let digits = (max_lines.max(1) as f32).log10().floor() as usize + 1;
        // Line numbers sit right-aligned with room on both sides, like an IDE gutter.
        let num_w = (digits as f32 + 2.0) * char_w;
        let gutter_w = if unified { 2.0 * num_w + 2.0 * char_w } else { num_w + char_w };
        let metrics = Metrics { bounds, row_h, pane_w, panes };
        self.metrics.set(metrics);

        let rows = &self.align.rows;
        let top = f32::from(bounds.origin.y);
        let first = self.scroll_y.floor().max(0.0) as usize;
        let frac = self.scroll_y - first as f32;
        let visible = (f32::from(bounds.size.height) / row_h).ceil() as usize + 1;
        let last = (first + visible).min(rows.len());
        let text_w = (pane_w - gutter_w).max(0.0);
        let col_start = (self.scroll_x / char_w).floor() as usize;
        let cols = (text_w / char_w).ceil() as usize + 2;
        let x_shift = -(self.scroll_x - col_start as f32 * char_w);

        let run = |len: usize, color: Hsla| TextRun {
            len,
            font: self.font.clone(),
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let paint_num = |window: &mut Window, cx: &mut App, num: u32, right: f32, y: f32, color: Hsla| {
            let s = (num + 1).to_string();
            let shaped = text_system.shape_line(s.clone().into(), self.font_size, &[run(s.len(), color)], None);
            let x = right - f32::from(shaped.width);
            let _ = shaped.paint(point(px(x), px(y)), px(row_h), TextAlign::Left, None, window, cx);
        };
        let marked = |pane: usize, line: u32| self.marks.get(pane).is_some_and(|m| m.contains(&line));

        for (vi, ri) in (first..last).enumerate() {
            let row = rows[ri];
            let y = top + (vi as f32 - frac) * row_h;
            let row_bounds = |x: f32, w: f32| Bounds::new(point(px(x), px(y)), size(px(w), px(row_h)));

            if let RowKind::Fold(n) = row.kind {
                let b = row_bounds(f32::from(bounds.origin.x), width - OVERVIEW_W);
                window.paint_quad(fill(b, c.fold_bg));
                let label = format!("⋯  {n} unchanged lines  ⋯");
                let shaped = text_system.shape_line(label.clone().into(), self.font_size, &[run(label.len(), c.muted_fg)], None);
                let lx = f32::from(bounds.origin.x) + (width - OVERVIEW_W) / 2.0 - f32::from(shaped.width) / 2.0;
                let _ = shaped.paint(point(px(lx), px(y)), px(row_h), TextAlign::Left, None, window, cx);
                continue;
            }

            if unified {
                // One column: old and new line numbers, a +/− sign, then the text of the side
                // the row shows (removed lines from the left file, everything else from the right).
                let side = if row.kind == RowKind::Delete || row.lines[1].is_none() { 0 } else { 1 };
                let Some(line) = row.lines[side] else { continue };
                let x0 = metrics.pane_x(0);
                if let Some(bg) = c.cell_bg(row.kind, true, side, 2) {
                    window.paint_quad(fill(row_bounds(x0, pane_w), bg));
                }
                if self.selection.is_some_and(|sel| sel.rows().contains(&(ri as u32))) {
                    window.paint_quad(fill(row_bounds(x0, pane_w), c.selection));
                }
                if row.lines.iter().enumerate().any(|(p, l)| l.is_some_and(|l| marked(p, l))) {
                    window.paint_quad(fill(row_bounds(x0, 3.0), c.accent));
                }
                if let Some(l) = row.lines[0] {
                    paint_num(window, cx, l, x0 + num_w - char_w, y, c.muted_fg);
                }
                if let Some(l) = row.lines[1] {
                    paint_num(window, cx, l, x0 + 2.0 * num_w - char_w, y, c.muted_fg);
                }
                let sign = match row.kind {
                    RowKind::Delete => Some(("−", c.del_strong)),
                    RowKind::Insert => Some(("+", c.add_strong)),
                    _ => None,
                };
                if let Some((sign, color)) = sign {
                    let shaped = text_system.shape_line(sign.into(), self.font_size, &[run(sign.len(), color.opacity(1.0))], None);
                    let _ = shaped.paint(point(px(x0 + 2.0 * num_w), px(y)), px(row_h), TextAlign::Left, None, window, cx);
                }
                let ranges = match (self.inline_highlighting, self.partners.get(ri).copied().flatten()) {
                    (true, Some(other)) => {
                        let (a, b) = if side == 0 { (line, other) } else { (other, line) };
                        let (sa, sb) = (model.files[0].line(a), model.files[1].line(b));
                        if sa.len() <= INLINE_MAX && sb.len() <= INLINE_MAX {
                            let d = inline_diff(sa, sb, INLINE_MAX);
                            if side == 0 { d.a } else { d.b }
                        } else {
                            Vec::new()
                        }
                    }
                    _ => Vec::new(),
                };
                self.paint_text(&model, side, line, &ranges, x0 + gutter_w, y, text_w, row_h, char_w, col_start, cols, x_shift, c.strong_for(row.kind, side, 2), window, cx);
                continue;
            }

            // Side by side. Inline diff for changed rows with lines on both sides (vs base in 3-way).
            let inline = if self.inline_highlighting { self.inline_ranges(&model, row) } else { None };

            for pane in 0..panes {
                let px0 = metrics.pane_x(pane);
                let line = row.lines[pane];
                if let Some(bg) = c.cell_bg(row.kind, line.is_some(), pane, panes) {
                    window.paint_quad(fill(row_bounds(px0, pane_w), bg));
                }
                if let Some(sel) = self.selection
                    && sel.pane == pane && sel.rows().contains(&(ri as u32)) {
                        window.paint_quad(fill(row_bounds(px0, pane_w), c.selection));
                    }
                let Some(line) = line else { continue };
                let is_marked = marked(pane, line);
                if is_marked {
                    window.paint_quad(fill(row_bounds(px0, 3.0), c.accent));
                }
                paint_num(window, cx, line, px0 + num_w - char_w, y, if is_marked { c.accent } else { c.muted_fg });
                let ranges: &[Range<usize>] = inline.as_ref().map(|r| r[pane].as_slice()).unwrap_or(&[]);
                self.paint_text(&model, pane, line, ranges, px0 + gutter_w, y, text_w, row_h, char_w, col_start, cols, x_shift, c.strong_for(row.kind, pane, panes), window, cx);
            }

            // Link strips between panes.
            if !matches!(row.kind, RowKind::Equal) {
                for pane in 0..panes.saturating_sub(1) {
                    let lx = metrics.pane_x(pane) + pane_w;
                    let col = c.marker(row.kind);
                    let shows = match row.kind {
                        RowKind::LeftChange => pane == 0,
                        RowKind::RightChange => pane == 1,
                        _ => true,
                    };
                    if shows {
                        window.paint_quad(fill(row_bounds(lx + 4.0, LINK_W - 8.0), col.opacity(0.55)));
                    }
                }
            }
        }

        // Current change outline.
        if let Some(span) = self.current {
            let y0 = top + (span.start as f32 - self.scroll_y) * row_h;
            let y1 = top + (span.end as f32 - self.scroll_y) * row_h;
            let w = width - OVERVIEW_W;
            let x0 = f32::from(bounds.origin.x);
            window.paint_quad(fill(Bounds::new(point(px(x0), px(y0 - 1.0)), size(px(w), px(1.5))), c.accent));
            window.paint_quad(fill(Bounds::new(point(px(x0), px(y1 - 0.5)), size(px(w), px(1.5))), c.accent));
        }

        // Pane separators.
        for pane in 0..panes.saturating_sub(1) {
            let lx = metrics.pane_x(pane) + pane_w;
            for x in [lx, lx + LINK_W - 1.0] {
                window.paint_quad(fill(
                    Bounds::new(point(px(x), bounds.origin.y), size(px(1.0), bounds.size.height)),
                    c.border,
                ));
            }
        }

        self.paint_overview(bounds, row_h, window);
    }

    /// Paint one line of `pane` with syntax colors and intra-line highlights, clipped to the
    /// text column.
    #[allow(clippy::too_many_arguments)]
    fn paint_text(
        &self,
        model: &DiffModel,
        pane: usize,
        line: u32,
        ranges: &[Range<usize>],
        tx: f32,
        y: f32,
        text_w: f32,
        row_h: f32,
        char_w: f32,
        col_start: usize,
        cols: usize,
        x_shift: f32,
        strong: Hsla,
        window: &mut Window,
        cx: &mut App,
    ) {
        let file = &model.files[pane];
        let colors = match (self.syntax, self.highlighters.get(pane)) {
            (true, Some(Some(h))) => syntax::line_colors(h, file.line_range(line), &self.highlight_theme),
            _ => Vec::new(),
        };
        let dl = display_line(file.line(line), col_start, cols, ranges, &colors, self.colors.fg, self.tab_width);
        let clip = Bounds::new(point(px(tx), px(y)), size(px(text_w), px(row_h)));
        let text_system = window.text_system().clone();
        window.with_content_mask(Some(gpui::ContentMask { bounds: clip }), |window| {
            for h in &dl.highlights {
                let hx = tx + x_shift + h.start as f32 * char_w;
                let hw = (h.end - h.start) as f32 * char_w;
                window.paint_quad(fill(Bounds::new(point(px(hx), px(y)), size(px(hw), px(row_h))), strong));
            }
            if !dl.text.is_empty() {
                let runs: Vec<TextRun> = dl
                    .runs
                    .iter()
                    .map(|&(len, color)| TextRun {
                        len,
                        font: self.font.clone(),
                        color,
                        background_color: None,
                        underline: None,
                        strikethrough: None,
                    })
                    .collect();
                let shaped = text_system.shape_line(dl.text.into(), self.font_size, &runs, None);
                let _ = shaped.paint(point(px(tx + x_shift), px(y)), px(row_h), TextAlign::Left, None, window, cx);
            }
        });
    }

    fn inline_ranges(&self, model: &DiffModel, row: fastdiff_core::AlignedRow) -> Option<[Vec<Range<usize>>; 3]> {
        let files = &model.files;
        type Ranges = Vec<Range<usize>>;
        let pair = |a: usize, b: usize| -> Option<(Ranges, Ranges)> {
            let (la, lb) = (row.lines[a]?, row.lines[b]?);
            let (sa, sb) = (files[a].line(la), files[b].line(lb));
            if sa.len() > INLINE_MAX || sb.len() > INLINE_MAX {
                return None;
            }
            let d = inline_diff(sa, sb, INLINE_MAX);
            Some((d.a, d.b))
        };
        let mut out: [Vec<Range<usize>>; 3] = Default::default();
        match (self.panes, row.kind) {
            (2, RowKind::Replace) => {
                let (a, b) = pair(0, 1)?;
                out[0] = a;
                out[1] = b;
            }
            (3, RowKind::LeftChange) => {
                let (a, b) = pair(0, 1)?;
                out[0] = a;
                out[1] = b;
            }
            (3, RowKind::RightChange) => {
                let (b, r) = pair(1, 2)?;
                out[1] = b;
                out[2] = r;
            }
            (3, RowKind::Conflict | RowKind::BothSame) => {
                if let Some((l, _)) = pair(0, 1) {
                    out[0] = l;
                }
                if let Some((_, r)) = pair(1, 2) {
                    out[2] = r;
                }
            }
            _ => return None,
        }
        Some(out)
    }

    fn paint_overview(&self, bounds: Bounds<Pixels>, row_h: f32, window: &mut Window) {
        let c = self.colors;
        let total = self.align.rows.len().max(1) as f32;
        let x = f32::from(bounds.origin.x) + f32::from(bounds.size.width) - OVERVIEW_W;
        let top = f32::from(bounds.origin.y);
        let h = f32::from(bounds.size.height);
        window.paint_quad(fill(
            Bounds::new(point(px(x), px(top)), size(px(OVERVIEW_W), px(h))),
            c.overview_bg,
        ));
        let scale = h / total;
        for span in self.spans.iter() {
            let y0 = top + span.start as f32 * scale;
            let hh = ((span.end - span.start) as f32 * scale).max(2.0);
            window.paint_quad(fill(
                Bounds::new(point(px(x + 2.0), px(y0)), size(px(OVERVIEW_W - 4.0), px(hh))),
                c.marker(span.kind),
            ));
        }
        let vis = h / row_h;
        let vy = top + self.scroll_y * scale;
        let vh = (vis * scale).max(6.0).min(h);
        window.paint_quad(fill(Bounds::new(point(px(x), px(vy)), size(px(OVERVIEW_W), px(vh))), c.viewport));
    }
}
