//! Review state in the same database: sessions per comparison, what each reader has read,
//! confirmed units, the reader's flags, rounds (snapshots), agent guides and pinboards.
//!
//! A session belongs to a comparison ([`crate::comparisons`]), not to commit ids (a branch
//! moves): the app builds the comparison's key from the repository, the revisions and, for
//! working tree compares, the checked-out branch. Line and unit identities are the hashes from
//! `fastdiff-review`, so state survives line shifts and rebases.

use std::collections::{HashMap, HashSet};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::comparisons::{self, ComparisonKey};
use crate::Result;
use crate::store::{Store, now};

/// The human reader in the window.
pub const YOU: &str = "you";

pub(crate) fn create_tables(tx: &Transaction) -> rusqlite::Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS review_sessions (
            id      INTEGER PRIMARY KEY,
            key     TEXT NOT NULL UNIQUE,
            label   TEXT NOT NULL,
            mode    INTEGER NOT NULL DEFAULT 0,
            speed   TEXT,
            created INTEGER NOT NULL,
            updated INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS review_lines (
            session INTEGER NOT NULL REFERENCES review_sessions(id) ON DELETE CASCADE,
            reader  TEXT NOT NULL,
            hash    INTEGER NOT NULL,
            credit  REAL NOT NULL DEFAULT 0,
            read    INTEGER NOT NULL DEFAULT 0,
            seconds REAL NOT NULL DEFAULT 0,
            first   INTEGER NOT NULL,
            last    INTEGER NOT NULL,
            PRIMARY KEY (session, reader, hash)
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS review_units (
            session INTEGER NOT NULL REFERENCES review_sessions(id) ON DELETE CASCADE,
            hash    INTEGER NOT NULL,
            at      INTEGER NOT NULL,
            PRIMARY KEY (session, hash)
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS review_flags (
            session INTEGER NOT NULL REFERENCES review_sessions(id) ON DELETE CASCADE,
            hash    INTEGER NOT NULL,
            kind    TEXT NOT NULL,
            path    TEXT NOT NULL,
            side    TEXT NOT NULL,
            line    INTEGER NOT NULL,
            at      INTEGER NOT NULL,
            PRIMARY KEY (session, hash, kind)
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS review_rounds (
            session  INTEGER NOT NULL REFERENCES review_sessions(id) ON DELETE CASCADE,
            round    INTEGER NOT NULL,
            finished INTEGER NOT NULL,
            at       INTEGER NOT NULL,
            info     TEXT NOT NULL DEFAULT '{}',
            PRIMARY KEY (session, round)
        );
        CREATE TABLE IF NOT EXISTS review_round_lines (
            session INTEGER NOT NULL,
            round   INTEGER NOT NULL,
            hash    INTEGER NOT NULL,
            PRIMARY KEY (session, round, hash),
            FOREIGN KEY (session, round) REFERENCES review_rounds(session, round) ON DELETE CASCADE
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS review_guides (
            session INTEGER NOT NULL REFERENCES review_sessions(id) ON DELETE CASCADE,
            author  TEXT NOT NULL,
            body    TEXT NOT NULL,
            updated INTEGER NOT NULL,
            PRIMARY KEY (session, author)
        );
        CREATE TABLE IF NOT EXISTS review_pinboards (
            id      INTEGER PRIMARY KEY,
            session INTEGER NOT NULL REFERENCES review_sessions(id) ON DELETE CASCADE,
            name    TEXT NOT NULL,
            body    TEXT NOT NULL,
            updated INTEGER NOT NULL,
            UNIQUE (session, name)
        );",
    )
}

/// A review session: one comparison.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Session {
    pub id: i64,
    /// Id of the comparison ([`crate::Comparison`]).
    pub comparison: String,
    /// The comparison as the user typed it, for display (`main..feature (hadicontrol)`).
    pub label: String,
    /// Review mode is on for this comparison.
    pub mode: bool,
    /// Reading speed preset name, if set for this comparison.
    pub speed: Option<String>,
    pub created: i64,
    pub updated: i64,
}

/// A stored review for lists ([`Store::review_summaries`]).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    pub session: Session,
    /// The comparison's label.
    pub label: String,
    /// Unix seconds: when the comparison or the review was last used.
    pub last_used: i64,
    /// Lines you have read.
    pub read_by_you: usize,
    /// Units you confirmed.
    pub confirmed: usize,
    pub flags: usize,
    /// The other readers (agents), sorted.
    pub readers: Vec<String>,
}

/// What a reader has of one line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LineState {
    pub credit: f32,
    pub read: bool,
    pub seconds: f32,
}

/// A reader's flag on a line: `?` unclear, `!` concern. A mark for the reader, not a message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Flag {
    /// Line hash.
    pub hash: u64,
    /// `?` or `!`.
    pub kind: String,
    /// Path in the comparison and line (0-based) where it was set; a hint, the hash is the
    /// identity.
    pub path: String,
    pub side: String,
    pub line: u32,
    pub at: i64,
}

/// A finished or automatic snapshot.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Round {
    pub round: i64,
    /// Finished with Review › Finish Round (else an automatic snapshot on close).
    pub finished: bool,
    pub at: i64,
    /// Free JSON from the app (commit ids, options).
    pub info: String,
}

/// Credit for one line.
#[derive(Clone, Copy, Debug)]
pub struct Credit {
    pub hash: u64,
    pub credit: f32,
    /// The line's cost: it is read once its credit reaches this.
    pub cost: f32,
    pub seconds: f32,
}

fn h(v: u64) -> i64 {
    v as i64
}

impl Store {
    /// The session of the comparison `key`, created with `label` if new (the comparison too).
    pub fn review_session(&self, key: &ComparisonKey, label: &str) -> Result<Session> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let t = now();
        let c = comparisons::register(&tx, &key.to_string(), label, key.repo(), t, t)?;
        tx.execute(
            "INSERT INTO review_sessions (key, label, created, updated) VALUES (?1, ?2, ?3, ?3)
             ON CONFLICT(key) DO UPDATE SET label = excluded.label",
            params![c.id, label, t],
        )?;
        let s = session_of(&tx, &c.id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        tx.commit()?;
        Ok(s)
    }

    /// The session of the comparison `key`, if there is one. Writes nothing.
    pub fn find_review_session(&self, key: &ComparisonKey) -> Result<Option<Session>> {
        let conn = self.conn();
        match comparisons::find(&conn, &key.to_string())? {
            Some(c) => Ok(session_of(&conn, &c.id)?),
            None => Ok(None),
        }
    }

    /// The session of a comparison by its id, if there is one.
    pub fn review_session_of(&self, comparison: &str) -> Result<Option<Session>> {
        Ok(session_of(&self.conn(), comparison)?)
    }

    /// All sessions, the most recent first.
    pub fn review_sessions(&self) -> Result<Vec<Session>> {
        let conn = self.conn();
        let mut st = conn.prepare("SELECT id, key, label, mode, speed, created, updated FROM review_sessions ORDER BY updated DESC")?;
        Ok(st.query_map([], session_row)?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_review_mode(&self, session: i64, on: bool) -> Result<()> {
        self.conn().execute("UPDATE review_sessions SET mode = ?2, updated = ?3 WHERE id = ?1", params![session, on, now()])?;
        Ok(())
    }

    pub fn set_review_speed(&self, session: i64, speed: Option<&str>) -> Result<()> {
        self.conn().execute("UPDATE review_sessions SET speed = ?2 WHERE id = ?1", params![session, speed])?;
        Ok(())
    }

    /// What `reader` has of every line of the session.
    pub fn review_lines(&self, session: i64, reader: &str) -> Result<HashMap<u64, LineState>> {
        let conn = self.conn();
        let mut st = conn.prepare_cached("SELECT hash, credit, read, seconds FROM review_lines WHERE session = ?1 AND reader = ?2")?;
        let rows = st.query_map(params![session, reader], |r| {
            Ok((r.get::<_, i64>(0)? as u64, LineState { credit: r.get::<_, f64>(1)? as f32, read: r.get(2)?, seconds: r.get::<_, f64>(3)? as f32 }))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The readers of a session (the human is `YOU`).
    pub fn review_readers(&self, session: i64) -> Result<Vec<String>> {
        let conn = self.conn();
        let mut st = conn.prepare("SELECT DISTINCT reader FROM review_lines WHERE session = ?1 ORDER BY reader")?;
        Ok(st.query_map([session], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    }

    /// Add credit; a line becomes read once its credit reaches its cost, and stays read.
    pub fn add_review_credit(&self, session: i64, reader: &str, credits: &[Credit]) -> Result<()> {
        if credits.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let t = now();
        {
            let mut st = tx.prepare_cached(
                "INSERT INTO review_lines (session, reader, hash, credit, read, seconds, first, last)
                 VALUES (?1, ?2, ?3, ?4, ?4 >= ?5 * 0.999, ?6, ?7, ?7)
                 ON CONFLICT(session, reader, hash) DO UPDATE SET
                    credit = credit + excluded.credit,
                    read = read OR (credit + excluded.credit >= ?5 * 0.999),
                    seconds = seconds + excluded.seconds,
                    last = excluded.last",
            )?;
            for c in credits {
                st.execute(params![session, reader, h(c.hash), c.credit as f64, c.cost as f64, c.seconds as f64, t])?;
            }
        }
        tx.execute("UPDATE review_sessions SET updated = ?2 WHERE id = ?1", params![session, t])?;
        tx.commit()?;
        Ok(())
    }

    /// Mark lines as read without reading ("mark the rest as read").
    pub fn mark_review_read(&self, session: i64, reader: &str, lines: &[(u64, f32)]) -> Result<()> {
        let credits: Vec<Credit> = lines.iter().map(|&(hash, cost)| Credit { hash, credit: cost, cost, seconds: 0.0 }).collect();
        self.add_review_credit(session, reader, &credits)
    }

    /// Forget what `reader` (None: everyone) has read, and the human's confirmations. Flags,
    /// rounds, guides and pinboards stay.
    pub fn clear_review_coverage(&self, session: i64, reader: Option<&str>) -> Result<()> {
        let conn = self.conn();
        match reader {
            Some(r) => conn.execute("DELETE FROM review_lines WHERE session = ?1 AND reader = ?2", params![session, r])?,
            None => conn.execute("DELETE FROM review_lines WHERE session = ?1", [session])?,
        };
        if reader.is_none_or(|r| r == YOU) {
            conn.execute("DELETE FROM review_units WHERE session = ?1", [session])?;
        }
        Ok(())
    }

    /// Reset the counters: what every reader (agents too) has read, the confirmations and the
    /// flags. Rounds, guides, pinboards and review mode stay.
    pub fn reset_review(&self, session: i64) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        for t in ["review_lines", "review_units", "review_flags"] {
            tx.execute(&format!("DELETE FROM {t} WHERE session = ?1"), [session])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// What is stored for each review, the most recently used first. Sessions without a known
    /// comparison (an older fastdiff may still write them) are left out.
    pub fn review_summaries(&self) -> Result<Vec<Summary>> {
        let conn = self.conn();
        let mut st = conn.prepare(
            "SELECT s.id, s.key, s.label, s.mode, s.speed, s.created, s.updated, c.label, max(c.last_used, s.updated),
                (SELECT count(*) FROM review_lines l WHERE l.session = s.id AND l.reader = ?1 AND l.read),
                (SELECT count(*) FROM review_units u WHERE u.session = s.id),
                (SELECT count(*) FROM review_flags f WHERE f.session = s.id),
                (SELECT group_concat(reader, char(10)) FROM (SELECT DISTINCT reader FROM review_lines l
                    WHERE l.session = s.id AND l.reader <> ?1 ORDER BY reader))
             FROM review_sessions s JOIN comparisons c ON c.id = s.key
             ORDER BY 9 DESC, s.id DESC",
        )?;
        let rows = st.query_map([YOU], |r| {
            let readers: Option<String> = r.get(12)?;
            Ok(Summary {
                session: session_row(r)?,
                label: r.get(7)?,
                last_used: r.get(8)?,
                read_by_you: r.get::<_, i64>(9)? as usize,
                confirmed: r.get::<_, i64>(10)? as usize,
                flags: r.get::<_, i64>(11)? as usize,
                readers: readers.map(|s| s.split('\n').map(str::to_string).collect()).unwrap_or_default(),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Delete the whole session: coverage, flags, rounds, guides, pinboards.
    pub fn discard_review(&self, session: i64) -> Result<()> {
        Ok(delete_session(&self.conn(), session)?)
    }

    pub fn set_unit_confirmed(&self, session: i64, unit: u64, on: bool) -> Result<()> {
        let conn = self.conn();
        if on {
            conn.execute("INSERT OR REPLACE INTO review_units (session, hash, at) VALUES (?1, ?2, ?3)", params![session, h(unit), now()])?;
        } else {
            conn.execute("DELETE FROM review_units WHERE session = ?1 AND hash = ?2", params![session, h(unit)])?;
        }
        Ok(())
    }

    pub fn confirmed_units(&self, session: i64) -> Result<HashSet<u64>> {
        let conn = self.conn();
        let mut st = conn.prepare_cached("SELECT hash FROM review_units WHERE session = ?1")?;
        Ok(st.query_map([session], |r| Ok(r.get::<_, i64>(0)? as u64))?.collect::<rusqlite::Result<_>>()?)
    }

    /// Set or remove a flag.
    pub fn set_review_flag(&self, session: i64, flag: &Flag, on: bool) -> Result<()> {
        let conn = self.conn();
        if on {
            conn.execute(
                "INSERT OR REPLACE INTO review_flags (session, hash, kind, path, side, line, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![session, h(flag.hash), flag.kind, flag.path, flag.side, flag.line, now()],
            )?;
        } else {
            conn.execute("DELETE FROM review_flags WHERE session = ?1 AND hash = ?2 AND kind = ?3", params![session, h(flag.hash), flag.kind])?;
        }
        Ok(())
    }

    pub fn review_flags(&self, session: i64) -> Result<Vec<Flag>> {
        let conn = self.conn();
        let mut st = conn.prepare_cached("SELECT hash, kind, path, side, line, at FROM review_flags WHERE session = ?1 ORDER BY path, line")?;
        Ok(st
            .query_map([session], |r| {
                Ok(Flag { hash: r.get::<_, i64>(0)? as u64, kind: r.get(1)?, path: r.get(2)?, side: r.get(3)?, line: r.get(4)?, at: r.get(5)? })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Store a snapshot of the comparison's changed lines. `finished`: the reader finished the
    /// round; else an automatic snapshot, which replaces the previous automatic one.
    pub fn snapshot_review(&self, session: i64, finished: bool, info: &str, lines: &[u64]) -> Result<Round> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let last: Option<(i64, bool)> =
            tx.query_row("SELECT round, finished FROM review_rounds WHERE session = ?1 ORDER BY round DESC LIMIT 1", [session], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        let round = match last {
            Some((r, false)) => {
                tx.execute("DELETE FROM review_round_lines WHERE session = ?1 AND round = ?2", params![session, r])?;
                tx.execute("DELETE FROM review_rounds WHERE session = ?1 AND round = ?2", params![session, r])?;
                r
            }
            Some((r, true)) => r + 1,
            None => 1,
        };
        let t = now();
        tx.execute("INSERT INTO review_rounds (session, round, finished, at, info) VALUES (?1, ?2, ?3, ?4, ?5)", params![session, round, finished, t, info])?;
        {
            let mut st = tx.prepare_cached("INSERT OR IGNORE INTO review_round_lines (session, round, hash) VALUES (?1, ?2, ?3)")?;
            for &l in lines {
                st.execute(params![session, round, h(l)])?;
            }
        }
        tx.commit()?;
        Ok(Round { round, finished, at: t, info: info.to_string() })
    }

    /// Rounds of a session, oldest first.
    pub fn review_rounds(&self, session: i64) -> Result<Vec<Round>> {
        let conn = self.conn();
        let mut st = conn.prepare("SELECT round, finished, at, info FROM review_rounds WHERE session = ?1 ORDER BY round")?;
        Ok(st
            .query_map([session], |r| Ok(Round { round: r.get(0)?, finished: r.get(1)?, at: r.get(2)?, info: r.get(3)? }))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// The changed lines of a round's snapshot.
    pub fn review_round_lines(&self, session: i64, round: i64) -> Result<HashSet<u64>> {
        let conn = self.conn();
        let mut st = conn.prepare_cached("SELECT hash FROM review_round_lines WHERE session = ?1 AND round = ?2")?;
        Ok(st.query_map(params![session, round], |r| Ok(r.get::<_, i64>(0)? as u64))?.collect::<rusqlite::Result<_>>()?)
    }

    /// Set (or replace) an agent's guide for the session; `body` is JSON.
    pub fn set_review_guide(&self, session: i64, author: &str, body: &str) -> Result<()> {
        self.conn().execute(
            "INSERT OR REPLACE INTO review_guides (session, author, body, updated) VALUES (?1, ?2, ?3, ?4)",
            params![session, author, body, now()],
        )?;
        Ok(())
    }

    /// Guides of the session: (author, JSON body, updated), newest first.
    pub fn review_guides(&self, session: i64) -> Result<Vec<(String, String, i64)>> {
        let conn = self.conn();
        let mut st = conn.prepare("SELECT author, body, updated FROM review_guides WHERE session = ?1 ORDER BY updated DESC")?;
        Ok(st.query_map([session], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn delete_review_guide(&self, session: i64, author: &str) -> Result<()> {
        self.conn().execute("DELETE FROM review_guides WHERE session = ?1 AND author = ?2", params![session, author])?;
        Ok(())
    }

    /// Save a pinboard (JSON list of excerpts) under `name`.
    pub fn save_pinboard(&self, session: i64, name: &str, body: &str) -> Result<()> {
        self.conn().execute(
            "INSERT INTO review_pinboards (session, name, body, updated) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(session, name) DO UPDATE SET body = excluded.body, updated = excluded.updated",
            params![session, name, body, now()],
        )?;
        Ok(())
    }

    /// Pinboards of the session: (name, JSON body).
    pub fn pinboards(&self, session: i64) -> Result<Vec<(String, String)>> {
        let conn = self.conn();
        let mut st = conn.prepare("SELECT name, body FROM review_pinboards WHERE session = ?1 ORDER BY updated DESC")?;
        Ok(st.query_map([session], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn delete_pinboard(&self, session: i64, name: &str) -> Result<()> {
        self.conn().execute("DELETE FROM review_pinboards WHERE session = ?1 AND name = ?2", params![session, name])?;
        Ok(())
    }
}

pub(crate) fn delete_session(conn: &Connection, session: i64) -> rusqlite::Result<()> {
    for t in ["review_round_lines", "review_rounds", "review_lines", "review_units", "review_flags", "review_guides", "review_pinboards"] {
        conn.execute(&format!("DELETE FROM {t} WHERE session = ?1"), [session])?;
    }
    conn.execute("DELETE FROM review_sessions WHERE id = ?1", [session])?;
    Ok(())
}

/// Copy what `from` has into `into` (coverage, confirmations, flags, guides); what `into` has
/// already stays. Rounds and pinboards are not copied.
pub(crate) fn merge_session(conn: &Connection, from: i64, into: i64) -> rusqlite::Result<()> {
    conn.execute_batch(&format!(
        "INSERT OR IGNORE INTO review_lines (session, reader, hash, credit, read, seconds, first, last)
           SELECT {into}, reader, hash, credit, read, seconds, first, last FROM review_lines WHERE session = {from};
         INSERT OR IGNORE INTO review_units (session, hash, at) SELECT {into}, hash, at FROM review_units WHERE session = {from};
         INSERT OR IGNORE INTO review_flags (session, hash, kind, path, side, line, at)
           SELECT {into}, hash, kind, path, side, line, at FROM review_flags WHERE session = {from};
         INSERT OR IGNORE INTO review_guides (session, author, body, updated)
           SELECT {into}, author, body, updated FROM review_guides WHERE session = {from};"
    ))
}

/// Before schema 5, every connection of an agent was a reader of its own,
/// `claude-code (3f2a9c1b)` (the client's name and 8 hex digits of the session), and its guide
/// was stored under the client's name. Now an agent reads and writes as its client's name and
/// project, `claude-code (fastdiff)`. The coverage of those readers is merged into that name, and
/// their client's guides move there. The project is the folder of the comparison's repository,
/// else the folder holding the compared paths (an agent outside git is named after its folder),
/// else just the client's name. Runs on every open: a search of the reader names, and nothing
/// more without such readers.
pub(crate) fn merge_connection_readers(conn: &Connection) -> rusqlite::Result<()> {
    let rows: Vec<(i64, String, Option<String>, Option<String>)> = conn
        .prepare(
            "SELECT DISTINCT l.session, l.reader, c.repo, c.key FROM review_lines l
             JOIN review_sessions s ON s.id = l.session LEFT JOIN comparisons c ON c.id = s.key
             WHERE l.reader GLOB '* ([0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f])'",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if rows.is_empty() {
        return Ok(());
    }
    let new_name = |client: &str, repo: &Option<String>, key: &Option<String>| {
        let project = match (repo, key) {
            (Some(r), _) => Some(crate::paths::project_name(std::path::Path::new(r))),
            (None, Some(k)) => k.strip_prefix("paths:").and_then(|p| paths_folder(p.split('|'))),
            _ => None,
        };
        match project {
            Some(p) => format!("{client} ({p})"),
            None => client.to_string(),
        }
    };
    // The sessions with such readers, and their clients: only there a guide under the client's
    // name is theirs.
    let mut clients = HashSet::new();
    for (session, reader, repo, key) in &rows {
        let Some(client) = connection_reader(reader) else { continue };
        clients.insert((*session, client.to_string()));
        let to = new_name(client, repo, key);
        conn.execute(
            "INSERT INTO review_lines (session, reader, hash, credit, read, seconds, first, last)
               SELECT session, ?3, hash, credit, read, seconds, first, last FROM review_lines
               WHERE session = ?1 AND reader = ?2 AND true
             ON CONFLICT (session, reader, hash) DO UPDATE SET
               credit = max(credit, excluded.credit), read = max(read, excluded.read),
               seconds = seconds + excluded.seconds, first = min(first, excluded.first),
               last = max(last, excluded.last)",
            params![session, reader, to],
        )?;
        conn.execute("DELETE FROM review_lines WHERE session = ?1 AND reader = ?2", params![session, reader])?;
    }
    // Guides of those clients: a guide already under the new name is newer and stays.
    let guides: Vec<(i64, String, Option<String>, Option<String>)> = conn
        .prepare(
            "SELECT g.session, g.author, c.repo, c.key FROM review_guides g
             JOIN review_sessions s ON s.id = g.session LEFT JOIN comparisons c ON c.id = s.key",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (session, author, repo, key) in guides {
        let to = new_name(&author, &repo, &key);
        if !clients.contains(&(session, author.clone())) || to == author {
            continue;
        }
        conn.execute("UPDATE OR IGNORE review_guides SET author = ?3 WHERE session = ?1 AND author = ?2", params![session, author, to])?;
        conn.execute("DELETE FROM review_guides WHERE session = ?1 AND author = ?2", params![session, author])?;
    }
    Ok(())
}

/// The name of the folder that holds all `paths` (their deepest common folder; for one path, the
/// one it is in). None at the root.
fn paths_folder<'a>(paths: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut common: Option<std::path::PathBuf> = None;
    for p in paths.map(std::path::Path::new) {
        common = Some(match common {
            None => p.parent()?.to_path_buf(),
            Some(c) => c.ancestors().find(|a| p.starts_with(a))?.to_path_buf(),
        });
    }
    Some(common?.file_name()?.to_string_lossy().into_owned())
}

/// The client's name of a reader of one connection (`claude-code (3f2a9c1b)`).
fn connection_reader(reader: &str) -> Option<&str> {
    let (client, id) = reader.strip_suffix(')')?.rsplit_once(" (")?;
    (!client.is_empty() && id.len() == 8 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))).then_some(client)
}

pub(crate) fn session_of(conn: &Connection, comparison: &str) -> rusqlite::Result<Option<Session>> {
    conn.query_row("SELECT id, key, label, mode, speed, created, updated FROM review_sessions WHERE key = ?1", [comparison], session_row)
        .optional()
}

fn session_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Session> {
    Ok(Session { id: r.get(0)?, comparison: r.get(1)?, label: r.get(2)?, mode: r.get(3)?, speed: r.get(4)?, created: r.get(5)?, updated: r.get(6)? })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Schema 5: an agent's readers of single connections become one, and its guide joins it.
    #[test]
    fn connection_readers_merge_into_the_agent() {
        let s = Store::open_in_memory().unwrap();
        let git = ComparisonKey::Git { common: "/w/fastdiff/.git".into(), revs: "main..x".into(), worktree: None };
        let sess = s.review_session(&git, "main..x").unwrap();
        let other = s.review_session(&ComparisonKey::View("clip".into()), "clip").unwrap();
        let c = |hash, credit, seconds| Credit { hash, credit, cost: 1.0, seconds };
        s.add_review_credit(sess.id, "claude-code (3f2a9c1b)", &[c(1, 0.4, 1.0), c(2, 1.0, 1.0)]).unwrap();
        s.add_review_credit(sess.id, "claude-code (77aa0b12)", &[c(1, 0.5, 2.0)]).unwrap();
        s.add_review_credit(sess.id, "rev-bot (strict)", &[c(3, 1.0, 1.0)]).unwrap();
        s.add_review_credit(other.id, "claude-code (3f2a9c1b)", &[c(1, 1.0, 1.0)]).unwrap();
        s.set_review_guide(sess.id, "claude-code", "{}").unwrap();
        s.set_review_guide(sess.id, "rev-bot", "{}").unwrap();
        // A session without connection readers: its guide under the client's name stays.
        let third = s.review_session(&ComparisonKey::Git { common: "/w/fastdiff/.git".into(), revs: "main..y".into(), worktree: None }, "main..y").unwrap();
        s.set_review_guide(third.id, "claude-code", "{}").unwrap();
        merge_connection_readers(&s.conn()).unwrap();
        assert_eq!(s.review_guides(third.id).unwrap()[0].0, "claude-code");
        assert_eq!(s.review_readers(sess.id).unwrap(), ["claude-code (fastdiff)", "rev-bot (strict)"]);
        let l = s.review_lines(sess.id, "claude-code (fastdiff)").unwrap();
        assert!((l[&1].credit - 0.5).abs() < 1e-6 && (l[&1].seconds - 3.0).abs() < 1e-6 && l[&2].read);
        assert_eq!(s.review_readers(other.id).unwrap(), ["claude-code"], "neither a repository nor folders: the client's name");
        let authors: Vec<String> = s.review_guides(sess.id).unwrap().into_iter().map(|g| g.0).collect();
        assert_eq!(authors.len(), 2);
        assert!(authors.contains(&"claude-code (fastdiff)".to_string()) && authors.contains(&"rev-bot".to_string()));
        assert_eq!(crate::project_name(std::path::Path::new("/w/fastdiff.git")), "fastdiff");
        assert_eq!(paths_folder(["/w/notes/a", "/w/notes/b"].into_iter()).as_deref(), Some("notes"));
        assert_eq!(paths_folder(["/w/notes/x.rs", "/w/notes/sub/y.rs"].into_iter()).as_deref(), Some("notes"));
        assert_eq!(paths_folder(["/a", "/b"].into_iter()), None);
        assert_eq!(crate::project_name(std::path::Path::new("/w/notes")), "notes");
    }

    #[test]
    fn coverage_accumulates_and_clears() {
        let s = Store::open_in_memory().unwrap();
        let key = ComparisonKey::View("main..x".into());
        let sess = s.review_session(&key, "main..x").unwrap();
        assert_eq!(sess.comparison, s.find_comparison(&key).unwrap().unwrap().id);
        assert!(!sess.mode);
        let c = |hash, credit| Credit { hash, credit, cost: 1.0, seconds: 0.5 };
        s.add_review_credit(sess.id, YOU, &[c(1, 0.6), c(2, 1.0)]).unwrap();
        s.add_review_credit(sess.id, YOU, &[c(1, 0.6)]).unwrap();
        let l = s.review_lines(sess.id, YOU).unwrap();
        assert!(l[&1].read && l[&2].read);
        assert!((l[&1].seconds - 1.0).abs() < 1e-6);
        s.add_review_credit(sess.id, "agent", &[c(3, 0.2)]).unwrap();
        assert_eq!(s.review_readers(sess.id).unwrap(), ["agent", "you"]);
        s.set_unit_confirmed(sess.id, 9, true).unwrap();
        s.clear_review_coverage(sess.id, Some(YOU)).unwrap();
        assert!(s.review_lines(sess.id, YOU).unwrap().is_empty());
        assert!(s.confirmed_units(sess.id).unwrap().is_empty());
        assert_eq!(s.review_lines(sess.id, "agent").unwrap().len(), 1, "other readers stay");
        // Same key, same session.
        assert_eq!(s.review_session(&key, "main..x").unwrap().id, sess.id);
        assert_eq!(s.review_session_of(&sess.comparison).unwrap().unwrap().id, sess.id);
    }

    #[test]
    fn reset_and_summaries() {
        let s = Store::open_in_memory().unwrap();
        let k = ComparisonKey::View("main..x".into());
        let id = s.review_session(&k, "main..x").unwrap().id;
        let empty = s.review_session(&ComparisonKey::View("other".into()), "other").unwrap();
        let c = |hash| Credit { hash, credit: 1.0, cost: 1.0, seconds: 0.5 };
        s.add_review_credit(id, YOU, &[c(1), c(2)]).unwrap();
        s.add_review_credit(id, "claude (ab12)", &[c(1)]).unwrap();
        s.add_review_credit(id, "codex", &[c(3)]).unwrap();
        s.set_unit_confirmed(id, 9, true).unwrap();
        let f = Flag { hash: 7, kind: "?".into(), path: "a.rs".into(), side: "new".into(), line: 3, at: 0 };
        s.set_review_flag(id, &f, true).unwrap();
        s.snapshot_review(id, true, "{}", &[1]).unwrap();
        s.set_review_guide(id, "claude", "{}").unwrap();
        let all = s.review_summaries().unwrap();
        assert_eq!(all.len(), 2);
        let sum = all.iter().find(|x| x.session.id == id).unwrap();
        assert_eq!((sum.label.as_str(), sum.read_by_you, sum.confirmed, sum.flags), ("main..x", 2, 1, 1));
        assert_eq!(sum.readers, ["claude (ab12)", "codex"]);
        let other = all.iter().find(|x| x.session.id == empty.id).unwrap();
        assert!(other.readers.is_empty() && other.read_by_you == 0);
        // Legacy sessions (no known comparison) are left out.
        s.conn().execute("INSERT INTO review_sessions (key, label, created, updated) VALUES ('git:/r|main', 'x', 0, 0)", []).unwrap();
        assert_eq!(s.review_summaries().unwrap().len(), 2);

        s.reset_review(id).unwrap();
        assert!(s.review_readers(id).unwrap().is_empty(), "agents too");
        assert!(s.confirmed_units(id).unwrap().is_empty() && s.review_flags(id).unwrap().is_empty());
        assert_eq!(s.review_rounds(id).unwrap().len(), 1, "rounds stay");
        assert_eq!(s.review_guides(id).unwrap().len(), 1, "guides stay");
    }

    #[test]
    fn rounds_flags_guides() {
        let s = Store::open_in_memory().unwrap();
        let k = ComparisonKey::View("k".into());
        let id = s.review_session(&k, "k").unwrap().id;
        let auto = s.snapshot_review(id, false, "{}", &[1, 2]).unwrap();
        assert_eq!(auto.round, 1);
        let again = s.snapshot_review(id, false, "{}", &[1, 2, 3]).unwrap();
        assert_eq!(again.round, 1, "an automatic snapshot replaces the last automatic one");
        s.snapshot_review(id, true, "{}", &[1, 2, 3]).unwrap();
        let next = s.snapshot_review(id, false, "{}", &[4]).unwrap();
        assert_eq!(next.round, 2, "after a finished round, a new one");
        assert_eq!(s.review_round_lines(id, 1).unwrap().len(), 3);
        let f = Flag { hash: 7, kind: "!".into(), path: "a.rs".into(), side: "new".into(), line: 3, at: 0 };
        s.set_review_flag(id, &f, true).unwrap();
        assert_eq!(s.review_flags(id).unwrap().len(), 1);
        s.set_review_flag(id, &f, false).unwrap();
        assert!(s.review_flags(id).unwrap().is_empty());
        s.set_review_guide(id, "claude", "{\"intent\":\"x\"}").unwrap();
        assert_eq!(s.review_guides(id).unwrap()[0].0, "claude");
        s.save_pinboard(id, "Pinboard", "[]").unwrap();
        s.discard_review(id).unwrap();
        assert!(s.find_review_session(&k).unwrap().is_none());
    }
}
