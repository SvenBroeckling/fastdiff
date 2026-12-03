use std::io::{self, Read};
use std::path::PathBuf;
use std::sync::Arc;

/// Relative path inside a tree, '/'-separated, no leading slash. Root is "".
pub type RelPath = str;

/// Git object id (SHA-1 or SHA-256, stored as raw bytes). Equal ids => equal content.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ContentId {
    pub bytes: [u8; 32],
    pub len: u8,
}

impl ContentId {
    pub fn from_slice(s: &[u8]) -> Self {
        let mut bytes = [0u8; 32];
        let len = s.len().min(32);
        bytes[..len].copy_from_slice(&s[..len]);
        Self { bytes, len: len as u8 }
    }
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len as usize]
    }
    pub fn to_hex(&self) -> String {
        self.as_slice().iter().map(|b| format!("{b:02x}")).collect()
    }
}

impl std::fmt::Debug for ContentId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", &self.to_hex()[..12.min(self.len as usize * 2)])
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
    /// Git submodule (commit entry).
    Submodule,
    Other,
}

#[derive(Clone, Debug)]
pub struct Entry {
    /// File name (single path component).
    pub name: String,
    pub kind: EntryKind,
    /// Size in bytes if cheaply known (fs: always; git trees: None).
    pub size: Option<u64>,
    /// Modification time in nanoseconds since the Unix epoch, if known.
    pub mtime_ns: Option<i64>,
    /// Content id if cheaply known (git trees/index: always; git worktree: when the stat
    /// cache matches the index; fs: never). For directories this is the tree id.
    pub id: Option<ContentId>,
    /// Unix mode bits / git mode, if known (0 if unknown).
    pub mode: u32,
    /// Symlink target, if `kind == Symlink`.
    pub link_target: Option<String>,
}

/// A browsable tree. Implementations must be cheap to call from many threads at once.
pub trait TreeSource: Send + Sync {
    /// Short label shown in the UI, e.g. "main", "HEAD~3", "index", "/home/x/proj".
    fn label(&self) -> String;
    /// Longer description (full path, commit id + subject, ...).
    fn description(&self) -> String {
        self.label()
    }
    /// List the children of directory `dir`, in any order. `dir` is "" for the root.
    fn list(&self, dir: &RelPath) -> io::Result<Vec<Entry>>;
    /// Read the full content of file `path`.
    fn read(&self, path: &RelPath) -> io::Result<Vec<u8>>;
    /// Streaming reader (default: reads fully). Filesystem sources override this.
    fn open(&self, path: &RelPath) -> io::Result<Box<dyn Read + Send>> {
        Ok(Box::new(io::Cursor::new(self.read(path)?)))
    }
    /// Path on disk, if this entry is a real file (enables "open externally", watching).
    fn local_path(&self, path: &RelPath) -> Option<PathBuf> {
        let _ = path;
        None
    }
    /// True if directories carry ids such that equal ids imply identical subtrees.
    fn has_tree_ids(&self) -> bool {
        false
    }
    /// True if the source can change underneath us (filesystem, worktree).
    fn is_live(&self) -> bool {
        false
    }
}

pub type SharedSource = Arc<dyn TreeSource>;

/// Join a directory and a name into a RelPath string.
pub fn join(dir: &RelPath, name: &str) -> String {
    if dir.is_empty() { name.to_string() } else { format!("{dir}/{name}") }
}
