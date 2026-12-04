//! The review state of a comparison in numbers (coverage per reader, unit states, flags) and the
//! Markdown review report.
//!
//! The caller reads the stored state (the annotation database) and hands it in as plain data;
//! everything here is a pure function of it. Paths are the comparison's (relative to the
//! repository or folder), line numbers are 1-based and link nowhere, so the report works when
//! pasted into a pull request, a ticket or a chat.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;

use crate::guide::Guide;
use crate::order::UnitRef;
use crate::{Analysis, FileReview, Finding, Noise, Severity, Side};

/// What one reader has of a line.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LineRead {
    pub credit: f32,
    pub read: bool,
    pub seconds: f32,
}

/// What a reader has read, by line hash.
pub type Lines = HashMap<u64, LineRead>;

/// The reader's flag on a line: `?` unclear, `!` concern.
#[derive(Clone, Debug, PartialEq)]
pub struct Flag {
    pub hash: u64,
    pub kind: String,
    /// Where it was set (a hint; the hash is the identity). 0-based line.
    pub path: String,
    pub side: Side,
    pub line: u32,
}

/// A snapshot to compare with: the last finished round, else the automatic one.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Since {
    pub round: i64,
    pub finished: bool,
    pub lines: HashSet<u64>,
}

/// The stored review state of a comparison.
#[derive(Clone, Debug, Default)]
pub struct State {
    /// The human reader.
    pub you: Lines,
    /// Agents (and any other reader), by name.
    pub others: Vec<(String, Lines)>,
    /// Unit hashes the reader confirmed.
    pub confirmed: HashSet<u64>,
    pub flags: Vec<Flag>,
    pub since: Option<Since>,
}

/// An annotation on a file of the comparison.
#[derive(Clone, Debug, PartialEq)]
pub struct Note {
    /// Path in the comparison.
    pub path: String,
    /// None: either side.
    pub side: Option<Side>,
    /// 1-based, inclusive.
    pub line: u32,
    pub end_line: u32,
    pub kind: String,
    /// `you` for the reader's own notes.
    pub author: String,
    pub body: String,
    pub resolved: bool,
}

/// The author of the reader's own notes.
pub const YOU: &str = "you";

/// What goes into the report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    /// Code excerpts (fenced diff blocks) under flags and notes.
    pub excerpts: bool,
    /// Annotations by agents.
    pub agent_notes: bool,
    /// Only what is still open: no resolved notes, no noise, files with nothing open left out.
    pub open_only: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options { excerpts: false, agent_notes: true, open_only: false }
    }
}

/// Text of a line for excerpts: (file index in the analysis, side, 0-based line).
pub type LineText<'a> = &'a dyn Fn(usize, Side, u32) -> Option<String>;

/// Everything the report is made from.
pub struct Input<'a> {
    /// The comparison as typed (`main..feature (repo)`).
    pub title: &'a str,
    /// What it resolved to (commit ids, folders); may be empty.
    pub resolved: &'a str,
    pub date: &'a str,
    /// The human reader's name.
    pub reader: &'a str,
    /// The fastdiff version.
    pub version: &'a str,
    /// Diff options that change what counts as changed (`ignore whitespace`); may be empty.
    pub diff_options: &'a str,
    pub analysis: &'a Analysis,
    /// None: review mode was never used for this comparison.
    pub state: Option<&'a State>,
    /// Agents' guides: (author, guide).
    pub guides: &'a [(String, Guide)],
    pub notes: &'a [Note],
    /// For code excerpts; None: no excerpts.
    pub line_text: Option<LineText<'a>>,
    pub options: Options,
}

// --- Numbers ---------------------------------------------------------------------------------

/// Read share of one line for a reader: its credit, at most its cost.
pub fn line_read(lines: &Lines, hash: u64, cost: f32) -> f32 {
    lines.get(&hash).map_or(0.0, |s| if s.read { cost } else { s.credit.min(cost) })
}

/// A percentage as the app shows it: rounded down, 100 only when everything is read.
pub fn percent(part: f32, total: f32) -> Option<u32> {
    (total > 0.0).then(|| {
        let r = (part / total).clamp(0.0, 1.0);
        if r >= 0.9995 { 100 } else { ((r * 100.0).floor() as u32).min(99) }
    })
}

/// One reader's coverage of a comparison (generated files left out).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Coverage {
    /// Σ read share and Σ cost of the changed lines.
    pub read: f32,
    pub total: f32,
    /// Σ cost of the confirmed units.
    pub confirmed: f32,
    pub lines: usize,
    pub lines_not_read: usize,
    pub seconds: f32,
}

impl Coverage {
    pub fn read_percent(&self) -> Option<u32> {
        percent(self.read, self.total)
    }

    pub fn confirmed_percent(&self) -> Option<u32> {
        percent(self.confirmed, self.total)
    }
}

/// Coverage of `a` by a reader with `lines` (and, for the human, `confirmed` units).
pub fn coverage(a: &Analysis, lines: &Lines, confirmed: &HashSet<u64>) -> Coverage {
    let mut c = Coverage { seconds: lines.values().map(|l| l.seconds).sum(), ..Default::default() };
    for f in a.files.iter().filter(|f| !f.generated) {
        for l in &f.lines {
            let r = line_read(lines, l.hash, l.cost);
            c.read += r;
            c.total += l.cost;
            c.lines += 1;
            if r < l.cost * 0.999 {
                c.lines_not_read += 1;
            }
        }
        c.confirmed += f.units.iter().filter(|u| confirmed.contains(&u.hash)).map(|u| u.cost).sum::<f32>();
    }
    c
}

/// What the reader has done with a unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UnitState {
    Unread,
    Partly,
    Read,
    Confirmed,
}

impl UnitState {
    pub fn as_str(self) -> &'static str {
        match self {
            UnitState::Unread => "unread",
            UnitState::Partly => "partly read",
            UnitState::Read => "read",
            UnitState::Confirmed => "confirmed",
        }
    }
}

/// Read share and cost of unit `u` of `fr`.
pub fn unit_read(fr: &FileReview, u: usize, lines: &Lines) -> (f32, f32) {
    fr.units[u].lines.iter().map(|&i| &fr.lines[i as usize]).fold((0.0, 0.0), |(r, t), l| (r + line_read(lines, l.hash, l.cost), t + l.cost))
}

pub fn unit_state(fr: &FileReview, u: usize, lines: &Lines, confirmed: &HashSet<u64>) -> UnitState {
    if confirmed.contains(&fr.units[u].hash) {
        return UnitState::Confirmed;
    }
    match unit_read(fr, u, lines) {
        (r, t) if t <= 0.0 || r >= t * 0.999 => UnitState::Read,
        (r, _) if r > 0.0 => UnitState::Partly,
        _ => UnitState::Unread,
    }
}

/// Where a flag is now: (file index, side, 0-based line), by its line hash.
pub fn locate_flag(a: &Analysis, flag: &Flag) -> Option<(usize, Side, u32)> {
    a.all_lines().find(|(_, l)| l.hash == flag.hash).map(|(f, l)| (f, l.side, l.line))
}

/// Units with a line that is not in the snapshot `since` (generated files left out).
pub fn changed_since(a: &Analysis, since: &Since) -> Vec<UnitRef> {
    let mut out = Vec::new();
    for (fi, fr) in a.files.iter().enumerate().filter(|(_, f)| !f.generated) {
        for (ui, u) in fr.units.iter().enumerate() {
            if u.lines.iter().any(|&i| !since.lines.contains(&fr.lines[i as usize].hash)) {
                out.push((fi as u32, ui as u32));
            }
        }
    }
    out
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn pct(p: Option<u32>) -> String {
    p.map_or("–".into(), |p| format!("{p} %"))
}

/// The one-line status: "61 % read, 22 % confirmed, 3 flagged, 140 lines not read".
pub fn status_line(a: &Analysis, state: Option<&State>) -> String {
    let c = coverage(a, state.map_or(&Lines::new(), |s| &s.you), state.map_or(&HashSet::new(), |s| &s.confirmed));
    let Some(s) = state else {
        return format!("not reviewed: {} in {}", plural(c.lines, "changed line", "changed lines"), plural(counted_files(a), "file", "files"));
    };
    if c.total <= 0.0 {
        return format!("nothing to read, {} flagged", s.flags.len());
    }
    format!(
        "{} read, {} confirmed, {} flagged, {} not read",
        pct(c.read_percent()),
        pct(c.confirmed_percent()),
        s.flags.len(),
        plural(c.lines_not_read, "line", "lines")
    )
}

fn counted_files(a: &Analysis) -> usize {
    a.files.iter().filter(|f| !f.generated).count()
}

// --- Report ----------------------------------------------------------------------------------

/// Lines on a side as `10` or `10-14` (1-based).
fn range(r: &std::ops::Range<u32>) -> String {
    if r.end <= r.start + 1 { format!("{}", r.start + 1) } else { format!("{}-{}", r.start + 1, r.end) }
}

/// `path:10-14`, with `(old)` for lines that exist only in the old version.
fn unit_loc(fr: &FileReview, u: usize) -> String {
    let unit = &fr.units[u];
    if !unit.new.is_empty() {
        format!("`{}:{}`", fr.path, range(&unit.new))
    } else {
        format!("`{}:{}` (old)", fr.old_path.as_deref().unwrap_or(&fr.path), range(&unit.old))
    }
}

fn line_loc(fr: &FileReview, side: Side, line: u32) -> String {
    match side {
        Side::New => format!("`{}:{}`", fr.path, line + 1),
        Side::Old => format!("`{}:{}` (old)", fr.old_path.as_deref().unwrap_or(&fr.path), line + 1),
    }
}

fn symbol(fr: &FileReview, u: usize) -> String {
    let s = &fr.units[u].symbol;
    if s.is_empty() { String::new() } else { format!(" `{s}`") }
}

/// The changed lines of a unit as a fenced diff block, at most 40 lines.
fn excerpt(out: &mut String, text: LineText, fi: usize, fr: &FileReview, u: usize, indent: &str) {
    let mut lines: Vec<(Side, u32)> = fr.units[u].lines.iter().map(|&i| (fr.lines[i as usize].side, fr.lines[i as usize].line)).collect();
    lines.sort();
    const MAX: usize = 40;
    let _ = writeln!(out, "\n{indent}```diff");
    for &(side, l) in lines.iter().take(MAX) {
        let t = text(fi, side, l).unwrap_or_default();
        let _ = writeln!(out, "{indent}{}{}", if side == Side::Old { '-' } else { '+' }, t.trim_end());
    }
    if lines.len() > MAX {
        let _ = writeln!(out, "{indent}… {} more lines", lines.len() - MAX);
    }
    let _ = writeln!(out, "{indent}```");
}

/// Plain lines of a file as a fenced block, for notes outside any changed unit.
fn plain_excerpt(out: &mut String, text: LineText, fi: usize, side: Side, first: u32, last: u32, indent: &str) {
    let _ = writeln!(out, "\n{indent}```");
    for l in first..=last.min(first + 11) {
        if let Some(t) = text(fi, side, l) {
            let _ = writeln!(out, "{indent}{}", t.trim_end());
        }
    }
    let _ = writeln!(out, "{indent}```");
}

/// A note's body as list item text: first line after the marker, the rest indented.
fn body(b: &str) -> String {
    b.trim().lines().collect::<Vec<_>>().join("\n  ")
}

/// The unit of `fr` that has a changed line in `first..=last` on `side`.
fn unit_at(fr: &FileReview, side: Side, first: u32, last: u32) -> Option<usize> {
    fr.lines.iter().find(|l| l.side == side && l.line >= first && l.line <= last).map(|l| l.unit as usize)
}

/// The Markdown review report.
pub fn report(input: &Input) -> String {
    let a = input.analysis;
    let o = input.options;
    let empty = State::default();
    let st = input.state.unwrap_or(&empty);
    let has_state = input.state.is_some();
    let by_path: HashMap<&str, usize> = a
        .files
        .iter()
        .enumerate()
        .flat_map(|(i, f)| std::iter::once((f.path.as_str(), i)).chain(f.old_path.as_deref().map(|p| (p, i))))
        .collect();
    let mut out = String::new();

    // 1. Header.
    let _ = writeln!(out, "# Review: {}\n", input.title);
    if !input.resolved.is_empty() && input.resolved != input.title {
        let _ = writeln!(out, "- Comparison: {}", input.resolved);
    }
    let _ = writeln!(out, "- Date: {}", input.date);
    if !input.reader.is_empty() {
        let _ = writeln!(out, "- Reader: {}", input.reader);
    }
    let mut tool = format!("- fastdiff {}", input.version);
    if !input.diff_options.is_empty() {
        let _ = write!(tool, ", {}", input.diff_options);
    }
    let _ = writeln!(out, "{tool}\n");

    // 2. Summary.
    let _ = writeln!(out, "## Summary\n");
    let counted: Vec<&FileReview> = a.files.iter().filter(|f| !f.generated).collect();
    let added: usize = counted.iter().map(|f| f.lines.iter().filter(|l| l.side == Side::New).count()).sum();
    let removed: usize = counted.iter().map(|f| f.lines.iter().filter(|l| l.side == Side::Old).count()).sum();
    let units: usize = counted.iter().map(|f| f.units.len()).sum();
    let generated = a.files.len() - counted.len();
    let _ = write!(
        out,
        "{}, {} (+{added} −{removed}) in {}.",
        plural(counted.len(), "file", "files"),
        plural(added + removed, "changed line", "changed lines"),
        plural(units, "unit", "units")
    );
    if generated > 0 {
        let _ = write!(out, " {} not counted.", plural(generated, "generated file", "generated files"));
    }
    let _ = writeln!(out, "\n");
    let you = coverage(a, &st.you, &st.confirmed);
    if has_state {
        let _ = writeln!(out, "**{}.**\n", status_line(a, Some(st)).replace(" flagged", " places flagged"));
        for (name, lines) in &st.others {
            let c = coverage(a, lines, &HashSet::new());
            let _ = writeln!(out, "- Read by {name}: {}", pct(c.read_percent()));
        }
        if you.seconds >= 30.0 {
            let _ = writeln!(out, "- Reading time: {} min", (you.seconds / 60.0).round() as u32);
        }
        if let Some(s) = &st.since {
            let n = changed_since(a, s).len();
            let what = if s.finished { "round" } else { "the last look (round" };
            let close = if s.finished { "" } else { ")" };
            let _ = writeln!(out, "- Changed since {what} {}{close}: {}", s.round, plural(n, "unit", "units"));
        }
        if !st.others.is_empty() || you.seconds >= 30.0 || st.since.is_some() {
            out.push('\n');
        }
    } else {
        let _ = writeln!(out, "Review mode was not used for this comparison, so there is no coverage.\n");
    }

    // 3. Intent and chapters.
    for (author, g) in input.guides {
        let _ = writeln!(out, "## Intent and chapters (by {author})\n");
        if !g.intent.trim().is_empty() {
            let _ = writeln!(out, "{}\n", g.intent.trim());
        }
        for (i, (c, refs)) in g.chapters.iter().zip(g.chapter_units(a)).enumerate() {
            let (r, t) = refs.iter().fold((0.0, 0.0), |(r, t), &(f, u)| {
                let fr = &a.files[f as usize];
                if fr.generated {
                    return (r, t);
                }
                let (ur, ut) = unit_read(fr, u as usize, &st.you);
                (r + ur, t + ut)
            });
            let cov = if has_state { format!(" · {} read", pct(percent(r, t))) } else { String::new() };
            let _ = writeln!(out, "### {}. {}{cov}\n", i + 1, c.title.trim());
            if !c.why.trim().is_empty() {
                let _ = writeln!(out, "{}\n", c.why.trim());
            }
            for p in &c.places {
                let lines = match (p.line, p.end_line) {
                    (Some(l), Some(e)) if e > l => format!(":{l}-{e}"),
                    (Some(l), _) => format!(":{l}"),
                    _ => String::new(),
                };
                let old = if p.side == Side::Old { " (old)" } else { "" };
                let _ = writeln!(out, "- `{}{lines}`{old}", p.file);
            }
            if !c.places.is_empty() {
                out.push('\n');
            }
        }
        let unexplained = g.unexplained(a);
        if !unexplained.is_empty() {
            let _ = writeln!(out, "Not in any chapter:\n");
            for (f, u) in unexplained {
                let fr = &a.files[f as usize];
                let _ = writeln!(out, "- {}{}", unit_loc(fr, u as usize), symbol(fr, u as usize));
            }
            out.push('\n');
        }
        let missing = g.missing(a);
        if !missing.is_empty() {
            let _ = writeln!(out, "Expected, but no matching change found:\n");
            for m in missing {
                let _ = writeln!(out, "- {m}");
            }
            out.push('\n');
        }
    }

    // 4. Findings: flags, own notes, agent notes.
    let notes: Vec<&Note> = input.notes.iter().filter(|n| !(o.open_only && n.resolved)).collect();
    let own: Vec<&&Note> = notes.iter().filter(|n| n.author == YOU).collect();
    let agent: Vec<&&Note> = notes.iter().filter(|n| n.author != YOU && o.agent_notes).collect();
    if !st.flags.is_empty() || !own.is_empty() || !agent.is_empty() {
        let _ = writeln!(out, "## Findings\n");
    }
    let text = input.line_text.filter(|_| o.excerpts);
    if !st.flags.is_empty() {
        let _ = writeln!(out, "### Your flags\n");
        let mut flags: Vec<&Flag> = st.flags.iter().collect();
        flags.sort_by_key(|f| (f.kind != "!", f.path.clone(), f.line));
        for f in flags {
            let what = if f.kind == "!" { "concern" } else { "unclear" };
            match locate_flag(a, f) {
                Some((fi, side, line)) => {
                    let fr = &a.files[fi];
                    let u = fr.lines.iter().find(|l| l.hash == f.hash).map(|l| l.unit as usize).unwrap_or(0);
                    let _ = writeln!(out, "- `{}` {what}: {}{}", f.kind, line_loc(fr, side, line), symbol(fr, u));
                    if let Some(t) = text {
                        excerpt(&mut out, t, fi, fr, u, "  ");
                    }
                }
                None => {
                    let at = if f.path.is_empty() { String::new() } else { format!(" `{}:{}`", f.path, f.line + 1) };
                    let _ = writeln!(out, "- `{}` {what}:{at} (the line has changed since)", f.kind);
                }
            }
        }
        out.push('\n');
    }
    let note_item = |out: &mut String, n: &Note, who: bool| {
        let fi = by_path.get(n.path.as_str()).copied();
        let side = n.side.unwrap_or(Side::New);
        let lines = if n.end_line > n.line { format!("{}-{}", n.line, n.end_line) } else { n.line.to_string() };
        let old = if n.side == Some(Side::Old) { " (old)" } else { "" };
        let by = if who { format!(" ({}, {})", n.author, n.kind) } else { format!(" ({})", n.kind) };
        let resolved = if n.resolved { " (resolved)" } else { "" };
        let _ = writeln!(out, "- `{}:{lines}`{old}{by}{resolved}: {}", n.path, body(&n.body));
        if let (Some(t), Some(fi)) = (text, fi) {
            let fr = &a.files[fi];
            let (first, last) = (n.line.saturating_sub(1), n.end_line.max(n.line).saturating_sub(1));
            match unit_at(fr, side, first, last) {
                Some(u) => excerpt(out, t, fi, fr, u, "  "),
                None => plain_excerpt(out, t, fi, side, first, last, "  "),
            }
        }
    };
    if !own.is_empty() {
        let _ = writeln!(out, "### Your notes\n");
        for n in &own {
            note_item(&mut out, n, false);
        }
        out.push('\n');
    }
    if !agent.is_empty() {
        let _ = writeln!(out, "### Agent notes\n");
        let _ = writeln!(out, "Notes by agents: claims to check, not results of this review.\n");
        for (kind, title) in [("issue", "Issues"), ("suggestion", "Suggestions"), ("question", "Questions"), ("explanation", "Explanations"), ("note", "Notes")] {
            let of: Vec<&&&Note> = agent.iter().filter(|n| n.kind == kind).collect();
            if of.is_empty() {
                continue;
            }
            let _ = writeln!(out, "#### {title}\n");
            for n in of {
                note_item(&mut out, n, true);
            }
            out.push('\n');
        }
    }

    // 5. Heuristic findings.
    if !a.findings.is_empty() {
        let _ = writeln!(out, "## Heuristic findings\n");
        let _ = writeln!(out, "Found by fastdiff's own checks, without understanding the code: worth a look, not proof.\n");
        let mut fs: Vec<&Finding> = a.findings.iter().collect();
        fs.sort_by_key(|f| (std::cmp::Reverse(f.severity), f.file, f.line));
        for f in fs {
            let fr = &a.files[f.file as usize];
            let sev = match f.severity {
                Severity::High => "high",
                Severity::Medium => "medium",
                Severity::Low => "low",
            };
            let related = f.related.as_ref().map(|(p, l)| format!(" (see `{p}:{}`)", l + 1)).unwrap_or_default();
            let _ = writeln!(out, "- **{sev}** · {}: {} {}{related}", f.kind.replace('_', " "), line_loc(fr, f.side, f.line), f.message);
        }
        out.push('\n');
    }

    // 6. Not read.
    if has_state {
        let mut unread = Vec::new();
        let mut partly = Vec::new();
        for (fi, fr) in a.files.iter().enumerate().filter(|(_, f)| !f.generated) {
            for u in 0..fr.units.len() {
                match unit_state(fr, u, &st.you, &st.confirmed) {
                    UnitState::Unread => unread.push((fi, u)),
                    UnitState::Partly => partly.push((fi, u)),
                    _ => {}
                }
            }
        }
        let _ = writeln!(out, "## Not read\n");
        if unread.is_empty() && partly.is_empty() {
            let _ = writeln!(out, "Every changed line was read.\n");
        }
        if !unread.is_empty() {
            let _ = writeln!(out, "No human has read these units:\n");
            for (fi, u) in unread {
                let fr = &a.files[fi];
                let _ = writeln!(out, "- {}{} ({})", unit_loc(fr, u), symbol(fr, u), plural(fr.units[u].lines.len(), "line", "lines"));
            }
            out.push('\n');
        }
        if !partly.is_empty() {
            let _ = writeln!(out, "Partly read:\n");
            for (fi, u) in partly {
                let fr = &a.files[fi];
                let (r, t) = unit_read(fr, u, &st.you);
                let _ = writeln!(out, "- {}{} ({} read of {})", unit_loc(fr, u), symbol(fr, u), pct(percent(r, t)), plural(fr.units[u].lines.len(), "line", "lines"));
            }
            out.push('\n');
        }
    }

    // 7. Noise set aside.
    if !o.open_only {
        noise_section(&mut out, a);
    }

    // 8. Per file.
    let flags_in: HashMap<usize, usize> = st.flags.iter().filter_map(|f| locate_flag(a, f)).fold(HashMap::new(), |mut m, (fi, _, _)| {
        *m.entry(fi).or_default() += 1;
        m
    });
    let mut rows = Vec::new();
    for (fi, fr) in a.files.iter().enumerate() {
        let plus = fr.lines.iter().filter(|l| l.side == Side::New).count();
        let minus = fr.lines.len() - plus;
        let name = match &fr.old_path {
            Some(old) => format!("`{old}` → `{}`", fr.path),
            None => format!("`{}`", fr.path),
        };
        if !has_state {
            let finds = a.findings.iter().filter(|f| f.file as usize == fi).count();
            rows.push(format!("| {name} | +{plus} −{minus} | {} | {finds} |", fr.units.len()));
            continue;
        }
        let flags = flags_in.get(&fi).copied().unwrap_or(0);
        if fr.generated {
            if !o.open_only {
                rows.push(format!("| {name} | +{plus} −{minus} | generated | | |"));
            }
            continue;
        }
        let c = coverage(&Analysis { files: vec![fr.clone()], ..Default::default() }, &st.you, &st.confirmed);
        if o.open_only && flags == 0 && c.lines_not_read == 0 {
            continue;
        }
        let conf = fr.units.iter().filter(|u| st.confirmed.contains(&u.hash)).count();
        let flags = if flags > 0 { flags.to_string() } else { String::new() };
        rows.push(format!("| {name} | +{plus} −{minus} | {} | {conf} of {} | {flags} |", pct(c.read_percent()), fr.units.len()));
    }
    if !rows.is_empty() {
        let _ = writeln!(out, "## Per file\n");
        if has_state {
            let _ = writeln!(out, "| File | Lines | Read | Confirmed | Flags |\n|---|---|---|---|---|");
        } else {
            let _ = writeln!(out, "| File | Lines | Units | Findings |\n|---|---|---|---|");
        }
        for r in rows {
            let _ = writeln!(out, "{r}");
        }
    }
    while out.ends_with("\n\n") {
        out.pop();
    }
    out
}

/// 7. What the coverage number leaves out and why.
fn noise_section(out: &mut String, a: &Analysis) {
    let mut items: Vec<String> = Vec::new();
    let mut moved = Vec::new();
    let mut renames: BTreeMap<(String, String), usize> = BTreeMap::new();
    let mut format: BTreeMap<&str, usize> = BTreeMap::new();
    let mut comment: BTreeMap<&str, usize> = BTreeMap::new();
    let mut systematic: BTreeMap<u32, usize> = BTreeMap::new();
    let mut deleted_files = Vec::new();
    let mut deleted_items = Vec::new();
    for fr in &a.files {
        if fr.generated {
            continue;
        }
        for (u, unit) in fr.units.iter().enumerate() {
            match &unit.noise {
                Some(Noise::Moved { path, line }) => {
                    let dir = if unit.new.is_empty() { "to" } else { "from" };
                    moved.push(format!("{}{} moved {dir} `{path}:{}`", unit_loc(fr, u), symbol(fr, u), line + 1));
                }
                Some(Noise::Rename { from, to }) => *renames.entry((from.clone(), to.clone())).or_default() += 1,
                Some(Noise::Format) => *format.entry(&fr.path).or_default() += 1,
                Some(Noise::Comment) => *comment.entry(&fr.path).or_default() += 1,
                Some(Noise::Systematic { group }) => *systematic.entry(*group).or_default() += 1,
                Some(Noise::DeletedFile) => {
                    if !deleted_files.contains(&fr.path) {
                        deleted_files.push(fr.path.clone());
                    }
                }
                Some(Noise::DeletedItem) => deleted_items.push(format!("{}{}", unit_loc(fr, u), symbol(fr, u))),
                Some(Noise::Generated) | None => {}
            }
        }
    }
    let per_file = |m: &BTreeMap<&str, usize>| m.iter().map(|(p, n)| format!("`{p}` ({n})")).collect::<Vec<_>>().join(", ");
    for m in moved {
        items.push(format!("- {m}"));
    }
    for ((from, to), n) in renames {
        items.push(format!("- Rename `{from}` → `{to}`: {}", plural(n, "unit", "units")));
    }
    if !format.is_empty() {
        items.push(format!("- Formatting only: {}", per_file(&format)));
    }
    if !comment.is_empty() {
        items.push(format!("- Comments only: {}", per_file(&comment)));
    }
    for (g, n) in systematic {
        items.push(format!("- Repeated edit (group {g}): {} after the first, costed by their difference only", plural(n, "unit", "units")));
    }
    if !deleted_files.is_empty() {
        items.push(format!("- Deleted files, one decision each: {}", deleted_files.iter().map(|p| format!("`{p}`")).collect::<Vec<_>>().join(", ")));
    }
    for d in deleted_items {
        items.push(format!("- Deleted whole: {d}"));
    }
    let generated: Vec<String> = a.files.iter().filter(|f| f.generated).map(|f| format!("`{}`", f.path)).collect();
    if !generated.is_empty() {
        items.push(format!("- Generated, lockfiles or vendored, not counted: {}", generated.join(", ")));
    }
    if items.is_empty() {
        return;
    }
    let _ = writeln!(out, "## Noise set aside\n");
    let _ = writeln!(out, "These changes cost little or nothing in the coverage number.\n");
    for i in items {
        let _ = writeln!(out, "{i}");
    }
    out.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guide::{Chapter, Place};
    use crate::noise::fixture::{item, run, spec};

    fn analysis() -> Analysis {
        let mut a = spec("src/a.rs", "fn one() {\n    1\n}\nfn two() {\n    2\n}\n", "fn one() {\n    10\n}\nfn two() {\n    20\n    21\n}\n");
        a.items = [vec![item("one", 0..3), item("two", 3..6)], vec![item("one", 0..3), item("two", 3..7)]];
        let b = spec("src/b.rs", "x\n", "y\n");
        let lock = spec("Cargo.lock", "a = 1\n", "a = 2\n");
        run(&[a, b, lock])
    }

    fn read_all(a: &Analysis, file: usize) -> Lines {
        a.files[file].lines.iter().map(|l| (l.hash, LineRead { credit: l.cost, read: true, seconds: 20.0 })).collect()
    }

    fn input<'a>(a: &'a Analysis, state: Option<&'a State>, guides: &'a [(String, Guide)], notes: &'a [Note]) -> Input<'a> {
        Input {
            title: "main..feature (x)",
            resolved: "main (abc1234) ↔ feature (def5678)",
            date: "2026-12-04",
            reader: "Sven",
            version: "0.1.0",
            diff_options: "",
            analysis: a,
            state,
            guides,
            notes,
            line_text: None,
            options: Options::default(),
        }
    }

    #[test]
    fn numbers_and_status() {
        let a = analysis();
        assert!(a.files[2].generated, "the lockfile is generated");
        let none = status_line(&a, None);
        assert_eq!(none, "not reviewed: 7 changed lines in 2 files");
        let mut st = State { you: read_all(&a, 0), ..Default::default() };
        let c = coverage(&a, &st.you, &st.confirmed);
        assert_eq!((c.lines, c.lines_not_read), (7, 2));
        assert!(c.read_percent().unwrap() > 50 && c.read_percent().unwrap() < 100);
        st.confirmed.insert(a.files[1].units[0].hash);
        st.flags.push(Flag { hash: a.files[0].lines[0].hash, kind: "!".into(), path: "src/a.rs".into(), side: Side::Old, line: 1 });
        let line = status_line(&a, Some(&st));
        assert!(line.ends_with("confirmed, 1 flagged, 2 lines not read"), "{line}");
        assert_eq!(unit_state(&a.files[0], 0, &st.you, &st.confirmed), UnitState::Read);
        assert_eq!(unit_state(&a.files[1], 0, &st.you, &st.confirmed), UnitState::Confirmed);
        let first = &a.files[0].lines[0];
        assert_eq!(locate_flag(&a, &st.flags[0]), Some((0, first.side, first.line)));
        // Since a snapshot without b.rs: only its unit changed.
        let since = Since { round: 1, finished: true, lines: a.files[0].lines.iter().map(|l| l.hash).collect() };
        assert_eq!(changed_since(&a, &since), vec![(1, 0)]);
        assert_eq!(percent(0.996, 1.0), Some(99));
        assert_eq!(percent(1.0, 1.0), Some(100));
    }

    #[test]
    fn report_without_review_mode() {
        let a = analysis();
        let r = report(&input(&a, None, &[], &[]));
        assert!(r.starts_with("# Review: main..feature (x)\n\n- Comparison: main (abc1234) ↔ feature (def5678)\n"), "{r}");
        assert!(r.contains("2 files, 7 changed lines (+4 −3) in 3 units. 1 generated file not counted."), "{r}");
        assert!(r.contains("Review mode was not used"), "{r}");
        assert!(!r.contains("## Not read"), "no coverage part: {r}");
        assert!(r.contains("| `src/b.rs` | +1 −1 | 1 | 0 |"), "{r}");
        assert!(r.contains("Generated, lockfiles or vendored, not counted: `Cargo.lock`"), "{r}");
    }

    #[test]
    fn full_report() {
        let a = analysis();
        let mut st = State { you: read_all(&a, 0), ..Default::default() };
        st.others.push(("claude (1a2b)".into(), a.all_lines().map(|(_, l)| (l.hash, LineRead { credit: l.cost, read: true, seconds: 0.0 })).collect()));
        st.confirmed.insert(a.files[0].units[0].hash);
        let two = a.files[0].units[1].lines[0] as usize;
        st.flags.push(Flag { hash: a.files[0].lines[two].hash, kind: "?".into(), path: "src/a.rs".into(), side: Side::New, line: 4 });
        st.flags.push(Flag { hash: 99, kind: "!".into(), path: "src/gone.rs".into(), side: Side::New, line: 0 });
        let guide = Guide {
            intent: "Bigger numbers.".into(),
            chapters: vec![Chapter { title: "The functions".into(), why: "Where it starts.".into(), places: vec![Place { file: "src/a.rs".into(), line: None, end_line: None, side: Side::New }] }],
            expected: vec!["a new `parse_config`".into()],
        };
        let guides = [("claude".to_string(), guide)];
        let note = |author: &str, kind: &str, line, resolved| Note {
            path: "src/a.rs".into(),
            side: None,
            line,
            end_line: line,
            kind: kind.into(),
            author: author.into(),
            body: format!("{kind} by {author}.\nSecond line."),
            resolved,
        };
        let notes = [note("you", "note", 2, false), note("claude", "issue", 5, false), note("claude", "explanation", 1, true)];
        let texts = |f: usize, side: Side, l: u32| -> Option<String> {
            let t = match (f, side) {
                (0, Side::Old) => "fn one() {\n    1\n}\nfn two() {\n    2\n}\n",
                (0, Side::New) => "fn one() {\n    10\n}\nfn two() {\n    20\n    21\n}\n",
                _ => return None,
            };
            t.lines().nth(l as usize).map(str::to_string)
        };
        let mut inp = input(&a, Some(&st), &guides, &notes);
        inp.line_text = Some(&texts);
        inp.options.excerpts = true;
        let r = report(&inp);
        assert!(r.contains("% confirmed, 2 places flagged, 2 lines not read.**"), "{r}");
        assert!(r.contains("- Read by claude (1a2b): 100 %"), "{r}");
        assert!(r.contains("## Intent and chapters (by claude)\n\nBigger numbers.\n\n### 1. The functions · 100 % read\n\nWhere it starts.\n\n- `src/a.rs`\n"), "{r}");
        assert!(r.contains("Not in any chapter:\n\n- `src/b.rs:1`"), "{r}");
        assert!(r.contains("Expected, but no matching change found:\n\n- a new `parse_config`"), "{r}");
        // `!` before `?`; a flag whose line is gone says so.
        let concern = r.find("- `!` concern: `src/gone.rs:1` (the line has changed since)").expect(&r);
        let unclear = r.find("- `?` unclear: `src/a.rs:5` `two`").expect(&r);
        assert!(concern < unclear);
        assert!(r.contains("  ```diff\n  -    2\n  +    20\n  +    21\n  ```"), "the excerpt of the flagged unit: {r}");
        assert!(r.contains("### Your notes\n\n- `src/a.rs:2` (note): note by you.\n  Second line."), "{r}");
        assert!(r.contains("#### Issues\n\n- `src/a.rs:5` (claude, issue): issue by claude."), "{r}");
        assert!(r.contains("(claude, explanation) (resolved)"), "{r}");
        assert!(r.contains("## Not read\n\nNo human has read these units:\n\n- `src/b.rs:1` (2 lines)"), "{r}");
        assert!(r.contains("| `src/a.rs` | +3 −2 | 100 % | 1 of 2 | 1 |"), "{r}");
        // Open items only, without agent notes.
        inp.options = Options { excerpts: false, agent_notes: false, open_only: true };
        let r = report(&inp);
        assert!(!r.contains("Agent notes") && !r.contains("```"), "{r}");
        assert!(!r.contains("## Noise set aside") && !r.contains("Cargo.lock"), "{r}");
        assert!(r.contains("| `src/b.rs` |") && r.contains("| `src/a.rs` |"), "a.rs has a flag: {r}");
    }
}
