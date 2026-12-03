//! `GitWorktreeSource`: the working tree on disk, with content ids from the index stat cache.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use anyhow::Context;
use fastdiff_tree::{Entry, EntryKind, RelPath, TreeSource, join};
use gix::ObjectId;
use gix::bstr::{BStr, ByteSlice};
use gix::index::entry::{Flags, Mode, Stage, Stat, stat};
use gix::worktree::Stack;
use gix::worktree::stack::state::ignore::Source as IgnoreSource;
use parking_lot::Mutex;

use crate::repo::{Repo, load_index};
use crate::util::{check_rel_path, content_id, io_err};

/// The working tree.
///
/// * Directories are read with `std::fs::read_dir`; `.git` entries are skipped everywhere.
/// * Untracked entries that git ignores (`.gitignore`, `info/exclude`, `core.excludesFile`)
///   are hidden. Tracked files are always shown, even if they match an ignore pattern.
/// * A tracked file whose stat data (size, mtime, ctime, inode, ... as configured by
///   `core.checkStat`/`core.trustctime`) matches its index entry, and that is not racily clean,
///   gets the index entry's blob id: unchanged files are never read. Everything else has
///   `id: None`, so the comparer looks at the content.
/// * No working-tree filters are applied (no `autocrlf`/`eol`/`filter` conversion): `read`
///   returns the bytes on disk.
/// * Modes are reported git-style (100644/100755/120000/040000/160000) so they compare equal
///   to tree and index modes.
pub struct GitWorktreeSource {
    repo: Repo,
    root: PathBuf,
    index: Arc<gix::index::File>,
    stat_options: stat::Options,
    executable_bit: bool,
    /// Configured exclude stack; clones are handed out through `stacks`.
    template: Stack,
    /// Idle exclude stacks. Each remembers the directory it was last positioned at and the
    /// `.gitignore` files loaded on the way there.
    stacks: Mutex<Vec<Stack>>,
}

impl GitWorktreeSource {
    pub(crate) fn new(repo: &Repo) -> anyhow::Result<Self> {
        let local = repo.local();
        let root = local
            .workdir()
            .context("bare repository has no working tree")?
            .to_path_buf();
        let index = load_index(&local)?;
        let template = local
            .excludes(
                &index,
                None,
                IgnoreSource::WorktreeThenIdMappingIfNotSkipped,
            )?
            .detach();
        let stat_options = local.stat_options()?;
        let executable_bit = local.filesystem_options()?.executable_bit;
        drop(local);
        Ok(Self {
            repo: repo.clone(),
            root,
            index,
            stat_options,
            executable_bit,
            template,
            stacks: Mutex::new(Vec::new()),
        })
    }

    fn abs(&self, path: &str) -> io::Result<PathBuf> {
        check_rel_path(path)?;
        Ok(if path.is_empty() {
            self.root.clone()
        } else {
            self.root.join(path)
        })
    }

    fn index_entry(&self, path: &str) -> Option<&gix::index::Entry> {
        self.index
            .entry_by_path_and_stage(path.as_bytes().as_bstr(), Stage::Unconflicted)
    }

    /// The blob id of `entry` if the file on disk is unchanged according to the stat cache.
    fn stat_cache_id(
        &self,
        entry: &gix::index::Entry,
        kind: EntryKind,
        meta: &fs::Metadata,
    ) -> Option<ObjectId> {
        if entry.flags.contains(Flags::INTENT_TO_ADD) {
            return None;
        }
        let kind_matches = match kind {
            EntryKind::File => entry.mode == Mode::FILE || entry.mode == Mode::FILE_EXECUTABLE,
            EntryKind::Symlink => entry.mode == Mode::SYMLINK,
            _ => false,
        };
        if !kind_matches {
            return None;
        }
        let disk = stat_from_metadata(meta)?;
        let opts = self.stat_options;
        (entry.stat.matches(&disk, opts) && !entry.stat.is_racy(self.index.timestamp(), opts))
            .then_some(entry.id)
    }

    /// Turn one directory entry of `dir` (at `abs`) into an `Entry`; `None` if hidden.
    fn entry(
        &self,
        dir: &str,
        abs: &Path,
        dirent: &fs::DirEntry,
        repo: &gix::Repository,
        stack: &mut Stack,
    ) -> io::Result<Option<Entry>> {
        let name = dirent.file_name().to_string_lossy().into_owned();
        if name == ".git" {
            return Ok(None);
        }
        let meta = match dirent.metadata() {
            Ok(meta) => meta,
            // Deleted between read_dir and stat.
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let rel = join(dir, &name);
        let rel_b: &BStr = rel.as_bytes().as_bstr();
        let tracked = self.index_entry(&rel);
        let ft = meta.file_type();
        let is_dir = ft.is_dir();

        let is_tracked = tracked.is_some()
            || if is_dir {
                self.index.path_is_directory(rel_b)
            } else {
                // Conflicted files only have entries with stage > 0.
                self.index.entry_by_path(rel_b).is_some()
            };
        if !is_tracked {
            let mode = is_dir.then_some(Mode::DIR);
            if stack.at_entry(rel_b, mode, &repo.objects)?.is_excluded() {
                return Ok(None);
            }
        }

        let (kind, mode, id, link_target) = if is_dir {
            match tracked.filter(|e| e.mode.is_submodule()) {
                Some(entry) => (
                    EntryKind::Submodule,
                    Mode::COMMIT.bits(),
                    submodule_head(&abs.join(&name), entry.id),
                    None,
                ),
                None => (EntryKind::Dir, Mode::DIR.bits(), None, None),
            }
        } else if ft.is_symlink() {
            let target = link_target(&abs.join(&name))?.to_str_lossy().into_owned();
            let id = tracked.and_then(|e| self.stat_cache_id(e, EntryKind::Symlink, &meta));
            (EntryKind::Symlink, Mode::SYMLINK.bits(), id, Some(target))
        } else if ft.is_file() {
            let id = tracked.and_then(|e| self.stat_cache_id(e, EntryKind::File, &meta));
            (EntryKind::File, self.file_mode(&meta, tracked), id, None)
        } else {
            (EntryKind::Other, 0, None, None)
        };

        Ok(Some(Entry {
            name,
            kind,
            size: (!is_dir).then_some(meta.len()),
            mtime_ns: mtime_ns(&meta),
            id: id.map(|id| content_id(&id)),
            mode,
            link_target,
        }))
    }

    fn file_mode(&self, meta: &fs::Metadata, tracked: Option<&gix::index::Entry>) -> u32 {
        if !self.executable_bit
            && let Some(entry) =
                tracked.filter(|e| e.mode == Mode::FILE || e.mode == Mode::FILE_EXECUTABLE)
        {
            return entry.mode.bits();
        }
        if self.executable_bit && is_executable(meta) {
            Mode::FILE_EXECUTABLE.bits()
        } else {
            Mode::FILE.bits()
        }
    }
}

/// Stat data as git records it (`lstat`, times and sizes truncated to 32 bits).
#[cfg(unix)]
fn stat_from_metadata(meta: &fs::Metadata) -> Option<Stat> {
    use std::os::unix::fs::MetadataExt;
    let time = |secs: i64, nsecs: i64| {
        if secs < 0 {
            stat::Time::default()
        } else {
            stat::Time {
                secs: secs as u32,
                nsecs: nsecs as u32,
            }
        }
    };
    Some(Stat {
        mtime: time(meta.mtime(), meta.mtime_nsec()),
        ctime: time(meta.ctime(), meta.ctime_nsec()),
        dev: meta.dev() as u32,
        ino: meta.ino() as u32,
        uid: meta.uid(),
        gid: meta.gid(),
        size: meta.size() as u32,
    })
}

#[cfg(windows)]
fn stat_from_metadata(meta: &fs::Metadata) -> Option<Stat> {
    Stat::from_fs(&gix::index::fs::Metadata::from(meta.clone())).ok()
}

#[cfg(not(any(unix, windows)))]
fn stat_from_metadata(_meta: &fs::Metadata) -> Option<Stat> {
    None
}

#[cfg(unix)]
fn is_executable(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o100 != 0
}

#[cfg(not(unix))]
fn is_executable(_meta: &fs::Metadata) -> bool {
    false
}

fn mtime_ns(meta: &fs::Metadata) -> Option<i64> {
    let d = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(d.as_nanos()).ok()
}

/// HEAD of the submodule checked out at `path`; `fallback` (the index id) if it is not
/// initialized, which git also treats as unmodified.
fn submodule_head(path: &Path, fallback: ObjectId) -> Option<ObjectId> {
    if !path.join(".git").exists() {
        return Some(fallback);
    }
    let repo = gix::open(path).ok()?;
    Some(repo.head_id().ok()?.detach())
}

fn link_target(path: &Path) -> io::Result<Vec<u8>> {
    let target = fs::read_link(path)?;
    Ok(gix::path::into_bstr(target)
        .map_err(io_err)?
        .into_owned()
        .into())
}

impl TreeSource for GitWorktreeSource {
    fn label(&self) -> String {
        self.root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "working tree".into())
    }

    fn description(&self) -> String {
        self.root.display().to_string()
    }

    fn list(&self, dir: &RelPath) -> io::Result<Vec<Entry>> {
        let abs = self.abs(dir)?;
        let read_dir = fs::read_dir(&abs)?;
        let repo = self.repo.local();
        let mut stack = self
            .stacks
            .lock()
            .pop()
            .unwrap_or_else(|| self.template.clone());
        let mut out = Vec::new();
        let mut result = Ok(());
        for dirent in read_dir {
            match dirent.and_then(|d| self.entry(dir, &abs, &d, &repo, &mut stack)) {
                Ok(Some(entry)) => out.push(entry),
                Ok(None) => {}
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        self.stacks.lock().push(stack);
        result.map(|()| out)
    }

    fn read(&self, path: &RelPath) -> io::Result<Vec<u8>> {
        let abs = self.abs(path)?;
        if fs::symlink_metadata(&abs)?.file_type().is_symlink() {
            return link_target(&abs);
        }
        fs::read(&abs)
    }

    fn open(&self, path: &RelPath) -> io::Result<Box<dyn Read + Send>> {
        let abs = self.abs(path)?;
        if fs::symlink_metadata(&abs)?.file_type().is_symlink() {
            return Ok(Box::new(io::Cursor::new(link_target(&abs)?)));
        }
        Ok(Box::new(fs::File::open(&abs).map_err(|e| {
            io::Error::new(e.kind(), format!("{}: {e}", abs.display()))
        })?))
    }

    fn local_path(&self, path: &RelPath) -> Option<PathBuf> {
        self.abs(path).ok()
    }

    fn is_live(&self) -> bool {
        true
    }
}
