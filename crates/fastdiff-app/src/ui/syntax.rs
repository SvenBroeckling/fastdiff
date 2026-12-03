//! Syntax highlighting with gpui-component's tree-sitter highlighter.

use std::ops::Range;

use gpui::Hsla;
use gpui_component::Rope;
use gpui_component::highlighter::{HighlightTheme, SyntaxHighlighter};

/// Files larger than this are not highlighted.
const MAX_BYTES: usize = 8 << 20;
/// Files with lines longer than this (minified) are not highlighted.
const MAX_LINE: usize = 20_000;

/// tree-sitter language name for a file name, if we have a grammar for it.
pub fn language_for(name: &str) -> Option<&'static str> {
    let lower = name.to_ascii_lowercase();
    let base = lower.rsplit(['/', '\\']).next().unwrap_or(&lower);
    match base {
        "makefile" | "gnumakefile" => return Some("make"),
        "cmakelists.txt" => return Some("cmake"),
        "cargo.lock" => return Some("toml"),
        _ => {}
    }
    let ext = base.rsplit_once('.').map(|(_, e)| e)?;
    Some(match ext {
        "rs" => "rust",
        "py" | "pyi" => "python",
        "js" | "mjs" | "cjs" | "jsx" => "javascript",
        "ts" | "mts" | "cts" => "typescript",
        "tsx" => "tsx",
        "go" => "go",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => "cpp",
        "cs" => "csharp",
        "java" => "java",
        "kt" | "kts" => "kotlin",
        "rb" => "ruby",
        "php" => "php",
        "sh" | "bash" | "zsh" => "bash",
        "json" | "jsonc" => "json",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        "md" | "markdown" => "markdown",
        "html" | "htm" => "html",
        "css" | "scss" => "css",
        "sql" => "sql",
        "lua" => "lua",
        "zig" => "zig",
        "swift" => "swift",
        "scala" => "scala",
        "ex" | "exs" => "elixir",
        "proto" => "proto",
        "cmake" => "cmake",
        "mk" => "make",
        "diff" | "patch" => "diff",
        "graphql" | "gql" => "graphql",
        "svelte" => "svelte",
        "astro" => "astro",
        "erb" => "erb",
        "ejs" => "ejs",
        _ => return None,
    })
}

/// Parse `text` for highlighting (call off the UI thread).
pub fn parse(lang: &str, text: &str, max_line_len: usize) -> Option<SyntaxHighlighter> {
    if text.len() > MAX_BYTES || max_line_len > MAX_LINE {
        return None;
    }
    let mut h = SyntaxHighlighter::new(lang);
    let rope = Rope::from(text);
    h.update(None, &rope, None);
    Some(h)
}

/// Color spans for the byte range `line` of the parsed text, relative to `line.start`.
pub fn line_colors(h: &SyntaxHighlighter, line: Range<usize>, theme: &HighlightTheme) -> Vec<(Range<usize>, Hsla)> {
    let start = line.start;
    h.styles(&line, theme)
        .into_iter()
        .filter_map(|(r, style)| {
            let color = style.color?;
            (r.start < r.end).then(|| (r.start - start..r.end - start, color))
        })
        .collect()
}
