use std::path::{Path, PathBuf};

use fastdiff_annotations::{
    Annotation, Change, Error, Filter, Kind, NewAnnotation, SCHEMA_VERSION, Side, Store, locate,
};

fn note(path: &str, line: u32, body: &str) -> NewAnnotation {
    NewAnnotation {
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
    let s = Store::open_in_memory().unwrap();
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
    let s = Store::open_in_memory().unwrap();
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
    let s = Store::open_in_memory().unwrap();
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
    let store = Store::open_in_memory().unwrap();
    let mut n = NewAnnotation {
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
fn version_1_databases_get_the_step_column() {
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
    let all = store.list(&Filter::default()).unwrap();
    assert_eq!((all.len(), all[0].step), (1, None));
    let _ = std::fs::remove_dir_all(&dir);
}
