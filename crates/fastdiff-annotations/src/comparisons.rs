//! Comparisons: one stable id per comparison, the scope of annotations and review sessions.
//!
//! The app builds a [`ComparisonKey`] from what the user compares (the repository, the
//! revisions with `HEAD` resolved, for working tree compares the worktree and its checked-out
//! branch), and [`Store::comparison`] gives it a short id (`c-1a2b3c`) that stays the same for
//! the same key.

use std::fmt;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::Result;
use crate::store::{Store, now};

/// The working tree side of a comparison: which worktree, and what is checked out there.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Worktree {
    /// Absolute, normalized.
    pub path: PathBuf,
    /// The checked-out branch (`feature`), or the commit id when detached.
    pub head: String,
}

/// What identifies a comparison. Two compares with the same key share their notes and review.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ComparisonKey {
    /// A git comparison. `common` is the repository's shared directory, so all its worktrees
    /// share committed compares; `revs` comes from [`git_revs`].
    Git {
        common: PathBuf,
        revs: String,
        worktree: Option<Worktree>,
    },
    /// Files or folders: their absolute paths.
    Paths(Vec<PathBuf>),
    /// A view without an origin, by name.
    View(String),
}

impl ComparisonKey {
    /// The repository (shared git directory) of a git comparison.
    pub fn repo(&self) -> Option<&Path> {
        match self {
            ComparisonKey::Git { common, .. } => Some(common),
            _ => None,
        }
    }
}

impl fmt::Display for ComparisonKey {
    /// The stored form: `git:<common>|<revs>[|wt:<worktree>@<head>]`, `paths:<a>|<b>` or
    /// `view:<name>`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ComparisonKey::Git {
                common,
                revs,
                worktree,
            } => {
                write!(f, "git:{}|{revs}", common.display())?;
                if let Some(w) = worktree {
                    write!(f, "|wt:{}@{}", w.path.display(), w.head)?;
                }
                Ok(())
            }
            ComparisonKey::Paths(paths) => {
                f.write_str("paths:")?;
                for (i, p) in paths.iter().enumerate() {
                    if i > 0 {
                        f.write_str("|")?;
                    }
                    write!(f, "{}", p.display())?;
                }
                Ok(())
            }
            ComparisonKey::View(name) => write!(f, "view:{name}"),
        }
    }
}

/// The revisions of a git comparison as stored in its key, and whether the working tree (or
/// the index) is a side, which makes the worktree part of the key.
///
/// `paths` are the revisions as typed. Two revisions become `a..b`, `HEAD` (also `@`, an empty
/// side of a range, and `HEAD~n`/`HEAD^`) becomes `head`, the checked-out branch, other names
/// stay as they are. No revision: `uncommitted`, `cached`: `staged`. Returns `None` when a side
/// is `HEAD` and `head` is not known.
pub fn git_revs(paths: &[String], cached: bool, head: Option<&str>) -> Option<(String, bool)> {
    let side = |s: &str| -> Option<String> {
        let s = s.trim();
        if s.is_empty() || s == "HEAD" || s == "@" {
            return head.map(str::to_string);
        }
        for h in ["HEAD", "@"] {
            if let Some(rest) = s.strip_prefix(h).filter(|r| r.starts_with(['~', '^'])) {
                return head.map(|h| format!("{h}{rest}"));
            }
        }
        Some(s.to_string())
    };
    if cached {
        return Some(("staged".into(), true));
    }
    match paths {
        [] => Some(("uncommitted".into(), true)),
        [one] => {
            if let Some((a, b)) = one.split_once("...") {
                Some((format!("{}...{}", side(a)?, side(b)?), false))
            } else if let Some((a, b)) = one.split_once("..") {
                Some((format!("{}..{}", side(a)?, side(b)?), false))
            } else {
                Some((side(one)?, true))
            }
        }
        [a, b] => Some((format!("{}..{}", side(a)?, side(b)?), false)),
        more => Some((more.join(" "), false)),
    }
}

/// A stored comparison.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comparison {
    /// `c-` and 6 hex digits (more only after a collision).
    pub id: String,
    /// [`ComparisonKey`] in its stored form.
    pub key: String,
    /// The comparison as the user last typed it, for display.
    pub label: String,
    /// The repository (shared git directory), for git comparisons.
    pub repo: Option<PathBuf>,
    /// Unix seconds.
    pub created: i64,
    /// Unix seconds.
    pub last_used: i64,
}

pub(crate) fn create_table(tx: &Transaction) -> rusqlite::Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS comparisons (
            id        TEXT PRIMARY KEY,
            key       TEXT NOT NULL UNIQUE,
            label     TEXT NOT NULL,
            repo      TEXT,
            created   INTEGER NOT NULL,
            last_used INTEGER NOT NULL
        );",
    )
}

const COLUMNS: &str = "id, key, label, repo, created, last_used";

fn from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Comparison> {
    Ok(Comparison {
        id: r.get(0)?,
        key: r.get(1)?,
        label: r.get(2)?,
        repo: r.get::<_, Option<String>>(3)?.map(PathBuf::from),
        created: r.get(4)?,
        last_used: r.get(5)?,
    })
}

/// 64-bit FNV-1a: stable across Rust versions and platforms, unlike `DefaultHasher`.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// The hash of a key for its id: FNV-1a, then the finaliser of MurmurHash3. FNV-1a alone
/// barely changes its top bits for keys that differ in their last bytes (`main..a` and
/// `main..b` gave `c-2d29b7` and `c-2d29b4`); the finaliser spreads every bit over all of them.
/// Ids already stored keep their value: they are looked up by key, never computed again.
fn key_hash(key: &str) -> u64 {
    let mut h = fnv1a(key.as_bytes());
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^= h >> 33;
    h = h.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    h ^ (h >> 33)
}

/// The id a key gets when it is free: `c-` and the first 6 hex digits of its hash.
pub fn comparison_id(key: &str) -> String {
    format!("c-{:06x}", key_hash(key) >> 40)
}

/// The comparison stored under `key`, or a new one. A known comparison gets `label` and
/// `last_used` updated; a new one gets [`comparison_id`], or a longer id if another key has it.
pub(crate) fn register(
    conn: &Connection,
    key: &str,
    label: &str,
    repo: Option<&Path>,
    created: i64,
    used: i64,
) -> rusqlite::Result<Comparison> {
    let found = conn
        .query_row(
            &format!("SELECT {COLUMNS} FROM comparisons WHERE key = ?1"),
            [key],
            from_row,
        )
        .optional()?;
    if let Some(mut c) = found {
        conn.execute(
            "UPDATE comparisons SET label = ?2, last_used = max(last_used, ?3) WHERE id = ?1",
            params![c.id, label, used],
        )?;
        c.label = label.to_string();
        c.last_used = c.last_used.max(used);
        return Ok(c);
    }
    let hash = format!("{:016x}", key_hash(key));
    let taken = |id: &str| -> rusqlite::Result<bool> {
        conn.prepare_cached("SELECT 1 FROM comparisons WHERE id = ?1")?
            .exists([id])
    };
    let mut id = None;
    for len in 6..=16 {
        let c = format!("c-{}", &hash[..len]);
        if !taken(&c)? {
            id = Some(c);
            break;
        }
    }
    let id = match id {
        Some(id) => id,
        // Every prefix of a 64-bit hash taken: count on.
        None => {
            let mut n = 2;
            while taken(&format!("c-{hash}-{n}"))? {
                n += 1;
            }
            format!("c-{hash}-{n}")
        }
    };
    let repo = repo.map(|r| r.to_string_lossy().into_owned());
    conn.execute(
        "INSERT INTO comparisons (id, key, label, repo, created, last_used) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![id, key, label, repo, created, used],
    )?;
    Ok(Comparison {
        id,
        key: key.to_string(),
        label: label.to_string(),
        repo: repo.map(PathBuf::from),
        created,
        last_used: used,
    })
}

pub(crate) fn find(conn: &Connection, key: &str) -> rusqlite::Result<Option<Comparison>> {
    conn.prepare_cached(&format!("SELECT {COLUMNS} FROM comparisons WHERE key = ?1"))?
        .query_row([key], from_row)
        .optional()
}

impl Store {
    /// The comparison of `key`, created if new. Marks it used now and stores `label`.
    pub fn comparison(&self, key: &ComparisonKey, label: &str) -> Result<Comparison> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let t = now();
        let c = register(&tx, &key.to_string(), label, key.repo(), t, t)?;
        tx.commit()?;
        Ok(c)
    }

    /// The comparison of `key`, if it was ever registered. Writes nothing.
    pub fn find_comparison(&self, key: &ComparisonKey) -> Result<Option<Comparison>> {
        Ok(find(&self.conn(), &key.to_string())?)
    }

    pub fn comparison_by_id(&self, id: &str) -> Result<Option<Comparison>> {
        let conn = self.conn();
        let mut st =
            conn.prepare_cached(&format!("SELECT {COLUMNS} FROM comparisons WHERE id = ?1"))?;
        Ok(st.query_row([id], from_row).optional()?)
    }

    /// All comparisons, the most recently used first.
    pub fn comparisons(&self) -> Result<Vec<Comparison>> {
        let conn = self.conn();
        let mut st = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM comparisons ORDER BY last_used DESC, id"
        ))?;
        Ok(st
            .query_map([], from_row)?
            .collect::<rusqlite::Result<_>>()?)
    }
}

/// Schema version 4: the `comparisons` table, annotations with a required comparison (all
/// existing notes are deleted), review sessions keyed by comparison id.
pub(crate) fn migrate_v4(tx: &Transaction) -> rusqlite::Result<()> {
    create_table(tx)?;
    tx.execute_batch(
        "DROP TABLE IF EXISTS annotations;
        CREATE TABLE annotations (
            id         INTEGER PRIMARY KEY,
            comparison TEXT NOT NULL REFERENCES comparisons(id) ON DELETE CASCADE,
            path       TEXT NOT NULL,
            side       TEXT,
            line       INTEGER NOT NULL,
            end_line   INTEGER NOT NULL,
            anchor     TEXT NOT NULL DEFAULT '',
            body       TEXT NOT NULL,
            kind       TEXT NOT NULL DEFAULT 'note',
            author     TEXT NOT NULL,
            topic      TEXT,
            created    INTEGER NOT NULL,
            updated    INTEGER NOT NULL,
            resolved   INTEGER NOT NULL DEFAULT 0,
            step       INTEGER
        );
        CREATE INDEX annotations_comparison ON annotations(comparison, path);
        CREATE INDEX annotations_path ON annotations(path);
        CREATE INDEX annotations_topic ON annotations(topic);",
    )?;
    adopt_legacy_sessions(tx, true)
}

/// Review sessions keyed by the comparison as typed (schema 3, or an older fastdiff still
/// running on this database) move to their comparison id. When the comparison has a session
/// already, or two old keys meet in one, coverage, confirmations, flags and guides go into the
/// newest session and the others are deleted. Sessions whose key can't be mapped are deleted
/// with `drop_unmappable` (the migration), else left alone: an older fastdiff may still work
/// on them, and [`Store::review_summaries`] does not list them.
pub(crate) fn adopt_legacy_sessions(conn: &Connection, drop_unmappable: bool) -> rusqlite::Result<()> {
    let sessions: Vec<(i64, String, String, i64, i64)> = conn
        .prepare(
            "SELECT id, key, label, created, updated FROM review_sessions
             WHERE key NOT IN (SELECT id FROM comparisons) ORDER BY updated DESC, id DESC",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, key, label, created, updated) in sessions {
        let Some(k) = legacy_key(&key) else {
            if drop_unmappable {
                crate::review::delete_session(conn, id)?;
            }
            continue;
        };
        let cid = register(conn, &k.to_string(), &label, k.repo(), created, updated)?.id;
        match crate::review::session_of(conn, &cid)? {
            Some(into) => {
                crate::review::merge_session(conn, id, into.id)?;
                crate::review::delete_session(conn, id)?;
            }
            None => {
                conn.execute("UPDATE review_sessions SET key = ?2 WHERE id = ?1", params![id, cid])?;
            }
        }
    }
    Ok(())
}

/// The new key of a review session key from schema 3 (`git:<common>|[<worktree>|]<revs>[
/// --cached]`, `paths:…`, `view:…`). A worktree compare gets the branch checked out there now;
/// `None` when that can't be read or the key can't be parsed.
fn legacy_key(old: &str) -> Option<ComparisonKey> {
    if let Some(name) = old.strip_prefix("view:") {
        return Some(ComparisonKey::View(name.to_string()));
    }
    if let Some(paths) = old.strip_prefix("paths:") {
        return Some(ComparisonKey::Paths(
            paths.split('|').map(PathBuf::from).collect(),
        ));
    }
    let rest = old.strip_prefix("git:")?;
    let parts: Vec<&str> = rest.split('|').collect();
    let (common, wt, shown) = match parts[..] {
        [c, s] => (c, None, s),
        [c, w, s] => (c, Some(w), s),
        _ => return None,
    };
    let (shown, cached) = match shown.strip_suffix(" --cached") {
        Some(s) => (s, true),
        None => (shown, false),
    };
    let revs: Vec<String> = if shown == "uncommitted" {
        Vec::new()
    } else {
        shown.split(' ').map(str::to_string).collect()
    };
    let head = wt.and_then(|w| read_head(Path::new(w)));
    let (revs, on_worktree) = git_revs(&revs, cached, head.as_deref())?;
    let worktree = match (on_worktree, wt) {
        (false, _) => None,
        (true, Some(w)) => Some(Worktree {
            path: PathBuf::from(w),
            head: head?,
        }),
        (true, None) => return None,
    };
    Some(ComparisonKey::Git {
        common: PathBuf::from(common),
        revs,
        worktree,
    })
}

/// What a worktree has checked out, read from its `HEAD` file: the branch name, or the commit
/// id when detached.
pub(crate) fn read_head(worktree: &Path) -> Option<String> {
    let dot_git = worktree.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else {
        let text = std::fs::read_to_string(&dot_git).ok()?;
        let dir = PathBuf::from(text.trim().strip_prefix("gitdir:")?.trim());
        if dir.is_absolute() {
            dir
        } else {
            worktree.join(dir)
        }
    };
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    match head.strip_prefix("ref:") {
        Some(r) => {
            let r = r.trim();
            Some(r.strip_prefix("refs/heads/").unwrap_or(r).to_string())
        }
        None if !head.is_empty() && head.chars().all(|c| c.is_ascii_hexdigit()) => {
            Some(head.to_string())
        }
        None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn revs(p: &[&str], head: Option<&str>) -> Option<(String, bool)> {
        git_revs(
            &p.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            false,
            head,
        )
    }

    #[test]
    fn revisions_are_normalized() {
        let h = Some("feat");
        assert_eq!(
            revs(&["main..feat"], None),
            Some(("main..feat".into(), false))
        );
        assert_eq!(
            revs(&["main", "feat"], None),
            Some(("main..feat".into(), false)),
            "two revisions are a range"
        );
        assert_eq!(
            revs(&["main.."], h),
            Some(("main..feat".into(), false)),
            "the empty side is the branch"
        );
        assert_eq!(revs(&["main..HEAD"], h), Some(("main..feat".into(), false)));
        assert_eq!(revs(&["main...@"], h), Some(("main...feat".into(), false)));
        assert_eq!(
            revs(&["HEAD~2"], h),
            Some(("feat~2".into(), true)),
            "one revision against the working tree"
        );
        assert_eq!(revs(&["main..HEAD"], None), None, "HEAD unknown");
        assert_eq!(revs(&["main"], None), Some(("main".into(), true)));
        assert_eq!(revs(&[], None), Some(("uncommitted".into(), true)));
        assert_eq!(git_revs(&[], true, None), Some(("staged".into(), true)));
    }

    #[test]
    fn keys_and_ids() {
        let wt = |head: &str| ComparisonKey::Git {
            common: "/r/.git".into(),
            revs: "uncommitted".into(),
            worktree: Some(Worktree {
                path: "/r".into(),
                head: head.into(),
            }),
        };
        assert_eq!(wt("a").to_string(), "git:/r/.git|uncommitted|wt:/r@a");
        assert_ne!(
            comparison_id(&wt("a").to_string()),
            comparison_id(&wt("b").to_string())
        );
        assert_eq!(
            ComparisonKey::Paths(vec!["/a".into(), "/b".into()]).to_string(),
            "paths:/a|/b"
        );
        let id = comparison_id("x");
        assert!(id.starts_with("c-") && id.len() == 8, "{id}");
        assert_eq!(id, comparison_id("x"), "stable");
        assert_eq!(comparison_id("view:one"), "c-737e3d", "the same in every build");
        // Keys that differ in their last byte get ids that differ throughout.
        let git = |r: &str| comparison_id(&format!("git:/r/.git|main..{r}"));
        let (a, b) = (git("a"), git("b"));
        assert!(a[2..].chars().zip(b[2..].chars()).filter(|(x, y)| x != y).count() >= 3, "{a} {b}");
    }

    #[test]
    fn register_finds_and_avoids_collisions() {
        let s = Store::open_in_memory().unwrap();
        let k = ComparisonKey::View("one".into());
        assert!(s.find_comparison(&k).unwrap().is_none());
        let a = s.comparison(&k, "One").unwrap();
        assert_eq!(a.id, comparison_id("view:one"));
        let again = s.comparison(&k, "One again").unwrap();
        assert_eq!(again.id, a.id);
        assert_eq!(again.label, "One again");
        assert_eq!(
            s.comparison_by_id(&a.id).unwrap().unwrap().label,
            "One again"
        );
        // Another key whose short id is taken gets a longer one.
        let conn = s.conn();
        conn.execute(
            "UPDATE comparisons SET id = ?1 WHERE id = ?2",
            params![comparison_id("view:two"), a.id],
        )
        .unwrap();
        let b = register(&conn, "view:two", "Two", None, 1, 1).unwrap();
        drop(conn);
        assert_eq!(b.id.len(), 9, "{}", b.id);
        assert!(b.id.starts_with(&comparison_id("view:two")));
        let g = s
            .comparison(
                &ComparisonKey::Git {
                    common: "/r/.git".into(),
                    revs: "a..b".into(),
                    worktree: None,
                },
                "a..b",
            )
            .unwrap();
        assert_eq!(g.repo.as_deref(), Some(Path::new("/r/.git")));
        assert_eq!(s.comparisons().unwrap().len(), 3);
    }

    #[test]
    fn reads_head_of_worktrees() {
        let d = tempfile::tempdir().unwrap();
        let main = d.path().join("main");
        std::fs::create_dir_all(main.join(".git/worktrees/wt")).unwrap();
        std::fs::write(main.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        let wt = d.path().join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(
            wt.join(".git"),
            format!("gitdir: {}\n", main.join(".git/worktrees/wt").display()),
        )
        .unwrap();
        std::fs::write(
            main.join(".git/worktrees/wt/HEAD"),
            "0123abcd0123abcd0123abcd0123abcd0123abcd\n",
        )
        .unwrap();
        assert_eq!(read_head(&main).as_deref(), Some("main"));
        assert_eq!(
            read_head(&wt).as_deref(),
            Some("0123abcd0123abcd0123abcd0123abcd0123abcd")
        );
        assert_eq!(read_head(&d.path().join("nothing")), None);
    }
}
