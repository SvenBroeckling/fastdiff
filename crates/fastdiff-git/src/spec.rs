//! Command-line style comparison specs (`a..b`, `a...b`, `rev`, `--cached`).

/// One side of a git comparison.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Side {
    /// Any revspec gix understands: branch, tag, `HEAD~3`, `abc123`, `@{u}`, ...
    Rev(String),
    /// The staging area.
    Index,
    /// The working tree (index stat cache used for content ids).
    Worktree,
}

/// What the user asked to compare.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitCompare {
    pub left: Side,
    pub right: Side,
}

const HEAD: &str = "HEAD";

/// Parse a command-line style spec:
/// - `a..b` → Rev(a) vs Rev(b) (empty side = HEAD)
/// - `a...b` → Rev(merge-base(a,b)) vs Rev(b) (the merge-base is resolved later, the left side
///   is returned as Rev("a...b") and `Repo::source` handles it)
/// - `a` → Rev(a) vs Worktree
/// - `--cached` / `--staged` → Rev(HEAD) vs Index
///
/// Returns None if `arg` is clearly not a revision spec (callers check paths first).
///
/// Empty sides of `..`/`...` are filled in with `HEAD`, so `main...` yields
/// `Rev("main...HEAD")` vs `Rev("HEAD")`. A bare `..` or `...` is rejected (`..` is a path).
pub fn parse_spec(arg: &str) -> Option<GitCompare> {
    if arg == "--cached" || arg == "--staged" {
        return Some(GitCompare {
            left: Side::Rev(HEAD.into()),
            right: Side::Index,
        });
    }
    if !plausible(arg) {
        return None;
    }
    let or_head = |s: &str| {
        if s.is_empty() {
            HEAD.to_string()
        } else {
            s.to_string()
        }
    };

    if let Some((a, b)) = arg.split_once("...") {
        if (a.is_empty() && b.is_empty()) || !side_ok(a) || !side_ok(b) {
            return None;
        }
        let (a, b) = (or_head(a), or_head(b));
        return Some(GitCompare {
            left: Side::Rev(format!("{a}...{b}")),
            right: Side::Rev(b),
        });
    }
    if let Some((a, b)) = arg.split_once("..") {
        if (a.is_empty() && b.is_empty()) || !side_ok(a) || !side_ok(b) {
            return None;
        }
        return Some(GitCompare {
            left: Side::Rev(or_head(a)),
            right: Side::Rev(or_head(b)),
        });
    }
    Some(GitCompare {
        left: Side::Rev(arg.to_string()),
        right: Side::Worktree,
    })
}

/// Cheap syntactic filter: things that can never be a revision.
fn plausible(arg: &str) -> bool {
    !arg.is_empty()
        && !arg.starts_with('-')
        && !arg.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// One side of a range must not contain another range operator or start with a dot
/// (`a....b`, `a..b..c`).
fn side_ok(side: &str) -> bool {
    !side.contains("..") && !side.starts_with('.')
}

/// Split `a...b` into its two sides (empty sides already replaced by HEAD in `parse_spec`).
pub(crate) fn split_merge_base(rev: &str) -> Option<(&str, &str)> {
    let (a, b) = rev.split_once("...")?;
    let a = if a.is_empty() { HEAD } else { a };
    let b = if b.is_empty() { HEAD } else { b };
    Some((a, b))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rev(s: &str) -> Side {
        Side::Rev(s.to_string())
    }

    fn cmp(left: Side, right: Side) -> Option<GitCompare> {
        Some(GitCompare { left, right })
    }

    #[test]
    fn two_dot() {
        assert_eq!(
            parse_spec("main..feature"),
            cmp(rev("main"), rev("feature"))
        );
        assert_eq!(parse_spec("main.."), cmp(rev("main"), rev("HEAD")));
        assert_eq!(parse_spec("..feature"), cmp(rev("HEAD"), rev("feature")));
        assert_eq!(
            parse_spec("HEAD~3..HEAD^"),
            cmp(rev("HEAD~3"), rev("HEAD^"))
        );
        assert_eq!(
            parse_spec("origin/main..@{u}"),
            cmp(rev("origin/main"), rev("@{u}"))
        );
    }

    #[test]
    fn three_dot() {
        assert_eq!(
            parse_spec("main...feature"),
            cmp(rev("main...feature"), rev("feature"))
        );
        assert_eq!(parse_spec("main..."), cmp(rev("main...HEAD"), rev("HEAD")));
        assert_eq!(
            parse_spec("...feature"),
            cmp(rev("HEAD...feature"), rev("feature"))
        );
    }

    #[test]
    fn single_and_flags() {
        assert_eq!(parse_spec("main"), cmp(rev("main"), Side::Worktree));
        assert_eq!(parse_spec("HEAD~3"), cmp(rev("HEAD~3"), Side::Worktree));
        assert_eq!(parse_spec("v1.0"), cmp(rev("v1.0"), Side::Worktree));
        assert_eq!(parse_spec("--cached"), cmp(rev("HEAD"), Side::Index));
        assert_eq!(parse_spec("--staged"), cmp(rev("HEAD"), Side::Index));
    }

    #[test]
    fn rejects() {
        for bad in [
            "", "..", "...", "....", "a....b", "a..b..c", "--foo", "-x", "a b", "a\tb",
        ] {
            assert_eq!(parse_spec(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn merge_base_split() {
        assert_eq!(split_merge_base("a...b"), Some(("a", "b")));
        assert_eq!(split_merge_base("...b"), Some(("HEAD", "b")));
        assert_eq!(split_merge_base("a..b"), None);
    }
}
