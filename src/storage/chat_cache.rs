//! Persistent cache of the last known chat-list rows. It exists purely so a restart can show
//! the list immediately; TDLib remains the source of truth and replaces it as soon as its own
//! `getChats` response arrives.

use rusqlite::params;

use super::database::Database;
use crate::cache::images::{decode_image_bytes, encode_png};
use crate::telegram::ChatSummary;

pub struct ChatCache<'a> {
    db: &'a Database,
}

impl<'a> ChatCache<'a> {
    pub fn new(db: &'a Database) -> Self {
        Self { db }
    }

    pub fn save(&self, chats: &[ChatSummary]) -> rusqlite::Result<()> {
        let mut stmt = self.db.conn().prepare(
            "INSERT OR REPLACE INTO chat_summary_cache
                (chat_id, title, unread_count, preview, last_date, last_outgoing, is_muted,
                 is_pinned, last_read_outbox, can_send, can_send_media, peer_user_id,
                 pinned_message_id, is_channel, avatar_png, last_message_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
        )?;
        for chat in chats {
            let avatar = chat.avatar.as_ref().and_then(encode_png);
            stmt.execute(params![
                chat.id,
                chat.title,
                chat.unread_count,
                chat.last_message_preview,
                chat.last_message_date,
                chat.last_message_outgoing as i64,
                chat.is_muted as i64,
                chat.is_pinned as i64,
                chat.last_read_outbox_message_id,
                chat.can_send as i64,
                chat.can_send_media as i64,
                chat.peer_user_id,
                chat.pinned_message_id,
                chat.is_channel as i64,
                avatar,
                chat.last_message_id,
            ])?;
        }
        Ok(())
    }

    pub fn load(&self, limit: i64) -> rusqlite::Result<Vec<ChatSummary>> {
        let mut stmt = self.db.conn().prepare(
            "SELECT chat_id, title, unread_count, preview, last_date, last_outgoing, is_muted,
                    is_pinned, last_read_outbox, can_send, can_send_media, peer_user_id,
                    pinned_message_id, is_channel, avatar_png, last_message_id
             FROM chat_summary_cache
             ORDER BY is_pinned DESC, last_date DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit], |row| {
            let avatar: Option<Vec<u8>> = row.get(14)?;
            Ok(ChatSummary {
                id: row.get(0)?,
                title: row.get(1)?,
                unread_count: row.get(2)?,
                last_message_preview: row.get(3)?,
                last_message_date: row.get(4)?,
                last_message_id: row.get(15).unwrap_or(0),
                last_message_outgoing: row.get::<_, i64>(5)? != 0,
                is_muted: row.get::<_, i64>(6)? != 0,
                is_pinned: row.get::<_, i64>(7)? != 0,
                last_read_outbox_message_id: row.get(8)?,
                can_send: row.get::<_, i64>(9)? != 0,
                can_send_media: row.get::<_, i64>(10)? != 0,
                peer_user_id: row.get(11)?,
                pinned_message_id: row.get(12)?,
                is_channel: row.get::<_, i64>(13)? != 0,
                avatar: avatar.as_deref().and_then(decode_image_bytes),
                avatar_file_id: None,
            })
        })?;
        rows.collect()
    }

    pub fn clear(&self) -> rusqlite::Result<()> {
        self.db.conn().execute("DELETE FROM chat_summary_cache", [])?;
        Ok(())
    }

    pub fn prune(&self, keep: i64) -> rusqlite::Result<()> {
        self.db.conn().execute(
            "DELETE FROM chat_summary_cache WHERE chat_id NOT IN
             (SELECT chat_id FROM chat_summary_cache ORDER BY last_date DESC LIMIT ?1)",
            params![keep],
        )?;
        Ok(())
    }
}


