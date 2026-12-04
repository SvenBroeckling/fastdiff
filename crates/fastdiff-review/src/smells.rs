//! Smells worth a look: heuristic findings about a change. Weakened tests, swallowed errors,
//! placeholders, unsafe surface, dead and duplicate code, dangling references, signature
//! changes and outliers of systematic edits. Generated files are skipped.

use std::collections::{HashMap, HashSet};
use std::hash::Hasher;
use std::sync::LazyLock;

use fastdiff_core::{ChunkKind, TextFile};
use regex::Regex;
use xxhash_rust::xxh3::Xxh3;

use crate::noise::{code_tokens, is_comment_line, line_text, outliers};
use crate::text::{Tok, normalize, tokens};
use crate::units::is_test;
use crate::{Analysis, FileInput, Finding, Item, Noise, Severity, Side};

fn re(s: &str) -> Regex {
    Regex::new(s).expect("valid regex")
}

static ASSERT: LazyLock<Regex> = LazyLock::new(|| {
    re(r"\bassert\w*|\bdebug_assert\w*|(?:^|[^.\w])expect\s*\(|\.should\b|\bXCTAssert\w*|\bt\.(?:Error|Errorf|Fatal|Fatalf)\b")
});
/// Markers that disable or narrow tests. `.skip(` and `.only(` only on test-framework
/// receivers, so `iter().skip(1)` and `queryset.only(...)` don't count.
static SKIP: LazyLock<Regex> = LazyLock::new(|| {
    re(r"#\[ignore\b|@(?:\w+\.)*(?:skip\w*|xfail)\b|\bpytest\.(?:skip|xfail)\s*\(|\bxfail\b|\b(?:it|describe|test|context|suite)\.(?:skip|only)\s*\(|(?:^|[^.\w])(?:xit|xdescribe|fdescribe)\s*\(|\bthis\.skip\s*\(|\bt\.Skip\w*\s*\(|@Disabled\b|@Ignore\b")
});
static PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| {
    re(r"\btodo!\s*\(|\bunimplemented!\s*\(|\bTODO\b|\bFIXME\b|\bXXX\b|\bNotImplementedError\b|(?i:in a real implementation)")
});
static SWALLOW: LazyLock<[(Regex, &str); 6]> = LazyLock::new(|| {
    [
        (re(r"\bunwrap_or_default\s*\(\s*\)"), "`unwrap_or_default()` hides an error or a missing value."),
        (re(r"\blet\s+_\s*="), "`let _ =` discards a result, and with it any error."),
        (re(r"\.ok\(\)\s*;"), "`.ok();` throws the error away."),
        (re(r"\|\|\s*true\b"), "`|| true` ignores a failing command."),
        (re(r"\bcatch\b\s*(?:\([^)]*\))?\s*\{\s*\}"), "An empty `catch` block swallows the error."),
        (re(r"^\s*except(?:\s+(?:Exception|BaseException)(?:\s+as\s+\w+)?)?\s*:\s*pass\b"), "`except` with `pass` swallows the error."),
    ]
});
/// A `catch` or `except` line whose block follows on the next lines.
static CATCH_OPEN: LazyLock<Regex> = LazyLock::new(|| re(r"\bcatch\b\s*(?:\([^)]*\))?\s*\{\s*$"));
static EXCEPT_OPEN: LazyLock<Regex> =
    LazyLock::new(|| re(r"^\s*except(?:\s+(?:Exception|BaseException)(?:\s+as\s+\w+)?)?\s*:\s*$"));
static UNSAFE: LazyLock<Regex> = LazyLock::new(|| re(r"\bunsafe\b"));
static EVAL: LazyLock<Regex> = LazyLock::new(|| re(r"(?:^|[^.\w])(eval|exec)\s*\("));
static COMMAND: LazyLock<Regex> = LazyLock::new(|| {
    re(r"\bCommand::new\b|\bsubprocess\b|\bos\.system\b|\bos\.popen\b|\bchild_process\b|\bshell\s*=\s*True\b")
});
static SQL: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)\b(?:select\b.+?\bfrom|insert\s+into|update\s+\w+\s+set|delete\s+from)\b")
});
static FORMAT_CALL: LazyLock<Regex> =
    LazyLock::new(|| re(r#"\bformat!|\bformat\s*\(|\.format\s*\(|\bSprintf\b|\bString\.format\b|\$""#));
static TOML_HEADER_DEP: LazyLock<Regex> = LazyLock::new(|| re(r"(?:^|\.)[\w-]*dependencies\.([\w-]+)$"));
static JSON_DEPS_OPEN: LazyLock<Regex> = LazyLock::new(|| re(r#""\w*[dD]ependencies"\s*:\s*\{"#));
static JSON_KEY: LazyLock<Regex> = LazyLock::new(|| re(r#"^"([^"]+)"\s*:"#));
static QUOTED_NAME: LazyLock<Regex> = LazyLock::new(|| re(r#"["']([A-Za-z0-9_.\-]+)"#));
static REQ_NAME: LazyLock<Regex> = LazyLock::new(|| re(r"^[A-Za-z0-9_.\-]+"));

/// Names that are called by traits, frameworks or conventions rather than by name.
const CONVENTIONAL: &[&str] = &[
    "main", "new", "default", "fmt", "drop", "from", "into", "try_from", "from_str", "eq", "ne", "cmp",
    "partial_cmp", "hash", "clone", "deref", "deref_mut", "next", "poll", "index", "index_mut", "as_ref",
    "as_mut", "borrow", "serialize", "deserialize", "render", "build", "run", "call", "init", "setup",
    "setUp", "tearDown", "constructor", "toString", "equals", "hashCode", "test", "tests",
];

fn conventional(name: &str) -> bool {
    CONVENTIONAL.contains(&name) || (name.starts_with("__") && name.ends_with("__"))
}

fn is_fn_kind(kind: &str) -> bool {
    kind.contains("function") || kind.contains("method") || kind == "fn"
}

/// Findings collected so far, without duplicates per (kind, file, side, line).
#[derive(Default)]
struct Out {
    list: Vec<Finding>,
    seen: HashSet<(&'static str, u32, Side, u32)>,
}

impl Out {
    #[allow(clippy::too_many_arguments)]
    fn add(&mut self, kind: &'static str, severity: Severity, file: usize, side: Side, line: u32, message: String, related: Option<(String, u32)>) {
        if self.seen.insert((kind, file as u32, side, line)) {
            self.list.push(Finding { kind: kind.into(), severity, file: file as u32, side, line, message, related });
        }
    }
}

/// Find smells in a comparison whose units and noise are already known.
pub fn find(files: &[FileInput], a: &Analysis) -> Vec<Finding> {
    let mut out = Out::default();
    // Normalized changed lines of each side: an "added" line that was also removed somewhere
    // was moved or re-indented, not written.
    let mut changed: [HashSet<String>; 2] = Default::default();
    for (f, fr) in files.iter().zip(&a.files).filter(|(_, fr)| !fr.generated) {
        for l in &fr.lines {
            changed[l.side.index()].insert(normalize(line_text(f, l.side, l.line)));
        }
    }
    let [removed, added] = &changed;
    for (fi, f) in files.iter().enumerate() {
        if a.files[fi].generated {
            continue;
        }
        added_lines(fi, f, a, removed, &mut out);
        asserts(fi, f, a, added, removed, &mut out);
        removed_question_marks(fi, f, &mut out);
        dependencies(fi, f, a, &mut out);
        ci_and_permissions(fi, f, a, &mut out);
        signature_changes(fi, f, a, &mut out);
    }
    items(files, a, &mut out);
    for o in outliers(files, a) {
        let unit = &a.files[o.file].units[o.unit];
        let size = a.files.iter().flat_map(|f| &f.units).filter(|u| u.noise == Some(Noise::Systematic { group: o.group })).count();
        let ex = &a.files[o.example.0].units[o.example.1];
        out.add(
            "outlier",
            Severity::Medium,
            o.file,
            Side::New,
            unit.new.start,
            format!("This edit looks like the {size} edits of systematic group {} but differs from them.", o.group),
            Some((a.files[o.example.0].path.clone(), ex.new.start)),
        );
    }
    let mut list = out.list;
    list.sort_by(|x, y| (x.file, x.line, x.side, &x.kind).cmp(&(y.file, y.line, y.side, &y.kind)));
    list
}

/// Detectors on added lines: placeholders, swallowed errors, unsafe surface, skipped tests.
fn added_lines(fi: usize, f: &FileInput, a: &Analysis, removed: &HashSet<String>, out: &mut Out) {
    let fr = &a.files[fi];
    for l in fr.lines.iter().filter(|l| l.side == Side::New) {
        let noise = &fr.units[l.unit as usize].noise;
        if matches!(noise, Some(Noise::Format | Noise::Generated | Noise::Moved { .. })) {
            continue;
        }
        let s = line_text(f, Side::New, l.line);
        if removed.contains(&normalize(s)) {
            continue;
        }
        // Markers inside string literals are data (a list of patterns, a test fixture).
        let code = code_only(s);
        let s = code.as_str();
        if let Some(m) = placeholder(f, l.line, line_text(f, Side::New, l.line), s) {
            out.add("placeholder", Severity::Medium, fi, Side::New, l.line, m, None);
        }
        if noise == &Some(Noise::Comment) || is_comment_line(s, f.lang) {
            continue;
        }
        if let Some(m) = swallowed(f, l.line, s) {
            out.add("swallowed_error", Severity::Medium, fi, Side::New, l.line, m.into(), None);
        }
        // SQL building is about what is in the strings.
        if let Some(m) = unsafe_code(line_text(f, Side::New, l.line)) {
            out.add("unsafe", Severity::Medium, fi, Side::New, l.line, m, None);
        }
        if let Some(m) = SKIP.find(s) {
            let msg = format!("`{}` disables or narrows tests.", m.as_str().trim());
            out.add("weakened_test", Severity::High, fi, Side::New, l.line, msg, None);
        }
    }
}

/// The next non-blank line of the new side after `l`.
fn next_line<'a>(f: &FileInput<'a>, l: u32) -> Option<&'a str> {
    let n = f.new?.line_count();
    (l + 1..n).map(|x| line_text(f, Side::New, x)).find(|s| !s.trim().is_empty())
}

/// `s` with the contents of its string literals blanked out (quotes stay).
fn code_only(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        // Rust raw strings: r"…", r#"…"#.
        if c == b'r' && (i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_')) {
            let mut j = i + 1;
            while j < b.len() && b[j] == b'#' {
                j += 1;
            }
            if j < b.len() && b[j] == b'"' {
                let hashes = j - i - 1;
                let close: String = std::iter::once('"').chain(std::iter::repeat_n('#', hashes)).collect();
                let end = s[j + 1..].find(&close).map_or(b.len(), |e| j + 1 + e);
                out.push_str(&s[i..=j]);
                out.extend(std::iter::repeat_n(' ', s[j + 1..end].chars().count()));
                out.push_str(&s[end..(end + close.len()).min(b.len())]);
                i = (end + close.len()).min(b.len());
                continue;
            }
        }
        if c == b'"' || c == b'`' {
            out.push(c as char);
            let mut j = i + 1;
            while j < b.len() && b[j] != c {
                if b[j] == b'\\' {
                    j += 1;
                }
                j += 1;
            }
            let end = j.min(b.len());
            out.extend(std::iter::repeat_n(' ', s[i + 1..end].chars().count()));
            if end < b.len() {
                out.push(c as char);
            }
            i = end + 1;
            continue;
        }
        let ch = s[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn placeholder(f: &FileInput, l: u32, raw: &str, s: &str) -> Option<String> {
    if let Some(m) = PLACEHOLDER.find(s) {
        return Some(format!("Placeholder `{}` added.", m.as_str().trim()));
    }
    // "placeholder" in a comment or a string, not in `placeholder="Name"` attributes.
    let comment_part = if is_comment_line(raw, f.lang) { raw } else { raw.get(crate::text::strip_comment(raw, f.lang).len()..).unwrap_or("") };
    let in_string = tokens(raw).iter().any(|t| matches!(t, Tok::Str(x) if x.to_ascii_lowercase().contains("placeholder")));
    if comment_part.to_ascii_lowercase().contains("placeholder") || in_string {
        return Some("Placeholder text added.".into());
    }
    // `pass` as the whole body of a Python function.
    if f.lang == Some("python") && raw.trim() == "pass" && python_body_start(f, l) {
        return Some("Function body is only `pass`.".into());
    }
    None
}

/// Whether the closest code line above `l` (skipping blanks, comments and docstrings) is a
/// `def` line.
fn python_body_start(f: &FileInput, l: u32) -> bool {
    for x in (0..l).rev() {
        let t = line_text(f, Side::New, x).trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with("\"\"\"") || t.starts_with("'''") || t.ends_with("\"\"\"") {
            continue;
        }
        return (t.starts_with("def ") || t.starts_with("async def ")) && t.ends_with(':');
    }
    false
}

fn swallowed(f: &FileInput, l: u32, s: &str) -> Option<&'static str> {
    if let Some((_, m)) = SWALLOW.iter().find(|(r, _)| r.is_match(s)) {
        return Some(m);
    }
    let next = next_line(f, l).map(str::trim);
    if CATCH_OPEN.is_match(s) && next.is_some_and(|n| n.starts_with('}')) {
        return Some(SWALLOW[4].1);
    }
    if EXCEPT_OPEN.is_match(s) && next.is_some_and(|n| n == "pass" || n == "...") {
        return Some(SWALLOW[5].1);
    }
    None
}

fn unsafe_code(s: &str) -> Option<String> {
    if UNSAFE.is_match(s) {
        return Some("New `unsafe` code.".into());
    }
    if let Some(c) = EVAL.captures(s) {
        return Some(format!("New `{}` call runs code built at runtime.", &c[1]));
    }
    if let Some(m) = COMMAND.find(s) {
        return Some(format!("Runs an external command (`{}`).", m.as_str()));
    }
    if sql_built(s) {
        return Some("SQL is built from a formatted or concatenated string.".into());
    }
    None
}

/// A string with SQL in it that is formatted, interpolated or concatenated on this line.
fn sql_built(s: &str) -> bool {
    let toks = tokens(s);
    let fmt_call = FORMAT_CALL.is_match(s);
    toks.iter().enumerate().any(|(i, t)| {
        let Tok::Str(q) = *t else { return false };
        if !SQL.is_match(q) {
            return false;
        }
        let prev = if i > 0 { toks.get(i - 1) } else { None };
        let next = toks.get(i + 1);
        let fstring = matches!(prev, Some(Tok::Ident("f" | "F" | "rf" | "fr" | "Rf" | "fR")));
        let template = q.starts_with('`') && q.contains("${");
        let concat = prev == Some(&Tok::Punct('+')) || next == Some(&Tok::Punct('+'));
        let percent = next == Some(&Tok::Punct('%'));
        let interpolated = (q.contains('{') || q.contains('%')) && (fmt_call || fstring);
        template || concat || percent || interpolated
    })
}

/// Removed asserts and changed expected values in test units.
fn asserts(fi: usize, f: &FileInput, a: &Analysis, added: &HashSet<String>, removed: &HashSet<String>, out: &mut Out) {
    let fr = &a.files[fi];
    for (u, unit) in fr.units.iter().enumerate() {
        if !unit.test || matches!(unit.noise, Some(Noise::Format | Noise::Comment | Noise::Generated | Noise::Moved { .. })) {
            continue;
        }
        // A deleted test function is one finding, not one per assert.
        let item_deleted = unit.noise == Some(Noise::DeletedItem) || (unit.noise == Some(Noise::DeletedFile) && !f.items[0].is_empty());
        if item_deleted {
            continue;
        }
        let pick = |side: Side, other: &HashSet<String>| -> Vec<(u32, &str)> {
            crate::noise::unit_lines(fr, u, side)
                .into_iter()
                .map(|(_, l)| (l, line_text(f, side, l)))
                .filter(|(_, s)| !is_comment_line(s, f.lang) && ASSERT.is_match(s) && !other.contains(&normalize(s)))
                .collect()
        };
        let mut olds = pick(Side::Old, added);
        let mut news = pick(Side::New, removed);
        // Changed literals first, then the most alike, the rest of the old ones were removed.
        news.retain(|&(nl, n)| {
            let Some(k) = olds.iter().position(|&(_, o)| literal_change(o, n)) else { return true };
            olds.remove(k);
            out.add("weakened_test", Severity::High, fi, Side::New, nl, "An expected value in an assert changed.".into(), None);
            false
        });
        for (_, n) in news {
            let nt: HashSet<String> = tokens(n).iter().map(|t| t.text().into_owned()).collect();
            let best = (0..olds.len()).max_by_key(|&k| tokens(olds[k].1).iter().filter(|t| nt.contains(t.text().as_ref())).count());
            if let Some(k) = best {
                olds.remove(k);
            }
        }
        for (ol, _) in olds {
            out.add("weakened_test", Severity::High, fi, Side::Old, ol, "An assert was removed from a test.".into(), None);
        }
    }
}

/// `new` is `old` with only literal values changed (numbers, strings, booleans).
fn literal_change(old: &str, new: &str) -> bool {
    let (a, b) = (tokens(old), tokens(new));
    let pre = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let suf = a[pre..].iter().rev().zip(b[pre..].iter().rev()).take_while(|(x, y)| x == y).count();
    let (ma, mb) = (&a[pre..a.len() - suf], &b[pre..b.len() - suf]);
    let literal = |t: &Tok| match t {
        Tok::Number(_) | Tok::Str(_) => true,
        Tok::Ident(s) => matches!(*s, "true" | "false" | "True" | "False" | "None" | "nil" | "null" | "undefined"),
        Tok::Punct(c) => "-+.,".contains(*c),
    };
    let value = |t: &Tok| !matches!(t, Tok::Punct(_));
    (!ma.is_empty() || !mb.is_empty())
        && ma.iter().chain(mb).all(literal)
        && ma.iter().chain(mb).any(value)
}

/// A `?` dropped from an otherwise equal line of a replace pair.
fn removed_question_marks(fi: usize, f: &FileInput, out: &mut Out) {
    let strip = |s: &str| -> (Vec<String>, usize) {
        let t = tokens(s);
        let mut n = 0;
        let mut v = Vec::with_capacity(t.len());
        for (i, x) in t.iter().enumerate() {
            // `?.` is optional chaining, not error propagation.
            if *x == Tok::Punct('?') && t.get(i + 1) != Some(&Tok::Punct('.')) {
                n += 1;
            } else {
                v.push(x.text().into_owned());
            }
        }
        (v, n)
    };
    for c in f.diff.chunks.iter().filter(|c| c.kind == ChunkKind::Replace) {
        for (o, n) in c.a.clone().zip(c.b.clone()) {
            let (os, ns) = (line_text(f, Side::Old, o), line_text(f, Side::New, n));
            if !os.contains('?') || is_comment_line(os, f.lang) {
                continue;
            }
            let ((ot, oq), (nt, nq)) = (strip(os), strip(ns));
            if oq > nq && ot == nt {
                out.add("swallowed_error", Severity::Medium, fi, Side::New, n, "A `?` was removed, so the error is no longer passed on.".into(), None);
            }
        }
    }
}

/// Kinds of dependency manifests.
#[derive(Clone, Copy, PartialEq)]
enum Manifest {
    Toml,
    PackageJson,
    Requirements,
    GoMod,
}

fn manifest(path: &str) -> Option<Manifest> {
    let name = path.rsplit('/').next().unwrap_or(path);
    match name {
        "Cargo.toml" | "pyproject.toml" => Some(Manifest::Toml),
        "package.json" => Some(Manifest::PackageJson),
        "go.mod" => Some(Manifest::GoMod),
        _ if name.starts_with("requirements") && name.ends_with(".txt") => Some(Manifest::Requirements),
        _ => None,
    }
}

/// The dependency names declared on each line of a manifest (best effort, line based).
fn dependency_lines(kind: Manifest, t: &TextFile) -> Vec<(u32, String)> {
    let mut out = Vec::new();
    let mut section = String::new();
    let mut in_block = false;
    let quoted = |s: &str, l: u32, out: &mut Vec<(u32, String)>| {
        for c in QUOTED_NAME.captures_iter(s) {
            out.push((l, c[1].to_string()));
        }
    };
    for l in 0..t.line_count() {
        let s = t.line(l).trim();
        if s.is_empty() || s.starts_with('#') || s.starts_with("//") {
            continue;
        }
        match kind {
            Manifest::Toml => {
                if in_block {
                    quoted(s, l, &mut out);
                    in_block = !s.contains(']');
                } else if s.starts_with('[') {
                    section = s.trim_matches(|c| c == '[' || c == ']').trim().to_string();
                    if let Some(c) = TOML_HEADER_DEP.captures(&section) {
                        out.push((l, c[1].to_string()));
                    }
                } else if let Some((k, v)) = s.split_once('=') {
                    let key = k.trim().trim_matches('"');
                    let v = v.trim_start();
                    let dep_section = section.ends_with("dependencies") || section == "dependency-groups";
                    if v.starts_with('[') && (dep_section || key.ends_with("dependencies")) {
                        quoted(v, l, &mut out);
                        in_block = !v.contains(']');
                    } else if dep_section {
                        out.push((l, key.to_string()));
                    }
                }
            }
            Manifest::PackageJson => {
                if JSON_DEPS_OPEN.is_match(s) {
                    in_block = !s.contains('}');
                } else if in_block {
                    if let Some(c) = JSON_KEY.captures(s) {
                        out.push((l, c[1].to_string()));
                    }
                    in_block = !s.contains('}');
                }
            }
            Manifest::Requirements => {
                if !s.starts_with('-')
                    && let Some(m) = REQ_NAME.find(s)
                {
                    out.push((l, m.as_str().to_ascii_lowercase()));
                }
            }
            Manifest::GoMod => {
                if s.starts_with("require (") || s == "require(" {
                    in_block = true;
                } else if in_block && s.starts_with(')') {
                    in_block = false;
                } else if let Some(rest) = s.strip_prefix("require ").or(if in_block { Some(s) } else { None })
                    && let Some(name) = rest.split_whitespace().next()
                {
                    out.push((l, name.to_string()));
                }
            }
        }
    }
    out
}

/// New dependencies in manifests.
fn dependencies(fi: usize, f: &FileInput, a: &Analysis, out: &mut Out) {
    let (Some(kind), Some(new)) = (manifest(f.path), f.new) else { return };
    let old: HashSet<String> = f.old.map(|t| dependency_lines(kind, t).into_iter().map(|(_, n)| n).collect()).unwrap_or_default();
    let changed: HashSet<u32> = a.files[fi].lines.iter().filter(|l| l.side == Side::New).map(|l| l.line).collect();
    for (l, name) in dependency_lines(kind, new) {
        if changed.contains(&l) && !old.contains(&name) {
            out.add("unsafe", Severity::Medium, fi, Side::New, l, format!("New dependency `{name}`."), None);
        }
    }
}

/// Any change to CI workflows or permission files.
fn ci_and_permissions(fi: usize, f: &FileInput, a: &Analysis, out: &mut Out) {
    let p = f.path.replace('\\', "/");
    let name = p.rsplit('/').next().unwrap_or(&p);
    let ci = [".github/workflows/", ".forgejo/workflows/", ".gitea/workflows/", ".circleci/"].iter().any(|d| p.contains(d))
        || name == ".gitlab-ci.yml"
        || name == "Jenkinsfile";
    let perm = name == "CODEOWNERS" || name == "sudoers" || p.contains("sudoers.d/");
    if !ci && !perm {
        return;
    }
    let first = a.files[fi].lines.iter().min_by_key(|l| (l.side != Side::New, l.line));
    if let Some(l) = first {
        let what = if ci { "a CI workflow" } else { "a permission file" };
        out.add("unsafe", Severity::Medium, fi, l.side, l.line, format!("This change touches {what}."), None);
    }
}

/// Symbol path of an item: the items enclosing its first line, outermost first.
fn symbol(items: &[Item], it: &Item) -> String {
    let mut v: Vec<&Item> = items.iter().filter(|i| i.lines.start <= it.lines.start && it.lines.end <= i.lines.end).collect();
    v.sort_by_key(|i| (i.lines.start, std::cmp::Reverse(i.lines.end)));
    v.iter().map(|i| i.name.as_str()).collect::<Vec<_>>().join(" › ")
}

/// Items on both sides whose first line changed on both sides.
fn signature_changes(fi: usize, f: &FileInput, a: &Analysis, out: &mut Out) {
    let fr = &a.files[fi];
    let changed = |side: Side| -> HashSet<u32> { fr.lines.iter().filter(|l| l.side == side).map(|l| l.line).collect() };
    let (co, cn) = (changed(Side::Old), changed(Side::New));
    let mut olds: HashMap<&str, Vec<&Item>> = HashMap::new();
    for it in f.items[0] {
        olds.entry(&it.name).or_default().push(it);
    }
    let mut taken: HashMap<&str, usize> = HashMap::new();
    for it in f.items[1] {
        let k = taken.entry(&it.name).or_default();
        let Some(old) = olds.get(it.name.as_str()).and_then(|v| v.get(*k)) else { continue };
        *k += 1;
        if !co.contains(&old.lines.start) || !cn.contains(&it.lines.start) || is_test(f.path, &symbol(f.items[1], it)) {
            continue;
        }
        let (os, ns) = (line_text(f, Side::Old, old.lines.start), line_text(f, Side::New, it.lines.start));
        if code_tokens(os, f.lang) != code_tokens(ns, f.lang) {
            let msg = format!("The signature of `{}` changed.", it.name);
            out.add("signature_change", Severity::Medium, fi, Side::New, it.lines.start, msg, None);
        }
    }
}

/// The token shingles of a function body (the lines after its first), hashed.
fn shingles(f: &FileInput, it: &Item) -> HashSet<u64> {
    let n = f.new.map_or(0, |t| t.line_count());
    let toks: Vec<Tok> = (it.lines.start + 1..it.lines.end.min(n)).flat_map(|l| tokens(line_text(f, Side::New, l))).collect();
    toks.windows(4)
        .map(|w| {
            let mut h = Xxh3::new();
            for t in w {
                h.write(t.text().as_bytes());
                h.write(&[0]);
            }
            h.finish()
        })
        .collect()
}

/// Item-based smells across the comparison: deleted tests, dead new code, duplicates and
/// dangling references.
fn items(files: &[FileInput], a: &Analysis, out: &mut Out) {
    let live = |fi: &usize| !a.files[*fi].generated;
    let names = |side: usize| -> HashSet<&str> {
        (0..files.len()).filter(live).flat_map(|fi| files[fi].items[side].iter().map(|i| i.name.as_str())).collect()
    };
    let (old_names, new_names) = (names(0), names(1));

    // Deleted tests, and removed items that may leave references behind.
    let mut removed: Vec<(usize, &Item)> = Vec::new();
    for fi in (0..files.len()).filter(live) {
        let f = &files[fi];
        let path = f.old_path.unwrap_or(f.path);
        for it in f.items[0].iter().filter(|i| !new_names.contains(i.name.as_str())) {
            if is_test(path, &symbol(f.items[0], it)) {
                if is_fn_kind(&it.kind) {
                    let msg = format!("Test function `{}` was deleted.", it.name);
                    out.add("weakened_test", Severity::High, fi, Side::Old, it.lines.start, msg, None);
                }
            } else if it.name.len() >= 3 && !conventional(&it.name) {
                removed.push((fi, it));
            }
        }
    }

    // Items new in this change.
    let mut added: Vec<(usize, &Item)> = Vec::new();
    for fi in (0..files.len()).filter(live) {
        let f = &files[fi];
        let changed: HashSet<u32> = a.files[fi].lines.iter().filter(|l| l.side == Side::New).map(|l| l.line).collect();
        for it in f.items[1] {
            if !old_names.contains(it.name.as_str())
                && changed.contains(&it.lines.start)
                && !matches!(it.kind.as_str(), "impl" | "module" | "namespace" | "package")
                && !is_test(f.path, &symbol(f.items[1], it))
            {
                added.push((fi, it));
            }
        }
    }
    if removed.is_empty() && added.is_empty() {
        return;
    }

    // How often each identifier occurs on the new side, and where removed names are used first.
    let wanted: HashSet<&str> = removed.iter().map(|(_, i)| i.name.as_str()).collect();
    let mut count: HashMap<&str, u32> = HashMap::new();
    let mut first_use: HashMap<&str, (usize, u32)> = HashMap::new();
    for fi in (0..files.len()).filter(live) {
        let Some(t) = files[fi].new else { continue };
        for l in 0..t.line_count() {
            for tok in tokens(t.line(l)) {
                if let Tok::Ident(s) = tok {
                    *count.entry(s).or_default() += 1;
                    if wanted.contains(s) {
                        first_use.entry(s).or_insert((fi, l));
                    }
                }
            }
        }
    }

    for &(fi, it) in &removed {
        if let Some(&(uf, ul)) = first_use.get(it.name.as_str()) {
            let msg = format!("`{}` was removed but is still used in {}.", it.name, a.files[uf].path);
            out.add("dangling_reference", Severity::High, fi, Side::Old, it.lines.start, msg, Some((a.files[uf].path.clone(), ul)));
        }
    }

    for &(fi, it) in &added {
        if it.name.len() < 2 || conventional(&it.name) {
            continue;
        }
        let f = &files[fi];
        let n = f.new.map_or(0, |t| t.line_count());
        let own = (it.lines.start..it.lines.end.min(n))
            .flat_map(|l| tokens(line_text(f, Side::New, l)))
            .filter(|t| *t == Tok::Ident(&it.name))
            .count() as u32;
        if count.get(it.name.as_str()).copied().unwrap_or(0) <= own {
            let msg = format!("New `{}` is not used anywhere in this change.", it.name);
            out.add("dead_code", Severity::Low, fi, Side::New, it.lines.start, msg, None);
        }
    }

    duplicates(files, a, &added, out);
}

/// New functions that look like another function of the new side.
fn duplicates(files: &[FileInput], a: &Analysis, added: &[(usize, &Item)], out: &mut Out) {
    const MIN_LINES: u32 = 5;
    const MIN_SHINGLES: usize = 8;
    const MAX_POSTINGS: usize = 200;
    const THRESHOLD: f32 = 0.8;
    let big = |it: &Item| is_fn_kind(&it.kind) && it.lines.end - it.lines.start >= MIN_LINES;
    if !added.iter().any(|(_, it)| big(it)) {
        return;
    }
    // Every big function of the new side, with its shingles.
    let mut pool: Vec<(usize, &Item, HashSet<u64>)> = Vec::new();
    for (fi, f) in files.iter().enumerate().filter(|(fi, _)| !a.files[*fi].generated) {
        for it in f.items[1].iter().filter(|i| big(i)) {
            let s = shingles(f, it);
            if s.len() >= MIN_SHINGLES {
                pool.push((fi, it, s));
            }
        }
    }
    let mut index: HashMap<u64, Vec<usize>> = HashMap::new();
    for (p, (_, _, s)) in pool.iter().enumerate() {
        for &h in s {
            index.entry(h).or_default().push(p);
        }
    }
    let is_new: HashSet<(usize, u32)> = added.iter().map(|(fi, it)| (*fi, it.lines.start)).collect();
    let key = |p: usize| (pool[p].0, pool[p].1.lines.start);
    for p in (0..pool.len()).filter(|&p| is_new.contains(&key(p))) {
        let (fi, it, s) = &pool[p];
        let mut shared: HashMap<usize, u32> = HashMap::new();
        for h in s {
            let posts = &index[h];
            if posts.len() <= MAX_POSTINGS {
                for &q in posts.iter().filter(|&&q| q != p) {
                    *shared.entry(q).or_default() += 1;
                }
            }
        }
        let best = shared
            .into_iter()
            .filter(|&(q, _)| {
                let (qf, qi, _) = &pool[q];
                // A pair of new functions is reported once, at the later one; nested functions
                // are not duplicates of their parent.
                let nested = qf == fi && (qi.lines.start <= it.lines.start && it.lines.end <= qi.lines.end || it.lines.start <= qi.lines.start && qi.lines.end <= it.lines.end);
                !nested && !(is_new.contains(&key(q)) && key(q) > key(p))
            })
            .map(|(q, n)| {
                // Shared counts skip very common shingles; count exactly for the Jaccard index.
                let n = if n == 0 { 0.0 } else { s.intersection(&pool[q].2).count() as f32 };
                (n / (s.len() as f32 + pool[q].2.len() as f32 - n), q)
            })
            .filter(|&(j, _)| j >= THRESHOLD)
            .max_by(|x, y| x.0.total_cmp(&y.0).then(y.1.cmp(&x.1)));
        if let Some((_, q)) = best {
            let (qf, qi, _) = &pool[q];
            let path = a.files[*qf].path.clone();
            let msg = format!("New `{}` looks a lot like `{}` in {path}.", it.name, qi.name);
            out.add("duplicate", Severity::Low, *fi, Side::New, it.lines.start, msg, Some((path, qi.lines.start)));
        }
    }
}

#[cfg(test)]
mod code_only_tests {
    use super::code_only;

    #[test]
    fn strings_are_blanked() {
        assert_eq!(code_only(r##"re(r"#\[ignore|xfail") + x"##), r##"re(r"               ") + x"##);
        assert_eq!(code_only(r#"let a = "say \"todo!()\""; todo!()"#), r#"let a = "               "; todo!()"#);
        assert_eq!(code_only("plain xfail"), "plain xfail");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::noise::fixture::{Spec, item, run, spec};

    fn kinds(specs: &[Spec]) -> Vec<(String, Side, u32)> {
        run(specs).findings.into_iter().map(|f| (f.kind, f.side, f.line)).collect()
    }

    fn has(specs: &[Spec], kind: &str) -> bool {
        kinds(specs).iter().any(|k| k.0 == kind)
    }

    #[test]
    fn weakened_tests() {
        let old = "fn check() {\n    let v = parse(\"1\");\n    assert_eq!(v, 1);\n    assert!(v > 0);\n}\n";
        let new = "fn check() {\n    let v = parse(\"1\");\n    assert_eq!(v, 2);\n}\n";
        let k = kinds(&[spec("tests/parse.rs", old, new)]);
        assert!(k.contains(&("weakened_test".into(), Side::New, 2)), "changed expected value: {k:?}");
        assert!(k.contains(&("weakened_test".into(), Side::Old, 3)), "removed assert: {k:?}");
        // The same edit outside tests is fine.
        assert!(!has(&[spec("src/parse.rs", old, new)], "weakened_test"));
        // Skip markers count anywhere.
        assert!(has(&[spec("src/a.rs", "fn t() {}\n", "#[ignore]\nfn t() {}\n")], "weakened_test"));
        assert!(has(&[spec("a.py", "def test_x():\n    pass\n", "@pytest.mark.skip\ndef test_x():\n    pass\n")], "weakened_test"));
        assert!(has(&[spec("a.test.js", "it('x', () => {});\n", "it.only('x', () => {});\n")], "weakened_test"));
        assert!(!has(&[spec("a.rs", "let a = v.iter();\n", "let a = v.iter().skip(1);\n")], "weakened_test"));
    }

    #[test]
    fn deleted_test_functions() {
        let old = "mod tests {\n    fn parses() {\n        assert!(true);\n    }\n}\n";
        let new = "mod tests {\n}\n";
        let mut s = spec("src/lib.rs", old, new);
        s.items = [vec![item("tests", 0..5), item("parses", 1..4)], vec![item("tests", 0..2)]];
        let k = kinds(&[s]);
        assert_eq!(k, [("weakened_test".into(), Side::Old, 1)], "one finding, not one per assert");
    }

    #[test]
    fn swallowed_errors() {
        for line in [
            "let v = load().unwrap_or_default();",
            "let _ = tx.send(x);",
            "file.sync_all().ok();",
            "try { f(); } catch (e) {}",
            "run || true",
        ] {
            assert!(has(&[spec("a.rs", "a();\n", &format!("a();\n{line}\n"))], "swallowed_error"), "{line}");
        }
        assert!(has(&[spec("a.py", "f()\n", "try:\n    f()\nexcept:\n    pass\n")], "swallowed_error"));
        assert!(has(&[spec("a.py", "f()\n", "try:\n    f()\nexcept Exception: pass\n")], "swallowed_error"));
        let k = kinds(&[spec("a.rs", "let v = load(p)?;\n", "let v = load(p);\n")]);
        assert_eq!(k, [("swallowed_error".into(), Side::New, 0)]);
        assert!(!has(&[spec("a.ts", "let v = a?.b;\n", "let v = a.b;\n")], "swallowed_error"));
    }

    #[test]
    fn placeholders() {
        for (path, line) in [
            ("a.rs", "    todo!()"),
            ("a.rs", "    // TODO: handle errors"),
            ("a.rs", "    unimplemented!(\"later\")"),
            ("a.py", "    raise NotImplementedError"),
            ("a.rs", "    // In a real implementation we would retry"),
            ("a.rs", "    return \"placeholder\";"),
        ] {
            assert!(has(&[spec(path, "fn f() {\n}\n", &format!("fn f() {{\n{line}\n}}\n"))], "placeholder"), "{line}");
        }
        assert!(has(&[spec("a.py", "x = 1\n", "x = 1\ndef f():\n    \"\"\"Doc.\"\"\"\n    pass\n")], "placeholder"));
        assert!(!has(&[spec("a.py", "x = 1\n", "x = 1\nclass E(Exception):\n    pass\n")], "placeholder"));
        assert!(!has(&[spec("a.html", "<input>\n", "<input placeholder=\"Name\">\n")], "placeholder"));
    }

    #[test]
    fn unsafe_surface() {
        for (path, line) in [
            ("a.rs", "let p = unsafe { &*ptr };"),
            ("a.py", "eval(code)"),
            ("a.rs", "Command::new(\"sh\").arg(x).spawn()?;"),
            ("a.py", "subprocess.run(cmd, shell=True)"),
            ("a.rs", "let q = format!(\"SELECT * FROM users WHERE id = {}\", id);"),
            ("a.py", "cur.execute(f\"DELETE FROM t WHERE id = {i}\")"),
            ("a.js", "db.query(\"SELECT name FROM t WHERE id = \" + id);"),
        ] {
            assert!(has(&[spec(path, "a\n", &format!("a\n{line}\n"))], "unsafe"), "{line}");
        }
        assert!(!has(&[spec("a.py", "a\n", "a\nmodel.eval()\n")], "unsafe"));
        assert!(!has(&[spec("a.py", "a\n", "a\ncur.execute(\"SELECT * FROM t WHERE id = %s\", (i,))\n")], "unsafe"));
    }

    #[test]
    fn dependencies_and_ci_files() {
        let old = "[package]\nname = \"x\"\n\n[dependencies]\nserde = \"1\"\n";
        let new = "[package]\nname = \"x\"\n\n[dependencies]\nserde = \"1.1\"\nleftpad = \"0.1\"\n";
        let k = kinds(&[spec("Cargo.toml", old, new)]);
        assert_eq!(k, [("unsafe".into(), Side::New, 5)], "a version bump is not a new dependency");
        let pj = kinds(&[spec("package.json", "{\n  \"dependencies\": {\n    \"a\": \"1\"\n  }\n}\n", "{\n  \"dependencies\": {\n    \"a\": \"1\",\n    \"b\": \"2\"\n  }\n}\n")]);
        assert_eq!(pj, [("unsafe".into(), Side::New, 3)]);
        assert!(has(&[spec("requirements-dev.txt", "pytest\n", "pytest\nrequests>=2\n")], "unsafe"));
        assert!(has(&[spec("go.mod", "module x\n\nrequire (\n\ta v1\n)\n", "module x\n\nrequire (\n\ta v1\n\tb v2\n)\n")], "unsafe"));
        assert!(has(&[spec("pyproject.toml", "[project]\ndependencies = [\n  \"a\",\n]\n", "[project]\ndependencies = [\n  \"a\",\n  \"b>=1\",\n]\n")], "unsafe"));
        let ci = kinds(&[spec(".github/workflows/ci.yml", "on: push\nrun: a\nx: 1\n", "on: push\nrun: b\nx: 2\n")]);
        assert_eq!(ci, [("unsafe".into(), Side::New, 1)], "one finding per file");
        assert!(has(&[spec("CODEOWNERS", "* @a\n", "* @b\n")], "unsafe"));
    }

    #[test]
    fn dead_and_duplicate_code() {
        let body = "    let mut total = 0;\n    for x in items {\n        total += x.price * x.count;\n    }\n    total\n";
        let old = "fn main() {\n    run();\n}\n";
        let new = format!("fn main() {{\n    run();\n    sum_a(&v);\n    sum_b(&v);\n}}\nfn sum_a(items: &[I]) -> u32 {{\n{body}}}\nfn sum_b(items: &[I]) -> u32 {{\n{body}}}\nfn unused_helper() {{\n    x();\n}}\n");
        let mut s = spec("src/a.rs", old, &new);
        s.items = [vec![item("main", 0..3)], vec![item("main", 0..5), item("sum_a", 5..12), item("sum_b", 12..19), item("unused_helper", 19..22)]];
        let a = run(&[s]);
        let f: Vec<(&str, u32)> = a.findings.iter().map(|f| (f.kind.as_str(), f.line)).collect();
        assert!(f.contains(&("dead_code", 19)), "{f:?}");
        assert!(!f.contains(&("dead_code", 5)), "{f:?}");
        let dup: Vec<&Finding> = a.findings.iter().filter(|f| f.kind == "duplicate").collect();
        assert_eq!(dup.len(), 1, "one finding per pair: {dup:?}");
        assert_eq!((dup[0].line, dup[0].related.clone()), (12, Some(("src/a.rs".into(), 5))));
    }

    #[test]
    fn dangling_references_and_signatures() {
        let a_old = "fn compute_total(x: u32) -> u32 {\n    x + 1\n}\n";
        let a_new = "fn compute_sum(x: u32, y: u32) -> u32 {\n    x + y\n}\n";
        let mut a = spec("src/a.rs", a_old, a_new);
        a.items = [vec![item("compute_total", 0..3)], vec![item("compute_sum", 0..3)]];
        let mut b = spec("src/b.rs", "fn f() {\n    compute_total(1);\n}\n", "fn f() {\n    compute_total(1);\n    g();\n}\n");
        b.items = [vec![item("f", 0..3)], vec![item("f", 0..4)]];
        let r = run(&[a, b]);
        let d: Vec<&Finding> = r.findings.iter().filter(|f| f.kind == "dangling_reference").collect();
        assert_eq!(d.len(), 1, "{:?}", r.findings);
        assert_eq!((d[0].file, d[0].side, d[0].line, d[0].related.clone()), (0, Side::Old, 0, Some(("src/b.rs".into(), 1))));

        let mut s = spec("src/c.rs", "fn load(path: &str) -> Data {\n    read(path)\n}\n", "fn load(path: &Path) -> Data {\n    read(path)\n}\n");
        s.items = [vec![item("load", 0..3)], vec![item("load", 0..3)]];
        let k = kinds(&[s]);
        assert!(k.contains(&("signature_change".into(), Side::New, 0)), "{k:?}");
    }

    #[test]
    fn outliers_of_systematic_edits() {
        let mut old = String::new();
        let mut new = String::new();
        for (i, n) in ["alpha", "beta", "gamma", "delta"].iter().enumerate() {
            old.push_str(&format!("fn {n}() {{\n    let v = load_{n}(path);\n}}\n"));
            let arg = if i == 3 { "cx" } else { "ctx" };
            new.push_str(&format!("fn {n}() {{\n    let v = load_{n}(path, {arg});\n}}\n"));
        }
        let a = run(&[spec("src/x.rs", &old, &new)]);
        let o: Vec<&Finding> = a.findings.iter().filter(|f| f.kind == "outlier").collect();
        assert_eq!(o.len(), 1, "{:?}", a.findings);
        assert_eq!((o[0].line, o[0].related.clone()), (10, Some(("src/x.rs".into(), 1))));
    }

    #[test]
    fn generated_and_moved_code_is_skipped() {
        assert!(kinds(&[spec("vendor/a.rs", "a\n", "a\nlet _ = f(); // TODO\n")]).is_empty());
        // Moved, not written: no finding for the `let _ =` that was already there.
        let block = "fn helper() {\n    let _ = send(x);\n    log(y);\n}\n";
        let k = kinds(&[spec("a.rs", &format!("fn k() {{}}\n{block}"), "fn k() {}\n"), spec("b.rs", "fn o() {}\n", &format!("fn o() {{}}\n{block}"))]);
        assert!(!k.iter().any(|f| f.0 == "swallowed_error"), "{k:?}");
    }
}
