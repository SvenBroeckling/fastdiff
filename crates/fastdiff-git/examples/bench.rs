//! Rough timing of the git sources on a real repository.
//!
//! `cargo run --release -p fastdiff-git --example bench -- <repo> [rev]`

use std::path::PathBuf;
use std::time::Instant;

use fastdiff_git::{Repo, Side};
use fastdiff_tree::{EntryKind, SharedSource, TreeSource, join};
use rayon::prelude::*;

#[derive(Default, Debug, Clone, Copy)]
struct Count {
    entries: usize,
    with_id: usize,
}

impl std::ops::Add for Count {
    type Output = Count;
    fn add(self, o: Count) -> Count {
        Count {
            entries: self.entries + o.entries,
            with_id: self.with_id + o.with_id,
        }
    }
}

fn walk_seq(src: &dyn TreeSource, dir: &str) -> Count {
    let mut c = Count::default();
    for e in src.list(dir).expect("list") {
        c.entries += 1;
        c.with_id += usize::from(e.id.is_some());
        if e.kind == EntryKind::Dir {
            c = c + walk_seq(src, &join(dir, &e.name));
        }
    }
    c
}

fn walk_par(src: &SharedSource, dir: &str) -> Count {
    let entries = src.list(dir).expect("list");
    entries
        .par_iter()
        .map(|e| {
            let mut c = Count {
                entries: 1,
                with_id: usize::from(e.id.is_some()),
            };
            if e.kind == EntryKind::Dir {
                c = c + walk_par(src, &join(dir, &e.name));
            }
            c
        })
        .reduce(Count::default, |a, b| a + b)
}

/// Floor for the worktree walk: read_dir + lstat of every entry, nothing else.
fn fs_walk(dir: &std::path::Path) -> usize {
    let mut n = 0;
    for e in std::fs::read_dir(dir).expect("read_dir") {
        let e = e.expect("entry");
        if e.file_name() == ".git" {
            continue;
        }
        let meta = e.metadata().expect("lstat");
        n += 1;
        if meta.is_dir() {
            n += fs_walk(&e.path());
        }
    }
    n
}

/// Run `f`, print how long it took and what `show` makes of the result.
fn time<T>(label: &str, f: impl FnOnce() -> T, show: impl FnOnce(&T) -> String) -> T {
    let t = Instant::now();
    let r = f();
    println!(
        "{label:<40} {:>9.1} ms  {}",
        t.elapsed().as_secs_f64() * 1e3,
        show(&r)
    );
    r
}

fn none<T>(_: &T) -> String {
    String::new()
}

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let path = PathBuf::from(args.next().unwrap_or_else(|| ".".into()));
    let rev = args.next().unwrap_or_else(|| "HEAD".into());
    println!("rayon threads: {}", rayon::current_num_threads());
    let repo = time("discover", || Repo::discover(&path), none)?;

    {
        let shared = gix::ThreadSafeRepository::discover(&path)?;
        time(
            "1000x to_thread_local()",
            || (0..1000).for_each(|_| drop(shared.to_thread_local())),
            none,
        );
        let local = shared.to_thread_local();
        time(
            "open_index() (checksum verified)",
            || local.open_index(),
            none,
        )?;
        let opts = gix::index::decode::Options {
            thread_limit: None,
            min_extension_block_in_bytes_for_threading: 0,
            expected_checksum: None,
            alloc_limit_bytes: None,
        };
        let index = time(
            "index File::at (skip checksum)",
            || gix::index::File::at(local.index_path(), local.object_hash(), true, opts),
            none,
        )?;
        println!("index entries: {}", index.entries().len());
    }

    let show = |c: &Count| format!("{} entries, {} with id", c.entries, c.with_id);
    for round in 0..3 {
        println!("-- round {round}");
        let tree = Side::Rev(rev.clone());
        let src = time("tree: source()", || repo.source(&tree), none)?;
        time("tree: walk sequential", || walk_seq(&*src, ""), show);
        let src = repo.source(&tree)?;
        time("tree: walk rayon", || walk_par(&src, ""), show);

        let src = time(
            "index: source() (load + build)",
            || repo.source(&Side::Index),
            none,
        )?;
        time("index: walk sequential", || walk_seq(&*src, ""), show);
        time("index: walk rayon", || walk_par(&src, ""), show);

        time(
            "fs baseline: read_dir + lstat sequential",
            || fs_walk(&path),
            |n| format!("{n} entries"),
        );
        let src = time("worktree: source()", || repo.source(&Side::Worktree), none)?;
        time("worktree: walk sequential", || walk_seq(&*src, ""), show);
        let src = repo.source(&Side::Worktree)?;
        time("worktree: walk rayon", || walk_par(&src, ""), show);
    }
    Ok(())
}
