//! Tree sources (filesystem dirs, git trees, git index, git worktrees) and the parallel
//! N-way tree comparer.

pub mod compare;
pub mod filter;
pub mod fs;
pub mod source;

pub use compare::{
    CompareLevel, CompareOptions, CompareSession, CompareTree, DirStats, Node, NodeId, Progress,
    Status,
};
pub use filter::NameFilter;
pub use fs::FsSource;
pub use source::{ContentId, Entry, EntryKind, RelPath, SharedSource, TreeSource, join};
