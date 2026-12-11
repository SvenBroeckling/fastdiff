use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::functions::FunctionFlags;
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params, params_from_iter};

use crate::paths::{path_key, under_range};
use crate::{Annotation, Change, Error, Filter, NewAnnotation, Result};

/// Schema version this build writes (`PRAGMA user_version`).
pub const SCHEMA_VERSION: i64 = 5;

const COLUMNS: &str =
    "id, path, side, line, end_line, anchor, body, kind, author, topic, created, updated, resolved, step, comparison";

/// The annotation database. Cheap to share between threads; other
/// processes may open the same file at the same time.
pub struct Store {
    conn: Mutex<Connection>,
}

impl Store {
    /// Opens (or creates) the database at `path`, creating parent directories.
    pub fn open(path: &Path) -> Result<Store> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        // Switching to WAL needs a moment alone with the file and does not wait for the busy
        // timeout, so processes starting at the same time retry.
        let mut tries = 0;
        loop {
            match Store::setup(Connection::open(path)?) {
                Err(Error::Sqlite(rusqlite::Error::SqliteFailure(e, _)))
                    if tries < 50
                        && matches!(e.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) =>
                {
                    tries += 1;
                    std::thread::sleep(Duration::from_millis(20 + 10 * tries));
                }
                r => return r,
            }
        }
    }

    /// A private database that lives as long as the store.
    pub fn open_in_memory() -> Result<Store> {
        Store::setup(Connection::open_in_memory()?)
    }

    fn setup(mut conn: Connection) -> Result<Store> {
        conn.busy_timeout(Duration::from_secs(5))?;
        // Returns the new mode; in-memory databases answer "memory".
        let mode: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))?;
        }
        conn.pragma_update(None, "foreign_keys", true)?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.create_scalar_function(
            "fd_icontains",
            2,
            FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
            |ctx| {
                let hay: Option<String> = ctx.get(0)?;
                let needle: Option<String> = ctx.get(1)?;
                Ok(match (hay, needle) {
                    (Some(h), Some(n)) => h.to_lowercase().contains(&n.to_lowercase()),
                    _ => false,
                })
            },
        )?;
        migrate(&mut conn)?;
        Ok(Store {
            conn: Mutex::new(conn),
        })
    }

    pub(crate) fn conn(&self) -> MutexGuard<'_, Connection> {
        // A panic while holding the lock leaves the connection usable.
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Stores a new annotation and returns it with id and timestamps.
    /// `new.comparison` must name a stored comparison ([`Store::comparison`]).
    pub fn add(&self, new: NewAnnotation) -> Result<Annotation> {
        let path = path_key(&new.path)?;
        if new.comparison.is_empty() {
            return Err(Error::Invalid("an annotation needs a comparison".into()));
        }
        let end_line = new.end_line.unwrap_or(new.line);
        check_range(new.line, end_line)?;
        if new.body.trim().is_empty() {
            return Err(Error::Invalid("empty body".into()));
        }
        let now = now();
        let conn = self.conn();
        if !conn.prepare_cached("SELECT 1 FROM comparisons WHERE id = ?1")?.exists([&new.comparison])? {
            return Err(Error::Invalid(format!("unknown comparison {:?}", new.comparison)));
        }
        conn.execute(
            "INSERT INTO annotations
                (path, side, line, end_line, anchor, body, kind, author, topic, created, updated, resolved, step, comparison)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10, 0, ?11, ?12)",
            params![
                path,
                new.side.map(|s| s.as_str()),
                new.line,
                end_line,
                new.anchor,
                new.body,
                new.kind.as_str(),
                new.author,
                new.topic,
                now,
                new.step.filter(|&s| s > 0),
                new.comparison,
            ],
        )?;
        let id = conn.last_insert_rowid();
        get(&conn, id)?.ok_or(Error::NotFound(id))
    }

    /// Changes the given fields and bumps `updated`.
    pub fn update(&self, id: i64, change: Change) -> Result<Annotation> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut a = get(&tx, id)?.ok_or(Error::NotFound(id))?;
        if let Some(body) = change.body {
            if body.trim().is_empty() {
                return Err(Error::Invalid("empty body".into()));
            }
            a.body = body;
        }
        if let Some(kind) = change.kind {
            a.kind = kind;
        }
        let len = a.end_line - a.line;
        let line = change.line.unwrap_or(a.line);
        let end_line = change.end_line.unwrap_or(line.saturating_add(len));
        check_range(line, end_line)?;
        a.line = line;
        a.end_line = end_line;
        if let Some(anchor) = change.anchor {
            a.anchor = anchor;
        }
        if let Some(resolved) = change.resolved {
            a.resolved = resolved;
        }
        if let Some(step) = change.step {
            a.step = (step > 0).then_some(step);
        }
        a.updated = now();
        tx.execute(
            "UPDATE annotations
             SET body = ?2, kind = ?3, line = ?4, end_line = ?5, anchor = ?6, resolved = ?7, updated = ?8, step = ?9
             WHERE id = ?1",
            params![
                id,
                a.body,
                a.kind.as_str(),
                a.line,
                a.end_line,
                a.anchor,
                a.resolved,
                a.updated,
                a.step
            ],
        )?;
        tx.commit()?;
        Ok(a)
    }

    /// Deletes one annotation; `false` if it did not exist.
    pub fn delete(&self, id: i64) -> Result<bool> {
        let n = self
            .conn()
            .execute("DELETE FROM annotations WHERE id = ?1", [id])?;
        Ok(n > 0)
    }

    /// Deletes what [`Store::list`] would return for `filter` and returns the count.
    /// Resolved notes are only deleted with `include_resolved` or `only_resolved`. With
    /// `comparison`, `author`, `topic` and `only_resolved` this clears a comparison, an
    /// author's or a topic's notes, or the resolved ones.
    pub fn delete_where(&self, filter: &Filter) -> Result<usize> {
        let (where_sql, mut values) = filter_sql(filter)?;
        let mut sql = format!(
            "DELETE FROM annotations WHERE id IN (SELECT id FROM annotations{where_sql} ORDER BY path, line, id"
        );
        push_limit(&mut sql, &mut values, filter.limit);
        sql.push(')');
        Ok(self.conn().execute(&sql, params_from_iter(values))?)
    }

    /// Marks what [`Store::list`] would return for `filter` as resolved and returns how many
    /// changed (resolved notes stay as they are).
    pub fn resolve_where(&self, filter: &Filter) -> Result<usize> {
        let (where_sql, mut values) = filter_sql(filter)?;
        let mut sql = format!(
            "UPDATE annotations SET resolved = 1, updated = ? WHERE resolved = 0 AND id IN (SELECT id FROM annotations{where_sql} ORDER BY path, line, id"
        );
        values.insert(0, Value::Integer(now()));
        push_limit(&mut sql, &mut values, filter.limit);
        sql.push(')');
        Ok(self.conn().execute(&sql, params_from_iter(values))?)
    }

    pub fn get(&self, id: i64) -> Result<Option<Annotation>> {
        get(&self.conn(), id)
    }

    /// Annotations matching `filter`, ordered by path, line, id.
    pub fn list(&self, filter: &Filter) -> Result<Vec<Annotation>> {
        let (where_sql, mut values) = filter_sql(filter)?;
        let mut sql =
            format!("SELECT {COLUMNS} FROM annotations{where_sql} ORDER BY path, line, id");
        push_limit(&mut sql, &mut values, filter.limit);
        let conn = self.conn();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(values), from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// All annotations (resolved too) on these files in every comparison, ordered by path,
    /// line, id.
    pub fn for_paths(&self, paths: &[&Path]) -> Result<Vec<Annotation>> {
        self.paths_in(None, paths)
    }

    /// All annotations (resolved too) of `comparison` on these files, ordered by path, line, id.
    pub fn for_paths_in(&self, comparison: &str, paths: &[&Path]) -> Result<Vec<Annotation>> {
        self.paths_in(Some(comparison), paths)
    }

    fn paths_in(&self, comparison: Option<&str>, paths: &[&Path]) -> Result<Vec<Annotation>> {
        let keys = paths
            .iter()
            .map(|p| path_key(p))
            .collect::<Result<Vec<_>>>()?;
        let conn = self.conn();
        let mut out = Vec::new();
        // Stay well below SQLite's limit on bound parameters.
        for chunk in keys.chunks(500) {
            let marks = vec!["?"; chunk.len()].join(", ");
            let scope = if comparison.is_some() { " AND comparison = ?" } else { "" };
            let sql = format!("SELECT {COLUMNS} FROM annotations WHERE path IN ({marks}){scope}");
            let mut stmt = conn.prepare_cached(&sql)?;
            let values = chunk.iter().map(String::as_str).chain(comparison);
            let rows = stmt.query_map(params_from_iter(values), from_row)?;
            for row in rows {
                out.push(row?);
            }
        }
        out.sort_by(|a, b| (&a.path, a.line, a.id).cmp(&(&b.path, b.line, b.id)));
        out.dedup_by_key(|a| a.id);
        Ok(out)
    }

    /// Number of unresolved annotations per file below `dir`, in every comparison.
    pub fn counts_under(&self, dir: &Path) -> Result<HashMap<PathBuf, usize>> {
        self.counts(None, dir)
    }

    /// Number of unresolved annotations of `comparison` per file below `dir`.
    pub fn counts_under_in(&self, comparison: &str, dir: &Path) -> Result<HashMap<PathBuf, usize>> {
        self.counts(Some(comparison), dir)
    }

    fn counts(&self, comparison: Option<&str>, dir: &Path) -> Result<HashMap<PathBuf, usize>> {
        let (low, high) = under_range(dir)?;
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(
            "SELECT path, count(*) FROM annotations
             WHERE resolved = 0 AND path >= ?1 AND path < ?2 AND (?3 IS NULL OR comparison = ?3)
             GROUP BY path",
        )?;
        let rows = stmt.query_map(params![low, high, comparison], |r| {
            Ok((
                PathBuf::from(r.get::<_, String>(0)?),
                r.get::<_, i64>(1)? as usize,
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// `PRAGMA data_version`: changes when another connection (another
    /// `Store` or process) commits a write. Writes through this store do not
    /// change it.
    pub fn data_version(&self) -> Result<i64> {
        Ok(self
            .conn()
            .query_row("PRAGMA data_version", [], |r| r.get(0))?)
    }
}

/// Brings the schema up to [`SCHEMA_VERSION`]. A newer schema is left alone.
/// Version 4 deletes every note from older versions (they had no comparison). From version 5,
/// every open merges the agent readers of single connections into one per agent and project.
fn migrate(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version < 1 {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS annotations (
                id       INTEGER PRIMARY KEY,
                path     TEXT NOT NULL,
                side     TEXT,
                line     INTEGER NOT NULL,
                end_line INTEGER NOT NULL,
                anchor   TEXT NOT NULL DEFAULT '',
                body     TEXT NOT NULL,
                kind     TEXT NOT NULL DEFAULT 'note',
                author   TEXT NOT NULL,
                topic    TEXT,
                created  INTEGER NOT NULL,
                updated  INTEGER NOT NULL,
                resolved INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS annotations_path ON annotations(path);
            CREATE INDEX IF NOT EXISTS annotations_topic ON annotations(topic);",
        )?;
    }
    if version < 2 {
        // Tours: the order of a topic's notes.
        let has_step = tx
            .prepare("SELECT 1 FROM pragma_table_info('annotations') WHERE name = 'step'")?
            .exists([])?;
        if !has_step {
            tx.execute_batch("ALTER TABLE annotations ADD COLUMN step INTEGER;")?;
        }
    }
    if version < 3 {
        crate::review::create_tables(&tx)?;
    }
    if version < 4 {
        crate::comparisons::migrate_v4(&tx)?;
    } else {
        crate::comparisons::adopt_legacy_sessions(&tx, false)?;
    }
    // Every open: a fastdiff from before schema 5 that still runs writes such readers.
    if version <= SCHEMA_VERSION {
        crate::review::merge_connection_readers(&tx)?;
    }
    if version < SCHEMA_VERSION {
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    }
    tx.commit()?;
    Ok(())
}

fn get(conn: &Connection, id: i64) -> Result<Option<Annotation>> {
    let mut stmt =
        conn.prepare_cached(&format!("SELECT {COLUMNS} FROM annotations WHERE id = ?1"))?;
    Ok(stmt.query_row([id], from_row).optional()?)
}

fn from_row(r: &Row<'_>) -> rusqlite::Result<Annotation> {
    let text_err = |i: usize, e: Error| {
        rusqlite::Error::FromSqlConversionFailure(i, rusqlite::types::Type::Text, Box::new(e))
    };
    let side: Option<String> = r.get(2)?;
    let kind: String = r.get(7)?;
    Ok(Annotation {
        id: r.get(0)?,
        path: PathBuf::from(r.get::<_, String>(1)?),
        side: side
            .map(|s| s.parse())
            .transpose()
            .map_err(|e| text_err(2, e))?,
        line: r.get(3)?,
        end_line: r.get(4)?,
        anchor: r.get(5)?,
        body: r.get(6)?,
        // Unknown kinds (from a newer version) read as notes.
        kind: kind.parse().unwrap_or_default(),
        author: r.get(8)?,
        topic: r.get(9)?,
        created: r.get(10)?,
        updated: r.get(11)?,
        resolved: r.get(12)?,
        step: r.get(13)?,
        comparison: r.get(14)?,
    })
}

fn filter_sql(f: &Filter) -> Result<(String, Vec<Value>)> {
    let mut conds: Vec<&str> = Vec::new();
    let mut values = Vec::new();
    if let Some(c) = &f.comparison {
        conds.push("comparison = ?");
        values.push(Value::Text(c.clone()));
    }
    if let Some(p) = &f.path {
        conds.push("path = ?");
        values.push(Value::Text(path_key(p)?));
    }
    if let Some(dir) = &f.under {
        let (low, high) = under_range(dir)?;
        conds.push("path >= ? AND path < ?");
        values.push(Value::Text(low));
        values.push(Value::Text(high));
    }
    if let Some(t) = &f.topic {
        conds.push("topic = ?");
        values.push(Value::Text(t.clone()));
    }
    if let Some(a) = &f.author {
        conds.push("author = ?");
        values.push(Value::Text(a.clone()));
    }
    if f.only_resolved {
        conds.push("resolved = 1");
    } else if !f.include_resolved {
        conds.push("resolved = 0");
    }
    if let Some(t) = f.text.as_ref().filter(|t| !t.is_empty()) {
        conds.push("fd_icontains(body, ?)");
        values.push(Value::Text(t.clone()));
    }
    let sql = if conds.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", conds.join(" AND "))
    };
    Ok((sql, values))
}

fn push_limit(sql: &mut String, values: &mut Vec<Value>, limit: Option<usize>) {
    if let Some(n) = limit {
        sql.push_str(" LIMIT ?");
        values.push(Value::Integer(i64::try_from(n).unwrap_or(i64::MAX)));
    }
}

fn check_range(line: u32, end_line: u32) -> Result<()> {
    if line == 0 {
        return Err(Error::Invalid("line numbers start at 1".into()));
    }
    if end_line < line {
        return Err(Error::Invalid(format!(
            "end_line {end_line} is before line {line}"
        )));
    }
    Ok(())
}

pub(crate) fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}
