//! Character-wise selections in the file view: vim text objects (`iw`, `a(`, `i"`, …) and the
//! text a selection copies. Pure functions over lines, so they can be tested without a window.

/// Vim character classes for word motions: 0 blank, 1 punctuation, 2 word characters.
pub fn char_class(c: char) -> u8 {
    if c.is_whitespace() {
        0
    } else if c.is_alphanumeric() || c == '_' {
        2
    } else {
        1
    }
}

/// A position in the lines given to [`find`]: line index and char index in that line.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pos {
    pub line: usize,
    pub col: usize,
}

impl Pos {
    pub fn new(line: usize, col: usize) -> Self {
        Pos { line, col }
    }
}

/// What a text object selects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Object {
    /// `w`: a run of word characters, of punctuation or of blanks.
    Word,
    /// `W`: a run of non-blank characters.
    BigWord,
    /// A bracket pair: `(` `)`, `[` `]`, `{` `}`, `<` `>`. May span lines, respects nesting.
    Pair(char, char),
    /// A quoted string within the line: `"`, `'` or `` ` ``.
    Quote(char),
}

impl Object {
    /// The object for the key typed after `i` or `a`.
    pub fn from_key(key: char) -> Option<Object> {
        Some(match key {
            'w' => Object::Word,
            'W' => Object::BigWord,
            '(' | ')' | 'b' => Object::Pair('(', ')'),
            '[' | ']' => Object::Pair('[', ']'),
            '{' | '}' | 'B' => Object::Pair('{', '}'),
            '<' | '>' => Object::Pair('<', '>'),
            '"' | '\'' | '`' => Object::Quote(key),
            _ => return None,
        })
    }

    /// Only word and quote objects stay within one line.
    pub fn multi_line(self) -> bool {
        matches!(self, Object::Pair(..))
    }
}

/// The range (both ends inclusive) text object `obj` covers at `cursor`; `around` is vim's
/// `a…`, else `i…`. `current` is the visual selection (inclusive): a bracket object that would
/// not grow it selects the enclosing pair instead, so `vi)i)` widens. None: no such object at
/// the cursor (the selection then stays as it is).
pub fn find(lines: &[Vec<char>], cursor: Pos, obj: Object, around: bool, current: Option<(Pos, Pos)>) -> Option<(Pos, Pos)> {
    let chars = lines.get(cursor.line)?;
    let at_line = |(s, e): (usize, usize)| (Pos::new(cursor.line, s), Pos::new(cursor.line, e));
    match obj {
        Object::Word => word(chars, cursor.col, false, around).map(at_line),
        Object::BigWord => word(chars, cursor.col, true, around).map(at_line),
        Object::Quote(q) => quote(chars, cursor.col, q, around).map(at_line),
        Object::Pair(open, close) => pair(lines, cursor, open, close, around, current),
    }
}

fn word(chars: &[char], col: usize, big: bool, around: bool) -> Option<(usize, usize)> {
    if chars.is_empty() {
        return None;
    }
    let class = |c: char| if big { if c.is_whitespace() { 0 } else { 2 } } else { char_class(c) };
    let len = chars.len();
    let col = col.min(len - 1);
    let k = class(chars[col]);
    let (mut s, mut e) = (col, col);
    while s > 0 && class(chars[s - 1]) == k {
        s -= 1;
    }
    while e + 1 < len && class(chars[e + 1]) == k {
        e += 1;
    }
    if !around {
        return Some((s, e));
    }
    if k == 0 {
        // Blanks and the word after them.
        if e + 1 < len {
            let next = class(chars[e + 1]);
            while e + 1 < len && class(chars[e + 1]) == next {
                e += 1;
            }
        }
    } else if e + 1 < len && class(chars[e + 1]) == 0 {
        // The word and the blanks after it…
        while e + 1 < len && class(chars[e + 1]) == 0 {
            e += 1;
        }
    } else {
        // …or, at the end of the line, the blanks before it.
        while s > 0 && class(chars[s - 1]) == 0 {
            s -= 1;
        }
    }
    Some((s, e))
}

fn quote(chars: &[char], col: usize, q: char, around: bool) -> Option<(usize, usize)> {
    // Quotes pair up from the start of the line; a backslash escapes the next char.
    let mut quotes = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' {
            i += 2;
            continue;
        }
        if chars[i] == q {
            quotes.push(i);
        }
        i += 1;
    }
    // The pair around the cursor, else the next one after it (like vim).
    let &[a, b] = quotes.as_chunks::<2>().0.iter().find(|&&[_, b]| b >= col)?;
    if !around {
        return (a + 1 < b).then(|| (a + 1, b - 1));
    }
    let (mut s, mut e) = (a, b);
    if e + 1 < chars.len() && chars[e + 1].is_whitespace() {
        while e + 1 < chars.len() && chars[e + 1].is_whitespace() {
            e += 1;
        }
    } else {
        while s > 0 && chars[s - 1].is_whitespace() {
            s -= 1;
        }
    }
    Some((s, e))
}

fn char_at(lines: &[Vec<char>], p: Pos) -> Option<char> {
    lines.get(p.line)?.get(p.col).copied()
}

/// The unmatched `open` before `from` (exclusive), skipping nested pairs.
fn open_before(lines: &[Vec<char>], from: Pos, open: char, close: char) -> Option<Pos> {
    let mut depth = 0usize;
    let mut line = from.line;
    let mut end = from.col.min(lines.get(line)?.len());
    loop {
        let chars = &lines[line];
        for col in (0..end).rev() {
            match chars[col] {
                c if c == close => depth += 1,
                c if c == open => {
                    if depth == 0 {
                        return Some(Pos::new(line, col));
                    }
                    depth -= 1;
                }
                _ => {}
            }
        }
        if line == 0 {
            return None;
        }
        line -= 1;
        end = lines[line].len();
    }
}

/// The `close` matching the `open` at `from`.
fn close_after(lines: &[Vec<char>], from: Pos, open: char, close: char) -> Option<Pos> {
    let mut depth = 0usize;
    let mut line = from.line;
    let mut start = from.col + 1;
    while line < lines.len() {
        let chars = &lines[line];
        for (col, &c) in chars.iter().enumerate().skip(start) {
            if c == open {
                depth += 1;
            } else if c == close {
                if depth == 0 {
                    return Some(Pos::new(line, col));
                }
                depth -= 1;
            }
        }
        line += 1;
        start = 0;
    }
    None
}

/// Between the brackets at `o` and `c`, like vim: a bracket that ends its line, or a closing
/// one with only blanks before it, leaves its line out. None if nothing is between them.
fn inner(lines: &[Vec<char>], o: Pos, c: Pos) -> Option<(Pos, Pos)> {
    let start = if o.col + 1 >= lines[o.line].len() { Pos::new(o.line + 1, 0) } else { Pos::new(o.line, o.col + 1) };
    let blank_before = lines[c.line][..c.col].iter().all(|ch| ch.is_whitespace());
    let end = if (blank_before && c.line > start.line) || c.col == 0 {
        if c.line == 0 {
            return None;
        }
        Pos::new(c.line - 1, lines[c.line - 1].len().saturating_sub(1))
    } else {
        Pos::new(c.line, c.col - 1)
    };
    (start <= end && start.line <= end.line).then_some((start, end))
}

fn pair(lines: &[Vec<char>], cursor: Pos, open: char, close: char, around: bool, current: Option<(Pos, Pos)>) -> Option<(Pos, Pos)> {
    let mut o = if char_at(lines, cursor) == Some(open) { cursor } else { open_before(lines, cursor, open, close)? };
    loop {
        let c = close_after(lines, o, open, close)?;
        let range = if around { Some((o, c)) } else { inner(lines, o, c) };
        match (range, current) {
            // Already selected (or empty): the enclosing pair.
            (Some((s, e)), Some((cs, ce))) if s >= cs && e <= ce => {}
            (None, Some(_)) => {}
            (range, _) => return range,
        }
        o = open_before(lines, o, open, close)?;
    }
}

/// A char-wise selection over display rows: from `start` to `end` (row, char column), `end`
/// exclusive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub start: (u32, u32),
    pub end: (u32, u32),
}

impl Span {
    /// The span between two ends in either order; `inclusive` (vim) takes in the char at the
    /// later end.
    pub fn between(a: (u32, u32), b: (u32, u32), inclusive: bool) -> Span {
        let (start, end) = if a <= b { (a, b) } else { (b, a) };
        Span { start, end: (end.0, end.1 + inclusive as u32) }
    }

    pub fn is_empty(&self) -> bool {
        self.start >= self.end
    }

    /// The chars of row `row`'s line the span covers (`end` may lie past the line's end), and
    /// whether the line break after them is selected too.
    pub fn on_row(&self, row: u32) -> Option<(usize, usize, bool)> {
        if row < self.start.0 || row > self.end.0 {
            return None;
        }
        let s = if row == self.start.0 { self.start.1 as usize } else { 0 };
        let (e, eol) = if row == self.end.0 { (self.end.1 as usize, false) } else { (usize::MAX, true) };
        Some((s, e, eol))
    }
}

/// The text of a char-wise selection. `lines` holds one entry per line from the span's first
/// row to its last, `None` where a row shows no line in the selection's pane (a filler row of
/// the other side): those add nothing. The first entry starts at char `start_col`, the last
/// one ends before char `end_col`; lines are joined with `\n`.
pub fn chars_text(lines: &[Option<&str>], start_col: usize, end_col: usize) -> String {
    let last = lines.len().saturating_sub(1);
    let mut parts: Vec<&str> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let Some(text) = line else { continue };
        let s = if i == 0 { start_col } else { 0 };
        let e = if i == last { end_col } else { usize::MAX };
        parts.push(char_slice(text, s, e));
    }
    parts.join("\n")
}

/// Chars `s..e` of `text` (clamped to its length).
fn char_slice(text: &str, s: usize, e: usize) -> &str {
    let byte = |n: usize| text.char_indices().nth(n).map_or(text.len(), |(b, _)| b);
    let (s, e) = (byte(s), byte(e));
    if s < e { &text[s..e] } else { "" }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &str) -> Vec<Vec<char>> {
        text.split('\n').map(|l| l.chars().collect()).collect()
    }

    /// The text a found range covers, for readable assertions.
    fn text(ls: &[Vec<char>], r: Option<(Pos, Pos)>) -> Option<String> {
        let (s, e) = r?;
        let strs: Vec<String> = ls.iter().map(|l| l.iter().collect()).collect();
        let rows: Vec<Option<&str>> = (s.line..=e.line).map(|i| Some(strs[i].as_str())).collect();
        Some(chars_text(&rows, s.col, e.col + 1))
    }

    fn obj(src: &str, line: usize, col: usize, key: char, around: bool) -> Option<String> {
        let ls = lines(src);
        text(&ls, find(&ls, Pos::new(line, col), Object::from_key(key).unwrap(), around, None))
    }

    #[test]
    fn words() {
        let s = "let foo_bar = baz(1);";
        assert_eq!(obj(s, 0, 5, 'w', false).as_deref(), Some("foo_bar"));
        assert_eq!(obj(s, 0, 5, 'w', true).as_deref(), Some("foo_bar "));
        assert_eq!(obj(s, 0, 3, 'w', false).as_deref(), Some(" "), "iw on a blank: the blanks");
        assert_eq!(obj(s, 0, 3, 'w', true).as_deref(), Some(" foo_bar"), "aw on a blank: blanks and the next word");
        assert_eq!(obj(s, 0, 17, 'w', false).as_deref(), Some("("), "punctuation is a word of its own");
        assert_eq!(obj(s, 0, 15, 'W', false).as_deref(), Some("baz(1);"));
        assert_eq!(obj("a  end", 0, 4, 'w', true).as_deref(), Some("  end"), "at the line end: the blanks before");
        assert_eq!(obj("", 0, 0, 'w', false), None, "empty line");
        assert_eq!(obj("ab", 0, 9, 'w', false).as_deref(), Some("ab"), "a column past the end counts as the last char");
    }

    #[test]
    fn brackets_nest_and_span_lines() {
        let s = "f(a, g(b, c), d)";
        assert_eq!(obj(s, 0, 7, ')', false).as_deref(), Some("b, c"));
        assert_eq!(obj(s, 0, 7, '(', true).as_deref(), Some("(b, c)"));
        assert_eq!(obj(s, 0, 3, 'b', false).as_deref(), Some("a, g(b, c), d"), "outside the inner pair");
        assert_eq!(obj(s, 0, 14, ')', false).as_deref(), Some("a, g(b, c), d"));
        // The cursor on a bracket: its own pair.
        assert_eq!(obj(s, 0, 6, ')', false).as_deref(), Some("b, c"), "on the open bracket");
        assert_eq!(obj(s, 0, 11, ')', false).as_deref(), Some("b, c"), "on the close bracket");
        assert_eq!(obj(s, 0, 15, ')', true).as_deref(), Some("(a, g(b, c), d)"));
        // Several lines; brackets that end or start their line leave it out.
        let m = "fn f() {\n    let x = [1,\n        2];\n    x\n}";
        assert_eq!(obj(m, 3, 4, '{', false).as_deref(), Some("    let x = [1,\n        2];\n    x"));
        assert_eq!(obj(m, 3, 4, 'B', true).as_deref(), Some("{\n    let x = [1,\n        2];\n    x\n}"));
        assert_eq!(obj(m, 2, 8, ']', false).as_deref(), Some("1,\n        2"));
        assert_eq!(obj("a <b> c", 0, 3, '>', false).as_deref(), Some("b"));
    }

    #[test]
    fn no_match_changes_nothing() {
        assert_eq!(obj("no brackets here", 0, 3, '(', false), None);
        assert_eq!(obj("(unclosed", 0, 3, ')', false), None);
        assert_eq!(obj("closed) only", 0, 2, ')', false), None);
        assert_eq!(obj("f()", 0, 1, '(', false), None, "nothing between the brackets");
        assert_eq!(obj("f()", 0, 1, '(', true).as_deref(), Some("()"));
        assert_eq!(obj("no quotes", 0, 1, '"', false), None);
        assert_eq!(obj("x", 5, 0, 'w', false), None, "a line outside the text");
    }

    #[test]
    fn repeated_pairs_grow() {
        let ls = lines("f(a, g(b, c), d)");
        let at = Pos::new(0, 7);
        let first = find(&ls, at, Object::Pair('(', ')'), false, None);
        assert_eq!(text(&ls, first).as_deref(), Some("b, c"));
        let second = find(&ls, at, Object::Pair('(', ')'), false, first);
        assert_eq!(text(&ls, second).as_deref(), Some("a, g(b, c), d"));
        assert_eq!(find(&ls, at, Object::Pair('(', ')'), false, second), None, "no pair encloses that");
        let a = find(&ls, at, Object::Pair('(', ')'), true, None);
        let a2 = find(&ls, at, Object::Pair('(', ')'), true, a);
        assert_eq!(text(&ls, a2).as_deref(), Some("(a, g(b, c), d)"));
    }

    #[test]
    fn quotes() {
        let s = r#"say("hi there", 'x', `y`) "#;
        assert_eq!(obj(s, 0, 7, '"', false).as_deref(), Some("hi there"));
        assert_eq!(obj(s, 0, 7, '"', true).as_deref(), Some("\"hi there\""), "no blank after: none before either");
        assert_eq!(obj(s, 0, 4, '"', false).as_deref(), Some("hi there"), "on the opening quote");
        assert_eq!(obj(s, 0, 13, '"', false).as_deref(), Some("hi there"), "on the closing quote");
        assert_eq!(obj(s, 0, 0, '"', false).as_deref(), Some("hi there"), "before the first pair: the next one");
        assert_eq!(obj(s, 0, 17, '\'', false).as_deref(), Some("x"));
        assert_eq!(obj(s, 0, 22, '`', false).as_deref(), Some("y"));
        assert_eq!(obj(r#"a "b\"c" d"#, 0, 4, '"', false).as_deref(), Some(r#"b\"c"#), "escaped quotes");
        assert_eq!(obj(r#"x = "a" "#, 0, 5, '"', true).as_deref(), Some("\"a\" "), "blanks after");
        assert_eq!(obj(r#"x = "a""#, 0, 5, '"', true).as_deref(), Some(" \"a\""), "else blanks before");
        assert_eq!(obj(r#"say("hi""#, 0, 7, '"', false).as_deref(), Some("hi"));
        assert_eq!(obj(r#"a "" b"#, 0, 2, '"', false), None, "empty quotes");
    }

    #[test]
    fn spans() {
        let s = Span::between((3, 5), (1, 2), false);
        assert_eq!(s, Span { start: (1, 2), end: (3, 5) });
        let s = Span::between((1, 2), (1, 2), true);
        assert_eq!(s.end, (1, 3), "inclusive: the char under the cursor");
        assert!(!s.is_empty());
        assert!(Span::between((1, 2), (1, 2), false).is_empty());
        let s = Span::between((1, 2), (3, 4), false);
        assert_eq!(s.on_row(0), None);
        assert_eq!(s.on_row(1), Some((2, usize::MAX, true)));
        assert_eq!(s.on_row(2), Some((0, usize::MAX, true)));
        assert_eq!(s.on_row(3), Some((0, 4, false)));
        assert_eq!(s.on_row(4), None);
    }

    #[test]
    fn copied_text() {
        // Within one line, partial lines, several lines.
        assert_eq!(chars_text(&[Some("alpha beta")], 2, 7), "pha b");
        assert_eq!(chars_text(&[Some("one"), Some("two"), Some("three")], 1, 2), "ne\ntwo\nth");
        // Ending at the start of a line takes the line break before it.
        assert_eq!(chars_text(&[Some("one"), Some("two")], 0, 0), "one\n");
        // Ends past the line end are clamped.
        assert_eq!(chars_text(&[Some("ab"), Some("cd")], 5, 99), "\ncd");
        // Tabs are one char each; wide and multibyte chars too.
        assert_eq!(chars_text(&[Some("\tx\ty")], 1, 3), "x\t");
        assert_eq!(chars_text(&[Some("日本語のテキスト")], 2, 4), "語の");
        assert_eq!(chars_text(&[Some("aé😀b")], 1, 3), "é😀");
        // Split view: filler rows (no line in this pane) add nothing, also at either end.
        assert_eq!(chars_text(&[Some("abc"), None, None, Some("def")], 1, 2), "bc\nde");
        assert_eq!(chars_text(&[None, Some("abc"), Some("def")], 2, 1), "abc\nd", "a filler first row: from the next line's start");
        assert_eq!(chars_text(&[Some("abc"), Some("def"), None], 1, 0), "bc\ndef", "a filler last row: to the previous line's end");
        assert_eq!(chars_text(&[None], 0, 3), "");
        // Unified view: each row is the line it shows, whichever side it comes from.
        assert_eq!(chars_text(&[Some("removed"), Some("added")], 3, 3), "oved\nadd");
    }
}
