//! `GitTreeSource`: a commit's (or any tree-ish's) tree, read straight from the object database.

use std::collections::HashMap;
use std::io;

use anyhow::{Context, bail};
use fastdiff_tree::{Entry, EntryKind, RelPath, TreeSource, join};
use gix::ObjectId;
use gix::bstr::ByteSlice;
use gix::objs::tree::EntryKind as GitKind;
use parking_lot::RwLock;

use crate::repo::{Repo, merge_base, summary};
use crate::spec::split_merge_base;
use crate::util::{check_rel_path, content_id, io_err, name_string, not_found, split_parent};

/// Lists directories of git trees by path.
///
/// Every listed directory records the tree ids of its subdirectories in a shared map, so the
/// usual top-down walk costs one map lookup plus one tree decode per directory. Paths that were
/// never listed are resolved by walking up to the nearest known ancestor.
pub(crate) struct TreeLister {
    repo: Repo,
    dirs: RwLock<HashMap<String, ObjectId>>,
}

impl TreeLister {
    /// `seeds` are known directory → tree id mappings (the root tree, sparse index dirs, ...).
    pub(crate) fn new(repo: Repo, seeds: impl IntoIterator<Item = (String, ObjectId)>) -> Self {
        Self {
            repo,
            dirs: RwLock::new(seeds.into_iter().collect()),
        }
    }

    /// True if `dir` is known to be (inside) a tree this lister can serve.
    pub(crate) fn covers(&self, dir: &str) -> bool {
        let dirs = self.dirs.read();
        let mut cur = dir;
        loop {
            if dirs.contains_key(cur) {
                return true;
            }
            if cur.is_empty() {
                return false;
            }
            cur = split_parent(cur).0;
        }
    }

    fn dir_id(&self, repo: &gix::Repository, dir: &str) -> io::Result<ObjectId> {
        if let Some(id) = self.dirs.read().get(dir) {
            return Ok(*id);
        }
        if dir.is_empty() {
            return Err(not_found("root tree not available"));
        }
        let (parent, name) = split_parent(dir);
        let parent_id = self.dir_id(repo, parent)?;
        let (kind, id) = find_entry(repo, parent_id, name)?.ok_or_else(|| not_found(dir))?;
        if kind != GitKind::Tree {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                dir.to_string(),
            ));
        }
        self.dirs.write().insert(dir.to_string(), id);
        Ok(id)
    }

    pub(crate) fn list(&self, dir: &str) -> io::Result<Vec<Entry>> {
        check_rel_path(dir)?;
        let repo = self.repo.local();
        let tree_id = self.dir_id(&repo, dir)?;
        let tree = repo.find_tree(tree_id).map_err(io_err)?;
        let mut out = Vec::new();
        let mut subdirs = Vec::new();
        for entry in tree.iter() {
            let entry = entry.map_err(io_err)?;
            let name = name_string(entry.filename());
            let id = entry.oid().to_owned();
            let git_kind = entry.mode().kind();
            let kind = match git_kind {
                GitKind::Tree => EntryKind::Dir,
                GitKind::Blob | GitKind::BlobExecutable => EntryKind::File,
                GitKind::Link => EntryKind::Symlink,
                GitKind::Commit => EntryKind::Submodule,
            };
            let link_target = if kind == EntryKind::Symlink {
                let blob = repo.find_blob(id).map_err(io_err)?;
                Some(blob.data.to_str_lossy().into_owned())
            } else {
                None
            };
            if kind == EntryKind::Dir {
                subdirs.push((join(dir, &name), id));
            }
            out.push(Entry {
                name,
                kind,
                size: None,
                mtime_ns: None,
                id: Some(content_id(&id)),
                mode: u32::from(entry.mode().value()),
                link_target,
            });
        }
        if !subdirs.is_empty() {
            let mut dirs = self.dirs.write();
            for (path, id) in subdirs {
                dirs.entry(path).or_insert(id);
            }
        }
        Ok(out)
    }

    /// Content of the blob at `path` (file or symlink target).
    pub(crate) fn read(&self, path: &str) -> io::Result<Vec<u8>> {
        check_rel_path(path)?;
        if path.is_empty() {
            return Err(io::Error::new(io::ErrorKind::IsADirectory, "root"));
        }
        let repo = self.repo.local();
        let (parent, name) = split_parent(path);
        let parent_id = self.dir_id(&repo, parent)?;
        match find_entry(&repo, parent_id, name)? {
            Some((GitKind::Blob | GitKind::BlobExecutable | GitKind::Link, id)) => {
                read_blob(&repo, id)
            }
            Some((GitKind::Tree, _)) => Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                path.to_string(),
            )),
            Some((GitKind::Commit, _)) => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("{path} is a submodule"),
            )),
            None => Err(not_found(path)),
        }
    }
}

/// Look up `name` in tree `tree_id`.
fn find_entry(
    repo: &gix::Repository,
    tree_id: ObjectId,
    name: &str,
) -> io::Result<Option<(GitKind, ObjectId)>> {
    let tree = repo.find_tree(tree_id).map_err(io_err)?;
    for entry in tree.iter() {
        let entry = entry.map_err(io_err)?;
        if entry.filename() == name.as_bytes() {
            return Ok(Some((entry.mode().kind(), entry.oid().to_owned())));
        }
    }
    Ok(None)
}

pub(crate) fn read_blob(repo: &gix::Repository, id: ObjectId) -> io::Result<Vec<u8>> {
    let mut blob = repo.find_blob(id).map_err(io_err)?;
    Ok(std::mem::take(&mut blob.data))
}

/// A commit, tag or tree from the object database.
pub struct GitTreeSource {
    lister: TreeLister,
    label: String,
    description: String,
}

impl GitTreeSource {
    /// Resolve `rev` (any tree-ish, or `a...b` for the merge-base of a and b).
    pub(crate) fn resolve(repo: &Repo, rev: &str) -> anyhow::Result<Self> {
        let local = repo.local();
        let (tree_id, label, description) = if let Some((a, b)) = split_merge_base(rev) {
            let id = merge_base(&local, a, b)?;
            let commit = local.find_commit(id)?;
            let desc = format!("{} {}", commit.id().shorten_or_id(), summary(&commit));
            (
                commit.tree_id()?.detach(),
                format!("merge-base({a}, {b})"),
                desc,
            )
        } else {
            let id = local
                .rev_parse_single(rev)
                .with_context(|| format!("cannot resolve {rev:?}"))?;
            let object = id.object()?.peel_tags_to_end()?;
            match object.kind {
                gix::object::Kind::Commit => {
                    let commit = object.into_commit();
                    let desc = format!("{} {}", commit.id().shorten_or_id(), summary(&commit));
                    (commit.tree_id()?.detach(), rev.to_string(), desc)
                }
                gix::object::Kind::Tree => {
                    let desc = format!("tree {}", object.id().shorten_or_id());
                    (object.id, rev.to_string(), desc)
                }
                kind => bail!("{rev:?} is a {kind}, not a commit or tree"),
            }
        };
        Ok(Self {
            lister: TreeLister::new(repo.clone(), [(String::new(), tree_id)]),
            label,
            description,
        })
    }
}

impl TreeSource for GitTreeSource {
    fn label(&self) -> String {
        self.label.clone()
    }
    fn description(&self) -> String {
        self.description.clone()
    }
    fn list(&self, dir: &RelPath) -> io::Result<Vec<Entry>> {
        self.lister.list(dir)
    }
    fn read(&self, path: &RelPath) -> io::Result<Vec<u8>> {
        self.lister.read(path)
    }
    fn has_tree_ids(&self) -> bool {
        true
    }
}
