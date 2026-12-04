//! Git questions review mode asks: the merge base of a range, the commit of a line.

use std::path::Path;
use std::process::Command;

fn git(repo: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git").arg("-C").arg(repo).args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn merge_base(repo: &Path, a: &str, b: &str) -> Option<String> {
    git(repo, &["merge-base", a, b]).map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// One sentence on the commit of `range` that last changed line `line` (1-based) of `path`.
pub fn blame_line(repo: &Path, range: &str, path: &str, line: u32) -> String {
    let l = format!("{line},{line}");
    let Some(out) = git(repo, &["blame", "--porcelain", "-L", &l, range, "--", path]) else {
        return format!("git blame found nothing for {path}:{line}.");
    };
    let mut lines = out.lines();
    let sha = lines.next().and_then(|h| h.split_whitespace().next()).unwrap_or("").to_string();
    let (mut author, mut summary, mut boundary) = (String::new(), String::new(), false);
    for l in lines {
        if let Some(a) = l.strip_prefix("author ") {
            author = a.to_string();
        } else if let Some(s) = l.strip_prefix("summary ") {
            summary = s.to_string();
        } else if l == "boundary" {
            boundary = true;
        }
    }
    if sha.chars().all(|c| c == '0') {
        format!("Line {line} is not committed yet.")
    } else if boundary {
        format!("Line {line} is older than the comparison (last changed in {}).", &sha[..sha.len().min(8)])
    } else {
        format!("Line {line} came with {} “{summary}” by {author}.", &sha[..sha.len().min(8)])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blame_names_the_commit_inside_the_range() {
        let dir = std::env::temp_dir().join(format!("fastdiff-blame-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            let ok = Command::new("git").arg("-C").arg(&dir).args(args).env("GIT_AUTHOR_NAME", "T").env("GIT_AUTHOR_EMAIL", "t@example.invalid").env("GIT_COMMITTER_NAME", "T").env("GIT_COMMITTER_EMAIL", "t@example.invalid").output().unwrap();
            assert!(ok.status.success(), "{args:?}: {}", String::from_utf8_lossy(&ok.stderr));
        };
        run(&["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("f.txt"), "one\ntwo\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "base"]);
        run(&["tag", "base"]);
        std::fs::write(dir.join("f.txt"), "one\nTWO\n").unwrap();
        run(&["commit", "-q", "-am", "Shout the second line"]);
        let msg = blame_line(&dir, "base..HEAD", "f.txt", 2);
        assert!(msg.contains("Shout the second line") && msg.contains("by T"), "{msg}");
        let msg = blame_line(&dir, "base..HEAD", "f.txt", 1);
        assert!(msg.contains("older than the comparison"), "{msg}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
