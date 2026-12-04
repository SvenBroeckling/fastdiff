//! Diffs as text, without a window: for agents over MCP (`diff` tool). The comparisons are
//! the ones the command line understands (files, folders, git revisions).

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::bail;
use fastdiff_core::{ChunkKind, DiffOptions, FileDiff, TextFile, WhitespaceMode, diff_texts};
use fastdiff_tree::{CompareOptions, CompareSession, Status};

use crate::headless::status_letter;

use crate::cli::{self, Args};
use crate::input::{FileSpec, Request};
use crate::ui::review::Job;

pub struct DiffQuery {
    pub paths: Vec<String>,
    pub cwd: PathBuf,
    pub cached: bool,
    pub repo: Option<PathBuf>,
    /// Only these paths of a folder or git comparison (files, or folders with everything below).
    pub files: Option<Vec<String>>,
    pub context: u32,
    /// A list of changed files with line counts instead of the diff text.
    pub stat_only: bool,
    pub ignore_whitespace: bool,
    /// Stop adding file diffs once the text is this long.
    pub max_bytes: usize,
}

impl DiffQuery {
    pub fn args(&self) -> Args {
        Args { paths: self.paths.clone(), cached: self.cached, repo: self.repo.clone(), ..Default::default() }
    }

    pub fn options(&self) -> DiffOptions {
        DiffOptions {
            whitespace: if self.ignore_whitespace { WhitespaceMode::All } else { WhitespaceMode::Exact },
            ..Default::default()
        }
    }
}

/// Whether `path` is one of `only` (a file) or below one of them (a folder).
pub fn path_in(path: &str, only: &[String]) -> bool {
    only.iter().map(|e| e.trim_matches('/')).any(|e| {
        e.is_empty() || path == e || (path.len() > e.len() && path.starts_with(e) && path.as_bytes()[e.len()] == b'/')
    })
}

/// The diff of what `q` names, as unified diff text (or a stat list).
#[cfg(test)]
pub fn diff(q: &DiffQuery) -> anyhow::Result<String> {
    diff_read(q).map(|(t, _)| t)
}

/// Like [`diff`], with the files whose diff the text holds in full (none for `stat`), for the
/// reader's review coverage.
pub fn diff_read(q: &DiffQuery) -> anyhow::Result<(String, Vec<Job>)> {
    let opts = q.options();
    let mut read = Vec::new();
    match cli::resolve_in(&q.args(), &q.cwd)? {
        Request::Start => bail!("nothing to compare: give paths, or a cwd inside a git repository"),
        Request::Files { files, .. } => {
            if files.len() != 2 {
                bail!("three-way comparisons are not supported here");
            }
            let names: Vec<String> = files.iter().map(|f| f.label()).collect();
            let (a, b) = (load(&files[0])?, load(&files[1])?);
            let d = diff_texts(&a, &b, &opts);
            let mut out = String::new();
            if q.stat_only {
                let _ = writeln!(out, "M {} → {} (+{} −{})", names[0], names[1], added(&d), removed(&d));
            } else {
                unified(&mut out, &a, &b, &d, &names[0], &names[1], q.context);
                if !out.is_empty() && !a.is_binary() && !b.is_binary() {
                    // The path the app's file comparison uses: the right file's name.
                    let path = Path::new(&names[1]).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_else(|| names[1].clone());
                    read.push(Job { path, old_path: None, old: files[0].clone(), new: files[1].clone() });
                }
            }
            Ok((if out.is_empty() { "The files are identical.\n".into() } else { out }, read))
        }
        Request::Trees(spec) => {
            if spec.sources.len() != 2 {
                bail!("three-way comparisons are not supported here");
            }
            let session = CompareSession::start(spec.sources.clone(), CompareOptions::default());
            session.wait();
            let tree = session.tree();
            let mut out = String::new();
            let _ = writeln!(out, "# {}", spec.title);
            let mut count = 0;
            let mut truncated = 0;
            let mut order: Vec<usize> = (0..tree.nodes.len()).collect();
            order.sort_by(|&a, &b| tree.nodes[a].path.cmp(&tree.nodes[b].path));
            for i in order {
                let n = &tree.nodes[i];
                if n.is_dir() || !n.status.is_different() || n.status == Status::RenamedAway {
                    continue;
                }
                if q.files.as_ref().is_some_and(|f| !path_in(&n.path, f)) {
                    continue;
                }
                count += 1;
                let id = i as fastdiff_tree::NodeId;
                let spec_of = |pane: usize| -> FileSpec {
                    let path = if pane == 0 && n.entries[0].is_none() { n.rename_from.clone() } else { tree.pane_path(id, pane) };
                    match path {
                        Some(p) if n.entries[pane].is_some() || (pane == 0 && n.rename_from.is_some()) => {
                            FileSpec::Source { src: spec.sources[pane].clone(), path: p }
                        }
                        _ => FileSpec::Blank,
                    }
                };
                let (fa, fb) = (spec_of(0), spec_of(1));
                let (a, b) = (load(&fa)?, load(&fb)?);
                let d = diff_texts(&a, &b, &opts);
                if q.stat_only {
                    let _ = writeln!(out, "{} {} (+{} −{})", status_letter(n.status), n.path, added(&d), removed(&d));
                    continue;
                }
                if out.len() > q.max_bytes {
                    truncated += 1;
                    continue;
                }
                let from = n.rename_from.clone().unwrap_or_else(|| n.path.clone());
                let name_a = if matches!(fa, FileSpec::Blank) { "/dev/null".to_string() } else { format!("a/{from}") };
                let name_b = if matches!(fb, FileSpec::Blank) { "/dev/null".to_string() } else { format!("b/{}", n.path) };
                let _ = writeln!(out, "diff {} {}", name_a, name_b);
                if a.is_binary() || b.is_binary() {
                    let _ = writeln!(out, "Binary files differ");
                } else {
                    unified(&mut out, &a, &b, &d, &name_a, &name_b, q.context);
                    read.push(Job { path: n.path.clone(), old_path: n.rename_from.clone(), old: fa, new: fb });
                }
            }
            drop(tree);
            if count == 0 {
                out.push_str("No differences.\n");
            }
            if truncated > 0 {
                let _ = writeln!(
                    out,
                    "\n[{truncated} more changed files left out: the text reached {} bytes. Ask for them with `files`, or use stat.]",
                    q.max_bytes
                );
            }
            Ok((out, read))
        }
    }
}

fn load(spec: &FileSpec) -> anyhow::Result<TextFile> {
    Ok(TextFile::from_bytes(spec.load()?))
}

fn added(d: &FileDiff) -> u32 {
    d.chunks.iter().filter(|c| c.kind != ChunkKind::Equal).map(|c| c.b.len() as u32).sum()
}

fn removed(d: &FileDiff) -> u32 {
    d.chunks.iter().filter(|c| c.kind != ChunkKind::Equal).map(|c| c.a.len() as u32).sum()
}

/// Append the hunks of `d` (between `a` and `b`) in unified format with `context` lines.
pub fn unified(out: &mut String, a: &TextFile, b: &TextFile, d: &FileDiff, name_a: &str, name_b: &str, context: u32) {
    let changes: Vec<_> = d.chunks.iter().filter(|c| c.kind != ChunkKind::Equal).collect();
    if changes.is_empty() {
        return;
    }
    let _ = writeln!(out, "--- {name_a}\n+++ {name_b}");
    let (na, nb) = (a.line_count(), b.line_count());
    let mut i = 0;
    while i < changes.len() {
        // Changes closer than two contexts apart share a hunk.
        let mut j = i;
        while j + 1 < changes.len() && changes[j + 1].a.start.saturating_sub(changes[j].a.end) <= 2 * context {
            j += 1;
        }
        let a0 = changes[i].a.start.saturating_sub(context);
        let b0 = changes[i].b.start.saturating_sub(changes[i].a.start - a0);
        let a1 = (changes[j].a.end + context).min(na);
        let b1 = (changes[j].b.end + (a1 - changes[j].a.end)).min(nb);
        let start = |s: u32, len: u32| if len == 0 { s } else { s + 1 };
        let _ = writeln!(out, "@@ -{},{} +{},{} @@", start(a0, a1 - a0), a1 - a0, start(b0, b1 - b0), b1 - b0);
        let mut la = a0;
        for c in &changes[i..=j] {
            for l in la..c.a.start {
                let _ = writeln!(out, " {}", a.line(l));
            }
            for l in c.a.clone() {
                let _ = writeln!(out, "-{}", a.line(l));
            }
            for l in c.b.clone() {
                let _ = writeln!(out, "+{}", b.line(l));
            }
            la = c.a.end;
        }
        for l in la..a1 {
            let _ = writeln!(out, " {}", a.line(l));
        }
        i = j + 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> TextFile {
        TextFile::from_string(s.to_string())
    }

    #[test]
    fn unified_hunks() {
        let a = text("1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n");
        let b = text("1\n2\nthree\n4\n5\n6\n7\n8\n9\n10\neleven\n");
        let d = diff_texts(&a, &b, &DiffOptions::default());
        let mut out = String::new();
        unified(&mut out, &a, &b, &d, "a/x", "b/x", 1);
        assert_eq!(out, "--- a/x\n+++ b/x\n@@ -2,3 +2,3 @@\n 2\n-3\n+three\n 4\n@@ -10,1 +10,2 @@\n 10\n+eleven\n");
    }

    #[test]
    fn folders_and_subsets() {
        let dir = std::env::temp_dir().join(format!("fastdiff-headless-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (side, t) in [("l", "a\n"), ("r", "b\n")] {
            std::fs::create_dir_all(dir.join(side).join("src")).unwrap();
            std::fs::write(dir.join(side).join("src/x.txt"), t).unwrap();
            std::fs::write(dir.join(side).join("y.txt"), t).unwrap();
        }
        let q = |files: Option<Vec<String>>, stat_only| DiffQuery {
            paths: vec!["l".into(), "r".into()],
            cwd: dir.clone(),
            cached: false,
            repo: None,
            files,
            context: 3,
            stat_only,
            ignore_whitespace: false,
            max_bytes: 100_000,
        };
        let all = diff(&q(None, true)).unwrap();
        assert!(all.contains("M src/x.txt (+1 −1)") && all.contains("M y.txt"), "{all}");
        let sub = diff(&q(Some(vec!["src".into()]), false)).unwrap();
        assert!(sub.contains("--- a/src/x.txt\n+++ b/src/x.txt\n@@ -1,1 +1,1 @@\n-a\n+b\n"), "{sub}");
        assert!(!sub.contains("y.txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
