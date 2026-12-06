//! Small key-value store for app-level settings that have nothing to do with a Telegram
//! account (window geometry, theme choice, whether to show the tray icon, etc). Per-account
//! Telegram settings (notification mute state, privacy, etc) belong to TDLib, not here.

use rusqlite::{params, OptionalExtension};

use super::database::Database;

pub struct Settings<'a> {
    db: &'a Database,
}

impl<'a> Settings<'a> {
    pub fn new(db: &'a Database) -> Self {
        Self { db }
    }

    pub fn get(&self, key: &str) -> rusqlite::Result<Option<String>> {
        self.db
            .conn()
            .query_row("SELECT value FROM settings WHERE key = ?1", params![key], |r| r.get(0))
            .optional()
    }

    pub fn get_or(&self, key: &str, default: &str) -> String {
        self.get(key).ok().flatten().unwrap_or_else(|| default.to_string())
    }

    pub fn set(&self, key: &str, value: &str) -> rusqlite::Result<()> {
        self.db.conn().execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn get_bool(&self, key: &str, default: bool) -> bool {
        match self.get(key).ok().flatten().as_deref() {
            Some("1") => true,
            Some("0") => false,
            _ => default,
        }
    }

    pub fn set_bool(&self, key: &str, value: bool) -> rusqlite::Result<()> {
        self.set(key, if value { "1" } else { "0" })
    }
}
