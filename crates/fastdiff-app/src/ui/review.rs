//! Review mode in the app: one [`Review`] per comparison, shared by its file list and its file
//! views. It holds the analysis of the comparison (review units, costs, findings, groups, from
//! `fastdiff-review`), what the reader has read, confirmed and flagged (in the annotation
//! database, `review_*` tables), and turns the file views' visible lines into credit.
//!
//! Without review mode nothing is tracked and nothing is written. The session belongs to the
//! comparison, not to its commit ids: see [`comparison_key`].

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fastdiff_annotations::comparisons::git_revs;
use fastdiff_annotations::review::{Credit, Flag, LineState, Session, YOU};
use fastdiff_annotations::{ComparisonKey, Worktree};
use fastdiff_core::{DiffOptions, TextFile, diff_texts};
use fastdiff_review::tracker::Speed;
use fastdiff_review::{Analysis, FileInput, FileReview, Item, Side};
use gpui::{App, AppContext as _, BorrowAppContext as _, Context, Entity, Global, Task, WeakEntity};

use crate::config::Origin;
use crate::input::FileSpec;

use super::annotations;

/// One file of the comparison, for the analysis.
#[derive(Clone)]
pub struct Job {
    pub path: String,
    pub old_path: Option<String>,
    pub old: FileSpec,
    pub new: FileSpec,
}

/// Lists the files of a comparison; None while it is still being scanned.
pub type JobSource = Arc<dyn Fn(&App) -> Option<Vec<Job>>>;

#[derive(Default)]
struct Registry(HashMap<String, WeakEntity<Review>>, bool, UiState);

/// Review settings of this window session.
#[derive(Clone, Copy, Default)]
struct UiState {
    focus: bool,
    order: Option<fastdiff_review::order::Order>,
}

/// Focus mode: only the code, Space confirms and moves on.
pub fn focus_mode(cx: &App) -> bool {
    cx.try_global::<Registry>().is_some_and(|r| r.2.focus)
}

pub fn set_focus_mode(on: bool, cx: &mut App) {
    if cx.has_global::<Registry>() {
        cx.global_mut::<Registry>().2.focus = on;
    }
}

/// The order the Unread buffer and Next Unread follow.
pub fn reading_order(cx: &App) -> fastdiff_review::order::Order {
    cx.try_global::<Registry>().and_then(|r| r.2.order).unwrap_or(fastdiff_review::order::Order::Dependencies)
}

/// The order the user picked in Review › Reading Order, if any.
pub fn chosen_reading_order(cx: &App) -> Option<fastdiff_review::order::Order> {
    cx.try_global::<Registry>().and_then(|r| r.2.order)
}

pub fn set_reading_order(order: fastdiff_review::order::Order, cx: &mut App) {
    if cx.has_global::<Registry>() {
        cx.global_mut::<Registry>().2.order = Some(order);
    }
}
impl Global for Registry {}

/// The last input in any window: keys, mouse movement, scrolling.
struct LastInput(Instant);
impl Global for LastInput {}

pub fn init(cx: &mut App) {
    cx.set_global(Registry::default());
    cx.set_global(LastInput(Instant::now()));
    cx.observe_keystrokes(|_, _, cx| input(cx)).detach();
}

/// The reader did something (mouse, key, scroll).
pub fn input(cx: &mut App) {
    if cx.has_global::<LastInput>() {
        cx.global_mut::<LastInput>().0 = Instant::now();
    }
}

/// Seconds since the last input.
pub fn since_input(cx: &App) -> f32 {
    cx.try_global::<LastInput>().map_or(f32::MAX, |l| l.0.elapsed().as_secs_f32())
}

/// The git repository's shared directory (the same for all its worktrees).
fn common_dir(repo: &fastdiff_git::Repo) -> PathBuf {
    let g = repo.git_dir();
    match g.parent() {
        Some(p) if p.file_name().is_some_and(|n| n == "worktrees") => p.parent().map(Path::to_path_buf).unwrap_or(g),
        _ => g,
    }
}

/// What the repository has checked out: the branch, or the full commit id when detached.
fn head_of(repo: &fastdiff_git::Repo) -> String {
    let name = repo.head_name();
    match repo.commit_info("HEAD") {
        // `head_name` gives the short id when detached.
        Ok(c) if c.short_id == name => c.id,
        _ => name,
    }
}

fn normalized(p: PathBuf) -> PathBuf {
    fastdiff_annotations::normalize_path(&p).unwrap_or(p)
}

/// The key and label of a comparison. Git: the repository (shared by its worktrees) and the
/// revisions, with `HEAD` resolved to the checked-out branch (see
/// [`fastdiff_annotations::comparisons::git_revs`]); when the working tree or the index is a
/// side, that worktree and its branch too, so the review follows the branch. Folders and files:
/// their paths. `fallback` names comparisons without an origin.
pub fn comparison_key(origin: Option<&Origin>, fallback: &str) -> (ComparisonKey, String) {
    let Some(o) = origin else { return (ComparisonKey::View(fallback.to_string()), fallback.to_string()) };
    let label = o.describe();
    // `fastdiff <folder>` inside a repository: its uncommitted changes, as without arguments.
    let folder = match (&o.repo, &o.paths[..]) {
        (None, [one]) if Path::new(one).is_dir() => Some(PathBuf::from(one)),
        _ => None,
    };
    let repo_dir = o.repo.as_ref().or(folder.as_ref());
    if let Some(dir) = repo_dir
        && let Ok(repo) = fastdiff_git::Repo::discover(dir)
        && (folder.is_none() || repo.workdir().is_some())
    {
        let head = head_of(&repo);
        let revs: &[String] = if folder.is_some() { &[] } else { &o.paths };
        if let Some((revs, on_worktree)) = git_revs(revs, o.cached, Some(&head)) {
            let worktree = repo.workdir().filter(|_| on_worktree).map(|w| Worktree { path: normalized(w), head });
            return (ComparisonKey::Git { common: normalized(common_dir(&repo)), revs, worktree }, label);
        }
    }
    let mut paths: Vec<PathBuf> = o.paths.iter().map(|p| normalized(PathBuf::from(p))).collect();
    if paths.is_empty()
        && let Some(dir) = &o.repo
    {
        // "Uncommitted changes" of a folder that is no git repository.
        paths.push(normalized(dir.clone()));
    }
    (ComparisonKey::Paths(paths), label)
}

/// The review of a comparison (one per key, shared by all views of it).
pub fn get(origin: Option<&Origin>, fallback: &str, cx: &mut App) -> Entity<Review> {
    if !cx.has_global::<Registry>() {
        cx.set_global(Registry::default());
    }
    let (key, label) = comparison_key(origin, fallback);
    get_for(key, label, cx)
}

/// The review of the comparison `key` (see [`get`]), for a key already worked out.
pub fn get_for(key: ComparisonKey, label: String, cx: &mut App) -> Entity<Review> {
    if !cx.has_global::<Registry>() {
        cx.set_global(Registry::default());
    }
    let name = key.to_string();
    if let Some(r) = cx.global::<Registry>().0.get(&name).and_then(WeakEntity::upgrade) {
        return r;
    }
    let r = cx.new(|cx| Review::new(key, label, cx));
    cx.update_global::<Registry, _>(|reg, _| reg.0.insert(name, r.downgrade()));
    r
}

/// Review mode of the active comparison (for the menu's check mark).
pub fn active_mode(cx: &App) -> bool {
    cx.try_global::<Registry>().is_some_and(|r| r.1)
}

/// Returns true when it changed.
pub fn set_active_mode(on: bool, cx: &mut App) -> bool {
    if active_mode(cx) == on || !cx.has_global::<Registry>() {
        return false;
    }
    cx.global_mut::<Registry>().1 = on;
    true
}

/// All live reviews (for MCP and the menus).
pub fn all(cx: &App) -> Vec<Entity<Review>> {
    cx.try_global::<Registry>().map(|r| r.0.values().filter_map(WeakEntity::upgrade).collect()).unwrap_or_default()
}

/// Items (syntax definitions) of a file's text, by its path's language.
pub fn items_for(path: &str, text: &TextFile) -> Vec<Item> {
    match super::syntax::language_for(path) {
        Some(lang) if !text.is_binary() && text.byte_len() < 4 << 20 => crate::definition::items(lang, text.text()),
        _ => Vec::new(),
    }
}

/// Analyze one file pair (old, new) as the review crate wants it.
pub fn analyze_pair(path: &str, old: Option<&TextFile>, new: Option<&TextFile>, opts: &DiffOptions) -> FileReview {
    let empty = TextFile::empty();
    let diff = diff_texts(old.unwrap_or(&empty), new.unwrap_or(&empty), opts);
    let items = [old.map(|t| items_for(path, t)).unwrap_or_default(), new.map(|t| items_for(path, t)).unwrap_or_default()];
    fastdiff_review::analyze_file(&FileInput {
        path,
        old_path: None,
        old,
        new,
        diff: &diff,
        items: [&items[0], &items[1]],
        lang: super::syntax::language_for(path),
    })
}

/// What the change did to each name it defines (see [`Review::marks`]). Short names and names
/// defined in several places (`new`, `len`) are left out: marking them would say nothing.
pub fn identifier_marks(a: &Analysis) -> HashMap<String, u8> {
    let mut seen: HashMap<String, (u8, u32)> = HashMap::new();
    for f in a.files.iter().filter(|f| !f.generated) {
        for u in &f.units {
            let what = match (u.old.is_empty(), u.new.is_empty()) {
                (true, false) => 1,
                (false, true) => 3,
                _ => 2,
            };
            for d in &u.defines {
                let e = seen.entry(d.clone()).or_insert((what, 0));
                if e.0 != what {
                    e.0 = 2;
                }
                e.1 += 1;
            }
        }
    }
    seen.into_iter()
        .filter(|(n, (_, c))| n.chars().count() > 2 && *c <= 3 && !fastdiff_review::order::GENERIC.contains(&n.as_str()))
        .map(|(n, (w, _))| (n, w))
        .collect()
}

/// Read share of a set of lines: Σ min(credit, cost) / Σ cost.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Share {
    pub read: f32,
    pub total: f32,
}

impl Share {
    pub fn ratio(self) -> Option<f32> {
        (self.total > 0.0).then(|| (self.read / self.total).clamp(0.0, 1.0))
    }

    pub fn percent(self) -> Option<u32> {
        // 99.6 % is not 100 %: only a fully read share shows 100.
        self.ratio().map(|r| if r >= 0.9995 { 100 } else { ((r * 100.0).floor() as u32).min(99) })
    }

    fn add(&mut self, o: Share) {
        self.read += o.read;
        self.total += o.total;
    }
}

/// What the reader has done with a unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnitState {
    Unread,
    Partly,
    Read,
    Confirmed,
}

pub struct Review {
    pub key: ComparisonKey,
    pub label: String,
    /// The stored session; None until review mode was turned on once.
    pub session: Option<Session>,
    pub speed: Speed,
    source: Option<(JobSource, DiffOptions)>,
    pub analysis: Option<Arc<Analysis>>,
    pub analyzing: bool,
    by_path: HashMap<String, usize>,
    /// What the human has of each line (by line hash).
    pub lines: HashMap<u64, LineState>,
    pub confirmed: HashSet<u64>,
    pub flags: Vec<Flag>,
    /// The lines of the last finished round (or automatic snapshot), for "changed since".
    pub since: Option<(i64, HashSet<u64>)>,
    pending: Vec<Credit>,
    files_share: Vec<Share>,
    dirs_share: HashMap<String, Share>,
    total: Share,
    share_dirty: bool,
    /// Bumped on every change, so views know when to repaint.
    pub version: u64,
    pins_mem: Vec<(String, u64)>,
    /// Names this change defines, by what it did to them: 1 added, 2 changed, 3 removed.
    pub marks: Arc<HashMap<String, u8>>,
    _analysis: Task<()>,
    _flush: Option<Task<()>>,
}

const PINBOARD: &str = "Pinboard";

impl Review {
    fn new(key: ComparisonKey, label: String, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            key,
            label,
            session: None,
            speed: Speed::default(),
            source: None,
            analysis: None,
            analyzing: false,
            by_path: HashMap::new(),
            lines: HashMap::new(),
            confirmed: HashSet::new(),
            flags: Vec::new(),
            since: None,
            pending: Vec::new(),
            files_share: Vec::new(),
            dirs_share: HashMap::new(),
            total: Share::default(),
            share_dirty: true,
            version: 0,
            pins_mem: Vec::new(),
            marks: Arc::new(HashMap::new()),
            _analysis: Task::ready(()),
            _flush: None,
        };
        this.load(cx);
        cx.on_release(|this: &mut Review, cx| {
            this.flush(cx);
            if this.mode() {
                this.snapshot(false, cx);
            }
        })
        .detach();
        this
    }

    /// Review mode is on for this comparison.
    pub fn mode(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.mode)
    }

    fn store(cx: &App) -> Option<Arc<fastdiff_annotations::Store>> {
        annotations::store(cx)
    }

    /// The reading guides agents stored for this comparison (`set_review_guide`), newest first.
    /// An agent may have made the session before review mode was ever on here.
    pub fn guides(&self, cx: &App) -> Vec<(String, fastdiff_review::guide::Guide)> {
        let Some(store) = Self::store(cx) else { return Vec::new() };
        let Some(id) = self.session.as_ref().map(|s| s.id).or_else(|| store.find_review_session(&self.key).ok().flatten().map(|s| s.id)) else {
            return Vec::new();
        };
        store
            .review_guides(id)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(author, body, _)| Some((author, fastdiff_review::guide::Guide::parse(&body)?)))
            .collect()
    }

    /// Read the stored state of this comparison, if any.
    fn load(&mut self, cx: &mut Context<Self>) {
        let Some(store) = Self::store(cx) else { return };
        self.session = store.find_review_session(&self.key).ok().flatten();
        self.reload_state(cx);
    }

    fn reload_state(&mut self, cx: &mut Context<Self>) {
        let (Some(store), Some(s)) = (Self::store(cx), self.session.clone()) else {
            self.lines.clear();
            self.confirmed.clear();
            self.flags.clear();
            self.since = None;
            return;
        };
        self.speed = match s.speed.as_deref() {
            Some("skim") => Speed::Skim,
            Some("careful") => Speed::Careful,
            _ => Speed::Normal,
        };
        self.lines = store.review_lines(s.id, YOU).unwrap_or_default();
        self.confirmed = store.confirmed_units(s.id).unwrap_or_default();
        self.flags = store.review_flags(s.id).unwrap_or_default();
        self.since = store
            .review_rounds(s.id)
            .unwrap_or_default()
            .last()
            .map(|r| (r.round, store.review_round_lines(s.id, r.round).unwrap_or_default()));
        self.changed(cx);
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        self.version += 1;
        self.share_dirty = true;
        cx.notify();
    }

    /// Turn review mode on or off. On: the session is created (or found) and the comparison
    /// analyzed. Off: the state stays on disk.
    pub fn set_mode(&mut self, on: bool, cx: &mut Context<Self>) {
        let Some(store) = Self::store(cx) else { return };
        if on && self.session.is_none() {
            self.session = store.review_session(&self.key, &self.label).ok();
        }
        let Some(s) = &mut self.session else { return };
        let _ = store.set_review_mode(s.id, on);
        s.mode = on;
        self.flush(cx);
        if on {
            self.reload_state(cx);
            self.analyze(cx);
        }
        self.changed(cx);
    }

    pub fn set_speed(&mut self, speed: Speed, cx: &mut Context<Self>) {
        self.speed = speed;
        if let (Some(store), Some(s)) = (Self::store(cx), &self.session) {
            let name = match speed {
                Speed::Skim => "skim",
                Speed::Normal => "normal",
                Speed::Careful => "careful",
            };
            let _ = store.set_review_speed(s.id, Some(name));
        }
        self.changed(cx);
    }

    /// How to list the comparison's files (the file list or a file view registers this).
    pub fn set_source(&mut self, source: JobSource, opts: DiffOptions, cx: &mut Context<Self>) {
        self.source = Some((source, opts));
        // Later, not now: the source reads the file list, which may be the view being built
        // right now (a comparison opened again with its review mode still on).
        cx.spawn(async move |this, cx| {
            let _ = this.update(cx, |r, cx| {
                if r.mode() && r.analysis.is_none() {
                    r.analyze(cx);
                }
            });
        })
        .detach();
    }

    pub fn has_source(&self) -> bool {
        self.source.is_some()
    }

    /// The comparison's files and diff options (None while the list is still scanning).
    pub fn jobs(&self, cx: &App) -> Option<(Vec<Job>, DiffOptions)> {
        let (source, opts) = self.source.as_ref()?;
        Some((source(cx)?, opts.clone()))
    }

    /// Analyze without turning review mode on (buffers need the units).
    pub fn ensure_analysis(&mut self, cx: &mut Context<Self>) {
        if self.analysis.is_none() && !self.analyzing {
            self.analyze(cx);
        }
    }

    /// The pinboard: (path, unit hash) in pin order.
    pub fn pins(&self, cx: &App) -> Vec<(String, u64)> {
        let (Some(store), Some(s)) = (Self::store(cx), &self.session) else { return self.pins_mem.clone() };
        store
            .pinboards(s.id)
            .unwrap_or_default()
            .into_iter()
            .find(|(n, _)| n == PINBOARD)
            .and_then(|(_, body)| serde_json::from_str(&body).ok())
            .unwrap_or_default()
    }

    /// Pin a unit (again: unpin it). Returns true when it is pinned now.
    pub fn toggle_pin(&mut self, path: &str, unit: u64, cx: &mut Context<Self>) -> bool {
        let mut pins = self.pins(cx);
        let on = if let Some(i) = pins.iter().position(|(p, u)| p == path && *u == unit) {
            pins.remove(i);
            false
        } else {
            pins.push((path.to_string(), unit));
            true
        };
        if self.session.is_none()
            && let Some(store) = Self::store(cx)
        {
            // Pinning keeps the pinboard; review mode stays as it is.
            self.session = store.review_session(&self.key, &self.label).ok();
        }
        match (Self::store(cx), &self.session) {
            (Some(store), Some(s)) => {
                let _ = store.save_pinboard(s.id, PINBOARD, &serde_json::to_string(&pins).unwrap_or_default());
            }
            _ => self.pins_mem = pins,
        }
        self.changed(cx);
        on
    }

    /// (Re)analyze the comparison in the background.
    pub fn analyze(&mut self, cx: &mut Context<Self>) {
        let Some((source, opts)) = self.source.clone() else { return };
        let Some(jobs) = source(cx) else {
            // Still scanning: try again shortly.
            self._analysis = cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(500)).await;
                let _ = this.update(cx, |this, cx| this.analyze(cx));
            });
            return;
        };
        self.analyzing = true;
        cx.notify();
        let task = cx.background_executor().spawn(async move { analyze_jobs(&jobs, &opts) });
        self._analysis = cx.spawn(async move |this, cx| {
            let analysis = task.await;
            let _ = this.update(cx, |this, cx| {
                this.by_path = analysis.files.iter().enumerate().map(|(i, f)| (f.path.clone(), i)).collect();
                this.marks = Arc::new(identifier_marks(&analysis));
                this.analysis = Some(Arc::new(analysis));
                this.analyzing = false;
                this.changed(cx);
            });
        });
    }

    /// The analysis of the file at `path`, with its index.
    pub fn file(&self, path: &str) -> Option<(usize, &FileReview)> {
        let i = *self.by_path.get(path)?;
        Some((i, &self.analysis.as_ref()?.files[i]))
    }

    pub fn line(&self, hash: u64) -> LineState {
        self.lines.get(&hash).copied().unwrap_or_default()
    }

    /// Share of one line: (credit, cost) clamped.
    pub fn line_read(&self, hash: u64, cost: f32) -> f32 {
        let s = self.line(hash);
        if s.read { cost } else { s.credit.min(cost) }
    }

    /// Credit from a file view's tracker: (line hash, credit, cost), over `secs` seconds.
    pub fn credit(&mut self, credits: &[(u64, f32, f32)], secs: f32, cx: &mut Context<Self>) {
        if credits.is_empty() || !self.mode() {
            return;
        }
        let per = secs / credits.len() as f32;
        for &(hash, credit, cost) in credits {
            let s = self.lines.entry(hash).or_default();
            s.credit += credit;
            s.seconds += per;
            s.read |= s.credit >= cost * 0.999;
            self.pending.push(Credit { hash, credit, cost, seconds: per });
        }
        self.changed(cx);
        if self._flush.is_none() {
            self._flush = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                let _ = this.update(cx, |this, cx| {
                    this._flush = None;
                    this.flush(cx);
                });
            }));
        }
    }

    /// Write pending credit to the database.
    pub fn flush(&mut self, cx: &App) {
        if self.pending.is_empty() {
            return;
        }
        if let (Some(store), Some(s)) = (Self::store(cx), &self.session) {
            let mut merged: HashMap<u64, Credit> = HashMap::new();
            for c in self.pending.drain(..) {
                let e = merged.entry(c.hash).or_insert(Credit { credit: 0.0, seconds: 0.0, ..c });
                e.credit += c.credit;
                e.seconds += c.seconds;
            }
            let v: Vec<Credit> = merged.into_values().collect();
            if let Err(e) = store.add_review_credit(s.id, YOU, &v) {
                log::warn!("review: {e}");
            }
        }
        self.pending.clear();
    }

    fn recompute(&mut self) {
        if !self.share_dirty {
            return;
        }
        self.share_dirty = false;
        self.files_share.clear();
        self.dirs_share.clear();
        self.total = Share::default();
        let Some(a) = self.analysis.clone() else { return };
        for f in &a.files {
            let mut s = Share::default();
            if !f.generated {
                for l in &f.lines {
                    s.total += l.cost;
                    s.read += self.line_read(l.hash, l.cost);
                }
            }
            self.files_share.push(s);
            self.total.add(s);
            let mut p = f.path.as_str();
            while let Some(i) = p.rfind('/') {
                p = &p[..i];
                self.dirs_share.entry(p.to_string()).or_default().add(s);
            }
            self.dirs_share.entry(String::new()).or_default().add(s);
        }
    }

    /// Coverage of the whole comparison.
    pub fn total(&mut self) -> Share {
        self.recompute();
        self.total
    }

    /// Coverage of a file or folder (path in the comparison, "" for all).
    pub fn share(&mut self, path: &str, dir: bool) -> Option<Share> {
        self.recompute();
        if dir {
            return self.dirs_share.get(path).copied();
        }
        let i = *self.by_path.get(path)?;
        self.files_share.get(i).copied()
    }

    /// State of a unit of the file `fr`.
    pub fn unit_state(&self, fr: &FileReview, unit: usize) -> UnitState {
        let u = &fr.units[unit];
        if self.confirmed.contains(&u.hash) {
            return UnitState::Confirmed;
        }
        let (mut read, mut total) = (0.0, 0.0);
        for &i in &u.lines {
            let l = &fr.lines[i as usize];
            total += l.cost;
            read += self.line_read(l.hash, l.cost);
        }
        if total <= 0.0 || read >= total * 0.999 {
            UnitState::Read
        } else if read > 0.0 {
            UnitState::Partly
        } else {
            UnitState::Unread
        }
    }

    pub fn set_confirmed(&mut self, unit_hash: u64, on: bool, cx: &mut Context<Self>) {
        let (Some(store), Some(s)) = (Self::store(cx), &self.session) else { return };
        let _ = store.set_unit_confirmed(s.id, unit_hash, on);
        if on {
            self.confirmed.insert(unit_hash);
        } else {
            self.confirmed.remove(&unit_hash);
        }
        self.changed(cx);
    }

    /// Set or clear the reader's flag (`?` or `!`) on a line.
    pub fn toggle_flag(&mut self, hash: u64, kind: &str, path: &str, side: Side, line: u32, cx: &mut Context<Self>) -> bool {
        let (Some(store), Some(s)) = (Self::store(cx), &self.session) else { return false };
        let on = !self.flags.iter().any(|f| f.hash == hash && f.kind == kind);
        let flag = Flag {
            hash,
            kind: kind.to_string(),
            path: path.to_string(),
            side: if side == Side::Old { "old" } else { "new" }.into(),
            line,
            at: 0,
        };
        let _ = store.set_review_flag(s.id, &flag, on);
        self.flags = store.review_flags(s.id).unwrap_or_default();
        self.changed(cx);
        on
    }

    /// Mark every changed line not read yet as read.
    pub fn mark_rest_read(&mut self, cx: &mut Context<Self>) {
        let Some(a) = self.analysis.clone() else { return };
        let rest: Vec<(u64, f32)> = a.all_lines().filter(|(_, l)| !self.line(l.hash).read).map(|(_, l)| (l.hash, l.cost)).collect();
        self.flush(cx);
        if let (Some(store), Some(s)) = (Self::store(cx), &self.session) {
            let _ = store.mark_review_read(s.id, YOU, &rest);
        }
        self.reload_state(cx);
    }

    /// Forget what you have read (and confirmed) in this comparison.
    pub fn clear_coverage(&mut self, cx: &mut Context<Self>) {
        self.pending.clear();
        if let (Some(store), Some(s)) = (Self::store(cx), &self.session) {
            let _ = store.clear_review_coverage(s.id, Some(YOU));
        }
        self.reload_state(cx);
    }

    /// What [`Review::reset_counters`] would delete: lines you read, confirmed units, flags, and
    /// the other readers. None without a stored session.
    pub fn counters(&self, cx: &App) -> Option<(usize, usize, usize, Vec<String>)> {
        let (store, s) = (Self::store(cx)?, self.session.as_ref()?);
        let read = store.review_lines(s.id, YOU).unwrap_or_default().values().filter(|l| l.read).count();
        let readers = store.review_readers(s.id).unwrap_or_default().into_iter().filter(|r| r != YOU).collect();
        Some((read, store.confirmed_units(s.id).unwrap_or_default().len(), store.review_flags(s.id).unwrap_or_default().len(), readers))
    }

    /// Forget what everyone has read, the confirmations and the flags. Rounds, guides,
    /// pinboards and review mode stay.
    pub fn reset_counters(&mut self, cx: &mut Context<Self>) {
        self.pending.clear();
        if let (Some(store), Some(s)) = (Self::store(cx), &self.session) {
            let _ = store.reset_review(s.id);
        }
        self.reload_state(cx);
    }

    /// Delete everything stored for this comparison and leave review mode.
    pub fn discard(&mut self, cx: &mut Context<Self>) {
        self.pending.clear();
        if let (Some(store), Some(s)) = (Self::store(cx), self.session.take()) {
            let _ = store.discard_review(s.id);
        }
        self.reload_state(cx);
        self.changed(cx);
    }

    /// Store a snapshot of the current changed lines: a finished round, or the automatic one.
    pub fn snapshot(&mut self, finished: bool, cx: &App) -> Option<i64> {
        let (store, s, a) = (Self::store(cx)?, self.session.as_ref()?, self.analysis.as_ref()?);
        let lines: Vec<u64> = a.all_lines().map(|(_, l)| l.hash).collect();
        let r = store.snapshot_review(s.id, finished, "{}", &lines).ok()?;
        Some(r.round)
    }

    pub fn finish_round(&mut self, cx: &mut Context<Self>) -> Option<i64> {
        self.flush(cx);
        let r = self.snapshot(true, cx);
        self.reload_state(cx);
        r
    }

    /// Readers other than you with their coverage of this comparison.
    pub fn other_readers(&self, cx: &App) -> Vec<(String, Share)> {
        let (Some(store), Some(s), Some(a)) = (Self::store(cx), &self.session, &self.analysis) else { return Vec::new() };
        let mut out = Vec::new();
        for r in store.review_readers(s.id).unwrap_or_default().into_iter().filter(|r| r != YOU) {
            let lines = store.review_lines(s.id, &r).unwrap_or_default();
            let mut sh = Share::default();
            for (_, l) in a.all_lines().filter(|(f, _)| !a.files[*f].generated) {
                sh.total += l.cost;
                sh.read += lines.get(&l.hash).map_or(0.0, |s| if s.read { l.cost } else { s.credit.min(l.cost) });
            }
            out.push((r, sh));
        }
        out
    }

    /// Reading time so far (seconds) over all lines.
    pub fn reading_seconds(&self) -> f32 {
        self.lines.values().map(|l| l.seconds).sum()
    }
}

/// Load, diff and analyze all files (background).
pub fn analyze_jobs(jobs: &[Job], opts: &DiffOptions) -> Analysis {
    use rayon::prelude::*;
    struct Loaded {
        path: String,
        old_path: Option<String>,
        old: Option<TextFile>,
        new: Option<TextFile>,
        diff: fastdiff_core::FileDiff,
        items: [Vec<Item>; 2],
    }
    let load = |s: &FileSpec| -> Option<TextFile> {
        match s {
            FileSpec::Blank => None,
            s => s.load().ok().map(TextFile::from_bytes).filter(|t| !t.is_binary()),
        }
    };
    let loaded: Vec<Loaded> = jobs
        .par_iter()
        .filter_map(|j| {
            let (old, new) = (load(&j.old), load(&j.new));
            if old.is_none() && new.is_none() {
                return None;
            }
            let empty = TextFile::empty();
            let diff = diff_texts(old.as_ref().unwrap_or(&empty), new.as_ref().unwrap_or(&empty), opts);
            if diff.identical() {
                return None;
            }
            let items = [old.as_ref().map(|t| items_for(&j.path, t)).unwrap_or_default(), new.as_ref().map(|t| items_for(&j.path, t)).unwrap_or_default()];
            Some(Loaded { path: j.path.clone(), old_path: j.old_path.clone(), old, new, diff, items })
        })
        .collect();
    let inputs: Vec<FileInput> = loaded
        .iter()
        .map(|l| FileInput {
            path: &l.path,
            old_path: l.old_path.as_deref(),
            old: l.old.as_ref(),
            new: l.new.as_ref(),
            diff: &l.diff,
            items: [&l.items[0], &l.items[1]],
            lang: super::syntax::language_for(&l.path),
        })
        .collect();
    fastdiff_review::analyze(&inputs)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `git` without user or system config, with a fixed identity.
    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Ann")
            .env("GIT_AUTHOR_EMAIL", "ann@example.com")
            .env("GIT_COMMITTER_NAME", "Ann")
            .env("GIT_COMMITTER_EMAIL", "ann@example.com")
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    fn o(paths: &[&str], repo: Option<&Path>) -> Origin {
        Origin { paths: paths.iter().map(|s| s.to_string()).collect(), repo: repo.map(Path::to_path_buf), cached: false }
    }

    fn key(paths: &[&str], repo: Option<&Path>) -> ComparisonKey {
        comparison_key(Some(&o(paths, repo)), "").0
    }

    #[test]
    fn keys() {
        let d = crate::test_util::TestDir::new("fastdiff-keys-");
        let main = d.join("main");
        std::fs::create_dir_all(&main).unwrap();
        git(&main, &["init", "-q", "-b", "main"]);
        std::fs::write(main.join("a.txt"), "a\n").unwrap();
        git(&main, &["add", "."]);
        git(&main, &["commit", "-q", "-m", "one"]);
        git(&main, &["branch", "feat"]);
        git(&main, &["branch", "other"]);
        git(&main, &["worktree", "add", "-q", "../wt", "feat"]);
        let wt = d.join("wt");

        let a = key(&["main..feat"], Some(&main));
        assert_eq!(a, key(&["main..feat"], Some(&wt)), "main..feat from two folders of one repository");
        assert_eq!(a, key(&["main", "feat"], Some(&main)), "two revisions are a range");
        assert_eq!(a, key(&["main.."], Some(&wt)), "HEAD is the branch checked out there");
        assert_ne!(a, key(&["feat..main"], Some(&main)), "the direction is part of the comparison");
        assert!(a.to_string().starts_with("git:") && a.to_string().ends_with("/main/.git|main..feat"), "{a}");

        let on_feat = key(&[], Some(&wt));
        assert_eq!(on_feat, key(&[], Some(&wt.join("."))), "the same branch in the same worktree");
        assert!(on_feat.to_string().ends_with("/wt@feat"), "{on_feat}");
        assert_ne!(on_feat, key(&[], Some(&main)), "another worktree");
        git(&wt, &["checkout", "-q", "other"]);
        let on_other = key(&[], Some(&wt));
        assert_ne!(on_feat, on_other, "the review follows the checked-out branch");
        git(&wt, &["checkout", "-q", "--detach"]);
        let detached = key(&[], Some(&wt)).to_string();
        let tail = detached.rsplit('@').next().unwrap();
        assert!(tail.len() == 40 && tail.chars().all(|c| c.is_ascii_hexdigit()), "{detached}");

        let folder = wt.join("sub");
        std::fs::create_dir_all(&folder).unwrap();
        assert_eq!(key(&[folder.to_str().unwrap()], None), key(&[], Some(&wt)), "a folder is the uncommitted changes");

        let p = key(&["/tmp/a", "/tmp/./b"], None);
        assert_eq!(p.to_string(), "paths:/tmp/a|/tmp/b");
        assert_eq!(comparison_key(None, "x").0.to_string(), "view:x");
    }

    #[test]
    fn shares() {
        assert_eq!(Share { read: 0.996, total: 1.0 }.percent(), Some(99));
        assert_eq!(Share { read: 1.0, total: 1.0 }.percent(), Some(100));
        assert_eq!(Share::default().percent(), None);
    }
}
