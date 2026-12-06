//! Archive of messages Telegram has deleted out from under us.
//!
//! TDLib fires `updateDeleteMessages` with only chat_id + a list of message_ids - the content
//! is already gone by the time we hear about it. So this only works for messages we had already
//! seen (and therefore already had the text/sender of) at some earlier point, e.g. via
//! `telegram::messages::load_latest`. The caller is expected to keep a short-lived in-memory
//! map of recently-seen messages (core/state.rs) and hand us the content at archive time -
//! this module has no way to recover text for a message it never saw.

use rusqlite::{params, OptionalExtension};

use super::database::Database;
use crate::cache::images::{decode_image_bytes, DecodedImage};

#[derive(Debug, Clone)]
pub struct ArchivedMessage {
    pub chat_id: i64,
    pub message_id: i64,
    pub sender_name: String,
    pub text: String,
    pub deleted_at: i64,
    pub original_date: i64,
}

/// One row for the "Deleted messages" screen. Media is the small embedded preview, stored as
/// PNG so a deleted photo/video still has something to show after TDLib forgets the message.
#[derive(Debug, Clone)]
pub struct DeletedChatMessage {
    pub message_id: i64,
    pub sender_name: String,
    pub text: String,
    pub date: i64,
    pub is_outgoing: bool,
    pub image: Option<DecodedImage>,
    pub media_kind: String,
}

#[derive(Debug, Clone)]
pub struct ArchivedEntry {
    pub chat_id: i64,
    pub message_id: i64,
    pub chat_title: String,
    pub sender_name: String,
    pub text: String,
    pub date: i64,
    pub image: Option<DecodedImage>,
    pub media_path: Option<String>,
    pub media_kind: String,
    pub media_file_id: Option<i32>,
    pub media_width: i64,
    pub media_height: i64,
}

pub struct Archive<'a> {
    db: &'a Database,
}

impl<'a> Archive<'a> {
    pub fn new(db: &'a Database) -> Self {
        Self { db }
    }

    pub fn record(
        &self,
        chat_id: i64,
        message_id: i64,
        sender_name: &str,
        text: &str,
        original_date: i64,
    ) -> rusqlite::Result<()> {
        let deleted_at = now_unix();
        self.db.conn().execute(
            "INSERT OR REPLACE INTO archived_messages
                (chat_id, message_id, sender_name, text, deleted_at, original_date)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![chat_id, message_id, sender_name, text, deleted_at, original_date],
        )?;
        Ok(())
    }

    pub fn for_chat(&self, chat_id: i64, limit: i64) -> rusqlite::Result<Vec<ArchivedMessage>> {
        let mut stmt = self.db.conn().prepare(
            "SELECT chat_id, message_id, sender_name, text, deleted_at, original_date
             FROM archived_messages WHERE chat_id = ?1
             ORDER BY deleted_at DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![chat_id, limit], row_to_archived)?;
        rows.collect()
    }

    /// Full-text-ish search (plain LIKE - fine at archive sizes; swap for FTS5 if this ever
    /// needs to handle tens of thousands of rows).
    pub fn search(&self, query: &str, limit: i64) -> rusqlite::Result<Vec<ArchivedMessage>> {
        let pattern = format!("%{query}%");
        let mut stmt = self.db.conn().prepare(
            "SELECT chat_id, message_id, sender_name, text, deleted_at, original_date
             FROM archived_messages WHERE text LIKE ?1
             ORDER BY deleted_at DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![pattern, limit], row_to_archived)?;
        rows.collect()
    }

    /// Store every message we see (text + small media preview). `deleted_at = 0` means "seen,
    /// not deleted"; `mark_deleted` flips it when TDLib reports a deletion.
    pub fn record_message(
        &self,
        chat_id: i64,
        chat_title: &str,
        message_id: i64,
        sender_name: &str,
        text: &str,
        date: i64,
        is_outgoing: bool,
        image: Option<&DecodedImage>,
        media_file_id: Option<i32>,
        media_kind: &str,
    ) -> rusqlite::Result<()> {
        let media = image.and_then(encode_png);
        let (width, height) = image
            .map(|i| (i.width as i64, i.height as i64))
            .unwrap_or((0, 0));
        self.db.conn().execute(
            "INSERT INTO seen_messages
                (chat_id, message_id, chat_title, sender_name, text, date, is_outgoing,
                 deleted_at, media_png, media_width, media_height, media_kind, media_file_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(chat_id, message_id) DO UPDATE SET
                chat_title = excluded.chat_title,
                sender_name = excluded.sender_name,
                text = excluded.text,
                date = excluded.date,
                media_png = COALESCE(excluded.media_png, seen_messages.media_png),
                media_width = CASE WHEN excluded.media_png IS NULL THEN seen_messages.media_width ELSE excluded.media_width END,
                media_height = CASE WHEN excluded.media_png IS NULL THEN seen_messages.media_height ELSE excluded.media_height END,
                media_kind = excluded.media_kind,
                media_file_id = excluded.media_file_id,
                -- Seeing the live message again proves it is not deleted. This also
                -- cleans old false-positive archive rows from previous builds.
                deleted_at = 0",
            params![chat_id, message_id, chat_title, sender_name, text, date, is_outgoing as i64, media, width, height, media_kind, media_file_id],
        )?;
        Ok(())
    }

    /// Upgrade the stored preview once a larger (~320px) thumbnail has been downloaded.
    pub fn update_media(
        &self,
        chat_id: i64,
        message_id: i64,
        image: &DecodedImage,
    ) -> rusqlite::Result<()> {
        let media = encode_png(image);
        self.db.conn().execute(
            "UPDATE seen_messages
             SET media_png = ?1, media_width = ?2, media_height = ?3
             WHERE chat_id = ?4 AND message_id = ?5",
            params![media, image.width as i64, image.height as i64, chat_id, message_id],
        )?;
        Ok(())
    }

    /// One-time cleanup for databases created by older versions that stored 640px previews
    /// inside SQLite and kept media paths for messages that were never deleted.
    pub fn trim_bloated_previews(&self) -> rusqlite::Result<bool> {
        let large = self.db.conn().execute(
            "UPDATE seen_messages SET media_png = NULL, media_width = 0, media_height = 0
             WHERE length(media_png) > 50000",
            [],
        )?;
        self.db
            .conn()
            .execute("UPDATE seen_messages SET media_path = NULL WHERE deleted_at = 0", [])?;
        Ok(large > 0)
    }

    pub fn deleted_media_paths(&self) -> Vec<String> {
        let Ok(mut stmt) = self.db.conn().prepare(
            "SELECT media_path FROM seen_messages
             WHERE deleted_at > 0 AND media_path IS NOT NULL",
        ) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0)) else {
            return Vec::new();
        };
        rows.flatten().collect()
    }

    /// Drop old "seen but not deleted" rows. The archive only needs enough recent history to
    /// catch a message at the moment it is deleted; keeping years of text is pointless.
    pub fn prune_seen(&self, keep_days: i64) -> rusqlite::Result<()> {
        let cutoff = now_unix() - keep_days.max(1) * 86_400;
        self.db.conn().execute(
            "DELETE FROM seen_messages WHERE deleted_at = 0 AND date < ?1",
            params![cutoff],
        )?;
        Ok(())
    }

    pub fn prune_deleted(&self, keep: i64) -> rusqlite::Result<()> {
        self.db.conn().execute(
            "DELETE FROM seen_messages WHERE deleted_at > 0 AND rowid NOT IN
             (SELECT rowid FROM seen_messages WHERE deleted_at > 0
              ORDER BY deleted_at DESC LIMIT ?1)",
            params![keep],
        )?;
        Ok(())
    }

    pub fn media_info(&self, chat_id: i64, message_id: i64) -> Option<(Option<i32>, String)> {
        self.db
            .conn()
            .query_row(
                "SELECT media_file_id, media_kind FROM seen_messages
                 WHERE chat_id = ?1 AND message_id = ?2",
                params![chat_id, message_id],
                |row| Ok((row.get::<_, Option<i64>>(0)?.map(|v| v as i32), row.get::<_, String>(1)?)),
            )
            .optional()
            .ok()
            .flatten()
    }

    pub fn mark_deleted(&self, chat_id: i64, message_id: i64) -> rusqlite::Result<()> {
        self.db.conn().execute(
            "UPDATE seen_messages SET deleted_at = ?1 WHERE chat_id = ?2 AND message_id = ?3",
            params![now_unix(), chat_id, message_id],
        )?;
        Ok(())
    }

    pub fn clear_media_path(&self, path: &str) -> rusqlite::Result<()> {
        self.db.conn().execute(
            "UPDATE seen_messages SET media_path = NULL WHERE media_path = ?1",
            params![path],
        )?;
        Ok(())
    }

    pub fn set_media_path(
        &self,
        chat_id: i64,
        message_id: i64,
        path: &str,
        kind: &str,
    ) -> rusqlite::Result<()> {
        self.db.conn().execute(
            "UPDATE seen_messages SET media_path = ?1, media_kind = ?2
             WHERE chat_id = ?3 AND message_id = ?4",
            params![path, kind, chat_id, message_id],
        )?;
        Ok(())
    }

    /// Clear a false archive deletion once TDLib confirms the message is still live.
    pub fn clear_deleted(&self, chat_id: i64, message_id: i64) -> rusqlite::Result<()> {
        self.db.conn().execute(
            "UPDATE seen_messages SET deleted_at = 0
             WHERE chat_id = ?1 AND message_id = ?2",
            params![chat_id, message_id],
        )?;
        Ok(())
    }

    /// Deleted messages for one chat, with enough data to put them back into the conversation
    /// timeline after the chat is reopened.
    pub fn deleted_for_chat(&self, chat_id: i64, limit: i64) -> rusqlite::Result<Vec<DeletedChatMessage>> {
        let mut stmt = self.db.conn().prepare(
            "SELECT message_id, sender_name, text, date, is_outgoing, media_png, media_kind
             FROM seen_messages WHERE chat_id = ?1 AND deleted_at > 0
             ORDER BY date DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![chat_id, limit], |row| {
            let media: Option<Vec<u8>> = row.get(5)?;
            Ok(DeletedChatMessage {
                message_id: row.get(0)?,
                sender_name: row.get(1)?,
                text: row.get(2)?,
                date: row.get(3)?,
                is_outgoing: row.get::<_, i64>(4)? != 0,
                image: media.as_deref().and_then(decode_image_bytes),
                media_kind: row.get(6)?,
            })
        })?;
        rows.collect()
    }

    pub fn deleted_messages(&self, limit: i64) -> rusqlite::Result<Vec<ArchivedEntry>> {
        let mut stmt = self.db.conn().prepare(
            "SELECT chat_id, message_id, chat_title, sender_name, text, date,
                    media_png, media_path, media_kind, media_file_id,
                    media_width, media_height
             FROM seen_messages WHERE deleted_at > 0
             ORDER BY deleted_at DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit], |row| {
            let media: Option<Vec<u8>> = row.get(6)?;
            Ok(ArchivedEntry {
                chat_id: row.get(0)?,
                message_id: row.get(1)?,
                chat_title: row.get(2)?,
                sender_name: row.get(3)?,
                text: row.get(4)?,
                date: row.get(5)?,
                image: media.as_deref().and_then(decode_image_bytes),
                media_path: row.get(7)?,
                media_kind: row.get(8)?,
                media_file_id: row.get::<_, Option<i64>>(9)?.map(|v| v as i32),
                media_width: row.get(10)?,
                media_height: row.get(11)?,
            })
        })?;
        rows.collect()
    }

    #[allow(dead_code)]
    pub fn get(&self, chat_id: i64, message_id: i64) -> rusqlite::Result<Option<ArchivedMessage>> {
        self.db
            .conn()
            .query_row(
                "SELECT chat_id, message_id, sender_name, text, deleted_at, original_date
                 FROM archived_messages WHERE chat_id = ?1 AND message_id = ?2",
                params![chat_id, message_id],
                row_to_archived,
            )
            .optional()
    }
}

fn row_to_archived(row: &rusqlite::Row) -> rusqlite::Result<ArchivedMessage> {
    Ok(ArchivedMessage {
        chat_id: row.get(0)?,
        message_id: row.get(1)?,
        sender_name: row.get(2)?,
        text: row.get(3)?,
        deleted_at: row.get(4)?,
        original_date: row.get(5)?,
    })
}

fn encode_png(image: &DecodedImage) -> Option<Vec<u8>> {
    let rgba = image::RgbaImage::from_raw(image.width, image.height, image.rgba8.clone())?;
    let dynamic = image::DynamicImage::ImageRgba8(rgba);
    let mut bytes = Vec::new();
    dynamic
        .write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png)
        .ok()?;
    Some(bytes)
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db(name: &str) -> (Database, std::path::PathBuf) {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("mortal-archive-{name}-{stamp}.sqlite3"));
        let db = Database::open(path.to_string_lossy().as_ref()).unwrap();
        (db, path)
    }

    fn record(archive: &Archive<'_>, id: i64, date: i64) {
        archive
            .record_message(1, "Chat", id, "Alice", "text", date, false, None, None, "")
            .unwrap();
    }

    #[test]
    fn seeing_a_live_message_clears_a_false_deleted_row() {
        let (db, path) = temp_db("clear-false");
        let archive = Archive::new(&db);
        record(&archive, 10, 100);
        archive.mark_deleted(1, 10).unwrap();
        assert_eq!(archive.deleted_for_chat(1, 100).unwrap().len(), 1);

        // The live message is seen again: it must disappear from the deleted list.
        record(&archive, 10, 100);
        assert!(archive.deleted_for_chat(1, 100).unwrap().is_empty());
        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn explicit_clear_deleted_and_multiple_dates_are_preserved() {
        let (db, path) = temp_db("dates");
        let archive = Archive::new(&db);
        record(&archive, 20, 100);
        record(&archive, 21, 200);
        record(&archive, 22, 300);
        archive.mark_deleted(1, 20).unwrap();
        archive.mark_deleted(1, 21).unwrap();
        assert_eq!(archive.deleted_for_chat(1, 100).unwrap().len(), 2);
        archive.clear_deleted(1, 21).unwrap();
        let left = archive.deleted_for_chat(1, 100).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].message_id, 20);
        drop(db);
        let _ = std::fs::remove_file(path);
    }
}
