//! Command line parsing and resolution of arguments into a `Request`.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use clap::Parser;
use fastdiff_git::{GitCompare, Repo, Side, parse_spec};

use crate::config::Origin;
use crate::input::{FileSpec, Request, TreeSpec, fs_source};

const LONG_HELP: &str = "\
Git:
  As difftool, in ~/.gitconfig:
    [diff]
        tool = fastdiff
    [difftool \"fastdiff\"]
        cmd = fastdiff \"$LOCAL\" \"$REMOTE\"
  `fastdiff a..b` shows the same as `git difftool -d a..b`, without temporary folders.

Headless output (scripts, CI, agents):
  fastdiff --brief dirA dirB        list differing files, like diff -rq
  fastdiff --stat main..feature     changed files with +/- line counts
  fastdiff --json main..feature     the same as JSON
  fastdiff --quick dirA dirB        trust size + mtime instead of reading content

Review (see Review mode in the window):
  fastdiff --review-status main..feature
      one line: 61 % read, 22 % confirmed, 3 flagged, 140 lines not read
  fastdiff --review-report main..feature [-o review.md]
      the review report as Markdown: summary, coverage per reader, chapters, flags and notes,
      findings, what was not read; --excerpts adds the code, --open-only leaves out what is
      done, --no-agent-notes the agents' notes. Works without a window and without review
      mode (then without coverage).

AI agents (MCP):
  fastdiff has an MCP server: agents make diffs, open comparisons in the window, limit the file
  list to what they talk about, and annotate lines to explain changes.
  stdio, for Claude Code and most agents (when fastdiff is not running, it starts without a
  window, fastdiff --serve; a window opens when an agent shows something, one per project):
    claude mcp add fastdiff -- fastdiff --mcp
  For other clients the same as JSON:
    {\"mcpServers\": {\"fastdiff\": {\"command\": \"fastdiff\", \"args\": [\"--mcp\"]}}}
  HTTP, after turning it on in Settings > MCP Server (no login: anyone who reaches the address
  can use it, so keep it on 127.0.0.1):
    claude mcp add --transport http fastdiff http://127.0.0.1:7457/mcp
  Tools: diff, show_diff, show_file, get_view, goto, show_tour, add_annotations, list_annotations,
  update_annotation, delete_annotations, get_review, get_review_report, set_review_guide.
  Prompts: review, explain, tour, guide, catch_up.
  Agents can make tours: notes in order, shown one at a time in a card with Back and Next.

In the window:
  F1 lists all keys (type to filter), Ctrl+Shift+P runs any command, Ctrl+P goes to a file.
  Annotations: Ctrl+Shift+A lists them, Ctrl+Shift+M annotates the cursor line.

Files:
  Settings, bookmarks, recent list   ~/.config/fastdiff/ (Windows: %APPDATA%\\fastdiff\\)
  Annotations (SQLite)               ~/.local/share/fastdiff/annotations.db
                                     (Windows: %APPDATA%\\fastdiff\\annotations.db)

Environment:
  FASTDIFF_CONFIG_DIR     use another settings folder
  FASTDIFF_DATA_DIR       use another folder for the annotation database
  FASTDIFF_MCP_ENDPOINT   socket path for --mcp (to keep several fastdiffs apart)
  RUST_LOG                log level, e.g. RUST_LOG=fastdiff=debug

Exit status:
  Headless modes: 0 equal, 1 different, 2 error. --review-status and --review-report: 0, or 2 on
  error. Window, --mcp and --serve: 0, or 1 on error.";

/// Fast diff and compare tool for files, directories and git revisions.
///
/// Without options fastdiff opens a window. With --stat, --brief or --json it prints the
/// comparison and exits, with --review-status or --review-report the state of its review; with
/// --mcp it connects an AI agent to fastdiff.
///
/// Examples:
///   fastdiff a.txt b.txt              compare two files
///   fastdiff a.txt base.txt b.txt     3-way compare (middle = base)
///   fastdiff dirA dirB [dirC]         compare directories (2 or 3 way)
///   fastdiff main..feature            compare two git revisions
///   fastdiff main feature             the same
///   fastdiff main...feature           compare feature against merge-base(main, feature)
///   fastdiff HEAD~3                   compare a revision with the working tree
///   fastdiff --cached                 compare HEAD with the index (staged changes)
///   fastdiff                          inside a repository: uncommitted changes
///   fastdiff -C path/to/repo v1..v2   use another repository
#[derive(Parser, Debug, Clone, Default)]
#[command(version, about, verbatim_doc_comment, after_help = "Use --help for git setup, agents (MCP), files and exit status.", after_long_help = LONG_HELP)]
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

    /// MCP server on stdio for AI agents: connects to the running fastdiff window and starts
    /// one when there is none. Add it to an agent with: claude mcp add fastdiff -- fastdiff --mcp
    #[arg(long)]
    pub mcp: bool,

    /// Run without a window as the server for agents (--mcp starts it when no fastdiff runs).
    /// Windows open when an agent shows something. It ends a minute after its last window and
    /// its last agent are gone.
    #[arg(long, conflicts_with = "mcp")]
    pub serve: bool,

    /// Headless: print a change summary with line counts and exit (exit 1 if different).
    #[arg(long)]
    pub stat: bool,

    /// Headless: print only which files differ, like `diff -rq`.
    #[arg(long, short = 'q')]
    pub brief: bool,

    /// Headless: print the comparison as JSON.
    #[arg(long)]
    pub json: bool,

    /// Headless: print how much of the comparison you have reviewed, in one line, and exit.
    #[arg(long)]
    pub review_status: bool,

    /// Headless: write the review report (Markdown) of the comparison and exit.
    #[arg(long)]
    pub review_report: bool,

    /// Where --review-report writes (default: standard output).
    #[arg(short = 'o', long = "output", value_name = "FILE")]
    pub output: Option<PathBuf>,

    /// --review-report: with the code under flags and notes.
    #[arg(long)]
    pub excerpts: bool,

    /// --review-report: only what is still open.
    #[arg(long)]
    pub open_only: bool,

    /// --review-report: without the agents' notes.
    #[arg(long)]
    pub no_agent_notes: bool,

    /// Directory compare: trust size + mtime instead of reading content.
    #[arg(long)]
    pub quick: bool,

    /// Ignore all whitespace when comparing lines.
    #[arg(short = 'w', long = "ignore-all-space")]
    pub ignore_all_space: bool,
    /// Ignore changes in the amount of whitespace.
    #[arg(short = 'b', long = "ignore-space-change")]
    pub ignore_space_change: bool,

    /// Accepted for compatibility with git difftool / meld (ignored).
    #[arg(short = 'n', long = "newtab", hide = true)]
    pub newtab: bool,
}

pub fn resolve(args: &Args) -> anyhow::Result<Request> {
    let cwd = std::env::current_dir().context("current directory")?;
    resolve_in(args, &cwd)
}

/// Like `resolve`, with relative paths and the repository taken from `cwd` (MCP requests).
pub fn resolve_in(args: &Args, cwd: &Path) -> anyhow::Result<Request> {
    let mut abs_args;
    let args = if args.paths.iter().any(|a| Path::new(a).is_relative() && cwd.join(a).exists())
        || args.repo.as_ref().is_some_and(|r| r.is_relative())
    {
        abs_args = args.clone();
        for a in &mut abs_args.paths {
            if Path::new(a.as_str()).is_relative() && cwd.join(a.as_str()).exists() {
                *a = cwd.join(a.as_str()).display().to_string();
            }
        }
        abs_args.repo = args.repo.as_ref().map(|r| cwd.join(r));
        &abs_args
    } else {
        args
    };
    let cwd = cwd.to_path_buf();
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
    origin_in(args, &std::env::current_dir().unwrap_or_default())
}

/// Like `origin`, with relative paths taken from `cwd`.
pub fn origin_in(args: &Args, cwd: &Path) -> Origin {
    let cwd = cwd.to_path_buf();
    let abs = |p: &Path| -> PathBuf {
        let p = if p.is_absolute() { p.to_path_buf() } else { cwd.join(p) };
        std::path::absolute(&p).unwrap_or(p)
    };
    let paths = args
        .paths
        .iter()
        .map(|a| {
            let p = cwd.join(a);
            if a != "/dev/null" && a != "nul" && p.exists() { abs(&p).display().to_string() } else { a.clone() }
        })
        .collect::<Vec<_>>();
    let uses_repo = args.cached
        || paths.is_empty()
        || args.paths.iter().any(|a| !(a == "/dev/null" || a == "nul" || cwd.join(a).exists()));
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
