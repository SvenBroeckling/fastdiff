//! Intra-line (word/char) highlighting for replaced lines.

use std::ops::Range;

use imara_diff::{Algorithm, Diff, Interner, NoSliderHeuristic, Token};

/// Changed byte ranges within each of two lines.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InlineDiff {
    /// Changed byte ranges in the first line.
    pub a: Vec<Range<usize>>,
    /// Changed byte ranges in the second line.
    pub b: Vec<Range<usize>>,
}

/// If more than this fraction of the differing middle changed, word highlighting is noise:
/// the whole middle is returned instead.
const MAX_CHANGED_FRACTION: f64 = 0.6;
/// Equal gaps of at most this many bytes of whitespace between two changes are absorbed.
const MAX_WS_GAP: usize = 2;
/// Single changed tokens up to this length are refined to their differing characters.
const MAX_REFINE_TOKEN: usize = 64;

/// Word-level diff of two lines (tokens: identifier runs, whitespace runs, single punctuation),
/// refined to char level for short tokens. Inputs longer than `max_len` bytes return the whole
/// differing middle (after common prefix/suffix trim) as one range. Cheap: called per visible row.
///
/// Ranges are byte ranges on char boundaries, sorted and non-overlapping. Empty ranges are
/// never returned, so a pure insertion only has ranges on the `b` side.
pub fn inline_diff(a: &str, b: &str, max_len: usize) -> InlineDiff {
    if a == b {
        return InlineDiff::default();
    }
    let prefix = snap_prefix(a, b, common_prefix(a, b));
    let suffix = snap_suffix(
        &a[prefix..],
        &b[prefix..],
        common_suffix(&a[prefix..], &b[prefix..]),
    );
    let am = prefix..a.len() - suffix;
    let bm = prefix..b.len() - suffix;
    let whole = InlineDiff {
        a: non_empty(am.clone()),
        b: non_empty(bm.clone()),
    };
    if a.len() > max_len || b.len() > max_len || am.is_empty() || bm.is_empty() {
        return whole;
    }

    let ta = tokenize(&a[am.clone()], prefix);
    let tb = tokenize(&b[bm.clone()], prefix);
    let mut interner: Interner<&str> = Interner::new(ta.len() + tb.len());
    let before: Vec<Token> = ta.iter().map(|r| interner.intern(&a[r.clone()])).collect();
    let after: Vec<Token> = tb.iter().map(|r| interner.intern(&b[r.clone()])).collect();
    let mut diff = Diff::default();
    diff.compute_with(Algorithm::Myers, &before, &after, interner.num_tokens());
    diff.postprocess_with(&before, &after, NoSliderHeuristic);

    // Hunks as byte ranges, merged across tiny whitespace gaps.
    let mut hunks: Vec<(Range<usize>, Range<usize>, bool)> = Vec::new();
    for h in diff.hunks() {
        let ra = token_span(&ta, h.before.clone(), am.start);
        let rb = token_span(&tb, h.after.clone(), bm.start);
        let single = h.before.len() == 1 && h.after.len() == 1;
        if let Some((la, lb, lsingle)) = hunks.last_mut() {
            let gap = &a[la.end..ra.start];
            if gap.len() <= MAX_WS_GAP && gap.chars().all(char::is_whitespace) {
                la.end = ra.end;
                lb.end = rb.end;
                *lsingle = false;
                continue;
            }
        }
        hunks.push((ra, rb, single));
    }

    let changed: usize = hunks.iter().map(|(ra, rb, _)| ra.len() + rb.len()).sum();
    // A single hunk is never confetti; several that cover most of the middle are.
    if hunks.len() > 1 && changed as f64 > MAX_CHANGED_FRACTION * (am.len() + bm.len()) as f64 {
        return whole;
    }

    let mut out = InlineDiff::default();
    for (mut ra, mut rb, single) in hunks {
        if single && ra.len() <= MAX_REFINE_TOKEN && rb.len() <= MAX_REFINE_TOKEN {
            let (sa, sb) = (&a[ra.clone()], &b[rb.clone()]);
            let p = common_prefix(sa, sb);
            let s = common_suffix(&sa[p..], &sb[p..]);
            // Only refine when a substantial part of the word stays (`value1`→`value2`), not
            // for incidental overlaps like the `y` in `lazy`→`sleepy`.
            if (p + s) * 2 >= sa.len().min(sb.len()) {
                ra = ra.start + p..ra.end - s;
                rb = rb.start + p..rb.end - s;
            }
        }
        out.a.extend(non_empty(ra));
        out.b.extend(non_empty(rb));
    }
    out
}

fn non_empty(r: Range<usize>) -> Vec<Range<usize>> {
    if r.is_empty() { Vec::new() } else { vec![r] }
}

/// Byte span of tokens `toks[range]`; an empty token range maps to the empty position
/// where it would be inserted.
fn token_span(toks: &[Range<usize>], range: Range<u32>, middle_start: usize) -> Range<usize> {
    let (s, e) = (range.start as usize, range.end as usize);
    if s == e {
        let pos = toks
            .get(s)
            .map_or_else(|| toks.last().map_or(middle_start, |t| t.end), |t| t.start);
        return pos..pos;
    }
    toks[s].start..toks[e - 1].end
}

fn is_word_at(s: &str, pos: usize) -> bool {
    s[pos..]
        .chars()
        .next()
        .is_some_and(|c| class(c) == Class::Word)
}

fn is_word_before(s: &str, pos: usize) -> bool {
    s[..pos]
        .chars()
        .next_back()
        .is_some_and(|c| class(c) == Class::Word)
}

/// Move a common prefix back to a word start if it ends inside a word, so whole words are
/// diffed (and refined later only if that is meaningful).
fn snap_prefix(a: &str, b: &str, mut n: usize) -> usize {
    while n > 0 && is_word_before(a, n) && (is_word_at(a, n) || is_word_at(b, n)) {
        n -= a[..n].chars().next_back().map_or(1, char::len_utf8);
    }
    n
}

/// Like [`snap_prefix`] for a common suffix of length `n`.
fn snap_suffix(a: &str, b: &str, mut n: usize) -> usize {
    while n > 0
        && is_word_at(a, a.len() - n)
        && (is_word_before(a, a.len() - n) || is_word_before(b, b.len() - n))
    {
        n -= a[a.len() - n..].chars().next().map_or(1, char::len_utf8);
    }
    n
}

/// Length of the common prefix of `a` and `b`, on a char boundary.
fn common_prefix(a: &str, b: &str) -> usize {
    let n = a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count();
    let mut n = n.min(a.len()).min(b.len());
    while !a.is_char_boundary(n) || !b.is_char_boundary(n) {
        n -= 1;
    }
    n
}

/// Length of the common suffix of `a` and `b`, on a char boundary.
fn common_suffix(a: &str, b: &str) -> usize {
    let n = a
        .bytes()
        .rev()
        .zip(b.bytes().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let mut n = n.min(a.len()).min(b.len());
    while !a.is_char_boundary(a.len() - n) || !b.is_char_boundary(b.len() - n) {
        n -= 1;
    }
    n
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Class {
    Word,
    Space,
    Other,
}

fn class(c: char) -> Class {
    if c.is_alphanumeric() || c == '_' {
        Class::Word
    } else if c.is_whitespace() {
        Class::Space
    } else {
        Class::Other
    }
}

/// Split `s` into word runs, whitespace runs and single other chars. Ranges are offset by
/// `base`.
fn tokenize(s: &str, base: usize) -> Vec<Range<usize>> {
    let mut out = Vec::with_capacity(s.len() / 3 + 1);
    let mut iter = s.char_indices().peekable();
    while let Some((start, c)) = iter.next() {
        let cls = class(c);
        let mut end = start + c.len_utf8();
        if cls != Class::Other {
            while let Some(&(i, d)) = iter.peek() {
                if class(d) != cls {
                    break;
                }
                end = i + d.len_utf8();
                iter.next();
            }
        }
        out.push(base + start..base + end);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check_bounds(a: &str, b: &str, d: &InlineDiff) {
        for r in &d.a {
            assert!(!r.is_empty() && a.is_char_boundary(r.start) && a.is_char_boundary(r.end));
        }
        for r in &d.b {
            assert!(!r.is_empty() && b.is_char_boundary(r.start) && b.is_char_boundary(r.end));
        }
        for w in d.a.windows(2).chain(d.b.windows(2)) {
            assert!(w[0].end <= w[1].start);
        }
    }

    fn texts<'s>(s: &'s str, rs: &[Range<usize>]) -> Vec<&'s str> {
        rs.iter().map(|r| &s[r.clone()]).collect()
    }

    #[test]
    fn equal_lines() {
        assert_eq!(inline_diff("abc", "abc", 1000), InlineDiff::default());
    }

    #[test]
    fn single_word_change() {
        let (a, b) = ("let foo = compute(x, y);", "let foo = compute(x, z);");
        let d = inline_diff(a, b, 1000);
        assert_eq!(texts(a, &d.a), vec!["y"]);
        assert_eq!(texts(b, &d.b), vec!["z"]);
    }

    #[test]
    fn two_separate_words() {
        let (a, b) = (
            "the quick brown fox jumps over the lazy dog",
            "the quick red fox jumps over the sleepy dog",
        );
        let d = inline_diff(a, b, 1000);
        check_bounds(a, b, &d);
        assert_eq!(texts(a, &d.a), vec!["brown", "lazy"]);
        assert_eq!(texts(b, &d.b), vec!["red", "sleepy"]);
    }

    #[test]
    fn refines_word_suffix() {
        let (a, b) = (
            "a = value1 + compute(q) + item7;",
            "a = value2 + compute(q) + item8;",
        );
        let d = inline_diff(a, b, 1000);
        assert_eq!(texts(a, &d.a), vec!["1", "7"]);
        assert_eq!(texts(b, &d.b), vec!["2", "8"]);
    }

    #[test]
    fn single_token_refined() {
        let (a, b) = ("call(value1)", "call(value2)");
        let d = inline_diff(a, b, 1000);
        assert_eq!(texts(a, &d.a), vec!["1"]);
        let (a, b) = ("x = colour;", "x = color;");
        let d = inline_diff(a, b, 1000);
        assert!(d.a.is_empty() || texts(a, &d.a) == vec!["u"]);
        let (a, b) = ("x = foo;", "x = bar;");
        let d = inline_diff(a, b, 1000);
        assert_eq!(texts(a, &d.a), vec!["foo"]);
    }

    #[test]
    fn insertion_only() {
        let (a, b) = ("foo(a)", "foo(a, b)");
        let d = inline_diff(a, b, 1000);
        assert!(d.a.is_empty());
        assert_eq!(texts(b, &d.b), vec![", b"]);
    }

    #[test]
    fn merges_tiny_gaps() {
        let (a, b) = (
            "f(alpha beta, keep this part, z1)",
            "f(gamma delta, keep this part, z2)",
        );
        let d = inline_diff(a, b, 1000);
        assert_eq!(texts(a, &d.a), vec!["alpha beta", "1"]);
        assert_eq!(texts(b, &d.b), vec!["gamma delta", "2"]);
    }

    #[test]
    fn mostly_changed_returns_middle() {
        let (a, b) = (
            "x completely different words here y",
            "x nothing alike at all now y",
        );
        let d = inline_diff(a, b, 1000);
        assert_eq!(d.a, vec![2..a.len() - 2]);
        assert_eq!(d.b, vec![2..b.len() - 2]);
    }

    #[test]
    fn max_len_cap() {
        let a = "a".repeat(50) + " X " + &"b".repeat(50) + " tail one";
        let b = "a".repeat(50) + " Y " + &"b".repeat(50) + " tail two";
        let d = inline_diff(&a, &b, 20);
        assert_eq!(d.a, vec![51..a.len()]);
        assert_eq!(d.b, vec![51..b.len()]);
    }

    #[test]
    fn multibyte_boundaries() {
        // 'ä' (C3 A4) vs 'ö' (C3 B6) share the first byte.
        let (a, b) = ("grün ä und mehr", "grün ö und mehr");
        let d = inline_diff(a, b, 1000);
        check_bounds(a, b, &d);
        assert_eq!(texts(a, &d.a), vec!["ä"]);
        assert_eq!(texts(b, &d.b), vec!["ö"]);
        let (a, b) = ("日本語のテキスト text 東京", "日本語のテキスト test 京都");
        let d = inline_diff(a, b, 1000);
        check_bounds(a, b, &d);
        let (a, b) = ("€uro 😀 x", "€uro 😃 y");
        let d = inline_diff(a, b, 1000);
        check_bounds(a, b, &d);
        let d = inline_diff(a, b, 3);
        check_bounds(a, b, &d);
    }

    #[test]
    fn random_char_boundaries() {
        let pieces = ["a", "ä", "ö", "😀", " ", "_", "(", "日", "x1", "  "];
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..2000 {
            let mut a = String::new();
            let mut b = String::new();
            for _ in 0..(next() % 12) {
                a.push_str(pieces[(next() % 10) as usize]);
            }
            for _ in 0..(next() % 12) {
                b.push_str(pieces[(next() % 10) as usize]);
            }
            let d = inline_diff(&a, &b, (next() % 40) as usize);
            check_bounds(&a, &b, &d);
        }
    }
}
