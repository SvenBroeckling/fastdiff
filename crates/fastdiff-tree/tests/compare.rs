//! Integration tests for the tree comparer.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use fastdiff_core::{DiffOptions, WhitespaceMode};
use fastdiff_tree::{
    CompareLevel, CompareOptions, CompareSession, CompareTree, ContentId, Entry, EntryKind,
    FsSource, NameFilter, SharedSource, Status, TreeSource,
};

fn write_tree(root: &Path, files: &[(&str, &str)]) {
    for (p, content) in files {
        let path = root.join(p);
        if let Some(stripped) = p.strip_suffix('/') {
            fs::create_dir_all(root.join(stripped)).unwrap();
            continue;
        }
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
}

fn fs_src(p: &Path) -> SharedSource {
    Arc::new(FsSource::new(p))
}

fn run(a: &Path, b: &Path, opts: CompareOptions) -> Arc<CompareSession> {
    let s = CompareSession::start(vec![fs_src(a), fs_src(b)], opts);
    s.wait();
    s
}

fn status(t: &CompareTree, path: &str) -> Status {
    let id = t.find(path).unwrap_or_else(|| panic!("no node {path}"));
    t.node(id).status
}

fn pair(a: &[(&str, &str)], b: &[(&str, &str)]) -> (tempfile::TempDir, tempfile::TempDir) {
    let (ta, tb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    write_tree(ta.path(), a);
    write_tree(tb.path(), b);
    (ta, tb)
}

#[test]
fn identical_trees() {
    let files = [("a.txt", "a"), ("d/b.txt", "bb"), ("d/e/c.txt", "ccc"), ("empty/", "")];
    let (ta, tb) = pair(&files, &files);
    let s = run(ta.path(), tb.path(), CompareOptions::default());
    let t = s.tree();
    let root = t.node(CompareTree::ROOT);
    assert_eq!(root.status, Status::Same);
    assert_eq!(root.stats.files, 3);
    assert_eq!(root.stats.changed(), 0);
    assert_eq!(root.stats.pending, 0);
    assert_eq!(status(&t, "d/e/c.txt"), Status::Same);
    assert_eq!(status(&t, "empty"), Status::Same);
    let p = s.progress();
    assert!(p.done);
    assert_eq!(p.files_compared, 3);
    assert!(p.bytes_read >= 12);
}

#[test]
fn modified_added_removed() {
    let (ta, tb) = pair(
        &[("same.txt", "x"), ("mod.txt", "one"), ("gone.txt", "bye"), ("d/m.txt", "aaa")],
        &[("same.txt", "x"), ("mod.txt", "two!"), ("new.txt", "hi"), ("d/m.txt", "aab")],
    );
    let opts = CompareOptions { detect_renames: false, ..Default::default() };
    let s = run(ta.path(), tb.path(), opts);
    let t = s.tree();
    assert_eq!(status(&t, "same.txt"), Status::Same);
    assert_eq!(status(&t, "mod.txt"), Status::Modified);
    assert_eq!(status(&t, "gone.txt"), Status::Removed);
    assert_eq!(status(&t, "new.txt"), Status::Added);
    assert_eq!(status(&t, "d/m.txt"), Status::Modified);
    assert_eq!(status(&t, "d"), Status::Modified);
    let root = t.node(CompareTree::ROOT);
    assert_eq!(root.status, Status::Modified);
    assert_eq!(root.stats.files, 5);
    assert_eq!((root.stats.modified, root.stats.added, root.stats.removed), (2, 1, 1));
    assert_eq!(root.diff_mask, 0b10);
    // Directories first, then names.
    let names: Vec<&str> = root.children.iter().map(|&c| t.node(c).name.as_str()).collect();
    assert_eq!(names, ["d", "gone.txt", "mod.txt", "new.txt", "same.txt"]);
    // Line stats for the modified text file.
    let m = t.node(t.find("d/m.txt").unwrap());
    let lines = m.lines.expect("line stats");
    assert_eq!((lines.added, lines.removed), (1, 1));
    // Added and removed files count all their lines, like `git diff --stat`.
    let added = t.node(t.find("new.txt").unwrap()).lines.expect("added line stats");
    assert_eq!((added.added, added.removed), (1, 0));
    let removed = t.node(t.find("gone.txt").unwrap()).lines.expect("removed line stats");
    assert_eq!((removed.added, removed.removed), (0, 1));
    assert_eq!(root.stats.lines_added, 3);
    assert_eq!(root.stats.lines_removed, 3);
}

#[test]
fn nested_dirs_only_on_one_side() {
    let (ta, tb) = pair(
        &[("x", "1"), ("old/a/b.txt", "b"), ("old/c.txt", "c")],
        &[("x", "1"), ("new/deep/er/f.txt", "f"), ("new/g.txt", "g"), ("new/empty/", "")],
    );
    let opts = CompareOptions { detect_renames: false, ..Default::default() };
    let s = run(ta.path(), tb.path(), opts);
    let t = s.tree();
    assert_eq!(status(&t, "old"), Status::Removed);
    assert_eq!(status(&t, "old/a"), Status::Removed);
    assert_eq!(status(&t, "old/a/b.txt"), Status::Removed);
    assert_eq!(status(&t, "new"), Status::Added);
    assert_eq!(status(&t, "new/deep/er/f.txt"), Status::Added);
    assert_eq!(status(&t, "new/empty"), Status::Added);
    let old = t.node(t.find("old").unwrap());
    assert_eq!((old.stats.files, old.stats.removed), (2, 2));
    let new = t.node(t.find("new").unwrap());
    assert_eq!((new.stats.files, new.stats.added), (2, 2));
    let root = t.node(CompareTree::ROOT);
    assert_eq!((root.stats.added, root.stats.removed, root.stats.files), (2, 2, 5));
    // One-sided content is never read.
    assert_eq!(s.progress().files_compared, 1);
}

#[test]
fn type_change() {
    let (ta, tb) = pair(&[("t", "file"), ("u/inner.txt", "i")], &[("t/sub.txt", "s"), ("u", "now a file")]);
    let s = run(ta.path(), tb.path(), CompareOptions::default());
    let t = s.tree();
    assert_eq!(status(&t, "t"), Status::TypeChanged);
    assert_eq!(status(&t, "t/sub.txt"), Status::Added);
    assert_eq!(status(&t, "u"), Status::TypeChanged);
    assert_eq!(status(&t, "u/inner.txt"), Status::Removed);
    let root = t.node(CompareTree::ROOT);
    assert_eq!(root.stats.modified, 2);
    assert_eq!(root.status, Status::Modified);
}

#[test]
fn name_filters() {
    let (ta, tb) = pair(
        &[("keep.txt", "a"), ("x.o", "1"), ("target/big", "1"), ("src/target", "f1")],
        &[("keep.txt", "a"), ("x.o", "2"), ("target/big", "2"), ("src/target", "f2")],
    );
    let filter = NameFilter::new(&["*.o".into(), "target/".into()]).unwrap();
    let s = run(ta.path(), tb.path(), CompareOptions { filter, ..Default::default() });
    let t = s.tree();
    assert!(t.find("x.o").is_none());
    assert!(t.find("target").is_none());
    // "target/" only matches directories.
    assert_eq!(status(&t, "src/target"), Status::Modified);
    assert_eq!(t.node(CompareTree::ROOT).stats.files, 2);
}

#[test]
fn case_insensitive_names() {
    let (ta, tb) = pair(&[("Foo/A.txt", "a"), ("b.TXT", "b")], &[("foo/a.txt", "a"), ("B.txt", "b")]);
    let s = run(ta.path(), tb.path(), CompareOptions { ignore_case_names: true, ..Default::default() });
    let t = s.tree();
    assert_eq!(t.node(CompareTree::ROOT).status, Status::Same);
    let id = t.find("Foo/A.txt").unwrap();
    assert_eq!(t.node(id).status, Status::Same);
    assert_eq!(t.pane_path(id, 0).as_deref(), Some("Foo/A.txt"));
    assert_eq!(t.pane_path(id, 1).as_deref(), Some("foo/a.txt"));
    drop(t);

    let s = run(ta.path(), tb.path(), CompareOptions { detect_renames: false, ..Default::default() });
    let t = s.tree();
    assert_eq!(status(&t, "Foo"), Status::Removed);
    assert_eq!(status(&t, "foo"), Status::Added);
}

fn set_mtime(p: &Path, t: SystemTime) {
    fs::File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
}

#[test]
fn compare_levels() {
    let (ta, tb) = pair(&[("f", "abc"), ("g", "abc"), ("h", "x")], &[("f", "abd"), ("g", "abc"), ("h", "xy")]);
    let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for d in [ta.path(), tb.path()] {
        set_mtime(&d.join("f"), t0);
        set_mtime(&d.join("g"), t0);
    }
    let lvl = |level| run(ta.path(), tb.path(), CompareOptions { level, line_stats: false, ..Default::default() });

    let s = lvl(CompareLevel::Size);
    let t = s.tree();
    assert_eq!(status(&t, "f"), Status::DodgySame);
    assert_eq!(status(&t, "h"), Status::Modified);
    assert_eq!(s.progress().bytes_read, 0);
    drop(t);

    let s = lvl(CompareLevel::SizeMtime { tolerance_ns: 0 });
    let t = s.tree();
    assert_eq!(status(&t, "f"), Status::DodgySame);
    assert_eq!(status(&t, "g"), Status::DodgySame);
    drop(t);

    // Different mtime => content is read.
    set_mtime(&tb.path().join("f"), t0 + Duration::from_secs(5));
    let s = lvl(CompareLevel::SizeMtime { tolerance_ns: 2_000_000_000 });
    let t = s.tree();
    assert_eq!(status(&t, "f"), Status::Modified);
    assert_eq!(status(&t, "g"), Status::DodgySame);
    drop(t);

    let s = lvl(CompareLevel::Content);
    let t = s.tree();
    assert_eq!(status(&t, "f"), Status::Modified);
    assert_eq!(status(&t, "g"), Status::Same);
}

#[test]
fn large_file_streaming_compare() {
    let big: String = (0..200_000).map(|i| format!("line {i}\n")).collect();
    let mut other = big.clone();
    other.replace_range(other.len() - 3..other.len() - 2, "X");
    let (ta, tb) = pair(&[("same", &big), ("diff", &big)], &[("same", &big), ("diff", &other)]);
    let s = run(ta.path(), tb.path(), CompareOptions { line_stats: false, ..Default::default() });
    let t = s.tree();
    assert_eq!(status(&t, "same"), Status::Same);
    assert_eq!(status(&t, "diff"), Status::Modified);
}

#[test]
fn text_filtered_compare() {
    let (ta, tb) = pair(
        &[("eol.txt", "a\nb\n"), ("ws.txt", "a b\n"), ("real.txt", "a\n")],
        &[("eol.txt", "a\r\nb\r\n"), ("ws.txt", "a   b\n"), ("real.txt", "b\n")],
    );
    let text = DiffOptions { ignore_eol: true, whitespace: WhitespaceMode::Change, ..Default::default() };
    let s = run(ta.path(), tb.path(), CompareOptions { text: Some(text), ..Default::default() });
    let t = s.tree();
    assert_eq!(status(&t, "eol.txt"), Status::SameFiltered);
    assert_eq!(status(&t, "ws.txt"), Status::SameFiltered);
    assert_eq!(status(&t, "real.txt"), Status::Modified);
    assert_eq!(t.node(CompareTree::ROOT).stats.modified, 1);
}

#[test]
fn renames_exact_and_similar() {
    let body: String = (0..40).map(|i| format!("fn item_{i}() {{}}\n")).collect();
    let mut edited = body.replace("item_3()", "item_3_changed()");
    edited.push_str("fn extra() {}\n");
    let (ta, tb) = pair(
        &[("old/exact.bin", "exact content here"), ("src/lib.rs", &body), ("gone.txt", "unrelated stuff")],
        &[("new/exact.bin", "exact content here"), ("src/core.rs", &edited), ("fresh.txt", "totally different")],
    );
    let s = run(ta.path(), tb.path(), CompareOptions::default());
    let t = s.tree();
    let exact = t.node(t.find("new/exact.bin").unwrap());
    assert_eq!(exact.status, Status::Renamed);
    assert_eq!(exact.rename_from.as_deref(), Some("old/exact.bin"));
    assert_eq!(exact.similarity, 100);
    assert_eq!(status(&t, "old/exact.bin"), Status::RenamedAway);

    let sim = t.node(t.find("src/core.rs").unwrap());
    assert_eq!(sim.status, Status::Renamed);
    assert_eq!(sim.rename_from.as_deref(), Some("src/lib.rs"));
    assert!((90..100).contains(&sim.similarity), "similarity {}", sim.similarity);
    assert_eq!(status(&t, "src/lib.rs"), Status::RenamedAway);
    let lines = sim.lines.expect("line stats for similar rename");
    assert_eq!((lines.added, lines.removed), (2, 1));

    assert_eq!(status(&t, "gone.txt"), Status::Removed);
    assert_eq!(status(&t, "fresh.txt"), Status::Added);
    let root = t.node(CompareTree::ROOT);
    assert_eq!((root.stats.renamed, root.stats.added, root.stats.removed), (2, 1, 1));
    assert_eq!(status(&t, "src"), Status::Modified);
}

#[test]
fn three_way() {
    let ta = tempfile::tempdir().unwrap();
    let tbase = tempfile::tempdir().unwrap();
    let tc = tempfile::tempdir().unwrap();
    write_tree(ta.path(), &[("same", "s"), ("left_mod", "L"), ("right_mod", "b"), ("both", "1"), ("new_l", "n")]);
    write_tree(tbase.path(), &[("same", "s"), ("left_mod", "b"), ("right_mod", "b"), ("both", "0"), ("del_r", "d")]);
    write_tree(tc.path(), &[("same", "s"), ("left_mod", "b"), ("right_mod", "R"), ("both", "2")]);
    let s = CompareSession::start(
        vec![fs_src(ta.path()), fs_src(tbase.path()), fs_src(tc.path())],
        CompareOptions::default(),
    );
    s.wait();
    let t = s.tree();
    let node = |p| t.node(t.find(p).unwrap());
    assert_eq!(node("same").status, Status::Same);
    assert_eq!((node("left_mod").status, node("left_mod").diff_mask), (Status::Modified, 0b001));
    assert_eq!((node("right_mod").status, node("right_mod").diff_mask), (Status::Modified, 0b100));
    assert_eq!(node("both").diff_mask, 0b101);
    assert_eq!((node("new_l").status, node("new_l").diff_mask), (Status::Added, 0b001));
    assert_eq!((node("del_r").status, node("del_r").diff_mask), (Status::Removed, 0b101));
    let root = t.node(CompareTree::ROOT);
    assert_eq!(root.stats.modified, 3);
    assert_eq!(root.diff_mask, 0b101);
}

#[cfg(unix)]
#[test]
fn symlinks_not_followed() {
    let (ta, tb) = pair(&[("t1", "x"), ("t2", "y")], &[("t1", "x"), ("t2", "y")]);
    std::os::unix::fs::symlink("t1", ta.path().join("l")).unwrap();
    std::os::unix::fs::symlink("t2", tb.path().join("l")).unwrap();
    std::os::unix::fs::symlink("t1", ta.path().join("k")).unwrap();
    std::os::unix::fs::symlink("t1", tb.path().join("k")).unwrap();
    let s = run(ta.path(), tb.path(), CompareOptions::default());
    let t = s.tree();
    assert_eq!(status(&t, "l"), Status::Modified);
    assert_eq!(status(&t, "k"), Status::Same);
    assert_eq!(t.node(t.find("l").unwrap()).entries[0].as_ref().unwrap().kind, EntryKind::Symlink);
}

#[cfg(unix)]
#[test]
fn unreadable_file_is_error() {
    use std::os::unix::fs::PermissionsExt;
    let (ta, tb) = pair(&[("secret", "a"), ("d/x", "1")], &[("secret", "b"), ("d/x", "1")]);
    let p = ta.path().join("secret");
    fs::set_permissions(&p, fs::Permissions::from_mode(0o000)).unwrap();
    fs::set_permissions(ta.path().join("d"), fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(&p).is_ok() {
        // Running as root: permissions are not enforced.
        fs::set_permissions(ta.path().join("d"), fs::Permissions::from_mode(0o755)).unwrap();
        return;
    }
    let s = run(ta.path(), tb.path(), CompareOptions::default());
    let t = s.tree();
    let n = t.node(t.find("secret").unwrap());
    assert_eq!(n.status, Status::Error);
    assert!(n.error.is_some());
    assert_eq!(status(&t, "d"), Status::Error);
    assert_eq!(t.node(CompareTree::ROOT).stats.errors, 2);
    drop(t);
    fs::set_permissions(ta.path().join("d"), fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn refresh_node_recompares() {
    let (ta, tb) = pair(&[("d/f", "one")], &[("d/f", "two")]);
    let s = run(ta.path(), tb.path(), CompareOptions::default());
    let id = s.tree().find("d/f").unwrap();
    assert_eq!(s.tree().node(id).status, Status::Modified);
    fs::write(tb.path().join("d/f"), "one").unwrap();
    s.refresh_node(id);
    s.wait();
    let t = s.tree();
    assert_eq!(t.node(id).status, Status::Same);
    assert_eq!(t.node(CompareTree::ROOT).status, Status::Same);
    assert_eq!(t.node(CompareTree::ROOT).stats.modified, 0);
    assert_eq!(t.node(CompareTree::ROOT).stats.lines_added, 0);
    assert_eq!(t.node(CompareTree::ROOT).diff_mask, 0);
}

// -------------------------------------------------------------------------------------------
// In-memory source with Merkle tree ids (like a git tree).

#[derive(Clone)]
enum MemNode {
    File(Vec<u8>),
    Dir(BTreeMap<String, MemNode>),
}

struct MemSource {
    root: MemNode,
    lists: AtomicUsize,
    delay: Duration,
}

impl MemSource {
    fn new(files: &[(&str, &str)]) -> Self {
        let mut root = BTreeMap::new();
        for (p, c) in files {
            let mut cur = &mut root;
            let parts: Vec<&str> = p.split('/').collect();
            for d in &parts[..parts.len() - 1] {
                let MemNode::Dir(m) = cur.entry(d.to_string()).or_insert_with(|| MemNode::Dir(BTreeMap::new())) else {
                    panic!()
                };
                cur = m;
            }
            cur.insert(parts[parts.len() - 1].to_string(), MemNode::File(c.as_bytes().to_vec()));
        }
        Self { root: MemNode::Dir(root), lists: AtomicUsize::new(0), delay: Duration::ZERO }
    }

    fn get(&self, path: &str) -> Option<&MemNode> {
        let mut cur = &self.root;
        for c in path.split('/').filter(|c| !c.is_empty()) {
            let MemNode::Dir(m) = cur else { return None };
            cur = m.get(c)?;
        }
        Some(cur)
    }
}

fn mem_id(n: &MemNode) -> ContentId {
    let h = match n {
        MemNode::File(d) => xxh(b"f", d),
        MemNode::Dir(m) => {
            let mut buf = Vec::new();
            for (k, v) in m {
                buf.extend_from_slice(k.as_bytes());
                buf.extend_from_slice(mem_id(v).as_slice());
            }
            xxh(b"d", &buf)
        }
    };
    ContentId::from_slice(&h.to_le_bytes())
}

fn xxh(tag: &[u8], d: &[u8]) -> u128 {
    let mut v = tag.to_vec();
    v.extend_from_slice(d);
    // Simple, deterministic 128-bit mix (FNV-1a, twice) – enough for tests.
    let mut a: u64 = 0xcbf29ce484222325;
    let mut b: u64 = 0x84222325cbf29ce4;
    for &x in &v {
        a = (a ^ x as u64).wrapping_mul(0x100000001b3);
        b = (b ^ x as u64).wrapping_mul(0x1000193).rotate_left(5);
    }
    ((a as u128) << 64) | b as u128
}

impl TreeSource for MemSource {
    fn label(&self) -> String {
        "mem".into()
    }
    fn list(&self, dir: &str) -> io::Result<Vec<Entry>> {
        self.lists.fetch_add(1, Ordering::SeqCst);
        if !self.delay.is_zero() {
            std::thread::sleep(self.delay);
        }
        let Some(MemNode::Dir(m)) = self.get(dir) else { return Err(io::ErrorKind::NotFound.into()) };
        Ok(m.iter()
            .map(|(k, v)| Entry {
                name: k.clone(),
                kind: if matches!(v, MemNode::Dir(_)) { EntryKind::Dir } else { EntryKind::File },
                size: None,
                mtime_ns: None,
                id: Some(mem_id(v)),
                mode: 0,
                link_target: None,
            })
            .collect())
    }
    fn read(&self, path: &str) -> io::Result<Vec<u8>> {
        match self.get(path) {
            Some(MemNode::File(d)) => Ok(d.clone()),
            _ => Err(io::ErrorKind::NotFound.into()),
        }
    }
    fn has_tree_ids(&self) -> bool {
        true
    }
}

#[test]
fn lazy_identical_subtrees() {
    let common = [("lib/a/x.rs", "x"), ("lib/a/y.rs", "y"), ("lib/b/z.rs", "z"), ("lib/top.rs", "t")];
    let mut left = common.to_vec();
    left.push(("src/main.rs", "old"));
    let mut right = common.to_vec();
    right.push(("src/main.rs", "new"));
    let a = Arc::new(MemSource::new(&left));
    let b = Arc::new(MemSource::new(&right));
    let s = CompareSession::start(vec![a.clone(), b.clone()], CompareOptions::default());
    s.wait();
    {
        let t = s.tree();
        let lib = t.node(t.find("lib").unwrap());
        assert!(lib.lazy);
        assert_eq!(lib.status, Status::Same);
        assert!(lib.children.is_empty());
        assert_eq!(status(&t, "src/main.rs"), Status::Modified);
        assert_eq!(t.node(CompareTree::ROOT).stats.modified, 1);
    }
    // root + src, in each source.
    assert_eq!(a.lists.load(Ordering::SeqCst), 2);

    let lib = s.tree().find("lib").unwrap();
    s.expand_lazy(lib);
    s.wait();
    let t = s.tree();
    let n = t.node(lib);
    assert!(!n.lazy);
    assert_eq!(n.children.len(), 3);
    let sub = t.node(t.find("lib/a").unwrap());
    assert!(sub.lazy, "subdirectories stay lazy");
    assert_eq!(status(&t, "lib/top.rs"), Status::Same);
    assert_eq!(n.stats.files, 1);
    assert_eq!(t.node(CompareTree::ROOT).status, Status::Modified);
}

#[test]
fn git_tree_vs_plain_dir() {
    // One side with ids and unknown sizes, the other a plain directory: content compare.
    let mem = Arc::new(MemSource::new(&[("a.txt", "same"), ("b.txt", "left")]));
    let td = tempfile::tempdir().unwrap();
    write_tree(td.path(), &[("a.txt", "same"), ("b.txt", "right")]);
    let s = CompareSession::start(vec![mem, fs_src(td.path())], CompareOptions::default());
    s.wait();
    let t = s.tree();
    assert_eq!(status(&t, "a.txt"), Status::Same);
    assert_eq!(status(&t, "b.txt"), Status::Modified);
}

#[test]
fn cancellation() {
    let files: Vec<(String, String)> =
        (0..200).map(|i| (format!("d{}/s{}/f{i}", i % 20, i % 7), format!("c{i}"))).collect();
    let refs: Vec<(&str, &str)> = files.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    let mut a = MemSource::new(&refs);
    a.delay = Duration::from_millis(30);
    let mut b = MemSource::new(&refs[1..]);
    b.delay = Duration::from_millis(30);
    let s = CompareSession::start(vec![Arc::new(a), Arc::new(b)], CompareOptions::default());
    std::thread::sleep(Duration::from_millis(40));
    let t0 = Instant::now();
    s.cancel();
    s.wait();
    assert!(t0.elapsed() < Duration::from_secs(2));
    assert!(s.is_done());
    assert!(s.progress().done);
    assert!(s.is_cancelled());
}

#[test]
fn incremental_versions() {
    let files: Vec<(String, String)> = (0..300).map(|i| (format!("d{}/f{i}", i % 30), format!("{i}"))).collect();
    let refs: Vec<(&str, &str)> = files.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    let (ta, tb) = pair(&refs, &refs);
    let s = CompareSession::start(vec![fs_src(ta.path()), fs_src(tb.path())], CompareOptions::default());
    let v0 = s.version();
    s.wait();
    assert!(s.version() > v0 + 30);
    let t = s.tree();
    assert_eq!(t.node(CompareTree::ROOT).stats.files, 300);
    assert_eq!(t.node(CompareTree::ROOT).status, Status::Same);
    assert_eq!(s.progress().dirs_scanned, 31);
}

#[test]
fn invalid_source_count() {
    let td = tempfile::tempdir().unwrap();
    let s = CompareSession::start(vec![fs_src(td.path())], CompareOptions::default());
    s.wait();
    assert_eq!(s.tree().node(CompareTree::ROOT).status, Status::Error);
}

#[test]
fn missing_root_is_error() {
    let td = tempfile::tempdir().unwrap();
    let s = run(td.path(), &td.path().join("nope"), CompareOptions::default());
    let t = s.tree();
    assert_eq!(t.node(CompareTree::ROOT).status, Status::Error);
    assert!(t.node(CompareTree::ROOT).error.as_deref().unwrap().contains("nope"));
}

/// A scan that ends while other threads read its progress must not deadlock: `progress()`
/// once held the `elapsed` lock while `is_done()` took `phase`, and the end of the last phase
/// takes them the other way round. Fails by timeout instead of hanging.
#[test]
fn progress_while_scans_finish() {
    const SCANS: usize = 300;
    const READERS: usize = 4;
    let a = Arc::new(MemSource::new(&[("d/x.txt", "one\ntwo\n"), ("gone.txt", "old"), ("same.txt", "s")]));
    let b = Arc::new(MemSource::new(&[("d/x.txt", "one\n2\n"), ("new.txt", "new"), ("same.txt", "s")]));
    let (tx, rx) = std::sync::mpsc::channel();
    let started = Instant::now();
    let finished = Arc::new(AtomicUsize::new(0));
    let count = finished.clone();
    std::thread::spawn(move || {
        for _ in 0..SCANS {
            let s = CompareSession::start(vec![a.clone(), b.clone()], CompareOptions::default());
            std::thread::scope(|scope| {
                for _ in 0..READERS {
                    scope.spawn(|| while !s.progress().done && !s.is_done() {});
                }
                s.wait();
            });
            assert_eq!(s.tree().node(CompareTree::ROOT).status, Status::Modified);
            count.fetch_add(1, Ordering::Relaxed);
        }
        let _ = tx.send(());
    });
    match rx.recv_timeout(Duration::from_secs(30)) {
        Ok(()) => {}
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => panic!(
            "deadlock: {} of {SCANS} scans done after {:?}",
            finished.load(Ordering::Relaxed),
            started.elapsed()
        ),
        Err(e) => panic!("scan thread failed: {e}"),
    }
}
