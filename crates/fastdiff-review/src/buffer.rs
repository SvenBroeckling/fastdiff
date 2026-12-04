//! Review buffers: excerpts of many file diffs stacked into one pair of texts, so one diff view
//! can show them. Each excerpt starts with a header line that is the same on both sides; the
//! line maps lead every line of the stacked texts back to its file and real line.

use std::collections::HashMap;
use std::ops::Range;

use fastdiff_core::{ChunkKind, FileDiff, TextFile};

use crate::{ChangedLine, FileReview, Item, Side, Unit};

/// Why an excerpt is in a buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// Changed code: review units.
    Changed,
    /// Unchanged code shown to understand a change.
    Context,
    /// Unchanged code that may have needed a change (users outside the diff).
    Outside,
}

/// A slice of one file diff with a header.
#[derive(Clone, Debug, PartialEq)]
pub struct Excerpt {
    /// Index of the file (in the analysis, and in the texts given to [`build`]).
    pub file: usize,
    /// Line ranges on the old and the new side (0-based, end exclusive).
    pub old: Range<u32>,
    pub new: Range<u32>,
    /// Header: path › symbol on the left, the reason on the right.
    pub title: String,
    pub why: String,
    pub role: Role,
    /// Text shown under the header (a tour step, a chapter, an annotation).
    pub note: Option<String>,
}

/// Where a line of the stacked texts comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// The header line of excerpt n.
    Header(u32),
    /// A line of the note of excerpt n.
    Note(u32),
    /// A line of a file (0-based).
    Line { file: u32, line: u32 },
    /// The empty line between excerpts.
    Gap,
}

/// A buffer ready to show.
#[derive(Clone, Debug, Default)]
pub struct Built {
    pub old: String,
    pub new: String,
    /// Per side (old, new), per line of the stacked text.
    pub origin: [Vec<Origin>; 2],
    pub excerpts: Vec<Excerpt>,
    /// The changed lines and units in stacked line numbers, with the identities of the files'
    /// own analysis, so reading here counts for the comparison.
    pub review: FileReview,
}

impl Built {
    /// The excerpt a stacked line belongs to.
    pub fn excerpt_at(&self, side: Side, line: u32) -> Option<usize> {
        let o = &self.origin[side.index()];
        o[..=(line as usize).min(o.len().saturating_sub(1))].iter().rev().find_map(|x| match x {
            Origin::Header(n) => Some(*n as usize),
            _ => None,
        })
    }

    /// The file and real line of a stacked line.
    pub fn real(&self, side: Side, line: u32) -> Option<(usize, u32)> {
        match self.origin[side.index()].get(line as usize)? {
            Origin::Line { file, line } => Some((*file as usize, *line)),
            _ => None,
        }
    }
}

/// The line ranges to show for the changed `old`/`new` ranges of a file: widened to whole
/// chunks, then to the enclosing item on the new side if it has at most `max_item` lines, else
/// by `context` unchanged lines on both ends.
pub fn excerpt_ranges(
    diff: &FileDiff,
    items: &[Item],
    old: Range<u32>,
    new: Range<u32>,
    context: u32,
    max_item: u32,
) -> (Range<u32>, Range<u32>) {
    let (mut o, mut n) = cover(diff, old, new);
    // Snap to the smallest item around the new lines.
    let item = items
        .iter()
        .filter(|it| it.lines.start <= n.start && n.end <= it.lines.end.max(it.lines.start + 1))
        .filter(|it| it.lines.end - it.lines.start <= max_item)
        .min_by_key(|it| it.lines.end - it.lines.start);
    if let Some(it) = item.filter(|_| n.start < n.end) {
        let (o2, n2) = cover(diff, map_new_to_old(diff, it.lines.clone()), it.lines.clone());
        o = o.start.min(o2.start)..o.end.max(o2.end);
        n = n.start.min(n2.start)..n.end.max(n2.end);
    } else {
        let (ol, nl) = sizes(diff);
        let before = context.min(o.start).min(n.start);
        let after = context.min(ol - o.end.min(ol)).min(nl - n.end.min(nl));
        o = o.start - before..o.end + after;
        n = n.start - before..n.end + after;
    }
    (o, n)
}

fn sizes(diff: &FileDiff) -> (u32, u32) {
    diff.chunks.last().map_or((0, 0), |c| (c.a.end, c.b.end))
}

/// Old lines that correspond to new lines `new` (through equal chunks; changed chunks whole).
fn map_new_to_old(diff: &FileDiff, new: Range<u32>) -> Range<u32> {
    let mut out: Option<Range<u32>> = None;
    for c in &diff.chunks {
        let s = new.start.max(c.b.start);
        let e = new.end.min(c.b.end);
        let r = if c.kind == ChunkKind::Equal && c.a.len() == c.b.len() {
            if s >= e {
                continue;
            }
            c.a.start + (s - c.b.start)..c.a.start + (e - c.b.start)
        } else if s < e || (c.b.is_empty() && new.start <= c.b.start && c.b.start < new.end) {
            c.a.clone()
        } else {
            continue;
        };
        out = Some(match out {
            Some(o) => o.start.min(r.start)..o.end.max(r.end),
            None => r,
        });
    }
    out.unwrap_or_else(|| {
        // Only inserted lines: the old position where they go.
        let at = diff.chunks.iter().find(|c| c.b.start >= new.start).map_or(0, |c| c.a.start);
        at..at
    })
}

/// The smallest pair of ranges that covers `old` and `new` and cuts no changed chunk.
fn cover(diff: &FileDiff, old: Range<u32>, new: Range<u32>) -> (Range<u32>, Range<u32>) {
    let mut o: Option<Range<u32>> = None;
    let mut n: Option<Range<u32>> = None;
    let mut add = |a: Range<u32>, b: Range<u32>| {
        o = Some(match o.take() {
            Some(x) => x.start.min(a.start)..x.end.max(a.end),
            None => a,
        });
        n = Some(match n.take() {
            Some(x) => x.start.min(b.start)..x.end.max(b.end),
            None => b,
        });
    };
    let hits = |r: &Range<u32>, c: &Range<u32>| r.start < c.end && c.start < r.end || (r.start == r.end && c.start == r.start && c.end == r.end);
    for c in &diff.chunks {
        let hit_o = old.start < old.end && hits(&old, &c.a);
        let hit_n = new.start < new.end && hits(&new, &c.b);
        if !(hit_o || hit_n) {
            continue;
        }
        if c.kind == ChunkKind::Insert && hit_n {
            // Lines only on the new side: just the asked part (a new file is many units).
            let (s, e) = (new.start.max(c.b.start), new.end.min(c.b.end));
            add(c.a.clone(), s..e);
        } else if c.kind == ChunkKind::Delete && hit_o {
            let (s, e) = (old.start.max(c.a.start), old.end.min(c.a.end));
            add(s..e, c.b.clone());
        } else if c.kind == ChunkKind::Equal && c.a.len() == c.b.len() {
            // Only the overlapping part, on both sides.
            let (s, e) = if hit_n {
                (new.start.max(c.b.start) - c.b.start, new.end.min(c.b.end) - c.b.start)
            } else {
                (old.start.max(c.a.start) - c.a.start, old.end.min(c.a.end) - c.a.start)
            };
            add(c.a.start + s..c.a.start + e, c.b.start + s..c.b.start + e);
        } else {
            add(c.a.clone(), c.b.clone());
        }
    }
    match (o, n) {
        (Some(o), Some(n)) => (o, n),
        _ => (old, new),
    }
}

/// Merge excerpts of the same file that follow each other and overlap or touch.
pub fn merge(excerpts: Vec<Excerpt>) -> Vec<Excerpt> {
    let mut out: Vec<Excerpt> = Vec::new();
    for e in excerpts {
        if let Some(last) = out.last_mut()
            && last.file == e.file
            && last.note.is_none()
            && e.note.is_none()
            && e.new.start <= last.new.end + 2
            && e.old.start <= last.old.end + 2
            && last.new.start <= e.new.start
        {
            last.old.end = last.old.end.max(e.old.end);
            last.new.end = last.new.end.max(e.new.end);
            // The header names what both share: `lib.rs › FileInput` for two of its fields.
            if last.title != e.title {
                let a: Vec<&str> = last.title.split(" › ").collect();
                let b: Vec<&str> = e.title.split(" › ").collect();
                let n = a.iter().zip(&b).take_while(|(x, y)| x == y).count().max(1);
                last.title = a[..n].join(" › ");
            }
            if last.why != e.why {
                last.why = merge_why(&last.why, &e.why);
            }
            continue;
        }
        // The same place again (a unit already shown): skip it.
        if out.iter().any(|x| x.file == e.file && x.old.start <= e.old.start && e.old.end <= x.old.end && x.new.start <= e.new.start && e.new.end <= x.new.end && e.note.is_none()) {
            continue;
        }
        out.push(e);
    }
    out
}

/// "3 lines unread" + "1 line unread" → "4 lines unread"; other reasons are joined.
fn merge_why(a: &str, b: &str) -> String {
    let num = |s: &str| -> Option<(u32, String)> {
        let (n, rest) = s.split_once(' ')?;
        let rest = rest.strip_prefix("lines ").or_else(|| rest.strip_prefix("line "))?;
        Some((n.parse().ok()?, rest.to_string()))
    };
    match (num(a), num(b)) {
        (Some((x, r1)), Some((y, r2))) if r1 == r2 => format!("{} lines {r1}", x + y),
        _ if a.contains(b) => a.to_string(),
        _ => format!("{a}, {b}"),
    }
}

const NOTE_WIDTH: usize = 100;

fn wrap(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for para in text.lines() {
        let mut line = String::new();
        for w in para.split_whitespace() {
            if !line.is_empty() && line.chars().count() + 1 + w.chars().count() > NOTE_WIDTH {
                out.push(std::mem::take(&mut line));
            }
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(w);
        }
        out.push(line);
    }
    out
}

/// The header line of an excerpt.
pub fn header_text(e: &Excerpt) -> String {
    if e.why.is_empty() { format!("── {}", e.title) } else { format!("── {}   · {}", e.title, e.why) }
}

/// Stack `excerpts`. `texts[file]` are the old and new text of each file, `reviews[file]` its
/// analysis (for line identities and units).
pub fn build(excerpts: Vec<Excerpt>, texts: &[[Option<&TextFile>; 2]], reviews: &[&FileReview]) -> Built {
    let mut b = Built { excerpts: excerpts.clone(), ..Default::default() };
    b.review.path = "buffer".into();
    // (file, side, line) → index into the file's lines.
    let index: Vec<HashMap<(usize, u32), usize>> = reviews
        .iter()
        .map(|fr| fr.lines.iter().enumerate().map(|(i, l)| ((l.side.index(), l.line), i)).collect())
        .collect();
    // (file, unit) → unit index in the buffer.
    let mut units: HashMap<(usize, u32), u32> = HashMap::new();
    let mut counts = [0u32; 2];
    for (n, e) in excerpts.iter().enumerate() {
        let n = n as u32;
        let header = header_text(e);
        let note = e.note.as_deref().map(wrap).unwrap_or_default();
        for side in 0..2 {
            let (text, origin) = if side == 0 { (&mut b.old, &mut b.origin[0]) } else { (&mut b.new, &mut b.origin[1]) };
            text.push_str(&header);
            text.push('\n');
            origin.push(Origin::Header(n));
            for l in &note {
                text.push_str("   ");
                text.push_str(l);
                text.push('\n');
                origin.push(Origin::Note(n));
            }
            counts[side] += 1 + note.len() as u32;
            let range = if side == 0 { e.old.clone() } else { e.new.clone() };
            let Some(file) = texts.get(e.file).and_then(|t| t[side]) else { continue };
            for line in range {
                if line >= file.line_count() {
                    break;
                }
                let t = file.line(line);
                text.push_str(t.trim_end_matches(['\n', '\r']));
                text.push('\n');
                origin.push(Origin::Line { file: e.file as u32, line });
                if let Some(&i) = index.get(e.file).and_then(|m| m.get(&(side, line))) {
                    let fr = reviews[e.file];
                    let cl = &fr.lines[i];
                    let key = (e.file, cl.unit);
                    let u = match units.get(&key) {
                        Some(u) => *u,
                        None => {
                            let src = &fr.units[cl.unit as usize];
                            let u = b.review.units.len() as u32;
                            b.review.units.push(Unit {
                                symbol: if src.symbol.is_empty() { fr.path.clone() } else { format!("{} › {}", fr.path, src.symbol) },
                                old: 0..0,
                                new: 0..0,
                                lines: Vec::new(),
                                ..src.clone()
                            });
                            units.insert(key, u);
                            u
                        }
                    };
                    let here = counts[side];
                    let unit = &mut b.review.units[u as usize];
                    let r = if side == 0 { &mut unit.old } else { &mut unit.new };
                    if r.start == r.end {
                        *r = here..here + 1;
                    } else {
                        r.end = here + 1;
                    }
                    unit.lines.push(b.review.lines.len() as u32);
                    b.review.lines.push(ChangedLine { side: if side == 0 { Side::Old } else { Side::New }, line: here, hash: cl.hash, cost: cl.cost, unit: u });
                }
                counts[side] += 1;
            }
        }
        for side in 0..2 {
            let text = if side == 0 { &mut b.old } else { &mut b.new };
            text.push('\n');
            b.origin[side].push(Origin::Gap);
            counts[side] += 1;
        }
    }
    b
}

#[cfg(test)]
mod tests {
    use super::*;
    use fastdiff_core::{DiffOptions, diff_texts};

    fn tf(s: &str) -> TextFile {
        TextFile::from_string(s.to_string())
    }

    #[test]
    fn ranges_cover_changes_and_snap_to_items() {
        let a = tf("a\nb\nfn f() {\n  1\n}\nc\nd\ne\n");
        let b = tf("a\nb\nfn f() {\n  2\n  3\n}\nc\nd\ne\n");
        let d = diff_texts(&a, &b, &DiffOptions::default());
        // Line 3 of the new side changed; with context 1: lines 2..5 old, 2..6 new.
        let (o, n) = excerpt_ranges(&d, &[], 3..4, 3..5, 1, 60);
        assert_eq!((o, n), (2..5, 2..6));
        // Inside fn f (new lines 2..6): the whole item.
        let items = [Item { name: "f".into(), kind: "function".into(), lines: 2..6 }];
        let (o, n) = excerpt_ranges(&d, &items, 3..4, 3..5, 0, 60);
        assert_eq!((o, n), (2..5, 2..6));
    }

    #[test]
    fn new_files_are_cut_per_unit() {
        let a = tf("");
        let b = tf("fn a() {}\n\nfn b() {}\n\nfn c() {}\n");
        let d = diff_texts(&a, &b, &DiffOptions::default());
        let (o, n) = excerpt_ranges(&d, &[], 0..0, 2..3, 0, 60);
        assert_eq!((o, n), (0..0, 2..3));
    }

    #[test]
    fn stacked_texts_map_back() {
        let a = tf("x\nold\ny\n");
        let b = tf("x\nnew\ny\n");
        let fr = FileReview {
            path: "f.rs".into(),
            lines: vec![
                ChangedLine { side: Side::Old, line: 1, hash: 11, cost: 1.0, unit: 0 },
                ChangedLine { side: Side::New, line: 1, hash: 12, cost: 1.0, unit: 0 },
            ],
            units: vec![Unit { symbol: "f".into(), old: 1..2, new: 1..2, hash: 99, lines: vec![0, 1], cost: 2.0, ..Default::default() }],
            ..Default::default()
        };
        let e = Excerpt { file: 0, old: 0..3, new: 0..3, title: "f.rs".into(), why: String::new(), role: Role::Changed, note: Some("why".into()) };
        let built = build(vec![e], &[[Some(&a), Some(&b)]], &[&fr]);
        assert_eq!(built.new, "── f.rs\n   why\nx\nnew\ny\n\n");
        assert_eq!(built.real(Side::New, 3), Some((0, 1)));
        assert_eq!(built.excerpt_at(Side::New, 4), Some(0));
        assert_eq!(built.review.lines.iter().map(|l| (l.line, l.hash)).collect::<Vec<_>>(), vec![(3, 11), (3, 12)]);
        assert_eq!(built.review.units[0].hash, 99);
        assert_eq!(built.review.units[0].new, 3..4);
    }
}
