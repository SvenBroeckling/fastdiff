//! Integration tests against throwaway repositories built with the `git` CLI.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use fastdiff_git::{RefKind, Repo, Side, parse_spec};
use fastdiff_tree::{Entry, EntryKind, SharedSource};

/// `git` with a fixed identity and no user or system config, so the tests behave the same
/// on every machine (CI containers have no identity configured).
fn git_cmd(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new("git");
    cmd.args(args)
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Ann Author")
        .env("GIT_AUTHOR_EMAIL", "ann@example.com")
        .env("GIT_COMMITTER_NAME", "Ann Author")
        .env("GIT_COMMITTER_EMAIL", "ann@example.com");
    cmd
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = git_cmd(dir, args)
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .expect("utf8")
        .trim_end()
        .to_string()
}

fn write(root: &Path, path: &str, content: &str) {
    let p = root.join(path);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    c1: String,
}

/// main:    c1 ── c3            (c3 changes dir/b.txt)
///            └── c2  feature   (modify a.txt, add new.txt, rm removed.txt, mv rename_me.txt)
/// worktree (main): staged change to dir/sub/c.txt, unstaged change to a.txt, ignored
/// debug.log and build/, an untracked file and a tracked file inside an ignored dir.
fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["config", "core.autocrlf", "false"]);

    write(&root, "a.txt", "alpha\n");
    write(&root, "dir/b.txt", "bravo\n");
    write(&root, "dir/sub/c.txt", "charlie\n");
    write(
        &root,
        "rename_me.txt",
        "a file that will be renamed, long enough\n",
    );
    write(&root, "removed.txt", "bye\n");
    write(&root, "exec.sh", "#!/bin/sh\necho hi\n");
    write(&root, ".gitignore", "*.log\nbuild/\nvendor/\n");
    write(&root, "vendor/kept.txt", "tracked although ignored\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(root.join("exec.sh"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        std::os::unix::fs::symlink("a.txt", root.join("link")).unwrap();
    }
    git(&root, &["add", "-A"]);
    git(&root, &["add", "-f", "vendor/kept.txt"]);
    git(&root, &["commit", "-q", "-m", "c1 initial"]);
    let c1 = git(&root, &["rev-parse", "HEAD"]);

    git(&root, &["checkout", "-q", "-b", "feature"]);
    write(&root, "a.txt", "alpha on feature\n");
    write(&root, "new.txt", "new\n");
    git(&root, &["rm", "-q", "removed.txt"]);
    git(&root, &["mv", "rename_me.txt", "dir/renamed.txt"]);
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-q", "-m", "c2 feature work"]);

    git(&root, &["checkout", "-q", "main"]);
    write(&root, "dir/b.txt", "bravo on main\n");
    git(&root, &["commit", "-q", "-am", "c3 main work"]);
    git(&root, &["tag", "-a", "v1", "-m", "release", "HEAD"]);

    // Everything written so far must be older than the next index write, or the entries
    // are racily clean and (correctly) get no stat-cache id.
    std::thread::sleep(Duration::from_millis(1100));
    write(&root, "dir/sub/c.txt", "charlie staged\n");
    git(&root, &["add", "dir/sub/c.txt"]);
    write(&root, "a.txt", "alpha modified in worktree\n");
    write(&root, "debug.log", "noise\n");
    write(&root, "build/out.o", "binary\n");
    write(&root, "vendor/untracked.txt", "ignored\n");
    write(&root, "untracked.txt", "hello\n");

    Fixture {
        _tmp: tmp,
        root,
        c1,
    }
}

fn by_name(entries: Vec<Entry>) -> BTreeMap<String, Entry> {
    entries.into_iter().map(|e| (e.name.clone(), e)).collect()
}

fn hex(e: &Entry) -> Option<String> {
    e.id.map(|id| id.to_hex())
}

fn source(repo: &Repo, side: Side) -> SharedSource {
    repo.source(&side).unwrap()
}

#[test]
fn tree_source_lists_and_reads() {
    let f = fixture();
    let repo = Repo::discover(&f.root.join("dir")).unwrap();
    let src = source(&repo, Side::Rev("feature".into()));
    assert_eq!(src.label(), "feature");
    assert!(
        src.description().ends_with("c2 feature work"),
        "{}",
        src.description()
    );
    assert!(src.has_tree_ids());
    assert!(!src.is_live());

    let root = by_name(src.list("").unwrap());
    let names: Vec<_> = root.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        [
            ".gitignore",
            "a.txt",
            "dir",
            "exec.sh",
            "link",
            "new.txt",
            "vendor"
        ]
    );
    assert_eq!(
        hex(&root["a.txt"]).unwrap(),
        git(&f.root, &["rev-parse", "feature:a.txt"])
    );
    assert_eq!(root["dir"].kind, EntryKind::Dir);
    assert_eq!(
        hex(&root["dir"]).unwrap(),
        git(&f.root, &["rev-parse", "feature:dir"])
    );
    assert_eq!(root["a.txt"].mode, 0o100644);
    assert_eq!(root["a.txt"].size, None);
    #[cfg(unix)]
    {
        assert_eq!(root["exec.sh"].mode, 0o100755);
        assert_eq!(root["link"].kind, EntryKind::Symlink);
        assert_eq!(root["link"].mode, 0o120000);
        assert_eq!(root["link"].link_target.as_deref(), Some("a.txt"));
    }

    let dir = by_name(src.list("dir").unwrap());
    assert!(dir.contains_key("renamed.txt") && dir.contains_key("sub"));
    assert_eq!(
        src.read("dir/renamed.txt").unwrap(),
        b"a file that will be renamed, long enough\n"
    );
    assert_eq!(src.read("a.txt").unwrap(), b"alpha on feature\n");
    assert!(src.read("removed.txt").is_err());
    assert!(src.list("nope").is_err());
    assert!(src.read("../etc/passwd").is_err());

    // A fresh source resolves deep paths without listing the parents first.
    let fresh = source(&repo, Side::Rev("feature".into()));
    let sub = by_name(fresh.list("dir/sub").unwrap());
    assert_eq!(
        hex(&sub["c.txt"]).unwrap(),
        git(&f.root, &["rev-parse", "feature:dir/sub/c.txt"])
    );
    assert_eq!(fresh.read("dir/sub/c.txt").unwrap(), b"charlie\n");

    // Tree-ish revs and annotated tags work too.
    let subtree = source(&repo, Side::Rev("main:dir".into()));
    assert!(by_name(subtree.list("").unwrap()).contains_key("b.txt"));
    let tag = source(&repo, Side::Rev("v1".into()));
    assert_eq!(tag.read("dir/b.txt").unwrap(), b"bravo on main\n");
}

#[test]
fn merge_base_source() {
    let f = fixture();
    let repo = Repo::discover(&f.root).unwrap();
    let spec = parse_spec("main...feature").unwrap();
    let left = source(&repo, spec.left);
    assert_eq!(left.label(), "merge-base(main, feature)");
    assert!(left.description().contains("c1 initial"));
    let root = by_name(left.list("").unwrap());
    assert!(root.contains_key("removed.txt") && root.contains_key("rename_me.txt"));
    let c1_a = git(&f.root, &["rev-parse", &format!("{}:a.txt", f.c1)]);
    assert_eq!(hex(&root["a.txt"]).unwrap(), c1_a);
}

#[test]
fn index_source() {
    let f = fixture();
    let repo = Repo::discover(&f.root).unwrap();
    let src = source(&repo, Side::Index);
    assert_eq!(src.label(), "index");

    let root = by_name(src.list("").unwrap());
    assert!(!root.contains_key("untracked.txt"));
    assert_eq!(
        hex(&root["a.txt"]).unwrap(),
        git(&f.root, &["rev-parse", "HEAD:a.txt"])
    );
    let sub = by_name(src.list("dir/sub").unwrap());
    let staged = git(&f.root, &["rev-parse", ":dir/sub/c.txt"]);
    assert_eq!(hex(&sub["c.txt"]).unwrap(), staged);
    assert_ne!(staged, git(&f.root, &["rev-parse", "HEAD:dir/sub/c.txt"]));
    assert_eq!(src.read("dir/sub/c.txt").unwrap(), b"charlie staged\n");
    #[cfg(unix)]
    assert_eq!(root["link"].link_target.as_deref(), Some("a.txt"));

    // `git commit` leaves a complete cache tree; staging dir/sub/c.txt invalidates its
    // ancestors only.
    assert!(src.has_tree_ids());
    assert_eq!(
        hex(&root["vendor"]).unwrap(),
        git(&f.root, &["rev-parse", "HEAD:vendor"])
    );
    assert_eq!(
        root["dir"].id, None,
        "dir was invalidated by the staged change"
    );
}

#[test]
fn worktree_source_uses_stat_cache_and_ignores() {
    let f = fixture();
    let repo = Repo::discover(&f.root).unwrap();
    let src = source(&repo, Side::Worktree);
    assert_eq!(src.label(), "repo");
    assert!(src.is_live());
    assert!(!src.has_tree_ids());

    let root = by_name(src.list("").unwrap());
    let names: Vec<_> = root.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        [
            ".gitignore",
            "a.txt",
            "dir",
            "exec.sh",
            "link",
            "removed.txt",
            "rename_me.txt",
            "untracked.txt",
            "vendor"
        ]
    );
    // Unchanged tracked files get the index blob id without being read.
    assert_eq!(
        hex(&root["exec.sh"]).unwrap(),
        git(&f.root, &["rev-parse", ":exec.sh"])
    );
    assert_eq!(
        hex(&root["removed.txt"]).unwrap(),
        git(&f.root, &["rev-parse", ":removed.txt"])
    );
    // Modified and untracked files have no id.
    assert_eq!(root["a.txt"].id, None);
    assert_eq!(root["untracked.txt"].id, None);
    assert_eq!(
        root["a.txt"].size,
        Some("alpha modified in worktree\n".len() as u64)
    );
    assert!(root["a.txt"].mtime_ns.is_some());
    assert_eq!(root["dir"].kind, EntryKind::Dir);
    #[cfg(unix)]
    {
        assert_eq!(root["exec.sh"].mode, 0o100755);
        assert_eq!(root["link"].kind, EntryKind::Symlink);
        assert_eq!(root["link"].link_target.as_deref(), Some("a.txt"));
        assert_eq!(
            hex(&root["link"]).unwrap(),
            git(&f.root, &["rev-parse", ":link"])
        );
        assert_eq!(src.read("link").unwrap(), b"a.txt");
    }

    // Tracked file inside an ignored dir is shown, its untracked sibling is not.
    let vendor = by_name(src.list("vendor").unwrap());
    assert_eq!(vendor.keys().collect::<Vec<_>>(), ["kept.txt"]);

    let dir = by_name(src.list("dir").unwrap());
    assert_eq!(
        hex(&dir["b.txt"]).unwrap(),
        git(&f.root, &["rev-parse", ":dir/b.txt"])
    );

    assert_eq!(src.read("a.txt").unwrap(), b"alpha modified in worktree\n");
    assert_eq!(src.local_path("dir/b.txt"), Some(f.root.join("dir/b.txt")));
    let mut s = String::new();
    std::io::Read::read_to_string(&mut src.open("untracked.txt").unwrap(), &mut s).unwrap();
    assert_eq!(s, "hello\n");
    assert!(src.list("../").is_err());
}

#[test]
fn worktree_detects_same_size_modification() {
    let f = fixture();
    write(&f.root, "dir/b.txt", "BRAVO ON MAIN\n");
    let repo = Repo::discover(&f.root).unwrap();
    let src = source(&repo, Side::Worktree);
    let dir = by_name(src.list("dir").unwrap());
    assert_eq!(dir["b.txt"].id, None);
}

#[test]
fn refs_log_and_info() {
    let f = fixture();
    let repo = Repo::discover(&f.root).unwrap();
    assert_eq!(repo.head_name(), "main");
    assert_eq!(repo.git_dir(), f.root.join(".git"));
    assert_eq!(repo.workdir().unwrap(), f.root);

    let refs = repo.refs().unwrap();
    let find = |name: &str| {
        refs.iter()
            .find(|r| r.name == name)
            .unwrap_or_else(|| panic!("{name} in {refs:?}"))
    };
    assert_eq!(find("HEAD").kind, RefKind::Head);
    assert_eq!(find("main").kind, RefKind::Local);
    assert_eq!(find("feature").kind, RefKind::Local);
    assert_eq!(find("v1").kind, RefKind::Tag);
    assert_eq!(find("v1").summary, "c3 main work");
    assert!(refs.windows(2).all(|w| w[0].time >= w[1].time));

    let info = repo.commit_info("feature").unwrap();
    assert_eq!(info.summary, "c2 feature work");
    assert_eq!(info.author, "Ann Author");
    assert_eq!(info.id, git(&f.root, &["rev-parse", "feature"]));
    assert!(info.id.starts_with(&info.short_id));
    assert!(info.time > 0);

    let base = repo.commit_info("main...feature").unwrap();
    assert_eq!(base.id, f.c1);

    let log = repo.log("main", 10).unwrap();
    let subjects: Vec<_> = log.iter().map(|c| c.summary.as_str()).collect();
    assert_eq!(subjects, ["c3 main work", "c1 initial"]);
    assert_eq!(repo.log("main", 1).unwrap().len(), 1);

    assert_eq!(
        repo.rel_path(&f.root.join("dir/b.txt")).as_deref(),
        Some("dir/b.txt")
    );
    assert_eq!(
        repo.rel_path(&f.root.join("dir/../a.txt")).as_deref(),
        Some("a.txt")
    );
    assert_eq!(repo.rel_path(&f.root), Some(String::new()));
    assert_eq!(repo.rel_path(Path::new("/")), None);

    git(&f.root, &["checkout", "-q", "--detach", "HEAD"]);
    let detached = repo.head_name();
    assert!(
        git(&f.root, &["rev-parse", "HEAD"]).starts_with(&detached),
        "{detached}"
    );
    assert!(repo.commit_info("does-not-exist").is_err());
}

#[test]
fn conflicted_index_shows_ours() {
    let f = fixture();
    git(&f.root, &["stash", "-q", "-u"]);
    git(&f.root, &["checkout", "-q", "-b", "other", &f.c1]);
    write(&f.root, "dir/b.txt", "bravo on other\n");
    git(&f.root, &["commit", "-q", "-am", "other"]);
    let merge = git_cmd(&f.root, &["merge", "-q", "main"]).output().unwrap();
    assert!(!merge.status.success(), "merge conflicts");
    assert!(
        [&merge.stdout, &merge.stderr].iter().any(|o| String::from_utf8_lossy(o).contains("CONFLICT")),
        "merge stopped on the conflict, not on something else: {}",
        String::from_utf8_lossy(&merge.stderr)
    );
    let repo = Repo::discover(&f.root).unwrap();
    let src = source(&repo, Side::Index);
    let dir = by_name(src.list("dir").unwrap());
    assert_eq!(
        hex(&dir["b.txt"]).unwrap(),
        git(&f.root, &["rev-parse", ":2:dir/b.txt"])
    );
    assert_eq!(src.read("dir/b.txt").unwrap(), b"bravo on other\n");
    // Conflicted paths have no stage-0 entry, so the worktree gives no stat-cache id.
    let wt = by_name(source(&repo, Side::Worktree).list("dir").unwrap());
    assert_eq!(wt["b.txt"].id, None);
}

#[test]
fn parallel_listing_matches_sequential() {
    use rayon::prelude::*;
    let f = fixture();
    let repo = Repo::discover(&f.root).unwrap();
    for side in [Side::Rev("feature".into()), Side::Index, Side::Worktree] {
        let src = source(&repo, side);
        let seq = walk(&*src, "");
        let par = walk_par(&src, String::new());
        let mut seq_sorted = seq.clone();
        seq_sorted.sort();
        let mut par_sorted = par;
        par_sorted.sort();
        assert_eq!(seq_sorted, par_sorted);
        assert!(seq.iter().any(|p| p == "dir/sub/c.txt"));
    }

    fn walk(src: &dyn fastdiff_tree::TreeSource, dir: &str) -> Vec<String> {
        let mut out = Vec::new();
        for e in src.list(dir).unwrap() {
            let p = fastdiff_tree::join(dir, &e.name);
            if e.kind == EntryKind::Dir {
                out.extend(walk(src, &p));
            }
            out.push(p);
        }
        out
    }
    fn walk_par(src: &SharedSource, dir: String) -> Vec<String> {
        src.list(&dir)
            .unwrap()
            .into_par_iter()
            .flat_map(|e| {
                let p = fastdiff_tree::join(&dir, &e.name);
                let mut v = if e.kind == EntryKind::Dir {
                    walk_par(src, p.clone())
                } else {
                    Vec::new()
                };
                v.push(p);
                v
            })
            .collect()
    }
}

#[test]
fn sparse_index_dirs_come_from_trees() {
    let f = fixture();
    git(&f.root, &["stash", "-q", "-u"]);
    git(
        &f.root,
        &["sparse-checkout", "set", "--cone", "--sparse-index", "dir"],
    );
    let repo = Repo::discover(&f.root).unwrap();
    let src = source(&repo, Side::Index);
    let root = by_name(src.list("").unwrap());
    assert_eq!(root["vendor"].kind, EntryKind::Dir);
    assert_eq!(
        hex(&root["vendor"]).unwrap(),
        git(&f.root, &["rev-parse", "HEAD:vendor"])
    );
    let vendor = by_name(src.list("vendor").unwrap());
    assert_eq!(
        hex(&vendor["kept.txt"]).unwrap(),
        git(&f.root, &["rev-parse", "HEAD:vendor/kept.txt"])
    );
    assert_eq!(
        src.read("vendor/kept.txt").unwrap(),
        b"tracked although ignored\n"
    );
    // The worktree only has what is checked out.
    let wt = by_name(source(&repo, Side::Worktree).list("").unwrap());
    assert!(!wt.contains_key("vendor"));
    assert!(wt.contains_key("dir"));
}
