//! Review without a window: `--review-status`, `--review-report` and the MCP review tools
//! (`get_review`, `get_review_report`, `set_review_guide`, agent coverage from `diff`).
//!
//! A comparison is named like on the command line and resolved to the same comparison key as
//! in the app ([`comparison_key`]); the analysis runs here, the state comes from the annotation
//! database.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use fastdiff_annotations::{ComparisonKey, Store};
use fastdiff_annotations::review::{LineState, Session, YOU};
use fastdiff_core::{DiffOptions, TextFile, WhitespaceMode};
use fastdiff_review::guide::Guide;
use fastdiff_review::report::{self, Flag, LineRead, Lines, Note, Options, Since, State};
use fastdiff_review::{Analysis, FileReview, Side};
use fastdiff_tree::{CompareOptions, CompareSession, EntryKind, NodeId, Status};
use serde_json::{Value, json};

use crate::cli::{self, Args};
use crate::input::{FileSpec, Request};
use crate::ui::review::{Job, analyze_jobs, comparison_key};

/// A two-way comparison, resolved for review.
pub struct Comparison {
    /// The comparison's key, as the app builds it.
    pub key: ComparisonKey,
    /// The comparison as typed (`main..feature (repo)`).
    pub label: String,
    /// What it resolved to (`main ↔ feature (abc1234)`, the folders).
    pub resolved: String,
    pub jobs: Vec<Job>,
    pub opts: DiffOptions,
    pub repo: Option<fastdiff_git::Repo>,
}

impl Comparison {
    /// Resolve `args` (relative paths from `cwd`) like the command line, and list the changed
    /// files (this compares the trees).
    pub fn resolve(args: &Args, cwd: &Path, opts: DiffOptions) -> anyhow::Result<Comparison> {
        let request = cli::resolve_in(args, cwd)?;
        let origin = cli::origin_in(args, cwd);
        let (jobs, resolved, repo) = match request {
            Request::Start => bail!("nothing to compare: give revisions or paths, or run it inside a git repository"),
            Request::Files { files, .. } => {
                if files.len() != 2 {
                    bail!("review works on two-way comparisons");
                }
                let resolved = format!("{} ↔ {}", files[0].label(), files[1].label());
                let label = files[1].label();
                let path = Path::new(&label).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or(label);
                (vec![Job { path, old_path: None, old: files[0].clone(), new: files[1].clone() }], resolved, None)
            }
            Request::Trees(spec) => {
                if spec.sources.len() != 2 {
                    bail!("review works on two-way comparisons");
                }
                let session = CompareSession::start(spec.sources.clone(), CompareOptions::default());
                session.wait();
                let tree = session.tree();
                let mut jobs = Vec::new();
                for (i, n) in tree.nodes.iter().enumerate() {
                    if n.is_dir() || !matches!(n.status, Status::Modified | Status::Added | Status::Removed | Status::Renamed) {
                        continue;
                    }
                    let id = i as NodeId;
                    let spec_of = |pane: usize| -> FileSpec {
                        let entry = n.entries[pane].as_ref();
                        let path = match entry {
                            None if pane == 0 => n.rename_from.clone(),
                            Some(_) => tree.pane_path(id, pane),
                            None => None,
                        };
                        match path {
                            Some(p) if entry.is_none_or(|e| matches!(e.kind, EntryKind::File | EntryKind::Symlink)) => {
                                FileSpec::Source { src: spec.sources[pane].clone(), path: p }
                            }
                            _ => FileSpec::Blank,
                        }
                    };
                    jobs.push(Job { path: n.path.clone(), old_path: n.rename_from.clone(), old: spec_of(0), new: spec_of(1) });
                }
                jobs.sort_by(|a, b| a.path.cmp(&b.path));
                drop(tree);
                // Revisions with their commit ids: a branch moves, the report should say where it was.
                let resolved = match &spec.repo {
                    Some(repo) => spec
                        .sources
                        .iter()
                        .map(|s| {
                            let l = s.label();
                            repo.commit_info(&l).map(|c| format!("{l} ({})", c.short_id)).unwrap_or(l)
                        })
                        .collect::<Vec<_>>()
                        .join(" ↔ "),
                    None => spec.title.clone(),
                };
                (jobs, resolved, spec.repo.clone())
            }
        };
        let (key, label) = comparison_key(Some(&origin), &resolved);
        Ok(Comparison { key, label, resolved, jobs, opts, repo })
    }

    pub fn analyze(&self) -> Analysis {
        analyze_jobs(&self.jobs, &self.opts)
    }

    /// `file` as a path in the comparison: a path of it as given, else a file on disk (absolute
    /// or relative to `cwd`) that is one of its files or inside its repository.
    pub fn path_in(&self, file: &str, cwd: &Path) -> String {
        let plain = file.trim_start_matches("./");
        if self.jobs.iter().any(|j| j.path == plain || j.old_path.as_deref() == Some(plain)) {
            return plain.to_string();
        }
        let abs = cwd.join(file);
        let abs = fastdiff_annotations::normalize_path(&abs).unwrap_or(abs);
        for j in &self.jobs {
            if self.note_path(j, Side::New).is_some_and(|p| p == abs) {
                return j.path.clone();
            }
            if self.note_path(j, Side::Old).is_some_and(|p| p == abs) {
                return j.old_path.clone().unwrap_or_else(|| j.path.clone());
            }
        }
        if let Some(w) = self.repo.as_ref().and_then(|r| r.workdir()) {
            let w = fastdiff_annotations::normalize_path(&w).unwrap_or(w);
            if let Ok(rel) = abs.strip_prefix(&w) {
                return rel.to_string_lossy().replace('\\', "/");
            }
        }
        plain.to_string()
    }

    /// The file on disk that notes on `job`'s `side` are kept under: the file itself, or for a
    /// git revision the same path in the working tree.
    fn note_path(&self, job: &Job, side: Side) -> Option<PathBuf> {
        let (spec, path) = match side {
            Side::Old => (&job.old, job.old_path.as_deref().unwrap_or(&job.path)),
            Side::New => (&job.new, job.path.as_str()),
        };
        let p = spec.local_path().or_else(|| self.repo.as_ref()?.workdir().map(|w| w.join(path)))?;
        Some(fastdiff_annotations::normalize_path(&p).unwrap_or(p))
    }
}

/// The annotation database, if it exists (nothing is created just to read).
pub fn open_store() -> Option<Store> {
    let path = fastdiff_annotations::default_path();
    path.exists().then(|| Store::open(&path).ok()).flatten()
}

fn read(l: &LineState) -> LineRead {
    LineRead { credit: l.credit, read: l.read, seconds: l.seconds }
}

/// The stored review of a comparison: the session, its state and the agents' guides.
pub struct Stored {
    pub session: Option<Session>,
    pub state: Option<State>,
    pub guides: Vec<(String, Guide)>,
}

pub fn stored(store: Option<&Store>, key: &ComparisonKey) -> Stored {
    let Some((store, s)) = store.and_then(|st| Some((st, st.find_review_session(key).ok()??))) else {
        return Stored { session: None, state: None, guides: Vec::new() };
    };
    let lines = |reader: &str| -> Lines { store.review_lines(s.id, reader).unwrap_or_default().iter().map(|(h, l)| (*h, read(l))).collect() };
    let others = store.review_readers(s.id).unwrap_or_default().into_iter().filter(|r| r != YOU).map(|r| (r.clone(), lines(&r))).collect();
    let flags = store
        .review_flags(s.id)
        .unwrap_or_default()
        .into_iter()
        .map(|f| Flag { hash: f.hash, kind: f.kind, path: f.path, side: if f.side == "old" { Side::Old } else { Side::New }, line: f.line })
        .collect();
    let rounds = store.review_rounds(s.id).unwrap_or_default();
    let since = rounds.iter().rfind(|r| r.finished).or(rounds.last()).map(|r| Since {
        round: r.round,
        finished: r.finished,
        lines: store.review_round_lines(s.id, r.round).unwrap_or_default(),
    });
    let state = State { you: lines(YOU), others, confirmed: store.confirmed_units(s.id).unwrap_or_default(), flags, since };
    let guides = store.review_guides(s.id).unwrap_or_default().into_iter().filter_map(|(a, body, _)| Some((a, Guide::parse(&body)?))).collect();
    Stored { session: Some(s), state: Some(state), guides }
}

/// The comparison's annotations on its changed files.
pub fn notes(store: Option<&Store>, cmp: &Comparison, a: &Analysis) -> Vec<Note> {
    let Some((store, id)) = store.and_then(|st| Some((st, st.find_comparison(&cmp.key).ok()??.id))) else { return Vec::new() };
    let jobs: HashMap<&str, &Job> = cmp.jobs.iter().map(|j| (j.path.as_str(), j)).collect();
    // Path on disk → (path in the comparison, side it came from).
    let mut on_disk: HashMap<PathBuf, (String, Side)> = HashMap::new();
    for f in &a.files {
        let Some(job) = jobs.get(f.path.as_str()) else { continue };
        for side in [Side::Old, Side::New] {
            if let Some(p) = cmp.note_path(job, side) {
                let shown = if side == Side::Old { f.old_path.clone().unwrap_or_else(|| f.path.clone()) } else { f.path.clone() };
                // Both sides on one path (a git revision against the working tree): the new side.
                on_disk.insert(p, (shown, side));
            }
        }
    }
    let paths: Vec<&Path> = on_disk.keys().map(PathBuf::as_path).collect();
    let mut out: Vec<Note> = store
        .for_paths_in(&id, &paths)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|n| {
            let (path, found) = on_disk.get(&n.path)?;
            let side = match n.side {
                Some(fastdiff_annotations::Side::Old) => Some(Side::Old),
                Some(fastdiff_annotations::Side::New) => Some(Side::New),
                None if *found == Side::Old => Some(Side::Old),
                None => None,
            };
            Some(Note {
                path: path.clone(),
                side,
                line: n.line,
                end_line: n.end_line,
                kind: n.kind.to_string(),
                author: n.author,
                body: n.body,
                resolved: n.resolved,
            })
        })
        .collect();
    out.sort_by(|a, b| (&a.path, a.line).cmp(&(&b.path, b.line)));
    out
}

/// The human reader's name: git `user.name`, else the login name.
pub fn reader_name(repo: Option<&fastdiff_git::Repo>) -> String {
    repo.and_then(|r| r.user_name())
        .or_else(|| std::env::var("USER").ok())
        .or_else(|| std::env::var("USERNAME").ok())
        .unwrap_or_else(|| "you".into())
}

/// Today as `YYYY-MM-DD` (UTC).
pub fn today() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let days = (secs / 86_400) as i64;
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

fn options_text(o: &DiffOptions) -> &'static str {
    match o.whitespace {
        WhitespaceMode::All => "ignoring whitespace",
        WhitespaceMode::Change => "ignoring changes in whitespace",
        _ => "",
    }
}

/// The Markdown report of a comparison.
pub fn report_markdown(cmp: &Comparison, a: &Analysis, store: Option<&Store>, options: Options) -> String {
    let st = stored(store, &cmp.key);
    let notes = notes(store, cmp, a);
    let jobs: HashMap<&str, &Job> = cmp.jobs.iter().map(|j| (j.path.as_str(), j)).collect();
    let cache: RefCell<HashMap<(usize, Side), Option<TextFile>>> = RefCell::default();
    let line_text = |f: usize, side: Side, l: u32| -> Option<String> {
        let mut cache = cache.borrow_mut();
        let text = cache.entry((f, side)).or_insert_with(|| {
            let job = jobs.get(a.files.get(f)?.path.as_str())?;
            let spec = if side == Side::Old { &job.old } else { &job.new };
            spec.load().ok().map(TextFile::from_bytes)
        });
        text.as_ref().filter(|t| l < t.line_count()).map(|t| t.line(l).to_string())
    };
    let reader = reader_name(cmp.repo.as_ref());
    let date = today();
    report::report(&report::Input {
        title: &cmp.label,
        resolved: &cmp.resolved,
        date: &date,
        reader: &reader,
        version: env!("CARGO_PKG_VERSION"),
        diff_options: options_text(&cmp.opts),
        analysis: a,
        state: st.state.as_ref(),
        guides: &st.guides,
        notes: &notes,
        line_text: Some(&line_text),
        options,
    })
}

/// `--review-status` and `--review-report`.
pub fn run(args: &Args) -> anyhow::Result<()> {
    let cwd = std::env::current_dir().context("current directory")?;
    let cmp = Comparison::resolve(args, &cwd, crate::headless::diff_options(args))?;
    let a = cmp.analyze();
    let store = open_store();
    if args.review_status {
        let st = stored(store.as_ref(), &cmp.key);
        println!("{}", report::status_line(&a, st.state.as_ref()));
        return Ok(());
    }
    let options = Options { excerpts: args.excerpts, agent_notes: !args.no_agent_notes, open_only: args.open_only };
    let mut md = report_markdown(&cmp, &a, store.as_ref(), options);
    md.push('\n');
    match &args.output {
        Some(path) => std::fs::write(path, md).with_context(|| format!("writing {}", path.display()))?,
        None => std::io::stdout().lock().write_all(md.as_bytes())?,
    }
    Ok(())
}

// --- For agents ------------------------------------------------------------------------------

/// Give `reader` (an agent) full credit for every changed line of `jobs`: the files a `diff`
/// call returned in full. Creates the session if there is none; review mode stays as it is.
/// Returns the number of lines credited.
pub fn credit_reader(store: &Store, key: &ComparisonKey, label: &str, jobs: &[Job], opts: &DiffOptions, reader: &str) -> anyhow::Result<usize> {
    if jobs.is_empty() || reader == YOU {
        return Ok(0);
    }
    let a = analyze_jobs(jobs, opts);
    let lines: Vec<(u64, f32)> = a.all_lines().map(|(_, l)| (l.hash, l.cost.max(0.0))).collect();
    if lines.is_empty() {
        return Ok(0);
    }
    let s = store.review_session(key, label)?;
    store.mark_review_read(s.id, reader, &lines)?;
    Ok(lines.len())
}

/// Lines of a unit for agents: file, side, line and end_line (1-based).
fn unit_json(fr: &FileReview, u: usize) -> Value {
    let unit = &fr.units[u];
    let (side, r, path) =
        if unit.new.is_empty() { ("old", &unit.old, fr.old_path.as_deref().unwrap_or(&fr.path)) } else { ("new", &unit.new, fr.path.as_str()) };
    let mut v = json!({ "file": path, "side": side, "line": r.start + 1, "end_line": r.end.max(r.start + 1) });
    if !unit.symbol.is_empty() {
        v["symbol"] = json!(unit.symbol);
    }
    v
}

const MAX_UNITS: usize = 100;

/// `get_review`: the review state of a comparison for an agent.
pub fn review_json(cmp: &Comparison, a: &Analysis, store: Option<&Store>) -> Value {
    let st = stored(store, &cmp.key);
    let empty = State::default();
    let state = st.state.as_ref().unwrap_or(&empty);
    let you = report::coverage(a, &state.you, &state.confirmed);
    let mut coverage = vec![json!({
        "reader": "you (the user)",
        "read_percent": you.read_percent(),
        "confirmed_percent": you.confirmed_percent(),
        "lines_not_read": you.lines_not_read,
        "changed_lines": you.lines,
    })];
    for (name, lines) in &state.others {
        let c = report::coverage(a, lines, &HashSet::new());
        coverage.push(json!({ "reader": name, "read_percent": c.read_percent(), "lines_not_read": c.lines_not_read }));
    }
    let mut unread = Vec::new();
    let mut more = 0;
    for fr in a.files.iter().filter(|f| !f.generated) {
        for u in 0..fr.units.len() {
            let s = report::unit_state(fr, u, &state.you, &state.confirmed);
            if !matches!(s, report::UnitState::Unread | report::UnitState::Partly) {
                continue;
            }
            if unread.len() >= MAX_UNITS {
                more += 1;
                continue;
            }
            let mut v = unit_json(fr, u);
            v["state"] = json!(s.as_str());
            if s == report::UnitState::Partly {
                let (r, t) = report::unit_read(fr, u, &state.you);
                v["read_percent"] = json!(report::percent(r, t));
            }
            unread.push(v);
        }
    }
    let flagged: Vec<Value> = state
        .flags
        .iter()
        .map(|f| match report::locate_flag(a, f) {
            Some((fi, side, line)) => {
                let fr = &a.files[fi];
                let path = if side == Side::Old { fr.old_path.as_deref().unwrap_or(&fr.path) } else { &fr.path };
                json!({ "kind": f.kind, "file": path, "line": line + 1, "side": if side == Side::Old { "old" } else { "new" } })
            }
            None => json!({ "kind": f.kind, "file": f.path, "line": f.line + 1, "changed": true }),
        })
        .collect();
    let chapters: Vec<Value> = st
        .guides
        .iter()
        .map(|(author, g)| {
            let chapters: Vec<Value> = g
                .chapters
                .iter()
                .zip(g.chapter_units(a))
                .map(|(c, refs)| {
                    let (r, t) = refs.iter().fold((0.0, 0.0), |(r, t), &(f, u)| {
                        let (ur, ut) = report::unit_read(&a.files[f as usize], u as usize, &state.you);
                        (r + ur, t + ut)
                    });
                    json!({ "title": c.title, "units": refs.len(), "read_percent": report::percent(r, t) })
                })
                .collect();
            json!({ "author": author, "intent": g.intent, "chapters": chapters, "unexplained_units": g.unexplained(a).len() })
        })
        .collect();
    let findings: Vec<Value> = a
        .findings
        .iter()
        .map(|f| {
            let fr = &a.files[f.file as usize];
            json!({ "kind": f.kind, "severity": f.severity, "file": fr.path, "side": f.side, "line": f.line + 1, "message": f.message })
        })
        .collect();
    let mut v = json!({
        "comparison": cmp.label,
        "review_mode": st.session.as_ref().is_some_and(|s| s.mode),
        "coverage": coverage,
        "unread": unread,
        "flagged": flagged,
        "findings": findings,
    });
    if more > 0 {
        v["unread_more"] = json!(more);
    }
    if st.session.is_none() {
        v["note"] = json!("Review mode was never used for this comparison, so nothing is read yet.");
    }
    if !chapters.is_empty() {
        v["guides"] = json!(chapters);
    }
    if let Some(since) = &state.since {
        let units: Vec<Value> = report::changed_since(a, since).into_iter().map(|(f, u)| unit_json(&a.files[f as usize], u as usize)).collect();
        v["changed_since"] = json!({ "round": since.round, "finished": since.finished, "units": units });
    }
    v
}

/// `set_review_guide`: store `guide` for `author` and check it against the comparison.
pub fn set_guide(store: &Store, cmp: &Comparison, a: &Analysis, author: &str, guide: &Guide) -> anyhow::Result<Value> {
    let s = store.review_session(&cmp.key, &cmp.label)?;
    store.set_review_guide(s.id, author, &guide.to_json())?;
    let unexplained: Vec<Value> = guide.unexplained(a).into_iter().map(|(f, u)| unit_json(&a.files[f as usize], u as usize)).collect();
    let missing = guide.missing(a);
    let note = match (unexplained.is_empty(), missing.is_empty()) {
        (true, true) => "Every changed unit is in a chapter.".to_string(),
        (false, _) => format!(
            "{} not in any chapter: add them to a chapter (or say in chat why they are there) and call set_review_guide again.",
            if unexplained.len() == 1 { "1 unit is".to_string() } else { format!("{} units are", unexplained.len()) }
        ),
        (true, false) => "Every changed unit is in a chapter; some expected changes match nothing.".to_string(),
    };
    Ok(json!({ "stored": true, "author": author, "chapters": guide.chapters.len(), "unexplained": unexplained, "missing": missing, "note": note }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::TestDir;

    #[test]
    fn dates() {
        let t = today();
        assert_eq!(t.len(), 10);
        assert!(t.starts_with("20"), "{t}");
    }

    #[test]
    fn folders_review_and_report() {
        let dir = TestDir::new("fastdiff-review-cli-");
        for (side, t) in [("l", "fn a() {\n    1\n}\n"), ("r", "fn a() {\n    2\n}\n")] {
            std::fs::create_dir_all(dir.join(side)).unwrap();
            std::fs::write(dir.join(side).join("x.rs"), t).unwrap();
            std::fs::write(dir.join(side).join("same.rs"), "same\n").unwrap();
        }
        let args = Args { paths: vec!["l".into(), "r".into()], ..Default::default() };
        let cmp = Comparison::resolve(&args, &dir, DiffOptions::default()).unwrap();
        let key = cmp.key.to_string();
        assert!(key.starts_with("paths:") && key.ends_with("/r"), "{key}");
        assert_eq!(cmp.jobs.iter().map(|j| j.path.as_str()).collect::<Vec<_>>(), ["x.rs"]);
        let a = cmp.analyze();
        assert_eq!(report::status_line(&a, None), "not reviewed: 2 changed lines in 1 file");
        let store = Store::open_in_memory().unwrap();
        // An agent reads it; the human has not.
        let n = credit_reader(&store, &cmp.key, &cmp.label, &cmp.jobs, &cmp.opts, "claude (1234)").unwrap();
        assert_eq!(n, 2);
        let st = stored(Some(&store), &cmp.key);
        assert!(st.session.as_ref().is_some_and(|s| !s.mode), "a session, review mode off");
        assert_eq!(report::status_line(&a, st.state.as_ref()), "0 % read, 0 % confirmed, 0 flagged, 2 lines not read");
        let v = review_json(&cmp, &a, Some(&store));
        assert_eq!(v["coverage"][1]["reader"], "claude (1234)");
        assert_eq!(v["coverage"][1]["read_percent"], 100);
        assert_eq!(v["unread"][0]["file"], "x.rs");
        // A note by the user on the new side shows in the report, one in another comparison
        // does not.
        let other = store.comparison(&ComparisonKey::View("other".into()), "other").unwrap().id;
        let note = |comparison: String, body: &str| fastdiff_annotations::NewAnnotation {
            comparison,
            path: dir.join("r/x.rs"),
            line: 2,
            body: body.into(),
            author: YOU.into(),
            ..Default::default()
        };
        store.add(note(other, "Elsewhere")).unwrap();
        let id = store.find_comparison(&cmp.key).unwrap().expect("credit_reader registered it").id;
        store.add(note(id, "Why 2?")).unwrap();
        let md = report_markdown(&cmp, &a, Some(&store), Options { excerpts: true, ..Default::default() });
        assert!(md.contains("- Read by claude (1234): 100 %"), "{md}");
        assert!(!md.contains("Elsewhere"), "{md}");
        assert!(md.contains("### Your notes\n\n- `x.rs:2` (note): Why 2?\n\n  ```diff\n  -    1\n  +    2\n  ```"), "{md}");
        assert!(md.contains("No human has read these units:\n\n- `x.rs:2`"), "{md}");
    }
}
