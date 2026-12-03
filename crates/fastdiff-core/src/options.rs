//! Comparison options.

use regex::Regex;

/// How whitespace differences are treated.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum WhitespaceMode {
    /// Compare whitespace exactly.
    #[default]
    Exact,
    /// Ignore trailing whitespace.
    Trailing,
    /// Ignore changes in amount of whitespace (`diff -b`).
    Change,
    /// Ignore all whitespace (`diff -w`).
    All,
}

/// Options that decide which differences count. The default compares exactly.
#[derive(Clone, Debug, Default)]
pub struct DiffOptions {
    /// Whitespace handling.
    pub whitespace: WhitespaceMode,
    /// Treat CRLF / CR / LF as equal (on by default in the app).
    pub ignore_eol: bool,
    /// Blank lines never form changes on their own (Meld's "ignore blank lines").
    pub ignore_blank_lines: bool,
    /// Compare case-insensitively (Unicode lowercase).
    pub ignore_case: bool,
    /// Regex text filters: matched text is removed before comparison (Meld's text filters).
    pub filters: Vec<Regex>,
}
