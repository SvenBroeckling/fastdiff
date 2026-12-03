//! Headless output: `--brief`, `--stat`, `--json`.

use std::io::Write as _;
use std::time::Instant;

use fastdiff_core::{DiffOptions, TextFile, WhitespaceMode, diff_texts};
use fastdiff_tree::{CompareLevel, CompareOptions, CompareSession, CompareTree, NodeId, Status};
use serde::Serialize;

use crate::cli::Args;
use crate::input::Request;

pub fn diff_options(args: &Args) -> DiffOptions {
    DiffOptions {
        whitespace: if args.ignore_all_space {
            WhitespaceMode::All
        } else if args.ignore_space_change {
            WhitespaceMode::Change
        } else {
            WhitespaceMode::Exact
        },
        ..Default::default()
    }
}

#[derive(Serialize)]
struct JsonEntry<'a> {
    path: &'a str,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    renamed_from: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    similarity: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    added: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    removed: Option<u32>,
}

pub fn status_letter(s: Status) -> &'static str {
    match s {
        Status::Modified => "M",
        Status::Added => "A",
        Status::Removed => "D",
        Status::Renamed => "R",
        Status::RenamedAway => "-",
        Status::TypeChanged => "T",
        Status::Error => "E",
        Status::Same | Status::SameFiltered | Status::DodgySame => "=",
        Status::Pending => "?",
    }
}

fn status_name(s: Status) -> &'static str {
    match s {
        Status::Modified => "modified",
        Status::Added => "added",
        Status::Removed => "removed",
        Status::Renamed => "renamed",
        Status::RenamedAway => "renamed-away",
        Status::TypeChanged => "type-changed",
        Status::Error => "error",
        Status::Same => "same",
        Status::SameFiltered => "same-filtered",
        Status::DodgySame => "same-quick",
        Status::Pending => "pending",
    }
}

/// Returns Ok(true) if the inputs differ.
pub fn run(request: &Request, args: &Args) -> anyhow::Result<bool> {
    let out = std::io::stdout();
    let mut out = out.lock();
    match request {
        Request::Start => anyhow::bail!("nothing to compare"),
        Request::Files { files, .. } => {
            if files.len() != 2 {
                anyhow::bail!("headless mode supports 2 files");
            }
            let a = TextFile::from_bytes(files[0].load()?);
            let b = TextFile::from_bytes(files[1].load()?);
            let t = Instant::now();
            let d = diff_texts(&a, &b, &diff_options(args));
            let el = t.elapsed();
            let differs = !d.equal_under_options();
            if args.json {
                serde_json::to_writer_pretty(
                    &mut out,
                    &serde_json::json!({
                        "left": files[0].label(), "right": files[1].label(),
                        "identical": d.identical(), "changes": d.stats.changes,
                        "added": d.stats.added, "removed": d.stats.removed,
                        "elapsed_ms": el.as_secs_f64() * 1e3,
                    }),
                )?;
                writeln!(out)?;
            } else if differs {
                writeln!(
                    out,
                    "{} ↔ {}: {} changes, +{} −{}",
                    files[0].label(),
                    files[1].label(),
                    d.stats.changes,
                    d.stats.added,
                    d.stats.removed
                )?;
            }
            Ok(differs)
        }
        Request::Trees(spec) => {
            let opts = CompareOptions {
                level: if args.quick {
                    CompareLevel::SizeMtime { tolerance_ns: 0 }
                } else {
                    CompareLevel::Content
                },
                line_stats: args.stat || args.json,
                ..Default::default()
            };
            let t = Instant::now();
            let session = CompareSession::start(spec.sources.clone(), opts);
            session.wait();
            let el = t.elapsed();
            let tree = session.tree();
            let mut files = Vec::new();
            collect_files(&tree, CompareTree::ROOT, &mut files);
            let differs = files.iter().any(|&id| tree.node(id).status.is_different());
            if args.json {
                let entries: Vec<_> = files
                    .iter()
                    .map(|&id| tree.node(id))
                    .filter(|n| n.status.is_different() && n.status != Status::RenamedAway)
                    .map(|n| JsonEntry {
                        path: &n.path,
                        status: status_name(n.status),
                        renamed_from: n.rename_from.as_deref(),
                        similarity: n.rename_from.as_ref().map(|_| n.similarity),
                        added: n.lines.map(|l| l.added),
                        removed: n.lines.map(|l| l.removed),
                    })
                    .collect();
                serde_json::to_writer_pretty(
                    &mut out,
                    &serde_json::json!({
                        "panes": spec.sources.iter().map(|s| s.label()).collect::<Vec<_>>(),
                        "elapsed_ms": el.as_secs_f64() * 1e3,
                        "files": entries,
                    }),
                )?;
                writeln!(out)?;
            } else {
                let mut total_add = 0u64;
                let mut total_rem = 0u64;
                let mut changed = 0usize;
                for &id in &files {
                    let n = tree.node(id);
                    if !n.status.is_different() || n.status == Status::RenamedAway {
                        continue;
                    }
                    changed += 1;
                    let name = match &n.rename_from {
                        Some(from) => format!("{from} → {}", n.path),
                        None => n.path.clone(),
                    };
                    if args.stat {
                        let (a, r) = n.lines.map(|l| (l.added, l.removed)).unwrap_or((0, 0));
                        total_add += u64::from(a);
                        total_rem += u64::from(r);
                        writeln!(out, " {} {name}  +{a} −{r}", status_letter(n.status))?;
                    } else {
                        writeln!(out, "{} {name}", status_letter(n.status))?;
                    }
                }
                if args.stat {
                    let p = session.progress();
                    writeln!(
                        out,
                        " {changed} files changed, +{total_add} −{total_rem}  ({} entries, {:.1} ms)",
                        p.entries_seen,
                        el.as_secs_f64() * 1e3
                    )?;
                }
            }
            Ok(differs)
        }
    }
}

fn collect_files(tree: &CompareTree, id: NodeId, out: &mut Vec<NodeId>) {
    let n = tree.node(id);
    if n.is_dir() || id == CompareTree::ROOT {
        for &c in &n.children {
            collect_files(tree, c, out);
        }
    } else {
        out.push(id);
    }
}
