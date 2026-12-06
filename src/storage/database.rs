//! Our own SQLite database.
//!
//! What does NOT go in here: chat list, message history, user/chat metadata. TDLib already
//! persists all of that in its own database (inside `database_directory`, see telegram::auth)
//! and re-storing it would mean two copies to keep in sync for no benefit. This database is
//! exclusively for the features that are genuinely ours: the deleted-message archive, user
//! notes/labels, and app settings that aren't part of a Telegram account at all (window size,
//! theme, etc).

use rusqlite::Connection;

pub struct Database {
    conn: Connection,
}

impl Database {
    /// Opens (creating if needed) the database at `path` and ensures the schema exists.
    pub fn open(path: &str) -> rusqlite::Result<Self> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;

        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS archived_messages (
                chat_id      INTEGER NOT NULL,
                message_id   INTEGER NOT NULL,
                sender_name  TEXT NOT NULL,
                text         TEXT NOT NULL,
                deleted_at   INTEGER NOT NULL,  -- unix seconds, when WE noticed the deletion
                original_date INTEGER NOT NULL, -- unix seconds, the message's own timestamp
                PRIMARY KEY (chat_id, message_id)
            );
            CREATE INDEX IF NOT EXISTS idx_archive_chat ON archived_messages(chat_id);

            CREATE TABLE IF NOT EXISTS notes (
                chat_id     INTEGER NOT NULL,
                message_id  INTEGER NOT NULL,
                note        TEXT NOT NULL,
                created_at  INTEGER NOT NULL,
                PRIMARY KEY (chat_id, message_id)
            );

            CREATE TABLE IF NOT EXISTS chat_labels (
                chat_id INTEGER PRIMARY KEY,
                label   TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS settings (
                key   TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );

            -- Every message we've seen, so a later updateDeleteMessages can still be shown with
            -- its original text and a small media preview. deleted_at = 0 means "not deleted".
            CREATE TABLE IF NOT EXISTS seen_messages (
                chat_id      INTEGER NOT NULL,
                message_id   INTEGER NOT NULL,
                chat_title   TEXT NOT NULL,
                sender_name  TEXT NOT NULL,
                text         TEXT NOT NULL,
                date         INTEGER NOT NULL,
                is_outgoing  INTEGER NOT NULL DEFAULT 0,
                deleted_at   INTEGER NOT NULL DEFAULT 0,
                media_png    BLOB,
                media_width  INTEGER NOT NULL DEFAULT 0,
                media_height INTEGER NOT NULL DEFAULT 0,
                media_path   TEXT,
                media_kind   TEXT NOT NULL DEFAULT '',
                media_file_id INTEGER,
                PRIMARY KEY (chat_id, message_id)
            );
            CREATE INDEX IF NOT EXISTS idx_seen_deleted ON seen_messages(deleted_at);

            -- Last known chat-list rows + avatar preview, so a restart can paint the list
            -- immediately instead of waiting for loadChats/getChat every time.
            CREATE TABLE IF NOT EXISTS chat_summary_cache (
                chat_id         INTEGER PRIMARY KEY,
                title           TEXT NOT NULL,
                unread_count    INTEGER NOT NULL DEFAULT 0,
                preview         TEXT NOT NULL DEFAULT '',
                last_date       INTEGER NOT NULL DEFAULT 0,
                last_outgoing   INTEGER NOT NULL DEFAULT 0,
                is_muted        INTEGER NOT NULL DEFAULT 0,
                is_pinned       INTEGER NOT NULL DEFAULT 0,
                last_read_outbox INTEGER NOT NULL DEFAULT 0,
                can_send        INTEGER NOT NULL DEFAULT 1,
                can_send_media  INTEGER NOT NULL DEFAULT 1,
                peer_user_id    INTEGER,
                pinned_message_id INTEGER NOT NULL DEFAULT 0,
                is_channel      INTEGER NOT NULL DEFAULT 0,
                avatar_png      BLOB,
                last_message_id INTEGER NOT NULL DEFAULT 0
            );
            "#,
        )?;

        // Migrate databases created by 0.3.0 before full-media archiving existed.
        let mut has_media_path = false;
        if let Ok(mut stmt) = conn.prepare("PRAGMA table_info(seen_messages)") {
            if let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(1)) {
                for name in rows.flatten() {
                    if name == "media_path" {
                        has_media_path = true;
                    }
                }
            }
        }
        if !has_media_path {
            let _ = conn.execute_batch(
                "ALTER TABLE seen_messages ADD COLUMN media_path TEXT;
                 ALTER TABLE seen_messages ADD COLUMN media_kind TEXT NOT NULL DEFAULT '';
                 ALTER TABLE seen_messages ADD COLUMN media_file_id INTEGER;",
            );
        }

        let mut has_last_message_id = false;
        if let Ok(mut stmt) = conn.prepare("PRAGMA table_info(chat_summary_cache)") {
            if let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(1)) {
                for name in rows.flatten() {
                    if name == "last_message_id" {
                        has_last_message_id = true;
                    }
                }
            }
        }
        if !has_last_message_id {
            let _ = conn.execute(
                "ALTER TABLE chat_summary_cache ADD COLUMN last_message_id INTEGER NOT NULL DEFAULT 0",
                [],
            );
        }

        Ok(Self { conn })
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Reclaim disk space after deleting large BLOB rows (e.g. the old 640px previews).
    pub fn vacuum(&self) -> rusqlite::Result<()> {
        self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); VACUUM;")
    }
}
