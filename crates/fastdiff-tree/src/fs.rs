//! Filesystem directory source.
//!
//! Listing uses `std::fs::read_dir` with `DirEntry::file_type()` (free via `d_type` on Linux,
//! from the find data on Windows) and `DirEntry::metadata()` (one `statx` relative to the
//! directory fd on Linux, no extra syscall on Windows). Paths are never stat'ed one by one
//! with `fs::metadata(path)`. Symlinks are reported as such and not followed.

use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{Entry, EntryKind, RelPath, TreeSource};

pub struct FsSource {
    pub root: PathBuf,
}

impl FsSource {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Absolute (or root-relative) path of `rel` on disk.
    fn path_of(&self, rel: &RelPath) -> PathBuf {
        if rel.is_empty() {
            self.root.clone()
        } else if cfg!(windows) {
            self.root.join(rel.replace('/', "\\"))
        } else {
            self.root.join(rel)
        }
    }
}

impl TreeSource for FsSource {
    fn label(&self) -> String {
        shorten_home(&self.root)
    }

    fn description(&self) -> String {
        self.root.display().to_string()
    }

    fn list(&self, dir: &RelPath) -> io::Result<Vec<Entry>> {
        let dir_path = self.path_of(dir);
        let rd = fs::read_dir(&dir_path)?;
        let mut out = Vec::new();
        for de in rd {
            let de = de?;
            let name = de.file_name().to_string_lossy().into_owned();
            let ft = match de.file_type() {
                Ok(ft) => ft,
                // Vanished between readdir and the lookup.
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            let kind = if ft.is_symlink() {
                EntryKind::Symlink
            } else if ft.is_dir() {
                EntryKind::Dir
            } else if ft.is_file() {
                EntryKind::File
            } else {
                EntryKind::Other
            };
            let mut entry = Entry {
                name,
                kind,
                size: None,
                mtime_ns: None,
                id: None,
                mode: 0,
                link_target: None,
            };
            match de.metadata() {
                Ok(md) => {
                    if kind != EntryKind::Dir {
                        entry.size = Some(md.len());
                    }
                    entry.mtime_ns = md.modified().ok().map(system_time_ns);
                    entry.mode = mode_bits(&md);
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                // Keep the entry; size/mtime stay unknown and opening it reports the error.
                Err(_) => {}
            }
            if kind == EntryKind::Symlink {
                entry.link_target =
                    fs::read_link(de.path()).ok().map(|t| t.to_string_lossy().into_owned());
            }
            out.push(entry);
        }
        Ok(out)
    }

    fn read(&self, path: &RelPath) -> io::Result<Vec<u8>> {
        fs::read(self.path_of(path))
    }

    fn open(&self, path: &RelPath) -> io::Result<Box<dyn Read + Send>> {
        Ok(Box::new(BufReader::new(File::open(self.path_of(path))?)))
    }

    fn local_path(&self, path: &RelPath) -> Option<PathBuf> {
        Some(self.path_of(path))
    }

    fn is_live(&self) -> bool {
        true
    }
}

/// Nanoseconds since the Unix epoch (negative before it), saturating.
fn system_time_ns(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_nanos()).unwrap_or(i64::MAX),
        Err(e) => i64::try_from(e.duration().as_nanos()).map_or(i64::MIN, |n| -n),
    }
}

#[cfg(unix)]
fn mode_bits(md: &fs::Metadata) -> u32 {
    use std::os::unix::fs::MetadataExt;
    md.mode()
}

#[cfg(not(unix))]
fn mode_bits(md: &fs::Metadata) -> u32 {
    if md.permissions().readonly() { 0o444 } else { 0o644 }
}

/// Display `path`, with the home directory replaced by `~`.
fn shorten_home(path: &Path) -> String {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
    if let Some(home) = home.filter(|h| !h.is_empty())
        && let Ok(rest) = path.strip_prefix(Path::new(&home))
    {
        return if rest.as_os_str().is_empty() {
            "~".to_string()
        } else {
            format!("~{}{}", std::path::MAIN_SEPARATOR, rest.display())
        };
    }
    path.display().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_and_read() {
        let td = tempfile::tempdir().unwrap();
        fs::create_dir(td.path().join("sub")).unwrap();
        fs::write(td.path().join("sub/a.txt"), b"hello").unwrap();
        fs::write(td.path().join("b"), b"xy").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("b", td.path().join("link")).unwrap();

        let src = FsSource::new(td.path());
        let mut root = src.list("").unwrap();
        root.sort_by(|a, b| a.name.cmp(&b.name));
        let b = root.iter().find(|e| e.name == "b").unwrap();
        assert_eq!(b.kind, EntryKind::File);
        assert_eq!(b.size, Some(2));
        assert!(b.mtime_ns.unwrap() > 0);
        let sub = root.iter().find(|e| e.name == "sub").unwrap();
        assert_eq!(sub.kind, EntryKind::Dir);
        #[cfg(unix)]
        {
            let l = root.iter().find(|e| e.name == "link").unwrap();
            assert_eq!(l.kind, EntryKind::Symlink);
            assert_eq!(l.link_target.as_deref(), Some("b"));
        }
        let inner = src.list("sub").unwrap();
        assert_eq!(inner.len(), 1);
        assert_eq!(src.read("sub/a.txt").unwrap(), b"hello");
        let mut s = String::new();
        src.open("sub/a.txt").unwrap().read_to_string(&mut s).unwrap();
        assert_eq!(s, "hello");
        assert!(src.list("missing").is_err());
    }
}
