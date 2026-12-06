//! Central, UI-agnostic application state.
//!
//! Implements the rest of brief point A ("umnaya zagruzka soobshcheniy"): only the chat that's
//! actually open keeps its messages in memory here. Switching away from a chat drops its
//! message vector entirely rather than keeping every chat you've ever opened cached forever -
//! re-opening it just pages it back in from TDLib (which still has it; see telegram::messages).
//! The chat LIST itself (titles, previews, unread counts) is small enough to keep for every
//! chat at once - it's the per-message content that gets the aggressive eviction.

use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::telegram::{ChatSummary, Message};

/// Bound the data window per open chat. The window must be meaningfully larger than an older
/// page (40) plus the range the user can be reading inside the previous window, otherwise
/// prepending old history would evict the very anchor row the viewport is restored against.
pub const MAX_OPEN_MESSAGES: usize = 160;

pub struct AppState {
    pub chat_list: Vec<ChatSummary>,
    /// Only ever has ONE entry at a time in the common case - the currently open chat. Kept as
    /// a map (not a single Option) so a brief "open chat B while chat A's send is still in
    /// flight" doesn't require dropping A's in-progress state, but anything not currently
    /// visible gets swept by `evict_hidden`.
    open_chats: HashMap<i64, Vec<Message>>,
    currently_visible_chat: Option<i64>,
    /// Whether the open window currently ends at the chat's newest message. New live messages
    /// are appended only then; a historical window must page forward explicitly or it would
    /// leave a gap and make `newest_loaded_id` skip the unloaded range.
    open_at_live_end: Option<bool>,
    /// Sender-id -> display name, resolved lazily (see telegram::messages) and kept small -
    /// this is the one thing that's fine to keep for the whole session, it's tiny.
    user_names: HashMap<i64, String>,
    /// Last desktop notification per chat, and overall. Used to collapse the burst of
    /// `updateNewMessage`s that arrives after login / on a busy account into a few balloons
    /// instead of one per message.
    last_notified: HashMap<i64, Instant>,
    last_global_notify: Option<Instant>,
    /// App-level switches from the settings screen, persisted in our SQLite settings table.
    notifications_enabled: bool,
    auto_download_media: bool,
}

impl AppState {
    pub fn new() -> Self {
        Self {
            chat_list: Vec::new(),
            open_chats: HashMap::new(),
            currently_visible_chat: None,
            open_at_live_end: None,
            user_names: HashMap::new(),
            last_notified: HashMap::new(),
            last_global_notify: None,
            notifications_enabled: true,
            auto_download_media: true,
        }
    }

    pub fn set_notifications_enabled(&mut self, enabled: bool) {
        self.notifications_enabled = enabled;
    }

    pub fn set_auto_download_media(&mut self, enabled: bool) {
        self.auto_download_media = enabled;
    }

    pub fn auto_download_media(&self) -> bool {
        self.auto_download_media
    }

    pub fn set_chat_list(&mut self, chats: Vec<ChatSummary>) {
        self.chat_list = chats;
    }

    pub fn update_chat_summary(&mut self, updated: ChatSummary) {
        if let Some(existing) = self.chat_list.iter_mut().find(|c| c.id == updated.id) {
            *existing = updated;
        } else {
            self.chat_list.insert(0, updated);
        }
    }

    /// Call when the user opens a chat. Evicts every other chat's message cache first.
    pub fn open_chat(&mut self, chat_id: i64, mut first_page: Vec<Message>) {
        self.evict_hidden(Some(chat_id));
        if first_page.len() > MAX_OPEN_MESSAGES {
            let excess = first_page.len() - MAX_OPEN_MESSAGES;
            first_page.drain(0..excess);
        }
        let last = first_page.last().map(|m| m.id).unwrap_or(0);
        let chat_last = self
            .chat_list
            .iter()
            .find(|c| c.id == chat_id)
            .map(|c| c.last_message_id)
            .unwrap_or(0);
        self.open_at_live_end = Some(chat_last == 0 || last >= chat_last);
        self.open_chats.insert(chat_id, first_page);
        self.currently_visible_chat = Some(chat_id);
    }

    pub fn is_chat_visible(&self, chat_id: i64) -> bool {
        self.currently_visible_chat == Some(chat_id)
    }

    pub fn close_chat(&mut self, chat_id: i64) {
        self.open_chats.remove(&chat_id);
        if self.currently_visible_chat == Some(chat_id) {
            self.currently_visible_chat = None;
            self.open_at_live_end = None;
        }
    }

    /// Prepends an older page (from scrolling up) to a chat already open.
    pub fn prepend_older(&mut self, chat_id: i64, mut older: Vec<Message>) {
        let chat_last = self
            .chat_list
            .iter()
            .find(|c| c.id == chat_id)
            .map(|c| c.last_message_id)
            .unwrap_or(0);
        let mut live = None;
        if let Some(messages) = self.open_chats.get_mut(&chat_id) {
            older.extend(std::mem::take(messages));
            older.sort_by_key(|m| (m.date_unix, m.id));
            older.dedup_by_key(|m| m.id);
            if older.len() > MAX_OPEN_MESSAGES {
                older.truncate(MAX_OPEN_MESSAGES);
            }
            let last = older.last().map(|m| m.id).unwrap_or(0);
            // With no chat-list entry (shared chat opened from a profile/search) we cannot
            // prove the window reaches the newest message; keep the previous live-end flag
            // instead of treating an unknown as live and appending across a gap.
            if chat_last > 0 {
                live = Some(last >= chat_last);
            }
            *messages = older;
        }
        if let Some(live) = live {
            self.open_at_live_end = Some(live);
        }
    }

    /// Replaces the in-memory page after a search jump loads a window around another message.
    pub fn replace_messages(&mut self, chat_id: i64, messages: Vec<Message>) {
        if self.currently_visible_chat == Some(chat_id) {
            let last = messages.last().map(|m| m.id).unwrap_or(0);
            let chat_last = self
                .chat_list
                .iter()
                .find(|c| c.id == chat_id)
                .map(|c| c.last_message_id)
                .unwrap_or(0);
            // A search/date/pinned jump is historical by definition. Do not treat an
            // unknown chat-list entry as live: the bottom button reloads the latest page.
            self.open_at_live_end = Some(chat_last > 0 && last >= chat_last);
            self.open_chats.insert(chat_id, messages);
        }
    }

    pub fn mark_deleted(&mut self, chat_id: i64, message_ids: &[i64]) {
        if let Some(messages) = self.open_chats.get_mut(&chat_id) {
            for message in messages {
                if message_ids.contains(&message.id) {
                    message.is_deleted = true;
                }
            }
        }
    }

    pub fn append_new(&mut self, chat_id: i64, message: Message) {
        // Only the open chat keeps messages in memory; otherwise a busy account would grow
        // `open_chats` with every incoming message from every chat and never evict it.
        // A historical window must not get a present-day message appended: it would create a
        // gap and advance `newest_loaded_id` past the unloaded range.
        if self.currently_visible_chat == Some(chat_id) && self.open_at_live_end == Some(true) {
            let messages = self.open_chats.entry(chat_id).or_default();
            messages.push(message);
            // Do not trim at MAX_OPEN_MESSAGES while the user may be reading old history:
            // dropping the oldest rows moves the pixels above the saved anchor and makes an
            // exact reopen impossible. A generous live cap still bounds a very busy chat.
            if messages.len() > MAX_OPEN_MESSAGES * 2 {
                let excess = messages.len() - MAX_OPEN_MESSAGES * 2;
                messages.drain(0..excess);
            }
        }
    }

    /// Decides whether an incoming message deserves a desktop notification.
    ///
    /// Without this every `updateNewMessage` from every chat produced a balloon: muted chats,
    /// the chat you're currently reading, and messages sent from your own account included.
    /// Also collapses the backlog/burst that arrives right after login.
    pub fn should_notify(&mut self, message: &Message) -> bool {
        if !self.notifications_enabled {
            return false;
        }
        if message.is_outgoing {
            return false;
        }
        if self.currently_visible_chat == Some(message.chat_id) {
            return false;
        }
        // Messages delivered after a reconnect still carry their original date; don't replay
        // an hour of missed history as notifications.
        if message.date_unix > 0 && now_unix().saturating_sub(message.date_unix) > 60 {
            return false;
        }
        let Some(chat) = self.chat_list.iter().find(|c| c.id == message.chat_id) else {
            // Chat list not loaded yet or unknown chat: stay quiet instead of flooding at startup.
            return false;
        };
        if chat.is_muted {
            return false;
        }

        let now = Instant::now();
        // Global cap: a burst across many active channels still collapses into at most one
        // balloon per 10 seconds. Per-chat cap: no more than one per 30 seconds.
        if let Some(last) = self.last_global_notify {
            if now.duration_since(last) < Duration::from_secs(10) {
                return false;
            }
        }
        if let Some(last) = self.last_notified.get(&message.chat_id) {
            if now.duration_since(*last) < Duration::from_secs(30) {
                return false;
            }
        }

        self.last_global_notify = Some(now);
        self.last_notified.insert(message.chat_id, now);
        true
    }

    pub fn find_message(&self, chat_id: i64, message_id: i64) -> Option<Message> {
        self.open_chats
            .get(&chat_id)?
            .iter()
            .find(|m| m.id == message_id)
            .cloned()
    }

    pub fn messages_for(&self, chat_id: i64) -> &[Message] {
        self.open_chats.get(&chat_id).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Appends a newer page loaded after a pinned-message jump.
    pub fn append_newer(&mut self, chat_id: i64, mut newer: Vec<Message>) {
        let chat_last = self
            .chat_list
            .iter()
            .find(|c| c.id == chat_id)
            .map(|c| c.last_message_id)
            .unwrap_or(0);
        if let Some(messages) = self.open_chats.get_mut(&chat_id) {
            messages.append(&mut newer);
            messages.sort_by_key(|m| (m.date_unix, m.id));
            messages.dedup_by_key(|m| m.id);
            if messages.len() > MAX_OPEN_MESSAGES {
                let excess = messages.len() - MAX_OPEN_MESSAGES;
                messages.drain(0..excess);
            }
            let last = messages.last().map(|m| m.id).unwrap_or(0);
            if chat_last > 0 {
                self.open_at_live_end = Some(last >= chat_last);
            }
        }
    }

    pub fn newest_loaded_id(&self, chat_id: i64) -> Option<i64> {
        self.open_chats
            .get(&chat_id)?
            .iter()
            .filter(|m| !m.is_deleted)
            .map(|m| m.id)
            .max()
    }

    pub fn open_message_count(&self, chat_id: i64) -> usize {
        self.open_chats.get(&chat_id).map(Vec::len).unwrap_or(0)
    }

    pub fn oldest_loaded_id(&self, chat_id: i64) -> Option<i64> {
        // Deleted messages restored from the archive can be years older than the boundary of
        // the live history. Paging must continue from the oldest *live* message, otherwise
        // TDLib would skip everything between them.
        self.open_chats
            .get(&chat_id)?
            .iter()
            .filter(|m| !m.is_deleted)
            .map(|m| m.id)
            .min()
    }

    pub fn remember_user_name(&mut self, user_id: i64, name: String) {
        self.user_names.insert(user_id, name);
    }

    pub fn display_name_for_sender(&self, raw_sender_id: &str) -> String {
        raw_sender_id
            .parse::<i64>()
            .ok()
            .and_then(|id| self.user_names.get(&id).cloned())
            .unwrap_or_else(|| raw_sender_id.to_string())
    }

    /// Drops every open chat's messages except `keep` (if given). This is the actual memory
    /// reclaim step - called whenever the visible chat changes, not on a timer, so memory for
    /// a chat you've navigated away from is freed immediately rather than eventually.
    fn evict_hidden(&mut self, keep: Option<i64>) {
        self.open_chats.retain(|id, _| Some(*id) == keep);
    }
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat(id: i64, is_muted: bool) -> ChatSummary {
        ChatSummary {
            id,
            title: format!("chat {id}"),
            unread_count: 0,
            last_message_preview: String::new(),
            last_message_date: 0,
            last_message_id: 0,
            last_message_outgoing: false,
            avatar: None,
            avatar_file_id: None,
            is_muted,
            is_pinned: false,
            last_read_outbox_message_id: 0,
            can_send: true,
            can_send_media: true,
            peer_user_id: None,
            pinned_message_id: 0,
            is_channel: false,
        }
    }

    fn message(chat_id: i64, is_outgoing: bool, date_unix: i64) -> Message {
        Message {
            id: 1,
            chat_id,
            sender_name: String::new(),
            text: "hi".to_string(),
            date_unix,
            is_outgoing,
            photo: None,
            photo_file_id: None,
            thumb_file_id: None,
            sending_state: String::new(),
            views: 0,
            reply_to_message_id: None,
            reply_sender: String::new(),
            reply_preview: String::new(),
            media_file_id: None,
            media_kind: String::new(),
            file_name: String::new(),
            mime_type: String::new(),
            duration_secs: 0,
            waveform: Vec::new(),
            is_voice: false,
            is_video_note: false,
            is_audio: false,
            is_document: false,
            is_service: false,
            service_text: String::new(),
            media_size: 0,
            local_path: String::new(),
            downloaded_size: 0,
            download_completed: false,
            reactions_label: String::new(),
            chosen_reaction: String::new(),
            is_deleted: false,
            sender_user_id: None,
            sender_chat_id: None,
            custom_emoji_ids: Vec::new(),
            custom_emoji_only: false,
        }
    }

    #[test]
    fn notification_policy_filters_noise() {
        let now = now_unix();
        let mut state = AppState::new();
        state.set_chat_list(vec![chat(1, false), chat(2, true), chat(3, false)]);

        assert!(!state.should_notify(&message(2, false, now)), "muted chat");
        assert!(!state.should_notify(&message(1, true, now)), "own message");
        assert!(!state.should_notify(&message(1, false, now - 3600)), "stale backlog");
        assert!(!state.should_notify(&message(99, false, now)), "unknown chat");

        assert!(state.should_notify(&message(1, false, now)), "fresh incoming message");
        assert!(!state.should_notify(&message(1, false, now)), "per-chat cooldown");

        state.open_chat(3, Vec::new());
        assert!(!state.should_notify(&message(3, false, now)), "open chat");
    }

    #[test]
    fn prepending_history_keeps_the_old_boundary_in_the_window() {
        let mut state = AppState::new();
        let first_page: Vec<Message> = (1000..1160)
            .map(|id| {
                let mut m = message(1, false, id);
                m.id = id;
                m
            })
            .collect();
        state.open_chat(1, first_page);
        let older: Vec<Message> = (960..1000)
            .map(|id| {
                let mut m = message(1, false, id);
                m.id = id;
                m
            })
            .collect();
        state.prepend_older(1, older);
        let window = state.messages_for(1);
        assert_eq!(window.len(), MAX_OPEN_MESSAGES);
        assert!(
            window.iter().any(|m| m.id == 1000),
            "the row where the user was reading must survive the window trim"
        );
        assert_eq!(window.first().map(|m| m.id), Some(960));
    }

    fn numbered(chat_id: i64, ids: std::ops::Range<i64>) -> Vec<Message> {
        ids.map(|id| {
            let mut m = message(chat_id, false, id);
            m.id = id;
            m
        })
        .collect()
    }

    #[test]
    fn historical_window_ignores_live_messages() {
        let mut state = AppState::new();
        let mut summary = chat(1, false);
        summary.last_message_id = 2_000;
        state.set_chat_list(vec![summary]);

        // A search/date jump loads a window that does not reach the newest message.
        state.open_chat(1, numbered(1, 1_000..1_160));
        state.replace_messages(1, numbered(1, 1_000..1_160));
        assert!(!state.open_at_live_end.unwrap_or(true));

        let mut live = message(1, false, 2_000);
        live.id = 2_000;
        state.append_new(1, live);
        assert_eq!(state.messages_for(1).last().map(|m| m.id), Some(1_159));

        // Paging older must not turn an unknown/obsolete window into a live one.
        state.prepend_older(1, numbered(1, 960..1_000));
        assert!(!state.open_at_live_end.unwrap_or(true));
    }

    #[test]
    fn unknown_chat_summary_stays_historical_after_prepend() {
        let mut state = AppState::new();
        // A shared chat can be opened before it exists in the lazy chat list.
        state.open_chat(1, numbered(1, 1_160..1_200));
        state.replace_messages(1, numbered(1, 1_000..1_160));
        assert!(!state.open_at_live_end.unwrap_or(true));

        state.prepend_older(1, numbered(1, 960..1_000));
        assert!(
            !state.open_at_live_end.unwrap_or(true),
            "a missing chat-list entry must not be treated as the live end"
        );
    }
}
