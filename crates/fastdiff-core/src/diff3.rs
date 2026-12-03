//! Three-way diff: left and right are each diffed against the middle (base) pane.

use std::ops::Range;

use crate::diff::Normalizer;
use crate::{ChunkKind, DiffOptions, FileDiff, TextFile, diff_texts};

/// Kind of a three-way merge region.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Chunk3Kind {
    /// No side differs from base (under the options).
    Equal,
    /// Only left differs from base.
    LeftChange,
    /// Only right differs from base.
    RightChange,
    /// Both sides changed the same way.
    BothSame,
    /// Both sides changed differently.
    Conflict,
}

/// A merge region. Ranges cover all three files completely and in order.
///
/// `Equal` regions normally have equal lengths in all panes; they can differ only where
/// `ignore_blank_lines` hides blank-line-only changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chunk3 {
    /// Which sides changed.
    pub kind: Chunk3Kind,
    /// Line range in the left file.
    pub left: Range<u32>,
    /// Line range in the base (middle) file.
    pub base: Range<u32>,
    /// Line range in the right file.
    pub right: Range<u32>,
}

/// Result of [`diff3_texts`].
#[derive(Clone, Debug, Default)]
pub struct Diff3 {
    /// Merge regions covering all three files in order.
    pub chunks: Vec<Chunk3>,
    /// base→left two-way diff (a = base side).
    pub left: FileDiff,
    /// base→right two-way diff (a = base side).
    pub right: FileDiff,
}

impl Diff3 {
    /// Number of conflict regions.
    pub fn conflicts(&self) -> usize {
        self.chunks
            .iter()
            .filter(|c| c.kind == Chunk3Kind::Conflict)
            .count()
    }
}

/// A change of one side against base, in base and side coordinates.
struct Hunk {
    base: Range<u32>,
    side: Range<u32>,
    /// False if the change is ignored under the options (blank-line-only).
    real: bool,
}

/// Changes of a base→side diff. Equal chunks with unequal lengths (ignored blank lines)
/// break the 1:1 line mapping, so they are hunks too, marked as not real.
fn hunks(d: &FileDiff) -> Vec<Hunk> {
    d.chunks
        .iter()
        .filter(|c| c.kind != ChunkKind::Equal || c.a.len() != c.b.len())
        .map(|c| Hunk {
            base: c.a.clone(),
            side: c.b.clone(),
            real: c.kind != ChunkKind::Equal,
        })
        .collect()
}

/// Per-side cursor while walking the base file.
struct Side<'h> {
    hunks: &'h [Hunk],
    next: usize,
    /// side line = base line + delta in unchanged regions.
    delta: i64,
}

impl Side<'_> {
    fn peek_start(&self) -> Option<u32> {
        self.hunks.get(self.next).map(|h| h.base.start)
    }

    #[inline]
    fn map(&self, base: u32) -> u32 {
        (base as i64 + self.delta) as u32
    }

    /// Consume all hunks starting at or before `end` (touching counts as overlapping).
    /// Returns the new region end and whether a hunk was consumed.
    fn absorb(&mut self, end: u32, first: &mut Option<usize>, real: &mut bool) -> Option<u32> {
        let h = self.hunks.get(self.next)?;
        if h.base.start > end {
            return None;
        }
        first.get_or_insert(self.next);
        *real |= h.real;
        self.next += 1;
        Some(end.max(h.base.end))
    }

    /// Side range of the region `base`, given the first consumed hunk (if any). Updates delta.
    fn region(&mut self, base: &Range<u32>, first: Option<usize>) -> Range<u32> {
        let start = self.map(base.start);
        let end = match first {
            Some(_) => {
                let last = &self.hunks[self.next - 1];
                last.side.end + (base.end - last.base.end)
            }
            None => self.map(base.end),
        };
        self.delta = end as i64 - base.end as i64;
        start..end
    }
}

/// Append a region, dropping empty ones and merging consecutive Equal regions.
fn push(chunks: &mut Vec<Chunk3>, c: Chunk3) {
    if c.left.is_empty() && c.base.is_empty() && c.right.is_empty() {
        return;
    }
    if c.kind == Chunk3Kind::Equal
        && let Some(last) = chunks.last_mut()
        && last.kind == Chunk3Kind::Equal
    {
        last.left.end = c.left.end;
        last.base.end = c.base.end;
        last.right.end = c.right.end;
        return;
    }
    chunks.push(c);
}

/// Three-way diff with `base` as the common ancestor: standard diff3 merge regions.
/// Changes of both sides that overlap or touch in base form one region, which is a
/// conflict unless both sides changed it to the same text (under the options).
pub fn diff3_texts(
    left: &TextFile,
    base: &TextFile,
    right: &TextFile,
    opts: &DiffOptions,
) -> Diff3 {
    let ld = diff_texts(base, left, opts);
    let rd = diff_texts(base, right, opts);
    let (lh, rh) = (hunks(&ld), hunks(&rd));
    let norm = Normalizer::new(opts);

    let mut l = Side {
        hunks: &lh,
        next: 0,
        delta: 0,
    };
    let mut r = Side {
        hunks: &rh,
        next: 0,
        delta: 0,
    };
    let mut chunks: Vec<Chunk3> = Vec::new();
    let mut pos = 0;

    loop {
        let start = match (l.peek_start(), r.peek_start()) {
            (None, None) => break,
            (Some(a), None) | (None, Some(a)) => a,
            (Some(a), Some(b)) => a.min(b),
        };
        // Unchanged stretch before the region.
        let eq = Chunk3 {
            kind: Chunk3Kind::Equal,
            left: l.map(pos)..l.map(start),
            base: pos..start,
            right: r.map(pos)..r.map(start),
        };
        push(&mut chunks, eq);

        let (mut lfirst, mut rfirst) = (None, None);
        let (mut lreal, mut rreal) = (false, false);
        let mut end = start;
        loop {
            let mut grew = false;
            while let Some(e) = l.absorb(end, &mut lfirst, &mut lreal) {
                end = e;
                grew = true;
            }
            while let Some(e) = r.absorb(end, &mut rfirst, &mut rreal) {
                end = e;
                grew = true;
            }
            if !grew {
                break;
            }
        }
        let base_range = start..end;
        let lr = l.region(&base_range, lfirst);
        let rr = r.region(&base_range, rfirst);
        let kind = match (lreal, rreal) {
            (false, false) => Chunk3Kind::Equal,
            (true, false) => Chunk3Kind::LeftChange,
            (false, true) => Chunk3Kind::RightChange,
            (true, true) => {
                let same = lr.len() == rr.len()
                    && lr
                        .clone()
                        .zip(rr.clone())
                        .all(|(i, j)| norm.same(left, i, right, j));
                if same {
                    Chunk3Kind::BothSame
                } else {
                    Chunk3Kind::Conflict
                }
            }
        };
        push(
            &mut chunks,
            Chunk3 {
                kind,
                left: lr,
                base: base_range,
                right: rr,
            },
        );
        pos = end;
    }
    let nb = base.line_count();
    let eq = Chunk3 {
        kind: Chunk3Kind::Equal,
        left: l.map(pos)..l.map(nb),
        base: pos..nb,
        right: r.map(pos)..r.map(nb),
    };
    push(&mut chunks, eq);

    Diff3 {
        chunks,
        left: ld,
        right: rd,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::tests::{Rng, random_text};

    fn tf(s: &str) -> TextFile {
        TextFile::from_bytes(s.as_bytes().to_vec())
    }

    fn kinds(d: &Diff3) -> Vec<Chunk3Kind> {
        d.chunks.iter().map(|c| c.kind).collect()
    }

    fn check(l: &TextFile, b: &TextFile, r: &TextFile, d: &Diff3, o: &DiffOptions) {
        let norm = Normalizer::new(o);
        let (mut pl, mut pb, mut pr) = (0, 0, 0);
        for c in &d.chunks {
            assert_eq!(
                (c.left.start, c.base.start, c.right.start),
                (pl, pb, pr),
                "{:?}",
                d.chunks
            );
            if c.kind == Chunk3Kind::Equal && c.left.len() == c.base.len() {
                for (i, j) in c.left.clone().zip(c.base.clone()) {
                    assert!(norm.same(l, i, b, j));
                }
            }
            if c.kind == Chunk3Kind::Equal && c.right.len() == c.base.len() {
                for (i, j) in c.right.clone().zip(c.base.clone()) {
                    assert!(norm.same(r, i, b, j));
                }
            }
            (pl, pb, pr) = (c.left.end, c.base.end, c.right.end);
        }
        assert_eq!(
            (pl, pb, pr),
            (l.line_count(), b.line_count(), r.line_count())
        );
    }

    fn run(l: &str, b: &str, r: &str) -> Diff3 {
        let (l, b, r) = (tf(l), tf(b), tf(r));
        let o = DiffOptions::default();
        let d = diff3_texts(&l, &b, &r, &o);
        check(&l, &b, &r, &d, &o);
        d
    }

    #[test]
    fn no_changes() {
        let d = run("a\nb\n", "a\nb\n", "a\nb\n");
        assert_eq!(kinds(&d), vec![Chunk3Kind::Equal]);
        assert_eq!(d.conflicts(), 0);
    }

    #[test]
    fn separate_changes() {
        let d = run("a\nB\nc\nd\ne\n", "a\nb\nc\nd\ne\n", "a\nb\nc\nd\nE\nf\n");
        assert_eq!(
            kinds(&d),
            vec![
                Chunk3Kind::Equal,
                Chunk3Kind::LeftChange,
                Chunk3Kind::Equal,
                Chunk3Kind::RightChange
            ]
        );
        assert_eq!(d.chunks[3].base, 4..5);
        assert_eq!(d.chunks[3].right, 4..6);
        assert_eq!(d.chunks[3].left, 4..5);
    }

    #[test]
    fn same_change_both_sides() {
        let d = run("a\nX\nc\n", "a\nb\nc\n", "a\nX\nc\n");
        assert_eq!(
            kinds(&d),
            vec![Chunk3Kind::Equal, Chunk3Kind::BothSame, Chunk3Kind::Equal]
        );
    }

    #[test]
    fn conflicting_change() {
        let d = run("a\nX\nc\n", "a\nb\nc\n", "a\nY\nc\n");
        assert_eq!(
            kinds(&d),
            vec![Chunk3Kind::Equal, Chunk3Kind::Conflict, Chunk3Kind::Equal]
        );
        assert_eq!(d.conflicts(), 1);
    }

    #[test]
    fn adjacent_changes_conflict() {
        let d = run("a\nX\nc\nd\n", "a\nb\nc\nd\n", "a\nb\nY\nd\n");
        assert_eq!(
            kinds(&d),
            vec![Chunk3Kind::Equal, Chunk3Kind::Conflict, Chunk3Kind::Equal]
        );
        assert_eq!(d.chunks[1].base, 1..3);
        assert_eq!(d.chunks[1].left, 1..3);
        assert_eq!(d.chunks[1].right, 1..3);
    }

    #[test]
    fn insertions_at_same_point() {
        let d = run("a\nX\nb\n", "a\nb\n", "a\nY\nb\n");
        assert_eq!(
            kinds(&d),
            vec![Chunk3Kind::Equal, Chunk3Kind::Conflict, Chunk3Kind::Equal]
        );
        assert_eq!(d.chunks[1].base, 1..1);
        let d = run("a\nX\nb\n", "a\nb\n", "a\nX\nb\n");
        assert_eq!(kinds(&d)[1], Chunk3Kind::BothSame);
    }

    #[test]
    fn overlapping_spans_merge() {
        // Left changes lines 1-2, right changes 2-3: one conflict over base 1..4.
        let d = run("0\nA\nB\n3\n4\n", "0\n1\n2\n3\n4\n", "0\n1\nC\nD\n4\n");
        assert_eq!(
            kinds(&d),
            vec![Chunk3Kind::Equal, Chunk3Kind::Conflict, Chunk3Kind::Equal]
        );
        assert_eq!(d.chunks[1].base, 1..4);
        assert_eq!(d.chunks[1].left, 1..4);
        assert_eq!(d.chunks[1].right, 1..4);
    }

    #[test]
    fn deletion_and_empty_files() {
        let d = run("", "a\n", "a\n");
        assert_eq!(kinds(&d), vec![Chunk3Kind::LeftChange]);
        let d = run("", "", "");
        assert!(d.chunks.is_empty());
        let d = run("x\n", "", "y\n");
        assert_eq!(kinds(&d), vec![Chunk3Kind::Conflict]);
    }

    #[test]
    fn random_coverage() {
        let alphabet = ["a", "b", "c", "d", "", "e f"];
        let mut rng = Rng(42);
        for round in 0..400 {
            let lens = [rng.below(20), rng.below(20), rng.below(20)].map(|n| n as usize);
            let base = random_text(&mut rng, lens[0], &alphabet);
            let l = random_text(&mut rng, lens[1], &alphabet);
            let r = random_text(&mut rng, lens[2], &alphabet);
            let (l, b, r) = (tf(&l), tf(&base), tf(&r));
            let o = DiffOptions {
                ignore_blank_lines: round % 2 == 0,
                ignore_eol: round % 3 == 0,
                ..DiffOptions::default()
            };
            let d = diff3_texts(&l, &b, &r, &o);
            check(&l, &b, &r, &d, &o);
        }
    }
}
