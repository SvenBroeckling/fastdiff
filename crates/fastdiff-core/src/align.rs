//! Display alignment: turns a diff into rows shown side by side, with filler rows so that
//! all panes scroll together, and optional folding of unchanged regions.

use std::ops::Range;

use crate::{Chunk3Kind, ChunkKind, Diff3, FileDiff};

/// What a display row shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RowKind {
    /// Byte-equal lines.
    Equal,
    /// Equal under options but bytes differ (whitespace/EOL/case/filter-only).
    IgnoredDiff,
    /// 2-way: line only on the right.
    Insert,
    /// 2-way: line only on the left.
    Delete,
    /// 2-way: part of a replaced block.
    Replace,
    /// 3-way: only left differs from base.
    LeftChange,
    /// 3-way: only right differs from base.
    RightChange,
    /// 3-way: both sides changed the same way.
    BothSame,
    /// 3-way: both sides changed differently.
    Conflict,
    /// A folded run of `n` equal rows (lines[] hold the first line of the run per pane).
    Fold(u32),
}

impl RowKind {
    /// Unchanged rows (Equal or IgnoredDiff), the ones that can be folded.
    pub fn is_unchanged(self) -> bool {
        matches!(self, RowKind::Equal | RowKind::IgnoredDiff)
    }
}

/// One display row. `lines[i]` is the line in pane `i`, or None for a filler row.
/// For 2-way, only `lines[0]` and `lines[1]` are used; `lines[2]` is None.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AlignedRow {
    /// Line per pane, None for a filler.
    pub lines: [Option<u32>; 3],
    /// Row kind.
    pub kind: RowKind,
    /// Index of the chunk (into FileDiff::chunks / Diff3::chunks) this row belongs to.
    pub chunk: u32,
}

/// A stretch of the unfolded layout produced by one chunk (or part of a chunk): its row `i`
/// shows line `lines[p].start + i` of pane `p` if that is inside `lines[p]`, else a filler.
#[derive(Clone, Debug)]
struct Segment {
    /// First row in the unfolded layout.
    full_start: u32,
    rows: u32,
    lines: [Range<u32>; 3],
    kind: RowKind,
    chunk: u32,
}

impl Segment {
    #[inline]
    fn row(&self, i: u32) -> AlignedRow {
        let line = |r: &Range<u32>| (i < r.end - r.start).then_some(r.start + i);
        AlignedRow {
            lines: [
                line(&self.lines[0]),
                line(&self.lines[1]),
                line(&self.lines[2]),
            ],
            kind: self.kind,
            chunk: self.chunk,
        }
    }
}

/// Rows of a side-by-side view, built from a 2-way or 3-way diff.
#[derive(Clone, Debug, Default)]
pub struct Alignment {
    /// Number of panes (2 or 3).
    pub panes: usize,
    /// Display rows, top to bottom.
    pub rows: Vec<AlignedRow>,
    /// Row index of the first row of every non-equal chunk, in order (for navigation and
    /// the overview map).
    pub change_rows: Vec<u32>,
    /// The unfolded layout, compressed to one entry per chunk part.
    segments: Vec<Segment>,
    /// Row count of the unfolded layout.
    total_rows: u32,
    /// For every entry of `rows`, its index in the unfolded layout (a Fold row: the first row
    /// it hides). Empty while nothing is folded, meaning the identity.
    full_index: Vec<u32>,
}

impl Alignment {
    /// `context`: equal rows kept around changes when folding; None = no folding.
    /// Folds replace runs of more than 2*context+1 equal rows by a single Fold row
    /// (at the start or end of the file: more than context+1).
    pub fn two_way(diff: &FileDiff, context: Option<u32>) -> Self {
        let mut b = SegmentBuilder::default();
        for (ci, c) in diff.chunks.iter().enumerate() {
            let kind = match c.kind {
                ChunkKind::Equal if c.ignored_diff => RowKind::IgnoredDiff,
                ChunkKind::Equal => RowKind::Equal,
                ChunkKind::Insert => RowKind::Insert,
                ChunkKind::Delete => RowKind::Delete,
                ChunkKind::Replace => RowKind::Replace,
            };
            b.push([c.a.clone(), c.b.clone(), 0..0], kind, ci as u32);
        }
        Self::build(2, b, context)
    }

    /// Three panes: left, base, right. Base lines are the anchors; every merge region is
    /// padded to its longest side.
    pub fn three_way(diff: &Diff3, context: Option<u32>) -> Self {
        let mut b = SegmentBuilder::default();
        let mut ignored = IgnoredCursor::new(diff);
        for (ci, c) in diff.chunks.iter().enumerate() {
            let ci = ci as u32;
            let lines = [c.left.clone(), c.base.clone(), c.right.clone()];
            let kind = match c.kind {
                Chunk3Kind::Equal => RowKind::Equal,
                Chunk3Kind::LeftChange => RowKind::LeftChange,
                Chunk3Kind::RightChange => RowKind::RightChange,
                Chunk3Kind::BothSame => RowKind::BothSame,
                Chunk3Kind::Conflict => RowKind::Conflict,
            };
            if kind != RowKind::Equal {
                b.push(lines, kind, ci);
                continue;
            }
            if c.left.len() != c.base.len() || c.right.len() != c.base.len() {
                // Blank-line-only differences: lengths differ, just pad.
                b.push(lines, RowKind::IgnoredDiff, ci);
                continue;
            }
            // Split into runs of byte-equal and ignored-difference rows.
            let mut run_start = 0;
            let mut run_kind = RowKind::Equal;
            let n = c.base.len() as u32;
            for i in 0..n {
                let k = if ignored.at(c.base.start + i) {
                    RowKind::IgnoredDiff
                } else {
                    RowKind::Equal
                };
                if k != run_kind && i > run_start {
                    b.push(sub(&lines, run_start..i), run_kind, ci);
                    run_start = i;
                }
                run_kind = k;
            }
            b.push(sub(&lines, run_start..n), run_kind, ci);
        }
        Self::build(3, b, context)
    }

    fn build(panes: usize, b: SegmentBuilder, context: Option<u32>) -> Self {
        let mut al = Alignment {
            panes,
            rows: Vec::new(),
            change_rows: Vec::new(),
            segments: b.segments,
            total_rows: b.total,
            full_index: Vec::new(),
        };
        match context {
            None => al.layout_unfolded(),
            Some(ctx) => al.layout_folded(ctx),
        }
        al
    }

    fn layout_unfolded(&mut self) {
        self.rows.clear();
        self.change_rows.clear();
        self.full_index.clear();
        self.rows.reserve(self.total_rows as usize);
        for seg in &self.segments {
            if !seg.kind.is_unchanged() {
                self.change_rows.push(self.rows.len() as u32);
            }
            self.rows.extend((0..seg.rows).map(|i| seg.row(i)));
        }
    }

    fn layout_folded(&mut self, ctx: u32) {
        // Decide the folded ranges (in full-layout rows) first.
        let mut folds: Vec<Range<u32>> = Vec::new();
        let mut i = 0;
        while i < self.segments.len() {
            if !self.segments[i].kind.is_unchanged() {
                i += 1;
                continue;
            }
            let s = self.segments[i].full_start;
            let mut j = i;
            while j < self.segments.len() && self.segments[j].kind.is_unchanged() {
                j += 1;
            }
            let e = self.segments[j - 1].full_start + self.segments[j - 1].rows;
            let keep_before = if s == 0 { 0 } else { ctx };
            let keep_after = if e == self.total_rows { 0 } else { ctx };
            if e - s > keep_before.saturating_add(keep_after).saturating_add(1) {
                folds.push(s + keep_before..e - keep_after);
            }
            i = j;
        }
        if folds.is_empty() {
            self.layout_unfolded();
            return;
        }

        self.rows.clear();
        self.change_rows.clear();
        self.full_index.clear();
        let mut pos = 0;
        for f in folds
            .iter()
            .cloned()
            .chain(std::iter::once(self.total_rows..self.total_rows))
        {
            self.emit_range(pos..f.start);
            if !f.is_empty() {
                let row = self.fold_row(f.clone());
                self.rows.push(row);
                self.full_index.push(f.start);
            }
            pos = f.end;
        }
    }

    /// Append the unfolded rows `full` (recording change rows).
    fn emit_range(&mut self, full: Range<u32>) {
        if full.is_empty() {
            return;
        }
        let mut si = self.segment_at(full.start);
        let mut r = full.start;
        while r < full.end {
            let seg = &self.segments[si];
            let local_end = (seg.full_start + seg.rows).min(full.end);
            if r == seg.full_start && !seg.kind.is_unchanged() {
                self.change_rows.push(self.rows.len() as u32);
            }
            for fr in r..local_end {
                self.rows.push(seg.row(fr - seg.full_start));
                self.full_index.push(fr);
            }
            r = local_end;
            si += 1;
        }
    }

    /// Unfolded rows `full`, generated from the segments.
    fn rows_in(&self, full: Range<u32>) -> impl Iterator<Item = AlignedRow> + '_ {
        let mut si = if full.is_empty() {
            0
        } else {
            self.segment_at(full.start)
        };
        full.map(move |fr| {
            while self.segments[si].full_start + self.segments[si].rows <= fr {
                si += 1;
            }
            let seg = &self.segments[si];
            seg.row(fr - seg.full_start)
        })
    }

    fn fold_row(&self, full: Range<u32>) -> AlignedRow {
        let mut lines = [None; 3];
        let mut chunk = None;
        for row in self.rows_in(full.clone()) {
            chunk.get_or_insert(row.chunk);
            for (l, r) in lines.iter_mut().zip(row.lines) {
                if l.is_none() {
                    *l = r;
                }
            }
            if lines[..self.panes].iter().all(Option::is_some) {
                break;
            }
        }
        AlignedRow {
            lines,
            kind: RowKind::Fold(full.len() as u32),
            chunk: chunk.unwrap_or(0),
        }
    }

    /// Index of the segment containing full-layout row `full` (must be < total_rows).
    fn segment_at(&self, full: u32) -> usize {
        self.segments
            .partition_point(|s| s.full_start + s.rows <= full)
    }

    /// Expand a Fold row in place into its equal rows.
    pub fn expand_fold(&mut self, row: usize) {
        let Some(&AlignedRow {
            kind: RowKind::Fold(n),
            ..
        }) = self.rows.get(row)
        else {
            return;
        };
        let Some(&start) = self.full_index.get(row) else {
            return;
        };
        let new_rows: Vec<AlignedRow> = self.rows_in(start..start + n).collect();
        self.rows.splice(row..=row, new_rows);
        self.full_index.splice(row..=row, start..start + n);
        let shift = n.saturating_sub(1);
        for c in &mut self.change_rows {
            if *c as usize > row {
                *c += shift;
            }
        }
        if self.rows.len() == self.total_rows as usize {
            self.full_index.clear();
        }
    }

    /// Expand all folds.
    pub fn expand_all(&mut self) {
        if !self.full_index.is_empty() {
            self.layout_unfolded();
        }
    }

    /// Row index showing `line` of `pane` (nearest row if the line is folded).
    ///
    /// Lines past the end of the pane map to the last row. O(log n).
    pub fn row_for_line(&self, pane: usize, line: u32) -> usize {
        if pane >= self.panes || self.rows.is_empty() {
            return 0;
        }
        let si = self.segments.partition_point(|s| s.lines[pane].end <= line);
        let Some(seg) = self.segments.get(si) else {
            return self.rows.len() - 1;
        };
        let full = seg.full_start + line.saturating_sub(seg.lines[pane].start);
        if self.full_index.is_empty() {
            return (full as usize).min(self.rows.len() - 1);
        }
        self.full_index
            .partition_point(|&f| f <= full)
            .saturating_sub(1)
    }

    /// True if any row is a Fold.
    pub fn has_folds(&self) -> bool {
        !self.full_index.is_empty()
    }
}

/// Lines `range` (relative) of each pane range, clamped.
fn sub(lines: &[Range<u32>; 3], range: Range<u32>) -> [Range<u32>; 3] {
    lines.clone().map(|l| {
        let s = (l.start + range.start).min(l.end);
        let e = (l.start + range.end).min(l.end);
        s..e
    })
}

#[derive(Default)]
struct SegmentBuilder {
    segments: Vec<Segment>,
    total: u32,
}

impl SegmentBuilder {
    fn push(&mut self, lines: [Range<u32>; 3], kind: RowKind, chunk: u32) {
        let rows = lines.iter().map(|r| r.len() as u32).max().unwrap_or(0);
        if rows == 0 {
            return;
        }
        self.segments.push(Segment {
            full_start: self.total,
            rows,
            lines,
            kind,
            chunk,
        });
        self.total += rows;
    }
}

/// Answers "is base line k part of an ignored_diff chunk in either two-way diff", for
/// increasing k.
struct IgnoredCursor<'d> {
    sides: [(&'d [crate::Chunk], usize); 2],
}

impl<'d> IgnoredCursor<'d> {
    fn new(d: &'d Diff3) -> Self {
        Self {
            sides: [(&d.left.chunks, 0), (&d.right.chunks, 0)],
        }
    }

    fn at(&mut self, k: u32) -> bool {
        self.sides.iter_mut().any(|(chunks, i)| {
            while *i < chunks.len() && chunks[*i].a.end <= k {
                *i += 1;
            }
            chunks
                .get(*i)
                .is_some_and(|c| c.ignored_diff && c.a.start <= k)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DiffOptions, TextFile, diff_texts, diff3_texts};

    fn tf(s: &str) -> TextFile {
        TextFile::from_bytes(s.as_bytes().to_vec())
    }

    fn numbered(n: u32, changed: &[u32]) -> String {
        (0..n)
            .map(|i| {
                if changed.contains(&i) {
                    format!("changed {i}\n")
                } else {
                    format!("line {i}\n")
                }
            })
            .collect()
    }

    fn row(a: Option<u32>, b: Option<u32>, kind: RowKind, chunk: u32) -> AlignedRow {
        AlignedRow {
            lines: [a, b, None],
            kind,
            chunk,
        }
    }

    #[test]
    fn replace_pairing_with_fillers() {
        let a = tf("x\n1\n2\n3\ny\n");
        let b = tf("x\nA\ny\nz\n");
        let d = diff_texts(&a, &b, &DiffOptions::default());
        let al = Alignment::two_way(&d, None);
        assert_eq!(al.panes, 2);
        assert_eq!(
            al.rows,
            vec![
                row(Some(0), Some(0), RowKind::Equal, 0),
                row(Some(1), Some(1), RowKind::Replace, 1),
                row(Some(2), None, RowKind::Replace, 1),
                row(Some(3), None, RowKind::Replace, 1),
                row(Some(4), Some(2), RowKind::Equal, 2),
                row(None, Some(3), RowKind::Insert, 3),
            ]
        );
        assert_eq!(al.change_rows, vec![1, 5]);
        assert_eq!(al.row_for_line(0, 3), 3);
        assert_eq!(al.row_for_line(1, 2), 4);
        assert_eq!(al.row_for_line(1, 3), 5);
        assert_eq!(al.row_for_line(1, 99), 5);
    }

    #[test]
    fn folding_and_expansion() {
        let a = tf(&numbered(100, &[]));
        let b = tf(&numbered(100, &[50]));
        let d = diff_texts(&a, &b, &DiffOptions::default());
        let mut al = Alignment::two_way(&d, Some(3));
        // [fold 0..47] 47 48 49 | 50 | 51 52 53 [fold 54..100]
        assert_eq!(al.rows.len(), 1 + 3 + 1 + 3 + 1);
        assert_eq!(al.rows[0].kind, RowKind::Fold(47));
        assert_eq!(al.rows[0].lines, [Some(0), Some(0), None]);
        assert_eq!(al.rows[4].kind, RowKind::Replace);
        assert_eq!(al.change_rows, vec![4]);
        assert_eq!(al.rows[8].kind, RowKind::Fold(46));
        assert_eq!(al.rows[8].lines, [Some(54), Some(54), None]);
        assert!(al.has_folds());

        assert_eq!(al.row_for_line(0, 10), 0);
        assert_eq!(al.row_for_line(0, 48), 2);
        assert_eq!(al.row_for_line(1, 50), 4);
        assert_eq!(al.row_for_line(1, 99), 8);

        al.expand_fold(0);
        assert_eq!(al.rows.len(), 47 + 3 + 1 + 3 + 1);
        assert_eq!(al.rows[0], row(Some(0), Some(0), RowKind::Equal, 0));
        assert_eq!(al.rows[46], row(Some(46), Some(46), RowKind::Equal, 0));
        assert_eq!(al.change_rows, vec![50]);
        assert_eq!(al.row_for_line(0, 10), 10);
        assert_eq!(al.row_for_line(0, 60), 54);
        al.expand_fold(1); // not a fold: no-op
        assert_eq!(al.rows.len(), 55);
        al.expand_fold(54);
        assert_eq!(al.rows.len(), 100);
        assert!(!al.has_folds());
        assert_eq!(al.rows, Alignment::two_way(&d, None).rows);
        assert_eq!(al.row_for_line(1, 99), 99);
    }

    #[test]
    fn fold_thresholds() {
        let d = diff_texts(
            &tf(&numbered(9, &[])),
            &tf(&numbered(9, &[4])),
            &DiffOptions::default(),
        );
        // Runs of 4 before and after with context 3 at file edges: 4 > 3+1? no.
        let al = Alignment::two_way(&d, Some(3));
        assert_eq!(al.rows.len(), 9);
        let al = Alignment::two_way(&d, Some(2));
        assert_eq!(al.rows.len(), 1 + 2 + 1 + 2 + 1);
        // Middle run of 7 with context 3: 7 > 7? no fold. Of 8: fold 2 rows.
        let d = diff_texts(
            &tf(&numbered(9, &[])),
            &tf(&numbered(9, &[0, 8])),
            &DiffOptions::default(),
        );
        assert_eq!(Alignment::two_way(&d, Some(3)).rows.len(), 9);
        let d = diff_texts(
            &tf(&numbered(10, &[])),
            &tf(&numbered(10, &[0, 9])),
            &DiffOptions::default(),
        );
        let al = Alignment::two_way(&d, Some(3));
        assert_eq!(al.rows.len(), 9);
        assert_eq!(al.rows[4].kind, RowKind::Fold(2));
        // Identical file folds completely.
        let d = diff_texts(
            &tf(&numbered(10, &[])),
            &tf(&numbered(10, &[])),
            &DiffOptions::default(),
        );
        let al = Alignment::two_way(&d, Some(3));
        assert_eq!(al.rows.len(), 1);
        assert!(al.change_rows.is_empty());
        assert_eq!(al.row_for_line(0, 7), 0);
    }

    #[test]
    fn ignored_rows_fold_and_show() {
        let a = tf("a\r\nb\r\nc\r\n");
        let b = tf("a\nb\nc\n");
        let o = DiffOptions {
            ignore_eol: true,
            ..DiffOptions::default()
        };
        let d = diff_texts(&a, &b, &o);
        let al = Alignment::two_way(&d, None);
        assert!(al.rows.iter().all(|r| r.kind == RowKind::IgnoredDiff));
        assert!(al.change_rows.is_empty());
    }

    #[test]
    fn empty_alignment() {
        let d = diff_texts(
            &TextFile::empty(),
            &TextFile::empty(),
            &DiffOptions::default(),
        );
        let al = Alignment::two_way(&d, Some(3));
        assert!(al.rows.is_empty());
        assert_eq!(al.row_for_line(0, 5), 0);
    }

    #[test]
    fn three_way_padding() {
        let l = tf("a\nL1\nL2\nL3\nc\nd\n");
        let b = tf("a\nb\nc\nd\n");
        let r = tf("a\nb\nc\nR\n");
        let d = diff3_texts(&l, &b, &r, &DiffOptions::default());
        let al = Alignment::three_way(&d, None);
        assert_eq!(al.panes, 3);
        let kinds: Vec<RowKind> = al.rows.iter().map(|r| r.kind).collect();
        assert_eq!(
            kinds,
            vec![
                RowKind::Equal,
                RowKind::LeftChange,
                RowKind::LeftChange,
                RowKind::LeftChange,
                RowKind::Equal,
                RowKind::RightChange
            ]
        );
        assert_eq!(al.rows[1].lines, [Some(1), Some(1), Some(1)]);
        assert_eq!(al.rows[2].lines, [Some(2), None, None]);
        assert_eq!(al.rows[4].lines, [Some(4), Some(2), Some(2)]);
        assert_eq!(al.rows[5].lines, [Some(5), Some(3), Some(3)]);
        assert_eq!(al.change_rows, vec![1, 5]);
        assert_eq!(al.row_for_line(0, 4), 4);
        assert_eq!(al.row_for_line(1, 2), 4);
        assert_eq!(al.row_for_line(2, 3), 5);
    }

    #[test]
    fn three_way_ignored_and_folded() {
        let base = numbered(40, &[]);
        let left = base.replace("line 5\n", "line 5 \n");
        let right = numbered(40, &[30]);
        let o = DiffOptions {
            whitespace: crate::WhitespaceMode::Trailing,
            ..DiffOptions::default()
        };
        let d = diff3_texts(&tf(&left), &tf(&base), &tf(&right), &o);
        let al = Alignment::three_way(&d, None);
        assert_eq!(al.rows[5].kind, RowKind::IgnoredDiff);
        assert_eq!(al.rows[4].kind, RowKind::Equal);
        assert_eq!(al.rows[30].kind, RowKind::RightChange);
        let mut al = Alignment::three_way(&d, Some(2));
        // fold 0..28, rows 28 29, change 30, rows 31 32, fold 33..40
        assert_eq!(al.rows.len(), 7);
        assert_eq!(al.rows[0].kind, RowKind::Fold(28));
        assert_eq!(al.change_rows, vec![3]);
        assert_eq!(al.row_for_line(1, 31), 4);
        al.expand_fold(0);
        assert_eq!(al.rows[5].kind, RowKind::IgnoredDiff);
        assert_eq!(al.change_rows, vec![30]);
    }

    #[test]
    fn random_alignment_invariants() {
        use crate::diff::tests::{Rng, random_text};
        let alphabet = ["a", "b", "c", "", "d"];
        let mut rng = Rng(7);
        for round in 0..300 {
            let lens = [rng.below(40), rng.below(40), rng.below(40)].map(|n| n as usize);
            let texts = lens.map(|n| tf(&random_text(&mut rng, n, &alphabet)));
            let o = DiffOptions {
                ignore_blank_lines: round % 2 == 0,
                ..DiffOptions::default()
            };
            let ctx = Some((round % 4) as u32);
            let (full, mut folded) = if round % 3 == 0 {
                let d = diff3_texts(&texts[0], &texts[1], &texts[2], &o);
                (
                    Alignment::three_way(&d, None),
                    Alignment::three_way(&d, ctx),
                )
            } else {
                let d = diff_texts(&texts[0], &texts[1], &o);
                (Alignment::two_way(&d, None), Alignment::two_way(&d, ctx))
            };
            for p in 0..full.panes {
                let seen: Vec<u32> = full.rows.iter().filter_map(|r| r.lines[p]).collect();
                let expected: Vec<u32> = (0..texts[p].line_count()).collect();
                assert_eq!(seen, expected);
                for l in expected {
                    assert_eq!(full.rows[full.row_for_line(p, l)].lines[p], Some(l));
                    let fr = folded.row_for_line(p, l);
                    match folded.rows[fr].kind {
                        RowKind::Fold(_) => {}
                        _ => assert_eq!(folded.rows[fr].lines[p], Some(l)),
                    }
                }
            }
            // Same change rows (by chunk) in both layouts.
            let chunks = |a: &Alignment| -> Vec<u32> {
                a.change_rows
                    .iter()
                    .map(|&r| a.rows[r as usize].chunk)
                    .collect()
            };
            assert_eq!(chunks(&full), chunks(&folded));
            while let Some(i) = folded
                .rows
                .iter()
                .position(|r| matches!(r.kind, RowKind::Fold(_)))
            {
                folded.expand_fold(i);
                assert_eq!(chunks(&full), chunks(&folded));
            }
            assert_eq!(full.rows, folded.rows);
            assert_eq!(full.change_rows, folded.change_rows);
        }
    }
}
