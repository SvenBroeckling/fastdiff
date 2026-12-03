//! Two-way line diff.

use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::hash::{BuildHasherDefault, Hasher};
use std::ops::Range;

use imara_diff::{Algorithm, Diff, IndentHeuristic, IndentLevel, Token};

use crate::text::{LineEnd, is_binary_bytes};
use crate::{DiffOptions, TextFile, WhitespaceMode};

/// Kind of a two-way [`Chunk`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChunkKind {
    /// Same lines on both sides (under the options).
    Equal,
    /// Lines only in `b`.
    Insert,
    /// Lines only in `a`.
    Delete,
    /// Lines of `a` replaced by lines of `b`.
    Replace,
}

/// A run of lines. `a` and `b` are line ranges in the two files. Chunks cover both files
/// completely and in order (Equal chunks included).
///
/// Equal chunks without `ignored_diff` always have `a.len() == b.len()`. Equal chunks with
/// `ignored_diff` may differ in length when `ignore_blank_lines` hides a blank-only change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chunk {
    /// What happened to the lines.
    pub kind: ChunkKind,
    /// Line range in file `a`.
    pub a: Range<u32>,
    /// Line range in file `b`.
    pub b: Range<u32>,
    /// Lines differ only by whitespace/EOL/case/filters (ignored per options). Such chunks are
    /// reported with kind Equal *and* this flag set, so the UI can tint them faintly.
    pub ignored_diff: bool,
}

/// Line counts of a diff.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiffStats {
    /// Lines in Insert and Replace chunks on the `b` side.
    pub added: u32,
    /// Lines in Delete and Replace chunks on the `a` side.
    pub removed: u32,
    /// Number of non-Equal chunks.
    pub changes: u32,
}

/// Result of [`diff_texts`].
#[derive(Clone, Debug, Default)]
pub struct FileDiff {
    /// Chunks covering both files in order.
    pub chunks: Vec<Chunk>,
    /// Totals over `chunks`.
    pub stats: DiffStats,
}

impl FileDiff {
    /// Byte-identical (after decoding), regardless of options.
    ///
    /// Line text, line terminators and the presence of a final newline all count; the
    /// encoding and BOM do not. Two binary files compare by their raw-byte hash.
    pub fn identical(&self) -> bool {
        self.chunks
            .iter()
            .all(|c| c.kind == ChunkKind::Equal && !c.ignored_diff)
    }
    /// No changes under the given options (may still have ignored_diff chunks).
    pub fn equal_under_options(&self) -> bool {
        self.stats.changes == 0
    }
    /// Indices into `chunks` of all non-Equal chunks.
    pub fn change_indices(&self) -> impl Iterator<Item = usize> + '_ {
        self.chunks
            .iter()
            .enumerate()
            .filter(|(_, c)| c.kind != ChunkKind::Equal)
            .map(|(i, _)| i)
    }
}

/// Line normalization per [`DiffOptions`]. Produces the comparison key of a line.
pub(crate) struct Normalizer<'o> {
    opts: &'o DiffOptions,
    /// No text transformation at all: keys are the raw line text.
    identity: bool,
}

impl<'o> Normalizer<'o> {
    pub(crate) fn new(opts: &'o DiffOptions) -> Self {
        let identity = opts.whitespace == WhitespaceMode::Exact
            && !opts.ignore_case
            && opts.filters.is_empty();
        Self { opts, identity }
    }

    /// True if equal keys imply byte-equal lines (text and terminator).
    pub(crate) fn keys_are_raw(&self) -> bool {
        self.identity && !self.opts.ignore_eol
    }

    /// Normalized text of a line (terminator excluded).
    pub(crate) fn text<'a>(&self, line: &'a str) -> Cow<'a, str> {
        if self.identity {
            return Cow::Borrowed(line);
        }
        let mut cur = Cow::Borrowed(line);
        for re in &self.opts.filters {
            let replaced = match re.replace_all(&cur, "") {
                Cow::Owned(s) => Some(s),
                Cow::Borrowed(_) => None,
            };
            if let Some(s) = replaced {
                cur = Cow::Owned(s);
            }
        }
        cur = match self.opts.whitespace {
            WhitespaceMode::Exact => cur,
            WhitespaceMode::Trailing => trim_end_cow(cur),
            WhitespaceMode::Change => collapse_whitespace(trim_end_cow(cur)),
            WhitespaceMode::All => remove_whitespace(cur),
        };
        if self.opts.ignore_case && cur.chars().any(|c| c.is_uppercase()) {
            cur = Cow::Owned(cur.to_lowercase());
        }
        cur
    }

    /// Terminator tag included in the key (0 when EOLs are ignored).
    #[inline]
    fn eol_tag(&self, end: LineEnd) -> u8 {
        if self.opts.ignore_eol { 0 } else { end as u8 }
    }

    /// Comparison key of line `i` of `t`.
    #[inline]
    pub(crate) fn key<'a>(&self, t: &'a TextFile, i: u32) -> (Cow<'a, str>, u8) {
        (self.text(t.line(i)), self.eol_tag(t.line_end(i)))
    }

    /// Lines `i` of `a` and `j` of `b` are equal under the options.
    #[inline]
    pub(crate) fn same(&self, a: &TextFile, i: u32, b: &TextFile, j: u32) -> bool {
        if self.eol_tag(a.line_end(i)) != self.eol_tag(b.line_end(j)) {
            return false;
        }
        if self.identity {
            a.line(i) == b.line(j)
        } else {
            self.text(a.line(i)) == self.text(b.line(j))
        }
    }

    /// The line is blank (empty after normalization, ignoring whitespace).
    pub(crate) fn is_blank(&self, line: &str) -> bool {
        line.trim().is_empty() || self.text(line).trim().is_empty()
    }
}

fn trim_end_cow(c: Cow<'_, str>) -> Cow<'_, str> {
    match c {
        Cow::Borrowed(s) => Cow::Borrowed(s.trim_end()),
        Cow::Owned(mut s) => {
            let len = s.trim_end().len();
            s.truncate(len);
            Cow::Owned(s)
        }
    }
}

/// Replace every run of whitespace by a single space (`diff -b`).
fn collapse_whitespace(c: Cow<'_, str>) -> Cow<'_, str> {
    let needs_work = {
        let mut prev_ws = false;
        c.chars().any(|ch| {
            let ws = ch.is_whitespace();
            let bad = ws && (prev_ws || ch != ' ');
            prev_ws = ws;
            bad
        })
    };
    if !needs_work {
        return c;
    }
    let mut out = String::with_capacity(c.len());
    let mut prev_ws = false;
    for ch in c.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
            }
            prev_ws = true;
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    Cow::Owned(out)
}

fn remove_whitespace(c: Cow<'_, str>) -> Cow<'_, str> {
    if !c.chars().any(char::is_whitespace) {
        return c;
    }
    Cow::Owned(c.chars().filter(|ch| !ch.is_whitespace()).collect())
}

/// Builds the chunk list, merging adjacent compatible Equal chunks and tallying stats.
struct ChunkBuilder {
    chunks: Vec<Chunk>,
    stats: DiffStats,
}

impl ChunkBuilder {
    fn push(&mut self, kind: ChunkKind, a: Range<u32>, b: Range<u32>, ignored_diff: bool) {
        if a.is_empty() && b.is_empty() {
            return;
        }
        if kind == ChunkKind::Equal
            && let Some(last) = self.chunks.last_mut()
            && last.kind == ChunkKind::Equal
            && last.ignored_diff == ignored_diff
            && last.a.len() == last.b.len()
            && a.len() == b.len()
        {
            last.a.end = a.end;
            last.b.end = b.end;
            return;
        }
        if kind != ChunkKind::Equal {
            self.stats.changes += 1;
            self.stats.added += b.len() as u32;
            self.stats.removed += a.len() as u32;
        }
        self.chunks.push(Chunk {
            kind,
            a,
            b,
            ignored_diff,
        });
    }

    /// An equal-under-options run: split into byte-equal and ignored-difference parts.
    fn push_equal(
        &mut self,
        ta: &TextFile,
        tb: &TextFile,
        a: Range<u32>,
        b: Range<u32>,
        raw: bool,
    ) {
        debug_assert_eq!(a.len(), b.len());
        if raw {
            self.push(ChunkKind::Equal, a, b, false);
            return;
        }
        let off = b.start as i64 - a.start as i64;
        let mut run_start = a.start;
        let mut run_ignored = false;
        for i in a.clone() {
            let j = (i as i64 + off) as u32;
            let ignored = ta.line(i) != tb.line(j) || ta.line_end(i) != tb.line_end(j);
            if ignored != run_ignored && i > run_start {
                let bs = (run_start as i64 + off) as u32;
                self.push(ChunkKind::Equal, run_start..i, bs..j, run_ignored);
                run_start = i;
            }
            run_ignored = ignored;
        }
        let bs = (run_start as i64 + off) as u32;
        self.push(ChunkKind::Equal, run_start..a.end, bs..b.end, run_ignored);
    }

    fn finish(self) -> FileDiff {
        FileDiff {
            chunks: self.chunks,
            stats: self.stats,
        }
    }
}

/// Line diff with imara-diff Histogram on interned (normalized per options) lines.
/// Trims common prefix/suffix first. Must handle 1M-line inputs in well under a second.
///
/// Binary files have no lines: two binary files with equal content give an empty diff,
/// otherwise a single `Replace` chunk covering both (possibly empty) sides is returned.
pub fn diff_texts(a: &TextFile, b: &TextFile, opts: &DiffOptions) -> FileDiff {
    let (na, nb) = (a.line_count(), b.line_count());
    if a.is_binary() || b.is_binary() {
        let mut builder = ChunkBuilder {
            chunks: Vec::new(),
            stats: DiffStats::default(),
        };
        let same = a.binary_hash() == b.binary_hash() && a.byte_len() == b.byte_len();
        if !same {
            let chunk = Chunk {
                kind: ChunkKind::Replace,
                a: 0..na,
                b: 0..nb,
                ignored_diff: false,
            };
            builder.stats = DiffStats {
                added: nb,
                removed: na,
                changes: 1,
            };
            builder.chunks.push(chunk);
        }
        return builder.finish();
    }

    let norm = Normalizer::new(opts);
    let raw = norm.keys_are_raw();

    // Common prefix / suffix under the options.
    let mut prefix = 0;
    while prefix < na && prefix < nb && norm.same(a, prefix, b, prefix) {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < na - prefix
        && suffix < nb - prefix
        && norm.same(a, na - 1 - suffix, b, nb - 1 - suffix)
    {
        suffix += 1;
    }
    let (a_end, b_end) = (na - suffix, nb - suffix);

    let mut builder = ChunkBuilder {
        chunks: Vec::new(),
        stats: DiffStats::default(),
    };
    builder.push_equal(a, b, 0..prefix, 0..prefix, raw);

    if prefix < a_end || prefix < b_end {
        let hunks = middle_hunks(a, b, &norm, prefix..a_end, prefix..b_end);
        let (mut pa, mut pb) = (prefix, prefix);
        for (ha, hb) in hunks {
            builder.push_equal(a, b, pa..ha.start, pb..hb.start, raw);
            let kind = match (ha.is_empty(), hb.is_empty()) {
                (true, _) => ChunkKind::Insert,
                (_, true) => ChunkKind::Delete,
                _ => ChunkKind::Replace,
            };
            let blank_only = opts.ignore_blank_lines
                && ha.clone().all(|i| norm.is_blank(a.line(i)))
                && hb.clone().all(|i| norm.is_blank(b.line(i)));
            if blank_only {
                builder.push(ChunkKind::Equal, ha.clone(), hb.clone(), true);
            } else {
                builder.push(kind, ha.clone(), hb.clone(), false);
            }
            pa = ha.end;
            pb = hb.end;
        }
        builder.push_equal(a, b, pa..a_end, pb..b_end, raw);
    }

    builder.push_equal(a, b, a_end..na, b_end..nb, raw);
    builder.finish()
}

/// Run Histogram on the (non-trivial) middle part. Returns absolute line ranges of the
/// changed hunks, in order.
fn middle_hunks(
    a: &TextFile,
    b: &TextFile,
    norm: &Normalizer<'_>,
    ra: Range<u32>,
    rb: Range<u32>,
) -> Vec<(Range<u32>, Range<u32>)> {
    if ra.is_empty() || rb.is_empty() {
        return vec![(ra, rb)];
    }
    // Hashing (and normalizing) is the bulk of the work; do both files in parallel when big.
    let (ka, kb) = if ra.len() + rb.len() >= PARALLEL_MIN_LINES {
        std::thread::scope(|s| {
            let ha = s.spawn(|| hashed_keys(a, norm, ra.clone()));
            let kb = hashed_keys(b, norm, rb.clone());
            // A panic in the worker can only come from a bug; propagate it.
            let ka = ha.join().unwrap_or_else(|e| std::panic::resume_unwind(e));
            (ka, kb)
        })
    } else {
        (
            hashed_keys(a, norm, ra.clone()),
            hashed_keys(b, norm, rb.clone()),
        )
    };
    let mut interner = LineInterner::with_capacity(ka.len() + kb.len());
    let before: Vec<Token> = ka.into_iter().map(|k| interner.intern(k)).collect();
    let after: Vec<Token> = kb.into_iter().map(|k| interner.intern(k)).collect();
    let keys = &interner.keys;

    let mut diff = Diff::default();
    diff.compute_with(Algorithm::Histogram, &before, &after, keys.len() as u32);
    diff.postprocess_with(
        &before,
        &after,
        IndentHeuristic::new(|tok: Token| {
            IndentLevel::for_ascii_line(keys[tok.0 as usize].0.as_bytes().iter().copied(), 8)
        }),
    );
    diff.hunks()
        .map(|h| {
            (
                ra.start + h.before.start..ra.start + h.before.end,
                rb.start + h.after.start..rb.start + h.after.end,
            )
        })
        .collect()
}

/// Above this many lines in the diffed middle, both files are hashed on two threads.
const PARALLEL_MIN_LINES: usize = 100_000;

/// A line key with its precomputed hash.
type Key<'a> = (Cow<'a, str>, u8);

fn hashed_keys<'a>(t: &'a TextFile, norm: &Normalizer<'_>, r: Range<u32>) -> Vec<(u64, Key<'a>)> {
    r.map(|i| {
        let key = norm.key(t, i);
        let h = xxhash_rust::xxh3::xxh3_64_with_seed(key.0.as_bytes(), key.1 as u64);
        (h, key)
    })
    .collect()
}

/// Hasher for keys that already are good 64-bit hashes.
#[derive(Default)]
struct IdHasher(u64);

impl Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.rotate_left(8) ^ b as u64;
        }
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = n;
    }
}

/// Interns line keys by their precomputed hash. On a hash hit the keys are compared, and
/// genuine collisions go to a slower exact map, so interning is always exact.
struct LineInterner<'a> {
    by_hash: HashMap<u64, u32, BuildHasherDefault<IdHasher>>,
    collided: HashMap<Key<'a>, u32>,
    keys: Vec<Key<'a>>,
}

impl<'a> LineInterner<'a> {
    fn with_capacity(n: usize) -> Self {
        Self {
            by_hash: HashMap::with_capacity_and_hasher(n, BuildHasherDefault::default()),
            collided: HashMap::new(),
            keys: Vec::with_capacity(n),
        }
    }

    fn intern(&mut self, (hash, key): (u64, Key<'a>)) -> Token {
        let next = self.keys.len() as u32;
        let id = match self.by_hash.entry(hash) {
            Entry::Vacant(v) => {
                v.insert(next);
                self.keys.push(key);
                next
            }
            Entry::Occupied(o) if self.keys[*o.get() as usize] == key => *o.get(),
            Entry::Occupied(_) => match self.collided.entry(key) {
                Entry::Occupied(o) => *o.get(),
                Entry::Vacant(v) => {
                    self.keys.push(v.key().clone());
                    v.insert(next);
                    next
                }
            },
        };
        Token(id)
    }
}

/// Compare two byte buffers for equality under the options (used by directory compare
/// for files whose bytes differ). Fast path: returns false quickly for binary data.
///
/// With `ignore_blank_lines`, the files are equal when their non-blank lines are equal
/// under the options.
pub fn bytes_equal_under_options(a: &[u8], b: &[u8], opts: &DiffOptions) -> bool {
    if a == b {
        return true;
    }
    if is_binary_bytes(a) || is_binary_bytes(b) {
        return false;
    }
    let ta = TextFile::from_bytes(a.to_vec());
    let tb = TextFile::from_bytes(b.to_vec());
    let norm = Normalizer::new(opts);
    let keep = |t: &TextFile, i: u32| !opts.ignore_blank_lines || !norm.is_blank(t.line(i));
    let mut ia = (0..ta.line_count()).filter(|&i| keep(&ta, i));
    let mut ib = (0..tb.line_count()).filter(|&i| keep(&tb, i));
    loop {
        match (ia.next(), ib.next()) {
            (None, None) => return true,
            (Some(i), Some(j)) if norm.same(&ta, i, &tb, j) => {}
            _ => return false,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use regex::Regex;

    fn tf(s: &str) -> TextFile {
        TextFile::from_bytes(s.as_bytes().to_vec())
    }

    fn opts() -> DiffOptions {
        DiffOptions::default()
    }

    fn chunk(kind: ChunkKind, a: Range<u32>, b: Range<u32>) -> Chunk {
        Chunk {
            kind,
            a,
            b,
            ignored_diff: false,
        }
    }

    /// Chunks cover both files contiguously; Equal chunks are equal under options and,
    /// unless flagged, byte-equal; applying them to `a` yields `b`.
    pub(crate) fn check_invariants(a: &TextFile, b: &TextFile, d: &FileDiff, o: &DiffOptions) {
        let norm = Normalizer::new(o);
        let (mut pa, mut pb) = (0, 0);
        let mut out: Vec<&str> = Vec::new();
        for c in &d.chunks {
            assert_eq!(c.a.start, pa, "{:?}", d.chunks);
            assert_eq!(c.b.start, pb, "{:?}", d.chunks);
            assert!(!(c.a.is_empty() && c.b.is_empty()));
            match c.kind {
                ChunkKind::Equal if !c.ignored_diff => {
                    assert_eq!(c.a.len(), c.b.len());
                    for (i, j) in c.a.clone().zip(c.b.clone()) {
                        assert_eq!(a.line(i), b.line(j));
                        assert_eq!(a.line_end(i), b.line_end(j));
                        out.push(a.line(i));
                    }
                }
                ChunkKind::Equal => {
                    if c.a.len() == c.b.len() {
                        for (i, j) in c.a.clone().zip(c.b.clone()) {
                            assert!(norm.same(a, i, b, j));
                        }
                    }
                    out.extend(c.b.clone().map(|j| b.line(j)));
                }
                ChunkKind::Insert => {
                    assert!(c.a.is_empty() && !c.b.is_empty());
                    out.extend(c.b.clone().map(|j| b.line(j)));
                }
                ChunkKind::Delete => assert!(!c.a.is_empty() && c.b.is_empty()),
                ChunkKind::Replace => {
                    assert!(!c.a.is_empty() && !c.b.is_empty());
                    out.extend(c.b.clone().map(|j| b.line(j)));
                }
            }
            pa = c.a.end;
            pb = c.b.end;
        }
        assert_eq!(pa, a.line_count());
        assert_eq!(pb, b.line_count());
        let expected: Vec<&str> = (0..b.line_count()).map(|j| b.line(j)).collect();
        assert_eq!(out, expected);
        let changes = d
            .chunks
            .iter()
            .filter(|c| c.kind != ChunkKind::Equal)
            .count();
        assert_eq!(d.stats.changes as usize, changes);
    }

    #[test]
    fn identical_files() {
        let a = tf("a\nb\nc\n");
        let d = diff_texts(&a, &tf("a\nb\nc\n"), &opts());
        assert_eq!(d.chunks, vec![chunk(ChunkKind::Equal, 0..3, 0..3)]);
        assert!(d.identical());
        assert!(d.equal_under_options());
        assert_eq!(d.stats, DiffStats::default());
    }

    #[test]
    fn empty_files() {
        let d = diff_texts(&TextFile::empty(), &TextFile::empty(), &opts());
        assert!(d.chunks.is_empty());
        assert!(d.identical());
        let d = diff_texts(&TextFile::empty(), &tf("x\ny\n"), &opts());
        assert_eq!(d.chunks, vec![chunk(ChunkKind::Insert, 0..0, 0..2)]);
        assert_eq!(
            d.stats,
            DiffStats {
                added: 2,
                removed: 0,
                changes: 1
            }
        );
        let d = diff_texts(&tf("x\n"), &TextFile::empty(), &opts());
        assert_eq!(d.chunks, vec![chunk(ChunkKind::Delete, 0..1, 0..0)]);
    }

    #[test]
    fn simple_replace_insert_delete() {
        let a = tf("1\n2\n3\n4\n5\n");
        let b = tf("1\nX\n3\n4\nnew\n5\n");
        let d = diff_texts(&a, &b, &opts());
        check_invariants(&a, &b, &d, &opts());
        assert_eq!(
            d.chunks,
            vec![
                chunk(ChunkKind::Equal, 0..1, 0..1),
                chunk(ChunkKind::Replace, 1..2, 1..2),
                chunk(ChunkKind::Equal, 2..4, 2..4),
                chunk(ChunkKind::Insert, 4..4, 4..5),
                chunk(ChunkKind::Equal, 4..5, 5..6),
            ]
        );
        assert_eq!(
            d.stats,
            DiffStats {
                added: 2,
                removed: 1,
                changes: 2
            }
        );
        assert_eq!(d.change_indices().collect::<Vec<_>>(), vec![1, 3]);
    }

    #[test]
    fn eol_differences() {
        let a = tf("a\nb\n");
        let b = tf("a\r\nb\r\n");
        let d = diff_texts(&a, &b, &opts());
        assert!(!d.equal_under_options());
        check_invariants(&a, &b, &d, &opts());
        let o = DiffOptions {
            ignore_eol: true,
            ..opts()
        };
        let d = diff_texts(&a, &b, &o);
        assert!(d.equal_under_options());
        assert!(!d.identical());
        assert_eq!(
            d.chunks,
            vec![Chunk {
                kind: ChunkKind::Equal,
                a: 0..2,
                b: 0..2,
                ignored_diff: true
            }]
        );
    }

    #[test]
    fn missing_final_newline() {
        let a = tf("a\nb\n");
        let b = tf("a\nb");
        let d = diff_texts(&a, &b, &opts());
        assert_eq!(
            d.chunks,
            vec![
                chunk(ChunkKind::Equal, 0..1, 0..1),
                chunk(ChunkKind::Replace, 1..2, 1..2)
            ]
        );
        let o = DiffOptions {
            ignore_eol: true,
            ..opts()
        };
        let d = diff_texts(&a, &b, &o);
        assert!(d.equal_under_options() && !d.identical());
        assert!(d.chunks[1].ignored_diff);
    }

    #[test]
    fn whitespace_modes() {
        let a = tf("x\nfoo  bar\t\nbaz\n");
        let b = tf("x\nfoo bar\nb a z\n");
        let exact = diff_texts(&a, &b, &opts());
        assert_eq!(exact.stats.changes, 1);

        let o = DiffOptions {
            whitespace: WhitespaceMode::Trailing,
            ..opts()
        };
        let d = diff_texts(&a, &b, &o);
        assert_eq!(d.stats.changes, 1);
        check_invariants(&a, &b, &d, &o);

        let o = DiffOptions {
            whitespace: WhitespaceMode::Change,
            ..opts()
        };
        let d = diff_texts(&a, &b, &o);
        check_invariants(&a, &b, &d, &o);
        assert_eq!(
            d.chunks,
            vec![
                chunk(ChunkKind::Equal, 0..1, 0..1),
                Chunk {
                    kind: ChunkKind::Equal,
                    a: 1..2,
                    b: 1..2,
                    ignored_diff: true
                },
                chunk(ChunkKind::Replace, 2..3, 2..3),
            ]
        );

        let o = DiffOptions {
            whitespace: WhitespaceMode::All,
            ..opts()
        };
        let d = diff_texts(&a, &b, &o);
        check_invariants(&a, &b, &d, &o);
        assert!(d.equal_under_options());
        assert!(!d.identical());
        assert_eq!(
            d.chunks,
            vec![
                chunk(ChunkKind::Equal, 0..1, 0..1),
                Chunk {
                    kind: ChunkKind::Equal,
                    a: 1..3,
                    b: 1..3,
                    ignored_diff: true
                },
            ]
        );
        // -b keeps leading whitespace significant.
        let o = DiffOptions {
            whitespace: WhitespaceMode::Change,
            ..opts()
        };
        assert!(!diff_texts(&tf("x\n"), &tf(" x\n"), &o).equal_under_options());
    }

    #[test]
    fn ignore_case_and_filters() {
        let a = tf("Hello World\nid: 123\n");
        let b = tf("hello world\nid: 456\n");
        let o = DiffOptions {
            ignore_case: true,
            ..opts()
        };
        let d = diff_texts(&a, &b, &o);
        assert_eq!(d.stats.changes, 1);
        assert!(d.chunks[0].ignored_diff);
        let o = DiffOptions {
            ignore_case: true,
            filters: vec![Regex::new(r"\d+").unwrap()],
            ..opts()
        };
        let d = diff_texts(&a, &b, &o);
        assert!(d.equal_under_options());
        check_invariants(&a, &b, &d, &o);
    }

    #[test]
    fn ignore_blank_lines() {
        let a = tf("a\nb\nc\n");
        let b = tf("a\n\n  \nb\nc\n");
        let d = diff_texts(&a, &b, &opts());
        assert_eq!(d.stats.changes, 1);
        let o = DiffOptions {
            ignore_blank_lines: true,
            ..opts()
        };
        let d = diff_texts(&a, &b, &o);
        check_invariants(&a, &b, &d, &o);
        assert!(d.equal_under_options());
        assert_eq!(
            d.chunks,
            vec![
                chunk(ChunkKind::Equal, 0..1, 0..1),
                Chunk {
                    kind: ChunkKind::Equal,
                    a: 1..1,
                    b: 1..3,
                    ignored_diff: true
                },
                chunk(ChunkKind::Equal, 1..3, 3..5),
            ]
        );
        // Mixed blank + real change stays a change.
        let b = tf("a\n\nX\nb\nc\n");
        assert_eq!(diff_texts(&a, &b, &o).stats.changes, 1);
    }

    #[test]
    fn binary_files() {
        let x = TextFile::from_bytes(b"\0abc".to_vec());
        let y = TextFile::from_bytes(b"\0abd".to_vec());
        assert!(diff_texts(&x, &x.clone(), &opts()).identical());
        let d = diff_texts(&x, &y, &opts());
        assert!(!d.identical() && !d.equal_under_options());
    }

    #[test]
    fn interner_handles_hash_collisions() {
        let mut i = LineInterner::with_capacity(4);
        let k = |s: &'static str| (Cow::Borrowed(s), 0u8);
        let x = i.intern((7, k("x")));
        let y = i.intern((7, k("y"))); // same hash, different key
        assert_ne!(x, y);
        assert_eq!(i.intern((7, k("x"))), x);
        assert_eq!(i.intern((7, k("y"))), y);
        assert_eq!(i.intern((8, k("z"))).0, 2);
    }

    #[test]
    fn bytes_equal() {
        let o = DiffOptions {
            ignore_eol: true,
            ..opts()
        };
        assert!(bytes_equal_under_options(b"a\nb\n", b"a\r\nb\r\n", &o));
        assert!(!bytes_equal_under_options(
            b"a\nb\n",
            b"a\r\nb\r\n",
            &opts()
        ));
        assert!(!bytes_equal_under_options(b"a\0", b"b\0", &o));
        assert!(bytes_equal_under_options(b"a\0", b"a\0", &o));
        let o = DiffOptions {
            ignore_blank_lines: true,
            whitespace: WhitespaceMode::All,
            ..opts()
        };
        assert!(bytes_equal_under_options(
            b"a b\n\nc\n",
            b"ab\nc\n\n  \n",
            &o
        ));
        assert!(!bytes_equal_under_options(b"a b\n\nc\n", b"ab\nd\n", &o));
    }

    /// Small deterministic PRNG (xorshift64*).
    pub(crate) struct Rng(pub u64);
    impl Rng {
        pub fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        pub fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    pub(crate) fn random_text(rng: &mut Rng, lines: usize, alphabet: &[&str]) -> String {
        let mut s = String::new();
        for _ in 0..lines {
            s.push_str(alphabet[rng.below(alphabet.len() as u64) as usize]);
            s.push_str(match rng.below(10) {
                0 => "\r\n",
                _ => "\n",
            });
        }
        if rng.below(3) == 0 {
            s.pop();
        }
        s
    }

    #[test]
    fn random_reconstruction() {
        let alphabet = ["a", "b", "c", " a", "a ", "A", "", "  ", "d e", "d  e"];
        let mut rng = Rng(0x1234_5678_9abc_def1);
        let modes = [
            WhitespaceMode::Exact,
            WhitespaceMode::Trailing,
            WhitespaceMode::Change,
            WhitespaceMode::All,
        ];
        for round in 0..400 {
            let la = rng.below(30) as usize;
            let lb = rng.below(30) as usize;
            let a = tf(&random_text(&mut rng, la, &alphabet));
            let b = tf(&random_text(&mut rng, lb, &alphabet));
            let o = DiffOptions {
                whitespace: modes[round % 4],
                ignore_eol: round % 3 == 0,
                ignore_case: round % 5 == 0,
                ignore_blank_lines: round % 7 < 3,
                filters: Vec::new(),
            };
            let d = diff_texts(&a, &b, &o);
            check_invariants(&a, &b, &d, &o);
            let same_text = a.text() == b.text();
            assert_eq!(d.identical(), same_text, "{:?} vs {:?}", a.text(), b.text());
        }
    }
}
