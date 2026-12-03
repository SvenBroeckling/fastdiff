//! Name filters (gitignore-style globs) for directory compare.

use globset::{Glob, GlobBuilder, GlobSet, GlobSetBuilder};

/// Excludes entries by glob patterns matched against the relative path and the file name.
/// Patterns use gitignore-ish syntax: "*.o", "target/", "node_modules", "**/*.pyc".
/// A trailing '/' restricts a pattern to directories.
///
/// Details of the semantics:
/// - A pattern without a '/' (apart from a trailing one) matches the file name at any depth.
/// - A pattern with a '/' is matched against the whole relative path; a leading '/' only
///   anchors it and is stripped. `*` does not cross '/', `**` does.
/// - A pattern starting with '!' re-includes what an earlier pattern excluded. As in
///   gitignore, the last matching pattern wins.
/// - Empty lines and lines starting with '#' are ignored.
///
/// The default value excludes nothing.
#[derive(Clone, Debug, Default)]
pub struct NameFilter {
    /// Globs matched against the file name.
    names: GlobSet,
    /// Globs matched against the relative path.
    paths: GlobSet,
    /// Rule for each glob of `names`, by index.
    name_rules: Vec<Rule>,
    /// Rule for each glob of `paths`, by index.
    path_rules: Vec<Rule>,
}

/// One parsed pattern line.
#[derive(Clone, Copy, Debug)]
struct Rule {
    /// Position of the pattern in the input (later patterns win).
    order: usize,
    negated: bool,
    dir_only: bool,
}

impl NameFilter {
    pub fn new(patterns: &[String]) -> Result<Self, String> {
        let mut names = GlobSetBuilder::new();
        let mut paths = GlobSetBuilder::new();
        let mut name_rules = Vec::new();
        let mut path_rules = Vec::new();

        for (order, raw) in patterns.iter().enumerate() {
            let mut pat = raw.trim();
            if pat.is_empty() || pat.starts_with('#') {
                continue;
            }
            let negated = pat.starts_with('!');
            if negated {
                pat = &pat[1..];
            }
            let dir_only = pat.ends_with('/');
            pat = pat.trim_end_matches('/');
            let anchored = pat.contains('/');
            pat = pat.trim_start_matches('/');
            if pat.is_empty() {
                continue;
            }
            let glob = build_glob(pat).map_err(|e| format!("invalid pattern {raw:?}: {e}"))?;
            let rule = Rule { order, negated, dir_only };
            if anchored {
                paths.add(glob);
                path_rules.push(rule);
            } else {
                names.add(glob);
                name_rules.push(rule);
            }
        }

        Ok(Self {
            names: names.build().map_err(|e| e.to_string())?,
            paths: paths.build().map_err(|e| e.to_string())?,
            name_rules,
            path_rules,
        })
    }

    /// Default set: VCS dirs (.git .hg .svn .bzr CVS _darcs), OS metadata (.DS_Store Thumbs.db
    /// desktop.ini), editor backups (*~ *.swp *.orig .#*).
    pub fn default_patterns() -> Vec<String> {
        [
            ".git/", ".hg/", ".svn/", ".bzr/", "CVS/", "_darcs/", ".DS_Store", "Thumbs.db",
            "desktop.ini", "*~", "*.swp", "*.orig", ".#*",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect()
    }

    /// True if no pattern is configured.
    pub fn is_empty(&self) -> bool {
        self.name_rules.is_empty() && self.path_rules.is_empty()
    }

    pub fn is_excluded(&self, rel_path: &str, name: &str, is_dir: bool) -> bool {
        if self.is_empty() {
            return false;
        }
        let mut last: Option<Rule> = None;
        let mut consider = |rule: Rule| {
            if (!rule.dir_only || is_dir) && last.is_none_or(|l| rule.order > l.order) {
                last = Some(rule);
            }
        };
        if !self.name_rules.is_empty() {
            for i in self.names.matches(name) {
                consider(self.name_rules[i]);
            }
        }
        if !self.path_rules.is_empty() {
            for i in self.paths.matches(rel_path) {
                consider(self.path_rules[i]);
            }
        }
        last.is_some_and(|r| !r.negated)
    }
}

fn build_glob(pat: &str) -> Result<Glob, globset::Error> {
    GlobBuilder::new(pat).literal_separator(true).backslash_escape(true).build()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(p: &[&str]) -> NameFilter {
        NameFilter::new(&p.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap()
    }

    #[test]
    fn empty_excludes_nothing() {
        let nf = NameFilter::default();
        assert!(!nf.is_excluded("a/b", "b", false));
    }

    #[test]
    fn basename_and_dir_only() {
        let nf = f(&["*.o", "target/", "node_modules"]);
        assert!(nf.is_excluded("src/x.o", "x.o", false));
        assert!(nf.is_excluded("a/target", "target", true));
        assert!(!nf.is_excluded("a/target", "target", false));
        assert!(nf.is_excluded("x/node_modules", "node_modules", true));
        assert!(!nf.is_excluded("src/x.rs", "x.rs", false));
    }

    #[test]
    fn anchored_paths_and_negation() {
        let nf = f(&["/build", "docs/*.md", "**/*.pyc", "*.log", "!keep.log"]);
        assert!(nf.is_excluded("build", "build", true));
        assert!(!nf.is_excluded("sub/build", "build", true));
        assert!(nf.is_excluded("docs/a.md", "a.md", false));
        assert!(!nf.is_excluded("docs/sub/a.md", "a.md", false));
        assert!(nf.is_excluded("a/b/c.pyc", "c.pyc", false));
        assert!(nf.is_excluded("x.pyc", "x.pyc", false));
        assert!(nf.is_excluded("a/x.log", "x.log", false));
        assert!(!nf.is_excluded("a/keep.log", "keep.log", false));
    }

    #[test]
    fn defaults_parse() {
        let nf = NameFilter::new(&NameFilter::default_patterns()).unwrap();
        assert!(nf.is_excluded(".git", ".git", true));
        assert!(nf.is_excluded("a/.DS_Store", ".DS_Store", false));
        assert!(nf.is_excluded("a/b.rs~", "b.rs~", false));
        assert!(!nf.is_excluded("a/.gitignore", ".gitignore", false));
    }

    #[test]
    fn invalid_pattern_errors() {
        assert!(NameFilter::new(&["a[".to_string()]).is_err());
    }
}
