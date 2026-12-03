//! Small conversion helpers shared by the sources.

use std::io;

use fastdiff_tree::ContentId;
use gix::bstr::{BStr, ByteSlice};

/// Convert a git object id into the comparer's content id.
pub(crate) fn content_id(id: &gix::oid) -> ContentId {
    ContentId::from_slice(id.as_bytes())
}

/// Wrap any error into an `io::Error` (the `TreeSource` error type).
pub(crate) fn io_err(err: impl std::fmt::Display) -> io::Error {
    io::Error::other(err.to_string())
}

pub(crate) fn not_found(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, what.to_string())
}

/// File names in git are bytes; the comparer works on UTF-8 strings. Invalid sequences are
/// replaced, so such entries are listed but cannot be read back.
pub(crate) fn name_string(name: &BStr) -> String {
    name.to_str_lossy().into_owned()
}

/// Split "a/b/c" into ("a/b", "c"); "c" into ("", "c").
pub(crate) fn split_parent(path: &str) -> (&str, &str) {
    match path.rfind('/') {
        Some(pos) => (&path[..pos], &path[pos + 1..]),
        None => ("", path),
    }
}

/// Reject paths that could escape the tree root (`..`, absolute paths, empty components).
pub(crate) fn check_rel_path(path: &str) -> io::Result<()> {
    if path.is_empty() {
        return Ok(());
    }
    let bad = path.starts_with('/')
        || path.contains('\\') && cfg!(windows)
        || path
            .split('/')
            .any(|c| c.is_empty() || c == "." || c == "..");
    if bad {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid relative path: {path:?}"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split() {
        assert_eq!(split_parent("a/b/c"), ("a/b", "c"));
        assert_eq!(split_parent("c"), ("", "c"));
    }

    #[test]
    fn rel_path_checks() {
        assert!(check_rel_path("").is_ok());
        assert!(check_rel_path("a/b.txt").is_ok());
        assert!(check_rel_path("../x").is_err());
        assert!(check_rel_path("a/../x").is_err());
        assert!(check_rel_path("/etc").is_err());
        assert!(check_rel_path("a//b").is_err());
    }
}
