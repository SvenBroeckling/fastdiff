//! Review buffers in the app: pick units of the comparison (unread, flagged, a symbol, a
//! search, the pinboard, …), cut excerpts around them and show them stacked in one tab.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use fastdiff_core::{DiffOptions, TextFile, diff_texts};
use fastdiff_review::buffer::{Built, Excerpt, Role, build, excerpt_ranges, merge};
use fastdiff_review::order::{Order, order};
use fastdiff_review::{Analysis, Side};
use gpui::{AppContext as _, Context, Entity, ParentElement as _, Styled as _, Window, div, px};
use gpui_component::{
    ActiveTheme as _, WindowExt as _,
    input::{Input, InputEvent, InputState},
    v_flex,
};
use rayon::prelude::*;

use super::Workspace;
use super::review::{Job, Review, items_for};
use super::tree_view::TreeView;
use crate::input::FileSpec;

/// What a buffer shows.
#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    /// Everything not read yet, in reading order.
    Unread,
    /// The lines you flagged.
    Flagged,
    /// The tool's findings.
    Findings,
    /// Units that changed since the last round.
    Since,
    /// Units that define or use a name.
    Symbol(String),
    /// Changed lines that contain a text.
    Search(String),
    /// What you pinned.
    Pinboard,
    /// A group of the analysis (def-use cluster or the noise set aside).
    Group(usize),
    /// A name: where the change defines it, where it uses it, and where unchanged code uses
    /// it (which may have needed a change too).
    Callers(String),
}

impl Source {
    pub fn title(&self) -> String {
        match self {
            Source::Unread => "Unread".into(),
            Source::Flagged => "Flagged".into(),
            Source::Findings => "Findings".into(),
            Source::Since => "Since Last Round".into(),
            Source::Symbol(s) => format!("Symbol {s}"),
            Source::Search(s) => format!("Search “{s}”"),
            Source::Pinboard => "Pinboard".into(),
            Source::Group(i) => format!("Group {}", i + 1),
            Source::Callers(s) => format!("Callers of {s}"),
        }
    }

    fn empty(&self) -> &'static str {
        match self {
            Source::Unread => "Nothing unread: every changed line is read.",
            Source::Flagged => "No flagged lines (flag with ? or !).",
            Source::Findings => "No findings in this comparison.",
            Source::Since => "Nothing changed since the last round (or no round finished yet).",
            Source::Symbol(_) => "No changed code defines or uses this name.",
            Source::Search(_) => "No changed line contains this text.",
            Source::Pinboard => "The pinboard is empty (pin a unit with p).",
            Source::Group(_) => "This group is empty.",
            Source::Callers(_) => "Nothing defines or uses this name, in the change or around it.",
        }
    }
}

/// A buffer shown in a file view.
pub struct BufferInfo {
    pub built: Built,
    /// Path of each analysis file (excerpt `file` indexes this).
    pub paths: Vec<String>,
    pub title: String,
    pub source: Source,
}

/// The reader's state, copied for the background pass.
struct State {
    order: fastdiff_review::order::Order,
    /// The newest agent guide's chapters, for the Chapters order.
    chapters: Vec<Vec<(u32, u32)>>,
    read: HashSet<u64>,
    flags: Vec<(u64, String)>,
    since: Option<HashSet<u64>>,
    pins: Vec<(String, u64)>,
}

impl State {
    fn of(r: &Review, cx: &gpui::App) -> Self {
        let a = r.analysis.as_ref();
        let read = a
            .map(|a| a.files.iter().flat_map(|f| &f.lines).filter(|l| r.line_read(l.hash, l.cost) >= l.cost * 0.999).map(|l| l.hash).collect())
            .unwrap_or_default();
        let chapters = match (a, r.guides(cx).into_iter().next()) {
            (Some(a), Some((_, g))) => g.chapter_units(a),
            _ => Vec::new(),
        };
        State {
            // An agent's guide sets the order until the user picks one.
            order: match super::review::chosen_reading_order(cx) {
                None if !chapters.is_empty() => fastdiff_review::order::Order::Chapters,
                _ => super::review::reading_order(cx),
            },
            chapters,
            read,
            flags: r.flags.iter().map(|f| (f.hash, f.kind.clone())).collect(),
            since: r.since.as_ref().map(|(_, s)| s.clone()),
            pins: r.pins(cx),
        }
    }
}

/// A unit (or a line range) to show, with the header's reason.
struct Pick {
    file: usize,
    old: std::ops::Range<u32>,
    new: std::ops::Range<u32>,
    symbol: String,
    why: String,
    note: Option<String>,
}

fn unit_pick(a: &Analysis, f: usize, u: usize, why: String) -> Pick {
    let unit = &a.files[f].units[u];
    Pick { file: f, old: unit.old.clone(), new: unit.new.clone(), symbol: unit.symbol.clone(), why, note: None }
}

fn picks(source: &Source, a: &Analysis, texts: &[[Option<TextFile>; 2]], st: &State) -> Vec<Pick> {
    let mut out = Vec::new();
    match source {
        Source::Unread => {
            let risk = if st.order == Order::Risk { fastdiff_review::order::risk(a, &|_| 0) } else { Vec::new() };
            for (f, u) in order(a, st.order, &st.chapters, &risk) {
                let (f, u) = (f as usize, u as usize);
                let fr = &a.files[f];
                if fr.generated {
                    continue;
                }
                let unit = &fr.units[u];
                let open = unit.lines.iter().filter(|&&i| {
                    let l = &fr.lines[i as usize];
                    l.cost > 0.0 && !st.read.contains(&l.hash)
                });
                let n = open.count();
                if n > 0 {
                    out.push(unit_pick(a, f, u, if n == 1 { "1 line unread".into() } else { format!("{n} lines unread") }));
                }
            }
        }
        Source::Flagged => {
            for (hash, kind) in &st.flags {
                for (f, fr) in a.files.iter().enumerate() {
                    if let Some(l) = fr.lines.iter().find(|l| l.hash == *hash) {
                        let why = if kind == "!" { "flagged ! concern" } else { "flagged ? unclear" };
                        let mut p = unit_pick(a, f, l.unit as usize, why.into());
                        p.note = None;
                        out.push(p);
                    }
                }
            }
        }
        Source::Findings => {
            let mut fs: Vec<_> = a.findings.iter().collect();
            fs.sort_by_key(|f| std::cmp::Reverse(f.severity));
            for fnd in fs {
                let f = fnd.file as usize;
                let Some(fr) = a.files.get(f) else { continue };
                let unit = fr.lines.iter().find(|l| l.side == fnd.side && l.line == fnd.line).map(|l| l.unit as usize);
                let mut p = match unit {
                    Some(u) => unit_pick(a, f, u, fnd.kind.replace('_', " ")),
                    None => {
                        let r = fnd.line..fnd.line + 1;
                        let (old, new) = if fnd.side == Side::Old { (r, 0..0) } else { (0..0, r) };
                        Pick { file: f, old, new, symbol: String::new(), why: fnd.kind.replace('_', " "), note: None }
                    }
                };
                p.note = Some(fnd.message.clone());
                out.push(p);
            }
        }
        Source::Since => {
            let Some(since) = &st.since else { return out };
            for (f, fr) in a.files.iter().enumerate() {
                for (u, unit) in fr.units.iter().enumerate() {
                    let n = unit.lines.iter().filter(|&&i| !since.contains(&fr.lines[i as usize].hash)).count();
                    if n > 0 {
                        out.push(unit_pick(a, f, u, if n == 1 { "1 line new since the round".into() } else { format!("{n} lines new since the round") }));
                    }
                }
            }
        }
        Source::Symbol(name) | Source::Callers(name) => {
            let mut defs = Vec::new();
            let mut uses = Vec::new();
            for (f, fr) in a.files.iter().enumerate() {
                for (u, unit) in fr.units.iter().enumerate() {
                    if unit.defines.iter().any(|d| d == name) {
                        defs.push(unit_pick(a, f, u, format!("defines {name}")));
                    } else if unit.uses.iter().any(|d| d == name) {
                        let why = if unit.test { format!("tests {name}") } else { format!("uses {name}") };
                        uses.push((unit.test, unit_pick(a, f, u, why)));
                    }
                }
            }
            uses.sort_by_key(|(t, _)| *t);
            out.extend(defs);
            out.extend(uses.into_iter().map(|(_, p)| p));
        }
        Source::Search(q) => {
            let ql = q.to_lowercase();
            for (f, fr) in a.files.iter().enumerate() {
                let mut hits: HashMap<u32, usize> = HashMap::new();
                for l in &fr.lines {
                    let Some(t) = texts.get(f).and_then(|t| t[l.side.index()].as_ref()) else { continue };
                    if l.line < t.line_count() && t.line(l.line).to_lowercase().contains(&ql) {
                        *hits.entry(l.unit).or_default() += 1;
                    }
                }
                let mut units: Vec<_> = hits.into_iter().collect();
                units.sort();
                for (u, n) in units {
                    out.push(unit_pick(a, f, u as usize, if n == 1 { "1 hit".into() } else { format!("{n} hits") }));
                }
            }
        }
        Source::Group(gi) => {
            let Some(g) = a.groups.get(*gi) else { return out };
            for (k, &(f, u)) in g.units.iter().enumerate() {
                let why = g.why.get(k).filter(|w| !w.is_empty()).cloned().unwrap_or_else(|| g.title.clone());
                out.push(unit_pick(a, f as usize, u as usize, why));
            }
        }
        Source::Pinboard => {
            for (path, hash) in &st.pins {
                if let Some((f, fr)) = a.files.iter().enumerate().find(|(_, fr)| &fr.path == path)
                    && let Some(u) = fr.units.iter().position(|u| u.hash == *hash)
                {
                    out.push(unit_pick(a, f, u, "pinned".into()));
                }
            }
        }
    }
    out
}

fn load(s: &FileSpec) -> Option<TextFile> {
    match s {
        FileSpec::Blank => None,
        s => s.load().ok().map(TextFile::from_bytes).filter(|t| !t.is_binary()),
    }
}

/// Pick, cut and stack, off the UI thread.
fn make(source: Source, a: Arc<Analysis>, jobs: Vec<Job>, opts: DiffOptions, st: State, outside: Vec<(String, FileSpec)>) -> Option<BufferInfo> {
    let by_path: HashMap<&str, &Job> = jobs.iter().map(|j| (j.path.as_str(), j)).collect();
    let needs_all = matches!(source, Source::Search(_));
    // First the picks that need no text, so only their files are loaded.
    let empty: Vec<[Option<TextFile>; 2]> = Vec::new();
    let pre = if needs_all { Vec::new() } else { picks(&source, &a, &empty, &st) };
    let wanted: HashSet<usize> = if needs_all { (0..a.files.len()).collect() } else { pre.iter().map(|p| p.file).collect() };
    let texts: Vec<[Option<TextFile>; 2]> = a
        .files
        .par_iter()
        .enumerate()
        .map(|(f, fr)| match (wanted.contains(&f), by_path.get(fr.path.as_str())) {
            (true, Some(j)) => [load(&j.old), load(&j.new)],
            _ => [None, None],
        })
        .collect();
    let list = if needs_all { picks(&source, &a, &texts, &st) } else { pre };
    // Callers: unchanged files that use the name, after the analysis' files.
    let mut texts = texts;
    let mut extra_reviews: Vec<fastdiff_review::FileReview> = Vec::new();
    let mut outside_hits: Vec<(usize, u32)> = Vec::new();
    if let Source::Callers(name) = &source {
        let re = regex::Regex::new(&format!(r"\b{}\b", regex::escape(name))).ok();
        let found: Vec<(String, TextFile, Vec<u32>)> = outside
            .par_iter()
            .filter_map(|(path, spec)| {
                let re = re.as_ref()?;
                let t = load(spec)?;
                if !re.is_match(t.text()) {
                    return None;
                }
                let lines: Vec<u32> = (0..t.line_count()).filter(|&l| re.is_match(t.line(l))).take(20).collect();
                Some((path.clone(), t, lines))
            })
            .collect();
        for (path, t, lines) in found.into_iter().take(40) {
            let f = texts.len();
            texts.push([None, Some(t)]);
            extra_reviews.push(fastdiff_review::FileReview { path, ..Default::default() });
            outside_hits.extend(lines.into_iter().map(|l| (f, l)));
        }
    }
    if list.is_empty() && outside_hits.is_empty() {
        return None;
    }
    let empty_t = TextFile::empty();
    let mut prepared: HashMap<usize, (fastdiff_core::FileDiff, Vec<fastdiff_review::Item>)> = HashMap::new();
    let mut excerpts = Vec::new();
    for p in list {
        let t = &texts[p.file];
        let (diff, items) = prepared.entry(p.file).or_insert_with(|| {
            let (o, n) = (t[0].as_ref().unwrap_or(&empty_t), t[1].as_ref().unwrap_or(&empty_t));
            let path = &a.files[p.file].path;
            (diff_texts(o, n, &opts), t[1].as_ref().map(|n| items_for(path, n)).unwrap_or_default())
        });
        let (old, new) = excerpt_ranges(diff, items, p.old, p.new, 3, 60);
        let path = &a.files[p.file].path;
        let title = if p.symbol.is_empty() { path.clone() } else { format!("{path} › {}", p.symbol) };
        excerpts.push(Excerpt { file: p.file, old, new, title, why: p.why, role: Role::Changed, note: p.note });
    }
    let n_files = a.files.len();
    for (f, l) in outside_hits {
        let t = texts[f][1].as_ref().map_or(0, |t| t.line_count());
        let items = texts[f][1].as_ref().map(|t| items_for(&extra_reviews[f - n_files].path, t)).unwrap_or_default();
        let it = items.iter().filter(|it| it.lines.start <= l && l < it.lines.end).min_by_key(|it| it.lines.end - it.lines.start);
        let path = extra_reviews[f - n_files].path.clone();
        let title = match it {
            Some(it) => format!("{path} › {}", it.name),
            None => path,
        };
        let r = l.saturating_sub(2)..(l + 3).min(t);
        excerpts.push(Excerpt { file: f, old: 0..0, new: r, title, why: "uses it · not in the change".into(), role: Role::Outside, note: None });
    }
    let excerpts = merge(excerpts);
    let refs: Vec<[Option<&TextFile>; 2]> = texts.iter().map(|t| [t[0].as_ref(), t[1].as_ref()]).collect();
    let reviews: Vec<&fastdiff_review::FileReview> = a.files.iter().chain(extra_reviews.iter()).collect();
    let built = build(excerpts, &refs, &reviews);
    let title = match &source {
        Source::Group(i) => a.groups.get(*i).map_or_else(|| source.title(), |g| g.title.clone()),
        _ => source.title(),
    };
    Some(BufferInfo { built, paths: a.files.iter().chain(extra_reviews.iter()).map(|f| f.path.clone()).collect(), title, source })
}

/// The file whose type sets the syntax colors: the one all excerpts share, if they do.
fn syntax_path(info: &BufferInfo) -> Option<String> {
    let mut exts = info.built.excerpts.iter().map(|e| {
        let p = &info.paths[e.file];
        p.rsplit_once('.').map(|(_, x)| x.to_string())
    });
    let first = exts.next()??;
    exts.all(|x| x.as_deref() == Some(first.as_str())).then(|| format!("buffer.{first}"))
}

impl Workspace {
    /// Ctrl+Shift+F: search the changed lines of the comparison; the hits open as a buffer.
    pub fn search_changes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_tree().is_none() {
            window.push_notification("Search across changes works in folder and git comparisons.", cx);
            return;
        }
        let word = self.active_file_view(cx).and_then(|f| f.read(cx).word_at_cursor());
        let input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("Text in changed lines");
            if let Some(w) = &word {
                s.set_value(w.clone(), window, cx);
            }
            s
        });
        let ws = cx.entity().downgrade();
        window
            .subscribe(&input, cx, move |input, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    let q = input.read(cx).value().trim().to_string();
                    window.close_dialog(cx);
                    if !q.is_empty() {
                        let _ = ws.update(cx, |w, cx| w.open_buffer(Source::Search(q), window, cx));
                    }
                }
            })
            .detach();
        let focus = input.clone();
        window.open_dialog(cx, move |dialog, _, cx| {
            dialog.title("Search Changes").w(px(560.0)).child(
                v_flex().gap_2().child(Input::new(&input)).child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child("Finds the text in added and removed lines of every file; Enter shows the hits as one buffer."),
                ),
            )
        });
        focus.update(cx, |s, cx| s.focus(window, cx));
    }

    /// Open a buffer of the active folder or git comparison in a tab next to its files.
    pub fn open_buffer(&mut self, source: Source, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tree) = self.active_tree() else {
            window.push_notification("Buffers work in folder and git comparisons.", cx);
            return;
        };
        let review = tree.read(cx).review.clone();
        review.update(cx, |r, cx| r.ensure_analysis(cx));
        let outside = if matches!(source, Source::Callers(_)) { tree.read(cx).unchanged_files() } else { Vec::new() };
        cx.spawn_in(window, async move |this, cx| {
            let mut waited = 0;
            let analysis = loop {
                let a = review.read_with(cx, |r, _| r.analysis.clone());
                if let Some(a) = a {
                    break a;
                }
                if waited > 600 {
                    return None;
                }
                waited += 1;
                cx.background_executor().timer(Duration::from_millis(200)).await;
            };
            let (jobs, opts, st) = this
                .update(cx, |_, cx| {
                    let r = review.read(cx);
                    r.jobs(cx).map(|(j, o)| (j, o, State::of(r, cx)))
                })
                .ok()??;
            let src = source.clone();
            let info = cx.background_executor().spawn(async move { make(src, analysis, jobs, opts, st, outside) }).await;
            this.update_in(cx, |w, window, cx| match info {
                Some(info) => w.add_buffer_tab(&tree, review.clone(), info, window, cx),
                None => window.push_notification(source.empty(), cx),
            })
            .ok()
        })
        .detach();
    }

    fn add_buffer_tab(&mut self, tree: &Entity<TreeView>, review: Entity<Review>, info: BufferInfo, window: &mut Window, cx: &mut Context<Self>) {
        let key = format!("buffer:{}", info.title);
        let title = info.title.clone();
        let syntax = syntax_path(&info);
        let specs = vec![
            FileSpec::Memory { label: format!("{title} (old)"), bytes: Arc::from(info.built.old.as_bytes()), syntax: syntax.clone() },
            FileSpec::Memory { label: format!("{title} (new)"), bytes: Arc::from(info.built.new.as_bytes()), syntax },
        ];
        let labels = vec![format!("{title} · old"), format!("{title} · new")];
        let opts = self.file_options(cx);
        let info = Arc::new(info);
        let view = cx.new(|cx| {
            let mut v = super::file_view::FileDiffView::new(specs, labels, opts, cx);
            v.set_buffer(info, review, cx);
            v
        });
        // The same buffer again replaces the old one.
        self.add_tab_for_tree(tree, view, title, key, window, cx);
    }
}
