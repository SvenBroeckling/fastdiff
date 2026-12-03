//! Git backend on gitoxide: resolve revisions and expose commits, the index and the worktree
//! as `TreeSource`s for the tree comparer.
//!
//! * [`GitTreeSource`]: any tree-ish (`main`, `HEAD~3`, `v1.0`, `main:src`) or `a...b` (the
//!   merge-base). Every entry carries its object id, directories their tree id.
//! * [`GitIndexSource`]: the staging area, built in memory once.
//! * [`GitWorktreeSource`]: the files on disk; tracked files whose stat data matches the index
//!   get the index blob id, so unchanged files are never read.
//!
//! Sources are `Send + Sync` and meant to be listed from many threads at once. Each call
//! borrows a `gix::Repository` from a small per-`Repo` pool (created with
//! `ThreadSafeRepository::to_thread_local()` on demand), so pack caches are reused across
//! calls without thread-local bookkeeping.
//!
//! Known limitations:
//! * No working-tree filters: with `core.autocrlf`, `eol` or `filter` attributes the bytes on
//!   disk may differ from the blob although git considers the file unchanged. Such files
//!   usually still match the stat cache (and then get the right id); if not, the comparer sees
//!   the raw bytes.
//! * Non-UTF-8 file names are converted lossily; such entries are listed but cannot be read.
//! * Submodules are shown as `Submodule` entries (id = recorded commit, or the checked-out
//!   HEAD in the worktree) and never descended into. Untracked nested repositories in the
//!   worktree are listed like plain directories.
//! * fsmonitor and the untracked cache are not used; every worktree directory is read.

mod index;
mod repo;
mod spec;
mod tree;
mod util;
mod worktree;

pub use index::GitIndexSource;
pub use repo::{CommitInfo, RefInfo, RefKind, Repo};
pub use spec::{GitCompare, Side, parse_spec};
pub use tree::GitTreeSource;
pub use worktree::GitWorktreeSource;

#[allow(dead_code)]
fn assert_send_sync() {
    fn check<T: Send + Sync>() {}
    check::<Repo>();
    check::<GitTreeSource>();
    check::<GitIndexSource>();
    check::<GitWorktreeSource>();
}
