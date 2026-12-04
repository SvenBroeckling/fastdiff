//! The shared repository handle, revision resolution and history queries.

use std::ops::Deref;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, anyhow};
use fastdiff_tree::SharedSource;
use gix::bstr::ByteSlice;
use parking_lot::Mutex;

use crate::index::GitIndexSource;
use crate::spec::{Side, split_merge_base};
use crate::tree::GitTreeSource;
use crate::worktree::GitWorktreeSource;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RefKind {
    Head,
    Local,
    Remote,
    Tag,
}

#[derive(Clone, Debug)]
pub struct RefInfo {
    /// Short name ("main", "origin/main", "v1.0").
    pub name: String,
    pub kind: RefKind,
    pub short_id: String,
    pub summary: String,
    /// Commit time, seconds since epoch.
    pub time: i64,
}

#[derive(Clone, Debug)]
pub struct CommitInfo {
    pub id: String,
    pub short_id: String,
    pub summary: String,
    pub author: String,
    /// Author time, seconds since epoch (what `git log` shows).
    pub time: i64,
}

/// Upper bound of idle thread-local repositories kept for reuse.
const POOL_CAP: usize = 128;

struct Inner {
    shared: gix::ThreadSafeRepository,
    /// Idle `gix::Repository` instances. Creating one via `to_thread_local()` is cheap but
    /// not free (it sets up object/pack caches), so they are recycled.
    pool: Mutex<Vec<gix::Repository>>,
    /// Canonical worktree root, for `rel_path`.
    workdir_canonical: Option<PathBuf>,
}

/// A discovered repository. Cheap to clone and `Send + Sync`.
#[derive(Clone)]
pub struct Repo {
    inner: Arc<Inner>,
}

/// A pooled thread-local repository; returns itself to the pool on drop.
pub(crate) struct PooledRepo<'a> {
    repo: Option<gix::Repository>,
    inner: &'a Inner,
}

impl Deref for PooledRepo<'_> {
    type Target = gix::Repository;
    fn deref(&self) -> &gix::Repository {
        self.repo.as_ref().expect("present until drop")
    }
}

impl Drop for PooledRepo<'_> {
    fn drop(&mut self) {
        if let Some(repo) = self.repo.take() {
            let mut pool = self.inner.pool.lock();
            if pool.len() < POOL_CAP {
                pool.push(repo);
            }
        }
    }
}

impl Repo {
    /// Discover the repository containing `path` (walks up).
    pub fn discover(path: &Path) -> anyhow::Result<Self> {
        let shared = gix::ThreadSafeRepository::discover(path)
            .with_context(|| format!("no git repository at {}", path.display()))?;
        let workdir_canonical = shared
            .work_dir()
            .map(|w| w.canonicalize().unwrap_or_else(|_| w.to_path_buf()));
        Ok(Self {
            inner: Arc::new(Inner {
                shared,
                pool: Mutex::new(Vec::new()),
                workdir_canonical,
            }),
        })
    }

    /// A repository handle for the current call; recycled through a pool.
    pub(crate) fn local(&self) -> PooledRepo<'_> {
        let repo = self
            .inner
            .pool
            .lock()
            .pop()
            .unwrap_or_else(|| self.inner.shared.to_thread_local());
        PooledRepo {
            repo: Some(repo),
            inner: &self.inner,
        }
    }

    pub fn workdir(&self) -> Option<PathBuf> {
        self.inner.shared.work_dir().map(Path::to_path_buf)
    }

    /// `user.name` from the git configuration, if set.
    pub fn user_name(&self) -> Option<String> {
        let repo = self.local();
        let name = repo.config_snapshot().string("user.name")?.to_string();
        let name = name.trim();
        (!name.is_empty()).then(|| name.to_string())
    }

    pub fn git_dir(&self) -> PathBuf {
        self.inner.shared.git_dir().to_path_buf()
    }

    /// Name of the current branch, or short id if detached.
    pub fn head_name(&self) -> String {
        let repo = self.local();
        let Ok(head) = repo.head() else {
            return "HEAD".into();
        };
        if let Some(name) = head.referent_name() {
            return name.shorten().to_str_lossy().into_owned();
        }
        match head.id() {
            Some(id) => id.shorten_or_id().to_string(),
            None => "HEAD".into(),
        }
    }

    /// Resolve a side to a tree source. `Rev("a...b")` resolves to the merge-base of a and b.
    pub fn source(&self, side: &Side) -> anyhow::Result<SharedSource> {
        Ok(match side {
            Side::Rev(rev) => Arc::new(GitTreeSource::resolve(self, rev)?),
            Side::Index => Arc::new(GitIndexSource::new(self)?),
            Side::Worktree => Arc::new(GitWorktreeSource::new(self)?),
        })
    }

    pub fn commit_info(&self, rev: &str) -> anyhow::Result<CommitInfo> {
        let repo = self.local();
        let id = resolve_commit(&repo, rev)?;
        commit_info(&repo.find_commit(id)?)
    }

    /// Branches (local + remote), tags and HEAD, newest first.
    pub fn refs(&self) -> anyhow::Result<Vec<RefInfo>> {
        let repo = self.local();
        let mut out = Vec::new();

        if let Ok(commit) = repo.head_commit() {
            out.push(ref_info(&commit, "HEAD".into(), RefKind::Head)?);
        }
        let platform = repo.references()?;
        let groups = [
            (platform.local_branches()?, RefKind::Local),
            (platform.remote_branches()?, RefKind::Remote),
            (platform.tags()?, RefKind::Tag),
        ];
        for (iter, kind) in groups {
            for reference in iter {
                let Ok(mut reference) = reference else {
                    continue;
                };
                let name = reference.name().shorten().to_str_lossy().into_owned();
                // `origin/HEAD` is a symbolic alias of another remote branch.
                if kind == RefKind::Remote && name.ends_with("/HEAD") {
                    continue;
                }
                // Tags may point at trees or blobs; only commits are comparable refs here.
                let Ok(commit) = reference.peel_to_commit() else {
                    continue;
                };
                out.push(ref_info(&commit, name, kind.clone())?);
            }
        }
        out.sort_by(|a, b| b.time.cmp(&a.time).then_with(|| a.name.cmp(&b.name)));
        Ok(out)
    }

    /// First-parent history from `rev`, at most `limit` commits.
    pub fn log(&self, rev: &str, limit: usize) -> anyhow::Result<Vec<CommitInfo>> {
        let repo = self.local();
        let mut next = Some(resolve_commit(&repo, rev)?);
        let mut out = Vec::with_capacity(limit.min(1024));
        while let Some(id) = next.take() {
            if out.len() >= limit {
                break;
            }
            let commit = repo.find_commit(id)?;
            out.push(commit_info(&commit)?);
            next = commit.parent_ids().next().map(|p| p.detach());
        }
        Ok(out)
    }

    /// Path of `abs` relative to the worktree root ('/'-separated), if inside it.
    pub fn rel_path(&self, abs: &Path) -> Option<String> {
        let raw = self.inner.shared.work_dir()?;
        // Fast path: already below the worktree and free of `..`.
        if let Some(rel) = abs.strip_prefix(raw).ok().and_then(components_to_string) {
            return Some(rel);
        }
        let canon_root = self.inner.workdir_canonical.as_deref()?;
        // The path may not exist (deleted file): canonicalize the parent instead.
        let canon = abs.canonicalize().ok().or_else(|| {
            let parent = abs.parent()?.canonicalize().ok()?;
            Some(parent.join(abs.file_name()?))
        })?;
        components_to_string(canon.strip_prefix(canon_root).ok()?)
    }
}

fn components_to_string(rel: &Path) -> Option<String> {
    let mut out = String::new();
    for c in rel.components() {
        match c {
            Component::Normal(name) => {
                if !out.is_empty() {
                    out.push('/');
                }
                out.push_str(name.to_str()?);
            }
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(out)
}

/// Resolve `rev` (including `a...b` → merge-base) to a commit id.
pub(crate) fn resolve_commit(repo: &gix::Repository, rev: &str) -> anyhow::Result<gix::ObjectId> {
    if let Some((a, b)) = split_merge_base(rev) {
        return merge_base(repo, a, b);
    }
    let id = repo
        .rev_parse_single(rev)
        .with_context(|| format!("cannot resolve {rev:?}"))?;
    Ok(id
        .object()?
        .peel_to_commit()
        .with_context(|| format!("{rev:?} is not a commit"))?
        .id)
}

pub(crate) fn merge_base(
    repo: &gix::Repository,
    a: &str,
    b: &str,
) -> anyhow::Result<gix::ObjectId> {
    let a_id = resolve_commit(repo, a)?;
    let b_id = resolve_commit(repo, b)?;
    repo.merge_base(a_id, b_id)?
        .map(|id| id.detach())
        .ok_or_else(|| anyhow!("{a} and {b} have no common ancestor"))
}

/// Load the index (an empty one if there is no index file yet).
///
/// Unlike `Repository::open_index()` this does not verify the trailing checksum: hashing the
/// whole file with collision-detecting SHA-1 doubles the load time, and the index is only read
/// here. Git replaces the index atomically, so a torn read is not a concern.
pub(crate) fn load_index(repo: &gix::Repository) -> anyhow::Result<Arc<gix::index::File>> {
    let options = gix::index::decode::Options {
        thread_limit: None,
        min_extension_block_in_bytes_for_threading: 0,
        expected_checksum: None,
        alloc_limit_bytes: None,
    };
    let file =
        gix::index::File::at_or_default(repo.index_path(), repo.object_hash(), true, options)
            .with_context(|| format!("cannot read {}", repo.index_path().display()))?;
    Ok(Arc::new(file))
}

pub(crate) fn summary(commit: &gix::Commit<'_>) -> String {
    commit
        .message()
        .map(|m| m.summary().to_str_lossy().into_owned())
        .unwrap_or_default()
}

fn commit_info(commit: &gix::Commit<'_>) -> anyhow::Result<CommitInfo> {
    let author = commit.author()?;
    Ok(CommitInfo {
        id: commit.id.to_string(),
        short_id: commit.id().shorten_or_id().to_string(),
        summary: summary(commit),
        author: author.name.trim().to_str_lossy().into_owned(),
        time: author.time().map(|t| t.seconds).unwrap_or(0),
    })
}

fn ref_info(commit: &gix::Commit<'_>, name: String, kind: RefKind) -> anyhow::Result<RefInfo> {
    Ok(RefInfo {
        name,
        kind,
        short_id: commit.id().shorten_or_id().to_string(),
        summary: summary(commit),
        time: commit.time().map(|t| t.seconds).unwrap_or(0),
    })
}
