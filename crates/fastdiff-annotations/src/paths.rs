use std::path::{Component, MAIN_SEPARATOR, Path, PathBuf};

use crate::{Error, Result};

/// Makes `path` absolute and removes `.` and `..` lexically.
/// The file does not have to exist; symlinks are not resolved.
pub fn normalize_path(path: &Path) -> Result<PathBuf> {
    if path.as_os_str().is_empty() {
        return Err(Error::Invalid("empty path".into()));
    }
    let abs = std::path::absolute(path)?;
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                // `pop` refuses to remove the root, so `/..` stays `/`.
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    Ok(out)
}

/// The name of a project as agents are named after it (`claude-code (fastdiff)`): the folder
/// of a repository whose shared git directory `project` is (`fastdiff/.git`, a bare
/// `fastdiff.git`), else the name of the folder `project`.
pub fn project_name(project: &Path) -> String {
    let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned());
    let found = match name(project) {
        Some(n) if n == ".git" => project.parent().and_then(name),
        Some(n) => Some(n.strip_suffix(".git").filter(|s| !s.is_empty()).map_or(n.clone(), str::to_string)),
        None => None,
    };
    found.unwrap_or_else(|| project.display().to_string())
}

/// Where the annotation database lives: `$FASTDIFF_DATA_DIR/annotations.db`
/// if that variable is set, else `<data dir>/fastdiff/annotations.db`.
pub fn default_path() -> PathBuf {
    let dir = match std::env::var_os("FASTDIFF_DATA_DIR") {
        Some(d) if !d.is_empty() => PathBuf::from(d),
        _ => dirs::data_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("fastdiff"),
    };
    dir.join("annotations.db")
}

/// Normalized path as stored in the database.
pub(crate) fn path_key(path: &Path) -> Result<String> {
    let p = normalize_path(path)?;
    p.into_os_string().into_string().map_err(|p| {
        Error::Invalid(format!(
            "path is not valid UTF-8: {}",
            Path::new(&p).display()
        ))
    })
}

/// Half-open text range `[low, high)` that holds exactly the paths below `dir`.
pub(crate) fn under_range(dir: &Path) -> Result<(String, String)> {
    let mut low = path_key(dir)?;
    if !low.ends_with(MAIN_SEPARATOR) {
        low.push(MAIN_SEPARATOR);
    }
    // The separator is ASCII, so bumping the last byte keeps valid UTF-8 and
    // makes the smallest string above every `low…` string.
    let mut high = low.clone();
    high.pop();
    high.push((MAIN_SEPARATOR as u8 + 1) as char);
    Ok((low, high))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn normalizes_lexically() {
        assert_eq!(
            normalize_path(Path::new("/a/./b/../c")).unwrap(),
            Path::new("/a/c")
        );
        assert_eq!(normalize_path(Path::new("/../x")).unwrap(), Path::new("/x"));
        let rel = normalize_path(Path::new("foo/../bar")).unwrap();
        assert!(rel.is_absolute());
        assert!(rel.ends_with("bar"));
        assert!(normalize_path(Path::new("")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn under_range_is_component_aware() {
        let (low, high) = under_range(Path::new("/a/b")).unwrap();
        let inside = |p: &str| p >= low.as_str() && p < high.as_str();
        assert!(inside("/a/b/c"));
        assert!(inside("/a/b/c/d"));
        assert!(!inside("/a/b"));
        assert!(!inside("/a/bc"));
        assert!(!inside("/a/b0"));
        assert!(!inside("/a/b-c"));
        let (low, high) = under_range(Path::new("/")).unwrap();
        assert!("/x" >= low.as_str() && "/x" < high.as_str());
    }
}
