//! Go to definition without a language server, with tree-sitter:
//!
//! 1. In the file: a local definition in an enclosing scope (`locals.scm` queries), else the
//!    definitions of the file (`tags.scm` queries) with the name under the cursor.
//! 2. Across the files of one side of a folder or git comparison: files that contain the name
//!    (a plain byte search) are parsed and their tags searched. Nothing is indexed up front.
//!
//! Tags match by name only (no types, no imports), so `x.len()` finds every `len`: callers
//! show a picker when there is more than one hit.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use fastdiff_tree::{EntryKind, TreeSource};
use gpui_component::highlighter::LanguageRegistry;
use rayon::prelude::*;
use tree_sitter::{Language, Node, Parser, Query, QueryCursor, StreamingIterator, Tree};

use crate::ui::syntax;

/// Files larger than this are not parsed.
const MAX_FILE: usize = 8 << 20;
/// Stop listing a side after this many files.
const MAX_FILES: usize = 200_000;
/// Directories never searched: build output, dependencies, VCS data.
const SKIP_DIRS: &[&str] = &[".git", ".hg", ".svn", "target", "node_modules", ".venv", "venv", "__pycache__", "dist", "build", ".next"];

/// One definition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Definition {
    /// Path in the side's source; `None`: the file the lookup started in.
    pub path: Option<String>,
    /// 0-based line and byte column of the name.
    pub line: u32,
    pub col: u32,
    /// `function`, `method`, `class`, `local`, ...
    pub kind: String,
    /// The line, trimmed, for the picker.
    pub snippet: String,
}

/// The result of a lookup in one file.
#[derive(Debug, Default)]
pub struct InFile {
    /// The identifier under the cursor.
    pub word: String,
    /// The scope-aware local definition, if there is one (other than the word itself).
    pub local: Option<Definition>,
    /// Definitions of the file with that name.
    pub tags: Vec<Definition>,
}

// --- Queries --------------------------------------------------------------------------------

struct LangQueries {
    language: Language,
    tags: Option<Query>,
    locals: Option<Query>,
}

/// Additions to the grammars' own tags queries, which leave out constants, statics, enum
/// variants and the like.
const RUST_TAGS: &str = r#"
(const_item name: (identifier) @name) @definition.constant
(static_item name: (identifier) @name) @definition.constant
(enum_variant name: (identifier) @name) @definition.variant
(field_declaration name: (field_identifier) @name) @definition.field
(macro_definition name: (identifier) @name) @definition.macro
"#;

const PYTHON_TAGS: &str = r#"
(module (expression_statement (assignment left: (identifier) @name) @definition.constant))
(class_definition body: (block (expression_statement (assignment left: (identifier) @name) @definition.field)))
"#;

const GO_TAGS: &str = r#"
(const_spec name: (identifier) @name) @definition.constant
(source_file (var_declaration (var_spec name: (identifier) @name) @definition.variable))
(field_declaration name: (field_identifier) @name) @definition.field
"#;

/// Locals for languages whose grammar crates ship none (the usual `@local.scope`,
/// `@local.definition` captures).
const RUST_LOCALS: &str = r#"
[(block) (function_item) (closure_expression) (for_expression) (match_arm) (if_expression) (while_expression)] @local.scope
(parameter pattern: (identifier) @local.definition)
(self_parameter (self) @local.definition)
(closure_parameters (identifier) @local.definition)
(let_declaration pattern: (identifier) @local.definition)
(let_declaration pattern: (tuple_pattern (identifier) @local.definition))
(let_declaration pattern: (tuple_struct_pattern (identifier) @local.definition))
(let_condition pattern: (tuple_struct_pattern (identifier) @local.definition))
(for_expression pattern: (identifier) @local.definition)
(for_expression pattern: (tuple_pattern (identifier) @local.definition))
(match_arm pattern: (match_pattern (identifier) @local.definition))
(match_arm pattern: (match_pattern (tuple_struct_pattern (identifier) @local.definition)))
"#;

const PYTHON_LOCALS: &str = r#"
[(function_definition) (lambda) (list_comprehension) (dictionary_comprehension) (set_comprehension) (generator_expression)] @local.scope
(parameters (identifier) @local.definition)
(default_parameter name: (identifier) @local.definition)
(typed_parameter (identifier) @local.definition)
(typed_default_parameter name: (identifier) @local.definition)
(lambda_parameters (identifier) @local.definition)
(function_definition body: (block (expression_statement (assignment left: (identifier) @local.definition))))
(for_statement left: (identifier) @local.definition)
(for_in_clause left: (identifier) @local.definition)
(with_item value: (as_pattern alias: (as_pattern_target (identifier) @local.definition)))
"#;

const GO_LOCALS: &str = r#"
[(block) (function_declaration) (method_declaration) (func_literal) (for_statement) (if_statement)] @local.scope
(parameter_declaration name: (identifier) @local.definition)
(variadic_parameter_declaration name: (identifier) @local.definition)
(short_var_declaration left: (expression_list (identifier) @local.definition))
(var_spec name: (identifier) @local.definition)
(range_clause left: (expression_list (identifier) @local.definition))
"#;

fn tags_sources(lang: &str) -> Vec<&'static str> {
    match lang {
        "rust" => vec![tree_sitter_rust::TAGS_QUERY, RUST_TAGS],
        "python" => vec![tree_sitter_python::TAGS_QUERY, PYTHON_TAGS],
        "go" => vec![tree_sitter_go::TAGS_QUERY, GO_TAGS],
        "javascript" => vec![tree_sitter_javascript::TAGS_QUERY],
        "typescript" | "tsx" => vec![tree_sitter_javascript::TAGS_QUERY, tree_sitter_typescript::TAGS_QUERY],
        "c" => vec![tree_sitter_c::TAGS_QUERY],
        "cpp" => vec![tree_sitter_cpp::TAGS_QUERY],
        "csharp" => vec![tree_sitter_c_sharp::TAGS_QUERY],
        "java" => vec![tree_sitter_java::TAGS_QUERY],
        "ruby" => vec![tree_sitter_ruby::TAGS_QUERY],
        "php" => vec![tree_sitter_php::TAGS_QUERY],
        "lua" => vec![tree_sitter_lua::TAGS_QUERY],
        "swift" => vec![tree_sitter_swift::TAGS_QUERY],
        "elixir" => vec![tree_sitter_elixir::TAGS_QUERY],
        _ => Vec::new(),
    }
}

fn locals_sources(lang: &str) -> Vec<&'static str> {
    match lang {
        "rust" => vec![RUST_LOCALS],
        "python" => vec![PYTHON_LOCALS],
        "go" => vec![GO_LOCALS],
        "javascript" => vec![tree_sitter_javascript::LOCALS_QUERY],
        "typescript" | "tsx" => vec![tree_sitter_javascript::LOCALS_QUERY, tree_sitter_typescript::LOCALS_QUERY],
        "ruby" => vec![tree_sitter_ruby::LOCALS_QUERY],
        "lua" => vec![tree_sitter_lua::LOCALS_QUERY],
        "swift" => vec![tree_sitter_swift::LOCALS_QUERY],
        _ => Vec::new(),
    }
}

/// Compile the concatenation of `parts`; if that fails (a part written for another grammar
/// version), the parts that compile on their own.
fn compile(language: &Language, lang: &str, what: &str, parts: &[&str]) -> Option<Query> {
    if parts.is_empty() {
        return None;
    }
    match Query::new(language, &parts.concat()) {
        Ok(q) => Some(q),
        Err(e) => {
            log::warn!("{lang} {what} query: {e}");
            let ok: Vec<&str> = parts.iter().copied().filter(|p| Query::new(language, p).is_ok()).collect();
            if ok.is_empty() { None } else { Query::new(language, &ok.concat()).ok() }
        }
    }
}

fn queries(lang: &str) -> Option<Arc<LangQueries>> {
    static CACHE: LazyLock<Mutex<HashMap<String, Option<Arc<LangQueries>>>>> = LazyLock::new(Default::default);
    if let Some(q) = CACHE.lock().unwrap().get(lang) {
        return q.clone();
    }
    let built = LanguageRegistry::singleton().language(lang).and_then(|c| c.language).map(|language| {
        let tags = compile(&language, lang, "tags", &tags_sources(lang));
        let locals = compile(&language, lang, "locals", &locals_sources(lang));
        Arc::new(LangQueries { language, tags, locals })
    });
    CACHE.lock().unwrap().insert(lang.to_string(), built.clone());
    built
}

/// Languages whose files can hold definitions used in a `lang` file.
pub fn language_group(lang: &str) -> &'static [&'static str] {
    match lang {
        "javascript" | "typescript" | "tsx" => &["javascript", "typescript", "tsx"],
        "c" | "cpp" => &["c", "cpp"],
        "rust" => &["rust"],
        "python" => &["python"],
        "go" => &["go"],
        "csharp" => &["csharp"],
        "java" => &["java"],
        "ruby" => &["ruby"],
        "php" => &["php"],
        "lua" => &["lua"],
        "swift" => &["swift"],
        "elixir" => &["elixir"],
        _ => &[],
    }
}

fn parse(q: &LangQueries, text: &str) -> Option<Tree> {
    if text.len() > MAX_FILE {
        return None;
    }
    let mut parser = Parser::new();
    parser.set_language(&q.language).ok()?;
    parser.parse(text, None)
}

// --- In one file ----------------------------------------------------------------------------

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// The identifier at byte `at`: the smallest named node there whose text is a word, else the
/// run of word characters around `at`.
fn word_at(tree: Option<&Tree>, text: &str, at: usize) -> Option<Range<usize>> {
    if let Some(tree) = tree {
        let mut node = tree.root_node().named_descendant_for_byte_range(at, at);
        while let Some(n) = node {
            let r = n.byte_range();
            if n.child_count() == 0 && !r.is_empty() && text[r.clone()].chars().all(is_word_char) {
                return Some(r);
            }
            if r.len() > 256 {
                break;
            }
            node = n.parent();
        }
    }
    let at = at.min(text.len());
    let start = text[..at].char_indices().rev().take_while(|&(_, c)| is_word_char(c)).last().map_or(at, |(i, _)| i);
    let end = text[at..].char_indices().find(|&(_, c)| !is_word_char(c)).map_or(text.len(), |(i, _)| at + i);
    (start < end).then_some(start..end)
}

fn definition_at(text: &str, byte: usize, kind: &str, path: Option<&str>) -> Definition {
    let line = text[..byte].matches('\n').count() as u32;
    let line_start = text[..byte].rfind('\n').map_or(0, |i| i + 1);
    let line_end = text[byte..].find('\n').map_or(text.len(), |i| byte + i);
    Definition {
        path: path.map(str::to_string),
        line,
        col: (byte - line_start) as u32,
        kind: kind.to_string(),
        snippet: text[line_start..line_end].trim().chars().take(160).collect(),
    }
}

/// Tags of `text` whose name is `word`.
fn tags_named(q: &LangQueries, tree: &Tree, text: &str, word: &str, path: Option<&str>) -> Vec<Definition> {
    let Some(query) = &q.tags else { return Vec::new() };
    let names = query.capture_names();
    let mut cursor = QueryCursor::new();
    let mut out: Vec<Definition> = Vec::new();
    let mut matches = cursor.matches(query, tree.root_node(), text.as_bytes());
    while let Some(m) = matches.next() {
        let mut name: Option<Node> = None;
        let mut kind: Option<&str> = None;
        for c in m.captures {
            let cap = names[c.index as usize];
            if cap == "name" {
                name = Some(c.node);
            } else if let Some(k) = cap.strip_prefix("definition.") {
                kind = Some(k);
            }
        }
        if let (Some(n), Some(k)) = (name, kind)
            && &text[n.byte_range()] == word
        {
            let d = definition_at(text, n.start_byte(), k, path);
            // Several patterns can match one definition (a method is also a function).
            if !out.iter().any(|o| o.line == d.line && o.col == d.col) {
                out.push(d);
            }
        }
    }
    out
}

/// The local definition `reference` refers to: among definitions with its name, the one in
/// the innermost scope that contains the reference, the last one before it there.
fn local_definition(q: &LangQueries, tree: &Tree, text: &str, reference: Range<usize>) -> Option<Range<usize>> {
    let query = q.locals.as_ref()?;
    let names = query.capture_names();
    let word = &text[reference.clone()];
    let mut scopes: Vec<Range<usize>> = Vec::new();
    let mut defs: Vec<Range<usize>> = Vec::new();
    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(query, tree.root_node(), text.as_bytes());
    while let Some(m) = matches.next() {
        for c in m.captures {
            let cap = names[c.index as usize];
            let r = c.node.byte_range();
            if cap == "local.scope" {
                scopes.push(r);
            } else if cap.starts_with("local.definition") && &text[r.clone()] == word {
                defs.push(r);
            }
        }
    }
    if defs.contains(&reference) {
        return None; // On the definition itself.
    }
    let innermost = |at: usize| scopes.iter().filter(|s| s.start <= at && at < s.end).min_by_key(|s| s.len()).cloned();
    defs.into_iter()
        .filter_map(|d| {
            let scope = innermost(d.start)?;
            (scope.start <= reference.start && reference.end <= scope.end && d.start <= reference.start).then_some((scope, d))
        })
        // Innermost scope first, then the latest definition before the reference.
        .min_by_key(|(scope, d)| (scope.len(), usize::MAX - d.start))
        .map(|(_, d)| d)
}

/// The definitions of a file (functions, types, impls, ...) with their line ranges, for review
/// units and symbol paths. Empty without a grammar or tags query.
pub fn items(lang: &str, text: &str) -> Vec<fastdiff_review::Item> {
    let Some(q) = queries(lang) else { return Vec::new() };
    let (Some(query), Some(tree)) = (&q.tags, parse(&q, text)) else { return Vec::new() };
    let names = query.capture_names();
    let mut cursor = QueryCursor::new();
    let mut out: Vec<fastdiff_review::Item> = Vec::new();
    let mut matches = cursor.matches(query, tree.root_node(), text.as_bytes());
    while let Some(m) = matches.next() {
        let mut name: Option<Node> = None;
        let mut def: Option<(Node, &str)> = None;
        for c in m.captures {
            let cap = names[c.index as usize];
            if cap == "name" {
                name = Some(c.node);
            } else if let Some(k) = cap.strip_prefix("definition.") {
                def = Some((c.node, k));
            }
        }
        if let (Some(n), Some((d, kind))) = (name, def) {
            let lines = d.start_position().row as u32..d.end_position().row as u32 + 1;
            let name = text[n.byte_range()].to_string();
            if !out.iter().any(|o| o.name == name && o.lines == lines) {
                out.push(fastdiff_review::Item { name, kind: kind.to_string(), lines });
            }
        }
    }
    // Rust impl blocks carry their methods: name them by their type.
    if lang == "rust" {
        let mut stack = vec![tree.root_node()];
        while let Some(node) = stack.pop() {
            if node.kind() == "impl_item" {
                if let Some(t) = node.child_by_field_name("type") {
                    let lines = node.start_position().row as u32..node.end_position().row as u32 + 1;
                    out.push(fastdiff_review::Item { name: text[t.byte_range()].to_string(), kind: "impl".into(), lines });
                }
            } else if node.kind() == "mod_item" && let Some(n) = node.child_by_field_name("name") {
                let lines = node.start_position().row as u32..node.end_position().row as u32 + 1;
                if !out.iter().any(|o| o.lines == lines) {
                    out.push(fastdiff_review::Item { name: text[n.byte_range()].to_string(), kind: "module".into(), lines });
                }
            }
            if node.end_position().row - node.start_position().row > 0 {
                let mut c = node.walk();
                stack.extend(node.children(&mut c));
            }
        }
    }
    out.sort_by_key(|i| (i.lines.start, std::cmp::Reverse(i.lines.end)));
    out
}

/// Look up the definition of the identifier at byte `at` of `text`, a `lang` file.
pub fn in_file(lang: &str, text: &str, at: usize) -> Option<InFile> {
    let q = queries(lang);
    let tree = q.as_ref().and_then(|q| parse(q, text));
    let word_range = word_at(tree.as_ref(), text, at)?;
    let word = text[word_range.clone()].to_string();
    let mut out = InFile { word: word.clone(), ..Default::default() };
    if let (Some(q), Some(tree)) = (&q, &tree) {
        out.local = local_definition(q, tree, text, word_range.clone()).map(|r| definition_at(text, r.start, "local", None));
        // The definition under the cursor is no target.
        let here = definition_at(text, word_range.start, "", None);
        out.tags = tags_named(q, tree, text, &word, None);
        out.tags.retain(|d| (d.line, d.col) != (here.line, here.col));
    }
    Some(out)
}

// --- Across a side --------------------------------------------------------------------------

/// Whether `hay` contains `word` as a whole word.
fn contains_word(hay: &[u8], word: &[u8]) -> bool {
    let finder = memchr::memmem::Finder::new(word);
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80;
    finder.find_iter(hay).any(|i| {
        let before = i.checked_sub(1).map(|j| hay[j]);
        let after = hay.get(i + word.len()).copied();
        !before.is_some_and(is_word) && !after.is_some_and(is_word)
    })
}

/// All files of `src` (below `root`) in one of `langs`, skipping build and dependency folders.
fn list_files(src: &dyn TreeSource, langs: &[&str], cancel: &AtomicBool) -> Vec<String> {
    let mut out = Vec::new();
    let mut dirs = vec![String::new()];
    while let Some(dir) = dirs.pop() {
        if cancel.load(Ordering::Relaxed) || out.len() >= MAX_FILES {
            break;
        }
        let Ok(entries) = src.list(&dir) else { continue };
        for e in entries {
            let path = fastdiff_tree::join(&dir, &e.name);
            match e.kind {
                EntryKind::Dir if !SKIP_DIRS.contains(&e.name.as_str()) => dirs.push(path),
                EntryKind::File
                    if e.size.is_none_or(|s| s as usize <= MAX_FILE)
                        && syntax::language_for(&e.name).is_some_and(|l| langs.contains(&l)) =>
                {
                    out.push(path);
                }
                _ => {}
            }
        }
    }
    out
}

/// Definitions named `word` in the files of `src` that are in `langs`. `skip`: the file the
/// lookup started in (its definitions were searched already).
pub fn in_source(src: &dyn TreeSource, word: &str, langs: &[&str], skip: Option<&str>, cancel: &AtomicBool) -> Vec<Definition> {
    let files = list_files(src, langs, cancel);
    let mut found: Vec<Definition> = files
        .par_iter()
        .filter(|p| Some(p.as_str()) != skip)
        .flat_map_iter(|path| {
            if cancel.load(Ordering::Relaxed) {
                return Vec::new();
            }
            let Ok(bytes) = src.read(path) else { return Vec::new() };
            if !contains_word(&bytes, word.as_bytes()) {
                return Vec::new();
            }
            let Ok(text) = String::from_utf8(bytes) else { return Vec::new() };
            let Some(q) = syntax::language_for(path).and_then(queries) else { return Vec::new() };
            let Some(tree) = parse(&q, &text) else { return Vec::new() };
            tags_named(&q, &tree, &text, word, Some(path))
        })
        .collect();
    found.sort_by(|a, b| (&a.path, a.line).cmp(&(&b.path, b.line)));
    found
}

/// Order cross-file hits for the picker: files near `from` (same directory, then sharing a
/// longer path prefix) first.
pub fn rank(defs: &mut [Definition], from: &str) {
    let dir = |p: &str| p.rsplit_once('/').map_or("", |(d, _)| d).to_string();
    let from_dir = dir(from);
    let common = |p: &str| from_dir.split('/').zip(dir(p).split('/')).take_while(|(a, b)| a == b).count();
    defs.sort_by_key(|d| {
        let p = d.path.as_deref().unwrap_or(from);
        (dir(p) != from_dir, usize::MAX - common(p), p.to_string(), d.line)
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str, needle: &str, nth: usize) -> usize {
        text.match_indices(needle).nth(nth).unwrap().0
    }

    #[test]
    fn queries_compile() {
        for lang in ["rust", "python", "go", "javascript", "typescript", "tsx", "c", "cpp", "csharp", "java", "ruby", "php", "lua", "swift", "elixir"] {
            let q = queries(lang).unwrap_or_else(|| panic!("{lang}: no grammar"));
            assert!(q.tags.is_some(), "{lang}: tags query");
            // Our own queries must compile whole, not only in parts.
            let own = locals_sources(lang);
            if !own.is_empty() {
                Query::new(&q.language, &own.concat()).unwrap_or_else(|e| panic!("{lang} locals: {e}"));
            }
            Query::new(&q.language, &tags_sources(lang).concat()).unwrap_or_else(|e| panic!("{lang} tags: {e}"));
        }
    }

    #[test]
    fn rust_locals_and_tags() {
        let src = "const LIMIT: usize = 3;\n\nfn helper(x: u32) -> u32 {\n    let y = x + 1;\n    y * 2\n}\n\nfn main() {\n    let y = helper(LIMIT as u32);\n    println!(\"{y}\");\n}\n";
        // `y` in `y * 2` is the `let y` of helper, not main's.
        let r = in_file("rust", src, at(src, "y * 2", 0)).unwrap();
        assert_eq!(r.word, "y");
        assert_eq!(r.local.as_ref().map(|d| (d.line, d.col)), Some((3, 8)));
        // A parameter.
        let r = in_file("rust", src, at(src, "x + 1", 0)).unwrap();
        assert_eq!(r.local.map(|d| (d.line, d.col)), Some((2, 10)));
        // A function and a constant through the tags.
        let r = in_file("rust", src, at(src, "helper(LIMIT", 0) + 2).unwrap();
        assert_eq!(r.word, "helper");
        assert!(r.local.is_none());
        assert_eq!(r.tags.iter().map(|d| (d.line, d.kind.as_str())).collect::<Vec<_>>(), vec![(2, "function")]);
        let r = in_file("rust", src, at(src, "LIMIT as", 0)).unwrap();
        assert_eq!(r.tags.iter().map(|d| (d.line, d.kind.as_str())).collect::<Vec<_>>(), vec![(0, "constant")]);
        // On the definition itself: nothing to jump to.
        let r = in_file("rust", src, at(src, "helper", 0)).unwrap();
        assert!(r.local.is_none() && r.tags.is_empty());
    }

    #[test]
    fn python_and_javascript() {
        let py = "def area(w, h):\n    return w * h\n\nclass Box:\n    def size(self):\n        return area(1, 2)\n";
        let r = in_file("python", py, at(py, "w * h", 0)).unwrap();
        assert_eq!(r.local.map(|d| (d.line, d.col)), Some((0, 9)));
        let r = in_file("python", py, at(py, "area(1", 0)).unwrap();
        assert_eq!(r.tags.iter().map(|d| d.line).collect::<Vec<_>>(), vec![0]);
        let js = "function add(a, b) {\n  const s = a + b;\n  return s;\n}\nadd(1, 2);\n";
        let r = in_file("javascript", js, at(js, "s;", 0)).unwrap();
        assert_eq!(r.local.map(|d| d.line), Some(1));
        let r = in_file("javascript", js, at(js, "add(1", 0)).unwrap();
        assert_eq!(r.tags.iter().map(|d| d.line).collect::<Vec<_>>(), vec![0]);
    }

    #[test]
    fn across_files() {
        let dir = std::env::temp_dir().join(format!("fastdiff-def-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src/util")).unwrap();
        std::fs::create_dir_all(dir.join("target")).unwrap();
        std::fs::write(dir.join("src/main.rs"), "fn main() { util::parse_args(); }\n").unwrap();
        std::fs::write(dir.join("src/util/mod.rs"), "// parse_args is below\npub fn parse_args() {}\n").unwrap();
        std::fs::write(dir.join("src/other.rs"), "fn parse_args_too() {}\n").unwrap();
        std::fs::write(dir.join("target/gen.rs"), "pub fn parse_args() {}\n").unwrap();
        std::fs::write(dir.join("notes.txt"), "fn parse_args() {}\n").unwrap();
        let src = fastdiff_tree::FsSource::new(&dir);
        let found = in_source(&src, "parse_args", language_group("rust"), Some("src/main.rs"), &AtomicBool::new(false));
        assert_eq!(found.iter().map(|d| (d.path.as_deref().unwrap(), d.line, d.col)).collect::<Vec<_>>(), vec![("src/util/mod.rs", 1, 7)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn whole_words_only() {
        assert!(contains_word(b"a parse_args(", b"parse_args"));
        assert!(!contains_word(b"parse_args_too", b"parse_args"));
        assert!(!contains_word(b"xparse_args", b"parse_args"));
    }

    #[test]
    fn ranking_prefers_nearby_files() {
        let d = |p: &str| Definition { path: Some(p.into()), line: 0, col: 0, kind: "function".into(), snippet: String::new() };
        let mut v = vec![d("lib/x.rs"), d("src/ui/b.rs"), d("src/a.rs")];
        rank(&mut v, "src/ui/main.rs");
        assert_eq!(v.iter().map(|d| d.path.clone().unwrap()).collect::<Vec<_>>(), vec!["src/ui/b.rs", "src/a.rs", "lib/x.rs"]);
    }
}
