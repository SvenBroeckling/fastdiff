//! Streaming, parallel N-way (2 or 3) tree comparison.
//!
//! `CompareSession::start` spawns the work on a rayon pool and returns immediately. The UI
//! polls `version()` and reads the shared `CompareTree` snapshot under a read lock.
//!
//! # How it works
//!
//! The comparer is a merge-walk: for every directory that exists in at least one pane it lists
//! the directory in each pane (in parallel), joins the children by name, classifies each child
//! and inserts all children of the directory into the tree in one short write-locked batch.
//! Subdirectories and content compares are then spawned as separate tasks on a shared pool.
//!
//! When the structure walk is finished, rename detection runs (2-way only), then the line
//! statistics of modified text files are computed. Each phase can be cancelled.
//!
//! Directory statistics are maintained incrementally: every node has an "own" contribution
//! (for a file: one file plus its status counter and line counts; for a directory not yet
//! listed: one pending entry), and every change of that contribution is propagated to all
//! ancestors.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::io::{self, Read};
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use fastdiff_core::diff::{bytes_equal_under_options, diff_texts};
use fastdiff_core::{DiffOptions, DiffStats, TextFile};
use parking_lot::{Condvar, Mutex, RwLock};
use rayon::prelude::*;

use crate::{ContentId, Entry, EntryKind, NameFilter, SharedSource, join};

/// Chunk size of the streaming byte compare.
const CHUNK: usize = 256 * 1024;
/// Binary sniffing window (same as git).
const BINARY_SNIFF: usize = 8000;
/// Maximum number of (added × removed) pairs scored for similarity renames.
const MAX_SIMILARITY_PAIRS: usize = 1_000_000;
/// Minimum similarity (percent) for a rename.
const MIN_SIMILARITY: u8 = 50;
/// Line stats are applied to the tree in batches of this many files.
const LINE_STATS_BATCH: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CompareLevel {
    /// Equal sizes => same.
    Size,
    /// Equal size and mtime within tolerance => same (rsync quick check). Content is never read.
    SizeMtime { tolerance_ns: i64 },
    /// Read and compare bytes when sizes match (early exit on first difference). Content ids
    /// (git) are always used first when both sides have them.
    #[default]
    Content,
}

#[derive(Clone, Debug)]
pub struct CompareOptions {
    pub level: CompareLevel,
    /// If set, files whose bytes differ but are text are compared again under these options;
    /// equal => Status::SameFiltered.
    pub text: Option<DiffOptions>,
    pub filter: NameFilter,
    pub ignore_case_names: bool,
    /// Detect renames among added/removed files (exact by content id/hash, then by similarity
    /// for text files under the size limit).
    pub detect_renames: bool,
    /// Compute +/- line stats for modified text files (background, after structure).
    pub line_stats: bool,
    /// Files above this size get no line stats / similarity renames.
    pub max_text_size: u64,
}

impl Default for CompareOptions {
    fn default() -> Self {
        Self {
            level: CompareLevel::Content,
            text: None,
            filter: NameFilter::default(),
            ignore_case_names: false,
            detect_renames: true,
            line_stats: true,
            max_text_size: 16 << 20,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Status {
    /// Not yet decided (scan or content compare pending).
    Pending,
    Same,
    /// Bytes differ but equal under text options (whitespace/EOL/...).
    SameFiltered,
    /// Considered same by size(+mtime) only; content not read.
    DodgySame,
    Modified,
    /// Present in some panes but not in the reference pane (2-way: only right; 3-way: not in base).
    Added,
    /// Present in the reference pane, missing in another.
    Removed,
    /// Added on this side and identified as rename of `Node::rename_from`.
    Renamed,
    /// The removed side of a rename (the UI hides these by default).
    RenamedAway,
    /// Kinds differ (file vs dir etc.).
    TypeChanged,
    Error,
}

impl Status {
    pub fn is_different(self) -> bool {
        !matches!(self, Status::Same | Status::SameFiltered | Status::DodgySame | Status::Pending)
    }
}

pub type NodeId = u32;

/// Aggregated counts. `files` counts non-directory entries (files, symlinks, submodules).
/// `pending` counts files awaiting their compare plus directories not listed yet, so a
/// directory is complete when its `pending` is 0. `RenamedAway` files count only in `files`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DirStats {
    pub files: u32,
    pub modified: u32,
    pub added: u32,
    pub removed: u32,
    pub renamed: u32,
    pub errors: u32,
    pub pending: u32,
    pub lines_added: u64,
    pub lines_removed: u64,
}

impl DirStats {
    /// Number of entries that differ (modified, added, removed, renamed, errors).
    pub fn changed(&self) -> u32 {
        self.modified + self.added + self.removed + self.renamed + self.errors
    }

    fn add(&mut self, o: &DirStats) {
        self.files = self.files.saturating_add(o.files);
        self.modified = self.modified.saturating_add(o.modified);
        self.added = self.added.saturating_add(o.added);
        self.removed = self.removed.saturating_add(o.removed);
        self.renamed = self.renamed.saturating_add(o.renamed);
        self.errors = self.errors.saturating_add(o.errors);
        self.pending = self.pending.saturating_add(o.pending);
        self.lines_added = self.lines_added.saturating_add(o.lines_added);
        self.lines_removed = self.lines_removed.saturating_add(o.lines_removed);
    }

    fn sub(&mut self, o: &DirStats) {
        self.files = self.files.saturating_sub(o.files);
        self.modified = self.modified.saturating_sub(o.modified);
        self.added = self.added.saturating_sub(o.added);
        self.removed = self.removed.saturating_sub(o.removed);
        self.renamed = self.renamed.saturating_sub(o.renamed);
        self.errors = self.errors.saturating_sub(o.errors);
        self.pending = self.pending.saturating_sub(o.pending);
        self.lines_added = self.lines_added.saturating_sub(o.lines_added);
        self.lines_removed = self.lines_removed.saturating_sub(o.lines_removed);
    }
}

#[derive(Clone, Debug)]
pub struct Node {
    pub parent: Option<NodeId>,
    /// Sorted: directories first, then by name (case-insensitive natural-ish order).
    pub children: Vec<NodeId>,
    pub name: String,
    /// Full relative path ("" for root).
    pub path: String,
    pub entries: [Option<Entry>; 3],
    pub status: Status,
    /// Bit i set => pane i differs from the reference pane (2-way: ref = 0, bit 1 used;
    /// 3-way: ref = 1 (base), bits 0 and 2 used).
    pub diff_mask: u8,
    /// For directories: aggregate over all descendants (files only). For files: counts of 1.
    pub stats: DirStats,
    /// Line stats for modified text files (None until computed or not applicable).
    pub lines: Option<DiffStats>,
    /// Directory known identical by tree id; children not loaded yet (see `expand_lazy`).
    pub lazy: bool,
    pub rename_from: Option<String>,
    /// 0..=100
    pub similarity: u8,
    pub error: Option<String>,
}

impl Node {
    pub fn is_dir(&self) -> bool {
        self.entries.iter().flatten().any(|e| e.kind == crate::EntryKind::Dir)
    }
}

/// How the children of a directory are classified.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Mode {
    /// The directory exists in all panes: compare children.
    #[default]
    Normal,
    /// The directory exists only in some panes: every descendant gets this status and mask,
    /// nothing is content-compared.
    OneSided(Status, u8),
}

/// Private per-node bookkeeping, parallel to `CompareTree::nodes`.
#[derive(Clone, Copy, Debug, Default)]
struct Meta {
    /// The node's own contribution to its and its ancestors' stats.
    own: DirStats,
    /// Directory present in all panes: its status is derived from its stats.
    dynamic: bool,
    /// Mode its children were (or will be) classified with.
    child_mode: Mode,
}

#[derive(Debug, Default)]
pub struct CompareTree {
    pub nodes: Vec<Node>,
    pub panes: usize,
    meta: Vec<Meta>,
}

impl CompareTree {
    pub const ROOT: NodeId = 0;
    pub fn node(&self, id: NodeId) -> &Node {
        &self.nodes[id as usize]
    }

    /// Node by relative path ("" = root). Names are matched exactly first, then
    /// case-insensitively.
    pub fn find(&self, path: &str) -> Option<NodeId> {
        if self.nodes.is_empty() {
            return None;
        }
        let mut cur = Self::ROOT;
        for comp in path.split('/').filter(|c| !c.is_empty()) {
            let children = &self.node(cur).children;
            cur = children
                .iter()
                .copied()
                .find(|&c| self.node(c).name == comp)
                .or_else(|| {
                    children.iter().copied().find(|&c| self.node(c).name.eq_ignore_ascii_case(comp))
                })?;
        }
        Some(cur)
    }

    /// Relative path of `id` in pane `pane` (names can differ in case between panes when
    /// names are compared case-insensitively). None if the node does not exist in that pane.
    pub fn pane_path(&self, id: NodeId, pane: usize) -> Option<String> {
        let mut parts = Vec::new();
        let mut cur = id;
        while let Some(parent) = self.node(cur).parent {
            parts.push(self.node(cur).entries.get(pane)?.as_ref()?.name.as_str());
            cur = parent;
        }
        parts.reverse();
        Some(parts.join("/"))
    }

    /// Add `add` and remove `sub` from the stats of `from` and all its ancestors, OR `mask`
    /// into their diff masks, and re-derive the status of dynamic directories on the way.
    fn propagate(&mut self, from: NodeId, add: &DirStats, sub: &DirStats, mask: u8) {
        let mut cur = Some(from);
        while let Some(id) = cur {
            let i = id as usize;
            let node = &mut self.nodes[i];
            node.stats.sub(sub);
            node.stats.add(add);
            node.diff_mask |= mask;
            if self.meta[i].dynamic {
                node.status = dir_status(&node.stats);
            }
            cur = node.parent;
        }
    }

    /// Set the own contribution of `id` and propagate the difference.
    fn set_own(&mut self, id: NodeId, own: DirStats, mask: u8) {
        let old = std::mem::replace(&mut self.meta[id as usize].own, own);
        self.propagate(id, &own, &old, mask);
    }

    /// Recompute the diff masks of the ancestors of `id` from their children (used when a
    /// change may have cleared a bit, e.g. on refresh).
    fn recompute_masks(&mut self, id: NodeId) {
        let mut cur = self.node(id).parent;
        while let Some(pid) = cur {
            if self.meta[pid as usize].dynamic {
                let mask = self
                    .node(pid)
                    .children
                    .iter()
                    .map(|&c| self.node(c))
                    .filter(|c| c.status.is_different())
                    .fold(0u8, |m, c| m | c.diff_mask);
                self.nodes[pid as usize].diff_mask = mask;
            }
            cur = self.node(pid).parent;
        }
    }
}

/// Status of a directory that exists in all panes, from its aggregate stats.
fn dir_status(stats: &DirStats) -> Status {
    if stats.changed() > 0 {
        Status::Modified
    } else if stats.pending > 0 {
        Status::Pending
    } else {
        Status::Same
    }
}

/// Own contribution of a non-directory node with the given status.
fn file_own(status: Status, lines: Option<DiffStats>) -> DirStats {
    let mut s = DirStats { files: 1, ..Default::default() };
    match status {
        Status::Pending => s.pending = 1,
        Status::Modified | Status::TypeChanged => s.modified = 1,
        Status::Added => s.added = 1,
        Status::Removed => s.removed = 1,
        Status::Renamed => s.renamed = 1,
        Status::Error => s.errors = 1,
        Status::Same | Status::SameFiltered | Status::DodgySame | Status::RenamedAway => {}
    }
    if let Some(l) = lines {
        s.lines_added = l.added.into();
        s.lines_removed = l.removed.into();
    }
    s
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Progress {
    pub dirs_scanned: u64,
    pub entries_seen: u64,
    pub files_compared: u64,
    pub bytes_read: u64,
    pub elapsed: Duration,
    pub done: bool,
}

/// Phase of a session. Each phase starts when all tasks of the previous one are finished.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Walk,
    Renames,
    LineStats,
    Done,
}

/// A running (or finished) comparison. Dropping it cancels outstanding work.
pub struct CompareSession {
    inner: Arc<Inner>,
}

/// State shared by the session and its tasks.
struct Inner {
    sources: Vec<SharedSource>,
    opts: CompareOptions,
    panes: usize,
    /// Reference pane: 0 for 2-way, 1 (base) for 3-way.
    reference: usize,
    /// All sources have tree ids (identical subtrees can be skipped).
    tree_ids: bool,
    tree: RwLock<CompareTree>,
    version: AtomicU64,
    cancelled: AtomicBool,
    dirs_scanned: AtomicU64,
    entries_seen: AtomicU64,
    files_compared: AtomicU64,
    bytes_read: AtomicU64,
    start: Instant,
    /// Lock order: `phase` before `elapsed` (`on_idle` sets `elapsed` while holding `phase`).
    /// Never take `phase` while holding `elapsed`, and never take `tree` while holding either.
    elapsed: Mutex<Option<Duration>>,
    /// Number of spawned tasks not yet finished.
    outstanding: AtomicUsize,
    phase: Mutex<Phase>,
    done_cv: Condvar,
    structure_done: AtomicBool,
}

/// The shared worker pool: oversubscribed (2× cores) because most work waits on I/O.
fn pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
        rayon::ThreadPoolBuilder::new()
            .num_threads((cores * 2).clamp(2, 128))
            .thread_name(|i| format!("fastdiff-tree-{i}"))
            // Task bodies catch panics themselves; never abort the process.
            .panic_handler(|_| {})
            .build()
            .expect("cannot start the tree compare thread pool")
    })
}

/// Decrements the outstanding task count when a task ends (also on panic).
struct TaskGuard(Arc<Inner>);

impl Drop for TaskGuard {
    fn drop(&mut self) {
        if self.0.outstanding.fetch_sub(1, AtomicOrdering::AcqRel) == 1 {
            Inner::on_idle(&self.0);
        }
    }
}

/// A directory to list and merge.
struct DirJob {
    node: NodeId,
    /// Display path of the node.
    path: String,
    /// Path of the directory in each pane where it exists as a directory.
    paths: [Option<String>; 3],
    mode: Mode,
    /// The node's own stats contain `pending = 1` that is cleared once it is listed.
    count_pending: bool,
}

/// What to do with a new child after it is inserted.
enum Next {
    Nothing,
    Scan { path: String, paths: [Option<String>; 3], mode: Mode },
    Content { paths: [Option<String>; 3], entries: Box<[Option<Entry>; 3]> },
}

/// Result of comparing one pane against the reference pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pair {
    Same,
    /// Same by size(+mtime) only.
    Dodgy,
    /// Equal under the text options.
    Filtered,
    Diff,
    /// Content must be read to decide.
    Need,
}

/// Classification of a node from its entries.
struct Classified {
    status: Status,
    mask: u8,
    own: DirStats,
    lazy: bool,
    dynamic: bool,
    /// Walk the children with this mode.
    scan: Option<Mode>,
    need_content: bool,
}

impl Inner {
    fn bump(&self) {
        self.version.fetch_add(1, AtomicOrdering::Release);
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(AtomicOrdering::Relaxed)
    }

    /// Run `f` on the pool, tracked by the outstanding counter. Panics in `f` are caught.
    fn spawn(self: &Arc<Self>, f: impl FnOnce(&Arc<Inner>) + Send + 'static) {
        self.outstanding.fetch_add(1, AtomicOrdering::AcqRel);
        let inner = Arc::clone(self);
        pool().spawn(move || {
            let guard = TaskGuard(inner);
            if !guard.0.is_cancelled() {
                let _ = panic::catch_unwind(AssertUnwindSafe(|| f(&guard.0)));
            }
        });
    }

    /// Called when the outstanding task count drops to zero: start the next phase.
    fn on_idle(self: &Arc<Self>) {
        let mut phase = self.phase.lock();
        loop {
            if self.outstanding.load(AtomicOrdering::Acquire) != 0 {
                return;
            }
            let cancelled = self.is_cancelled();
            match *phase {
                Phase::Walk => {
                    self.structure_done.store(true, AtomicOrdering::Release);
                    self.bump();
                    *phase = Phase::Renames;
                    if self.opts.detect_renames && self.panes == 2 && !cancelled {
                        self.spawn(|inner| inner.detect_renames());
                        return;
                    }
                }
                Phase::Renames => {
                    *phase = Phase::LineStats;
                    if self.opts.line_stats && self.panes == 2 && !cancelled {
                        self.spawn(|inner| inner.compute_line_stats());
                        return;
                    }
                }
                Phase::LineStats => {
                    *phase = Phase::Done;
                    // Nested on purpose (`phase`, then `elapsed`): whoever sees `Done` then finds
                    // the final time in `elapsed`. See the lock order on `Inner::elapsed`.
                    *self.elapsed.lock() = Some(self.start.elapsed());
                }
                Phase::Done => {
                    self.bump();
                    self.done_cv.notify_all();
                    return;
                }
            }
        }
    }

    // ---------------------------------------------------------------------------------------
    // Classification

    /// Compare one non-directory entry against the reference entry without reading content.
    fn quick_pair(&self, r: &Entry, o: &Entry) -> Pair {
        let text = matches!(self.opts.level, CompareLevel::Content) && self.opts.text.is_some();
        if let (Some(a), Some(b)) = (r.id, o.id) {
            return if a == b {
                Pair::Same
            } else if text && r.kind == EntryKind::File {
                Pair::Need
            } else {
                Pair::Diff
            };
        }
        match r.kind {
            EntryKind::File => {}
            EntryKind::Symlink => {
                return match (&r.link_target, &o.link_target) {
                    (Some(a), Some(b)) if a == b => Pair::Same,
                    (Some(_), Some(_)) => Pair::Diff,
                    _ => Pair::Dodgy,
                };
            }
            EntryKind::Submodule | EntryKind::Other | EntryKind::Dir => return Pair::Dodgy,
        }
        let (Some(sa), Some(sb)) = (r.size, o.size) else {
            return Pair::Need;
        };
        if sa == 0 && sb == 0 {
            return Pair::Same;
        }
        match self.opts.level {
            CompareLevel::Size if sa == sb => Pair::Dodgy,
            CompareLevel::Size => Pair::Diff,
            CompareLevel::SizeMtime { .. } if sa != sb => Pair::Diff,
            CompareLevel::SizeMtime { tolerance_ns } => match (r.mtime_ns, o.mtime_ns) {
                (Some(a), Some(b)) if a.abs_diff(b) <= tolerance_ns.unsigned_abs() => Pair::Dodgy,
                _ => Pair::Need,
            },
            CompareLevel::Content if sa != sb && !text => Pair::Diff,
            CompareLevel::Content => Pair::Need,
        }
    }

    /// Combine per-pane results into a status and diff mask.
    fn combine(&self, res: &[Option<Pair>; 3]) -> (Status, u8) {
        let mut mask = 0u8;
        let (mut filtered, mut dodgy) = (false, false);
        for (p, r) in res.iter().enumerate() {
            match r {
                Some(Pair::Diff) => mask |= 1 << p,
                Some(Pair::Filtered) => filtered = true,
                Some(Pair::Dodgy) => dodgy = true,
                _ => {}
            }
        }
        let status = if mask != 0 {
            Status::Modified
        } else if filtered {
            Status::SameFiltered
        } else if dodgy {
            Status::DodgySame
        } else {
            Status::Same
        };
        (status, mask)
    }

    fn classify(&self, entries: &[Option<Entry>; 3], mode: Mode) -> Classified {
        let n = self.panes;
        let r = self.reference;
        let any_dir = entries.iter().flatten().any(|e| e.kind == EntryKind::Dir);
        let mut c = Classified {
            status: Status::Same,
            mask: 0,
            own: DirStats::default(),
            lazy: false,
            dynamic: false,
            scan: None,
            need_content: false,
        };

        let one_sided = |c: &mut Classified, status: Status, mask: u8| {
            c.status = status;
            c.mask = mask;
            if any_dir {
                c.scan = Some(Mode::OneSided(status, mask));
            } else {
                c.own = file_own(status, None);
            }
        };

        if let Mode::OneSided(status, mask) = mode {
            one_sided(&mut c, status, mask);
            return c;
        }

        let first_kind = entries.iter().flatten().map(|e| e.kind).next();
        let ref_kind = entries[r].as_ref().map(|e| e.kind).or(first_kind);
        if entries.iter().flatten().any(|e| Some(e.kind) != ref_kind) {
            c.status = Status::TypeChanged;
            for (p, e) in entries.iter().enumerate().take(n) {
                if p != r && e.as_ref().is_none_or(|e| Some(e.kind) != ref_kind) {
                    c.mask |= 1 << p;
                }
            }
            c.own = file_own(Status::TypeChanged, None);
            if any_dir {
                let side =
                    if ref_kind == Some(EntryKind::Dir) { Status::Removed } else { Status::Added };
                c.scan = Some(Mode::OneSided(side, c.mask));
            }
            return c;
        }

        let Some(re) = entries[r].as_ref() else {
            let mask = (0..n).filter(|&p| entries[p].is_some()).fold(0, |m, p| m | 1 << p);
            one_sided(&mut c, Status::Added, mask);
            return c;
        };
        let missing = (0..n).filter(|&p| entries[p].is_none()).fold(0u8, |m, p| m | 1 << p);
        if missing != 0 {
            one_sided(&mut c, Status::Removed, missing);
            return c;
        }

        if any_dir {
            c.dynamic = true;
            let ids: Vec<Option<ContentId>> = entries.iter().take(n).map(|e| e.as_ref().and_then(|e| e.id)).collect();
            if self.tree_ids && ids.iter().all(|i| i.is_some() && *i == ids[0]) {
                c.lazy = true;
                c.status = Status::Same;
            } else {
                c.status = Status::Pending;
                c.own.pending = 1;
                c.scan = Some(Mode::Normal);
            }
            return c;
        }

        let mut res = [None; 3];
        for (p, e) in entries.iter().enumerate().take(n) {
            if p == r {
                continue;
            }
            let Some(e) = e.as_ref() else { continue };
            match self.quick_pair(re, e) {
                Pair::Need => c.need_content = true,
                x => res[p] = Some(x),
            }
        }
        if c.need_content {
            c.status = Status::Pending;
        } else {
            (c.status, c.mask) = self.combine(&res);
        }
        c.own = file_own(c.status, None);
        c
    }

    // ---------------------------------------------------------------------------------------
    // Directory walk

    /// List all panes of a directory in parallel.
    fn list_all(&self, paths: &[Option<String>; 3]) -> [Option<io::Result<Vec<Entry>>>; 3] {
        let list = |i: usize| paths[i].as_deref().map(|p| self.sources[i].list(p));
        let (a, (b, c)) = rayon::join(|| list(0), || rayon::join(|| list(1), || list(2)));
        [a, b, c]
    }

    fn scan_dir(self: &Arc<Self>, job: DirJob) {
        let listings = self.list_all(&job.paths);
        self.dirs_scanned.fetch_add(1, AtomicOrdering::Relaxed);

        let mut lists: [Vec<Entry>; 3] = Default::default();
        let mut errors = Vec::new();
        for (i, l) in listings.into_iter().enumerate() {
            match l {
                Some(Ok(v)) => lists[i] = v,
                Some(Err(e)) => errors.push(format!("{}: {e}", self.sources[i].label())),
                None => {}
            }
        }
        if !errors.is_empty() {
            let mut tree = self.tree.write();
            let node = &mut tree.nodes[job.node as usize];
            node.status = Status::Error;
            node.error = Some(errors.join("; "));
            node.lazy = false;
            tree.meta[job.node as usize].dynamic = false;
            let mut own = tree.meta[job.node as usize].own;
            if job.count_pending {
                own.pending = own.pending.saturating_sub(1);
            }
            own.errors = 1;
            tree.set_own(job.node, own, 0);
            drop(tree);
            self.bump();
            return;
        }
        let seen: usize = lists.iter().map(Vec::len).sum();
        self.entries_seen.fetch_add(seen as u64, AtomicOrdering::Relaxed);

        // Merge-join by (optionally case-folded) name.
        let rows = self.merge_rows(lists);

        // Build children outside the lock.
        let mut children: Vec<(Node, Meta, Next)> = Vec::with_capacity(rows.len());
        for entries in rows {
            let Some(name) = entries[self.reference]
                .as_ref()
                .or_else(|| entries.iter().flatten().next())
                .map(|e| e.name.clone())
            else {
                continue;
            };
            let path = join(&job.path, &name);
            let is_dir = entries.iter().flatten().any(|e| e.kind == EntryKind::Dir);
            if self.opts.filter.is_excluded(&path, &name, is_dir) {
                continue;
            }
            let c = self.classify(&entries, job.mode);
            let child_paths = |kind: Option<EntryKind>| -> [Option<String>; 3] {
                std::array::from_fn(|i| {
                    let e = entries[i].as_ref()?;
                    if kind.is_some_and(|k| e.kind != k) {
                        return None;
                    }
                    Some(join(job.paths[i].as_deref()?, &e.name))
                })
            };
            let next = if let Some(mode) = c.scan {
                Next::Scan { path: path.clone(), paths: child_paths(Some(EntryKind::Dir)), mode }
            } else if c.need_content {
                Next::Content { paths: child_paths(None), entries: Box::new(entries.clone()) }
            } else {
                Next::Nothing
            };
            let meta = Meta { own: c.own, dynamic: c.dynamic, child_mode: c.scan.unwrap_or_default() };
            let node = Node {
                parent: Some(job.node),
                children: Vec::new(),
                name,
                path,
                entries,
                status: c.status,
                diff_mask: c.mask,
                stats: c.own,
                lines: None,
                lazy: c.lazy,
                rename_from: None,
                similarity: 0,
                error: None,
            };
            children.push((node, meta, next));
        }
        children.sort_by(|a, b| {
            b.0.is_dir().cmp(&a.0.is_dir()).then_with(|| natural_cmp(&a.0.name, &b.0.name))
        });

        // Insert in one batch.
        let mut sum = DirStats::default();
        let mut mask = 0u8;
        let mut follow = Vec::new();
        {
            let mut tree = self.tree.write();
            let base = tree.nodes.len() as NodeId;
            let mut ids = Vec::with_capacity(children.len());
            for (k, (node, meta, next)) in children.into_iter().enumerate() {
                let id = base + k as NodeId;
                sum.add(&meta.own);
                if node.status.is_different() {
                    mask |= node.diff_mask;
                }
                ids.push(id);
                tree.nodes.push(node);
                tree.meta.push(meta);
                match next {
                    Next::Nothing => {}
                    other => follow.push((id, other)),
                }
            }
            let parent = &mut tree.nodes[job.node as usize];
            parent.children = ids;
            parent.lazy = false;
            let mut sub = DirStats::default();
            if job.count_pending {
                sub.pending = 1;
                let own = &mut tree.meta[job.node as usize].own;
                own.pending = own.pending.saturating_sub(1);
            }
            tree.propagate(job.node, &sum, &sub, mask);
        }
        self.bump();

        // Follow-up work: content compares first (cheap to queue), then subdirectories.
        for (id, next) in follow {
            match next {
                Next::Content { paths, entries } => {
                    self.spawn(move |inner| inner.compare_file(id, paths, *entries));
                }
                Next::Scan { path, paths, mode } => {
                    let job = DirJob { node: id, path, paths, mode, count_pending: mode == Mode::Normal };
                    self.spawn(move |inner| inner.scan_dir(job));
                }
                Next::Nothing => {}
            }
        }
    }

    /// Join the listings of all panes by name into rows of per-pane entries.
    fn merge_rows(&self, lists: [Vec<Entry>; 3]) -> Vec<[Option<Entry>; 3]> {
        let fold = self.opts.ignore_case_names;
        let mut all: Vec<(Option<String>, usize, Entry)> = lists
            .into_iter()
            .enumerate()
            .flat_map(|(i, l)| l.into_iter().map(move |e| (fold.then(|| e.name.to_lowercase()), i, e)))
            .collect();
        all.sort_unstable_by(|a, b| {
            let ka = a.0.as_deref().unwrap_or(&a.2.name);
            let kb = b.0.as_deref().unwrap_or(&b.2.name);
            ka.cmp(kb).then(a.1.cmp(&b.1)).then_with(|| a.2.name.cmp(&b.2.name))
        });

        let mut rows: Vec<[Option<Entry>; 3]> = Vec::with_capacity(all.len());
        let mut group_start = 0usize;
        let mut group_key: Option<String> = None;
        for (k, pane, e) in all {
            let k = k.unwrap_or_else(|| e.name.clone());
            if group_key.as_deref() != Some(k.as_str()) {
                group_start = rows.len();
                group_key = Some(k);
            }
            // Same key twice in one pane (e.g. "A" and "a" with case folding): new row.
            match rows[group_start..].iter_mut().find(|r| r[pane].is_none()) {
                Some(row) => row[pane] = Some(e),
                None => {
                    let mut row: [Option<Entry>; 3] = Default::default();
                    row[pane] = Some(e);
                    rows.push(row);
                }
            }
        }
        rows
    }

    // ---------------------------------------------------------------------------------------
    // File compare

    /// Content-compare a pending file node against the reference pane and store the result.
    fn compare_file(&self, id: NodeId, paths: [Option<String>; 3], entries: [Option<Entry>; 3]) {
        let (status, mask, error) = self.compare_entries(&paths, &entries);
        if self.is_cancelled() {
            return;
        }
        self.files_compared.fetch_add(1, AtomicOrdering::Relaxed);
        {
            let mut tree = self.tree.write();
            let node = &mut tree.nodes[id as usize];
            node.status = status;
            node.diff_mask = mask;
            node.error = error;
            tree.set_own(id, file_own(status, None), if status.is_different() { mask } else { 0 });
        }
        self.bump();
    }

    /// Compare all panes of a file whose entries all exist and have the same kind.
    fn compare_entries(
        &self,
        paths: &[Option<String>; 3],
        entries: &[Option<Entry>; 3],
    ) -> (Status, u8, Option<String>) {
        let r = self.reference;
        let mut res = [None; 3];
        for p in 0..self.panes {
            if p == r {
                continue;
            }
            let (Some(re), Some(pe), Some(rp), Some(pp)) =
                (&entries[r], &entries[p], &paths[r], &paths[p])
            else {
                continue;
            };
            let pair = match self.quick_pair(re, pe) {
                Pair::Need => match self.content_pair(r, rp, re, p, pp, pe) {
                    Ok(x) => x,
                    Err(e) => {
                        let label = if e.kind() == io::ErrorKind::Interrupted {
                            String::from("cancelled")
                        } else {
                            e.to_string()
                        };
                        return (Status::Error, 0, Some(label));
                    }
                },
                x => x,
            };
            res[p] = Some(pair);
        }
        let (status, mask) = self.combine(&res);
        (status, mask, None)
    }

    /// Read and compare the content of pane `a` and pane `b`.
    fn content_pair(
        &self,
        a: usize,
        pa: &str,
        ea: &Entry,
        b: usize,
        pb: &str,
        eb: &Entry,
    ) -> io::Result<Pair> {
        let max = self.opts.max_text_size;
        let text = match self.opts.level {
            CompareLevel::Content => self.opts.text.as_ref(),
            _ => None,
        };
        let small = |e: &Entry| e.size.is_none_or(|s| s <= max);
        if let Some(t) = text
            && small(ea)
            && small(eb)
        {
            let x = self.sources[a].read(pa)?;
            let y = self.sources[b].read(pb)?;
            self.bytes_read.fetch_add((x.len() + y.len()) as u64, AtomicOrdering::Relaxed);
            if x == y {
                return Ok(Pair::Same);
            }
            if x.len() as u64 > max || y.len() as u64 > max || looks_binary(&x) || looks_binary(&y)
            {
                return Ok(Pair::Diff);
            }
            let eq = panic::catch_unwind(AssertUnwindSafe(|| bytes_equal_under_options(&x, &y, t)))
                .map_err(|_| io::Error::other("text compare failed"))?;
            return Ok(if eq { Pair::Filtered } else { Pair::Diff });
        }
        if let (Some(x), Some(y)) = (ea.id, eb.id)
            && x != y
        {
            return Ok(Pair::Diff);
        }
        if let (Some(x), Some(y)) = (ea.size, eb.size)
            && x != y
        {
            return Ok(Pair::Diff);
        }
        let mut ra = self.sources[a].open(pa)?;
        let mut rb = self.sources[b].open(pb)?;
        Ok(if self.stream_equal(&mut *ra, &mut *rb)? { Pair::Same } else { Pair::Diff })
    }

    /// Chunked byte compare with early exit. Returns `Interrupted` when cancelled.
    fn stream_equal(&self, a: &mut dyn Read, b: &mut dyn Read) -> io::Result<bool> {
        thread_local! {
            static BUFS: RefCell<(Vec<u8>, Vec<u8>)> = RefCell::new((vec![0; CHUNK], vec![0; CHUNK]));
        }
        BUFS.with(|cell| {
            let (ba, bb) = &mut *cell.borrow_mut();
            loop {
                if self.is_cancelled() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                let na = read_full(a, ba)?;
                let nb = read_full(b, bb)?;
                self.bytes_read.fetch_add((na + nb) as u64, AtomicOrdering::Relaxed);
                if na != nb || ba[..na] != bb[..nb] {
                    return Ok(false);
                }
                if na < CHUNK {
                    return Ok(true);
                }
            }
        })
    }

    // ---------------------------------------------------------------------------------------
    // Renames

    fn detect_renames(self: &Arc<Self>) {
        let (added, removed) = {
            let tree = self.tree.read();
            let mut added = Vec::new();
            let mut removed = Vec::new();
            for (i, n) in tree.nodes.iter().enumerate() {
                let id = i as NodeId;
                let (list, pane) = match n.status {
                    Status::Added => (&mut added, 1),
                    Status::Removed => (&mut removed, 0),
                    _ => continue,
                };
                let Some(e) = n.entries[pane].as_ref().filter(|e| e.kind == EntryKind::File) else {
                    continue;
                };
                let Some(path) = tree.pane_path(id, pane) else { continue };
                list.push(Cand { id, pane, path, entry: e.clone() });
            }
            (added, removed)
        };
        if added.is_empty() || removed.is_empty() {
            return;
        }
        let mut finder = RenameFinder { inner: self, added, removed, matched: Vec::new() };
        finder.exact_by_id();
        if !self.is_cancelled() {
            finder.exact_by_hash();
        }
        if !self.is_cancelled() {
            finder.similar();
        }
        if self.is_cancelled() || finder.matched.is_empty() {
            return;
        }
        let matched = std::mem::take(&mut finder.matched);
        let mut tree = self.tree.write();
        for (a, r, sim) in matched {
            let from = tree.node(r).path.clone();
            let to = &mut tree.nodes[a as usize];
            to.status = Status::Renamed;
            to.rename_from = Some(from);
            to.similarity = sim;
            let mask = to.diff_mask;
            tree.set_own(a, file_own(Status::Renamed, None), mask);
            tree.nodes[r as usize].status = Status::RenamedAway;
            tree.set_own(r, file_own(Status::RenamedAway, None), 0);
        }
        drop(tree);
        self.bump();
    }

    // ---------------------------------------------------------------------------------------
    // Line stats

    fn compute_line_stats(self: &Arc<Self>) {
        // (node, old path in pane 0, new path in pane 1); a missing side counts as empty, so
        // added and removed files report their full line count like `git diff --stat`.
        type Job = (NodeId, Option<String>, Option<String>);
        let jobs: Vec<Job> = {
            let tree = self.tree.read();
            let max = self.opts.max_text_size;
            let small = |e: &Entry| e.kind == EntryKind::File && e.size.is_none_or(|s| s <= max);
            tree.nodes
                .iter()
                .enumerate()
                .filter_map(|(i, n)| {
                    let id = i as NodeId;
                    match n.status {
                        Status::Modified => {
                            let (old, new) = (n.entries[0].as_ref()?, n.entries[1].as_ref()?);
                            (small(old) && small(new))
                                .then(|| (id, tree.pane_path(id, 0), tree.pane_path(id, 1)))
                        }
                        Status::Renamed if n.similarity < 100 => {
                            let old_id = tree.find(n.rename_from.as_deref()?)?;
                            let old = tree.node(old_id).entries[0].as_ref()?;
                            let new = n.entries[1].as_ref()?;
                            (small(old) && small(new))
                                .then(|| (id, tree.pane_path(old_id, 0), tree.pane_path(id, 1)))
                        }
                        Status::Added => {
                            let new = n.entries[1].as_ref()?;
                            small(new).then(|| (id, None, tree.pane_path(id, 1)))
                        }
                        Status::Removed => {
                            let old = n.entries[0].as_ref()?;
                            small(old).then(|| (id, tree.pane_path(id, 0), None))
                        }
                        _ => None,
                    }
                })
                .collect()
        };
        for batch in jobs.chunks(LINE_STATS_BATCH) {
            if self.is_cancelled() {
                return;
            }
            let results: Vec<(NodeId, DiffStats)> = batch
                .par_iter()
                .filter_map(|(id, a, b)| {
                    if self.is_cancelled() {
                        return None;
                    }
                    Some((*id, self.line_stats_for(a.as_deref(), b.as_deref())?))
                })
                .collect();
            if results.is_empty() {
                continue;
            }
            let mut tree = self.tree.write();
            for (id, lines) in results {
                let node = &mut tree.nodes[id as usize];
                node.lines = Some(lines);
                let mut own = tree.meta[id as usize].own;
                own.lines_added = lines.added.into();
                own.lines_removed = lines.removed.into();
                tree.set_own(id, own, 0);
            }
            drop(tree);
            self.bump();
        }
    }

    /// Line diff stats of pane 0 path `a` vs pane 1 path `b` (None = empty side); None for
    /// binary/unreadable files.
    fn line_stats_for(&self, a: Option<&str>, b: Option<&str>) -> Option<DiffStats> {
        let read = |pane: usize, p: Option<&str>| -> Option<Vec<u8>> {
            match p {
                Some(p) => self.sources[pane].read(p).ok(),
                None => Some(Vec::new()),
            }
        };
        let x = read(0, a)?;
        let y = read(1, b)?;
        let max = self.opts.max_text_size;
        if x.len() as u64 > max || y.len() as u64 > max || looks_binary(&x) || looks_binary(&y) {
            return None;
        }
        self.bytes_read.fetch_add((x.len() + y.len()) as u64, AtomicOrdering::Relaxed);
        panic::catch_unwind(AssertUnwindSafe(|| {
            let ta = TextFile::from_bytes(x);
            let tb = TextFile::from_bytes(y);
            if ta.is_binary() || tb.is_binary() {
                return None;
            }
            if a.is_none() || b.is_none() {
                // One side empty: no diff needed.
                let changes = u32::from(ta.line_count() + tb.line_count() > 0);
                return Some(DiffStats { added: tb.line_count(), removed: ta.line_count(), changes });
            }
            Some(diff_texts(&ta, &tb, &DiffOptions::default()).stats)
        }))
        .ok()
        .flatten()
    }

    // ---------------------------------------------------------------------------------------
    // Refresh

    /// Re-list the parent of a file node in every pane and re-compare the node.
    fn refresh_file(&self, id: NodeId) {
        let (parent_paths, names, mode) = {
            let tree = self.tree.read();
            let node = tree.node(id);
            let Some(parent) = node.parent else { return };
            let parent_paths: [Option<String>; 3] =
                std::array::from_fn(|i| if i < self.panes { tree.pane_path(parent, i) } else { None });
            let names: [String; 3] = std::array::from_fn(|i| {
                node.entries[i].as_ref().map_or_else(|| node.name.clone(), |e| e.name.clone())
            });
            (parent_paths, names, tree.meta[parent as usize].child_mode)
        };

        let mut entries: [Option<Entry>; 3] = Default::default();
        let mut errors = Vec::new();
        for i in 0..self.panes {
            let Some(dir) = parent_paths[i].as_deref() else { continue };
            match self.sources[i].list(dir) {
                Ok(list) => {
                    let want = &names[i];
                    entries[i] = list
                        .into_iter()
                        .filter(|e| {
                            &e.name == want
                                || (self.opts.ignore_case_names && e.name.to_lowercase() == want.to_lowercase())
                        })
                        .min_by_key(|e| &e.name != want);
                }
                Err(e) => errors.push(format!("{}: {e}", self.sources[i].label())),
            }
        }

        let mut lines = None;
        let (status, mask, error) = if !errors.is_empty() {
            (Status::Error, 0, Some(errors.join("; ")))
        } else if entries.iter().all(Option::is_none) {
            (Status::Error, 0, Some("no longer exists".to_string()))
        } else {
            let c = self.classify(&entries, mode);
            if c.need_content {
                let paths: [Option<String>; 3] = std::array::from_fn(|i| {
                    let e = entries[i].as_ref()?;
                    Some(join(parent_paths[i].as_deref()?, &e.name))
                });
                self.compare_entries(&paths, &entries)
            } else {
                (c.status, c.mask, None)
            }
        };
        if status == Status::Modified && self.opts.line_stats && self.panes == 2 {
            let p0 = entries[0].as_ref().zip(parent_paths[0].as_deref()).map(|(e, d)| join(d, &e.name));
            let p1 = entries[1].as_ref().zip(parent_paths[1].as_deref()).map(|(e, d)| join(d, &e.name));
            let small = |e: &Option<Entry>| {
                e.as_ref().is_some_and(|e| e.kind == EntryKind::File && e.size.is_none_or(|s| s <= self.opts.max_text_size))
            };
            if let (Some(a), Some(b)) = (p0, p1)
                && small(&entries[0])
                && small(&entries[1])
            {
                lines = self.line_stats_for(Some(&a), Some(&b));
            }
        }
        if self.is_cancelled() {
            return;
        }

        let mut tree = self.tree.write();
        let node = &mut tree.nodes[id as usize];
        node.entries = entries;
        node.status = status;
        node.diff_mask = mask;
        node.error = error;
        node.lines = lines;
        node.rename_from = None;
        node.similarity = 0;
        tree.set_own(id, file_own(status, lines), if status.is_different() { mask } else { 0 });
        tree.recompute_masks(id);
        drop(tree);
        self.bump();
    }
}

/// A rename candidate: an added or removed file.
struct Cand {
    id: NodeId,
    pane: usize,
    path: String,
    entry: Entry,
}

/// Matches added and removed files; results go to `matched` as (added, removed, similarity).
struct RenameFinder<'a> {
    inner: &'a Arc<Inner>,
    added: Vec<Cand>,
    removed: Vec<Cand>,
    matched: Vec<(NodeId, NodeId, u8)>,
}

impl RenameFinder<'_> {
    /// Record matches (indices into `added`/`removed`) and drop the matched candidates.
    fn take(&mut self, pairs: Vec<(usize, usize, u8)>) {
        let mut drop_a = HashSet::new();
        let mut drop_r = HashSet::new();
        for (a, r, sim) in pairs {
            self.matched.push((self.added[a].id, self.removed[r].id, sim));
            drop_a.insert(a);
            drop_r.insert(r);
        }
        let mut i = 0;
        self.added.retain(|_| {
            i += 1;
            !drop_a.contains(&(i - 1))
        });
        let mut j = 0;
        self.removed.retain(|_| {
            j += 1;
            !drop_r.contains(&(j - 1))
        });
    }

    /// Greedy one-to-one assignment of exact matches grouped by key, preferring same names.
    fn match_by_key<K: std::hash::Hash + Eq>(
        &mut self,
        akeys: Vec<Option<K>>,
        rkeys: Vec<Option<K>>,
    ) {
        let mut by_key: HashMap<K, Vec<usize>> = HashMap::new();
        for (r, k) in rkeys.into_iter().enumerate() {
            if let Some(k) = k {
                by_key.entry(k).or_default().push(r);
            }
        }
        let mut pairs = Vec::new();
        for (a, k) in akeys.into_iter().enumerate() {
            let Some(list) = k.and_then(|k| by_key.get_mut(&k)) else { continue };
            if list.is_empty() {
                continue;
            }
            let name = &self.added[a].entry.name;
            let pos = list.iter().position(|&r| &self.removed[r].entry.name == name).unwrap_or(0);
            pairs.push((a, list.swap_remove(pos), 100));
        }
        self.take(pairs);
    }

    /// Exact renames by content id (both sides have ids).
    fn exact_by_id(&mut self) {
        let akeys = self.added.iter().map(|c| c.entry.id).collect();
        let rkeys = self.removed.iter().map(|c| c.entry.id).collect();
        self.match_by_key::<ContentId>(akeys, rkeys);
    }

    /// Exact renames by size + xxh3-128 of the content. Only files whose size occurs on the
    /// other side (or is unknown) are hashed; empty files never match.
    fn exact_by_hash(&mut self) {
        if self.added.is_empty() || self.removed.is_empty() {
            return;
        }
        let sizes = |v: &[Cand]| -> (HashSet<u64>, bool) {
            let known = v.iter().filter_map(|c| c.entry.size).collect();
            (known, v.iter().any(|c| c.entry.size.is_none()))
        };
        let (asizes, a_unknown) = sizes(&self.added);
        let (rsizes, r_unknown) = sizes(&self.removed);
        let inner = self.inner;
        let hash_list = |v: &[Cand], other: &HashSet<u64>, other_unknown: bool| -> Vec<Option<(u64, u128)>> {
            v.par_iter()
                .map(|c| {
                    if inner.is_cancelled() || c.entry.size == Some(0) {
                        return None;
                    }
                    if let Some(s) = c.entry.size
                        && !other_unknown
                        && !other.contains(&s)
                    {
                        return None;
                    }
                    let (len, h) = inner.hash_file(c.pane, &c.path).ok()?;
                    (len > 0).then_some((len, h))
                })
                .collect()
        };
        let akeys = hash_list(&self.added, &rsizes, r_unknown);
        let rkeys = hash_list(&self.removed, &asizes, a_unknown);
        self.match_by_key(akeys, rkeys);
    }

    /// Similarity renames for text files: share of equal lines (multiset of line hashes).
    fn similar(&mut self) {
        let inner = self.inner;
        let max = inner.opts.max_text_size;
        let eligible = |c: &Cand| c.entry.size.is_none_or(|s| s > 0 && s <= max);
        let a_idx: Vec<usize> = (0..self.added.len()).filter(|&i| eligible(&self.added[i])).collect();
        let r_idx: Vec<usize> = (0..self.removed.len()).filter(|&i| eligible(&self.removed[i])).collect();
        if a_idx.is_empty() || r_idx.is_empty() {
            return;
        }
        // Too many pairs: only compare files with the same extension, and only in groups
        // that stay within the budget.
        let same_ext_only = a_idx.len().saturating_mul(r_idx.len()) > MAX_SIMILARITY_PAIRS;
        let (a_idx, r_idx) = if same_ext_only {
            let mut ga: HashMap<&str, Vec<usize>> = HashMap::new();
            let mut gr: HashMap<&str, Vec<usize>> = HashMap::new();
            for &a in &a_idx {
                ga.entry(extension(&self.added[a].entry.name)).or_default().push(a);
            }
            for &r in &r_idx {
                gr.entry(extension(&self.removed[r].entry.name)).or_default().push(r);
            }
            let mut budget = MAX_SIMILARITY_PAIRS;
            let (mut ka, mut kr) = (Vec::new(), Vec::new());
            for (ext, la) in &ga {
                let Some(lr) = gr.get(ext) else { continue };
                let cost = la.len().saturating_mul(lr.len());
                if cost <= budget {
                    budget -= cost;
                    ka.extend_from_slice(la);
                    kr.extend_from_slice(lr);
                }
            }
            (ka, kr)
        } else {
            (a_idx, r_idx)
        };
        if a_idx.is_empty() || r_idx.is_empty() {
            return;
        }

        let sig = |c: &Cand| -> Option<Vec<u64>> {
            if inner.is_cancelled() {
                return None;
            }
            let data = inner.sources[c.pane].read(&c.path).ok()?;
            inner.bytes_read.fetch_add(data.len() as u64, AtomicOrdering::Relaxed);
            line_signature(&data, max)
        };
        let asig: Vec<(usize, Vec<u64>)> =
            a_idx.par_iter().filter_map(|&a| Some((a, sig(&self.added[a])?))).collect();
        let rsig: Vec<(usize, Vec<u64>)> =
            r_idx.par_iter().filter_map(|&r| Some((r, sig(&self.removed[r])?))).collect();
        if inner.is_cancelled() {
            return;
        }

        let added = &self.added;
        let removed = &self.removed;
        // (similarity, same extension, same name, added, removed)
        let mut scored: Vec<(u8, bool, bool, usize, usize)> = asig
            .par_iter()
            .flat_map_iter(|(a, sa)| {
                let an = &added[*a].entry.name;
                rsig.iter().filter_map(move |(r, sr)| {
                    let rn = &removed[*r].entry.name;
                    let same_ext = extension(an) == extension(rn);
                    if same_ext_only && !same_ext {
                        return None;
                    }
                    let sim = similarity(sa, sr);
                    (sim >= MIN_SIMILARITY).then_some((sim, same_ext, an == rn, *a, *r))
                })
            })
            .collect();
        scored.sort_unstable_by(|x, y| (y.0, y.1, y.2).cmp(&(x.0, x.1, x.2)).then((x.3, x.4).cmp(&(y.3, y.4))));
        let mut used_a = HashSet::new();
        let mut used_r = HashSet::new();
        let mut pairs = Vec::new();
        for (sim, _, _, a, r) in scored {
            if used_a.contains(&a) || used_r.contains(&r) {
                continue;
            }
            used_a.insert(a);
            used_r.insert(r);
            pairs.push((a, r, sim.min(99)));
        }
        self.take(pairs);
    }
}

impl Inner {
    /// Stream a file through xxh3-128. Returns (length, hash).
    fn hash_file(&self, pane: usize, path: &str) -> io::Result<(u64, u128)> {
        let mut rd = self.sources[pane].open(path)?;
        let mut h = xxhash_rust::xxh3::Xxh3::new();
        let mut buf = vec![0u8; 64 * 1024];
        let mut len = 0u64;
        loop {
            if self.is_cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let n = read_full(&mut *rd, &mut buf)?;
            h.update(&buf[..n]);
            len += n as u64;
            if n < buf.len() {
                break;
            }
        }
        self.bytes_read.fetch_add(len, AtomicOrdering::Relaxed);
        Ok((len, h.digest128()))
    }
}

/// Sorted hashes of the non-blank lines (whitespace-trimmed); None for binary or empty files.
fn line_signature(data: &[u8], max: u64) -> Option<Vec<u64>> {
    if data.len() as u64 > max || looks_binary(data) {
        return None;
    }
    let mut v: Vec<u64> = data
        .split(|&b| b == b'\n')
        .map(<[u8]>::trim_ascii)
        .filter(|l| !l.is_empty())
        .map(xxhash_rust::xxh3::xxh3_64)
        .collect();
    if v.is_empty() {
        return None;
    }
    v.sort_unstable();
    Some(v)
}

/// Percentage of common lines (multiset intersection) relative to the larger file.
fn similarity(a: &[u64], b: &[u64]) -> u8 {
    let (la, lb) = (a.len(), b.len());
    let big = la.max(lb);
    if big == 0 || la.min(lb) * 100 < big * MIN_SIMILARITY as usize {
        return 0;
    }
    let (mut i, mut j, mut common) = (0, 0, 0usize);
    while i < la && j < lb {
        match a[i].cmp(&b[j]) {
            Ordering::Less => i += 1,
            Ordering::Greater => j += 1,
            Ordering::Equal => {
                common += 1;
                i += 1;
                j += 1;
            }
        }
    }
    (common * 100 / big) as u8
}

fn extension(name: &str) -> &str {
    match name.rfind('.') {
        Some(0) | None => "",
        Some(i) => &name[i + 1..],
    }
}

/// Binary sniff: a NUL byte in the first 8000 bytes.
fn looks_binary(data: &[u8]) -> bool {
    data[..data.len().min(BINARY_SNIFF)].contains(&0)
}

/// Read until `buf` is full or EOF. Returns the number of bytes read.
fn read_full(r: &mut dyn Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// Case-insensitive natural order: digit runs compare by numeric value ("a2" < "a10").
/// Ties are broken by plain byte order, so the order is total.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    let (mut i, mut j) = (0, 0);
    while i < ab.len() && j < bb.len() {
        if ab[i].is_ascii_digit() && bb[j].is_ascii_digit() {
            let si = i;
            while i < ab.len() && ab[i].is_ascii_digit() {
                i += 1;
            }
            let sj = j;
            while j < bb.len() && bb[j].is_ascii_digit() {
                j += 1;
            }
            let da = trim_zeros(&ab[si..i]);
            let db = trim_zeros(&bb[sj..j]);
            let ord = da.len().cmp(&db.len()).then_with(|| da.cmp(db));
            if ord != Ordering::Equal {
                return ord;
            }
            continue;
        }
        // Compare one char case-insensitively (ASCII fast path).
        let (ca, la) = next_char(&a[i..]);
        let (cb, lb) = next_char(&b[j..]);
        let ord = ca.cmp(&cb);
        if ord != Ordering::Equal {
            return ord;
        }
        i += la;
        j += lb;
    }
    (ab.len() - i).cmp(&(bb.len() - j)).then_with(|| a.cmp(b))
}

fn trim_zeros(d: &[u8]) -> &[u8] {
    let k = d.iter().position(|&c| c != b'0').unwrap_or(d.len());
    &d[k..]
}

/// First char of `s`, lowercased, and its byte length.
fn next_char(s: &str) -> (char, usize) {
    let c = s.chars().next().unwrap_or('\0');
    let lc = if c.is_ascii() { c.to_ascii_lowercase() } else { c.to_lowercase().next().unwrap_or(c) };
    (lc, c.len_utf8().max(1))
}

impl CompareSession {
    /// 2 or 3 sources. For 3 panes, sources[1] is the base.
    pub fn start(sources: Vec<SharedSource>, opts: CompareOptions) -> Arc<Self> {
        let panes = sources.len();
        let reference = if panes == 3 { 1 } else { 0 };
        let tree_ids = !sources.is_empty() && sources.iter().all(|s| s.has_tree_ids());
        let valid = (2..=3).contains(&panes);

        let root_entry = |_| Entry {
            name: String::new(),
            kind: EntryKind::Dir,
            size: None,
            mtime_ns: None,
            id: None,
            mode: 0,
            link_target: None,
        };
        let entries: [Option<Entry>; 3] = std::array::from_fn(|i| (i < panes).then(|| root_entry(i)));
        let own = DirStats { pending: u32::from(valid), errors: u32::from(!valid), ..Default::default() };
        let root = Node {
            parent: None,
            children: Vec::new(),
            name: String::new(),
            path: String::new(),
            entries,
            status: if valid { Status::Pending } else { Status::Error },
            diff_mask: 0,
            stats: own,
            lines: None,
            lazy: false,
            rename_from: None,
            similarity: 0,
            error: (!valid).then(|| format!("need 2 or 3 sources, got {panes}")),
        };
        let tree = CompareTree {
            nodes: vec![root],
            panes,
            meta: vec![Meta { own, dynamic: valid, child_mode: Mode::Normal }],
        };

        let inner = Arc::new(Inner {
            sources,
            opts,
            panes,
            reference,
            tree_ids,
            tree: RwLock::new(tree),
            version: AtomicU64::new(1),
            cancelled: AtomicBool::new(false),
            dirs_scanned: AtomicU64::new(0),
            entries_seen: AtomicU64::new(0),
            files_compared: AtomicU64::new(0),
            bytes_read: AtomicU64::new(0),
            start: Instant::now(),
            elapsed: Mutex::new(None),
            outstanding: AtomicUsize::new(0),
            phase: Mutex::new(Phase::Walk),
            done_cv: Condvar::new(),
            structure_done: AtomicBool::new(false),
        });

        if valid {
            let paths: [Option<String>; 3] = std::array::from_fn(|i| (i < panes).then(String::new));
            let job = DirJob { node: CompareTree::ROOT, path: String::new(), paths, mode: Mode::Normal, count_pending: true };
            inner.spawn(move |inner| inner.scan_dir(job));
        } else {
            inner.structure_done.store(true, AtomicOrdering::Release);
            *inner.phase.lock() = Phase::Done;
            *inner.elapsed.lock() = Some(Duration::ZERO);
        }
        Arc::new(Self { inner })
    }

    pub fn sources(&self) -> &[SharedSource] {
        &self.inner.sources
    }

    pub fn options(&self) -> &CompareOptions {
        &self.inner.opts
    }

    /// Increments whenever the tree or progress changes.
    pub fn version(&self) -> u64 {
        self.inner.version.load(AtomicOrdering::Acquire)
    }

    pub fn tree(&self) -> parking_lot::RwLockReadGuard<'_, CompareTree> {
        self.inner.tree.read()
    }

    pub fn progress(&self) -> Progress {
        let i = &self.inner;
        // Its own statement, so the `elapsed` guard is gone before `is_done()` takes `phase`
        // (inside the struct literal it lived to the end and deadlocked with `on_idle`).
        let elapsed = i.elapsed.lock().unwrap_or_else(|| i.start.elapsed());
        Progress {
            dirs_scanned: i.dirs_scanned.load(AtomicOrdering::Relaxed),
            entries_seen: i.entries_seen.load(AtomicOrdering::Relaxed),
            files_compared: i.files_compared.load(AtomicOrdering::Relaxed),
            bytes_read: i.bytes_read.load(AtomicOrdering::Relaxed),
            elapsed,
            done: self.is_done(),
        }
    }

    /// Everything finished: walk, content compares, renames and line stats (and any
    /// `expand_lazy`/`refresh_node` work started since).
    pub fn is_done(&self) -> bool {
        *self.inner.phase.lock() == Phase::Done && self.inner.outstanding.load(AtomicOrdering::Acquire) == 0
    }

    /// The structure walk and all content compares are finished (renames and line stats
    /// may still be running). Statuses other than `Renamed`/`RenamedAway` are final.
    pub fn structure_done(&self) -> bool {
        self.inner.structure_done.load(AtomicOrdering::Acquire)
    }

    /// True if `cancel` was called (or the session dropped).
    pub fn is_cancelled(&self) -> bool {
        self.inner.is_cancelled()
    }

    pub fn cancel(&self) {
        self.inner.cancelled.store(true, AtomicOrdering::Relaxed);
        self.inner.bump();
    }

    /// Load the children of a lazy (identical) directory node in the background.
    pub fn expand_lazy(self: &Arc<Self>, node: NodeId) {
        let job = {
            let mut tree = self.inner.tree.write();
            let Some(n) = tree.nodes.get_mut(node as usize) else { return };
            if !n.lazy {
                return;
            }
            n.lazy = false;
            let path = n.path.clone();
            let paths: [Option<String>; 3] = std::array::from_fn(|i| {
                if i < self.inner.panes { tree.pane_path(node, i) } else { None }
            });
            DirJob { node, path, paths, mode: Mode::Normal, count_pending: false }
        };
        self.inner.spawn(move |inner| inner.scan_dir(job));
    }

    /// Re-compare a single file node (e.g. after it changed on disk). Directories are not
    /// refreshed (lazy ones are expanded). Rename information of the node is cleared.
    pub fn refresh_node(self: &Arc<Self>, node: NodeId) {
        let (is_dir, lazy) = {
            let tree = self.inner.tree.read();
            let Some(n) = tree.nodes.get(node as usize) else { return };
            (n.is_dir(), n.lazy)
        };
        if is_dir {
            if lazy {
                self.expand_lazy(node);
            }
            return;
        }
        self.inner.spawn(move |inner| inner.refresh_file(node));
    }

    /// Block until done (CLI / tests).
    pub fn wait(&self) {
        let mut phase = self.inner.phase.lock();
        while !(*phase == Phase::Done && self.inner.outstanding.load(AtomicOrdering::Acquire) == 0) {
            self.inner.done_cv.wait(&mut phase);
        }
    }
}

impl Drop for CompareSession {
    fn drop(&mut self) {
        self.inner.cancelled.store(true, AtomicOrdering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_order() {
        let mut v = vec!["b10", "B2", "a", "b1", "A1", "b02"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, ["a", "A1", "b1", "B2", "b02", "b10"]);
    }

    #[test]
    fn similarity_counts_multiset() {
        assert_eq!(similarity(&[1, 2, 3, 4], &[1, 2, 3, 4]), 100);
        assert_eq!(similarity(&[1, 2, 3, 4], &[1, 2, 5, 6]), 50);
        assert_eq!(similarity(&[1, 1, 2], &[1, 2, 2]), 66);
        assert_eq!(similarity(&[1], &[1, 2, 3]), 0);
    }
}
