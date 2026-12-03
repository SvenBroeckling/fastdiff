//! Benchmark on a large real tree (ignored by default):
//!
//! ```text
//! cargo test -p fastdiff-tree --release -- --ignored bench --nocapture
//! ```
//!
//! Copies `FASTDIFF_BENCH_SRC` (default `~/.cargo/registry/src`) twice into
//! `FASTDIFF_BENCH_DIR` (default `$TMPDIR/fastdiff-treebench`) with `cp -a --reflink=auto`,
//! modifies a few files in the second copy, times every compare level twice and `diff -rq`,
//! and removes the copies afterwards.
//!
//! With `FASTDIFF_BENCH_LEFT_ORIG=1` the left side is the original source tree (only one copy
//! is made) and before each first run the page cache of the original is evicted with
//! `posix_fadvise(DONTNEED)` (via python3), for cold-ish data reads. Directory and inode
//! caches stay warm; dropping them needs root.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use fastdiff_tree::{CompareLevel, CompareOptions, CompareSession, CompareTree, FsSource, SharedSource};

/// Removes the benchmark directory on drop (also when the test panics).
struct Cleanup(PathBuf);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn cp(from: &Path, to: &Path) {
    let st = Command::new("cp").arg("-a").arg("--reflink=auto").arg(from).arg(to).status().expect("cp");
    assert!(st.success(), "cp failed");
}

/// Up to `n` regular files below `dir`, depth-first in name order.
fn some_files(dir: &Path, n: usize, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        if out.len() >= n {
            return;
        }
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            some_files(&e.path(), n, out);
        } else if ft.is_file() && e.metadata().is_ok_and(|m| m.len() > 100) {
            out.push(e.path());
        }
    }
}

/// Drop the page cache of all files below `dir` (data only) via posix_fadvise.
fn evict(dir: &Path) {
    const SCRIPT: &str = r#"
import os, sys
for r, _, fs in os.walk(sys.argv[1]):
    for f in fs:
        try:
            fd = os.open(os.path.join(r, f), os.O_RDONLY | os.O_NOFOLLOW)
            os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
            os.close(fd)
        except OSError:
            pass
"#;
    let ok = Command::new("python3").arg("-I").arg("-c").arg(SCRIPT).arg(dir).status().is_ok_and(|s| s.success());
    println!("evicted page cache of {}: {ok}", dir.display());
}

fn run_level(a: &Path, b: &Path, level: CompareLevel) -> (Duration, Duration, Duration, String) {
    let sources: Vec<SharedSource> = vec![Arc::new(FsSource::new(a)), Arc::new(FsSource::new(b))];
    let t0 = Instant::now();
    let s = CompareSession::start(sources, CompareOptions { level, ..Default::default() });
    let mut first_rows = None;
    let mut structure = None;
    while !s.is_done() {
        if first_rows.is_none() && !s.tree().node(CompareTree::ROOT).children.is_empty() {
            first_rows = Some(t0.elapsed());
        }
        if structure.is_none() && s.structure_done() {
            structure = Some(t0.elapsed());
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    s.wait();
    let total = t0.elapsed();
    let t = s.tree();
    let st = t.node(CompareTree::ROOT).stats;
    let p = s.progress();
    let summary = format!(
        "files {} modified {} added {} removed {} renamed {} errors {} +{} -{} | dirs {} read {} MiB",
        st.files,
        st.modified,
        st.added,
        st.removed,
        st.renamed,
        st.errors,
        st.lines_added,
        st.lines_removed,
        p.dirs_scanned,
        p.bytes_read >> 20
    );
    (first_rows.unwrap_or(total), structure.unwrap_or(total), total, summary)
}

#[test]
#[ignore]
fn bench_real_tree() {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let src = std::env::var_os("FASTDIFF_BENCH_SRC")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".cargo/registry/src"));
    let dir = std::env::var_os("FASTDIFF_BENCH_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("fastdiff-treebench"));
    assert!(src.is_dir(), "benchmark source {} missing", src.display());
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let _cleanup = Cleanup(dir.clone());
    let left_orig = std::env::var_os("FASTDIFF_BENCH_LEFT_ORIG").is_some();
    let (a, b) = if left_orig { (src.clone(), dir.join("b")) } else { (dir.join("a"), dir.join("b")) };

    let t = Instant::now();
    if !left_orig {
        cp(&src, &a);
    }
    cp(&src, &b);
    println!("copy: {:?}", t.elapsed());

    // A few changes: 5 modified (same size and different size), 1 removed, 1 added.
    let mut files = Vec::new();
    some_files(&b, 7, &mut files);
    for (i, f) in files.iter().take(5).enumerate() {
        let mut data = fs::read(f).unwrap();
        if i % 2 == 0 {
            data[50] ^= 0x20; // same size
        } else {
            data.extend_from_slice(b"\n// appended\n");
        }
        fs::write(f, data).unwrap();
    }
    fs::remove_file(&files[5]).unwrap();
    fs::write(b.join("fastdiff-bench-added.txt"), "a brand new file\n").unwrap();

    let levels = [
        ("Size", CompareLevel::Size),
        ("SizeMtime", CompareLevel::SizeMtime { tolerance_ns: 0 }),
        ("Content", CompareLevel::Content),
    ];
    for (name, level) in levels {
        for run in ["1st", "2nd"] {
            if left_orig && run == "1st" {
                evict(&a);
            }
            let (first, structure, total, summary) = run_level(&a, &b, level);
            println!(
                "{name:<10} {run}: first rows {:>8.1?}  structure {:>8.1?}  total {:>8.1?}  [{summary}]",
                first, structure, total
            );
        }
    }
    for run in ["1st", "2nd"] {
        if left_orig && run == "1st" {
            evict(&a);
        }
        let t = Instant::now();
        let out = Command::new("diff").arg("-rq").arg(&a).arg(&b).output().expect("diff");
        let lines = String::from_utf8_lossy(&out.stdout).lines().count();
        println!("diff -rq   {run}: total {:>8.1?}  [{lines} lines of output]", t.elapsed());
    }
}
