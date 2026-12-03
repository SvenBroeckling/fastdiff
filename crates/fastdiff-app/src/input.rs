//! What the user asked to compare, independent of the UI.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use fastdiff_git::Repo;
use fastdiff_tree::{FsSource, SharedSource};

/// One side of a file comparison.
#[derive(Clone)]
pub enum FileSpec {
    Path(PathBuf),
    /// A file inside a tree source (git blob, worktree file, directory compare entry).
    Source { src: SharedSource, path: String },
    /// Empty pane (file does not exist on this side).
    Blank,
}

impl FileSpec {
    pub fn label(&self) -> String {
        match self {
            FileSpec::Path(p) => p.display().to_string(),
            FileSpec::Source { src, path } => format!("{}:{}", src.label(), path),
            FileSpec::Blank => "(none)".into(),
        }
    }

    pub fn load(&self) -> io::Result<Vec<u8>> {
        match self {
            FileSpec::Path(p) => std::fs::read(p),
            FileSpec::Source { src, path } => src.read(path),
            FileSpec::Blank => Ok(Vec::new()),
        }
    }

    pub fn local_path(&self) -> Option<PathBuf> {
        match self {
            FileSpec::Path(p) => Some(p.clone()),
            FileSpec::Source { src, path } => src.local_path(path),
            FileSpec::Blank => None,
        }
    }
}

/// A comparison of trees: directories, git revisions, index or worktree.
#[derive(Clone)]
pub struct TreeSpec {
    pub sources: Vec<SharedSource>,
    pub repo: Option<Repo>,
    /// Restrict to this sub-path (e.g. when the user passed a directory inside a repo).
    pub title: String,
}

#[derive(Clone)]
pub enum Request {
    /// Nothing given: start page.
    Start,
    Files { files: Vec<FileSpec>, labels: Vec<String> },
    Trees(TreeSpec),
}

pub fn fs_source(path: PathBuf) -> SharedSource {
    Arc::new(FsSource::new(path))
}
