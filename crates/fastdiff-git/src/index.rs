//! `GitIndexSource`: the staging area as a tree.

use std::collections::HashMap;
use std::io;
use std::sync::Arc;

use fastdiff_tree::{Entry, EntryKind, RelPath, TreeSource, join};
use gix::ObjectId;
use gix::bstr::{BStr, ByteSlice};
use gix::index::entry::{Flags, Mode, Stage};

use crate::repo::{Repo, load_index};
use crate::tree::{TreeLister, read_blob};
use crate::util::{check_rel_path, content_id, not_found, split_parent};

/// The index, loaded once when the source is created and turned into an in-memory directory
/// tree.
///
/// * Conflicted paths (stage > 0) show "ours" (stage 2); if there is no stage 2 (deleted on
///   our side) "theirs" (stage 3); a path with only a base (stage 1) is left out.
/// * Intent-to-add entries (`git add -N`) are left out, as `git diff --cached` does.
/// * Directories get the tree id from the index's cache-tree (`TREE`) extension where it is
///   valid, `None` elsewhere.
/// * Sparse-index directory entries are served from their tree in the object database.
pub struct GitIndexSource {
    repo: Repo,
    index: Arc<gix::index::File>,
    dirs: HashMap<String, Vec<Entry>>,
    sparse: Option<TreeLister>,
    has_tree_ids: bool,
}

/// Directory listings under construction: path → slot in `lists`.
#[derive(Default)]
struct DirBuilder {
    slots: HashMap<String, usize>,
    lists: Vec<Vec<Entry>>,
}

impl DirBuilder {
    /// Slot of `dir`, creating it and its ancestors (as `Dir` entries) if needed.
    fn slot(&mut self, dir: &str) -> usize {
        if let Some(&slot) = self.slots.get(dir) {
            return slot;
        }
        if !dir.is_empty() {
            let (parent, name) = split_parent(dir);
            let parent_slot = self.slot(parent);
            self.lists[parent_slot].push(Entry {
                name: name.to_string(),
                kind: EntryKind::Dir,
                size: None,
                mtime_ns: None,
                id: None,
                mode: Mode::DIR.bits(),
                link_target: None,
            });
        }
        self.lists.push(Vec::new());
        self.slots.insert(dir.to_string(), self.lists.len() - 1);
        self.lists.len() - 1
    }

    /// Copy valid cache-tree ids onto the directory entries below `slot`.
    fn apply_cache_tree(&mut self, tree: &gix::index::extension::Tree, path: &str, slot: usize) {
        if tree.children.is_empty() {
            return;
        }
        let ids: HashMap<&[u8], ObjectId> = tree
            .children
            .iter()
            .filter(|c| c.num_entries.is_some())
            .map(|c| (c.name.as_slice(), c.id))
            .collect();
        for entry in self.lists[slot]
            .iter_mut()
            .filter(|e| e.kind == EntryKind::Dir)
        {
            if let Some(id) = ids.get(entry.name.as_bytes()) {
                entry.id = Some(content_id(id));
            }
        }
        for child in &tree.children {
            let child_path = join(path, &child.name.to_str_lossy());
            if let Some(&child_slot) = self.slots.get(&child_path) {
                self.apply_cache_tree(child, &child_path, child_slot);
            }
        }
    }

    fn finish(self) -> HashMap<String, Vec<Entry>> {
        let mut lists: Vec<Option<Vec<Entry>>> = self.lists.into_iter().map(Some).collect();
        self.slots
            .into_iter()
            .map(|(path, slot)| (path, lists[slot].take().unwrap_or_default()))
            .collect()
    }
}

impl GitIndexSource {
    pub(crate) fn new(repo: &Repo) -> anyhow::Result<Self> {
        let local = repo.local();
        let index = load_index(&local)?;
        let mut builder = DirBuilder::default();
        let root_slot = builder.slot("");
        let mut sparse_roots = Vec::new();
        let mut last_taken: Option<&BStr> = None;
        // Entries are sorted by path, so consecutive entries usually share their directory.
        let mut last_dir: Option<(&BStr, usize)> = None;

        for entry in index.entries() {
            let path = entry.path(&index);
            let take = match entry.stage() {
                Stage::Unconflicted | Stage::Ours => true,
                Stage::Theirs => last_taken != Some(path),
                Stage::Base => false,
            };
            if !take || entry.flags.contains(Flags::INTENT_TO_ADD) {
                continue;
            }
            last_taken = Some(path);
            // Sparse directory entries are stored as "dir/".
            let path = if entry.mode.is_sparse() {
                path.strip_suffix(b"/").unwrap_or(path).as_bstr()
            } else {
                path
            };

            let (parent, name) = match path.rfind_byte(b'/') {
                Some(pos) => (path[..pos].as_bstr(), path[pos + 1..].as_bstr()),
                None => (b"".as_bstr(), path),
            };
            let slot = match last_dir {
                Some((dir, slot)) if dir == parent => slot,
                _ => {
                    let slot = builder.slot(&parent.to_str_lossy());
                    last_dir = Some((parent, slot));
                    slot
                }
            };
            let kind = if entry.mode.is_sparse() {
                sparse_roots.push((path.to_str_lossy().into_owned(), entry.id));
                EntryKind::Dir
            } else if entry.mode.is_submodule() {
                EntryKind::Submodule
            } else if entry.mode == Mode::SYMLINK {
                EntryKind::Symlink
            } else {
                EntryKind::File
            };
            let link_target = if kind == EntryKind::Symlink {
                Some(read_blob(&local, entry.id)?.to_str_lossy().into_owned())
            } else {
                None
            };
            builder.lists[slot].push(Entry {
                name: name.to_str_lossy().into_owned(),
                kind,
                size: None,
                mtime_ns: None,
                id: Some(content_id(&entry.id)),
                mode: entry.mode.bits(),
                link_target,
            });
        }

        let has_tree_ids = if let Some(tree) = index.tree() {
            builder.apply_cache_tree(tree, "", root_slot);
            true
        } else {
            false
        };
        let dirs = builder.finish();
        let sparse =
            (!sparse_roots.is_empty()).then(|| TreeLister::new(repo.clone(), sparse_roots));
        drop(local);
        Ok(Self {
            repo: repo.clone(),
            index,
            dirs,
            sparse,
            has_tree_ids,
        })
    }

    /// The index entry shown for `path` (see the type docs for conflict handling).
    fn entry_id(&self, path: &str) -> Option<(ObjectId, Mode)> {
        let path: &BStr = path.as_bytes().as_bstr();
        [Stage::Unconflicted, Stage::Ours, Stage::Theirs]
            .into_iter()
            .find_map(|stage| {
                self.index
                    .entry_by_path_and_stage(path, stage)
                    .filter(|e| !e.flags.contains(Flags::INTENT_TO_ADD))
                    .map(|e| (e.id, e.mode))
            })
    }
}

impl TreeSource for GitIndexSource {
    fn label(&self) -> String {
        "index".into()
    }
    fn description(&self) -> String {
        format!("staging area ({} entries)", self.index.entries().len())
    }
    fn list(&self, dir: &RelPath) -> io::Result<Vec<Entry>> {
        check_rel_path(dir)?;
        if let Some(list) = self.dirs.get(dir) {
            return Ok(list.clone());
        }
        match &self.sparse {
            Some(lister) if lister.covers(dir) => lister.list(dir),
            _ => Err(not_found(dir)),
        }
    }
    fn read(&self, path: &RelPath) -> io::Result<Vec<u8>> {
        check_rel_path(path)?;
        match self.entry_id(path) {
            Some((_, mode)) if mode.is_submodule() => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("{path} is a submodule"),
            )),
            Some((id, _)) => read_blob(&self.repo.local(), id),
            None => match &self.sparse {
                Some(lister) if lister.covers(split_parent(path).0) => lister.read(path),
                _ => Err(not_found(path)),
            },
        }
    }
    fn has_tree_ids(&self) -> bool {
        self.has_tree_ids
    }
}
