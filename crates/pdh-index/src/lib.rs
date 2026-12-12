//! A SQLite index over a session log, for filtering and full-text search.
//!
//! The JSONL log stays the source of truth: the index (`index.sqlite` next to
//! the log) is updated incrementally from the last indexed byte offset, and
//! rebuilt from scratch whenever it no longer matches the log (the log was
//! replaced, or the index was deleted).

use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use pdh_log::{BlobStore, ChainHash, Event, event_hash, hydrate};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

/// Cap on the text indexed per event (after inlining blobs).
const MAX_TEXT: usize = 64 * 1024;

/// Bumped when the tables change; an index with another version is rebuilt.
const SCHEMA: &str = "3";

/// Events whose text is in others too, so searching it finds nothing new:
/// the answer as it streamed in (`session.assistant` has it whole), the
/// conversation sent again with each request, a tool's result as the model
/// got it, and views drawn from the rest. They were most of the text, and
/// of the time, of an index.
fn repeats(topic: &str) -> bool {
    matches!(
        topic,
        "model.chunk" | "model.request" | "session.tool_result"
    ) || topic.starts_with("ui.view.")
}

#[derive(Debug, thiserror::Error)]
pub enum IndexError {
    #[error("index database: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("reading the log: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Log(#[from] pdh_log::LogError),
    #[error("line {line}: {source}")]
    Parse {
        line: u64,
        #[source]
        source: serde_json::Error,
    },
}

/// One indexed event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub seq: u64,
    pub ts: String,
    pub topic: String,
    pub source: String,
    pub call_id: Option<String>,
    pub cause: Option<u64>,
}

/// What to list. `topic` takes `*` wildcards (`tool.call.*`).
#[derive(Debug, Clone, Default)]
pub struct Filter {
    pub topic: Option<String>,
    pub plugin: Option<String>,
    pub call_id: Option<String>,
    pub since: Option<u64>,
    pub limit: Option<usize>,
}

pub struct Index {
    conn: Connection,
    log_path: PathBuf,
}

/// Where the index for `log_path` lives.
pub fn index_path(log_path: &Path) -> PathBuf {
    log_path
        .parent()
        .unwrap_or(Path::new("."))
        .join("index.sqlite")
}

/// How many bytes of `log_path` its index lacks: all of them without one,
/// or with one of another version or another log. Quick, and creates
/// nothing.
pub fn behind(log_path: &Path) -> u64 {
    let len = log_path.metadata().map_or(0, |m| m.len());
    let path = index_path(log_path);
    if !path.is_file() {
        return len;
    }
    let offset = || -> rusqlite::Result<Option<u64>> {
        let conn = Connection::open(&path)?;
        let get = |key: &str| {
            conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| {
                r.get::<_, String>(0)
            })
            .optional()
        };
        if get("schema")?.as_deref() != Some(SCHEMA) {
            return Ok(None);
        }
        Ok(get("offset")?.and_then(|o| o.parse().ok()))
    };
    match offset() {
        Ok(Some(offset)) if offset <= len => len - offset,
        _ => len,
    }
}

impl Index {
    /// Opens (or creates) the index next to `log_path` and brings it up to
    /// date.
    pub fn open(log_path: &Path) -> Result<Self, IndexError> {
        let conn = Connection::open(index_path(log_path))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
",
        )?;
        let version: Option<String> = conn
            .query_row("SELECT value FROM meta WHERE key = 'schema'", [], |r| {
                r.get(0)
            })
            .optional()?;
        if version.as_deref() != Some(SCHEMA) {
            conn.execute_batch(
                "DROP TABLE IF EXISTS events; DROP TABLE IF EXISTS text_fts; DELETE FROM meta;",
            )?;
        }
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS events (
               seq INTEGER PRIMARY KEY, ts TEXT NOT NULL, topic TEXT NOT NULL,
               source TEXT NOT NULL, call_id TEXT, cause INTEGER, offset INTEGER NOT NULL);
             CREATE INDEX IF NOT EXISTS events_topic ON events(topic);
             CREATE INDEX IF NOT EXISTS events_source ON events(source);
             CREATE INDEX IF NOT EXISTS events_call ON events(call_id);
             CREATE VIRTUAL TABLE IF NOT EXISTS text_fts USING fts5(body, content='', contentless_delete=1);",
        )?;
        conn.execute(
            "INSERT INTO meta (key, value) VALUES ('schema', ?1) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [SCHEMA],
        )?;
        let mut index = Self {
            conn,
            log_path: log_path.to_owned(),
        };
        index.update()?;
        Ok(index)
    }

    fn meta(&self, key: &str) -> Result<Option<String>, IndexError> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    fn clear(&self) -> Result<(), IndexError> {
        self.conn.execute_batch(
            "DELETE FROM events; DELETE FROM text_fts; DELETE FROM meta WHERE key <> 'schema';",
        )?;
        Ok(())
    }

    /// Indexes events appended since the last update. Returns how many.
    pub fn update(&mut self) -> Result<u64, IndexError> {
        let offset: u64 = self
            .meta("offset")?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let head = self
            .meta("head")?
            .unwrap_or_else(|| ChainHash::GENESIS.to_string());
        let next_seq: u64 = self
            .meta("next_seq")?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        match self.index_from(offset, &head, next_seq)? {
            Some(added) => Ok(added),
            None => {
                // The log no longer continues where the index left off.
                self.clear()?;
                Ok(self
                    .index_from(0, &ChainHash::GENESIS.to_string(), 0)?
                    .unwrap_or(0))
            }
        }
    }

    /// `None` if the log at `offset` does not continue the indexed chain.
    fn index_from(
        &mut self,
        offset: u64,
        head: &str,
        next_seq: u64,
    ) -> Result<Option<u64>, IndexError> {
        let mut file = File::open(&self.log_path)?;
        if file.metadata()?.len() < offset {
            return Ok(None);
        }
        file.seek(SeekFrom::Start(offset))?;
        let mut reader = BufReader::new(file);
        let blobs = BlobStore::for_log(&self.log_path);
        let tx = self.conn.transaction()?;
        let (mut offset, mut head, mut next_seq, mut added) =
            (offset, head.to_owned(), next_seq, 0u64);
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader.read_line(&mut line)?;
            // Stop at EOF or at a partial line still being written.
            if n == 0 || !line.ends_with('\n') {
                break;
            }
            let event: Event =
                serde_json::from_str(line.trim_end()).map_err(|source| IndexError::Parse {
                    line: next_seq + 1,
                    source,
                })?;
            if event.seq != next_seq || hex(&event.prev_hash) != head {
                return Ok(None);
            }
            head = event_hash(&event)?.to_string();
            let call_id = event
                .payload
                .get("call_id")
                .and_then(Value::as_str)
                .map(str::to_owned);
            tx.prepare_cached(
                "INSERT INTO events (seq, ts, topic, source, call_id, cause, offset) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?
            .execute(
                params![
                    event.seq as i64,
                    event.ts.to_rfc3339(),
                    event.topic,
                    event.source.id,
                    call_id,
                    event.cause.map(|c| c as i64),
                    offset as i64
                ],
            )?;
            let mut text = String::new();
            if !repeats(&event.topic) {
                let mut payload = event.payload.clone();
                // Missing blobs only cost search coverage; verification reports them.
                let _ = hydrate(&mut payload, &blobs);
                collect_text(&payload, &mut text);
            }
            if !text.is_empty() {
                tx.prepare_cached("INSERT INTO text_fts (rowid, body) VALUES (?1, ?2)")?
                    .execute(params![event.seq as i64, text])?;
            }
            offset += n as u64;
            next_seq += 1;
            added += 1;
        }
        for (key, value) in [
            ("offset", offset.to_string()),
            ("head", head),
            ("next_seq", next_seq.to_string()),
        ] {
            tx.execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )?;
        }
        tx.commit()?;
        Ok(Some(added))
    }

    pub fn count(&self) -> Result<u64, IndexError> {
        Ok(self
            .conn
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get::<_, i64>(0))?
            as u64)
    }

    pub fn list(&self, filter: &Filter) -> Result<Vec<Row>, IndexError> {
        let mut sql =
            String::from("SELECT seq, ts, topic, source, call_id, cause FROM events WHERE 1=1");
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        if let Some(topic) = &filter.topic {
            sql.push_str(" AND topic LIKE ? ESCAPE '\\'");
            args.push(Box::new(like_pattern(topic)));
        }
        if let Some(plugin) = &filter.plugin {
            sql.push_str(" AND source = ?");
            args.push(Box::new(plugin.clone()));
        }
        if let Some(call_id) = &filter.call_id {
            sql.push_str(" AND call_id = ?");
            args.push(Box::new(call_id.clone()));
        }
        if let Some(since) = filter.since {
            sql.push_str(" AND seq >= ?");
            args.push(Box::new(since as i64));
        }
        sql.push_str(" ORDER BY seq");
        if let Some(limit) = filter.limit {
            sql.push_str(&format!(" LIMIT {limit}"));
        }
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(
            rusqlite::params_from_iter(args.iter().map(AsRef::as_ref)),
            row,
        )?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Full-text search (FTS5 query syntax), best matches first.
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<Row>, IndexError> {
        Ok(self
            .search_ranked(query, limit)?
            .into_iter()
            .map(|(row, _)| row)
            .collect())
    }

    /// [`Index::search`] with each hit's FTS5 rank (lower is better), so hits
    /// from several sessions' indexes can be merged.
    pub fn search_ranked(&self, query: &str, limit: usize) -> Result<Vec<(Row, f64)>, IndexError> {
        let mut stmt = self.conn.prepare(
            "SELECT e.seq, e.ts, e.topic, e.source, e.call_id, e.cause, text_fts.rank
             FROM text_fts JOIN events e ON e.seq = text_fts.rowid
             WHERE text_fts MATCH ?1 ORDER BY rank LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![query, limit as i64], |r| {
            Ok((row(r)?, r.get::<_, f64>(6)?))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The indexed event `seq`, read from the log at its recorded offset,
    /// with blobs inlined.
    pub fn event(&self, seq: u64) -> Result<Option<Event>, IndexError> {
        let offset: Option<i64> = self
            .conn
            .query_row(
                "SELECT offset FROM events WHERE seq = ?1",
                [seq as i64],
                |r| r.get(0),
            )
            .optional()?;
        let Some(offset) = offset else {
            return Ok(None);
        };
        let mut file = File::open(&self.log_path)?;
        file.seek(SeekFrom::Start(offset as u64))?;
        let mut line = String::new();
        BufReader::new(file).read_line(&mut line)?;
        let mut event: Event =
            serde_json::from_str(line.trim_end()).map_err(|source| IndexError::Parse {
                line: seq + 1,
                source,
            })?;
        let _ = hydrate(&mut event.payload, &BlobStore::for_log(&self.log_path));
        Ok(Some(event))
    }
}

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    Ok(Row {
        seq: r.get::<_, i64>(0)? as u64,
        ts: r.get(1)?,
        topic: r.get(2)?,
        source: r.get(3)?,
        call_id: r.get(4)?,
        cause: r.get::<_, Option<i64>>(5)?.map(|c| c as u64),
    })
}

fn hex(bytes: &[u8; 32]) -> String {
    ChainHash(*bytes).to_string()
}

/// `tool.call.*` → `tool.call.%`, with LIKE metacharacters escaped.
fn like_pattern(glob: &str) -> String {
    let mut out = String::new();
    for c in glob.chars() {
        match c {
            '*' => out.push('%'),
            '%' | '_' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out
}

/// Every string in the payload, newline-separated, capped.
fn collect_text(value: &Value, out: &mut String) {
    if out.len() >= MAX_TEXT {
        return;
    }
    match value {
        Value::String(s) => {
            let room = MAX_TEXT - out.len();
            let mut end = s.len().min(room);
            while !s.is_char_boundary(end) {
                end -= 1;
            }
            out.push_str(&s[..end]);
            out.push('\n');
        }
        Value::Array(items) => items.iter().for_each(|v| collect_text(v, out)),
        Value::Object(map) => map.values().for_each(|v| collect_text(v, out)),
        _ => {}
    }
}
