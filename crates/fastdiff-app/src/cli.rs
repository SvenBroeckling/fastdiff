//! Command line parsing and resolution of arguments into a `Request`.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use clap::Parser;
use fastdiff_git::{GitCompare, Repo, Side, parse_spec};

use crate::config::Origin;
use crate::input::{FileSpec, Request, TreeSpec, fs_source};

/// Fast diff and compare tool for files, directories and git revisions.
///
/// Examples:
///   fastdiff a.txt b.txt              compare two files
///   fastdiff dirA dirB [dirC]         compare directories (2 or 3 way)
///   fastdiff main..feature            compare two git revisions
///   fastdiff main...feature           compare feature against merge-base(main, feature)
///   fastdiff HEAD~3                   compare a revision with the working tree
///   fastdiff --cached                 compare HEAD with the index
///   fastdiff                          inside a repository: uncommitted changes
#[derive(Parser, Debug, Clone, Default)]
#[command(version, about, verbatim_doc_comment)]
pub struct Args {
    /// Files, directories or git revision specs.
    pub paths: Vec<String>,

    /// Compare HEAD with the index (staged changes).
    #[arg(long, alias = "staged")]
    pub cached: bool,

    /// Repository to use for revision specs (default: current directory).
    #[arg(short = 'C', long = "repo", value_name = "PATH")]
    pub repo: Option<PathBuf>,

    /// Label for a pane (repeatable, in pane order).
    #[arg(short = 'L', long = "label")]
    pub labels: Vec<String>,

    /// Headless: print a change summary with line counts and exit (exit 1 if different).
    #[arg(long)]
    pub stat: bool,

    /// Headless: print only which files differ, like `diff -rq`.
    #[arg(long, short = 'q')]
    pub brief: bool,

    /// Headless: print the comparison as JSON.
    #[arg(long)]
    pub json: bool,

    /// Directory compare: trust size + mtime instead of reading content.
    #[arg(long)]
    pub quick: bool,

    /// Ignore whitespace changes in file comparisons (-w: all, -b: amount).
    #[arg(short = 'w', long = "ignore-all-space")]
    pub ignore_all_space: bool,
    #[arg(short = 'b', long = "ignore-space-change")]
    pub ignore_space_change: bool,

    /// Accepted for compatibility with git difftool / meld (ignored).
    #[arg(short = 'n', long = "newtab", hide = true)]
    pub newtab: bool,
}

pub fn resolve(args: &Args) -> anyhow::Result<Request> {
    let cwd = std::env::current_dir().context("current directory")?;
    let repo_root = args.repo.clone().unwrap_or_else(|| cwd.clone());

    if args.cached {
        let repo = Repo::discover(&repo_root)?;
        return git_request(repo, GitCompare { left: Side::Rev("HEAD".into()), right: Side::Index });
    }

    match args.paths.len() {
        0 => match Repo::discover(&repo_root) {
            Ok(repo) if repo.workdir().is_some() => git_request(
                repo,
                GitCompare { left: Side::Rev("HEAD".into()), right: Side::Worktree },
            ),
            _ => Ok(Request::Start),
        },
        1 => {
            let arg = &args.paths[0];
            let p = Path::new(arg);
            if p.is_dir() {
                // A directory: uncommitted changes of the repository it is in.
                let repo = Repo::discover(p)
                    .with_context(|| format!("{arg} is not inside a git repository"))?;
                return git_request(
                    repo,
                    GitCompare { left: Side::Rev("HEAD".into()), right: Side::Worktree },
                );
            }
            let spec = parse_spec(arg).with_context(|| format!("not a revision spec: {arg}"))?;
            let repo = Repo::discover(&repo_root)?;
            git_request(repo, spec)
        }
        2 | 3 => {
            let all_exist = args.paths.iter().all(|a| exists_or_devnull(a));
            if all_exist {
                return path_request(args);
            }
            if args.paths.len() == 2 && !args.paths.iter().any(|a| Path::new(a).exists()) {
                // `fastdiff main feature` → like `git diff main feature`.
                let repo = Repo::discover(&repo_root)?;
                return git_request(
                    repo,
                    GitCompare {
                        left: Side::Rev(args.paths[0].clone()),
                        right: Side::Rev(args.paths[1].clone()),
                    },
                );
            }
            let missing: Vec<_> =
                args.paths.iter().filter(|a| !exists_or_devnull(a)).cloned().collect();
            bail!("no such file or directory: {}", missing.join(", "))
        }
        n => bail!("expected at most 3 paths, got {n}"),
    }
}

fn exists_or_devnull(a: &str) -> bool {
    a == "/dev/null" || a == "nul" || Path::new(a).exists()
}

fn path_request(args: &Args) -> anyhow::Result<Request> {
    let paths: Vec<PathBuf> = args.paths.iter().map(PathBuf::from).collect();
    let dirs = paths.iter().filter(|p| p.is_dir()).count();
    if dirs == paths.len() {
        let sources = paths.iter().map(|p| fs_source(p.clone())).collect();
        let title = paths
            .iter()
            .map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string()))
            .collect::<Vec<_>>()
            .join(" ↔ ");
        return Ok(Request::Trees(TreeSpec { sources, repo: None, title }));
    }
    // Files; a directory next to a file means "the file with the same name in that directory".
    let file_name = paths
        .iter()
        .find(|p| p.is_file())
        .and_then(|p| p.file_name().map(|n| n.to_owned()));
    let files = paths
        .iter()
        .map(|p| {
            if p.as_os_str() == "/dev/null" || p.as_os_str() == "nul" {
                FileSpec::Blank
            } else if p.is_dir() {
                match &file_name {
                    Some(n) => FileSpec::Path(p.join(n)),
                    None => FileSpec::Blank,
                }
            } else {
                FileSpec::Path(p.clone())
            }
        })
        .collect();
    Ok(Request::Files { files, labels: args.labels.clone() })
}

fn git_request(repo: Repo, cmp: GitCompare) -> anyhow::Result<Request> {
    let left = repo.source(&cmp.left)?;
    let right = repo.source(&cmp.right)?;
    let title = format!("{} ↔ {}", left.label(), right.label());
    Ok(Request::Trees(TreeSpec { sources: vec![left, right], repo: Some(repo), title }))
}

/// The comparison `args` asks for, with existing paths made absolute, so it can be stored
/// (bookmarks, recent list) and resolved again later from any working directory.
pub fn origin(args: &Args) -> Origin {
    let cwd = std::env::current_dir().unwrap_or_default();
    let abs = |p: &Path| -> PathBuf {
        let p = if p.is_absolute() { p.to_path_buf() } else { cwd.join(p) };
        std::path::absolute(&p).unwrap_or(p)
    };
    let paths = args
        .paths
        .iter()
        .map(|a| {
            let p = Path::new(a);
            if a != "/dev/null" && a != "nul" && p.exists() { abs(p).display().to_string() } else { a.clone() }
        })
        .collect::<Vec<_>>();
    let uses_repo = args.cached || paths.is_empty() || args.paths.iter().any(|a| !exists_or_devnull(a));
    let repo = match &args.repo {
        Some(r) => Some(abs(r)),
        None if uses_repo => Repo::discover(&cwd).ok().and_then(|r| r.workdir()).or(Some(cwd.clone())),
        None => None,
    };
    Origin { paths, repo, cached: args.cached }
}

/// Resolve a stored comparison.
pub fn resolve_origin(origin: &Origin) -> anyhow::Result<Request> {
    let args = Args {
        paths: origin.paths.clone(),
        repo: origin.repo.clone(),
        cached: origin.cached,
        ..Default::default()
    };
    resolve(&args)
}
