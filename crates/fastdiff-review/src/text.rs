//! Small text helpers shared by the analysis: normalizing, tokens, comments.

/// The line with whitespace runs collapsed to one space and trimmed: layout changes don't
/// change a line's identity.
pub fn normalize(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    for w in line.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(w);
    }
    out
}

/// A token: an identifier or number run, a string literal, or one punctuation character.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tok<'a> {
    Ident(&'a str),
    Number(&'a str),
    Str(&'a str),
    Punct(char),
}

impl<'a> Tok<'a> {
    pub fn text(&self) -> std::borrow::Cow<'a, str> {
        match *self {
            Tok::Ident(s) | Tok::Number(s) | Tok::Str(s) => s.into(),
            Tok::Punct(c) => c.to_string().into(),
        }
    }
}

/// The tokens of a line, whitespace skipped.
pub fn tokens(line: &str) -> Vec<Tok<'_>> {
    let b = line.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = line[i..].chars().next().unwrap();
        let n = c.len_utf8();
        if c.is_whitespace() {
            i += n;
        } else if c == '_' || c.is_alphabetic() {
            let s = i;
            while i < b.len() {
                let c = line[i..].chars().next().unwrap();
                if c == '_' || c.is_alphanumeric() {
                    i += c.len_utf8();
                } else {
                    break;
                }
            }
            out.push(Tok::Ident(&line[s..i]));
        } else if c.is_ascii_digit() {
            let s = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'.' || b[i] == b'_') {
                i += 1;
            }
            out.push(Tok::Number(&line[s..i]));
        } else if c == '"' || c == '\'' || c == '`' {
            let s = i;
            i += 1;
            while i < b.len() && b[i] != c as u8 {
                i += if b[i] == b'\\' { 2 } else { 1 };
            }
            i = (i + 1).min(b.len());
            // Rust lifetimes ('a) and char literals: a lone quote run is a short token.
            out.push(Tok::Str(&line[s..i]));
        } else {
            out.push(Tok::Punct(c));
            i += n;
        }
    }
    out
}

/// Reading cost of a line in "average lines": by the number of tokens, clamped, so `}` costs
/// almost nothing and a dense condition a lot.
pub fn line_cost(line: &str) -> f32 {
    token_cost(tokens(line).len())
}

pub fn token_cost(n: usize) -> f32 {
    if n == 0 { 0.02 } else { (n as f32 / 7.0).clamp(0.1, 3.0) }
}

/// Words that are never interesting as identifiers (keywords of the common languages).
pub fn is_keyword(w: &str) -> bool {
    matches!(
        w,
        "fn" | "let" | "mut" | "pub" | "use" | "mod" | "impl" | "struct" | "enum" | "trait" | "type" | "const"
            | "static" | "if" | "else" | "for" | "while" | "loop" | "match" | "return" | "break" | "continue"
            | "in" | "as" | "self" | "Self" | "super" | "crate" | "where" | "async" | "await" | "move" | "ref"
            | "true" | "false" | "None" | "Some" | "Ok" | "Err" | "def" | "class" | "import" | "from" | "pass"
            | "lambda" | "with" | "try" | "except" | "finally" | "raise" | "and" | "or" | "not" | "is" | "elif"
            | "func" | "var" | "package" | "go" | "defer" | "chan" | "interface" | "function" | "new"
            | "this" | "null" | "undefined" | "void" | "int" | "string" | "bool" | "public" | "private"
            | "protected" | "export" | "default" | "case" | "switch" | "do" | "catch" | "throw" | "throws"
            | "extends" | "implements" | "static_cast" | "nil" | "end" | "then" | "local" | "require"
            | "unsafe" | "dyn" | "Vec" | "String" | "Option" | "Result" | "Box" | "Arc" | "u8" | "u16" | "u32"
            | "u64" | "usize" | "i32" | "i64" | "f32" | "f64" | "str" | "char" | "yield" | "typeof"
    )
}

/// The identifiers of a line worth linking (no keywords, at least two characters).
pub fn identifiers(line: &str) -> impl Iterator<Item = &str> {
    tokens(line).into_iter().filter_map(|t| match t {
        Tok::Ident(s) if s.len() > 1 && !is_keyword(s) => Some(s),
        _ => None,
    })
}

/// Line comment markers by language (and a guess when the language is unknown).
fn comment_markers(lang: Option<&str>) -> &'static [&'static str] {
    match lang.unwrap_or("") {
        "python" | "ruby" | "bash" | "toml" | "yaml" | "make" | "cmake" | "elixir" | "nix" => &["#"],
        "lua" | "sql" | "haskell" => &["--"],
        "html" | "markdown" | "xml" => &["<!--"],
        "" => &["//", "#", "--", "/*", "*", ";"],
        _ => &["//", "/*", "*", "*/"],
    }
}

/// Whether the line is only a comment (or blank).
pub fn is_comment(line: &str, lang: Option<&str>) -> bool {
    let t = line.trim_start();
    t.is_empty() || comment_markers(lang).iter().any(|m| t.starts_with(m))
}

/// The line with a trailing line comment removed (best effort: markers inside strings are
/// not recognised).
pub fn strip_comment<'a>(line: &'a str, lang: Option<&str>) -> &'a str {
    let markers: &[&str] = match lang.unwrap_or("") {
        "python" | "ruby" | "bash" | "toml" | "yaml" | "elixir" => &["#"],
        "lua" | "sql" => &["--"],
        "" => &["//", "#"],
        _ => &["//"],
    };
    let mut end = line.len();
    for m in markers {
        if let Some(i) = line.find(m) {
            end = end.min(i);
        }
    }
    &line[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_and_cost() {
        let t = tokens("let x = foo(\"a b\", 42);");
        assert_eq!(t.len(), 10, "{t:?}");
        assert!(line_cost("}") < 0.2);
        assert!(line_cost("if a.len() > 3 && b.is_some() && !c.contains(&d) { return Err(e); }") > 2.0);
        assert_eq!(normalize("  a   b\t c "), "a b c");
        assert!(is_comment("   // hi", Some("rust")));
        assert!(!is_comment("x // hi", Some("rust")));
        assert_eq!(identifiers("let settings = Settings::load(&dir);").collect::<Vec<_>>(), ["settings", "Settings", "load", "dir"]);
    }
}
