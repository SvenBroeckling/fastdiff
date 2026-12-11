//! Side-by-side file comparison (2 or 3 panes), painted directly for speed.
//!
//! All panes share one vertical scroll position measured in display rows; filler rows keep the
//! panes aligned, so scrolling is always synchronized and costs nothing extra. Only the visible
//! rows are shaped and painted.

use std::cell::Cell;
use std::path::PathBuf;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use fastdiff_core::{
    Alignment, Diff3, DiffOptions, FileDiff, RowKind, TextFile, WhitespaceMode, diff3_texts,
    diff_texts, inline_diff,
};
use gpui::{
    AppContext as _,
    App, Bounds, ClipboardItem, Context, DismissEvent, Entity, FocusHandle, Focusable, Font, Hsla, InteractiveElement,
    IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels,
    Point, Render, ScrollEvent, Styled, Subscription, TextAlign,
    TextRun, TransformationMatrix, Window, anchored, canvas, deferred, div, fill, font, point, prelude::FluentBuilder as _, px, size,
};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _,
    button::{Button, ButtonGroup, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{DropdownMenu as _, PopupMenu, PopupMenuItem},
    v_flex,
};
use super::search::{self, Match, Pattern, Search};
use crate::definition::{self, Definition};
use gpui_component::WindowExt as _;

use super::actions::*;
use super::colors::DiffColors;
use super::gutter::{self, GutterAction, GutterItem, GutterKind};
use super::syntax;
use super::text_select::{self, Object, Pos, Span as CharSpan, char_class};
use gpui_component::highlighter::{HighlightTheme, SyntaxHighlighter};
use super::state;
use crate::config::{Bookmark, Origin};
use crate::input::FileSpec;
use fastdiff_annotations::Kind;

/// The origin and fallback label a comparison key is made from.
type ComparisonInput = (Option<Origin>, String);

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

/// What a selection takes in.
#[derive(Clone, Copy, Debug, PartialEq)]
enum SelKind {
    /// Whole lines: rows `anchor..=head`.
    Lines,
    /// Characters from (`anchor`, `anchor_col`) to (`head`, `col`). `inclusive` (vim visual
    /// mode) takes in the char under the cursor; else the cursor sits before it, as in an editor.
    Chars { inclusive: bool },
}

/// The selection of one pane; `head` is also the (vim) cursor row, `col` the cursor's char
/// index in that row's line.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Selection {
    pane: usize,
    anchor: u32,
    head: u32,
    col: u32,
    /// The char index at `anchor` where a char-wise selection starts.
    anchor_col: u32,
    kind: SelKind,
}

impl Selection {
    /// Just the cursor, nothing selected.
    fn caret(pane: usize, row: u32, col: u32) -> Self {
        Selection { pane, anchor: row, head: row, col, anchor_col: col, kind: SelKind::Lines }
    }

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
    char_w: f32,
    gutter_w: f32,
    /// The icon lane at the left of each pane's gutter (0 with the compact gutter).
    lane_w: f32,
}

impl Metrics {
    fn visible_rows(&self) -> f32 {
        if self.row_h <= 0.0 { 40.0 } else { f32::from(self.bounds.size.height) / self.row_h }
    }
    /// Text columns that fit in a pane (the wrap width).
    fn text_cols(&self) -> usize {
        if self.char_w <= 0.0 { 0 } else { ((self.pane_w - self.gutter_w) / self.char_w).floor().max(8.0) as usize }
    }
    fn pane_x(&self, pane: usize) -> f32 {
        f32::from(self.bounds.origin.x) + pane as f32 * (self.pane_w + LINK_W)
    }
    fn overview_x(&self) -> f32 {
        f32::from(self.bounds.origin.x) + f32::from(self.bounds.size.width) - OVERVIEW_W
    }
    /// (pane, visual line, x inside the pane's text) under a point, if inside a pane.
    fn hit(&self, p: Point<Pixels>, scroll_y: f32) -> Option<(usize, f32, f32)> {
        let x = f32::from(p.x);
        let y = f32::from(p.y) - f32::from(self.bounds.origin.y);
        if y < 0.0 || self.row_h <= 0.0 {
            return None;
        }
        let v = scroll_y + y / self.row_h;
        (0..self.panes)
            .find(|&i| x >= self.pane_x(i) && x < self.pane_x(i) + self.pane_w)
            .map(|i| (i, v, x - self.pane_x(i) - self.gutter_w))
    }
}

/// Soft-wrap layout: the visual line each display row starts at.
struct Wrap {
    cols: usize,
    tab: usize,
    /// The alignment this layout belongs to (pointer identity).
    align: usize,
    /// `rows + 1` entries; row `r` covers visual lines `offsets[r]..offsets[r + 1]`.
    offsets: Vec<u32>,
}

/// The vim find bar (`/` and `?`) while it is open.
struct FindBar {
    input: Entity<InputState>,
    backward: bool,
    /// Cursor and scroll position to return to on Escape.
    origin: (Option<Selection>, f32),
    _sub: Subscription,
}

/// Lines and rows the cursor keeps between itself and the window edge.
const SCROLL_OFF: f32 = 3.0;

/// Display width of a line in columns (tabs expanded).
fn line_width(line: &str, tab: usize) -> u32 {
    if !line.contains('\t') {
        return line.chars().count() as u32;
    }
    let mut col = 0usize;
    for ch in line.chars() {
        col += if ch == '\t' { tab - col % tab } else { 1 };
    }
    col as u32
}

/// Display column of char `idx` of `line`.
fn char_to_col(line: &str, idx: usize, tab: usize) -> usize {
    let mut col = 0usize;
    for ch in line.chars().take(idx) {
        col += if ch == '\t' { tab - col % tab } else { 1 };
    }
    col
}

/// Char index of `line` at the (fractional) display column `fcol`. `boundary` false: the char
/// under it (clamped to the last char). `boundary` true: the nearest place between two chars,
/// as an editor puts its caret: the right half of a char (or past the line's end) counts as
/// the place after it.
fn char_at(line: &str, fcol: f32, tab: usize, boundary: bool) -> usize {
    let mut c = 0usize;
    let mut n = 0usize;
    for ch in line.chars() {
        let w = if ch == '\t' { tab - c % tab } else { 1 };
        if fcol < (c + w) as f32 {
            return if boundary && fcol >= c as f32 + w as f32 / 2.0 { n + 1 } else { n };
        }
        c += w;
        n += 1;
    }
    if boundary { n } else { n.saturating_sub(1) }
}

/// Start of the word before char `col` (vim `b`), None at the line start.
fn word_start_before(chars: &[char], col: usize) -> Option<usize> {
    let mut i = col;
    while i > 0 && char_class(chars[i - 1]) == 0 {
        i -= 1;
    }
    if i == 0 {
        return None;
    }
    let class = char_class(chars[i - 1]);
    while i > 0 && char_class(chars[i - 1]) == class {
        i -= 1;
    }
    Some(i)
}

/// Start of the next word after char `col` (vim `w`), None at the line end.
fn word_start_after(chars: &[char], col: usize) -> Option<usize> {
    let mut i = col;
    if let Some(&c) = chars.get(i) {
        let class = char_class(c);
        while i < chars.len() && char_class(chars[i]) == class {
            i += 1;
        }
    }
    while i < chars.len() && char_class(chars[i]) == 0 {
        i += 1;
    }
    (i < chars.len()).then_some(i)
}

/// End of the word at or after char `col + 1` (vim `e`), None at the line end.
fn word_end_after(chars: &[char], col: usize) -> Option<usize> {
    let mut i = col + 1;
    while i < chars.len() && char_class(chars[i]) == 0 {
        i += 1;
    }
    if i >= chars.len() {
        return None;
    }
    let class = char_class(chars[i]);
    while i + 1 < chars.len() && char_class(chars[i + 1]) == class {
        i += 1;
    }
    Some(i)
}

/// The place after the end of the word at or after char `col` (Ctrl+Shift+→), None at the
/// line end.
fn word_end_before(chars: &[char], col: usize) -> Option<usize> {
    let mut i = col;
    while i < chars.len() && char_class(chars[i]) == 0 {
        i += 1;
    }
    if i >= chars.len() {
        return None;
    }
    let class = char_class(chars[i]);
    while i < chars.len() && char_class(chars[i]) == class {
        i += 1;
    }
    Some(i)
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
    /// The drag started in the text (not the line numbers): it selects characters.
    drag_chars: bool,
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
    file_path: Option<String>,
    /// Per pane: the folder its paths are relative to (folder and git comparisons), so that
    /// annotations find the file on disk; for git revisions the working tree.
    note_roots: Vec<Option<PathBuf>>,
    /// Annotations on this view's files, per pane: located lines (0-based) and what to draw.
    notes: Arc<Vec<Vec<NoteMark>>>,
    /// The icon lane's items (see `gutter`), sorted; rebuilt at every render.
    gutter: Rc<Vec<GutterItem>>,
    /// Display row of each line per pane, for the alignment it was built from.
    row_index: (usize, Rc<Vec<Vec<u32>>>),
    /// The gutter items under the mouse (pane, display row) for the hover list.
    hover: Option<(Point<Pixels>, Vec<String>)>,
    /// The empty lane cell under the mouse (pane, line): it shows a faint "+".
    lane_plus: Option<(usize, u32)>,
    /// The right-click menu (where it opens, the menu, its dismiss subscription).
    context_menu: Option<(Point<Pixels>, Entity<PopupMenu>, Subscription)>,
    note_list: Vec<(usize, fastdiff_annotations::Annotation, u32, u32)>,
    _notes_sub: Option<Subscription>,
    /// The model changed: read the notes again at the next render.
    notes_dirty: bool,
    /// Outside a file list: the comparison's key, worked out in the background (it asks git),
    /// with the origin and fallback it belongs to. `comparison_for` is what is being worked out.
    comparison_cache: Option<(ComparisonInput, (fastdiff_annotations::ComparisonKey, String))>,
    comparison_for: Option<ComparisonInput>,
    _comparison_task: Option<gpui::Task<()>>,
    /// The review is the view's own (made from that key), not its file list's or buffer's.
    own_review: bool,
    /// Line to show once the files are loaded.
    pending_line: Option<(usize, u32)>,
    /// Soft wrap as the settings ask for it, and the layout for the current width.
    wrap_on: bool,
    wrap: Option<Arc<Wrap>>,
    /// Display width of every line per pane (for wrapping), and the tab width they used.
    widths: Option<(usize, Vec<Arc<Vec<u32>>>)>,
    tab_width: usize,
    vim: bool,
    /// Vim visual line mode: the selection grows from `anchor` as the cursor moves.
    visual: bool,
    /// Set while Shift+arrow extends the selection (without vim, other moves clear it).
    extend: bool,
    search: Option<Search>,
    find_bar: Option<FindBar>,
    /// Go to definition: positions to go back / forward to (file pane, line, char column).
    jumps_back: Vec<(usize, u32, u32)>,
    jumps_fwd: Vec<(usize, u32, u32)>,
    /// The running lookup; set to cancel it when a new one starts.
    lookup_cancel: Option<Arc<AtomicBool>>,
    /// Review mode: the comparison's review, and this view's own analysis of its file (line
    /// identities and costs for its current diff), with the index of each line in it per pane
    /// (`u32::MAX`: not a changed line).
    review: Option<Entity<super::review::Review>>,
    review_file: Option<Arc<fastdiff_review::FileReview>>,
    review_for: usize,
    review_idx: Arc<Vec<Vec<u32>>>,
    review_scroll: f32,
    review_marks: (u64, usize, Option<Arc<Vec<Vec<u8>>>>),
    _review_sub: Option<Subscription>,
    _review_task: gpui::Task<()>,
    /// A review buffer: excerpts of many files stacked into this view's two texts.
    buffer: Option<Arc<super::buffer::BufferInfo>>,
    /// Syntax items (functions, impls, …) per pane, for the sticky header; for model `items.0`.
    items: (usize, Arc<Vec<Vec<fastdiff_review::Item>>>),
    _items_task: gpui::Task<()>,
    /// The running lookup shows the definition in a peek instead of jumping.
    peek_pending: bool,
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
            drag_chars: false,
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
            file_path: None,
            note_roots: Vec::new(),
            notes: Arc::new(Vec::new()),
            gutter: Rc::new(Vec::new()),
            row_index: (0, Rc::new(Vec::new())),
            hover: None,
            lane_plus: None,
            context_menu: None,
            note_list: Vec::new(),
            _notes_sub: None,
            notes_dirty: true,
            comparison_cache: None,
            comparison_for: None,
            _comparison_task: None,
            own_review: false,
            pending_line: None,
            wrap_on: state::settings(cx).wrap_lines,
            wrap: None,
            widths: None,
            tab_width: state::settings(cx).tab_width as usize,
            vim: state::settings(cx).vim_mode,
            visual: false,
            extend: false,
            search: None,
            find_bar: None,
            jumps_back: Vec::new(),
            jumps_fwd: Vec::new(),
            lookup_cancel: None,
            review: None,
            review_file: None,
            review_for: 0,
            review_idx: Arc::new(Vec::new()),
            review_scroll: 0.0,
            review_marks: (u64::MAX, 0, None),
            _review_sub: None,
            _review_task: gpui::Task::ready(()),
            buffer: None,
            items: (0, Arc::new(Vec::new())),
            _items_task: gpui::Task::ready(()),
            peek_pending: false,
        };
        this.unified = state::settings(cx).inline_view && this.specs.len() == 2;
        if cx.has_global::<super::annotations::Notes>() {
            this._notes_sub = Some(cx.observe_global::<super::annotations::Notes>(|this, cx| this.refresh_notes(cx)));
        }
        this.reload(cx);
        this
    }

    /// Reload files from disk/sources and recompute.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.update_comparison(true, cx);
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
                FileSpec::Memory { syntax, .. } => syntax.as_deref().and_then(syntax::language_for),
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
        self.notes_dirty = true;
        self.widths = None;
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
        self.update_wrap();
    }

    // --- Vertical layout. `scroll_y` counts visual lines; without wrapping a row is one line.

    /// The wrap layout, if wrapping and it belongs to the current alignment.
    fn wrap(&self) -> Option<&Wrap> {
        self.wrap.as_deref().filter(|w| w.align == Arc::as_ptr(&self.align) as usize)
    }

    /// Visual line row `r` starts at.
    fn row_top(&self, r: usize) -> f32 {
        match self.wrap() {
            Some(w) => w.offsets[r.min(w.offsets.len() - 1)] as f32,
            None => r as f32,
        }
    }

    /// Row shown at visual line `v`.
    fn row_at(&self, v: f32) -> usize {
        let n = self.align.rows.len();
        if n == 0 {
            return 0;
        }
        let v = v.max(0.0);
        match self.wrap() {
            Some(w) => w.offsets.partition_point(|&o| o as f32 <= v).saturating_sub(1).min(n - 1),
            None => (v as usize).min(n - 1),
        }
    }

    /// Total number of visual lines.
    fn vtotal(&self) -> f32 {
        match self.wrap() {
            Some(w) => *w.offsets.last().unwrap_or(&0) as f32,
            None => self.align.rows.len() as f32,
        }
    }

    /// Pane whose text a row shows in the inline view (removed lines from the left file,
    /// everything else from the right).
    fn unified_side(row: &fastdiff_core::AlignedRow) -> usize {
        if row.kind == RowKind::Delete || row.lines[1].is_none() { 0 } else { 1 }
    }

    /// Recompute the wrap layout if wrapping is on and the width, tab width or alignment
    /// changed. The row at the top of the view stays there.
    fn update_wrap(&mut self) {
        let cols = self.metrics.get().text_cols();
        let Some(model) = self.model.clone() else {
            self.wrap = None;
            return;
        };
        let align_ptr = Arc::as_ptr(&self.align) as usize;
        if !self.wrap_on || cols == 0 {
            if self.wrap.is_some() {
                let top = self.row_at(self.scroll_y);
                self.wrap = None;
                self.scroll_y = top as f32;
            }
            return;
        }
        let tab = self.tab_width;
        if self.wrap.as_ref().is_some_and(|w| w.cols == cols && w.tab == tab && w.align == align_ptr) {
            return;
        }
        // Keep the top row when only the width changed (after a new alignment the caller
        // positions the view itself).
        let anchor = (self.wrap.is_none() || self.wrap().is_some()).then(|| {
            let top = self.row_at(self.scroll_y);
            (top, self.scroll_y - self.row_top(top))
        });
        if self.widths.as_ref().is_none_or(|(t, _)| *t != tab) {
            let widths = model
                .files
                .iter()
                .map(|f| Arc::new((0..f.line_count()).map(|l| line_width(f.line(l), tab)).collect::<Vec<u32>>()))
                .collect();
            self.widths = Some((tab, widths));
        }
        let widths = &self.widths.as_ref().unwrap().1;
        let unified = self.is_unified();
        let lines_of = |pane: usize, l: u32| -> u32 {
            let w = widths[pane].get(l as usize).copied().unwrap_or(0) as usize;
            w.div_ceil(cols).max(1) as u32
        };
        let rows = &self.align.rows;
        let mut offsets = Vec::with_capacity(rows.len() + 1);
        let mut acc = 0u32;
        offsets.push(0);
        for row in rows.iter() {
            let h = match row.kind {
                RowKind::Fold(_) => 1,
                _ if unified => {
                    let side = Self::unified_side(row);
                    row.lines[side].map_or(1, |l| lines_of(side, l))
                }
                _ => row.lines.iter().enumerate().filter_map(|(p, l)| l.map(|l| lines_of(p, l))).max().unwrap_or(1),
            };
            acc += h;
            offsets.push(acc);
        }
        self.wrap = Some(Arc::new(Wrap { cols, tab, align: align_ptr, offsets }));
        if let Some((top, frac)) = anchor {
            self.scroll_y = self.row_top(top) + frac.min(self.row_top(top + 1) - self.row_top(top));
        }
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
            self.scroll_y = self.row_top(self.display_row_for_line(pane, line));
        }
        self.set_scroll(self.scroll_y);
        self.current = None;
        self.selection = None;
        self.visual = false;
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
        let row = self.align.rows.get(self.row_at(self.scroll_y))?;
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
        let probe = self.row_at(self.scroll_y + self.metrics.get().visible_rows() / 3.0) as u32;
        row_line(probe, None)
    }

    // --- Review -----------------------------------------------------------------------------

    pub fn set_review(&mut self, review: Entity<super::review::Review>, cx: &mut Context<Self>) {
        self.own_review = false;
        self._review_sub = Some(cx.observe(&review, |_, _, cx| cx.notify()));
        self.review = Some(review);
        self.review_for = 0;
    }

    /// Show a review buffer: its line identities count for `review`.
    pub fn set_buffer(&mut self, info: Arc<super::buffer::BufferInfo>, review: Entity<super::review::Review>, cx: &mut Context<Self>) {
        self.fold = false;
        // Excerpts from many files read better in one column at full width.
        self.unified = true;
        self.set_review(review, cx);
        let fr = info.built.review.clone();
        let mut idx: Vec<Vec<u32>> = (0..2).map(|s| vec![u32::MAX; info.built.origin[s].len()]).collect();
        for (i, l) in fr.lines.iter().enumerate() {
            if let Some(slot) = idx[l.side.index()].get_mut(l.line as usize) {
                *slot = i as u32;
            }
        }
        self.review_idx = Arc::new(idx);
        self.review_file = Some(Arc::new(fr));
        self.review_for = usize::MAX;
        self.review_marks.0 = u64::MAX;
        self.buffer = Some(info);
        cx.notify();
    }

    pub fn buffer(&self) -> Option<&Arc<super::buffer::BufferInfo>> {
        self.buffer.as_ref()
    }

    /// The identifier under the cursor.
    pub fn word_at_cursor(&self) -> Option<String> {
        let (pane, line, col) = self.cursor_location()?;
        let text = self.line_text(pane, line)?;
        let chars: Vec<char> = text.chars().collect();
        let is_w = |c: char| c.is_alphanumeric() || c == '_';
        let mut s = (col as usize).min(chars.len());
        if s == chars.len() || !is_w(chars[s]) {
            if s > 0 && is_w(chars[s - 1]) {
                s -= 1;
            } else {
                return None;
            }
        }
        let mut e = s;
        while s > 0 && is_w(chars[s - 1]) {
            s -= 1;
        }
        while e < chars.len() && is_w(chars[e]) {
            e += 1;
        }
        Some(chars[s..e].iter().collect())
    }

    /// Space in focus mode: confirm the unit at the cursor, then the next unread line.
    fn confirm_and_next(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(review), Some(fr)) = (self.review.clone(), self.review_file.clone()) else { return };
        if let Some(i) = self.review_cursor_line() {
            let hash = fr.units[fr.lines[i].unit as usize].hash;
            if !review.read(cx).confirmed.contains(&hash) {
                review.update(cx, |r, cx| r.set_confirmed(hash, true, cx));
            }
        }
        self.step_unread(false, window, cx);
    }

    /// Which commit of a git comparison brought the cursor line (git blame within the range).
    fn which_commit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((pane, line, _)) = self.cursor_location() else { return };
        let origin = self.bookmark_key.as_ref().map(|(o, _)| o.clone());
        let (Some(o), Some(path)) = (origin, self.file_path.clone()) else {
            window.push_notification("Which commit: only in git comparisons.", cx);
            return;
        };
        let Some(repo) = o.repo.clone() else {
            window.push_notification("Which commit: only in git comparisons.", cx);
            return;
        };
        if pane == 0 {
            window.push_notification("Which commit: put the cursor on the new side.", cx);
            return;
        }
        let range = match o.paths.as_slice() {
            [] => "HEAD..".to_string(),
            [one] if one.contains("...") => {
                let (a, b) = one.split_once("...").unwrap_or((one, ""));
                format!("{}..{}", crate::ui::review_git::merge_base(&repo, a, if b.is_empty() { "HEAD" } else { b }).unwrap_or_else(|| a.to_string()), b)
            }
            [one] if one.contains("..") => one.clone(),
            [one] => format!("{one}.."),
            [a, b, ..] => format!("{a}..{b}"),
        };
        let task = cx.background_spawn(async move { crate::ui::review_git::blame_line(&repo, &range, &path, line + 1) });
        cx.spawn_in(window, async move |_, cx| {
            let msg = task.await;
            let _ = cx.update(|window, cx| window.push_notification(msg, cx));
        })
        .detach();
    }

    /// p: pin the unit at the cursor to the comparison's pinboard (again: unpin it).
    fn pin_unit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(review), Some(fr)) = (self.review.clone(), self.review_file.clone()) else {
            window.push_notification("Pinning works in folder and git comparisons.", cx);
            return;
        };
        let Some(i) = self.review_cursor_line() else {
            window.push_notification("Put the cursor on a changed line to pin its unit.", cx);
            return;
        };
        let l = &fr.lines[i];
        let unit = &fr.units[l.unit as usize];
        let path = match &self.buffer {
            Some(b) => b.built.real(l.side, l.line).and_then(|(f, _)| b.paths.get(f).cloned()),
            None => Some(self.review_path()),
        };
        let Some(path) = path else { return };
        let name = if unit.symbol.is_empty() { path.clone() } else { unit.symbol.clone() };
        let on = review.update(cx, |r, cx| r.toggle_pin(&path, unit.hash, cx));
        window.push_notification(if on { format!("Pinned: {name} (Review › Open Buffer › Pinboard)") } else { format!("Unpinned: {name}") }, cx);
    }

    /// Enter / gf in a buffer: the cursor line's file in the comparison, at that line.
    fn open_excerpt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(info) = self.buffer.clone() else { return };
        let Some((pane, line, _)) = self.cursor_location() else { return };
        let side = if pane == 0 { fastdiff_review::Side::Old } else { fastdiff_review::Side::New };
        let target = info.built.real(side, line).or_else(|| {
            // On a header or note: the excerpt's first line.
            let n = info.built.excerpt_at(side, line)?;
            let e = &info.built.excerpts[n];
            Some((e.file, if pane == 0 { e.old.start } else { e.new.start }))
        });
        if let Some((file, real)) = target
            && let Some(path) = info.paths.get(file)
        {
            window.dispatch_action(Box::new(RevealDefinition { path: path.clone(), pane, line: real }), cx);
        }
    }

    /// Still reading or diffing the files.
    pub fn is_loading(&self) -> bool {
        self.loading || (self.model.is_none() && self.error.is_none())
    }

    pub fn review(&self) -> Option<&Entity<super::review::Review>> {
        self.review.as_ref()
    }

    fn review_mode(&self, cx: &App) -> bool {
        self.review.as_ref().is_some_and(|r| r.read(cx).mode())
    }

    /// "61 % read" for this file in review mode, with the ratio for the ring.
    fn review_status(&self, cx: &App) -> Option<(String, f32)> {
        let review = self.review.as_ref()?.read(cx);
        if !review.mode() {
            return None;
        }
        let Some(fr) = self.review_file.as_ref() else { return Some(("Review · analyzing…".into(), 0.0)) };
        let (mut read, mut total) = (0.0f32, 0.0f32);
        for l in &fr.lines {
            total += l.cost;
            read += review.line_read(l.hash, l.cost).min(l.cost);
        }
        if total <= 0.0 {
            return Some(("Review · nothing to read".into(), 1.0));
        }
        let ratio = read / total;
        let pct = if read >= total * 0.999 { 100 } else { ((ratio * 100.0).floor() as u32).min(99) };
        Some((format!("{pct} % of the file read"), ratio))
    }

    /// ]u / [u: the next changed line that is not read yet (wraps; then the next file).
    fn step_unread(&mut self, back: bool, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(review), Some(fr)) = (self.review.clone(), self.review_file.clone()) else { return };
        if !self.review_mode(cx) {
            window.push_notification("Review mode is off (Ctrl+Shift+R).", cx);
            return;
        }
        let rows_of = self.line_rows();
        let r = review.read(cx);
        let mut lines: Vec<(u32, usize)> = fr
            .lines
            .iter()
            .filter(|l| l.cost > 0.0 && r.line_read(l.hash, l.cost) < l.cost * 0.999)
            .filter_map(|l| {
                let p = l.side.index();
                let row = *rows_of.get(p)?.get(l.line as usize)?;
                Some((row, p))
            })
            .collect();
        self.step_rows(&mut lines, back, "Everything in this file is read.", window, cx);
    }

    /// ]f / [f: the next line you flagged.
    fn step_flagged(&mut self, back: bool, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(review), Some(fr)) = (self.review.clone(), self.review_file.clone()) else { return };
        let rows_of = self.line_rows();
        let r = review.read(cx);
        let mut lines: Vec<(u32, usize)> = r
            .flags
            .iter()
            .filter_map(|f| fr.lines.iter().find(|l| l.hash == f.hash))
            .filter_map(|l| {
                let p = l.side.index();
                Some((*rows_of.get(p)?.get(l.line as usize)?, p))
            })
            .collect();
        self.step_rows(&mut lines, back, "No flagged lines in this file.", window, cx);
    }

    /// Display row of every line per pane (folded lines: their fold's row).
    fn line_rows(&self) -> Vec<Vec<u32>> {
        let n = self.model.as_ref().map_or(0, |m| m.files.len());
        let mut idx: Vec<Vec<u32>> = (0..n).map(|p| vec![0; self.model.as_ref().map_or(0, |m| m.files[p].line_count() as usize)]).collect();
        for (ri, row) in self.align.rows.iter().enumerate() {
            let span = if let RowKind::Fold(k) = row.kind { k } else { 1 };
            for (p, l) in row.lines.iter().enumerate().take(n) {
                if let Some(l) = *l {
                    for i in l..l + span {
                        if let Some(slot) = idx[p].get_mut(i as usize) {
                            *slot = ri as u32;
                        }
                    }
                }
            }
        }
        idx
    }

    fn step_rows(&mut self, rows: &mut Vec<(u32, usize)>, back: bool, none: &str, window: &mut Window, cx: &mut Context<Self>) {
        rows.sort();
        rows.dedup_by_key(|r| r.0);
        if rows.is_empty() {
            window.push_notification(none.to_string(), cx);
            return;
        }
        let here = self.selection.map(|s| s.head);
        let target = match (here, back) {
            (Some(h), false) => rows.iter().find(|r| r.0 > h).or(rows.first()),
            (Some(h), true) => rows.iter().rev().find(|r| r.0 < h).or(rows.last()),
            (None, _) => rows.first(),
        };
        if let Some(&(row, pane)) = target
            && let Some((p, l)) = self.line_at(row, pane)
        {
            self.jump_to(p, l, 0, cx);
        }
    }

    /// The analysis line at the cursor.
    fn review_cursor_line(&self) -> Option<usize> {
        let (pane, line, _) = self.cursor_location()?;
        self.review_line(pane, line)
    }

    /// x: confirm the unit at the cursor (again: take it back).
    fn confirm_unit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(review), Some(fr)) = (self.review.clone(), self.review_file.clone()) else { return };
        if !self.review_mode(cx) {
            window.push_notification("Review mode is off (Ctrl+Shift+R).", cx);
            return;
        }
        let Some(i) = self.review_cursor_line() else {
            window.push_notification("Put the cursor on a changed line to confirm its unit.", cx);
            return;
        };
        let Some(u) = fr.units.get(fr.lines[i].unit as usize) else { return };
        let (hash, name) = (u.hash, if u.symbol.is_empty() { "these lines".to_string() } else { u.symbol.clone() });
        let on = !review.read(cx).confirmed.contains(&hash);
        review.update(cx, |r, cx| r.set_confirmed(hash, on, cx));
        window.push_notification(if on { format!("Confirmed: {name}") } else { format!("Confirmation taken back: {name}") }, cx);
    }

    /// ? / !: flag the cursor line as unclear or as a concern (again: remove the flag).
    fn flag_line(&mut self, concern: bool, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(review), Some(fr)) = (self.review.clone(), self.review_file.clone()) else { return };
        if !self.review_mode(cx) {
            window.push_notification("Review mode is off (Ctrl+Shift+R).", cx);
            return;
        }
        let Some(i) = self.review_cursor_line() else {
            window.push_notification("Flags go on changed lines.", cx);
            return;
        };
        let l = fr.lines[i].clone();
        let path = self.review_path();
        let kind = if concern { "!" } else { "?" };
        review.update(cx, |r, cx| r.toggle_flag(l.hash, kind, &path, l.side, l.line, cx));
    }

    /// This view's file in its comparison (the review's key for it).
    pub fn review_path(&self) -> String {
        self.file_path.clone().unwrap_or_else(|| {
            self.specs
                .last()
                .map(|s| {
                    let l = s.label();
                    std::path::Path::new(&l).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or(l)
                })
                .unwrap_or_default()
        })
    }

    /// Find the review of this view's comparison (kept tabs and file comparisons find it by
    /// their origin) and, in review mode, analyze this view's file.
    /// The syntax items of the panes, read in the background when the files change.
    fn sync_items(&mut self, cx: &mut Context<Self>) {
        let Some(model) = self.model.clone() else { return };
        let key = Arc::as_ptr(&model) as usize;
        if self.items.0 == key || self.buffer.is_some() {
            return;
        }
        self.items.0 = key;
        let names: Vec<String> = self
            .specs
            .iter()
            .map(|s| match s {
                FileSpec::Path(p) => p.to_string_lossy().into_owned(),
                FileSpec::Source { path, .. } => path.clone(),
                _ => String::new(),
            })
            .collect();
        let fallback = names.iter().find(|n| syntax::language_for(n).is_some()).cloned().unwrap_or_default();
        let task = cx.background_spawn(async move {
            model
                .files
                .iter()
                .enumerate()
                .map(|(p, f)| {
                    let n = names.get(p).filter(|n| syntax::language_for(n).is_some()).unwrap_or(&fallback);
                    if n.is_empty() || f.line_count() > 50_000 { Vec::new() } else { super::review::items_for(n, f) }
                })
                .collect::<Vec<_>>()
        });
        self._items_task = cx.spawn(async move |this, cx| {
            let items = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.items.0 == key {
                    this.items.1 = Arc::new(items);
                    cx.notify();
                }
            });
        });
    }

    fn sync_review(&mut self, cx: &mut Context<Self>) {
        if self.specs.len() != 2 || self.buffer.is_some() {
            return;
        }
        if self.review.is_none() {
            // The comparison key asks git: it is worked out in the background, and the review
            // comes once it is there.
            let input = self.comparison_input();
            let Some((key, label)) = self.comparison_cache.as_ref().filter(|(i, _)| *i == input).map(|(_, k)| k.clone()) else {
                self.update_comparison(false, cx);
                return;
            };
            let r = super::review::get_for(key, label, cx);
            self.set_review(r, cx);
            self.own_review = true;
        }
        let Some(review) = self.review.clone() else { return };
        if self.file_path.is_none() && !review.read(cx).has_source() {
            let job = super::review::Job { path: self.review_path(), old_path: None, old: self.specs[0].clone(), new: self.specs[1].clone() };
            let opts = self.opts.clone();
            review.update(cx, |r, cx| r.set_source(Arc::new(move |_: &App| Some(vec![job.clone()])), opts, cx));
        }
        let Some(model) = self.model.clone() else { return };
        let key = Arc::as_ptr(&model) as usize;
        if !review.read(cx).mode() || self.review_for == key || model.files.len() != 2 {
            return;
        }
        self.review_for = key;
        let (path, opts) = (self.review_path(), self.opts.clone());
        let m = model.clone();
        let task = cx
            .background_executor()
            .spawn(async move { super::review::analyze_pair(&path, Some(&m.files[0]), Some(&m.files[1]), &opts) });
        self._review_task = cx.spawn(async move |this, cx| {
            let fr = task.await;
            let _ = this.update(cx, |this, cx| {
                let mut idx: Vec<Vec<u32>> = model.files.iter().map(|f| vec![u32::MAX; f.line_count() as usize]).collect();
                for (i, l) in fr.lines.iter().enumerate() {
                    if let Some(slot) = idx[l.side.index()].get_mut(l.line as usize) {
                        *slot = i as u32;
                    }
                }
                this.review_idx = Arc::new(idx);
                this.review_file = Some(Arc::new(fr));
                this.review_marks.0 = u64::MAX;
                cx.notify();
            });
        });
    }

    /// The changed line at (pane, line): its index in the view's analysis.
    fn review_line(&self, pane: usize, line: u32) -> Option<usize> {
        let i = *self.review_idx.get(pane)?.get(line as usize)?;
        (i != u32::MAX).then_some(i as usize)
    }

    /// Per pane, per line: 0 not a changed line, 1 unread, 2 partly read, 3 read.
    fn review_marks(&mut self, cx: &App) -> Option<Arc<Vec<Vec<u8>>>> {
        let review = self.review.as_ref()?.read(cx);
        if !review.mode() {
            return None;
        }
        let fr = self.review_file.as_ref()?;
        let key = (review.version, self.review_for);
        if (self.review_marks.0, self.review_marks.1) == key {
            return self.review_marks.2.clone();
        }
        let mut marks: Vec<Vec<u8>> = self.review_idx.iter().map(|v| vec![0u8; v.len()]).collect();
        for l in &fr.lines {
            let read = review.line_read(l.hash, l.cost);
            let m = if l.cost <= 0.0 || read >= l.cost * 0.999 { 3 } else if read > 0.0 { 2 } else { 1 };
            if let Some(slot) = marks.get_mut(l.side.index()).and_then(|v| v.get_mut(l.line as usize)) {
                *slot = m;
            }
        }
        let marks = Some(Arc::new(marks));
        self.review_marks = (key.0, key.1, marks.clone());
        marks
    }

    /// Review mode: hand out reading credit for the changed lines on screen. Called by the
    /// workspace about five times a second for the visible file view.
    pub fn review_tick(&mut self, dt: f32, attentive: bool, cx: &mut Context<Self>) {
        let (Some(review), Some(fr)) = (self.review.clone(), self.review_file.clone()) else { return };
        if !review.read(cx).mode() || self.align.rows.is_empty() {
            return;
        }
        let m = self.metrics.get();
        let vis = m.visible_rows().max(1.0);
        let speed = (self.scroll_y - self.review_scroll).abs() / vis / dt.max(0.001);
        self.review_scroll = self.scroll_y;
        let first = self.row_at(self.scroll_y);
        let last = self.row_at(self.scroll_y + vis - 1.0).min(self.align.rows.len() - 1);
        let r = review.read(cx);
        let unified = self.is_unified();
        let mut visible = Vec::new();
        for ri in first..=last {
            let row = self.align.rows[ri];
            if row.kind.is_unchanged() || matches!(row.kind, RowKind::Fold(_)) {
                continue;
            }
            let sides: &[usize] = if unified {
                if row.kind == RowKind::Delete || row.lines[1].is_none() { &[0] } else { &[1] }
            } else {
                &[0, 1]
            };
            for &p in sides {
                let Some(l) = row.lines[p] else { continue };
                let Some(i) = self.review_line(p, l) else { continue };
                let cl = &fr.lines[i];
                let missing = cl.cost - r.line_read(cl.hash, cl.cost);
                if missing > 0.0 {
                    visible.push(fastdiff_review::tracker::Visible { id: i, row: ri as u32, missing });
                }
            }
        }
        if visible.is_empty() {
            return;
        }
        let frame = fastdiff_review::tracker::Frame {
            dt,
            attentive,
            since_input: super::review::since_input(cx),
            scroll_speed: speed,
            focus_row: self.selection.map(|s| s.head),
            visible,
        };
        let credits = fastdiff_review::tracker::tick(r.speed.rate(), &Default::default(), &frame);
        let list: Vec<(u64, f32, f32)> = credits.iter().map(|&(i, c)| (fr.lines[i].hash, c, fr.lines[i].cost)).collect();
        if !list.is_empty() {
            review.update(cx, |r, cx| r.credit(&list, dt, cx));
        }
    }

    /// Review gutter items: unit states, the reader's flags, findings, moved code.
    fn review_items(&self, cx: &App) -> Vec<GutterItem> {
        let mut items = Vec::new();
        let (Some(review), Some(fr)) = (self.review.as_ref(), self.review_file.as_ref()) else { return items };
        let r = review.read(cx);
        if !r.mode() {
            return items;
        }
        let colors = super::colors::DiffColors::get(cx);
        let theme = cx.theme();
        let start = |u: &fastdiff_review::Unit| -> (usize, u32) {
            if u.new.start < u.new.end { (1, u.new.start) } else { (0, u.old.start) }
        };
        for (ui, u) in fr.units.iter().enumerate() {
            let (pane, line) = start(u);
            let state = r.unit_state(fr, ui);
            let what = if u.symbol.is_empty() { format!("lines {}", line + 1) } else { u.symbol.clone() };
            if state != super::review::UnitState::Read {
                let (label, color) = match state {
                    super::review::UnitState::Confirmed => (format!("Confirmed: {what} (click to take back)"), theme.green),
                    super::review::UnitState::Partly => (format!("Partly read: {what} (click to confirm)"), colors.accent.opacity(0.7)),
                    _ => (format!("Unread: {what} (click to confirm)"), colors.accent),
                };
                let kind = GutterKind::Unit(state);
                items.push(GutterItem { pane, line, end: line, kind, priority: kind.priority(), action: GutterAction::ToggleConfirm(u.hash), color, label });
            }
            if let Some(fastdiff_review::Noise::Moved { path, line: other }) = &u.noise {
                let kind = GutterKind::Moved;
                items.push(GutterItem {
                    pane,
                    line,
                    end: line,
                    kind,
                    priority: kind.priority(),
                    action: GutterAction::Jump(path.clone(), *other),
                    color: theme.muted_foreground,
                    label: format!("Moved: the other end is {path}:{}", other + 1),
                });
            }
        }
        for f in &r.flags {
            if let Some(l) = fr.lines.iter().find(|l| l.hash == f.hash) {
                let concern = f.kind == "!";
                let kind = GutterKind::Flag(concern);
                items.push(GutterItem {
                    pane: l.side.index(),
                    line: l.line,
                    end: l.line,
                    kind,
                    priority: kind.priority(),
                    action: GutterAction::RemoveFlag(f.hash, if concern { '!' } else { '?' }),
                    color: if concern { theme.red } else { theme.yellow },
                    label: if concern { "Your flag: a concern (click to remove)".into() } else { "Your flag: unclear (click to remove)".into() },
                });
            }
        }
        if let (Some(a), Some((fi, _))) = (r.analysis.as_ref(), r.file(&self.review_path())) {
            for f in a.findings.iter().filter(|f| f.file as usize == fi) {
                let kind = match f.kind.as_str() {
                    "duplicate" | "outlier" => GutterKind::Duplicate,
                    "signature_change" => GutterKind::Impact,
                    _ => GutterKind::Finding(f.severity),
                };
                let color = match f.severity {
                    fastdiff_review::Severity::High => theme.red,
                    fastdiff_review::Severity::Medium => theme.yellow,
                    fastdiff_review::Severity::Low => theme.muted_foreground,
                };
                let action = match &f.related {
                    Some((p, l)) => GutterAction::Jump(p.clone(), *l),
                    None => GutterAction::Explain,
                };
                items.push(GutterItem {
                    pane: f.side.index(),
                    line: f.line,
                    end: f.line,
                    kind,
                    priority: kind.priority(),
                    action,
                    color,
                    label: f.message.clone(),
                });
            }
        }
        items
    }

    pub fn set_bookmark_key(&mut self, origin: Option<Origin>, file: Option<String>) {
        self.file_path = file.clone();
        self.bookmark_key = origin.map(|o| (o, file));
    }

    // --- Annotations ------------------------------------------------------------------------

    /// Folder and git comparisons: the folder of each pane's paths (see `note_roots`).
    pub fn set_note_roots(&mut self, roots: Vec<Option<PathBuf>>, cx: &mut Context<Self>) {
        self.note_roots = roots;
        self.refresh_notes(cx);
    }

    /// The file on disk each pane shows (for annotations), normalized.
    fn note_paths(&self) -> Vec<Option<PathBuf>> {
        self.specs
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let p = match s {
                    FileSpec::Path(p) => Some(p.clone()),
                    FileSpec::Source { src, path } => {
                        self.note_roots.get(i).cloned().flatten().map(|r| r.join(path)).or_else(|| src.local_path(path))
                    }
                    FileSpec::Blank | FileSpec::Memory { .. } => None,
                };
                p.and_then(|p| fastdiff_annotations::normalize_path(&p).ok())
            })
            .collect()
    }

    /// The side of pane `pane` when both panes show the same path (git): old or new.
    fn note_side(paths: &[Option<PathBuf>], pane: usize) -> Option<fastdiff_annotations::Side> {
        use fastdiff_annotations::Side;
        let same = paths.len() == 2 && paths[0].is_some() && paths[0] == paths[1];
        same.then_some(if pane == 0 { Side::Old } else { Side::New })
    }

    /// What the comparison key of a view outside a file list is made from.
    fn comparison_input(&self) -> ComparisonInput {
        let origin = self.bookmark_key.as_ref().map(|(o, _)| o.clone());
        (origin, self.specs.iter().map(FileSpec::label).collect::<Vec<_>>().join(" ↔ "))
    }

    /// The comparison this view shows (key and label), if known without asking git: in a file
    /// list the list's (its review's), else the one worked out in the background.
    fn known_comparison(&self, cx: &App) -> Option<(fastdiff_annotations::ComparisonKey, String)> {
        if let Some(r) = self.review.as_ref().filter(|_| !self.own_review) {
            let r = r.read(cx);
            return Some((r.key.clone(), r.label.clone()));
        }
        let input = self.comparison_input();
        self.comparison_cache.as_ref().filter(|(i, _)| *i == input).map(|(_, k)| k.clone())
    }

    /// The comparison this view shows (key and label): its notes belong to it. Asks git when
    /// the background has not answered yet (for commands, not for drawing).
    pub fn comparison(&self, cx: &App) -> (fastdiff_annotations::ComparisonKey, String) {
        self.known_comparison(cx).unwrap_or_else(|| {
            let (origin, fallback) = self.comparison_input();
            super::review::comparison_key(origin.as_ref(), &fallback)
        })
    }

    /// The branch may have changed (the window got the focus back): work the comparison key out
    /// again, and read the notes again if it changed. Nothing to do in a file list.
    pub fn recheck_comparison(&mut self, cx: &mut Context<Self>) {
        self.update_comparison(true, cx);
    }

    /// Work out the comparison key in the background when the view has no file list, the key
    /// is not known for the current origin yet, or `again` (a reload: the branch may have
    /// changed). The notes are read again when the key changes.
    fn update_comparison(&mut self, again: bool, cx: &mut Context<Self>) {
        if self.review.is_some() && !self.own_review {
            return;
        }
        let input = self.comparison_input();
        let known = self.comparison_cache.as_ref().is_some_and(|(i, _)| *i == input);
        if (known && !again) || self.comparison_for.as_ref() == Some(&input) {
            return;
        }
        self.comparison_for = Some(input.clone());
        self._comparison_task = Some(cx.spawn(async move |this, cx| {
            let i = input.clone();
            let key = cx.background_spawn(async move { super::review::comparison_key(i.0.as_ref(), &i.1) }).await;
            let _ = this.update(cx, |v, cx| {
                v.comparison_for = None;
                let changed = v.comparison_cache.as_ref().is_none_or(|(i, k)| *i != input || *k != key);
                // After a branch switch the view's own review is another comparison's: the next
                // render takes the new one.
                if v.own_review && v.review.as_ref().is_some_and(|r| r.read(cx).key != key.0) {
                    v.review = None;
                    v._review_sub = None;
                    v.own_review = false;
                    v.review_for = 0;
                }
                v.comparison_cache = Some((input, key));
                if changed {
                    v.notes_dirty = true;
                    cx.notify();
                }
            });
        }));
    }

    /// Read the notes on this view's files again (after a change or a reload).
    fn refresh_notes(&mut self, cx: &mut Context<Self>) {
        self.notes_dirty = false;
        let mut per_pane: Vec<Vec<NoteMark>> = vec![Vec::new(); self.specs.len()];
        self.note_list.clear();
        let store = super::annotations::store(cx).filter(|_| state::settings(cx).show_annotations);
        if let (Some(store), Some(model)) = (store, self.model.clone()) {
            let paths = self.note_paths();
            let refs: Vec<&std::path::Path> = paths.iter().flatten().map(PathBuf::as_path).collect();
            // Only this comparison's notes; none before a note or review was made in it, or
            // while the key is still being worked out.
            self.update_comparison(false, cx);
            let key = if refs.is_empty() { None } else { self.known_comparison(cx) };
            let id = key.and_then(|(k, _)| store.find_comparison(&k).ok().flatten());
            let found = id.map(|c| store.for_paths_in(&c.id, &refs).unwrap_or_default()).unwrap_or_default();
            for a in found.into_iter().filter(|a| !a.resolved) {
                for (pane, p) in paths.iter().enumerate() {
                    if p.as_ref() != Some(&a.path) {
                        continue;
                    }
                    let shows = match (a.side, Self::note_side(&paths, pane)) {
                        // Without a side, a note is about the file on disk: the new side.
                        (None, Some(side)) => side == fastdiff_annotations::Side::New,
                        (Some(s), Some(side)) => s == side,
                        _ => true,
                    };
                    let Some(f) = model.files.get(pane).filter(|_| shows) else { continue };
                    let at = fastdiff_annotations::locate(&a, |i| (i < f.line_count()).then(|| f.line(i).to_string()), f.line_count());
                    let (l0, l1) = (at.line.saturating_sub(1), at.end_line.saturating_sub(1));
                    let first = !per_pane[pane].iter().any(|m: &NoteMark| m.line == l0);
                    per_pane[pane].push(NoteMark {
                        line: l0,
                        end: l1,
                        color: super::annotations::kind_color(a.kind, cx),
                        gist: super::annotations::gist(&a.body),
                        first,
                    });
                    self.note_list.push((pane, a.clone(), l0, l1));
                }
            }
        }
        self.note_list.sort_by_key(|(p, _, l, _)| (*l, *p));
        self.notes = Arc::new(per_pane);
        cx.notify();
    }

    /// Labels of the gutter items on `line` of `pane`, top first (tests).
    #[cfg(test)]
    pub fn gutter_on(&self, pane: usize, line: u32) -> Vec<String> {
        gutter::on_line(&self.gutter, pane, line).iter().map(|i| i.label.clone()).collect()
    }

    /// (pane, line) of every annotation shown, 0-based (tests).
    #[cfg(test)]
    pub fn note_lines(&self) -> Vec<(usize, u32)> {
        self.note_list.iter().map(|(p, _, l, _)| (*p, *l)).collect()
    }

    /// Everything the icon lane shows: annotations and bookmarks for now.
    fn gutter_items(&self, marks: &[Vec<u32>], cx: &App) -> Vec<GutterItem> {
        let mut items: Vec<GutterItem> = self
            .note_list
            .iter()
            .map(|(pane, a, l0, l1)| {
                let kind = GutterKind::Note(a.kind);
                GutterItem {
                    pane: *pane,
                    line: *l0,
                    end: *l1,
                    kind,
                    priority: kind.priority(),
                    action: GutterAction::ShowNote(a.id),
                    color: super::annotations::kind_color(a.kind, cx),
                    label: match a.step {
                        Some(n) => format!("Step {n} · {}: {}  ({})", a.kind, super::annotations::gist(&a.body), a.author),
                        None => format!("{}: {}  ({})", a.kind, super::annotations::gist(&a.body), a.author),
                    },
                }
            })
            .collect();
        if let Some((origin, file)) = &self.bookmark_key {
            for b in state::bookmarks(cx) {
                if &b.origin == origin && &b.file == file && marks.get(b.pane).is_some_and(|m| m.contains(&b.line)) {
                    items.push(GutterItem {
                        pane: b.pane,
                        line: b.line,
                        end: b.line,
                        kind: GutterKind::Bookmark,
                        priority: GutterKind::Bookmark.priority(),
                        action: GutterAction::NextBookmark(b.id),
                        color: gutter::bookmark_color(cx),
                        label: format!("Bookmark: {}", b.name),
                    });
                }
            }
        }
        items.extend(self.review_items(cx));
        gutter::sort(&mut items);
        items
    }

    /// Display row of each line per pane (rebuilt when the alignment changes).
    fn gutter_rows(&mut self) -> Rc<Vec<Vec<u32>>> {
        let key = Arc::as_ptr(&self.align) as usize;
        if self.gutter.is_empty() {
            return Rc::new(Vec::new());
        }
        if self.row_index.0 != key {
            let n = self.model.as_ref().map_or(0, |m| m.files.len());
            let mut idx: Vec<Vec<u32>> = (0..n)
                .map(|p| vec![0; self.model.as_ref().map_or(0, |m| m.files[p].line_count() as usize)])
                .collect();
            for (ri, row) in self.align.rows.iter().enumerate() {
                let span = if let RowKind::Fold(k) = row.kind { k } else { 1 };
                for (p, l) in row.lines.iter().enumerate().take(n) {
                    if let Some(l) = *l {
                        for i in l..l + span {
                            if let Some(slot) = idx[p].get_mut(i as usize) {
                                *slot = ri as u32;
                            }
                        }
                    }
                }
            }
            self.row_index = (key, Rc::new(idx));
        }
        self.row_index.1.clone()
    }

    /// The gutter items of display row `ri` (all panes; a fold's hidden lines too), top first.
    fn items_at_row(&self, ri: usize) -> Vec<GutterItem> {
        let Some(row) = self.align.rows.get(ri) else { return Vec::new() };
        let span = if let RowKind::Fold(k) = row.kind { k } else { 1 };
        let mut out: Vec<GutterItem> = Vec::new();
        for (p, l) in row.lines.iter().enumerate() {
            if let Some(l) = *l {
                out.extend(gutter::in_lines(&self.gutter, p, l..l + span).into_iter().cloned());
            }
        }
        out.sort_by_key(|i| std::cmp::Reverse(i.priority));
        out
    }

    /// Run a gutter item's action.
    fn run_gutter_action(&mut self, item: &GutterItem, window: &mut Window, cx: &mut Context<Self>) {
        match item.action {
            GutterAction::ShowNote(_) => {
                self.jump_to(item.pane, item.line, 0, cx);
                self.annotate(Kind::Note, window, cx);
            }
            GutterAction::ToggleConfirm(h) => {
                if let Some(r) = self.review.clone() {
                    r.update(cx, |r, cx| {
                        let on = !r.confirmed.contains(&h);
                        r.set_confirmed(h, on, cx)
                    });
                }
            }
            GutterAction::RemoveFlag(h, k) => {
                if let Some(r) = self.review.clone() {
                    r.update(cx, |r, cx| r.toggle_flag(h, &k.to_string(), "", fastdiff_review::Side::New, 0, cx));
                }
            }
            GutterAction::Explain => window.push_notification(item.label.clone(), cx),
            GutterAction::Jump(ref path, line) => {
                if *path == self.review_path() {
                    self.jump_to(1, line, 0, cx);
                } else {
                    window.dispatch_action(Box::new(RevealDefinition { path: path.clone(), pane: 1, line }), cx);
                }
            }
            GutterAction::NextBookmark(_) => {
                let mut lines: Vec<(usize, u32)> = self.gutter.iter().filter(|i| i.kind == GutterKind::Bookmark).map(|i| (i.pane, i.line)).collect();
                lines.dedup();
                let here = (item.pane, item.line);
                if let Some(&(p, l)) = lines.iter().find(|x| **x > here).or(lines.first()) {
                    self.jump_to(p, l, 0, cx);
                }
            }
        }
    }

    /// Click on the lane, Alt+Enter, g.: one item runs, several open as a menu.
    fn gutter_menu(&mut self, items: Vec<GutterItem>, window: &mut Window, cx: &mut Context<Self>) {
        match items.len() {
            0 => {}
            1 => self.run_gutter_action(&items[0], window, cx),
            _ => {
                let this = cx.entity().downgrade();
                window.open_dialog(cx, move |dialog, _, cx| {
                    let rows = items.iter().enumerate().map(|(i, it)| {
                        let (it, this) = (it.clone(), this.clone());
                        Button::new(("gutter-item", i))
                            .ghost()
                            .w_full()
                            .justify_start()
                            .icon(Icon::empty().path(it.kind.icon()).text_color(it.color))
                            .label(it.label.clone())
                            .on_click(move |_, window, cx| {
                                window.close_dialog(cx);
                                let _ = this.update(cx, |v, cx| v.run_gutter_action(&it, window, cx));
                            })
                    });
                    let _ = cx;
                    dialog.title("On this line").w(px(620.0)).child(v_flex().gap_1().children(rows))
                });
            }
        }
    }

    /// Alt+Enter, g.: the items of the cursor line.
    fn line_items(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sel) = self.selection else { return };
        let items = self.items_at_row(sel.head as usize);
        if items.is_empty() {
            window.push_notification("Nothing in the gutter on this line.", cx);
            return;
        }
        self.gutter_menu(items, window, cx);
    }

    /// Vim K: the annotation dialog of the cursor line, with its notes.
    fn line_annotations(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sel) = self.selection else { return };
        let has_notes = self.items_at_row(sel.head as usize).iter().any(|i| matches!(i.kind, GutterKind::Note(_)));
        if !has_notes {
            window.push_notification("No annotations on this line.", cx);
            return;
        }
        self.annotate(Kind::Note, window, cx);
    }

    /// F2 / Shift+F2: the next / previous problem in the gutter; without problems, the next
    /// item of any kind.
    fn step_problem(&mut self, back: bool, window: &mut Window, cx: &mut Context<Self>) {
        let here = self.cursor_location().map(|(p, l, _)| (l, p));
        let problems = self.gutter.iter().any(|i| i.kind.is_problem());
        let mut marks: Vec<(u32, usize)> =
            self.gutter.iter().filter(|i| !problems || i.kind.is_problem()).map(|i| (i.line, i.pane)).collect();
        marks.sort();
        marks.dedup();
        if marks.is_empty() {
            window.push_notification("Nothing in the gutter of this file.", cx);
            return;
        }
        let target = match (here, back) {
            (Some(h), false) => marks.iter().find(|m| **m > h).or(marks.first()),
            (Some(h), true) => marks.iter().rev().find(|m| **m < h).or(marks.last()),
            (None, _) => marks.first(),
        };
        if let Some(&(line, pane)) = target {
            self.jump_to(pane, line, 0, cx);
        }
    }

    /// The notes on the cursor line.
    fn cursor_notes(&self) -> Vec<&fastdiff_annotations::Annotation> {
        let Some((pane, line, _)) = self.cursor_location() else { return Vec::new() };
        self.note_list.iter().filter(|(p, _, l0, l1)| *p == pane && *l0 <= line && line <= *l1).map(|(_, a, _, _)| a).collect()
    }

    /// Alt+N / Alt+Shift+N: the next / previous annotated line.
    fn step_note(&mut self, back: bool, cx: &mut Context<Self>) {
        let here = self.cursor_location().map(|(p, l, _)| (l, p));
        let mut marks: Vec<(u32, usize)> = self.note_list.iter().map(|(p, _, l, _)| (*l, *p)).collect();
        marks.dedup();
        let target = match (here, back) {
            (Some(h), false) => marks.iter().find(|m| **m > h).or(marks.first()),
            (Some(h), true) => marks.iter().rev().find(|m| **m < h).or(marks.last()),
            (None, _) => marks.first(),
        };
        if let Some(&(line, pane)) = target {
            self.jump_to(pane, line, 0, cx);
        }
    }

    /// Ctrl+Shift+M: annotate the cursor line (or the selected lines), `kind` preselected.
    fn annotate(&mut self, kind: Kind, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sel) = self.selection else { return };
        let rows = sel.rows();
        let lines: Vec<u32> = (rows.start..rows.end).filter_map(|r| self.line_at(r, sel.pane)).map(|(_, l)| l).collect();
        let Some((pane, _)) = self.line_at(sel.head, sel.pane) else {
            window.push_notification("No line here to annotate.", cx);
            return;
        };
        let paths = self.note_paths();
        let Some(path) = paths.get(pane).cloned().flatten() else {
            window.push_notification("This side is not a file on disk, so it cannot be annotated.", cx);
            return;
        };
        let (first, last) = (*lines.iter().min().unwrap_or(&0), *lines.iter().max().unwrap_or(&0));
        let anchor = self.line_text(pane, first).unwrap_or("").to_string();
        let existing = self
            .note_list
            .iter()
            .filter(|(p, _, l0, l1)| *p == pane && *l0 <= last && first <= *l1)
            .map(|(_, a, _, _)| a.clone())
            .collect();
        let target = super::annotations::Target {
            comparison: self.comparison(cx),
            path,
            side: Self::note_side(&paths, pane),
            line: first + 1,
            end_line: last + 1,
            anchor,
            existing,
        };
        super::annotations::open_add(target, kind, window, cx);
    }

    /// Whether a click on display row `row` of `pane` falls inside the current selection of
    /// more than the cursor (a note or menu then covers the selection).
    fn selection_covers(&self, pane: usize, row: u32) -> bool {
        self.selection.is_some_and(|s| (self.is_unified() || s.pane == pane) && s.rows().contains(&row) && self.has_selection())
    }

    /// The gutter at display row `row` of `pane`: aim the cursor there unless the click is in
    /// the selection, then open the add dialog with `kind`.
    fn add_note_at(&mut self, pane: usize, row: u32, kind: Kind, window: &mut Window, cx: &mut Context<Self>) {
        if !self.selection_covers(pane, row) {
            self.visual = false;
            self.selection = Some(Selection::caret(pane, row, 0));
        }
        cx.notify();
        self.annotate(kind, window, cx);
    }

    /// Whether display row `row` of `pane` has a line of a file on disk (it can take a note).
    fn can_annotate(&self, pane: usize, row: u32) -> bool {
        self.line_at(row, pane).is_some_and(|(p, _)| self.note_paths().get(p).is_some_and(Option::is_some))
    }

    /// Right click: a menu to add notes of each kind; on the gutter also the line's items and
    /// a bookmark, in the text Copy.
    fn on_right_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        let m = self.metrics.get();
        if f32::from(ev.position.x) >= m.overview_x() {
            return;
        }
        let Some((pane, v, x)) = m.hit(ev.position, self.scroll_y).filter(|&(_, v, _)| v < self.vtotal()) else { return };
        let ri = self.row_at(v);
        let row = ri as u32;
        let in_gutter = x < 0.0;
        if !self.selection_covers(pane, row) {
            let col = if in_gutter { 0 } else { self.pos_at(pane, v, x, false).1 };
            self.visual = false;
            self.selection = Some(Selection::caret(pane, row, col));
        }
        let items = if in_gutter { self.items_at_row(ri) } else { Vec::new() };
        let copy = !in_gutter && self.has_selection();
        let this = cx.entity().downgrade();
        let focus = self.focus.clone();
        let menu = PopupMenu::build(window, cx, move |mut m, _, cx| {
            m = m.action_context(focus);
            if copy {
                m = m.menu("Copy", Box::new(CopySelection)).separator();
            }
            for k in super::annotations::ADD_KINDS {
                let this = this.clone();
                let icon = Icon::empty().path(GutterKind::Note(k).icon()).text_color(super::annotations::kind_color(k, cx));
                m = m.item(PopupMenuItem::new(format!("Add {}…", super::annotations::kind_label(k))).icon(icon).on_click(
                    move |_, window, cx| {
                        // The view first, so the dialog gives the focus back to it when it closes.
                        let _ = this.update(cx, |v, cx| {
                            window.focus(&v.focus, cx);
                            v.add_note_at(pane, row, k, window, cx)
                        });
                    },
                ));
            }
            if !items.is_empty() {
                m = m.separator();
            }
            for it in items {
                let this = this.clone();
                let icon = Icon::empty().path(it.kind.icon()).text_color(it.color);
                m = m.item(PopupMenuItem::new(it.label.clone()).icon(icon).on_click(move |_, window, cx| {
                    let _ = this.update(cx, |v, cx| {
                        window.focus(&v.focus, cx);
                        v.run_gutter_action(&it, window, cx)
                    });
                }));
            }
            if in_gutter {
                m = m.separator().menu("Add Bookmark…", Box::new(AddBookmark));
            }
            m
        });
        let sub = cx.subscribe_in(&menu, window, |this, _, _: &DismissEvent, _, cx| {
            this.context_menu = None;
            cx.notify();
        });
        menu.read(cx).focus_handle(cx).focus(window, cx);
        // Not the view's own focus-on-click: the menu keeps the focus.
        window.prevent_default();
        self.context_menu = Some((ev.position, menu, sub));
        cx.notify();
    }

    /// The open right-click menu.
    fn render_context_menu(&self) -> Option<impl IntoElement + use<>> {
        let (pos, menu, _) = self.context_menu.as_ref()?;
        Some(deferred(
            anchored()
                .position(*pos)
                .snap_to_window_with_margin(px(8.))
                .child(div().occlude().child(menu.clone())),
        ))
    }

    /// The list of a gutter line's items while the mouse is on its icon.
    fn render_hover(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let (pos, labels) = self.hover.clone()?;
        let theme = cx.theme();
        Some(deferred(
            anchored().position(point(pos.x + px(18.0), pos.y + px(12.0))).child(
                v_flex()
                    .max_w(px(560.0))
                    .px_2()
                    .py_1()
                    .gap_0p5()
                    .text_sm()
                    .bg(theme.popover)
                    .text_color(theme.popover_foreground)
                    .border_1()
                    .border_color(theme.border)
                    .rounded(theme.radius)
                    .shadow_md()
                    .children(labels.into_iter().map(|l| div().truncate().child(l))),
            ),
        ))
    }

    fn render_note_panel(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let shown_in_tour = super::annotations::tour_note(cx);
        let notes: Vec<_> = self.cursor_notes().into_iter().filter(|a| Some(a.id) != shown_in_tour).collect();
        if notes.is_empty() {
            return None;
        }
        let theme = cx.theme();
        Some(
            v_flex()
                .flex_none()
                .max_h(px(180.0))
                .overflow_hidden()
                .px_3()
                .py_1p5()
                .gap_1()
                .border_t_1()
                .border_color(theme.border)
                .bg(theme.title_bar)
                .children(notes.into_iter().map(|a| {
                    let color = super::annotations::kind_color(a.kind, cx);
                    h_flex()
                        .gap_2()
                        .items_start()
                        .text_sm()
                        .child(div().w(px(84.0)).flex_none().text_color(color).child(a.kind.to_string()))
                        .child(div().flex_1().min_w_0().child(a.body.clone()))
                        .child(
                            div()
                                .flex_none()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(format!("{}{}", a.author, a.topic.as_ref().map(|t| format!(" · {t}")).unwrap_or_default())),
                        )
                })),
        )
    }

    /// For agents (MCP `get_view`): the panes, the cursor line and the selected lines.
    pub fn view_info(&self) -> serde_json::Value {
        let paths = self.note_paths();
        let panes: Vec<_> = self
            .labels
            .iter()
            .enumerate()
            .map(|(i, l)| {
                serde_json::json!({
                    "label": l,
                    "file": paths.get(i).cloned().flatten(),
                    "side": Self::note_side(&paths, i).map(|s| s.to_string()),
                })
            })
            .collect();
        let cursor = self.cursor_location().map(|(pane, line, _)| {
            serde_json::json!({ "pane": pane, "line": line + 1, "text": self.line_text(pane, line).unwrap_or("") })
        });
        let selection = self.selection.filter(|_| self.has_selection()).and_then(|sel| {
            let rows = sel.rows();
            let lines: Vec<u32> = (rows.start..rows.end).filter_map(|r| self.line_at(r, sel.pane)).map(|(_, l)| l).collect();
            let (a, b) = (*lines.iter().min()?, *lines.iter().max()?);
            let pane = self.line_at(sel.head, sel.pane).map_or(sel.pane, |(p, _)| p);
            // A char-wise selection: exactly the selected text.
            let text = match self.char_span() {
                Some(span) => self.span_text(span),
                None => (a..=b).filter_map(|l| self.line_text(pane, l)).collect::<Vec<_>>().join("\n"),
            };
            Some(serde_json::json!({ "pane": pane, "from_line": a + 1, "to_line": b + 1, "text": text }))
        });
        let notes: Vec<_> = self.cursor_notes().into_iter().map(|a| a.id).collect();
        serde_json::json!({ "panes": panes, "cursor": cursor, "selection": selection, "annotations_on_cursor_line": notes })
    }

    /// The path in the folder or git comparison this view shows a file of.
    pub fn file_path(&self) -> Option<&str> {
        self.file_path.as_deref()
    }

    /// `:42`, `:$`: go to a line of the file the cursor is in.
    pub fn goto_file_line(&mut self, line: super::command::Line, cx: &mut Context<Self>) {
        let pane = self.cursor_location().map_or(self.specs.len().saturating_sub(1), |c| c.0);
        let Some(model) = &self.model else { return };
        let count = model.files.get(pane).map_or(0, |f| f.line_count());
        let line = match line {
            super::command::Line::Number(n) => n.saturating_sub(1),
            super::command::Line::Last => count.saturating_sub(1),
        };
        self.goto_line(pane, line.min(count.saturating_sub(1)), cx);
    }

    /// :noh: hide the search highlights.
    pub fn clear_search(&mut self, cx: &mut Context<Self>) {
        self.search = None;
        cx.notify();
    }

    /// A bookmark for the current line, named `file:line`; None without a stored comparison.
    pub fn bookmark_draft(&self) -> Option<Bookmark> {
        let (origin, file) = self.bookmark_key.clone()?;
        let (pane, line) = self.bookmark_target()?;
        let shown = file.clone().unwrap_or_else(|| self.labels.get(pane).cloned().unwrap_or_default());
        let short = shown.rsplit(['/', '\\']).next().unwrap_or(&shown).to_string();
        Some(Bookmark { id: crate::config::new_id(), name: format!("{short}:{}", line + 1), origin, file, pane, line, mark: None })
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
        self.visual = false;
        self.selection = Some(Selection::caret(if self.is_unified() { 0 } else { pane }, row, 0));
        self.set_scroll(self.row_top(row as usize) - vis / 3.0);
    }

    fn max_scroll(&self) -> f32 {
        let m = self.metrics.get();
        (self.vtotal() - m.visible_rows() + 2.0).max(0.0)
    }

    fn set_scroll(&mut self, y: f32) {
        self.scroll_y = y.clamp(0.0, self.max_scroll());
    }

    fn goto_change(&mut self, idx: usize) {
        let Some(span) = self.spans.get(idx).copied() else { return };
        self.current = Some(idx);
        let vis = self.metrics.get().visible_rows();
        let (start, end) = (self.row_top(span.start as usize), self.row_top(span.end as usize));
        let len = end - start;
        // Center the change, but keep its start visible.
        let target = start - ((vis - len) / 2.0).max(vis * 0.2).max(0.0).min(vis / 2.0);
        self.set_scroll(target);
        // The cursor follows: the arrow keys (or j/k) go on from the change.
        let pane = self.cursor_pane();
        self.visual = false;
        self.selection = Some(Selection::caret(pane, span.start, 0));
    }

    fn current_from_scroll(&self) -> usize {
        // The first change at or after the top third of the viewport.
        let probe = self.row_at(self.scroll_y + self.metrics.get().visible_rows() / 3.0) as u32;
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
        self.row_top(s.end as usize) > self.scroll_y && self.row_top(s.start as usize) < self.scroll_y + vis
    }

    fn toggle_fold(&mut self, cx: &mut Context<Self>) {
        // Keep the line at the top of the viewport in place.
        let top = self.align.rows.get(self.row_at(self.scroll_y)).copied();
        self.fold = !self.fold;
        self.realign();
        if let Some(top) = top
            && let Some((pane, line)) = top.lines.iter().enumerate().find_map(|(i, l)| l.map(|l| (i, l))) {
                self.scroll_y = self.row_top(self.display_row_for_line(pane, line));
            }
        self.set_scroll(self.scroll_y);
        self.current = None;
        self.selection = None;
        self.visual = false;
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

    // --- Cursor (vim mode) -----------------------------------------------------------------

    /// Pane the cursor is in (side-by-side), or a sensible default without one.
    fn cursor_pane(&self) -> usize {
        if self.is_unified() {
            return 0;
        }
        self.selection
            .map(|s| s.pane)
            .unwrap_or(if self.specs.len() == 3 { 1 } else { self.specs.len().saturating_sub(1) })
    }

    /// File pane and line shown in `row` for selection pane `pane` (inline: the side shown).
    fn line_at(&self, row: u32, pane: usize) -> Option<(usize, u32)> {
        let r = self.align.rows.get(row as usize)?;
        if matches!(r.kind, RowKind::Fold(_)) {
            return None;
        }
        if self.is_unified() {
            let side = Self::unified_side(r);
            return r.lines[side].map(|l| (side, l));
        }
        r.lines.get(pane).copied().flatten().map(|l| (pane, l))
    }

    fn line_text(&self, pane: usize, line: u32) -> Option<&str> {
        let f = self.model.as_ref()?.files.get(pane)?;
        (line < f.line_count()).then(|| f.line(line))
    }

    /// Text of the cursor line, if the cursor row has a line in its pane.
    fn cursor_text(&self) -> Option<&str> {
        let sel = self.selection?;
        let (p, l) = self.line_at(sel.head, sel.pane)?;
        self.line_text(p, l)
    }

    fn cursor_row(&self) -> u32 {
        match self.selection {
            Some(s) => s.head,
            None => {
                let first = self.row_at(self.scroll_y);
                (if self.row_top(first) < self.scroll_y { first + 1 } else { first }).min(self.align.rows.len().saturating_sub(1)) as u32
            }
        }
    }

    /// Put the cursor on `row` (clamped) and `col` (or keep the column), scrolling as needed.
    fn set_cursor(&mut self, row: i64, col: Option<u32>, cx: &mut Context<Self>) {
        let n = self.align.rows.len();
        if n == 0 {
            return;
        }
        let row = row.clamp(0, n as i64 - 1) as u32;
        let pane = self.cursor_pane();
        let col = col.unwrap_or_else(|| self.selection.map_or(0, |s| s.col));
        if !self.vim && !self.extend {
            self.visual = false;
        }
        self.selection = Some(match self.selection {
            Some(s) if self.visual => Selection { pane, head: row, col, ..s },
            _ => Selection::caret(pane, row, col),
        });
        self.current = None;
        self.ensure_visible(row as usize);
        cx.notify();
    }

    fn ensure_visible(&mut self, row: usize) {
        let vis = self.metrics.get().visible_rows();
        let so = SCROLL_OFF.min((vis / 2.0 - 1.0).max(0.0));
        let (top, bottom) = (self.row_top(row), self.row_top(row + 1));
        if top < self.scroll_y + so {
            self.set_scroll(top - so);
        } else if bottom > self.scroll_y + vis - so {
            self.set_scroll(bottom - vis + so);
        }
        // Horizontally (without wrapping): keep the cursor column in view.
        if self.wrap().is_none()
            && let (Some(sel), Some(text)) = (self.selection, self.cursor_text())
        {
            let m = self.metrics.get();
            let dcol = char_to_col(text, sel.col as usize, self.tab_width) as f32;
            let cols = m.text_cols() as f32;
            let first = self.scroll_x / m.char_w.max(1.0);
            if dcol < first {
                self.scroll_x = ((dcol - 4.0).max(0.0) * m.char_w).max(0.0);
            } else if dcol + 1.0 > first + cols {
                self.scroll_x = (dcol + 5.0 - cols).max(0.0) * m.char_w;
            }
        }
    }

    /// j/k: move the cursor by `delta` rows (the first press only shows it).
    fn move_cursor(&mut self, delta: i64, cx: &mut Context<Self>) {
        let r = self.cursor_row() as i64;
        let delta = if self.selection.is_none() { 0 } else { delta };
        self.set_cursor(r + delta, None, cx);
    }

    /// Ctrl+D/U, Ctrl+F/B: scroll by `lines` visual lines and move the cursor along.
    fn scroll_cursor(&mut self, lines: f32, cx: &mut Context<Self>) {
        let r = self.cursor_row() as usize;
        let target = self.row_at(self.row_top(r) + lines);
        self.set_scroll(self.scroll_y + lines);
        self.set_cursor(target as i64, None, cx);
    }

    fn center_cursor(&mut self, cx: &mut Context<Self>) {
        let r = self.cursor_row() as usize;
        let vis = self.metrics.get().visible_rows();
        self.set_scroll(self.row_top(r) - vis / 2.0 + 0.5);
        cx.notify();
    }

    /// The last column the cursor can stand on in a line of `len` chars: on the last char in
    /// vim, after it without vim (as in an editor, so Shift+End selects the whole rest).
    fn last_col(&self, len: usize) -> usize {
        if self.vim { len.saturating_sub(1) } else { len }
    }

    /// Move the cursor column with `f(chars, col) -> col`; `None` moves to another row
    /// (w past the end, b before the start): to its first or last word, or with `edge` to its
    /// start or end (← and → without vim, like an editor).
    fn move_col(&mut self, f: impl FnOnce(&[char], usize) -> Option<usize>, forward: bool, edge: bool, cx: &mut Context<Self>) {
        if self.selection.is_none() {
            self.move_cursor(0, cx);
        }
        let Some(sel) = self.selection else { return };
        let chars: Vec<char> = self.cursor_text().unwrap_or("").chars().collect();
        match f(&chars, (sel.col as usize).min(self.last_col(chars.len()))) {
            Some(c) => self.set_cursor(sel.head as i64, Some(c as u32), cx),
            None => {
                // Next/previous row that has a line in this pane: first word / last word.
                let n = self.align.rows.len() as i64;
                let mut r = sel.head as i64;
                loop {
                    r += if forward { 1 } else { -1 };
                    if r < 0 || r >= n {
                        return;
                    }
                    if let Some((p, l)) = self.line_at(r as u32, sel.pane) {
                        let chars: Vec<char> = self.line_text(p, l).unwrap_or("").chars().collect();
                        let col = if edge {
                            if forward { 0 } else { self.last_col(chars.len()) }
                        } else if forward {
                            chars.iter().position(|c| !c.is_whitespace()).unwrap_or(0)
                        } else {
                            word_start_before(&chars, chars.len()).unwrap_or(0)
                        };
                        self.set_cursor(r, Some(col as u32), cx);
                        return;
                    }
                }
            }
        }
    }

    /// Shift+↑/↓ and friends: move the cursor and extend the selection, line-wise in vim
    /// (char-wise in its `v` mode), char-wise from the cursor column without vim.
    fn extend_selection(&mut self, f: impl FnOnce(&mut Self, &mut Context<Self>), cx: &mut Context<Self>) {
        if !self.vim {
            return self.extend_chars(f, cx);
        }
        if self.selection.is_none() {
            self.move_cursor(0, cx);
        }
        self.visual = true;
        self.extend = true;
        f(self, cx);
        self.extend = false;
    }

    /// Shift+←/→ and friends: move the cursor and extend a char-wise selection, starting one
    /// at the cursor if nothing is selected (a line-wise selection stays line-wise).
    fn extend_chars(&mut self, f: impl FnOnce(&mut Self, &mut Context<Self>), cx: &mut Context<Self>) {
        if self.selection.is_none() {
            self.move_cursor(0, cx);
        }
        let fresh = !self.visual && !self.has_selection();
        if let Some(sel) = self.selection
            && (fresh || sel.kind == SelKind::Lines && sel.anchor == sel.head)
        {
            let inclusive = self.vim;
            let col = self.clamp_col(sel.head, sel.col, inclusive);
            self.selection = Some(Selection { anchor: sel.head, anchor_col: col, col, kind: SelKind::Chars { inclusive }, ..sel });
        }
        self.visual = true;
        self.extend = true;
        f(self, cx);
        self.extend = false;
    }

    /// `col` clamped to the line in `row` of the selection's pane: to its last char, or with
    /// `inclusive` false to the place after it.
    fn clamp_col(&self, row: u32, col: u32, inclusive: bool) -> u32 {
        let pane = self.selection.map_or(0, |s| s.pane);
        let len = self.line_at(row, pane).and_then(|(p, l)| self.line_text(p, l)).map_or(0, |t| t.chars().count());
        col.min(if inclusive { len.saturating_sub(1) } else { len } as u32)
    }

    /// The char-wise selection, its ends clamped to their lines; None if the selection is
    /// line-wise or empty.
    fn char_span(&self) -> Option<CharSpan> {
        let sel = self.selection?;
        let SelKind::Chars { inclusive } = sel.kind else { return None };
        let a = (sel.anchor, self.clamp_col(sel.anchor, sel.anchor_col, inclusive));
        let b = (sel.head, self.clamp_col(sel.head, sel.col, inclusive));
        Some(CharSpan::between(a, b, inclusive)).filter(|s| !s.is_empty())
    }

    /// Whether more than the cursor is selected.
    fn has_selection(&self) -> bool {
        self.char_span().is_some() || self.selection.is_some_and(|s| s.kind == SelKind::Lines && s.anchor != s.head)
    }

    /// Vim `V` and `v`: start visual mode of `kind`, switch to it from the other one, or leave
    /// it when it is the current one.
    fn toggle_visual(&mut self, kind: SelKind, cx: &mut Context<Self>) {
        if self.selection.is_none() {
            self.move_cursor(0, cx);
        }
        let keep = self.visual || self.has_selection();
        let leave = self.visual && self.selection.is_some_and(|s| s.kind == kind);
        let Some(sel) = &mut self.selection else { return };
        if leave {
            *sel = Selection::caret(sel.pane, sel.head, sel.col);
        } else {
            if !keep {
                sel.anchor = sel.head;
                sel.anchor_col = sel.col;
            }
            sel.kind = kind;
        }
        self.visual = !leave;
        cx.notify();
    }

    fn exit_visual(&mut self, cx: &mut Context<Self>) {
        // Nothing selected: Esc goes on to the workspace (it closes a running tour).
        if !self.visual && !self.has_selection() {
            cx.propagate();
            return;
        }
        self.visual = false;
        if let Some(sel) = &mut self.selection {
            *sel = Selection::caret(sel.pane, sel.head, sel.col);
        }
        cx.notify();
    }

    /// Vim `o` in visual mode: the cursor goes to the other end of the selection.
    fn swap_ends(&mut self, cx: &mut Context<Self>) {
        let Some(sel) = self.selection.as_mut().filter(|_| self.visual) else { return };
        (sel.anchor, sel.head) = (sel.head, sel.anchor);
        (sel.anchor_col, sel.col) = (sel.col, sel.anchor_col);
        let row = sel.head as usize;
        self.ensure_visible(row);
        cx.notify();
    }

    /// Vim `y`: copy the selection (the cursor line without one), leave visual mode and put
    /// the cursor at the start of what was copied.
    fn yank(&mut self, cx: &mut Context<Self>) {
        self.copy_selection(cx);
        if let (Some(span), Some(sel)) = (self.char_span(), self.selection.as_mut()) {
            (sel.head, sel.col) = span.start;
        } else if let Some(sel) = self.selection.as_mut() {
            sel.head = sel.head.min(sel.anchor);
        }
        self.exit_visual(cx);
    }

    /// Ctrl+A: select all of the cursor's pane.
    fn select_all(&mut self, cx: &mut Context<Self>) {
        let Some(last) = self.align.rows.len().checked_sub(1) else { return };
        if self.selection.is_none() {
            self.move_cursor(0, cx);
        }
        let Some(sel) = self.selection else { return };
        let inclusive = self.vim;
        let col = self.clamp_col(last as u32, u32::MAX, inclusive);
        self.selection = Some(Selection { anchor: 0, anchor_col: 0, head: last as u32, col, kind: SelKind::Chars { inclusive }, ..sel });
        self.visual = true;
        cx.notify();
    }

    /// Lines around the cursor a bracket text object looks at, each way.
    const OBJECT_LINES: u32 = 2000;

    /// Text object `key` (`w`, `(`, `"`, …; `around`: vim's `a`, else `i`) at the cursor: its
    /// file pane and its first and last char (line, char index), both inclusive.
    fn text_object(&self, key: char, around: bool) -> Option<(usize, Pos, Pos)> {
        let obj = Object::from_key(key)?;
        let sel = self.selection?;
        let (p, line) = self.line_at(sel.head, sel.pane)?;
        let count = self.model.as_ref()?.files.get(p)?.line_count();
        let (first, end) = if obj.multi_line() {
            (line.saturating_sub(Self::OBJECT_LINES), line.saturating_add(Self::OBJECT_LINES + 1).min(count))
        } else {
            (line, line + 1)
        };
        let lines: Vec<Vec<char>> = (first..end).map(|l| self.line_text(p, l).unwrap_or("").chars().collect()).collect();
        let rel = |row: u32, col: u32| {
            let (q, l) = self.line_at(row, sel.pane)?;
            (q == p && (first..end).contains(&l)).then(|| Pos::new((l - first) as usize, col as usize))
        };
        // The current visual selection, so that `i)` again takes the enclosing pair.
        let current = self
            .char_span()
            .filter(|_| self.visual && sel.kind == SelKind::Chars { inclusive: true })
            .and_then(|sp| Some((rel(sp.start.0, sp.start.1)?, rel(sp.end.0, sp.end.1.saturating_sub(1))?)));
        let cursor = Pos::new((line - first) as usize, sel.col as usize);
        let (s, e) = text_select::find(&lines, cursor, obj, around, current)?;
        let abs = |q: Pos| Pos::new(q.line + first as usize, q.col);
        Some((p, abs(s), abs(e)))
    }

    /// Display row of `line` of file pane `pane`, opening a fold that hides it.
    fn unfolded_row(&mut self, pane: usize, line: u32) -> u32 {
        let row = self.display_row_for_line(pane, line);
        if matches!(self.align.rows.get(row).map(|r| r.kind), Some(RowKind::Fold(_))) {
            self.expand_fold_row(row);
        }
        self.display_row_for_line(pane, line) as u32
    }

    /// Vim visual mode `iw`, `a(` and the other text objects: select the object at the cursor.
    fn select_object(&mut self, key: char, around: bool, cx: &mut Context<Self>) {
        if self.selection.is_none() {
            self.move_cursor(0, cx);
        }
        let Some((p, s, e)) = self.text_object(key, around) else { return };
        let Some(sel) = self.selection else { return };
        self.unfolded_row(p, s.line as u32);
        let end = self.unfolded_row(p, e.line as u32);
        let start = self.unfolded_row(p, s.line as u32);
        self.selection = Some(Selection {
            anchor: start,
            anchor_col: s.col as u32,
            head: end,
            col: e.col as u32,
            kind: SelKind::Chars { inclusive: true },
            ..sel
        });
        self.visual = true;
        self.current = None;
        self.ensure_visible(end as usize);
        cx.notify();
    }

    /// Vim `yiw`, `ya(` …: copy the text object at the cursor, which goes to its start.
    fn yank_object(&mut self, key: char, around: bool, cx: &mut Context<Self>) {
        if self.selection.is_none() {
            self.move_cursor(0, cx);
        }
        let Some((p, s, e)) = self.text_object(key, around) else { return };
        let lines: Vec<Option<&str>> = (s.line..=e.line).map(|l| self.line_text(p, l as u32)).collect();
        let text = text_select::chars_text(&lines, s.col, e.col + 1);
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        let row = self.display_row_for_line(p, s.line as u32);
        self.set_cursor(row as i64, Some(s.col as u32), cx);
    }

    /// Vim Ctrl+W h/l/w: move the cursor to another pane. `to(pane, panes)` gives the new
    /// pane, `None` leaves the comparison for the file list (in a folder or git comparison).
    fn switch_pane(&mut self, to: impl FnOnce(usize, usize) -> Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let panes = if self.is_unified() { 1 } else { self.specs.len() };
        if self.selection.is_none() {
            self.move_cursor(0, cx);
        }
        let pane = self.selection.map_or(0, |s| if self.is_unified() { 0 } else { s.pane });
        match to(pane, panes) {
            Some(p) if !self.is_unified() => {
                if let Some(sel) = &mut self.selection {
                    sel.pane = p.min(panes - 1);
                }
            }
            Some(_) => {}
            None => window.dispatch_action(Box::new(FocusList), cx),
        }
        cx.notify();
    }

    pub fn focus_view(&self, window: &mut Window, cx: &mut App) {
        window.focus(&self.focus, cx);
    }

    // --- Go to definition -------------------------------------------------------------------

    #[cfg(test)]
    pub fn scroll_top(&self) -> f32 {
        self.scroll_y
    }

    /// Scroll by `rows` without moving the cursor (J / K in the file list).
    pub fn scroll_by(&mut self, rows: f32, cx: &mut Context<Self>) {
        self.set_scroll(self.scroll_y + rows);
        cx.notify();
    }

    /// The cursor as a file position: file pane, line and char column.
    pub fn cursor_location(&self) -> Option<(usize, u32, u32)> {
        let sel = self.selection?;
        let (p, l) = self.line_at(sel.head, sel.pane)?;
        Some((p, l, sel.col))
    }

    /// Put the cursor on `line` (char column `col`) of file pane `pane`.
    fn jump_to(&mut self, pane: usize, line: u32, col: u32, cx: &mut Context<Self>) {
        let Some(text) = self.line_text(pane, line) else { return };
        let byte = text.char_indices().nth(col as usize).map_or(text.len(), |(b, _)| b);
        self.goto_match(&Match { pane, line, range: byte..byte }, cx);
    }

    /// gd, F12, Ctrl+click: look up the name under the cursor, in this file first, then in the
    /// other files of the same side (folder and git comparisons).
    fn goto_definition(&mut self, new_tab: bool, window: &mut Window, cx: &mut Context<Self>) {
        let (Some((pane, line, col)), Some(model)) = (self.cursor_location(), self.model.clone()) else { return };
        let Some(file) = model.files.get(pane).cloned() else { return };
        let spec = &self.specs[pane];
        let Some(lang) = syntax::language_for(&spec.label()) else {
            window.push_notification("Go to definition: no grammar for this file type.", cx);
            return;
        };
        let range = file.line_range(line);
        let at = range.start + file.line(line).char_indices().nth(col as usize).map_or(file.line(line).len(), |(b, _)| b);
        let side = match spec {
            FileSpec::Source { src, path } => Some((src.clone(), path.clone())),
            _ => None,
        };
        if let Some(c) = self.lookup_cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.lookup_cancel = Some(cancel.clone());
        let task = cx.background_spawn(async move {
            let found = definition::in_file(lang, file.text(), at)?;
            let word = found.word.clone();
            if let Some(local) = found.local {
                return Some((word, vec![local]));
            }
            if !found.tags.is_empty() {
                return Some((word, found.tags));
            }
            let (src, path) = side?;
            let mut defs = definition::in_source(&*src, &word, definition::language_group(lang), Some(&path), &cancel);
            definition::rank(&mut defs, &path);
            Some((word, defs))
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let peek = this.update(cx, |this, _| std::mem::take(&mut this.peek_pending)).unwrap_or(false);
            let _ = this.update_in(cx, |this, window, cx| match result {
                None => window.push_notification("No name under the cursor.", cx),
                Some((word, defs)) if peek && !defs.is_empty() => this.peek(word, defs, pane, window, cx),
                Some((word, defs)) => match defs.len() {
                    0 => window.push_notification(format!("No definition found for `{word}`."), cx),
                    1 => this.go_definition(&defs[0], pane, new_tab, window, cx),
                    _ => super::definitions::open(cx.entity(), word, pane, defs, new_tab, window, cx),
                },
            });
        })
        .detach();
    }

    /// Alt+F12: show the definition where the cursor stays: its item (up to 40 lines) in a
    /// window with Go There; Esc closes it.
    fn peek(&mut self, word: String, defs: Vec<Definition>, pane: usize, window: &mut Window, cx: &mut Context<Self>) {
        use gpui::StatefulInteractiveElement as _;
        let def = defs[0].clone();
        let more = defs.len() - 1;
        let here = self.model.as_ref().and_then(|m| m.files.get(pane).cloned());
        let src = match self.specs.get(pane) {
            Some(FileSpec::Source { src, .. }) => Some(src.clone()),
            _ => None,
        };
        let path = def.path.clone();
        let name = path.clone().or_else(|| self.file_path.clone()).unwrap_or_else(|| self.labels.get(pane).cloned().unwrap_or_default());
        let task = cx.background_spawn(async move {
            let text: Arc<TextFile> = match (&path, src) {
                (None, _) => here?,
                (Some(p), Some(src)) => Arc::new(TextFile::from_bytes(src.read(p).ok()?)),
                (Some(_), None) => return None,
            };
            let items = super::review::items_for(path.as_deref().unwrap_or("x.rs"), &text);
            let end = items
                .iter()
                .filter(|it| it.lines.start <= def.line && def.line < it.lines.end)
                .min_by_key(|it| it.lines.end - it.lines.start)
                .map_or(def.line + 12, |it| it.lines.end)
                .min(def.line + 40)
                .min(text.line_count());
            let start = items.iter().filter(|it| it.lines.start <= def.line && def.line < it.lines.end).map(|it| it.lines.start).max().unwrap_or(def.line).max(def.line.saturating_sub(3));
            Some((start..end).map(|l| (l, text.line(l).trim_end().replace('\t', "    "))).collect::<Vec<_>>())
        });
        let this = cx.entity().downgrade();
        let def2 = defs[0].clone();
        cx.spawn_in(window, async move |_, cx| {
            let Some(lines) = task.await else { return };
            let _ = cx.update(|window, cx| {
                let title = format!("{word} · {}:{}{}", name.rsplit('/').next().unwrap_or(&name), def2.line + 1, if more > 0 { format!(" · {more} more") } else { String::new() });
                window.open_dialog(cx, move |dialog, _, cx| {
                    let theme = cx.theme();
                    let mono = theme.mono_font_family.clone();
                    let rows = lines.iter().map(|(l, t)| {
                        gpui_component::h_flex()
                            .gap_3()
                            .when(*l == def2.line, |el| el.bg(theme.accent.opacity(0.25)))
                            .child(div().w(px(48.0)).flex_none().text_right().text_color(theme.muted_foreground).child((l + 1).to_string()))
                            .child(div().whitespace_nowrap().child(if t.is_empty() { " ".to_string() } else { t.clone() }))
                    });
                    let (this, def) = (this.clone(), def2.clone());
                    dialog
                        .title(title.clone())
                        .w(px(860.0))
                        .child(
                            gpui_component::v_flex()
                                .id("peek")
                                .max_h(px(560.0))
                                .overflow_y_scroll()
                                .font_family(mono)
                                .text_sm()
                                .children(rows),
                        )
                        .footer(
                            gpui_component::h_flex().w_full().justify_end().gap_2().child(
                                Button::new("peek-go").label("Go There").primary().on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let _ = this.update(cx, |v, cx| v.go_definition(&def, pane, false, window, cx));
                                }),
                            ),
                        )
                });
            });
        })
        .detach();
    }

    /// Jump to `def`, found from file pane `pane`: in this file, or (another file) through the
    /// folder or git comparison around this view.
    /// With `new_tab` (gD, Ctrl+F12) the definition opens in a tab of its own, if this view
    /// shows a file of a folder or git comparison.
    pub fn go_definition(&mut self, def: &Definition, pane: usize, new_tab: bool, window: &mut Window, cx: &mut Context<Self>) {
        let target = def.path.clone().or_else(|| self.file_path.clone());
        if new_tab && let Some(path) = target {
            window.dispatch_action(Box::new(OpenTabAt { path, pane, line: def.line }), cx);
            return;
        }
        let Some(line_text) = (match &def.path {
            None => self.line_text(pane, def.line).map(str::to_string),
            Some(_) => Some(def.snippet.clone()),
        }) else {
            return;
        };
        match &def.path {
            None => {
                if let Some(here) = self.cursor_location() {
                    self.jumps_back.push(here);
                    self.jumps_fwd.clear();
                }
                let col = line_text.get(..def.col as usize).map_or(0, |t| t.chars().count()) as u32;
                self.jump_to(pane, def.line, col, cx);
            }
            Some(path) => window.dispatch_action(
                Box::new(RevealDefinition { path: path.clone(), pane, line: def.line }),
                cx,
            ),
        }
    }

    /// Ctrl+O / Alt+←: back to where go to definition started (this file); without an entry
    /// here, the folder or git comparison goes back to the previous file.
    fn jump_back(&mut self, forward: bool, cx: &mut Context<Self>) {
        let here = self.cursor_location();
        let (from, to) = if forward { (&mut self.jumps_fwd, &mut self.jumps_back) } else { (&mut self.jumps_back, &mut self.jumps_fwd) };
        let Some(target) = from.pop() else {
            cx.propagate();
            return;
        };
        to.extend(here);
        self.jump_to(target.0, target.1, target.2, cx);
    }

    // --- Search -------------------------------------------------------------------------------

    /// Files, short pane names and the current query, for the find dialog.
    pub fn search_seed(&self) -> Option<(Vec<Arc<TextFile>>, Vec<String>, String)> {
        let model = self.model.as_ref()?;
        let names: Vec<String> = match self.specs.len() {
            3 => vec!["left".into(), "base".into(), "right".into()],
            _ => vec!["left".into(), "right".into()],
        };
        Some((model.files.clone(), names, self.search.as_ref().map(|s| s.query.clone()).unwrap_or_default()))
    }

    /// Show `matches` (found for `query`) as the current search.
    pub fn set_search_results(&mut self, query: &str, pattern: Pattern, matches: Arc<Vec<Match>>, cx: &mut Context<Self>) {
        self.search = search::compile(query, pattern).map(|_| Search { query: query.to_string(), matches, backward: false });
        cx.notify();
    }

    /// Put the cursor on match `m` (opening a fold that hides it) and scroll it into view.
    pub fn goto_match(&mut self, m: &Match, cx: &mut Context<Self>) {
        let mut row = self.display_row_for_line(m.pane, m.line);
        if matches!(self.align.rows.get(row).map(|r| r.kind), Some(RowKind::Fold(_))) {
            self.expand_fold_row(row);
            row = self.display_row_for_line(m.pane, m.line);
        }
        let col = self.line_text(m.pane, m.line).map_or(0, |t| t[..m.range.start.min(t.len())].chars().count());
        let pane = if self.is_unified() { 0 } else { m.pane };
        self.visual = false;
        self.current = None;
        self.selection = Some(Selection::caret(pane, row as u32, col as u32));
        let vis = self.metrics.get().visible_rows();
        let top = self.row_top(row);
        if top < self.scroll_y || top + 1.0 > self.scroll_y + vis {
            self.set_scroll(top - vis / 3.0);
        }
        self.ensure_visible(row);
        cx.notify();
    }

    /// The panes and line ranges row `r` shows (a fold row covers several lines).
    fn row_lines(&self, r: usize) -> Vec<(usize, Range<u32>)> {
        let Some(row) = self.align.rows.get(r) else { return Vec::new() };
        let n = match row.kind {
            RowKind::Fold(n) => n,
            _ => 1,
        };
        let panes: Vec<usize> = if self.is_unified() {
            vec![if matches!(row.kind, RowKind::Fold(_)) { 1 } else { Self::unified_side(row) }]
        } else {
            (0..self.specs.len()).collect()
        };
        panes.into_iter().filter_map(|p| row.lines[p].map(|l| (p, l..l + n))).collect()
    }

    /// The next match from the cursor (wrapping around the end), in display order. Side by
    /// side, only the cursor's pane is searched (like a vim buffer).
    /// `inclusive`: a match right at the cursor counts (incremental search).
    fn find_from_cursor(&self, backward: bool, inclusive: bool) -> Option<Match> {
        let only_pane = (!self.is_unified()).then(|| self.cursor_pane());
        let search = self.search.as_ref()?;
        let matches = &search.matches;
        if matches.is_empty() {
            return None;
        }
        let n = self.align.rows.len();
        let start = self.cursor_row() as usize;
        let (cpane, cbyte) = match self.selection {
            Some(sel) => {
                let (p, l) = self.line_at(sel.head, sel.pane).unwrap_or((sel.pane, 0));
                let byte = self.line_text(p, l).map_or(0, |t| t.char_indices().nth(sel.col as usize).map_or(t.len(), |(b, _)| b));
                (p, byte)
            }
            None => (0, 0),
        };
        for step in 0..=n {
            let r = if backward { (start + n * 2 - step) % n } else { (start + step) % n };
            let mut cands: Vec<&Match> = Vec::new();
            for (p, lines) in self.row_lines(r) {
                if only_pane.is_some_and(|op| op != p) {
                    continue;
                }
                let lo = matches.partition_point(|m| (m.pane, m.line) < (p, lines.start));
                let hi = matches.partition_point(|m| (m.pane, m.line) < (p, lines.end));
                cands.extend(&matches[lo..hi]);
            }
            if step == 0 {
                cands.retain(|m| {
                    let key = (m.pane, m.range.start);
                    match (backward, inclusive) {
                        (false, true) => key >= (cpane, cbyte),
                        (false, false) => key > (cpane, cbyte),
                        (true, _) => key < (cpane, cbyte),
                    }
                });
            }
            let pick = if backward { cands.into_iter().max() } else { cands.into_iter().min() };
            if let Some(m) = pick {
                return Some(m.clone());
            }
        }
        None
    }

    /// n / N, F3 / Shift+F3: next match in the search direction (or against it).
    fn find_next(&mut self, reverse: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(search) = &self.search else {
            window.dispatch_action(Box::new(FindText), cx);
            return;
        };
        let backward = search.backward != reverse;
        if let Some(m) = self.find_from_cursor(backward, false) {
            self.goto_match(&m, cx);
        }
    }

    /// * / #: search the word under the cursor.
    fn search_word(&mut self, backward: bool, cx: &mut Context<Self>) {
        if self.selection.is_none() {
            self.move_cursor(0, cx);
        }
        let Some(sel) = self.selection else { return };
        let chars: Vec<char> = self.cursor_text().unwrap_or("").chars().collect();
        // The word at the cursor, or the next word on the line (like vim).
        let Some(at) = (sel.col as usize..chars.len()).find(|&i| char_class(chars[i]) == 2) else { return };
        let mut a = at;
        while a > 0 && char_class(chars[a - 1]) == 2 {
            a -= 1;
        }
        let mut b = at;
        while b < chars.len() && char_class(chars[b]) == 2 {
            b += 1;
        }
        let word: String = chars[a..b].iter().collect();
        let Some(model) = self.model.clone() else { return };
        self.search = Search::new(&word, Pattern::Word, &model.files, backward);
        if let Some(sel) = &mut self.selection {
            sel.col = a as u32;
        }
        if let Some(m) = self.find_from_cursor(backward, false) {
            self.goto_match(&m, cx);
        }
        cx.notify();
    }

    /// `/` or `?`: open the find bar at the bottom of the view.
    fn open_find_bar(&mut self, backward: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.model.is_none() {
            return;
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(if backward { "Find backwards (regex)" } else { "Find (regex)" }));
        let sub = cx.subscribe_in(&input, window, |this, input, ev: &InputEvent, window, cx| match ev {
            InputEvent::Change => {
                let q = input.read(cx).value().to_string();
                this.incremental_search(&q, cx);
            }
            InputEvent::PressEnter { .. } => this.close_find_bar(true, window, cx),
            _ => {}
        });
        input.update(cx, |s, cx| s.focus(window, cx));
        self.find_bar = Some(FindBar { input, backward, origin: (self.selection, self.scroll_y), _sub: sub });
        cx.notify();
    }

    fn incremental_search(&mut self, query: &str, cx: &mut Context<Self>) {
        let Some(bar) = &self.find_bar else { return };
        let (backward, (sel, scroll)) = (bar.backward, bar.origin);
        self.selection = sel;
        self.scroll_y = scroll;
        let Some(model) = self.model.clone() else { return };
        self.search = Search::new(query, Pattern::Regex, &model.files, backward);
        if let Some(m) = self.find_from_cursor(backward, !backward) {
            self.goto_match(&m, cx);
        }
        cx.notify();
    }

    /// Close the find bar; `keep`: stay at the match (Enter), else go back (Escape).
    fn close_find_bar(&mut self, keep: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(bar) = self.find_bar.take()
            && !keep {
                (self.selection, self.scroll_y) = bar.origin;
                self.search = None;
            }
        window.focus(&self.focus, cx);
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
        if let Some(out) = self.selection_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(out));
        }
    }

    /// The selected text: exactly the selected characters, or the selected lines (the cursor
    /// line without a selection).
    pub fn selection_text(&self) -> Option<String> {
        if let Some(span) = self.char_span() {
            return Some(self.span_text(span));
        }
        let (Some(sel), Some(model)) = (self.selection, &self.model) else { return None };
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
        Some(out)
    }

    /// The text of a char-wise selection in the selection's pane: filler rows add nothing, a
    /// fold adds the lines it hides.
    fn span_text(&self, span: CharSpan) -> String {
        let pane = self.selection.map_or(0, |s| s.pane);
        let mut lines: Vec<Option<&str>> = Vec::new();
        for r in span.start.0..=span.end.0 {
            let Some(row) = self.align.rows.get(r as usize) else { break };
            if let RowKind::Fold(n) = row.kind {
                let side = if self.is_unified() { usize::from(row.lines[1].is_some()) } else { pane };
                match row.lines.get(side).copied().flatten() {
                    Some(l) => lines.extend((l..l + n).map(|i| self.line_text(side, i))),
                    None => lines.push(None),
                }
                continue;
            }
            lines.push(self.line_at(r, pane).and_then(|(p, l)| self.line_text(p, l)));
        }
        text_select::chars_text(&lines, span.start.1 as usize, span.end.1 as usize)
    }

    /// Display row and char column under visual line `v` and `x` (from the text start of the
    /// selection pane `pane`). `after`: the nearest place between two chars instead of the
    /// char under the pointer (see `char_at`). Press and drag must use the same rule.
    fn pos_at(&self, pane: usize, v: f32, x: f32, after: bool) -> (u32, u32) {
        let m = self.metrics.get();
        let ri = self.row_at(v).min(self.align.rows.len().saturating_sub(1));
        let seg = (v - self.row_top(ri)).floor().max(0.0) as usize;
        let cw = m.char_w.max(1.0);
        let fcol = match self.wrap() {
            Some(w) => seg as f32 * w.cols as f32 + (x / cw).max(0.0),
            None => ((x + self.scroll_x) / cw).max(0.0),
        };
        let col = self
            .line_at(ri as u32, pane)
            .and_then(|(fp, l)| self.line_text(fp, l))
            .map_or(0, |t| char_at(t, fcol, self.tab_width, after));
        (ri as u32, col as u32)
    }

    fn on_scroll(&mut self, ev: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        super::review::input(cx);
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
        if dx != 0.0 && self.wrap().is_none() {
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
        if let Some((pane, v, x)) = m.hit(ev.position, self.scroll_y) {
            if v >= self.vtotal() {
                self.selection = None;
                self.visual = false;
                cx.notify();
                return;
            }
            let ri = self.row_at(v);
            let row = ri as u32;
            // The icon lane: run the line's item, or offer several as a menu; an empty cell adds a note.
            if m.lane_w > 0.0 && x < m.lane_w - m.gutter_w && ev.button == MouseButton::Left {
                let items = self.items_at_row(ri);
                if !items.is_empty() {
                    self.gutter_menu(items, window, cx);
                    return;
                }
                if self.align.rows.get(ri).is_some_and(|r| !matches!(r.kind, RowKind::Fold(_))) {
                    // The view keeps no focus: the dialog's text field gets it.
                    window.prevent_default();
                    self.add_note_at(pane, row, Kind::Note, window, cx);
                    return;
                }
            }
            if let Some(r) = self.align.rows.get(ri)
                && matches!(r.kind, RowKind::Fold(_)) {
                    self.expand_fold(ri, cx);
                    return;
                }
            // Cursor column from the click: wrapped segment and x position. A press in the text
            // selects characters, one in the line numbers whole lines. Without vim the caret
            // goes to the nearest place between two chars, by the same rule as the drag's end
            // (`on_mouse_move`); vim's cursor is on the char under the pointer.
            let in_text = x >= 0.0;
            let inclusive = self.vim;
            let under = self.pos_at(pane, v, x, false).1;
            let col = if in_text && !inclusive { self.pos_at(pane, v, x, true).1 } else { under };
            self.drag_chars = in_text;
            if ev.modifiers.shift {
                if let Some(mut sel) = self.selection {
                    if in_text && sel.kind == SelKind::Lines && sel.anchor == sel.head {
                        sel.anchor_col = self.clamp_col(sel.head, sel.col, inclusive);
                        sel.kind = SelKind::Chars { inclusive };
                    }
                    sel.head = row;
                    sel.col = col;
                    self.selection = Some(sel);
                    self.visual = true;
                    self.selecting = true;
                }
            } else if in_text && ev.click_count >= 2 {
                // Double click: the word; triple click: the line.
                self.visual = true;
                let chars: Vec<char> = self.line_at(row, pane).and_then(|(p, l)| self.line_text(p, l)).unwrap_or("").chars().collect();
                let word = text_select::find(&[chars], Pos::new(0, under as usize), Object::Word, false, None);
                self.selection = Some(match word {
                    Some((s, e)) if ev.click_count == 2 => Selection {
                        anchor_col: s.col as u32,
                        col: (e.col + usize::from(!inclusive)) as u32,
                        kind: SelKind::Chars { inclusive },
                        ..Selection::caret(pane, row, 0)
                    },
                    // In vim a one-line `V`.
                    _ if inclusive => Selection::caret(pane, row, under),
                    // Else the line and its line break, as in an editor: Shift+arrows go on
                    // from its end (the next row's start; the line's end on the last row).
                    _ => {
                        let next = row + 1 < self.align.rows.len() as u32;
                        let (head, col) = if next { (row + 1, 0) } else { (row, self.clamp_col(row, u32::MAX, false)) };
                        Selection { anchor: row, anchor_col: 0, head, col, kind: SelKind::Chars { inclusive: false }, pane }
                    }
                });
                self.selecting = false;
            } else {
                self.visual = false;
                self.selection = Some(Selection::caret(pane, row, col));
                // Ctrl+click (Cmd+click on macOS): go to the definition of the clicked name.
                let goto = ev.modifiers.secondary(cx);
                self.selecting = !goto;
                if goto {
                    self.goto_definition(ev.modifiers.shift, window, cx);
                }
            }
            cx.notify();
        }
    }

    fn on_mouse_move(&mut self, ev: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        super::review::input(cx);
        // Hovering the icon lane lists the line's items.
        let m = self.metrics.get();
        // An empty cell of a line that can take a note shows a faint "+" and "Add note".
        let lane_hit = m.hit(ev.position, self.scroll_y).filter(|&(_, v, x)| m.lane_w > 0.0 && x < m.lane_w - m.gutter_w && v < self.vtotal());
        let mut plus = None;
        let hover = lane_hit.and_then(|(pane, v, _)| {
            let row = self.row_at(v) as u32;
            let items = self.items_at_row(row as usize);
            if !items.is_empty() {
                return Some((ev.position, items.into_iter().map(|i| i.label).collect::<Vec<_>>()));
            }
            let line = self.line_at(row, pane).filter(|_| self.can_annotate(pane, row))?;
            plus = Some(line);
            Some((ev.position, vec!["Add note".to_string()]))
        });
        if hover.as_ref().map(|h| &h.1) != self.hover.as_ref().map(|h| &h.1) || plus != self.lane_plus {
            self.hover = hover;
            self.lane_plus = plus;
            cx.notify();
        }
        if ev.pressed_button != Some(MouseButton::Left) {
            self.selecting = false;
            self.overview_drag = false;
            return;
        }
        if self.overview_drag {
            self.scroll_to_overview(ev.position.y, cx);
        } else if self.selecting
            && let Some(mut sel) = self.selection
        {
            let m = self.metrics.get();
            let y = f32::from(ev.position.y) - f32::from(m.bounds.origin.y);
            let v = self.scroll_y + y / m.row_h.max(1.0);
            let x = f32::from(ev.position.x) - m.pane_x(if self.is_unified() { 0 } else { sel.pane }) - m.gutter_w;
            if self.drag_chars {
                let inclusive = self.vim;
                let (row, col) = self.pos_at(sel.pane, v, x, !inclusive);
                if sel.kind == SelKind::Lines && (row, col) != (sel.head, sel.col) {
                    sel.anchor_col = self.clamp_col(sel.anchor, sel.col, inclusive);
                    sel.kind = SelKind::Chars { inclusive };
                    // In vim a drag starts visual mode, as there.
                    self.visual |= inclusive;
                }
                (sel.head, sel.col) = (row, col);
            } else {
                sel.head = self.row_at(v).min(self.align.rows.len().saturating_sub(1)) as u32;
            }
            if self.selection != Some(sel) {
                self.selection = Some(sel);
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
        let target = frac * self.vtotal() - m.visible_rows() / 2.0;
        self.set_scroll(target);
        cx.notify();
    }

    fn set_whitespace(&mut self, ws: WhitespaceMode, cx: &mut Context<Self>) {
        if self.opts.whitespace != ws {
            self.opts.whitespace = ws;
            self.rediff(cx);
            cx.notify();
        }
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        use gpui_kit_assets::IconName as K;
        let changes = self.spans.len();
        let pos = match self.current {
            Some(c) => format!("{}/{}", c + 1, changes),
            None => format!("{changes}"),
        };
        let ws = self.opts.whitespace;
        let ws_label = match ws {
            WhitespaceMode::Exact => "Exact",
            WhitespaceMode::Trailing => "Trailing",
            WhitespaceMode::Change => "Amount",
            WhitespaceMode::All => "All",
        };
        let stats = self.model.as_ref().and_then(|m| m.diff2.as_ref().map(|d| d.stats));
        let review_status = self.review_status(cx);
        let this = cx.entity().downgrade();
        let theme = cx.theme();
        let group_label = |text: &'static str| div().text_xs().text_color(theme.muted_foreground).child(text);
        h_flex()
            .flex_wrap()
            .gap_1()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(theme.border)
            // Navigation and statistics.
            .child(
                ButtonGroup::new("nav")
                    .outline()
                    .xsmall()
                    .disabled(changes == 0)
                    .child(Button::new("prev").icon(Icon::new(K::ArrowUp)).tooltip("Previous change (Alt+↑)"))
                    .child(Button::new("next").icon(Icon::new(K::ArrowDown)).tooltip("Next change (Alt+↓)"))
                    .on_click(cx.listener(|this, ixs: &Vec<usize>, _, cx| {
                        // Not a toggle: the group reports the clicked button as selected.
                        if ixs.contains(&0) {
                            this.prev_change(cx);
                        } else {
                            this.next_change(cx);
                        }
                    })),
            )
            .child(
                div()
                    .text_sm()
                    .flex_none()
                    .whitespace_nowrap()
                    .ml_1()
                    .child(if changes == 0 && !self.loading { "no changes".to_string() } else { format!("{pos} change{}", if changes == 1 && !pos.contains('/') { "" } else { "s" }) }),
            )
            .when_some(stats, |el, s| {
                el.child(
                    h_flex()
                        .gap_1()
                        .flex_none()
                        .text_sm()
                        .child(div().text_color(theme.green).child(format!("+{}", s.added)))
                        .child(div().text_color(theme.red).child(format!("−{}", s.removed))),
                )
            })
            .when_some(self.model.as_ref(), |el, m| {
                el.child(
                    div()
                        .text_xs()
                        .min_w_0()
                        .truncate()
                        .text_color(theme.muted_foreground)
                        .child(format!(
                            "load {:.0} ms · diff {:.0} ms",
                            m.load_time.as_secs_f64() * 1e3,
                            m.diff_time.as_secs_f64() * 1e3
                        )),
                )
            })
            .when_some(review_status, |el, (text, ratio)| {
                el.child(
                    Button::new("review-status")
                        .ghost()
                        .xsmall()
                        .child(
                            h_flex()
                                .gap_1()
                                .child(super::tree_view::coverage_ring(ratio, theme.accent, theme.border))
                                .child(text),
                        )
                        .tooltip("Review coverage of this file; click for the breakdown and how it is measured")
                        .on_click(|_, window, cx| window.dispatch_action(Box::new(ReviewCoverage), cx)),
                )
            })
            .child(div().flex_1())
            // View.
            .child(
                h_flex()
                    .flex_none()
                    .gap_1()
                    .when(self.specs.len() == 2, |el| {
                        el.child(
                            ButtonGroup::new("layout")
                                .outline()
                                .xsmall()
                                .child(Button::new("sbs").icon(Icon::new(K::Columns2)).tooltip("Side by side (Ctrl+Shift+I)").selected(!self.unified))
                                .child(Button::new("inline").icon(Icon::new(K::Rows2)).tooltip("Inline (Ctrl+Shift+I)").selected(self.unified))
                                .on_click(cx.listener(|this, ixs: &Vec<usize>, _, cx| {
                                    if (ixs.first() == Some(&1)) != this.unified {
                                        this.toggle_unified(cx);
                                    }
                                })),
                        )
                    })
                    .child(
                        Button::new("fold")
                            .icon(Icon::new(K::FoldVertical))
                            .label("Changes only")
                            .outline()
                            .xsmall()
                            .selected(self.fold)
                            .tooltip("Fold unchanged regions (Ctrl+Shift+Z)")
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_fold(cx))),
                    )
                    .child(
                        Button::new("wrap")
                            .icon(Icon::new(K::TextWrap))
                            .label("Wrap")
                            .outline()
                            .xsmall()
                            .selected(self.wrap_on)
                            .tooltip("Wrap long lines (Alt+Z)")
                            .on_click(|_, _, cx| state::update_settings(cx, |s| s.wrap_lines = !s.wrap_lines)),
                    ),
            )
            // What counts as a difference.
            .child(
                h_flex()
                    .flex_none()
                    .gap_1()
                    .ml_2()
                    .child(group_label("Ignore"))
                    .child(
                        Button::new("ws")
                            .icon(Icon::new(K::Space))
                            .label(ws_label)
                            .dropdown_caret(true)
                            .outline()
                            .xsmall()
                            .tooltip("Whitespace (Ctrl+Shift+W cycles)")
                            .dropdown_menu(move |menu, _, _| {
                                let item = |menu: PopupMenu, label: &'static str, mode: WhitespaceMode| {
                                    let this = this.clone();
                                    menu.item(PopupMenuItem::new(label).checked(ws == mode).on_click(move |_, _, cx| {
                                        let _ = this.update(cx, |v, cx| v.set_whitespace(mode, cx));
                                    }))
                                };
                                let menu = item(menu, "Compare whitespace exactly", WhitespaceMode::Exact);
                                let menu = item(menu, "Ignore trailing whitespace", WhitespaceMode::Trailing);
                                let menu = item(menu, "Ignore changes in amount", WhitespaceMode::Change);
                                item(menu, "Ignore all whitespace", WhitespaceMode::All)
                            }),
                    )
                    .child(
                        ButtonGroup::new("ignore")
                            .outline()
                            .xsmall()
                            .multiple(true)
                            .child(Button::new("eol").icon(Icon::new(K::Pilcrow)).label("EOL").tooltip("Ignore line endings").selected(self.opts.ignore_eol))
                            .child(Button::new("case").icon(Icon::new(K::CaseSensitive)).label("Case").tooltip("Ignore case").selected(self.opts.ignore_case))
                            .child(
                                Button::new("blank")
                                    .icon(Icon::new(K::BetweenHorizontalStart))
                                    .label("Blank lines")
                                    .tooltip("Ignore blank lines")
                                    .selected(self.opts.ignore_blank_lines),
                            )
                            .on_click(cx.listener(|this, ixs: &Vec<usize>, _, cx| {
                                let (e, c, b) = (ixs.contains(&0), ixs.contains(&1), ixs.contains(&2));
                                this.toggle_option(
                                    |o| {
                                        o.ignore_eol = e;
                                        o.ignore_case = c;
                                        o.ignore_blank_lines = b;
                                    },
                                    cx,
                                );
                            })),
                    ),
            )
            .child(
                Button::new("find")
                    .icon(Icon::new(K::Search))
                    .outline()
                    .xsmall()
                    .ml_2()
                    .tooltip("Find (Ctrl+F)")
                    .on_click(|_, window, cx| window.dispatch_action(Box::new(FindText), cx)),
            )
    }

    fn render_find_bar(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let bar = self.find_bar.as_ref()?;
        let theme = cx.theme();
        let count = self.search.as_ref().map(|s| s.matches.len());
        Some(
            h_flex()
                .key_context("FindBar")
                .gap_2()
                .px_2()
                .py_1()
                .border_t_1()
                .border_color(theme.border)
                .bg(theme.title_bar)
                .child(div().font_family(theme.mono_font_family.clone()).child(if bar.backward { "?" } else { "/" }))
                .child(div().flex_1().child(Input::new(&bar.input).small()))
                .child(div().text_xs().text_color(theme.muted_foreground).child(match count {
                    None => "Enter: go · Esc: back".to_string(),
                    Some(0) => "no matches".to_string(),
                    Some(n) if n >= search::MAX_MATCHES => "100 000+ matches".to_string(),
                    Some(n) => format!("{n} matches"),
                }))
                .into_any_element(),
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
        self.vim = settings.vim_mode;
        self.tab_width = settings.tab_width as usize;
        self.wrap_on = settings.wrap_lines;
        self.update_wrap();
        if self.wrap().is_some() {
            self.scroll_x = 0.0;
        }
        let marks = self.bookmarked_lines(cx);
        if self.notes_dirty {
            self.refresh_notes(cx);
        }
        self.sync_review(cx);
        self.sync_items(cx);
        let review_marks = self.review_marks(cx);
        self.gutter = Rc::new(self.gutter_items(&marks, cx));
        let cursor = self.selection.map(|s| (s.head, s.pane, s.col));
        let cursor_match = match self.selection {
            Some(sel) => self.line_at(sel.head, sel.pane).map(|(p, l)| {
                let byte = self.line_text(p, l).map_or(0, |t| t.char_indices().nth(sel.col as usize).map_or(t.len(), |(b, _)| b));
                (p, l, byte)
            }),
            _ => None,
        };
        let wrap_snapshot = self.wrap().map(|_| self.wrap.clone().unwrap());
        let theme = cx.theme();
        let font_family = theme.mono_font_family.clone();
        let font_size = theme.mono_font_size;
        let snapshot = PaintState {
            wrap: wrap_snapshot,
            wrap_wanted: self.wrap_on,
            cursor,
            cursor_match,
            matches: self.search.as_ref().map(|s| s.matches.clone()),
            focused: self.focus.is_focused(window),
            unified: self.is_unified(),
            partners: self.partners.clone(),
            marks,
            review_marks,
            dim_read: settings.review_dim_read.then(|| theme.background.opacity(0.55)),
            items: self.items.1.clone(),
            ident_marks: self
                .review
                .as_ref()
                .map(|r| r.read(cx).marks.clone())
                .filter(|m| !m.is_empty())
                .map(|m| (m, [theme.green, theme.blue, theme.red])),
            notes: self.notes.clone(),
            gutter: self.gutter.clone(),
            lane_plus: self.lane_plus,
            row_index: self.gutter_rows(),
            lane: settings.gutter_icons,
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
            char_sel: self.char_span(),
            caret_past_end: !self.vim,
            colors,
            font: font(font_family),
            font_size,
            metrics: self.metrics.clone(),
            panes: self.specs.len(),
            highlighters: self.highlighters.clone(),
            highlight_theme: theme.highlight_theme.clone(),
            buffer: self.buffer.clone(),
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
                .on_mouse_down(MouseButton::Right, cx.listener(Self::on_right_down))
                .on_mouse_move(cx.listener(Self::on_mouse_move))
                .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
                .child(
                    canvas(|_, _, _| (), move |bounds, (), window, cx| snapshot.paint(bounds, window, cx))
                        .size_full(),
                )
                .into_any_element()
        };

        let find_bar = self.render_find_bar(cx);
        v_flex()
            .id("file-diff")
            .key_context({
                let mut k = gpui::KeyContext::default();
                k.add("FileDiff");
                if self.vim {
                    k.add("vim");
                }
                if self.buffer.is_some() {
                    k.add("buffer");
                }
                if super::review::focus_mode(cx) {
                    k.add("focusmode");
                }
                // Also for a selection made without visual mode (a drag in the line numbers): then
                // `y` copies it at once instead of waiting whether `yy` or `yiw` follows.
                if self.visual || self.has_selection() {
                    k.add("visual");
                }
                k
            })
            .on_action(cx.listener(|this, _: &FocusConfirmNext, window, cx| this.confirm_and_next(window, cx)))
            .on_action(cx.listener(|this, _: &WhichCommit, window, cx| this.which_commit(window, cx)))
            .on_action(cx.listener(|this, _: &OpenExcerpt, window, cx| this.open_excerpt(window, cx)))
            .on_action(cx.listener(|this, _: &PinUnit, window, cx| this.pin_unit(window, cx)))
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
            // Vim mode.
            .on_action(cx.listener(|this, _: &CursorDown, _, cx| this.move_cursor(1, cx)))
            .on_action(cx.listener(|this, _: &CursorUp, _, cx| this.move_cursor(-1, cx)))
            .on_action(cx.listener(|this, _: &HalfPageDown, _, cx| {
                let v = (this.metrics.get().visible_rows() / 2.0).floor();
                this.scroll_cursor(v, cx)
            }))
            .on_action(cx.listener(|this, _: &HalfPageUp, _, cx| {
                let v = (this.metrics.get().visible_rows() / 2.0).floor();
                this.scroll_cursor(-v, cx)
            }))
            .on_action(cx.listener(|this, _: &CursorPageDown, _, cx| {
                let v = (this.metrics.get().visible_rows() - 2.0).max(1.0).floor();
                this.scroll_cursor(v, cx)
            }))
            .on_action(cx.listener(|this, _: &CursorPageUp, _, cx| {
                let v = (this.metrics.get().visible_rows() - 2.0).max(1.0).floor();
                this.scroll_cursor(-v, cx)
            }))
            .on_action(cx.listener(|this, _: &CursorTop, _, cx| this.set_cursor(0, None, cx)))
            .on_action(cx.listener(|this, _: &CursorBottom, _, cx| this.set_cursor(i64::MAX / 2, None, cx)))
            .on_action(cx.listener(|this, _: &CenterCursor, _, cx| this.center_cursor(cx)))
            .on_action(cx.listener(|this, _: &ToggleVisual, _, cx| this.toggle_visual(SelKind::Lines, cx)))
            .on_action(cx.listener(|this, _: &ToggleVisualChars, _, cx| this.toggle_visual(SelKind::Chars { inclusive: true }, cx)))
            .on_action(cx.listener(|this, _: &SwapSelectionEnds, _, cx| this.swap_ends(cx)))
            .on_action(cx.listener(|this, a: &SelectObject, _, cx| this.select_object(a.key, a.around, cx)))
            .on_action(cx.listener(|this, a: &YankObject, _, cx| this.yank_object(a.key, a.around, cx)))
            .on_action(cx.listener(|this, _: &SelectAll, _, cx| this.select_all(cx)))
            .on_action(cx.listener(|this, _: &SelectLeft, _, cx| {
                this.extend_chars(|t, cx| t.move_col(|_, i| i.checked_sub(1), false, true, cx), cx)
            }))
            .on_action(cx.listener(|this, _: &SelectRight, _, cx| {
                this.extend_chars(|t, cx| t.move_col(|c, i| (i < c.len()).then_some(i + 1), true, true, cx), cx)
            }))
            .on_action(cx.listener(|this, _: &SelectWordLeft, _, cx| this.extend_chars(|t, cx| t.move_col(word_start_before, false, true, cx), cx)))
            .on_action(cx.listener(|this, _: &SelectWordRight, _, cx| this.extend_chars(|t, cx| t.move_col(word_end_before, true, true, cx), cx)))
            .on_action(cx.listener(|this, _: &SelectLineStart, _, cx| {
                this.extend_chars(|t, cx| t.move_col(|c, _| Some(c.iter().position(|ch| !ch.is_whitespace()).unwrap_or(0)), false, false, cx), cx)
            }))
            .on_action(cx.listener(|this, _: &SelectLineEnd, _, cx| this.extend_chars(|t, cx| t.move_col(|c, _| Some(c.len()), true, false, cx), cx)))
            .on_action(cx.listener(|this, _: &SelectTop, _, cx| this.extend_chars(|t, cx| t.set_cursor(0, Some(0), cx), cx)))
            .on_action(cx.listener(|this, _: &SelectBottom, _, cx| {
                this.extend_chars(
                    |t, cx| {
                        t.set_cursor(i64::MAX / 2, Some(0), cx);
                        t.move_col(|c, _| Some(c.len()), true, false, cx);
                    },
                    cx,
                )
            }))
            .on_action(cx.listener(|this, _: &ExtendDown, _, cx| this.extend_selection(|t, cx| t.move_cursor(1, cx), cx)))
            .on_action(cx.listener(|this, _: &ExtendUp, _, cx| this.extend_selection(|t, cx| t.move_cursor(-1, cx), cx)))
            .on_action(cx.listener(|this, _: &ExtendPageDown, _, cx| {
                let v = (this.metrics.get().visible_rows() - 2.0).max(1.0).floor();
                this.extend_selection(|t, cx| t.scroll_cursor(v, cx), cx)
            }))
            .on_action(cx.listener(|this, _: &ExtendPageUp, _, cx| {
                let v = (this.metrics.get().visible_rows() - 2.0).max(1.0).floor();
                this.extend_selection(|t, cx| t.scroll_cursor(-v, cx), cx)
            }))
            .on_action(cx.listener(|this, _: &ExitVisual, _, cx| this.exit_visual(cx)))
            .on_action(cx.listener(|this, _: &Yank, _, cx| this.yank(cx)))
            // Without vim the cursor can stand after a line's last char, and ← / → go on to the
            // previous line's end and the next line's start, as in an editor.
            .on_action(cx.listener(|this, _: &CursorLeft, _, cx| {
                let vim = this.vim;
                this.move_col(move |_, i| if vim { Some(i.saturating_sub(1)) } else { i.checked_sub(1) }, false, !vim, cx)
            }))
            .on_action(cx.listener(|this, _: &CursorRight, _, cx| {
                let vim = this.vim;
                this.move_col(
                    move |c, i| if vim { Some((i + 1).min(c.len().saturating_sub(1))) } else { (i < c.len()).then_some(i + 1) },
                    true,
                    !vim,
                    cx,
                )
            }))
            .on_action(cx.listener(|this, _: &LineStart, _, cx| this.move_col(|_, _| Some(0), false, false, cx)))
            .on_action(cx.listener(|this, _: &LineFirstChar, _, cx| {
                this.move_col(|c, _| Some(c.iter().position(|ch| !ch.is_whitespace()).unwrap_or(0)), false, false, cx)
            }))
            .on_action(cx.listener(|this, _: &LineEnd, _, cx| {
                let vim = this.vim;
                this.move_col(move |c, _| Some(if vim { c.len().saturating_sub(1) } else { c.len() }), true, false, cx)
            }))
            .on_action(cx.listener(|this, _: &WordNext, _, cx| this.move_col(word_start_after, true, false, cx)))
            .on_action(cx.listener(|this, _: &WordPrev, _, cx| this.move_col(word_start_before, false, false, cx)))
            .on_action(cx.listener(|this, _: &WordEnd, _, cx| this.move_col(word_end_after, true, false, cx)))
            .on_action(cx.listener(|this, _: &PaneLeft, window, cx| this.switch_pane(|p, _| p.checked_sub(1), window, cx)))
            .on_action(cx.listener(|this, _: &PaneRight, window, cx| this.switch_pane(|p, n| Some((p + 1).min(n - 1)), window, cx)))
            .on_action(cx.listener(|this, _: &PaneNext, window, cx| this.switch_pane(|p, n| (p + 1 < n).then_some(p + 1), window, cx)))
            .on_action(cx.listener(|this, _: &SearchWordForward, _, cx| this.search_word(false, cx)))
            .on_action(cx.listener(|this, _: &SearchWordBackward, _, cx| this.search_word(true, cx)))
            .on_action(cx.listener(|this, _: &FindForward, window, cx| this.open_find_bar(false, window, cx)))
            .on_action(cx.listener(|this, _: &FindBackward, window, cx| this.open_find_bar(true, window, cx)))
            .on_action(cx.listener(|this, _: &FindNext, window, cx| this.find_next(false, window, cx)))
            .on_action(cx.listener(|this, _: &FindPrev, window, cx| this.find_next(true, window, cx)))
            .on_action(cx.listener(|this, _: &CloseFindBar, window, cx| this.close_find_bar(false, window, cx)))
            .on_action(cx.listener(|this, _: &GotoDefinition, window, cx| this.goto_definition(false, window, cx)))
            .on_action(cx.listener(|this, _: &GotoDefinitionInTab, window, cx| this.goto_definition(true, window, cx)))
            .on_action(cx.listener(|this, _: &PeekDefinition, window, cx| {
                this.peek_pending = true;
                this.goto_definition(false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &JumpBack, _, cx| this.jump_back(false, cx)))
            .on_action(cx.listener(|this, _: &AddAnnotation, window, cx| this.annotate(Kind::Note, window, cx)))
            .on_action(cx.listener(|this, _: &NextAnnotation, _, cx| this.step_note(false, cx)))
            .on_action(cx.listener(|this, _: &NextUnread, window, cx| this.step_unread(false, window, cx)))
            .on_action(cx.listener(|this, _: &PrevUnread, window, cx| this.step_unread(true, window, cx)))
            .on_action(cx.listener(|this, _: &NextFlagged, window, cx| this.step_flagged(false, window, cx)))
            .on_action(cx.listener(|this, _: &PrevFlagged, window, cx| this.step_flagged(true, window, cx)))
            .on_action(cx.listener(|this, _: &ConfirmUnit, window, cx| this.confirm_unit(window, cx)))
            .on_action(cx.listener(|this, _: &FlagUnclear, window, cx| this.flag_line(false, window, cx)))
            .on_action(cx.listener(|this, _: &FlagConcern, window, cx| this.flag_line(true, window, cx)))
            .on_action(cx.listener(|this, _: &NextProblem, window, cx| this.step_problem(false, window, cx)))
            .on_action(cx.listener(|this, _: &PrevProblem, window, cx| this.step_problem(true, window, cx)))
            .on_action(cx.listener(|this, _: &LineItems, window, cx| this.line_items(window, cx)))
            .on_action(cx.listener(|this, _: &LineAnnotations, window, cx| this.line_annotations(window, cx)))
            .on_action(cx.listener(|this, _: &PrevAnnotation, _, cx| this.step_note(true, cx)))
            .on_action(cx.listener(|this, _: &JumpForward, _, cx| this.jump_back(true, cx)))
            .when(!super::review::focus_mode(cx), |el| el.child(self.render_toolbar(cx)))
            .child(self.render_headers(cx))
            .child(body)
            .children(self.render_hover(cx))
            .children(self.render_context_menu())
            .children(self.render_note_panel(cx))
            .children(find_bar)
    }
}

/// An annotation as drawn: lines (0-based, inclusive), kind color and the inline gist.
#[derive(Clone)]
struct NoteMark {
    line: u32,
    end: u32,
    color: Hsla,
    gist: String,
    /// The first note starting on its line (only that one shows its gist).
    first: bool,
}

/// Names the change touched (1 added, 2 changed, 3 removed) and their underline colors.
type IdentMarks = (Arc<std::collections::HashMap<String, u8>>, [Hsla; 3]);

/// Everything the painter needs, captured at render time.
struct PaintState {
    buffer: Option<Arc<super::buffer::BufferInfo>>,
    wrap: Option<Arc<Wrap>>,
    /// Wrapping is on (repaint once the text width is known).
    wrap_wanted: bool,
    /// Vim cursor: row, pane, char column.
    cursor: Option<(u32, usize, u32)>,
    /// The match under the cursor (pane, line, byte), drawn stronger.
    cursor_match: Option<(usize, u32, usize)>,
    matches: Option<Arc<Vec<Match>>>,
    focused: bool,
    unified: bool,
    partners: Arc<Vec<Option<u32>>>,
    /// Bookmarked lines per pane.
    marks: Vec<Vec<u32>>,
    /// Review mode: per pane and line, 0 unchanged, 1 unread, 2 partly read, 3 read.
    review_marks: Option<Arc<Vec<Vec<u8>>>>,
    /// Review › Dim Read Lines: veil over read changed lines.
    dim_read: Option<Hsla>,
    items: Arc<Vec<Vec<fastdiff_review::Item>>>,
    /// Names the change added (1), changed (2) or removed (3), with their underline colors.
    ident_marks: Option<IdentMarks>,
    notes: Arc<Vec<Vec<NoteMark>>>,
    gutter: Rc<Vec<GutterItem>>,
    /// The empty lane cell under the mouse (pane, line): a faint "+".
    lane_plus: Option<(usize, u32)>,
    /// Display row of each line, per pane (overview ticks).
    row_index: Rc<Vec<Vec<u32>>>,
    lane: bool,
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
    /// A char-wise selection (in the pane of `selection`); its rows get no row highlight.
    char_sel: Option<CharSpan>,
    /// The cursor may stand after a line's last char (without vim).
    caret_past_end: bool,
    colors: DiffColors,
    font: Font,
    font_size: Pixels,
    metrics: Rc<Cell<Metrics>>,
    panes: usize,
    highlighters: Rc<Vec<Option<SyntaxHighlighter>>>,
    highlight_theme: Arc<HighlightTheme>,
}

/// Where text goes in a pane: row height, character width, visible width and the column
/// window (`wrap_cols`: wrapping, the window moves per visual line).
struct TextGeom {
    row_h: f32,
    char_w: f32,
    text_w: f32,
    col_start: usize,
    cols: usize,
    x_shift: f32,
    wrap_cols: Option<usize>,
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
    let highlights = col_ranges(line, ranges, col_start, cols, tab_width);
    DisplayLine { text, highlights, runs }
}

/// Map sorted byte ranges of `line` to display columns relative to `col_start`, clipped to
/// `[col_start, col_start + cols)`.
fn col_ranges(line: &str, ranges: &[Range<usize>], col_start: usize, cols: usize, tab_width: usize) -> Vec<Range<usize>> {
    let mut highlights = Vec::with_capacity(ranges.len());
    if ranges.is_empty() {
        return highlights;
    }
    let col_end = col_start + cols;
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
    highlights
}

impl PaintState {
    /// Visual line row `r` starts at.
    fn vtop(&self, r: usize) -> f32 {
        match &self.wrap {
            Some(w) => w.offsets[r.min(w.offsets.len() - 1)] as f32,
            None => r as f32,
        }
    }

    fn vtotal(&self) -> f32 {
        match &self.wrap {
            Some(w) => *w.offsets.last().unwrap_or(&0) as f32,
            None => self.align.rows.len() as f32,
        }
    }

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
        let lane_w = if self.lane { (2.0 * char_w + 10.0).round() } else { 0.0 };
        let gutter_w = lane_w + if unified { 2.0 * num_w + 2.0 * char_w } else { num_w + char_w };
        let metrics = Metrics { bounds, row_h, pane_w, panes, char_w, gutter_w, lane_w };
        // The wrap width follows the pane width: lay out again when it changed.
        if self.wrap_wanted && self.wrap.as_ref().is_none_or(|w| w.cols != metrics.text_cols()) && metrics.text_cols() > 0 {
            window.request_animation_frame();
        }
        self.metrics.set(metrics);

        let rows = &self.align.rows;
        let top = f32::from(bounds.origin.y);
        let bottom = top + f32::from(bounds.size.height);
        let text_w = (pane_w - gutter_w).max(0.0);
        let wrap_cols = self.wrap.as_ref().map(|w| w.cols);
        let (col_start, cols, x_shift) = match wrap_cols {
            Some(wc) => (0, wc, 0.0),
            None => {
                let col_start = (self.scroll_x / char_w).floor() as usize;
                (col_start, (text_w / char_w).ceil() as usize + 2, -(self.scroll_x - col_start as f32 * char_w))
            }
        };
        let first = match &self.wrap {
            Some(w) => w.offsets.partition_point(|&o| o as f32 <= self.scroll_y).saturating_sub(1),
            None => self.scroll_y.floor().max(0.0) as usize,
        };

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
        let text = TextGeom { row_h, char_w, text_w, col_start, cols, x_shift, wrap_cols };

        let mut ri = first;
        while ri < rows.len() {
            let row = rows[ri];
            let y = top + (self.vtop(ri) - self.scroll_y) * row_h;
            if y >= bottom {
                break;
            }
            let h = (self.vtop(ri + 1) - self.vtop(ri)) * row_h;
            let row_bounds = |x: f32, w: f32| Bounds::new(point(px(x), px(y)), size(px(w), px(h)));
            let cursor_here = self.cursor.filter(|c| c.0 as usize == ri);

            if let RowKind::Fold(n) = row.kind {
                let b = row_bounds(f32::from(bounds.origin.x), width - OVERVIEW_W);
                window.paint_quad(fill(b, c.fold_bg));
                if cursor_here.is_some() || self.char_sel.is_some_and(|sp| sp.on_row(ri as u32).is_some()) {
                    window.paint_quad(fill(b, c.selection));
                }
                let label = format!("⋯  {n} unchanged lines  ⋯");
                let shaped = text_system.shape_line(label.clone().into(), self.font_size, &[run(label.len(), c.muted_fg)], None);
                let lx = f32::from(bounds.origin.x) + (width - OVERVIEW_W) / 2.0 - f32::from(shaped.width) / 2.0;
                let _ = shaped.paint(point(px(lx), px(y)), px(row_h), TextAlign::Left, None, window, cx);
                // Folds don't swallow icons: the top item of the hidden lines shows on the fold.
                if lane_w > 0.0 {
                    for (pane, start) in row.lines.iter().enumerate().take(model.files.len()) {
                        let Some(start) = *start else { continue };
                        let hidden = gutter::in_lines(&self.gutter, pane, start..start + n);
                        let lx = metrics.pane_x(if unified { 0 } else { pane });
                        if let Some(top) = hidden.first() {
                            self.paint_icon(top, hidden.len() > 1, lx, lane_w, y, row_h, window, cx);
                            break;
                        }
                    }
                }
                ri += 1;
                continue;
            }

            if unified {
                // One column: old and new line numbers, a +/− sign, then the text of the side
                // the row shows (removed lines from the left file, everything else from the right).
                let side = if row.kind == RowKind::Delete || row.lines[1].is_none() { 0 } else { 1 };
                let Some(line) = row.lines[side] else {
                    ri += 1;
                    continue;
                };
                let x0 = metrics.pane_x(0);
                if self.paint_buffer_row(side, line, x0, pane_w, lane_w, gutter_w, y, h, row_h, window, cx) {
                    ri += 1;
                    continue;
                }
                if let Some(bg) = c.cell_bg(row.kind, true, side, 2) {
                    window.paint_quad(fill(row_bounds(x0, pane_w), bg));
                }
                if self.char_sel.is_none() && self.selection.is_some_and(|sel| sel.rows().contains(&(ri as u32))) {
                    window.paint_quad(fill(row_bounds(x0, pane_w), c.selection));
                }
                if lane_w == 0.0 && row.lines.iter().enumerate().any(|(p, l)| l.is_some_and(|l| marked(p, l))) {
                    window.paint_quad(fill(row_bounds(x0, 3.0), c.accent));
                }
                if lane_w > 0.0 {
                    self.paint_lane(&row.lines, x0, lane_w, y, h, row_h, window, cx);
                }
                self.paint_notes(&model, side, line, x0, pane_w, gutter_w, y, h, &text, window, cx);
                if let Some(l) = row.lines[0] {
                    paint_num(window, cx, self.real_num(0, l), x0 + lane_w + num_w - char_w, y, c.muted_fg);
                }
                if let Some(l) = row.lines[1] {
                    paint_num(window, cx, self.real_num(1, l), x0 + lane_w + 2.0 * num_w - char_w, y, c.muted_fg);
                }
                self.paint_state_lane(side, line, x0 + gutter_w, y, h, char_w, window);
                let sign = match row.kind {
                    RowKind::Delete => Some(("−", c.del_strong)),
                    RowKind::Insert => Some(("+", c.add_strong)),
                    _ => None,
                };
                if let Some((sign, color)) = sign {
                    let shaped = text_system.shape_line(sign.into(), self.font_size, &[run(sign.len(), color.opacity(1.0))], None);
                    let _ = shaped.paint(point(px(x0 + lane_w + 2.0 * num_w), px(y)), px(row_h), TextAlign::Left, None, window, cx);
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
                let cursor_col = cursor_here.map(|c| c.2);
                let selected = self.char_sel.and_then(|sp| sp.on_row(ri as u32));
                self.paint_text(&model, side, line, &ranges, x0 + gutter_w, y, &text, cursor_col, selected, c.strong_for(row.kind, side, 2), window, cx);
                self.paint_dim(side, line, x0 + gutter_w, pane_w - gutter_w, y, h, window);
                ri += 1;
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
                    && self.char_sel.is_none() && sel.pane == pane && sel.rows().contains(&(ri as u32)) {
                        window.paint_quad(fill(row_bounds(px0, pane_w), c.selection));
                    }
                let cursor_col = cursor_here.filter(|c| c.1 == pane).map(|c| c.2);
                let Some(line) = line else {
                    if cursor_col.is_some() {
                        self.paint_cursor(px0 + gutter_w, y, &text, 0, window);
                    }
                    continue;
                };
                if self.paint_buffer_row(pane, line, px0, pane_w, lane_w, gutter_w, y, h, row_h, window, cx) {
                    continue;
                }
                let is_marked = marked(pane, line);
                if is_marked && lane_w == 0.0 {
                    window.paint_quad(fill(row_bounds(px0, 3.0), c.accent));
                }
                if lane_w > 0.0 {
                    let mut only = [None; 3];
                    only[pane] = Some(line);
                    self.paint_lane(&only[..row.lines.len()], px0, lane_w, y, h, row_h, window, cx);
                }
                self.paint_notes(&model, pane, line, px0, pane_w, gutter_w, y, h, &text, window, cx);
                paint_num(window, cx, self.real_num(pane, line), px0 + lane_w + num_w - char_w, y, if is_marked { c.accent } else { c.muted_fg });
                self.paint_state_lane(pane, line, px0 + gutter_w, y, h, char_w, window);
                let ranges: &[Range<usize>] = inline.as_ref().map(|r| r[pane].as_slice()).unwrap_or(&[]);
                let selected = self.char_sel.filter(|_| self.selection.is_some_and(|s| s.pane == pane)).and_then(|sp| sp.on_row(ri as u32));
                self.paint_text(&model, pane, line, ranges, px0 + gutter_w, y, &text, cursor_col, selected, c.strong_for(row.kind, pane, panes), window, cx);
                self.paint_dim(pane, line, px0 + gutter_w, pane_w - gutter_w, y, h, window);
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
            ri += 1;
        }

        // Current change outline.
        if let Some(span) = self.current {
            let y0 = top + (self.vtop(span.start as usize) - self.scroll_y) * row_h;
            let y1 = top + (self.vtop(span.end as usize) - self.scroll_y) * row_h;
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

        self.paint_sticky(&model, &metrics, first, gutter_w, lane_w, top, row_h, window, cx);
        self.paint_overview(bounds, row_h, window);
    }

    /// Sticky header: inside a long function, its first line stays at the top of the pane.
    #[allow(clippy::too_many_arguments)]
    fn paint_sticky(
        &self,
        model: &DiffModel,
        metrics: &Metrics,
        first: usize,
        gutter_w: f32,
        lane_w: f32,
        top: f32,
        row_h: f32,
        window: &mut Window,
        cx: &mut App,
    ) {
        if self.items.is_empty() || first == 0 {
            return;
        }
        // The band ends where a row ends, so no half row shows below it.
        let mut last = first;
        while last + 1 < self.align.rows.len() && (self.vtop(last + 1) - self.scroll_y) * row_h < row_h - 0.5 {
            last += 1;
        }
        let band = ((self.vtop(last + 1) - self.scroll_y) * row_h).max(row_h);
        let c = &self.colors;
        let panes: Vec<usize> = if self.unified { vec![1] } else { (0..self.panes.min(self.items.len())).collect() };
        for p in panes {
            // The first line of this pane on screen.
            let Some(line) = self.align.rows[(last + 1).min(self.align.rows.len())..].iter().take(200).find_map(|r| r.lines.get(p).copied().flatten()) else { continue };
            let Some(item) = self.items.get(p).into_iter().flatten().filter(|it| it.lines.start < line && line < it.lines.end && it.lines.end - it.lines.start > 3).min_by_key(|it| it.lines.end - it.lines.start) else {
                continue;
            };
            let Some(file) = model.files.get(p) else { continue };
            let text = file.line(item.lines.start).trim_end().replace('\t', "    ");
            let x0 = metrics.pane_x(if self.unified { 0 } else { p });
            let w = metrics.pane_w;
            // Opaque first (the window may be translucent), so the line below doesn't show through.
            window.paint_quad(fill(Bounds::new(point(px(x0), px(top)), size(px(w), px(band))), cx.theme().background.opacity(1.0)));
            window.paint_quad(fill(Bounds::new(point(px(x0), px(top)), size(px(w), px(band))), c.fold_bg));
            window.paint_quad(fill(Bounds::new(point(px(x0), px(top + band - 1.0)), size(px(w), px(1.0))), c.border));
            let ty = top + (band - row_h) / 2.0;
            let num = (item.lines.start + 1).to_string();
            let run = |s: &str, color: Hsla| TextRun { len: s.len(), font: self.font.clone(), color, background_color: None, underline: None, strikethrough: None };
            let shaped = window.text_system().shape_line(num.clone().into(), self.font_size, &[run(&num, c.muted_fg)], None);
            let nx = x0 + gutter_w - metrics.char_w * 1.5 - f32::from(shaped.width);
            let _ = shaped.paint(point(px(nx.max(x0 + lane_w)), px(ty)), px(row_h), TextAlign::Left, None, window, cx);
            let clip = Bounds::new(point(px(x0 + gutter_w), px(top)), size(px((w - gutter_w).max(0.0)), px(band)));
            let shaped = window.text_system().shape_line(text.clone().into(), self.font_size, &[run(&text, c.fg)], None);
            window.with_content_mask(Some(gpui::ContentMask { bounds: clip }), |window| {
                let _ = shaped.paint(point(px(x0 + gutter_w), px(ty)), px(row_h), TextAlign::Left, None, window, cx);
            });
        }
    }

    /// Dim Read Lines: a veil over a changed line that is read.
    #[allow(clippy::too_many_arguments)]
    fn paint_dim(&self, pane: usize, line: u32, x: f32, w: f32, y: f32, h: f32, window: &mut Window) {
        let Some(veil) = self.dim_read else { return };
        if self.review_marks.as_ref().and_then(|m| m.get(pane)?.get(line as usize).copied()) == Some(3) {
            window.paint_quad(fill(Bounds::new(point(px(x), px(y)), size(px(w), px(h))), veil));
        }
    }

    /// The line number to show: in a buffer the file's own line.
    fn real_num(&self, pane: usize, line: u32) -> u32 {
        let Some(b) = &self.buffer else { return line };
        match b.built.origin.get(pane).and_then(|o| o.get(line as usize)) {
            Some(fastdiff_review::buffer::Origin::Line { line, .. }) => *line,
            _ => line,
        }
    }

    /// Buffers: header, note and gap rows are painted here (true), file lines are not.
    #[allow(clippy::too_many_arguments)]
    fn paint_buffer_row(
        &self,
        pane: usize,
        line: u32,
        x0: f32,
        pane_w: f32,
        lane_w: f32,
        gutter_w: f32,
        y: f32,
        h: f32,
        row_h: f32,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        use fastdiff_review::buffer::{Origin, Role};
        let Some(b) = &self.buffer else { return false };
        let Some(o) = b.built.origin.get(pane).and_then(|o| o.get(line as usize)).copied() else { return false };
        let c = &self.colors;
        let model = self.model.as_ref();
        let text: String = model.map(|m| m.files[pane].line(line).trim_end().to_string()).unwrap_or_default();
        let paint = |window: &mut Window, cx: &mut App, s: &str, x: f32, color: Hsla| {
            let run = TextRun { len: s.len(), font: self.font.clone(), color, background_color: None, underline: None, strikethrough: None };
            let shaped = window.text_system().shape_line(s.to_string().into(), self.font_size, &[run], None);
            let clip = Bounds::new(point(px(x0), px(y)), size(px(pane_w), px(h)));
            window.with_content_mask(Some(gpui::ContentMask { bounds: clip }), |window| {
                let _ = shaped.paint(point(px(x), px(y)), px(row_h), TextAlign::Left, None, window, cx);
            });
        };
        match o {
            Origin::Line { .. } => return false,
            Origin::Gap => {}
            Origin::Header(n) => {
                let role = b.built.excerpts.get(n as usize).map(|e| e.role);
                let bg = match role {
                    Some(Role::Outside) => c.conflict.opacity(0.35),
                    _ => c.fold_bg,
                };
                window.paint_quad(fill(Bounds::new(point(px(x0), px(y)), size(px(pane_w), px(h))), bg));
                window.paint_quad(fill(Bounds::new(point(px(x0), px(y + h - 1.0)), size(px(pane_w), px(1.0))), c.border));
                let s = text.trim_start_matches("── ");
                paint(window, cx, s, x0 + lane_w + 6.0, if role == Some(Role::Changed) { c.fg } else { c.muted_fg });
            }
            Origin::Note(_) => {
                window.paint_quad(fill(Bounds::new(point(px(x0), px(y)), size(px(pane_w), px(h))), c.fold_bg.opacity(0.5)));
                paint(window, cx, text.trim_start(), x0 + gutter_w, c.muted_fg);
            }
        }
        true
    }

    /// Review mode: the 3 px state lane just left of the text, accent while a changed line is
    /// unread, fading to muted once it is read.
    #[allow(clippy::too_many_arguments)]
    fn paint_state_lane(&self, pane: usize, line: u32, text_x: f32, y: f32, h: f32, char_w: f32, window: &mut Window) {
        let Some(m) = self.review_marks.as_ref().and_then(|m| m.get(pane)?.get(line as usize).copied()) else { return };
        let c = &self.colors;
        let color = match m {
            1 => c.accent,
            2 => c.accent.opacity(0.5),
            3 => c.muted_fg.opacity(0.35),
            _ => return,
        };
        let x = text_x - (char_w * 0.5).max(4.0) - 1.5;
        window.paint_quad(fill(Bounds::new(point(px(x), px(y)), size(px(3.0), px(h))), color));
    }

    /// Annotations on `line` of `pane`: a bar at the gutter's edge on every annotated line, and
    /// the note's gist after the end of its first line, faint, where there is room.
    #[allow(clippy::too_many_arguments)]
    fn paint_notes(
        &self,
        model: &DiffModel,
        pane: usize,
        line: u32,
        x0: f32,
        pane_w: f32,
        gutter_w: f32,
        y: f32,
        h: f32,
        g: &TextGeom,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(notes) = self.notes.get(pane) else { return };
        let mut on_line = notes.iter().filter(|n| n.line <= line && line <= n.end).peekable();
        let Some(n) = on_line.peek().copied() else { return };
        if !self.lane {
            let bar = Bounds::new(point(px(x0 + gutter_w - g.char_w * 0.55), px(y)), size(px(2.5), px(h)));
            window.paint_quad(fill(bar, n.color));
        }
        // The gist goes after the first line of the note that has room for it.
        let file = &model.files[pane];
        let room_at = |l: u32| -> (isize, f32, f32) {
            let text = file.line(l);
            let cols = char_to_col(text, text.chars().count(), self.tab_width);
            let (seg_cols, dy) = match g.wrap_cols {
                Some(wc) if wc > 0 => (cols % wc, h - g.row_h),
                _ => (cols.saturating_sub(g.col_start), 0.0),
            };
            let x = x0 + gutter_w + g.x_shift + (seg_cols as f32 + 3.0) * g.char_w;
            (((x0 + pane_w - x) / g.char_w).floor() as isize - 1, x, dy)
        };
        const MIN_ROOM: isize = 16;
        let Some((n, (room, x, dy))) = notes
            .iter()
            .filter(|n| n.first && n.line <= line && line <= n.end)
            .find_map(|n| {
                let here = room_at(line);
                let earlier = (n.line..line).any(|l| room_at(l).0 >= MIN_ROOM);
                (here.0 >= MIN_ROOM && !earlier).then_some((n, here))
            })
        else {
            return;
        };
        let seg_y = y + dy;
        let count = notes.iter().filter(|m| m.line == n.line).count();
        let mut label = if count > 1 { format!("◆ {}  (+{})", n.gist, count - 1) } else { format!("◆ {}", n.gist) };
        if label.chars().count() as isize > room {
            label = label.chars().take(room as usize - 1).collect::<String>() + "…";
        }
        let run = TextRun {
            len: label.len(),
            font: self.font.clone(),
            color: n.color.opacity(0.75),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let shaped = window.text_system().shape_line(label.into(), self.font_size * 0.92, &[run], None);
        let _ = shaped.paint(point(px(x), px(seg_y)), px(g.row_h), TextAlign::Left, None, window, cx);
    }

    /// The icon lane of one row: `lines` per file pane (None where the row has no line there).
    /// The top item's icon, a dot when there are more, and a bar along items spanning lines.
    #[allow(clippy::too_many_arguments)]
    fn paint_lane(&self, lines: &[Option<u32>], x0: f32, lane_w: f32, y: f32, h: f32, row_h: f32, window: &mut Window, cx: &mut App) {
        let mut top: Option<&GutterItem> = None;
        let mut count = 0;
        let mut span: Option<Hsla> = None;
        for (pane, line) in lines.iter().enumerate() {
            let Some(line) = *line else { continue };
            for it in gutter::on_line(&self.gutter, pane, line) {
                count += 1;
                if top.is_none_or(|t| it.priority > t.priority) {
                    top = Some(it);
                }
            }
            if span.is_none() {
                span = self.gutter.iter().find(|i| i.pane == pane && i.line <= line && line <= i.end && i.end > i.line).map(|i| i.color);
            }
        }
        if let Some(color) = span {
            window.paint_quad(fill(Bounds::new(point(px(x0 + lane_w - 4.0), px(y)), size(px(2.0), px(h))), color.opacity(0.7)));
        }
        if let Some(top) = top {
            self.paint_icon(top, count > 1, x0, lane_w, y, row_h, window, cx);
        } else if let Some((pane, line)) = self.lane_plus
            && lines.get(pane).copied().flatten() == Some(line)
        {
            let s = (row_h * 0.7).min(lane_w - 6.0).max(4.0).round();
            let b = Bounds::new(point(px((x0 + (lane_w - 4.0 - s) / 2.0).round()), px((y + (row_h - s) / 2.0).round())), size(px(s), px(s)));
            let _ = window.paint_svg(b, "icons/plus.svg".into(), None, TransformationMatrix::unit(), self.colors.muted_fg.opacity(0.6), cx);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_icon(&self, item: &GutterItem, more: bool, x0: f32, lane_w: f32, y: f32, row_h: f32, window: &mut Window, cx: &mut App) {
        let s = (row_h * 0.8).min(lane_w - 6.0).max(4.0).round();
        let ix = (x0 + (lane_w - 4.0 - s) / 2.0).round();
        let iy = (y + (row_h - s) / 2.0).round();
        let b = Bounds::new(point(px(ix), px(iy)), size(px(s), px(s)));
        let _ = window.paint_svg(b, item.kind.icon(), None, TransformationMatrix::unit(), item.color, cx);
        if more {
            let d = (s * 0.32).max(3.0);
            let dot = Bounds::new(point(px(ix + s - d * 0.6), px(iy - d * 0.3)), size(px(d), px(d)));
            window.paint_quad(fill(dot, self.colors.fg).corner_radii(px(d / 2.0)));
        }
    }

    /// The vim cursor: a block at display column `dcol` of a row starting at `y`.
    fn paint_cursor(&self, tx: f32, y: f32, g: &TextGeom, dcol: usize, window: &mut Window) {
        let (seg, col) = match g.wrap_cols {
            Some(wc) => (dcol / wc, dcol % wc),
            None if dcol < g.col_start => return,
            None => (0, dcol - g.col_start),
        };
        let x = tx + g.x_shift + col as f32 * g.char_w;
        if x > tx + g.text_w {
            return;
        }
        let y = y + seg as f32 * g.row_h;
        let color = if self.focused { self.colors.accent.opacity(0.55) } else { self.colors.accent.opacity(0.25) };
        window.paint_quad(fill(Bounds::new(point(px(x), px(y)), size(px(g.char_w.max(2.0)), px(g.row_h))), color));
    }

    /// Paint one line of `pane` with syntax colors, intra-line and search highlights, the
    /// selected chars (`selected`: start, end and whether the line break is selected too, see
    /// [`CharSpan::on_row`]) and the cursor, clipped to the text column; wrapped over several
    /// visual lines when wrapping.
    #[allow(clippy::too_many_arguments)]
    fn paint_text(
        &self,
        model: &DiffModel,
        pane: usize,
        line: u32,
        ranges: &[Range<usize>],
        tx: f32,
        y: f32,
        g: &TextGeom,
        cursor_col: Option<u32>,
        selected: Option<(usize, usize, bool)>,
        strong: Hsla,
        window: &mut Window,
        cx: &mut App,
    ) {
        let file = &model.files[pane];
        let text = file.line(line);
        let colors = match (self.syntax, self.highlighters.get(pane)) {
            (true, Some(Some(h))) => syntax::line_colors(h, file.line_range(line), &self.highlight_theme),
            _ => Vec::new(),
        };
        let found: &[Match] = self.matches.as_deref().map(|m| search::on_line(m, pane, line)).unwrap_or(&[]);
        let segments = match g.wrap_cols {
            Some(wc) => (line_width(text, self.tab_width) as usize).div_ceil(wc).max(1),
            None => 1,
        };
        let text_system = window.text_system().clone();
        let found_color = self.colors.conflict_strong.opacity(0.45);
        let current_color = self.colors.accent.opacity(0.45);
        for seg in 0..segments {
            let (col_start, cols) = match g.wrap_cols {
                Some(wc) => (seg * wc, wc),
                None => (g.col_start, g.cols),
            };
            let sy = y + seg as f32 * g.row_h;
            let dl = display_line(text, col_start, cols, ranges, &colors, self.colors.fg, self.tab_width);
            let clip = Bounds::new(point(px(tx), px(sy)), size(px(g.text_w), px(g.row_h)));
            window.with_content_mask(Some(gpui::ContentMask { bounds: clip }), |window| {
                let quad = |window: &mut Window, r: &Range<usize>, color: Hsla| {
                    let hx = tx + g.x_shift + r.start as f32 * g.char_w;
                    let hw = (r.end - r.start) as f32 * g.char_w;
                    window.paint_quad(fill(Bounds::new(point(px(hx), px(sy)), size(px(hw), px(g.row_h))), color));
                };
                for h in &dl.highlights {
                    quad(window, h, strong);
                }
                if let Some((s, e, eol)) = selected {
                    let n = text.chars().count();
                    let ds = char_to_col(text, s.min(n), self.tab_width);
                    let de = char_to_col(text, e.min(n), self.tab_width) + usize::from(eol);
                    let (a, b) = (ds.max(col_start), de.min(col_start + cols));
                    if a < b {
                        quad(window, &((a - col_start)..(b - col_start)), self.colors.selection);
                    }
                }
                if let Some((marks, colors)) = &self.ident_marks {
                    let b = text.as_bytes();
                    let mut i = 0;
                    while i < b.len() {
                        if b[i] == b'"' {
                            // A name inside a string is text, not the code the change defined.
                            i += 1;
                            while i < b.len() && b[i] != b'"' {
                                i += if b[i] == b'\\' { 2 } else { 1 };
                            }
                            i += 1;
                        } else if b[i].is_ascii_alphabetic() || b[i] == b'_' {
                            let s = i;
                            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                                i += 1;
                            }
                            if let Some(&k) = marks.get(&text[s..i]) {
                                let color = colors[(k as usize).clamp(1, 3) - 1];
                                for r in col_ranges(text, std::slice::from_ref(&(s..i)), col_start, cols, self.tab_width) {
                                    let hx = tx + g.x_shift + r.start as f32 * g.char_w;
                                    let hw = (r.end - r.start) as f32 * g.char_w;
                                    window.paint_quad(fill(Bounds::new(point(px(hx), px(sy + g.row_h - 2.0)), size(px(hw), px(1.5))), color.opacity(0.8)));
                                }
                            }
                        } else if b[i].is_ascii_digit() {
                            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                                i += 1;
                            }
                        } else {
                            i += 1;
                        }
                    }
                }
                for m in found {
                    let current = self.cursor_match == Some((pane, line, m.range.start));
                    for r in col_ranges(text, std::slice::from_ref(&m.range), col_start, cols, self.tab_width) {
                        quad(window, &r, if current { current_color } else { found_color });
                    }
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
                    let _ = shaped.paint(point(px(tx + g.x_shift), px(sy)), px(g.row_h), TextAlign::Left, None, window, cx);
                }
            });
        }
        if let Some(col) = cursor_col {
            let n = text.chars().count();
            let col = (col as usize).min(if self.caret_past_end { n } else { n.saturating_sub(1) });
            self.paint_cursor(tx, y, g, char_to_col(text, col, self.tab_width), window);
        }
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
        let total = self.vtotal().max(1.0);
        let x = f32::from(bounds.origin.x) + f32::from(bounds.size.width) - OVERVIEW_W;
        let top = f32::from(bounds.origin.y);
        let h = f32::from(bounds.size.height);
        window.paint_quad(fill(
            Bounds::new(point(px(x), px(top)), size(px(OVERVIEW_W), px(h))),
            c.overview_bg,
        ));
        let scale = h / total;
        for span in self.spans.iter() {
            let (vs, ve) = (self.vtop(span.start as usize), self.vtop(span.end as usize));
            let y0 = top + vs * scale;
            let hh = ((ve - vs) * scale).max(2.0);
            window.paint_quad(fill(
                Bounds::new(point(px(x + 2.0), px(y0)), size(px(OVERVIEW_W - 4.0), px(hh))),
                c.marker(span.kind),
            ));
        }
        // Gutter items as ticks on the left edge, so the whole file's notes show at a glance.
        let mut last_y = f32::MIN;
        for it in self.gutter.iter() {
            let Some(ri) = self.row_index.get(it.pane).and_then(|r| r.get(it.line as usize)).copied() else { continue };
            let ty = (top + self.vtop(ri as usize) * scale).round();
            if ty == last_y {
                continue;
            }
            last_y = ty;
            window.paint_quad(fill(Bounds::new(point(px(x), px(ty)), size(px(4.0), px(3.0))), it.color));
        }
        let vis = h / row_h;
        let vy = top + self.scroll_y * scale;
        let vh = (vis * scale).max(6.0).min(h);
        window.paint_quad(fill(Bounds::new(point(px(x), px(vy)), size(px(OVERVIEW_W), px(vh))), c.viewport));
    }
}

#[cfg(test)]
mod ui_tests {
    use super::*;
    use crate::test_util::TestDir;
    use gpui::{Modifiers, TestAppContext};

    const LEFT: &str = "alpha beta\nfoo bar\nbaz foo\n";
    const RIGHT: &str = "alpha beta\nfoo BAR\nbaz foo\nqux foo\n";

    /// The view, its window and the dir of its files (removed when dropped).
    type Setup<'a> = (Entity<FileDiffView>, &'a mut gpui::VisualTestContext, TestDir);

    fn setup(cx: &mut TestAppContext) -> Setup<'_> {
        setup_with(cx, true)
    }

    fn setup_with(cx: &mut TestAppContext, vim: bool) -> Setup<'_> {
        setup_files(cx, vim, LEFT, RIGHT)
    }

    /// A view of two files with these texts.
    fn setup_files<'a>(cx: &'a mut TestAppContext, vim: bool, left: &str, right: &str) -> Setup<'a> {
        setup_in(cx, vim, left, right, false)
    }

    /// As `setup_files`; with `root` the view sits in a Root, as in the app, for dialogs.
    fn setup_in<'a>(cx: &'a mut TestAppContext, vim: bool, left: &str, right: &str, root: bool) -> Setup<'a> {
        let dir = TestDir::new("fastdiff-ui-test-");
        let (a, b) = (dir.join("left.txt"), dir.join("right.txt"));
        std::fs::write(&a, left).unwrap();
        std::fs::write(&b, right).unwrap();
        crate::ui::test_app(cx, move |s| {
            s.vim_mode = vim;
            s.fold_unchanged = false;
        });
        let new = move |cx: &mut Context<FileDiffView>| FileDiffView::new(vec![FileSpec::Path(a), FileSpec::Path(b)], Vec::new(), DiffOptions::default(), cx);
        let (view, cx) = if root {
            let slot = Rc::new(std::cell::RefCell::new(None));
            let s2 = slot.clone();
            let (_, cx) = cx.add_window_view(move |window, cx| {
                let view = cx.new(new);
                *s2.borrow_mut() = Some(view.clone());
                gpui_component::Root::new(view, window, cx)
            });
            let view: Entity<FileDiffView> = slot.borrow_mut().take().unwrap();
            (view, cx)
        } else {
            cx.add_window_view(|_, cx| new(cx))
        };
        cx.run_until_parked();
        cx.update(|window, cx| {
            let focus = view.read(cx).focus.clone();
            window.focus(&focus, cx);
        });
        cx.run_until_parked();
        (view, cx, dir)
    }

    fn cursor(view: &Entity<FileDiffView>, cx: &mut gpui::VisualTestContext) -> (usize, u32, u32) {
        cx.run_until_parked();
        cx.update(|_, cx| {
            let s = view.read(cx).selection.expect("cursor");
            (s.pane, s.head, s.col)
        })
    }

    #[gpui::test]
    fn vim_motions_and_search(cx: &mut TestAppContext) {
        let (view, cx, _dir) = setup(cx);
        assert!(cx.update(|_, cx| view.read(cx).vim));
        assert_eq!(cursor(&view, cx), (1, 1, 0), "loading jumps to the first change");
        cx.simulate_keystrokes("j w");
        assert_eq!(cursor(&view, cx), (1, 2, 4), "row 2, on 'foo'");
        cx.simulate_keystrokes("*");
        assert_eq!(cursor(&view, cx), (1, 3, 4), "* finds the next 'foo' in the same pane");
        cx.simulate_keystrokes("n");
        assert_eq!(cursor(&view, cx), (1, 1, 0), "n wraps around");
        cx.simulate_keystrokes("shift-n");
        assert_eq!(cursor(&view, cx), (1, 3, 4), "N goes back");
        cx.simulate_keystrokes("#");
        assert_eq!(cursor(&view, cx), (1, 2, 4), "# searches backwards");
        cx.simulate_keystrokes("n");
        assert_eq!(cursor(&view, cx), (1, 1, 0), "n follows the direction of #");
        cx.simulate_keystrokes("$");
        assert_eq!(cursor(&view, cx), (1, 1, 6));
        cx.simulate_keystrokes("0 e");
        assert_eq!(cursor(&view, cx), (1, 1, 2));
        cx.simulate_keystrokes("b ctrl-w h");
        assert_eq!(cursor(&view, cx), (0, 1, 0));
        cx.simulate_keystrokes("shift-g");
        assert_eq!(cursor(&view, cx).1, 3);
        cx.simulate_keystrokes("g g");
        assert_eq!(cursor(&view, cx).1, 0);
    }

    #[gpui::test]
    fn goto_definition_in_file(cx: &mut TestAppContext) {
        let dir = TestDir::new("fastdiff-gd-test-");
        let src = "fn helper(x: u32) -> u32 {\n    x + 1\n}\n\nfn main() {\n    helper(2);\n}\n";
        let (a, b) = (dir.join("a.rs"), dir.join("b.rs"));
        std::fs::write(&a, src).unwrap();
        std::fs::write(&b, src.replace("helper(2)", "helper(3)")).unwrap();
        crate::ui::test_app(cx, |s| {
            s.vim_mode = true;
            s.fold_unchanged = false;
        });
        let (view, cx) = cx.add_window_view(|_, cx| {
            FileDiffView::new(vec![FileSpec::Path(a), FileSpec::Path(b)], Vec::new(), DiffOptions::default(), cx)
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            let focus = view.read(cx).focus.clone();
            window.focus(&focus, cx);
        });
        // The cursor starts on the change: `    helper(3);`, right pane.
        assert_eq!(cursor(&view, cx), (1, 5, 0));
        cx.simulate_keystrokes("w g d");
        assert_eq!(cursor(&view, cx), (1, 0, 3), "gd on a call jumps to the fn");
        cx.simulate_keystrokes("ctrl-o");
        assert_eq!(cursor(&view, cx), (1, 5, 4), "Ctrl+O goes back");
        cx.simulate_keystrokes("ctrl-i");
        assert_eq!(cursor(&view, cx), (1, 0, 3), "Ctrl+I forward again");
        // A parameter, with F12.
        cx.simulate_keystrokes("j w f12");
        assert_eq!(cursor(&view, cx), (1, 0, 10), "x + 1 goes to the parameter");
    }

    #[gpui::test]
    fn cursor_without_vim(cx: &mut TestAppContext) {
        let (view, cx, _dir) = setup_with(cx, false);
        assert!(!cx.update(|_, cx| view.read(cx).vim));
        assert_eq!(cursor(&view, cx), (1, 1, 0), "the cursor starts on the first change");
        cx.simulate_keystrokes("down ctrl-right");
        assert_eq!(cursor(&view, cx), (1, 2, 4));
        cx.simulate_keystrokes("end");
        assert_eq!(cursor(&view, cx), (1, 2, 7), "after the last char, as in an editor");
        // Letters are not vim keys here.
        cx.simulate_keystrokes("j");
        assert_eq!(cursor(&view, cx), (1, 2, 7));
        cx.simulate_keystrokes("shift-up shift-up");
        let sel = cx.update(|_, cx| view.read(cx).selection.unwrap());
        assert_eq!((sel.anchor, sel.head), (2, 0), "Shift+↑ selects up from the cursor (char-wise without vim)");
        cx.simulate_keystrokes("down");
        let sel = cx.update(|_, cx| view.read(cx).selection.unwrap());
        assert_eq!((sel.anchor, sel.head), (1, 1), "a plain move drops the selection");
    }

    /// What the last copy put on the clipboard.
    fn clipboard(cx: &mut gpui::VisualTestContext) -> String {
        cx.update(|_, cx| cx.read_from_clipboard().and_then(|c| c.text()).unwrap_or_default().to_string())
    }

    fn selected(view: &Entity<FileDiffView>, cx: &mut gpui::VisualTestContext) -> Option<String> {
        cx.update(|_, cx| {
            let v = view.read(cx);
            v.has_selection().then(|| v.selection_text()).flatten()
        })
    }

    #[gpui::test]
    fn select_chars_without_vim(cx: &mut TestAppContext) {
        let (view, cx, _dir) = setup_with(cx, false);
        assert_eq!(cursor(&view, cx), (1, 1, 0), "on 'foo BAR'");
        cx.simulate_keystrokes("shift-right shift-right shift-right ctrl-c");
        assert_eq!(clipboard(cx), "foo", "three chars");
        cx.simulate_keystrokes("right");
        assert_eq!(selected(&view, cx), None, "a plain move clears the selection");
        assert_eq!(cursor(&view, cx), (1, 1, 4));

        cx.simulate_keystrokes("home ctrl-shift-right");
        assert_eq!(selected(&view, cx).as_deref(), Some("foo"), "Ctrl+Shift+→ selects a word");
        cx.simulate_keystrokes("ctrl-shift-right");
        assert_eq!(selected(&view, cx).as_deref(), Some("foo BAR"));
        cx.simulate_keystrokes("shift-left");
        assert_eq!(selected(&view, cx).as_deref(), Some("foo BA"));
        cx.simulate_keystrokes("shift-down");
        assert_eq!(selected(&view, cx).as_deref(), Some("foo BAR\nbaz fo"), "↓ keeps the column");
        cx.simulate_keystrokes("shift-end ctrl-c");
        assert_eq!(clipboard(cx), "foo BAR\nbaz foo");
        // Going back past the start turns the selection around.
        cx.simulate_keystrokes("escape");
        assert_eq!(selected(&view, cx), None, "Escape clears it");
        cx.simulate_keystrokes("home shift-left shift-left");
        assert_eq!(selected(&view, cx).as_deref(), Some("R\n"), "← goes on at the previous line's end");

        cx.simulate_keystrokes("ctrl-a ctrl-c");
        assert_eq!(clipboard(cx).trim_end(), "alpha beta\nfoo BAR\nbaz foo\nqux foo", "all of the cursor's pane");

        // Without a selection Ctrl+C copies the cursor line, as before.
        cx.simulate_keystrokes("up ctrl-c");
        assert_eq!(clipboard(cx), "baz foo\n");
    }

    #[gpui::test]
    fn vim_visual_chars_and_text_objects(cx: &mut TestAppContext) {
        let (view, cx, _dir) = setup(cx);
        assert_eq!(cursor(&view, cx), (1, 1, 0), "on 'foo BAR'");
        cx.simulate_keystrokes("w v i w");
        assert_eq!(selected(&view, cx).as_deref(), Some("BAR"));
        cx.simulate_keystrokes("y");
        assert_eq!(clipboard(cx), "BAR", "viw y copies the word");
        assert_eq!(selected(&view, cx), None, "y ends visual mode");
        assert_eq!(cursor(&view, cx), (1, 1, 4), "at the start of what was copied");

        // v takes in the char under the cursor; o goes to the other end.
        cx.simulate_keystrokes("0 v l l");
        assert_eq!(selected(&view, cx).as_deref(), Some("foo"));
        cx.simulate_keystrokes("o h");
        assert_eq!(cursor(&view, cx), (1, 1, 0), "o: the cursor at the start");
        cx.simulate_keystrokes("j");
        assert_eq!(selected(&view, cx).as_deref(), Some("o BAR\nb"), "anchor stays at 'o', head on row 2");
        // V and v switch between line-wise and char-wise.
        cx.simulate_keystrokes("shift-v y");
        assert_eq!(clipboard(cx), "foo BAR\nbaz foo\n", "V copies whole lines, as before");
        cx.simulate_keystrokes("escape");
        assert_eq!(selected(&view, cx), None);
    }

    #[gpui::test]
    fn vim_bracket_objects(cx: &mut TestAppContext) {
        let left = "call(a, g(b, c), x)\nnext\n";
        let right = "call(a, g(b, c), d)\nnext\n";
        let (view, cx, _dir) = setup_files(cx, true, left, right);
        assert_eq!(cursor(&view, cx), (1, 0, 0));
        cx.simulate_keystrokes("w w w w w w");
        assert_eq!(cursor(&view, cx), (1, 0, 10), "on 'b'");
        cx.simulate_keystrokes("v i )");
        assert_eq!(selected(&view, cx).as_deref(), Some("b, c"), "vi) inside nested parens");
        cx.simulate_keystrokes("i )");
        assert_eq!(selected(&view, cx).as_deref(), Some("a, g(b, c), d"), "again: the enclosing pair");
        cx.simulate_keystrokes("a b y");
        assert_eq!(clipboard(cx), "(a, g(b, c), d)");
        cx.simulate_keystrokes("w w w w w");
        assert_eq!(cursor(&view, cx), (1, 0, 10));
        cx.simulate_keystrokes("y i (");
        assert_eq!(clipboard(cx), "b, c", "yi( outside visual mode");
        cx.simulate_keystrokes("j v i (");
        assert_eq!(selected(&view, cx).as_deref(), Some("t"), "no pair: the selection stays as it was (the last char, under the cursor)");
    }

    /// The window position of display column `fcol` (fractional) of `row` in `pane`'s text.
    fn text_point(view: &Entity<FileDiffView>, cx: &mut gpui::VisualTestContext, pane: usize, row: usize, fcol: f32) -> Point<Pixels> {
        cx.update(|_, cx| {
            let v = view.read(cx);
            let m = v.metrics.get();
            let x = m.pane_x(pane) + m.gutter_w + fcol * m.char_w - v.scroll_x;
            let y = f32::from(m.bounds.origin.y) + (v.row_top(row) - v.scroll_y + 0.5) * m.row_h;
            point(px(x), px(y))
        })
    }

    fn mouse_down(cx: &mut gpui::VisualTestContext, at: Point<Pixels>, click_count: usize) {
        cx.simulate_event(MouseDownEvent { position: at, modifiers: Modifiers::default(), button: MouseButton::Left, click_count, first_mouse: false });
        cx.simulate_event(MouseUpEvent { position: at, modifiers: Modifiers::default(), button: MouseButton::Left, click_count });
    }

    #[gpui::test]
    fn vim_y_with_a_selection_copies_at_once(cx: &mut TestAppContext) {
        let (view, cx, _dir) = setup(cx);
        cx.write_to_clipboard(ClipboardItem::new_string("old".into()));
        // The test clock never reaches gpui's timeout for pending keys: whatever needs it
        // hasn't happened when these asserts run.
        cx.simulate_keystrokes("0 v l l y");
        assert_eq!(clipboard(cx), "foo", "visual mode");
        // Lines selected without visual mode (as a drag in the line numbers does).
        cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.selection = Some(Selection { anchor: 1, head: 2, ..Selection::caret(1, 1, 0) });
                v.visual = false;
                cx.notify();
            })
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("y");
        assert_eq!(clipboard(cx), "foo BAR\nbaz foo\n", "a selection without visual mode");
        // Without a selection `y` waits whether `yy` or `yiw` follows, then copies the line.
        cx.write_to_clipboard(ClipboardItem::new_string("old".into()));
        cx.simulate_keystrokes("j y");
        assert_eq!(clipboard(cx), "old", "y alone waits");
        cx.executor().advance_clock(std::time::Duration::from_secs(2));
        cx.run_until_parked();
        assert_eq!(clipboard(cx), "baz foo\n", "and copies the cursor line after the timeout");
    }

    #[gpui::test]
    fn triple_click_selects_the_line(cx: &mut TestAppContext) {
        let (view, cx, _dir) = setup_with(cx, false);
        let at = text_point(&view, cx, 1, 1, 2.2);
        mouse_down(cx, at, 3);
        assert_eq!(selected(&view, cx).as_deref(), Some("foo BAR\n"), "the line and its line break");
        cx.simulate_keystrokes("shift-right");
        assert_eq!(selected(&view, cx).as_deref(), Some("foo BAR\nb"), "Shift+→ goes on from its end");
        cx.simulate_keystrokes("shift-up ctrl-c");
        assert_eq!(clipboard(cx), "f", "Shift+↑ from there: the anchor stays at the line start");
        // The last row: up to the line's end.
        let at = text_point(&view, cx, 1, 3, 1.0);
        mouse_down(cx, at, 3);
        assert_eq!(selected(&view, cx).as_deref(), Some("qux foo"));
    }

    #[gpui::test]
    fn vim_triple_click_is_a_line_visual(cx: &mut TestAppContext) {
        let (view, cx, _dir) = setup(cx);
        let at = text_point(&view, cx, 1, 2, 5.5);
        mouse_down(cx, at, 3);
        assert!(cx.update(|_, cx| view.read(cx).visual));
        cx.simulate_keystrokes("j y");
        assert_eq!(clipboard(cx), "baz foo\nqux foo\n", "V on the clicked line, j takes the next one");
    }

    /// Press on the right half of 'f' in 'foo BAR', drag to the right half of the second 'o'.
    fn drag_over_foo(view: &Entity<FileDiffView>, cx: &mut gpui::VisualTestContext) -> Option<String> {
        let (from, to) = (text_point(view, cx, 1, 1, 0.7), text_point(view, cx, 1, 1, 2.7));
        cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(to, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::default());
        selected(view, cx)
    }

    #[gpui::test]
    fn drag_press_and_end_use_the_same_boundary_rule(cx: &mut TestAppContext) {
        let (view, cx, _dir) = setup_with(cx, false);
        assert_eq!(drag_over_foo(&view, cx).as_deref(), Some("oo"), "both ends at the nearest boundary");
    }

    #[gpui::test]
    fn vim_drag_takes_the_chars_under_both_ends(cx: &mut TestAppContext) {
        let (view, cx, _dir) = setup(cx);
        assert_eq!(drag_over_foo(&view, cx).as_deref(), Some("foo"));
    }

    #[test]
    fn char_at_rounds_to_the_nearest_boundary() {
        // (line, fcol) -> (char under it, nearest boundary)
        for (line, fcol, under, boundary) in [
            ("abc", 0.0, 0, 0),
            ("abc", 0.4, 0, 0),
            ("abc", 0.6, 0, 1),
            ("abc", 2.6, 2, 3),
            ("abc", 9.0, 2, 3),
            ("", 3.0, 0, 0),
            // A tab from column 0 to 4: its middle is column 2.
            ("\tx", 1.0, 0, 0),
            ("\tx", 2.5, 0, 1),
            ("\tx", 4.2, 1, 1),
            ("\tx", 4.6, 1, 2),
        ] {
            assert_eq!(char_at(line, fcol, 4, false), under, "{line:?} at {fcol}");
            assert_eq!(char_at(line, fcol, 4, true), boundary, "{line:?} at {fcol}, boundary");
        }
    }

    #[gpui::test]
    fn vim_find_bar(cx: &mut TestAppContext) {
        let (view, cx, _dir) = setup(cx);
        cx.simulate_keystrokes("j l");
        cx.simulate_keystrokes("/");
        assert!(cx.update(|_, cx| view.read(cx).find_bar.is_some()));
        cx.simulate_input("ba");
        assert_eq!(cursor(&view, cx), (1, 1, 4), "incremental, smart case: 'BAR' on row 1");
        cx.simulate_keystrokes("enter");
        assert!(cx.update(|_, cx| view.read(cx).find_bar.is_none()));
        cx.simulate_keystrokes("n");
        assert_eq!(cursor(&view, cx), (1, 2, 0), "smart case: 'ba' matches 'baz'");
        cx.simulate_keystrokes("?");
        cx.simulate_input("qux");
        cx.simulate_keystrokes("escape");
        assert!(cx.update(|_, cx| view.read(cx).find_bar.is_none()));
        assert_eq!(cursor(&view, cx), (1, 2, 0), "escape goes back");
    }

    /// A point in the gutter of display row `row` in `pane`: the icon lane or the line numbers.
    fn gutter_point(view: &Entity<FileDiffView>, cx: &mut gpui::VisualTestContext, pane: usize, row: u32, lane: bool) -> Point<Pixels> {
        cx.run_until_parked();
        cx.update(|_, cx| {
            let v = view.read(cx);
            let m = v.metrics.get();
            assert!(m.row_h > 0.0 && m.lane_w > 0.0, "the view was painted with the icon lane");
            let x = m.pane_x(pane) + if lane { m.lane_w / 2.0 } else { m.lane_w + 2.0 };
            let y = f32::from(m.bounds.origin.y) + (row as f32 - v.scroll_y + 0.5) * m.row_h;
            point(px(x), px(y))
        })
    }

    /// The notes saved on the file of `pane`: (first line, last line, kind, body), 1-based.
    fn saved_notes(view: &Entity<FileDiffView>, cx: &mut gpui::VisualTestContext, pane: usize) -> Vec<(u32, u32, Kind, String)> {
        cx.run_until_parked();
        cx.update(|_, cx| {
            let path = view.read(cx).note_paths()[pane].clone().expect("a file on disk");
            let store = super::super::annotations::store(cx).expect("the test database");
            let filter = fastdiff_annotations::Filter { path: Some(path), ..Default::default() };
            let mut v: Vec<_> = store.list(&filter).unwrap().into_iter().map(|a| (a.line, a.end_line, a.kind, a.body)).collect();
            v.sort_by_key(|n| (n.0, n.3.clone()));
            v
        })
    }

    fn dialog_open(cx: &mut gpui::VisualTestContext) -> bool {
        cx.run_until_parked();
        cx.update(|window, cx| window.has_active_dialog(cx))
    }

    /// Type a note into the open add dialog and save it with Ctrl+Enter.
    fn type_note(cx: &mut gpui::VisualTestContext, text: &str) {
        cx.simulate_input(text);
        cx.simulate_keystrokes("ctrl-enter");
        cx.run_until_parked();
    }

    #[gpui::test]
    fn lane_click_adds_a_note(cx: &mut TestAppContext) {
        let (view, cx, _dir) = setup_in(cx, false, LEFT, RIGHT, true);
        let none = gpui::Modifiers::default();
        // Row 2 is "baz foo" on both sides; a click on its empty lane cell in the right pane.
        let at = gutter_point(&view, cx, 1, 2, true);
        cx.simulate_mouse_move(at, None, none);
        assert_eq!(cx.update(|_, cx| view.read(cx).lane_plus), Some((1, 2)), "the empty cell shows a +");
        cx.simulate_mouse_down(at, MouseButton::Left, none);
        cx.simulate_mouse_up(at, MouseButton::Left, none);
        assert!(dialog_open(cx), "a click on an empty lane cell opens the add dialog");
        type_note(cx, "first");
        assert!(!dialog_open(cx));
        assert_eq!(saved_notes(&view, cx, 1), vec![(3, 3, Kind::Note, "first".to_string())], "the clicked line, as a note");

        // The filler row of the left pane (row 3 has no left line): no dialog, no +.
        let filler = gutter_point(&view, cx, 0, 3, true);
        cx.simulate_mouse_move(filler, None, none);
        assert_eq!(cx.update(|_, cx| view.read(cx).lane_plus), None);
        cx.simulate_mouse_down(filler, MouseButton::Left, none);
        cx.simulate_mouse_up(filler, MouseButton::Left, none);
        assert!(!dialog_open(cx), "a filler row cannot take a note");

        // A cell with items keeps today's behaviour: two notes open the "On this line" list,
        // which has no text field, so typing saves nothing.
        cx.update(|window, cx| view.update(cx, |v, cx| v.add_note_at(1, 2, Kind::Note, window, cx)));
        type_note(cx, "second");
        assert_eq!(saved_notes(&view, cx, 1).len(), 2);
        let at = gutter_point(&view, cx, 1, 2, true);
        cx.simulate_mouse_move(at, None, none);
        assert_eq!(cx.update(|_, cx| view.read(cx).lane_plus), None, "no + on a line with items");
        cx.simulate_mouse_down(at, MouseButton::Left, none);
        cx.simulate_mouse_up(at, MouseButton::Left, none);
        assert!(dialog_open(cx), "the line's items open");
        type_note(cx, "third");
        assert_eq!(saved_notes(&view, cx, 1).len(), 2, "the items list, not the add dialog");
    }

    #[gpui::test]
    fn dialog_kind_by_keyboard(cx: &mut TestAppContext) {
        let (view, cx, _dir) = setup_in(cx, false, LEFT, RIGHT, true);
        // Ctrl+Shift+M on the cursor line (row 1), then Alt+3 while the text field has the focus.
        cx.simulate_keystrokes("ctrl-shift-m");
        assert!(dialog_open(cx));
        cx.simulate_keystrokes("alt-3");
        type_note(cx, "how it works");
        // Alt+5, then Alt+2: the last one counts; text typed between stays in the field.
        cx.simulate_keystrokes("ctrl-shift-m alt-5");
        cx.simulate_input("maybe ");
        cx.simulate_keystrokes("alt-2");
        type_note(cx, "this?");
        assert_eq!(
            saved_notes(&view, cx, 1),
            vec![(2, 2, Kind::Explanation, "how it works".to_string()), (2, 2, Kind::Question, "maybe this?".to_string())]
        );
    }

    #[gpui::test]
    fn right_click_adds_a_note_of_a_kind(cx: &mut TestAppContext) {
        let (view, cx, _dir) = setup_in(cx, false, LEFT, RIGHT, true);
        let none = gpui::Modifiers::default();
        // A right click on the line numbers of row 1 (right pane): the menu; its second entry is
        // Add Question….
        let at = gutter_point(&view, cx, 1, 1, false);
        cx.simulate_mouse_down(at, MouseButton::Right, none);
        cx.simulate_mouse_up(at, MouseButton::Right, none);
        cx.run_until_parked();
        assert!(cx.update(|_, cx| view.read(cx).context_menu.is_some()), "a right click on the gutter opens the menu");
        cx.simulate_keystrokes("down down enter");
        assert!(cx.update(|_, cx| view.read(cx).context_menu.is_none()), "the menu closes");
        assert!(dialog_open(cx), "Add Question… opens the add dialog");
        type_note(cx, "why?");
        assert_eq!(saved_notes(&view, cx, 1), vec![(2, 2, Kind::Question, "why?".to_string())]);

        // Inside a selection of two lines the note covers them: the fourth entry is Add Issue….
        cx.simulate_keystrokes("shift-down");
        let at = gutter_point(&view, cx, 1, 2, false);
        cx.simulate_mouse_down(at, MouseButton::Right, none);
        cx.simulate_mouse_up(at, MouseButton::Right, none);
        cx.simulate_keystrokes("down down down down enter");
        type_note(cx, "broken");
        assert_eq!(
            saved_notes(&view, cx, 1),
            vec![(2, 3, Kind::Issue, "broken".to_string()), (2, 2, Kind::Question, "why?".to_string())],
            "the selected lines, as an issue"
        );

        // A right click in the text opens the same menu (with Copy when text is selected).
        let text = gutter_point(&view, cx, 1, 0, false) + point(px(60.0), px(0.0));
        cx.simulate_mouse_down(text, MouseButton::Right, none);
        cx.simulate_mouse_up(text, MouseButton::Right, none);
        cx.run_until_parked();
        assert!(cx.update(|_, cx| view.read(cx).context_menu.is_some()), "a right click in the text opens the menu too");
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(cx.update(|_, cx| view.read(cx).context_menu.is_none()), "Esc closes it");
    }
}
