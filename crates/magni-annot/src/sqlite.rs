//! SQLite [`AnnotationStore`] (first production backend, decision D2).

use crate::store::{AnnotationStore, FileId, FileRow, SCHEMA_VERSION, path_key, tag_key};
use anyhow::{Context, Result, anyhow, bail};
use magni_proto::{FileNote, Highlight, SavedSearch};
use rusqlite::{Connection, OptionalExtension, Row, params};
use std::path::Path;

/// Numbered migrations; entry `i` upgrades schema version `i` to `i + 1`.
/// Never edit a shipped entry — append a new one and bump [`SCHEMA_VERSION`].
const MIGRATIONS: &[&str] = &[
    // 0 -> 1: initial canonical schema.
    r#"
    CREATE TABLE files (
        id               INTEGER PRIMARY KEY AUTOINCREMENT,
        volume_id        TEXT    NOT NULL,
        rel_path         TEXT    NOT NULL,
        path_key         TEXT    NOT NULL,
        content_hash     TEXT,
        size             INTEGER NOT NULL,
        mtime_ms         INTEGER NOT NULL,
        missing_since_ms INTEGER,
        created_ms       INTEGER NOT NULL,
        UNIQUE (volume_id, path_key)
    );
    CREATE INDEX files_by_hash ON files (content_hash);
    CREATE TABLE tags (
        file_id INTEGER NOT NULL REFERENCES files (id) ON DELETE CASCADE,
        tag_key TEXT    NOT NULL,
        tag     TEXT    NOT NULL,
        PRIMARY KEY (file_id, tag_key)
    ) WITHOUT ROWID;
    CREATE INDEX tags_by_key ON tags (tag_key);
    CREATE TABLE notes (
        file_id    INTEGER PRIMARY KEY REFERENCES files (id) ON DELETE CASCADE,
        body       TEXT    NOT NULL,
        updated_ms INTEGER NOT NULL
    );
    CREATE TABLE highlights (
        id         INTEGER PRIMARY KEY AUTOINCREMENT,
        file_id    INTEGER NOT NULL REFERENCES files (id) ON DELETE CASCADE,
        quote      TEXT    NOT NULL,
        prefix     TEXT    NOT NULL DEFAULT '',
        suffix     TEXT    NOT NULL DEFAULT '',
        start_pos  INTEGER,
        end_pos    INTEGER,
        page       INTEGER,
        color      TEXT,
        comment    TEXT,
        created_ms INTEGER NOT NULL
    );
    CREATE INDEX highlights_by_file ON highlights (file_id);
    CREATE TABLE saved_searches (
        name       TEXT PRIMARY KEY,
        query      TEXT    NOT NULL,
        mode       TEXT,
        scope      TEXT,
        created_ms INTEGER NOT NULL,
        updated_ms INTEGER NOT NULL
    );
    "#,
];

const _: () = assert!(MIGRATIONS.len() == SCHEMA_VERSION as usize);

pub struct SqliteStore {
    conn: Connection,
}

impl SqliteStore {
    /// Open (creating if needed) and migrate to [`SCHEMA_VERSION`].
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("creating {}", dir.display()))?;
        }
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "foreign_keys", true)?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        let mut store = Self { conn };
        store.migrate()?;
        Ok(store)
    }

    fn migrate(&mut self) -> Result<()> {
        let current: u32 = self.conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if current > SCHEMA_VERSION {
            bail!(
                "annotation database has schema v{current}, newer than this MyMagni (v{SCHEMA_VERSION}); \
                 upgrade MyMagni or restore from a JSON export"
            );
        }
        for v in current..SCHEMA_VERSION {
            let tx = self.conn.transaction()?;
            tx.execute_batch(MIGRATIONS[v as usize])
                .with_context(|| format!("annotation schema migration {v} -> {}", v + 1))?;
            tx.pragma_update(None, "user_version", v + 1)?;
            tx.commit()?;
            tracing::info!(from = v, to = v + 1, "migrated annotation database");
        }
        Ok(())
    }
}

const FILE_COLS: &str =
    "id, volume_id, rel_path, content_hash, size, mtime_ms, missing_since_ms, created_ms";
const HL_COLS: &str =
    "id, quote, prefix, suffix, start_pos, end_pos, page, color, comment, created_ms";

fn file_row(r: &Row<'_>) -> rusqlite::Result<FileRow> {
    Ok(FileRow {
        id: r.get(0)?,
        volume_id: r.get(1)?,
        rel_path: r.get(2)?,
        content_hash: r.get(3)?,
        size: r.get::<_, i64>(4)? as u64,
        mtime_ms: r.get(5)?,
        missing_since_ms: r.get(6)?,
        created_ms: r.get(7)?,
    })
}

fn highlight_row(r: &Row<'_>) -> rusqlite::Result<Highlight> {
    Ok(Highlight {
        id: r.get(0)?,
        quote: r.get(1)?,
        prefix: r.get(2)?,
        suffix: r.get(3)?,
        start: r.get::<_, Option<i64>>(4)?.map(|v| v as u64),
        end: r.get::<_, Option<i64>>(5)?.map(|v| v as u64),
        page: r.get::<_, Option<i64>>(6)?.map(|v| v as u32),
        color: r.get(7)?,
        comment: r.get(8)?,
        created_ms: r.get(9)?,
    })
}

fn saved_row(r: &Row<'_>) -> rusqlite::Result<SavedSearch> {
    Ok(SavedSearch {
        name: r.get(0)?,
        query: r.get(1)?,
        mode: r.get(2)?,
        scope: r.get(3)?,
        created_ms: r.get(4)?,
        updated_ms: r.get(5)?,
    })
}

impl AnnotationStore for SqliteStore {
    fn backend(&self) -> &'static str {
        "sqlite"
    }

    fn schema_version(&self) -> Result<u32> {
        Ok(self.conn.pragma_query_value(None, "user_version", |r| r.get(0))?)
    }

    fn begin(&mut self) -> Result<()> {
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        Ok(())
    }

    fn commit(&mut self) -> Result<()> {
        self.conn.execute_batch("COMMIT")?;
        Ok(())
    }

    fn rollback(&mut self) -> Result<()> {
        self.conn.execute_batch("ROLLBACK")?;
        Ok(())
    }

    fn file_by_path(&self, volume_id: &str, rel_path: &str) -> Result<Option<FileRow>> {
        Ok(self
            .conn
            .prepare_cached(&format!(
                "SELECT {FILE_COLS} FROM files WHERE volume_id = ?1 AND path_key = ?2"
            ))?
            .query_row(params![volume_id, path_key(rel_path)], file_row)
            .optional()?)
    }

    fn file_by_id(&self, id: FileId) -> Result<Option<FileRow>> {
        Ok(self
            .conn
            .prepare_cached(&format!("SELECT {FILE_COLS} FROM files WHERE id = ?1"))?
            .query_row([id], file_row)
            .optional()?)
    }

    fn files(&self) -> Result<Vec<FileRow>> {
        let mut stmt = self
            .conn
            .prepare_cached(&format!("SELECT {FILE_COLS} FROM files ORDER BY id"))?;
        let rows = stmt.query_map([], file_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn insert_file(&mut self, row: &FileRow) -> Result<FileId> {
        self.conn
            .prepare_cached(
                "INSERT INTO files (volume_id, rel_path, path_key, content_hash, size, mtime_ms, \
                 missing_since_ms, created_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?
            .execute(params![
                row.volume_id,
                row.rel_path,
                path_key(&row.rel_path),
                row.content_hash,
                row.size as i64,
                row.mtime_ms,
                row.missing_since_ms,
                row.created_ms
            ])
            .with_context(|| format!("inserting {}:{}", row.volume_id, row.rel_path))?;
        Ok(self.conn.last_insert_rowid())
    }

    fn update_file(&mut self, row: &FileRow) -> Result<()> {
        let n = self
            .conn
            .prepare_cached(
                "UPDATE files SET volume_id = ?2, rel_path = ?3, path_key = ?4, content_hash = ?5, \
                 size = ?6, mtime_ms = ?7, missing_since_ms = ?8, created_ms = ?9 WHERE id = ?1",
            )?
            .execute(params![
                row.id,
                row.volume_id,
                row.rel_path,
                path_key(&row.rel_path),
                row.content_hash,
                row.size as i64,
                row.mtime_ms,
                row.missing_since_ms,
                row.created_ms
            ])?;
        if n == 0 {
            bail!("no file with id {}", row.id);
        }
        Ok(())
    }

    fn delete_file(&mut self, id: FileId) -> Result<()> {
        self.conn
            .prepare_cached("DELETE FROM files WHERE id = ?1")?
            .execute([id])?;
        Ok(())
    }

    fn tags_of(&self, id: FileId) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT tag FROM tags WHERE file_id = ?1 ORDER BY tag_key")?;
        let rows = stmt.query_map([id], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn set_tags(&mut self, id: FileId, tags: &[String]) -> Result<()> {
        if self.file_by_id(id)?.is_none() {
            bail!("no file with id {id}");
        }
        self.conn
            .prepare_cached("DELETE FROM tags WHERE file_id = ?1")?
            .execute([id])?;
        let mut stmt = self
            .conn
            .prepare_cached("INSERT OR REPLACE INTO tags (file_id, tag_key, tag) VALUES (?1, ?2, ?3)")?;
        for t in tags {
            stmt.execute(params![id, tag_key(t), t])?;
        }
        Ok(())
    }

    fn all_tags(&self) -> Result<Vec<(FileId, String)>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT file_id, tag FROM tags ORDER BY file_id, tag_key")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn note_of(&self, id: FileId) -> Result<Option<FileNote>> {
        Ok(self
            .conn
            .prepare_cached("SELECT body, updated_ms FROM notes WHERE file_id = ?1")?
            .query_row([id], |r| {
                Ok(FileNote {
                    body: r.get(0)?,
                    updated_ms: r.get(1)?,
                })
            })
            .optional()?)
    }

    fn set_note(&mut self, id: FileId, note: Option<&FileNote>) -> Result<()> {
        if self.file_by_id(id)?.is_none() {
            bail!("no file with id {id}");
        }
        match note {
            Some(n) => self
                .conn
                .prepare_cached(
                    "INSERT INTO notes (file_id, body, updated_ms) VALUES (?1, ?2, ?3) \
                     ON CONFLICT (file_id) DO UPDATE SET body = ?2, updated_ms = ?3",
                )?
                .execute(params![id, n.body, n.updated_ms])?,
            None => self
                .conn
                .prepare_cached("DELETE FROM notes WHERE file_id = ?1")?
                .execute([id])?,
        };
        Ok(())
    }

    fn highlights_of(&self, id: FileId) -> Result<Vec<Highlight>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {HL_COLS} FROM highlights WHERE file_id = ?1 ORDER BY id"
        ))?;
        let rows = stmt.query_map([id], highlight_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn insert_highlight(&mut self, file: FileId, h: &Highlight) -> Result<i64> {
        if self.file_by_id(file)?.is_none() {
            bail!("no file with id {file}");
        }
        let keep_id = h.id > 0 && self.highlight_owner(h.id)?.is_none();
        self.conn
            .prepare_cached(
                "INSERT INTO highlights (id, file_id, quote, prefix, suffix, start_pos, end_pos, \
                 page, color, comment, created_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            )?
            .execute(params![
                keep_id.then_some(h.id),
                file,
                h.quote,
                h.prefix,
                h.suffix,
                h.start.map(|v| v as i64),
                h.end.map(|v| v as i64),
                h.page.map(|v| v as i64),
                h.color,
                h.comment,
                h.created_ms
            ])?;
        Ok(self.conn.last_insert_rowid())
    }

    fn highlight_owner(&self, id: i64) -> Result<Option<FileId>> {
        Ok(self
            .conn
            .prepare_cached("SELECT file_id FROM highlights WHERE id = ?1")?
            .query_row([id], |r| r.get(0))
            .optional()?)
    }

    fn delete_highlight(&mut self, id: i64) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached("DELETE FROM highlights WHERE id = ?1")?
            .execute([id])?
            > 0)
    }

    fn saved_searches(&self) -> Result<Vec<SavedSearch>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT name, query, mode, scope, created_ms, updated_ms FROM saved_searches ORDER BY name",
        )?;
        let rows = stmt.query_map([], saved_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn put_saved_search(&mut self, s: &SavedSearch) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO saved_searches (name, query, mode, scope, created_ms, updated_ms) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT (name) DO UPDATE SET \
                 query = ?2, mode = ?3, scope = ?4, created_ms = ?5, updated_ms = ?6",
            )?
            .execute(params![s.name, s.query, s.mode, s.scope, s.created_ms, s.updated_ms])?;
        Ok(())
    }

    fn delete_saved_search(&mut self, name: &str) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached("DELETE FROM saved_searches WHERE name = ?1")?
            .execute([name])?
            > 0)
    }

    fn clear(&mut self) -> Result<()> {
        // AUTOINCREMENT keeps sqlite_sequence, so ids are never reused.
        self.conn
            .execute_batch("DELETE FROM saved_searches; DELETE FROM files;")
            .map_err(|e| anyhow!(e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_fresh_db_and_refuses_newer_schema() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.sqlite");
        {
            let s = SqliteStore::open(&path).unwrap();
            assert_eq!(s.schema_version().unwrap(), SCHEMA_VERSION);
        }
        // Re-open is a no-op migration.
        SqliteStore::open(&path).unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1).unwrap();
        }
        let err = SqliteStore::open(&path).err().unwrap().to_string();
        assert!(err.contains("newer"), "{err}");
    }

    #[test]
    fn persists_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.sqlite");
        let id = {
            let mut s = SqliteStore::open(&path).unwrap();
            let id = s
                .insert_file(&FileRow {
                    id: 0,
                    volume_id: "v".into(),
                    rel_path: "Notes/A.md".into(),
                    content_hash: Some("h".into()),
                    size: 3,
                    mtime_ms: 1,
                    missing_since_ms: None,
                    created_ms: 1,
                })
                .unwrap();
            s.set_tags(id, &["Work".into()]).unwrap();
            id
        };
        let s = SqliteStore::open(&path).unwrap();
        assert_eq!(s.file_by_path("v", "notes/a.MD").unwrap().unwrap().id, id);
        assert_eq!(s.tags_of(id).unwrap(), vec!["Work".to_string()]);
    }
}
