use std::path::{Path, PathBuf};

use fastdiff_annotations::review::YOU;
use fastdiff_annotations::{
    Annotation, Change, ComparisonKey, Error, Filter, Kind, NewAnnotation, SCHEMA_VERSION, Side,
    Store, Worktree, locate,
};

/// The comparison `note` puts its notes in; [`reg`] stores it.
fn test_key() -> ComparisonKey {
    ComparisonKey::View("test".into())
}

fn reg(s: &Store) -> String {
    s.comparison(&test_key(), "test").unwrap().id
}

/// An in-memory store with the test comparison.
fn mem() -> Store {
    let s = Store::open_in_memory().unwrap();
    reg(&s);
    s
}

fn note(path: &str, line: u32, body: &str) -> NewAnnotation {
    NewAnnotation {
        comparison: fastdiff_annotations::comparisons::comparison_id(&test_key().to_string()),
        path: PathBuf::from(path),
        line,
        anchor: format!("line {line}"),
        body: body.into(),
        author: "Claude".into(),
        ..Default::default()
    }
}

fn ids(v: &[Annotation]) -> Vec<i64> {
    v.iter().map(|a| a.id).collect()
}

#[test]
fn two_stores_share_one_file() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("sub/dir/annotations.db");
    let a = Store::open(&db).unwrap();
    let b = Store::open(&db).unwrap();
    assert!(db.exists());
    reg(&a);

    let v0 = b.data_version().unwrap();
    let added = a.add(note("/p/x.rs", 3, "from a")).unwrap();
    assert_ne!(b.data_version().unwrap(), v0, "b must notice a's write");
    assert_eq!(b.get(added.id).unwrap().unwrap(), added);

    let va = a.data_version().unwrap();
    b.update(
        added.id,
        Change {
            resolved: Some(true),
            ..Default::default()
        },
    )
    .unwrap();
    assert_ne!(a.data_version().unwrap(), va, "a must notice b's write");
    assert!(a.get(added.id).unwrap().unwrap().resolved);

    // Own writes do not change the own data_version.
    let vb = b.data_version().unwrap();
    b.add(note("/p/y.rs", 1, "from b")).unwrap();
    assert_eq!(b.data_version().unwrap(), vb);
    assert_eq!(
        a.list(&Filter {
            include_resolved: true,
            ..Default::default()
        })
        .unwrap()
        .len(),
        2
    );
}

#[test]
fn store_is_send_and_sync() {
    fn check<T: Send + Sync>() {}
    check::<Store>();
}

#[test]
fn migrates_empty_database() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("empty.db");
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        let v: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, 0);
    }
    let store = Store::open(&db).unwrap();
    reg(&store);
    store.add(note("/p/x.rs", 1, "hi")).unwrap();
    drop(store);
    let conn = rusqlite::Connection::open(&db).unwrap();
    let v: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(v, SCHEMA_VERSION);
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    // Opening again leaves the data alone.
    let store = Store::open(&db).unwrap();
    assert_eq!(store.list(&Filter::default()).unwrap().len(), 1);
}

#[test]
fn add_normalizes_and_validates() {
    let s = mem();
    let a = s
        .add(NewAnnotation {
            side: Some(Side::Old),
            end_line: Some(7),
            kind: Kind::Issue,
            topic: Some("review".into()),
            ..note("/p/./src/../lib.rs", 5, "body")
        })
        .unwrap();
    assert_eq!(a.path, Path::new("/p/lib.rs"));
    assert_eq!((a.line, a.end_line), (5, 7));
    assert_eq!(a.side, Some(Side::Old));
    assert!(a.shows_on(Side::Old) && !a.shows_on(Side::New));
    assert_eq!(a.kind, Kind::Issue);
    assert!(!a.resolved);
    assert!(a.created > 0 && a.created == a.updated);

    let b = s.add(note("/p/lib.rs", 1, "x")).unwrap();
    assert_eq!(b.kind, Kind::Note);
    assert_eq!(b.end_line, 1);
    assert!(b.shows_on(Side::Old) && b.shows_on(Side::New));

    assert!(matches!(
        s.add(note("/p/a", 0, "x")),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        s.add(NewAnnotation {
            end_line: Some(2),
            ..note("/p/a", 3, "x")
        }),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        s.add(note("/p/a", 1, "  ")),
        Err(Error::Invalid(_))
    ));

    assert_eq!("Question".parse::<Kind>().unwrap(), Kind::Question);
    assert!("bogus".parse::<Kind>().is_err());
    let json = serde_json::to_value(&a).unwrap();
    assert_eq!(json["kind"], "issue");
    assert_eq!(json["side"], "old");
}

#[test]
fn list_filters() {
    let s = mem();
    let a1 = s
        .add(note("/a/b/x.rs", 10, "Fix the Ünicode handling"))
        .unwrap();
    let a2 = s.add(note("/a/b/x.rs", 2, "explain this")).unwrap();
    let a3 = s
        .add(NewAnnotation {
            topic: Some("t1".into()),
            ..note("/a/b/deep/y.rs", 1, "deep")
        })
        .unwrap();
    let a4 = s
        .add(NewAnnotation {
            author: "you".into(),
            topic: Some("t1".into()),
            ..note("/a/bc/z.rs", 1, "sibling dir")
        })
        .unwrap();
    let a5 = s.add(note("/a/b/x.rs", 5, "done")).unwrap();
    s.update(
        a5.id,
        Change {
            resolved: Some(true),
            ..Default::default()
        },
    )
    .unwrap();

    let all = |f: Filter| ids(&s.list(&f).unwrap());

    // Ordered by path, line, id; resolved hidden by default.
    assert_eq!(all(Filter::default()), vec![a3.id, a2.id, a1.id, a4.id]);
    assert_eq!(
        all(Filter {
            include_resolved: true,
            ..Default::default()
        }),
        vec![a3.id, a2.id, a5.id, a1.id, a4.id]
    );
    assert_eq!(
        all(Filter {
            path: Some("/a/b/x.rs".into()),
            ..Default::default()
        }),
        vec![a2.id, a1.id]
    );
    assert_eq!(
        all(Filter {
            under: Some("/a/b".into()),
            ..Default::default()
        }),
        vec![a3.id, a2.id, a1.id]
    );
    assert_eq!(
        all(Filter {
            under: Some("/a/b/".into()),
            ..Default::default()
        }),
        vec![a3.id, a2.id, a1.id]
    );
    assert_eq!(
        all(Filter {
            under: Some("/a".into()),
            ..Default::default()
        })
        .len(),
        4
    );
    assert_eq!(
        all(Filter {
            topic: Some("t1".into()),
            ..Default::default()
        }),
        vec![a3.id, a4.id]
    );
    assert_eq!(
        all(Filter {
            author: Some("you".into()),
            ..Default::default()
        }),
        vec![a4.id]
    );
    assert_eq!(
        all(Filter {
            text: Some("üNICODE".into()),
            ..Default::default()
        }),
        vec![a1.id]
    );
    assert_eq!(
        all(Filter {
            text: Some("DONE".into()),
            ..Default::default()
        }),
        Vec::<i64>::new()
    );
    assert_eq!(
        all(Filter {
            text: Some("DONE".into()),
            include_resolved: true,
            ..Default::default()
        }),
        vec![a5.id]
    );
    assert_eq!(
        all(Filter {
            limit: Some(2),
            ..Default::default()
        }),
        vec![a3.id, a2.id]
    );
    assert_eq!(
        all(Filter {
            topic: Some("t1".into()),
            under: Some("/a/b".into()),
            ..Default::default()
        }),
        vec![a3.id]
    );

    // for_paths returns resolved notes too.
    let shown = s
        .for_paths(&[Path::new("/a/b/x.rs"), Path::new("/a/bc/z.rs")])
        .unwrap();
    assert_eq!(ids(&shown), vec![a2.id, a5.id, a1.id, a4.id]);
    assert!(s.for_paths(&[]).unwrap().is_empty());

    let counts = s.counts_under(Path::new("/a/b")).unwrap();
    assert_eq!(counts.len(), 2);
    assert_eq!(counts[Path::new("/a/b/x.rs")], 2);
    assert_eq!(counts[Path::new("/a/b/deep/y.rs")], 1);
}

#[test]
fn update_and_delete() {
    let s = mem();
    let a = s
        .add(NewAnnotation {
            end_line: Some(12),
            ..note("/p/x.rs", 10, "old")
        })
        .unwrap();

    let u = s
        .update(
            a.id,
            Change {
                body: Some("new".into()),
                kind: Some(Kind::Suggestion),
                line: Some(20),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(u.body, "new");
    assert_eq!(u.kind, Kind::Suggestion);
    assert_eq!((u.line, u.end_line), (20, 22), "range keeps its length");
    assert!(u.updated >= a.updated);
    assert_eq!(s.get(a.id).unwrap().unwrap(), u);

    let u = s
        .update(
            a.id,
            Change {
                end_line: Some(20),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!((u.line, u.end_line), (20, 20));
    assert!(matches!(
        s.update(
            a.id,
            Change {
                end_line: Some(19),
                ..Default::default()
            }
        ),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        s.update(999, Change::default()),
        Err(Error::NotFound(999))
    ));

    assert!(s.delete(a.id).unwrap());
    assert!(!s.delete(a.id).unwrap());
    assert!(s.get(a.id).unwrap().is_none());

    for i in 1..=3 {
        s.add(NewAnnotation {
            topic: Some("mine".into()),
            ..note("/p/x.rs", i, "m")
        })
        .unwrap();
    }
    let other = s.add(note("/p/x.rs", 9, "keep")).unwrap();
    let r = s
        .add(NewAnnotation {
            topic: Some("mine".into()),
            ..note("/p/y.rs", 1, "r")
        })
        .unwrap();
    s.update(
        r.id,
        Change {
            resolved: Some(true),
            ..Default::default()
        },
    )
    .unwrap();

    let f = Filter {
        topic: Some("mine".into()),
        ..Default::default()
    };
    assert_eq!(
        s.delete_where(&Filter {
            limit: Some(1),
            ..f.clone()
        })
        .unwrap(),
        1
    );
    assert_eq!(
        s.delete_where(&f).unwrap(),
        2,
        "resolved ones stay without include_resolved"
    );
    assert_eq!(
        s.delete_where(&Filter {
            include_resolved: true,
            ..f
        })
        .unwrap(),
        1
    );
    let left = s
        .list(&Filter {
            include_resolved: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(ids(&left), vec![other.id]);
}

fn located(
    anchor: &str,
    line: u32,
    end_line: u32,
    lines: &[&str],
) -> fastdiff_annotations::Located {
    let a = Annotation {
        id: 1,
        comparison: "c-000000".into(),
        path: "/p".into(),
        side: None,
        line,
        end_line,
        anchor: anchor.into(),
        body: "b".into(),
        kind: Kind::Note,
        author: "x".into(),
        topic: None,
        created: 0,
        updated: 0,
        resolved: false,
        step: None,
    };
    locate(
        &a,
        |i| lines.get(i as usize).map(|s| s.to_string()),
        lines.len() as u32,
    )
}

#[test]
fn locate_cases() {
    let file: Vec<String> = (1..=10).map(|i| format!("line {i}")).collect();
    let lines: Vec<&str> = file.iter().map(String::as_str).collect();

    // Same place.
    let l = located("line 4", 4, 4, &lines);
    assert_eq!((l.line, l.end_line, l.stale), (4, 4, false));

    // Three lines inserted above: found 3 lines further down.
    let mut moved = vec!["new a", "new b", "new c"];
    moved.extend(&lines);
    let l = located("line 4", 4, 4, &moved);
    assert_eq!((l.line, l.end_line, l.stale), (7, 7, false));

    // Multi-line range keeps its length.
    let l = located("line 4", 4, 6, &moved);
    assert_eq!((l.line, l.end_line, l.stale), (7, 9, false));

    // Gone: stale at the stored line.
    let l = located("vanished", 4, 5, &lines);
    assert_eq!((l.line, l.end_line, l.stale), (4, 5, true));

    // Stale beyond the end: clamped.
    let l = located("vanished", 40, 42, &lines);
    assert_eq!((l.line, l.end_line, l.stale), (10, 10, true));

    // Empty anchor: stored line, not stale.
    let l = located("", 4, 5, &moved);
    assert_eq!((l.line, l.end_line, l.stale), (4, 5, false));

    // Far away (beyond ±200) is still found.
    let mut far: Vec<String> = (0..500).map(|i| format!("filler {i}")).collect();
    far.push("target".into());
    let far: Vec<&str> = far.iter().map(String::as_str).collect();
    let l = located("target", 2, 2, &far);
    assert_eq!((l.line, l.stale), (501, false));

    // Nearest match wins; CRLF ignored.
    let dup = ["x", "anchor\r\n", "y", "z", "q", "anchor"];
    let l = located("anchor", 5, 5, &dup);
    assert_eq!(l.line, 6);

    // Empty file.
    let l = located("a", 3, 4, &[]);
    assert_eq!((l.line, l.end_line, l.stale), (1, 1, true));
}

#[test]
fn tour_steps() {
    let store = mem();
    let mut n = NewAnnotation {
        comparison: reg(&store),
        path: std::env::temp_dir().join("tour.rs"),
        line: 3,
        body: "first".into(),
        author: "agent".into(),
        topic: Some("tour".into()),
        step: Some(1),
        ..Default::default()
    };
    let a = store.add(n.clone()).unwrap();
    assert_eq!(a.step, Some(1));
    n.step = None;
    n.body = "loose".into();
    assert_eq!(store.add(n).unwrap().step, None);
    let b = store.update(a.id, Change { step: Some(4), ..Default::default() }).unwrap();
    assert_eq!(b.step, Some(4));
    let c = store.update(a.id, Change { step: Some(0), ..Default::default() }).unwrap();
    assert_eq!(c.step, None, "0 takes the note out of the tour");
}

#[test]
fn version_1_databases_lose_their_notes() {
    let dir = std::env::temp_dir().join(format!("fd-ann-v1-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("annotations.db");
    let _ = std::fs::remove_file(&path);
    {
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute_batch(
            "CREATE TABLE annotations (id INTEGER PRIMARY KEY, path TEXT NOT NULL, side TEXT,
               line INTEGER NOT NULL, end_line INTEGER NOT NULL, anchor TEXT NOT NULL DEFAULT '',
               body TEXT NOT NULL, kind TEXT NOT NULL DEFAULT 'note', author TEXT NOT NULL, topic TEXT,
               created INTEGER NOT NULL, updated INTEGER NOT NULL, resolved INTEGER NOT NULL DEFAULT 0);
             INSERT INTO annotations (path, line, end_line, body, author, created, updated)
               VALUES ('/x.rs', 1, 1, 'old', 'me', 0, 0);
             PRAGMA user_version = 1;",
        )
        .unwrap();
    }
    let store = Store::open(&path).unwrap();
    let all = store.list(&Filter { include_resolved: true, ..Default::default() }).unwrap();
    assert!(all.is_empty(), "notes without a comparison are deleted");
    store.add(NewAnnotation { step: Some(2), ..note("/x.rs", 1, "new") }).unwrap_err();
    reg(&store);
    let a = store.add(NewAnnotation { step: Some(2), ..note("/x.rs", 1, "new") }).unwrap();
    assert_eq!(a.step, Some(2));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn scoped_by_comparison() {
    let s = mem();
    let a = reg(&s);
    let b = s.comparison(&ComparisonKey::View("other".into()), "other").unwrap().id;
    assert_ne!(a, b);
    let in_b = |n: NewAnnotation| NewAnnotation { comparison: b.clone(), ..n };
    assert!(matches!(s.add(NewAnnotation { comparison: String::new(), ..note("/p/x.rs", 1, "x") }), Err(Error::Invalid(_))));
    assert!(matches!(s.add(NewAnnotation { comparison: "c-nothere".into(), ..note("/p/x.rs", 1, "x") }), Err(Error::Invalid(_))));

    let a1 = s.add(note("/p/x.rs", 1, "a1")).unwrap();
    let a2 = s.add(NewAnnotation { author: YOU.into(), topic: Some("t".into()), ..note("/p/x.rs", 2, "a2") }).unwrap();
    let a3 = s.add(NewAnnotation { topic: Some("t".into()), ..note("/p/sub/y.rs", 1, "a3") }).unwrap();
    let b1 = s.add(in_b(note("/p/x.rs", 1, "b1"))).unwrap();
    let b2 = s.add(in_b(NewAnnotation { topic: Some("t".into()), ..note("/p/x.rs", 5, "b2") })).unwrap();
    assert_eq!(a1.comparison, a);
    assert_eq!(b1.comparison, b);

    // Readers: scoped and unscoped.
    let x = [Path::new("/p/x.rs")];
    assert_eq!(ids(&s.for_paths_in(&a, &x).unwrap()), vec![a1.id, a2.id]);
    assert_eq!(ids(&s.for_paths_in(&b, &x).unwrap()), vec![b1.id, b2.id]);
    assert_eq!(s.for_paths(&x).unwrap().len(), 4);
    let counts = s.counts_under_in(&a, Path::new("/p")).unwrap();
    assert_eq!((counts[Path::new("/p/x.rs")], counts[Path::new("/p/sub/y.rs")]), (2, 1));
    assert_eq!(s.counts_under_in(&b, Path::new("/p")).unwrap()[Path::new("/p/x.rs")], 2);
    assert_eq!(s.counts_under(Path::new("/p")).unwrap()[Path::new("/p/x.rs")], 4);
    let of = |c: &str| Filter { comparison: Some(c.into()), include_resolved: true, ..Default::default() };
    assert_eq!(ids(&s.list(&of(&a)).unwrap()), vec![a3.id, a1.id, a2.id]);

    // Resolve by topic within a comparison, then only the resolved ones.
    let topic_a = Filter { topic: Some("t".into()), ..of(&a) };
    assert_eq!(s.resolve_where(&topic_a).unwrap(), 2);
    assert_eq!(s.resolve_where(&topic_a).unwrap(), 0, "resolved notes stay as they are");
    assert!(s.get(a2.id).unwrap().unwrap().resolved && !s.get(b2.id).unwrap().unwrap().resolved);
    let resolved = Filter { only_resolved: true, ..of(&a) };
    assert_eq!(ids(&s.list(&resolved).unwrap()), vec![a3.id, a2.id]);
    assert_eq!(s.counts_under_in(&a, Path::new("/p")).unwrap().len(), 1, "resolved notes are not counted");

    // Delete by author, by resolved, by comparison.
    assert_eq!(s.delete_where(&Filter { author: Some(YOU.into()), ..of(&a) }).unwrap(), 1);
    assert_eq!(s.delete_where(&resolved).unwrap(), 1);
    assert_eq!(ids(&s.list(&of(&a)).unwrap()), vec![a1.id]);
    assert_eq!(s.resolve_where(&of(&b)).unwrap(), 2);
    assert_eq!(s.delete_where(&of(&b)).unwrap(), 2);
    assert!(s.list(&of(&b)).unwrap().is_empty());
    assert_eq!(ids(&s.list(&Filter { include_resolved: true, ..Default::default() }).unwrap()), vec![a1.id]);
}

/// A schema 3 database: notes without comparison, review sessions keyed by the comparison as
/// typed.
#[test]
fn version_3_databases_lose_notes_and_rekey_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("annotations.db");
    // A linked worktree on `feat`.
    let wt = dir.path().join("wt");
    let wt_git = dir.path().join("repo/.git/worktrees/wt");
    std::fs::create_dir_all(&wt).unwrap();
    std::fs::create_dir_all(&wt_git).unwrap();
    std::fs::write(wt.join(".git"), format!("gitdir: {}\n", wt_git.display())).unwrap();
    std::fs::write(wt_git.join("HEAD"), "ref: refs/heads/feat\n").unwrap();
    drop(Store::open(&db).unwrap());
    {
        let c = rusqlite::Connection::open(&db).unwrap();
        let sessions = [
            (format!("git:/r/.git|{}|uncommitted", wt.display()), "wt", 1),
            ("git:/r/.git|/gone|uncommitted".to_string(), "gone", 2),
            ("git:/r/.git|main feat".to_string(), "old range", 3),
            ("git:/r/.git|main..feat".to_string(), "new range", 4),
            ("git:/r/.git|main..HEAD".to_string(), "head", 5),
            ("paths:/a|/b".to_string(), "paths", 6),
        ];
        c.execute_batch(
            "DROP TABLE annotations; DROP TABLE comparisons;
             CREATE TABLE annotations (id INTEGER PRIMARY KEY, path TEXT NOT NULL, side TEXT,
               line INTEGER NOT NULL, end_line INTEGER NOT NULL, anchor TEXT NOT NULL DEFAULT '',
               body TEXT NOT NULL, kind TEXT NOT NULL DEFAULT 'note', author TEXT NOT NULL, topic TEXT,
               created INTEGER NOT NULL, updated INTEGER NOT NULL, resolved INTEGER NOT NULL DEFAULT 0,
               step INTEGER);
             INSERT INTO annotations (path, line, end_line, body, author, created, updated)
               VALUES ('/x.rs', 1, 1, 'old', 'me', 0, 0), ('/y.rs', 2, 2, 'mine', 'you', 0, 0);
             PRAGMA user_version = 3;",
        )
        .unwrap();
        for (i, (key, label, updated)) in sessions.iter().enumerate() {
            let id = i as i64 + 1;
            c.execute("INSERT INTO review_sessions (id, key, label, created, updated) VALUES (?1, ?2, ?3, 0, ?4)", rusqlite::params![id, key, label, updated]).unwrap();
            c.execute("INSERT INTO review_lines (session, reader, hash, first, last) VALUES (?1, 'you', 7, 0, 0)", [id]).unwrap();
        }
    }
    let s = Store::open(&db).unwrap();
    assert!(s.list(&Filter { include_resolved: true, ..Default::default() }).unwrap().is_empty(), "no notes left");
    let label = |k: ComparisonKey| s.find_review_session(&k).unwrap().map(|x| x.label);
    let git = |revs: &str, worktree| ComparisonKey::Git { common: "/r/.git".into(), revs: revs.into(), worktree };
    let here = Worktree { path: wt.clone(), head: "feat".into() };
    assert_eq!(label(git("uncommitted", Some(here))).as_deref(), Some("wt"), "follows the checked-out branch");
    assert_eq!(label(git("main..feat", None)).as_deref(), Some("new range"), "the newer of two sessions");
    assert_eq!(label(ComparisonKey::Paths(vec!["/a".into(), "/b".into()])).as_deref(), Some("paths"));
    let kept = s.review_sessions().unwrap();
    assert_eq!(kept.len(), 3, "{kept:?}");
    for k in &kept {
        assert!(s.comparison_by_id(&k.comparison).unwrap().is_some(), "{k:?}");
        assert_eq!(s.review_lines(k.id, YOU).unwrap().len(), 1, "coverage stays");
    }
    let c = rusqlite::Connection::open(&db).unwrap();
    let lines: i64 = c.query_row("SELECT count(*) FROM review_lines", [], |r| r.get(0)).unwrap();
    assert_eq!(lines, 3, "dropped sessions take their coverage along");
    let v: i64 = c.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
    assert_eq!(v, SCHEMA_VERSION);
    assert_eq!(s.comparisons().unwrap().len(), 3);
}

/// An older fastdiff still running on a migrated database writes sessions under old keys:
/// the next open moves them to their comparison, into the session the comparison has.
#[test]
fn legacy_sessions_written_later_are_adopted() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("annotations.db");
    let s = Store::open(&db).unwrap();
    let range = ComparisonKey::Git { common: "/r/.git".into(), revs: "main..feat".into(), worktree: None };
    let current = s.review_session(&range, "main..feat").unwrap();
    s.add_review_credit(current.id, YOU, &[fastdiff_annotations::review::Credit { hash: 1, credit: 1.0, cost: 1.0, seconds: 1.0 }]).unwrap();
    {
        let c = rusqlite::Connection::open(&db).unwrap();
        for (key, hash) in [("git:/r/.git|main..feat", 2), ("git:/r/.git|main..other", 3), ("git:/r/.git|main..HEAD", 4)] {
            c.execute("INSERT INTO review_sessions (key, label, created, updated) VALUES (?1, 'old', 0, 5)", [key]).unwrap();
            let id = c.last_insert_rowid();
            c.execute("INSERT INTO review_lines (session, reader, hash, read, first, last) VALUES (?1, 'you', ?2, 1, 0, 0)", [id, hash]).unwrap();
        }
    }
    drop(s);
    let s = Store::open(&db).unwrap();
    let merged = s.find_review_session(&range).unwrap().unwrap();
    assert_eq!(merged.id, current.id, "the comparison keeps its session");
    let mut hashes: Vec<u64> = s.review_lines(merged.id, YOU).unwrap().into_keys().collect();
    hashes.sort();
    assert_eq!(hashes, [1, 2], "the old session's coverage moved in");
    let other = ComparisonKey::Git { common: "/r/.git".into(), revs: "main..other".into(), worktree: None };
    assert!(s.find_review_session(&other).unwrap().is_some(), "a new comparison gets the old session");
    assert_eq!(s.review_sessions().unwrap().len(), 3, "main..HEAD can't be mapped and stays for the old fastdiff");
    assert_eq!(s.review_summaries().unwrap().len(), 2, "but is not listed");
}

/// A schema 4 database: readers of single agent connections merge into one per agent and
/// project when it opens, and so do those an older fastdiff writes later.
#[test]
fn connection_readers_merge_on_open() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("annotations.db");
    let s = Store::open(&db).unwrap();
    let git = ComparisonKey::Git { common: "/w/fastdiff/.git".into(), revs: "main..x".into(), worktree: None };
    let folders = ComparisonKey::Paths(vec!["/w/notes/a".into(), "/w/notes/b".into()]);
    let (g, f) = (s.review_session(&git, "main..x").unwrap().id, s.review_session(&folders, "a b").unwrap().id);
    drop(s);
    let old_readers = |sessions: &[(i64, &str, u64)], version: Option<i64>| {
        let c = rusqlite::Connection::open(&db).unwrap();
        for (session, reader, hash) in sessions {
            c.execute(
                "INSERT INTO review_lines (session, reader, hash, credit, read, seconds, first, last) VALUES (?1, ?2, ?3, 1, 1, 2, 0, 0)",
                rusqlite::params![session, reader, *hash as i64],
            )
            .unwrap();
        }
        if let Some(v) = version {
            c.pragma_update(None, "user_version", v).unwrap();
        }
    };
    old_readers(&[(g, "claude-code (3f2a9c1b)", 1), (g, "claude-code (77aa0b12)", 2), (f, "claude-code (3f2a9c1b)", 1), (g, "you", 1)], Some(4));
    {
        let c = rusqlite::Connection::open(&db).unwrap();
        c.execute("INSERT INTO review_guides (session, author, body, updated) VALUES (?1, 'claude-code', '{}', 0)", [g]).unwrap();
    }
    let s = Store::open(&db).unwrap();
    let c = rusqlite::Connection::open(&db).unwrap();
    let v: i64 = c.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
    assert_eq!(v, SCHEMA_VERSION);
    assert_eq!(s.review_readers(g).unwrap(), ["claude-code (fastdiff)", "you"]);
    assert_eq!(s.review_lines(g, "claude-code (fastdiff)").unwrap().len(), 2);
    assert_eq!(s.review_readers(f).unwrap(), ["claude-code (notes)"], "outside git: the folder of the compared paths");
    assert_eq!(s.review_guides(g).unwrap()[0].0, "claude-code (fastdiff)", "the client's guide moves along");
    drop(s);
    // An older fastdiff writes another one on the migrated database.
    old_readers(&[(g, "claude-code (0b0b0b0b)", 3)], None);
    let s = Store::open(&db).unwrap();
    assert_eq!(s.review_readers(g).unwrap(), ["claude-code (fastdiff)", "you"]);
    assert_eq!(s.review_lines(g, "claude-code (fastdiff)").unwrap().len(), 3);
}
