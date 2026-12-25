//! Database operations for clipboard history.

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use wayclip_common::{ContentType, HistoryEntry};

use super::schema;

/// Database handle with connection pooling.
#[derive(Clone)]
pub struct Database {
    conn: Arc<Mutex<Connection>>,
    path: PathBuf,
}

impl Database {
    /// Open the database at the default path.
    pub fn open() -> Result<Self> {
        let path = wayclip_common::database_path();
        Self::open_at(path)
    }

    /// Open the database at a specific path.
    pub fn open_at(path: PathBuf) -> Result<Self> {
        // The history directory must be private (0700), including
        // when it already exists with looser permissions.
        if let Some(parent) = path.parent() {
            wayclip_common::ensure_private_dir(parent)?;
        }

        let conn = Connection::open(&path)?;

        // Enable foreign keys
        conn.execute_batch("PRAGMA foreign_keys = ON")?;

        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
            path,
        };
        db.tighten_file_permissions();
        Ok(db)
    }

    /// Force the database file (and any SQLite -wal/-shm sidecars) to
    /// mode 0600. Also called after migrate(), since opening/migrating
    /// can create sidecar files.
    pub fn tighten_file_permissions(&self) {
        let _ = wayclip_common::set_private_file_permissions(&self.path);
        for suffix in ["-wal", "-shm"] {
            let mut sidecar = self.path.clone().into_os_string();
            sidecar.push(suffix);
            let _ = wayclip_common::set_private_file_permissions(&PathBuf::from(sidecar));
        }
    }

    /// Delete non-pinned entries older than `max_age_days` days.
    /// A value of 0 disables age-based pruning.
    pub fn prune_older_than(&self, max_age_days: u32) -> Result<u64> {
        if max_age_days == 0 {
            return Ok(0);
        }
        let conn = self.conn.lock().unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let cutoff = now - i64::from(max_age_days) * 86_400;
        let rows = conn.execute(
            "DELETE FROM entries WHERE pinned = 0 AND created_at < ?1",
            params![cutoff],
        )?;
        if rows > 0 {
            tracing::debug!("Pruned {} entries older than {} days", rows, max_age_days);
        }
        Ok(rows as u64)
    }

    /// Run database migrations.
    pub fn migrate(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();

        conn.execute_batch(schema::CREATE_ENTRIES_TABLE)?;
        conn.execute_batch(schema::CREATE_CONTENT_TABLE)?;
        conn.execute_batch(schema::CREATE_INDEXES)?;

        // FTS table creation might fail on older SQLite versions
        let _ = conn.execute_batch(schema::CREATE_FTS_TABLE);
        let _ = conn.execute_batch(schema::CREATE_FTS_TRIGGERS);

        Ok(())
    }

    /// Find an entry by its content hash.
    pub fn find_by_hash(&self, hash: &str) -> Result<Option<i64>> {
        let conn = self.conn.lock().unwrap();
        let id: Option<i64> = conn
            .query_row(
                "SELECT id FROM entries WHERE content_hash = ?1",
                params![hash],
                |row| row.get(0),
            )
            .optional()?;
        Ok(id)
    }

    /// Update last_used_at for an entry by hash.
    pub fn touch_by_hash(&self, hash: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;

        conn.execute(
            "UPDATE entries SET last_used_at = ?1, use_count = use_count + 1 WHERE content_hash = ?2",
            params![now, hash],
        )?;
        Ok(())
    }

    /// Update last_used_at for an entry by ID.
    pub fn touch_entry(&self, id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;

        conn.execute(
            "UPDATE entries SET last_used_at = ?1, use_count = use_count + 1 WHERE id = ?2",
            params![now, id],
        )?;
        Ok(())
    }

    /// Insert a new clipboard entry.
    pub fn insert_entry(
        &self,
        hash: &str,
        content_type: ContentType,
        mime_type: &str,
        preview: &str,
        content: &[u8],
    ) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;

        let content_type_str = match content_type {
            ContentType::Text => "text",
            ContentType::Image => "image",
        };

        conn.execute(
            "INSERT INTO entries (content_hash, content_type, mime_type, preview, byte_size, created_at, last_used_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
            params![hash, content_type_str, mime_type, preview, content.len() as i64, now],
        )?;

        let id = conn.last_insert_rowid();

        conn.execute(
            "INSERT INTO content (entry_id, data) VALUES (?1, ?2)",
            params![id, content],
        )?;

        Ok(id)
    }

    /// Get clipboard history.
    pub fn get_history(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        search: Option<&str>,
    ) -> Result<(Vec<HistoryEntry>, u64)> {
        let conn = self.conn.lock().unwrap();
        let limit = limit.unwrap_or(100) as i64;
        let offset = offset.unwrap_or(0) as i64;

        let (entries, total) = if let Some(search) = search {
            // Use FTS search. Quote the user's text as an FTS5 phrase:
            // interpolated raw, characters such as ':' and '-' are parsed
            // as FTS5 query syntax (e.g. "word:" is a column filter), the
            // MATCH then errors, and the error handling below silently
            // turns that into an empty result. Inside a quoted phrase the
            // text is tokenized exactly like the indexed preview, and the
            // trailing * keeps the prefix match on the final token.
            let search_query = format!("\"{}\"*", search.replace('"', "\"\""));

            let total: i64 = conn.query_row(
                "SELECT COUNT(*) FROM entries_fts WHERE entries_fts MATCH ?1",
                params![search_query],
                |row| row.get(0),
            ).unwrap_or(0);

            let mut stmt = conn.prepare(
                "SELECT e.id, e.content_type, e.mime_type, e.preview, e.byte_size, e.created_at, e.pinned
                 FROM entries e
                 INNER JOIN entries_fts fts ON e.id = fts.rowid
                 WHERE entries_fts MATCH ?1
                 ORDER BY e.created_at DESC
                 LIMIT ?2 OFFSET ?3"
            )?;

            let entries: Vec<HistoryEntry> = stmt
                .query_map(params![search_query, limit, offset], |row| {
                    Ok(row_to_entry(row))
                })?
                .filter_map(|r| r.ok())
                .collect();

            (entries, total as u64)
        } else {
            let total: i64 = conn.query_row("SELECT COUNT(*) FROM entries", [], |row| row.get(0))?;

            let mut stmt = conn.prepare(
                "SELECT id, content_type, mime_type, preview, byte_size, created_at, pinned
                 FROM entries
                 ORDER BY created_at DESC
                 LIMIT ?1 OFFSET ?2",
            )?;

            let entries: Vec<HistoryEntry> = stmt
                .query_map(params![limit, offset], |row| Ok(row_to_entry(row)))?
                .filter_map(|r| r.ok())
                .collect();

            (entries, total as u64)
        };

        Ok((entries, total))
    }

    /// Get the content of an entry.
    pub fn get_content(&self, id: i64) -> Result<Option<(String, Vec<u8>)>> {
        let conn = self.conn.lock().unwrap();

        let result: Option<(String, Vec<u8>)> = conn
            .query_row(
                "SELECT e.mime_type, c.data
                 FROM entries e
                 INNER JOIN content c ON e.id = c.entry_id
                 WHERE e.id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;

        Ok(result)
    }

    /// Delete an entry.
    pub fn delete_entry(&self, id: i64) -> Result<bool> {
        let conn = self.conn.lock().unwrap();

        // Content is deleted automatically via CASCADE
        let rows = conn.execute("DELETE FROM entries WHERE id = ?1", params![id])?;
        Ok(rows > 0)
    }

    /// Clear all non-pinned entries.
    pub fn clear_unpinned(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM entries WHERE pinned = 0", [])?;
        Ok(())
    }

    /// Set pinned status.
    pub fn set_pinned(&self, id: i64, pinned: bool) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE entries SET pinned = ?1 WHERE id = ?2",
            params![pinned as i32, id],
        )?;
        Ok(rows > 0)
    }

    /// Count total entries.
    pub fn count_entries(&self) -> Result<u64> {
        let conn = self.conn.lock().unwrap();
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM entries", [], |row| row.get(0))?;
        Ok(count as u64)
    }

    /// Get database size in bytes.
    pub fn database_size(&self) -> Result<u64> {
        let metadata = std::fs::metadata(&self.path)?;
        Ok(metadata.len())
    }

    /// Cleanup old entries to stay within max_entries limit.
    pub fn cleanup(&self, max_entries: u32) -> Result<()> {
        let conn = self.conn.lock().unwrap();

        // Count non-pinned entries
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM entries WHERE pinned = 0",
            [],
            |row| row.get(0),
        )?;

        if count > max_entries as i64 {
            let to_delete = count - max_entries as i64;

            conn.execute(
                "DELETE FROM entries WHERE id IN (
                    SELECT id FROM entries WHERE pinned = 0
                    ORDER BY last_used_at ASC
                    LIMIT ?1
                )",
                params![to_delete],
            )?;

            tracing::debug!("Cleaned up {} old entries", to_delete);
        }

        Ok(())
    }
}

fn row_to_entry(row: &rusqlite::Row) -> HistoryEntry {
    let content_type_str: String = row.get(1).unwrap_or_default();
    let content_type = match content_type_str.as_str() {
        "image" => ContentType::Image,
        _ => ContentType::Text,
    };

    HistoryEntry {
        id: row.get(0).unwrap_or(0),
        content_type,
        mime_type: row.get(2).unwrap_or_default(),
        preview: row.get(3).unwrap_or_default(),
        byte_size: row.get::<_, i64>(4).unwrap_or(0) as u64,
        created_at: row.get(5).unwrap_or(0),
        pinned: row.get::<_, i32>(6).unwrap_or(0) != 0,
        thumbnail: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prune_removes_only_old_unpinned_entries() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_at(dir.path().join("history.db")).unwrap();
        db.migrate().unwrap();

        let old_id = db
            .insert_entry("hash-old", ContentType::Text, "text/plain", "old", b"old")
            .unwrap();
        let new_id = db
            .insert_entry("hash-new", ContentType::Text, "text/plain", "new", b"new")
            .unwrap();

        // Backdate the old entry by 30 days.
        {
            let conn = db.conn.lock().unwrap();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64;
            conn.execute(
                "UPDATE entries SET created_at = ?1 WHERE id = ?2",
                params![now - 30 * 86_400, old_id],
            )
            .unwrap();
        }

        assert_eq!(db.prune_older_than(7).unwrap(), 1);
        assert_eq!(db.count_entries().unwrap(), 1);
        assert!(db.get_content(new_id).unwrap().is_some());
        // 0 days = disabled.
        assert_eq!(db.prune_older_than(0).unwrap(), 0);
    }

    #[test]
    fn database_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.db");
        let db = Database::open_at(path.clone()).unwrap();
        db.migrate().unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "database file mode was {:o}", mode);
    }

    #[test]
    fn search_finds_full_punctuated_text() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_at(dir.path().join("history.db")).unwrap();
        db.migrate().unwrap();

        let sentence = "Meeting notes: deploy at 10:30, don't forget the release-checklist (v2.0)!";
        db.insert_entry(
            "hash-sentence",
            ContentType::Text,
            "text/plain",
            sentence,
            sentence.as_bytes(),
        )
        .unwrap();

        // Searching the entry's full text, punctuation included, finds it.
        let (entries, total) = db.get_history(None, None, Some(sentence)).unwrap();
        assert_eq!(total, 1);
        assert_eq!(entries.len(), 1);

        // Punctuated fragments find it too.
        for q in ["10:30", "release-checklist"] {
            let (entries, total) = db.get_history(None, None, Some(q)).unwrap();
            assert_eq!(total, 1, "query {:?}", q);
            assert_eq!(entries.len(), 1, "query {:?}", q);
        }

        // Simple queries keep working, including last-token prefix match.
        for q in ["Meeting", "Meet", "deploy at"] {
            let (entries, total) = db.get_history(None, None, Some(q)).unwrap();
            assert_eq!(total, 1, "query {:?}", q);
            assert_eq!(entries.len(), 1, "query {:?}", q);
        }
    }

    #[test]
    fn search_finds_url_by_full_text() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_at(dir.path().join("history.db")).unwrap();
        db.migrate().unwrap();

        let url = "https://example.com/path?q=1";
        db.insert_entry("hash-url", ContentType::Text, "text/plain", url, url.as_bytes())
            .unwrap();

        let (entries, total) = db.get_history(None, None, Some(url)).unwrap();
        assert_eq!(total, 1);
        assert_eq!(entries.len(), 1);

        let (entries, total) = db.get_history(None, None, Some("example")).unwrap();
        assert_eq!(total, 1);
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn search_with_no_searchable_tokens_returns_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_at(dir.path().join("history.db")).unwrap();
        db.migrate().unwrap();

        db.insert_entry("hash-x", ContentType::Text, "text/plain", "hello", b"hello")
            .unwrap();

        let (entries, total) = db.get_history(None, None, Some("!!!")).unwrap();
        assert_eq!(total, 0);
        assert!(entries.is_empty());
    }
}
