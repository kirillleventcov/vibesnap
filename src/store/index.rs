//! The SQLite index over the ledger. Git holds the truth; everything here can be
//! rebuilt from the ledger's commit trailers with `vs reindex`, except the scan
//! cache (rebuilt by the next scan) and subagent summaries.

use super::odb::{Entry, MODE_FILE, empty_tree};
use crate::error::{Result, msg};
use gix::ObjectId;
use rusqlite::types::{Type, ValueRef};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};
use serde::{Serialize, Serializer};
use std::path::Path;
use std::time::Duration;

/// 1: initial layout. 2: intents.session_id. 3: binary object IDs, one cache row
/// per directory, large events without rows of their own in `event_paths`.
const SCHEMA_VERSION: i32 = 3;

/// An event that changed more files than this only stores how many: which ones
/// follows from its two trees, which git keeps far more compactly.
pub const BULK_ABOVE: usize = 200;

pub fn connect(vibe: &Path) -> Result<Connection> {
    let mut conn = Connection::open(vibe.join("index.db"))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "mmap_size", 256 * 1024 * 1024)?;
    // `vs maintain` checkpoints in the background, so that no hook waits for its
    // fsyncs. SQLite's own checkpoint after 1000 pages remains as a fallback.
    // Starting over with a short WAL lets its size tell when it is time.
    conn.pragma_update(None, "journal_size_limit", 32 * 1024)?;
    // Every hook is its own process. Without this, each one would checkpoint
    // and delete the WAL on exit (with fsyncs) and recreate it on the next
    // open.
    conn.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
        true,
    )?;
    let version = user_version(&conn)?;
    if version > SCHEMA_VERSION {
        return Err(msg(
            "this store was written by a newer version of vibesnap; please upgrade",
        ));
    }
    if version < SCHEMA_VERSION {
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get::<_, String>(0))?;
        create(&mut conn)?;
    }
    Ok(conn)
}

/// A transaction that is going to write. It waits for its turn right away. One
/// that starts by reading would instead fail at its first write if another
/// process wrote in between, without waiting.
pub fn write_tx(conn: &mut Connection) -> rusqlite::Result<Transaction<'_>> {
    conn.transaction_with_behavior(TransactionBehavior::Immediate)
}

fn user_version(conn: &Connection) -> Result<i32> {
    Ok(conn.pragma_query_value(None, "user_version", |r| r.get(0))?)
}

/// Creates the tables, or upgrades those of an older version.
fn create(conn: &mut Connection) -> Result<()> {
    let tx = write_tx(conn)?;
    // Another process may have been first.
    let version = user_version(&tx)?;
    if version >= SCHEMA_VERSION {
        return Ok(());
    }
    let old = tx
        .prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'events'")?
        .exists([])?;
    if old {
        tx.execute_batch(
            "ALTER TABLE events RENAME TO old_events;
             ALTER TABLE event_paths RENAME TO old_paths;
             DROP TABLE IF EXISTS stat_cache;
             DROP TABLE IF EXISTS intents;",
        )?;
    }
    tx.execute_batch(SCHEMA)?;
    if old {
        tx.execute_batch(&format!(
            "INSERT INTO events
             SELECT seq, unhex(commit_oid), ts_ns, unhex(before_tree), unhex(after_tree), cause,
               actor, session_id, turn, prompt_id, agent_id, agent_type, tool, tool_use_id, note,
               ambiguous, n, CASE WHEN n > {BULK_ABOVE}
                 THEN (SELECT MIN(path) FROM old_paths p WHERE p.seq = e.seq) END
             FROM (SELECT *, (SELECT COUNT(*) FROM old_paths p WHERE p.seq = o.seq) AS n
                   FROM old_events o) e ORDER BY seq;
             INSERT INTO event_paths
             SELECT seq, path, unhex(before_oid), unhex(after_oid), before_mode, after_mode,
               added, removed
             FROM old_paths WHERE seq IN (SELECT seq FROM events WHERE bulk IS NULL)
             ORDER BY seq, path;
             DROP TABLE old_events;
             DROP TABLE old_paths;"
        ))?;
    }
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    tx.commit()?;
    if old {
        // Give the space of the old tables back. Harmless if it fails.
        let _ = conn.execute_batch("VACUUM");
    }
    Ok(())
}

const SCHEMA: &str = "
CREATE TABLE events (
  seq INTEGER PRIMARY KEY,
  commit_oid BLOB NOT NULL,
  ts_ns INTEGER NOT NULL,
  before_tree BLOB,
  after_tree BLOB NOT NULL,
  cause TEXT NOT NULL,
  actor TEXT NOT NULL,
  session_id TEXT,
  turn INTEGER,
  prompt_id TEXT,
  agent_id TEXT,
  agent_type TEXT,
  tool TEXT,
  tool_use_id TEXT,
  note TEXT,
  ambiguous TEXT,
  files INTEGER NOT NULL,
  bulk TEXT
);
CREATE TABLE event_paths (
  seq INTEGER NOT NULL,
  path TEXT NOT NULL,
  before_oid BLOB,
  after_oid BLOB,
  before_mode INTEGER,
  after_mode INTEGER,
  added INTEGER,
  removed INTEGER,
  PRIMARY KEY (seq, path)
) WITHOUT ROWID;
CREATE INDEX event_paths_path ON event_paths (path);
CREATE TABLE IF NOT EXISTS spans (
  id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,
  parent TEXT,
  session_id TEXT,
  number INTEGER,
  agent_type TEXT,
  start_seq INTEGER NOT NULL,
  end_seq INTEGER,
  start_ns INTEGER,
  end_ns INTEGER,
  summary TEXT
);
CREATE INDEX IF NOT EXISTS spans_kind ON spans (kind, number);
CREATE TABLE IF NOT EXISTS commit_offers (
  turn_end_seq INTEGER PRIMARY KEY,
  offered_ns INTEGER,
  committed_oid TEXT
);
CREATE TABLE dirs (
  path TEXT PRIMARY KEY,
  state BLOB NOT NULL
) WITHOUT ROWID;
CREATE TABLE intents (
  tool_use_id TEXT PRIMARY KEY,
  path TEXT NOT NULL,
  opened_ns INTEGER NOT NULL,
  pre_seq INTEGER NOT NULL,
  pre_changed INTEGER NOT NULL,
  pre_oid BLOB,
  pre_mode INTEGER,
  agent_id TEXT,
  session_id TEXT
);
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT);
";

#[derive(Debug, Clone, Serialize)]
pub struct Event {
    pub seq: i64,
    #[serde(serialize_with = "hex")]
    pub commit_oid: ObjectId,
    pub ts_ns: i64,
    #[serde(serialize_with = "hex_or_null")]
    pub before_tree: Option<ObjectId>,
    #[serde(serialize_with = "hex")]
    pub after_tree: ObjectId,
    pub cause: String,
    pub actor: String,
    pub session_id: Option<String>,
    pub turn: Option<i64>,
    pub prompt_id: Option<String>,
    pub agent_id: Option<String>,
    pub agent_type: Option<String>,
    pub tool: Option<String>,
    pub tool_use_id: Option<String>,
    pub lane: &'static str,
    pub note: Option<String>,
    pub ambiguous: Option<String>,
    /// How many files it changed.
    #[serde(skip)]
    pub files: usize,
    /// Set if the files are too many for `event_paths`: the first of them.
    #[serde(skip)]
    pub bulk: Option<String>,
}

fn hex<S: Serializer>(oid: &ObjectId, s: S) -> std::result::Result<S::Ok, S::Error> {
    s.collect_str(oid)
}

fn hex_or_null<S: Serializer>(
    oid: &Option<ObjectId>,
    s: S,
) -> std::result::Result<S::Ok, S::Error> {
    match oid {
        Some(oid) => s.collect_str(oid),
        None => s.serialize_none(),
    }
}

impl Event {
    /// "main" for the main agent, the subagent type for subagents, otherwise the actor.
    pub fn who(&self) -> String {
        if self.actor == "agent" {
            match &self.agent_type {
                Some(t) if !t.is_empty() => t.clone(),
                _ => "main".into(),
            }
        } else {
            self.actor.clone()
        }
    }

    /// The tree before the event; the first one starts from nothing.
    pub fn before(&self) -> ObjectId {
        self.before_tree.unwrap_or_else(empty_tree)
    }
}

pub const EVENT_COLUMNS: &str = "seq, commit_oid, ts_ns, before_tree, after_tree, cause, actor, session_id, turn, prompt_id, agent_id, agent_type, tool, tool_use_id, note, ambiguous, files, bulk";

pub fn oid_at(row: &Row, i: usize) -> rusqlite::Result<Option<ObjectId>> {
    match row.get_ref(i)? {
        ValueRef::Null => Ok(None),
        ValueRef::Blob(bytes) => ObjectId::try_from(bytes)
            .map(Some)
            .map_err(|e| rusqlite::Error::FromSqlConversionFailure(i, Type::Blob, Box::new(e))),
        other => Err(rusqlite::Error::InvalidColumnType(
            i,
            "object ID".into(),
            other.data_type(),
        )),
    }
}

fn required(row: &Row, i: usize) -> rusqlite::Result<ObjectId> {
    oid_at(row, i)?
        .ok_or_else(|| rusqlite::Error::InvalidColumnType(i, "object ID".into(), Type::Null))
}

pub fn event_from_row(row: &Row) -> rusqlite::Result<Event> {
    Ok(Event {
        seq: row.get(0)?,
        commit_oid: required(row, 1)?,
        ts_ns: row.get(2)?,
        before_tree: oid_at(row, 3)?,
        after_tree: required(row, 4)?,
        cause: row.get(5)?,
        actor: row.get(6)?,
        session_id: row.get(7)?,
        turn: row.get(8)?,
        prompt_id: row.get(9)?,
        agent_id: row.get(10)?,
        agent_type: row.get(11)?,
        tool: row.get(12)?,
        tool_use_id: row.get(13)?,
        lane: "main",
        note: row.get(14)?,
        ambiguous: row.get(15)?,
        files: row.get(16)?,
        bulk: row.get(17)?,
    })
}

pub fn insert_event(conn: &Connection, e: &Event) -> Result<()> {
    conn.prepare_cached(&format!(
        "INSERT INTO events ({EVENT_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)"
    ))?
    .execute(params![
        e.seq,
        e.commit_oid.as_slice(),
        e.ts_ns,
        e.before_tree.as_ref().map(|t| t.as_slice()),
        e.after_tree.as_slice(),
        e.cause,
        e.actor,
        e.session_id,
        e.turn,
        e.prompt_id,
        e.agent_id,
        e.agent_type,
        e.tool,
        e.tool_use_id,
        e.note,
        e.ambiguous,
        e.files,
        e.bulk,
    ])?;
    Ok(())
}

/// The newest indexed event, without its details.
#[derive(Debug, Clone, Copy)]
pub struct Head {
    pub seq: i64,
    pub commit: ObjectId,
    pub tree: ObjectId,
}

pub fn head(conn: &Connection) -> Result<Option<Head>> {
    Ok(conn
        .prepare_cached("SELECT seq, commit_oid, after_tree FROM events ORDER BY seq DESC LIMIT 1")?
        .query_row([], |r| {
            Ok(Head {
                seq: r.get(0)?,
                commit: required(r, 1)?,
                tree: required(r, 2)?,
            })
        })
        .optional()?)
}

pub fn last_event(conn: &Connection) -> Result<Option<Event>> {
    Ok(conn
        .query_row(
            &format!("SELECT {EVENT_COLUMNS} FROM events ORDER BY seq DESC LIMIT 1"),
            [],
            event_from_row,
        )
        .optional()?)
}

pub fn event(conn: &Connection, seq: i64) -> Result<Option<Event>> {
    Ok(conn
        .query_row(
            &format!("SELECT {EVENT_COLUMNS} FROM events WHERE seq = ?1"),
            [seq],
            event_from_row,
        )
        .optional()?)
}

/// The events that match `condition`, oldest first.
pub fn events_where(
    conn: &Connection,
    condition: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<Event>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {EVENT_COLUMNS} FROM events WHERE {condition} ORDER BY seq"
    ))?;
    let rows = stmt.query_map(params, event_from_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Events with `from < seq <= to`, oldest first.
pub fn events_between(conn: &Connection, from: i64, to: i64) -> Result<Vec<Event>> {
    events_where(conn, "seq > ?1 AND seq <= ?2", [from, to])
}

pub fn last_seq(conn: &Connection) -> Result<i64> {
    Ok(conn
        .prepare_cached("SELECT COALESCE(MAX(seq), 0) FROM events")?
        .query_row([], |r| r.get(0))?)
}

/// One file an event changed.
#[derive(Debug, Clone)]
pub struct PathRow {
    pub seq: i64,
    pub path: String,
    pub before: Option<Entry>,
    pub after: Option<Entry>,
    /// Lines, unless the file is binary, large or part of a large event.
    pub added: Option<i64>,
    pub removed: Option<i64>,
}

fn path_row(row: &Row) -> rusqlite::Result<PathRow> {
    let entry = |oid, mode| -> rusqlite::Result<Option<Entry>> {
        let mode: Option<u32> = row.get(mode)?;
        Ok(oid_at(row, oid)?.map(|oid| Entry {
            oid,
            mode: mode.unwrap_or(MODE_FILE),
        }))
    };
    Ok(PathRow {
        seq: row.get(0)?,
        path: row.get(1)?,
        before: entry(2, 4)?,
        after: entry(3, 5)?,
        added: row.get(6)?,
        removed: row.get(7)?,
    })
}

const PATH_COLUMNS: &str =
    "seq, path, before_oid, after_oid, before_mode, after_mode, added, removed";

pub fn insert_path(conn: &Connection, row: &PathRow) -> Result<()> {
    conn.prepare_cached(&format!(
        "INSERT OR REPLACE INTO event_paths ({PATH_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"
    ))?
    .execute(params![
        row.seq,
        row.path,
        row.before.as_ref().map(|e| e.oid.as_slice()),
        row.after.as_ref().map(|e| e.oid.as_slice()),
        row.before.map(|e| e.mode),
        row.after.map(|e| e.mode),
        row.added,
        row.removed,
    ])?;
    Ok(())
}

/// The stored rows that match `condition`, by event and path. Bulk events have
/// none: use `ledger::paths_of` or `ledger::path_history`.
pub fn path_rows(
    conn: &Connection,
    condition: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<PathRow>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {PATH_COLUMNS} FROM event_paths WHERE {condition} ORDER BY seq, path"
    ))?;
    let rows = stmt.query_map(params, path_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

#[derive(Debug, Clone, Serialize)]
pub struct Span {
    pub id: String,
    pub kind: String,
    pub parent: Option<String>,
    pub session_id: Option<String>,
    pub number: Option<i64>,
    pub agent_type: Option<String>,
    pub start_seq: i64,
    pub end_seq: Option<i64>,
    pub start_ns: Option<i64>,
    pub end_ns: Option<i64>,
    pub summary: Option<String>,
}

pub const SPAN_COLUMNS: &str = "id, kind, parent, session_id, number, agent_type, start_seq, end_seq, start_ns, end_ns, summary";

pub fn span_from_row(row: &Row) -> rusqlite::Result<Span> {
    Ok(Span {
        id: row.get(0)?,
        kind: row.get(1)?,
        parent: row.get(2)?,
        session_id: row.get(3)?,
        number: row.get(4)?,
        agent_type: row.get(5)?,
        start_seq: row.get(6)?,
        end_seq: row.get(7)?,
        start_ns: row.get(8)?,
        end_ns: row.get(9)?,
        summary: row.get(10)?,
    })
}

pub fn span(conn: &Connection, id: &str) -> Result<Option<Span>> {
    Ok(conn
        .query_row(
            &format!("SELECT {SPAN_COLUMNS} FROM spans WHERE id = ?1"),
            [id],
            span_from_row,
        )
        .optional()?)
}

/// Spans of `kind`, newest first.
pub fn spans(conn: &Connection, kind: &str) -> Result<Vec<Span>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {SPAN_COLUMNS} FROM spans WHERE kind = ?1 ORDER BY start_seq DESC, start_ns DESC"
    ))?;
    let rows = stmt.query_map([kind], span_from_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn get_meta(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .prepare_cached("SELECT value FROM meta WHERE key = ?1")?
        .query_row([key], |r| r.get(0))
        .optional()?)
}

pub fn set_meta(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO meta(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [key, value],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tables as version 2 made them.
    const V2: &str = include_str!("../../tests/fixtures/index_v2.sql");

    #[test]
    fn upgrades_version_2() {
        let tmp = tempfile::tempdir().unwrap();
        let old = Connection::open(tmp.path().join("index.db")).unwrap();
        old.execute_batch(V2).unwrap();
        let hash = |n: u8| format!("{n:02x}").repeat(20);
        for (seq, files) in [(4, 300), (5, 2)] {
            old.execute(
                "INSERT INTO events (seq, commit_oid, ts_ns, before_tree, after_tree, cause, actor, turn, lane, note)
                 VALUES (?1, ?2, 7, ?3, ?4, 'edit', 'agent', 3, 'main', 'n')",
                params![seq, hash(1), (seq == 5).then(|| hash(2)), hash(3)],
            )
            .unwrap();
            for i in 0..files {
                old.execute(
                    "INSERT INTO event_paths VALUES (?1, ?2, NULL, ?3, NULL, 33188, 1, 0)",
                    params![seq, format!("f{i:03}"), hash(9)],
                )
                .unwrap();
            }
        }
        old.execute("INSERT INTO meta VALUES ('k', 'v')", [])
            .unwrap();
        drop(old);

        let conn = connect(tmp.path()).unwrap();
        let events = events_between(&conn, 0, 9).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].files, 300);
        assert_eq!(events[0].bulk.as_deref(), Some("f000"));
        assert_eq!(events[0].before_tree, None);
        assert_eq!(events[1].bulk, None);
        assert_eq!(events[1].commit_oid.to_string(), hash(1));
        assert_eq!(events[1].before_tree.unwrap().to_string(), hash(2));
        assert_eq!(events[1].note.as_deref(), Some("n"));
        assert!(path_rows(&conn, "seq = 4", []).unwrap().is_empty());
        let rows = path_rows(&conn, "seq = 5", []).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].path, "f001");
        assert_eq!(rows[1].after.unwrap().oid.to_string(), hash(9));
        assert_eq!(get_meta(&conn, "k").unwrap().as_deref(), Some("v"));
        assert_eq!(user_version(&conn).unwrap(), SCHEMA_VERSION);
        let json = serde_json::to_value(&events[1]).unwrap();
        assert_eq!(json["commit_oid"], hash(1));
        assert_eq!(json["lane"], "main");

        // A version from the future is refused, not misread.
        conn.pragma_update(None, "user_version", 99).unwrap();
        drop(conn);
        assert!(connect(tmp.path()).is_err());
    }
}
