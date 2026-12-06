//! Message history, loaded in bounded pages rather than all at once.
//!
//! Opening a chat loads one page (`PAGE_SIZE` messages) ending at the newest message; scrolling
//! to the top of the conversation asks for the next page older than whatever we've already got
//! (see `ui/conversation.slint`'s `scrolled` handler and `core::app`'s load-older command).
//! Sender display names are resolved lazily through `getUser` and cached for the session, so a
//! busy group does not issue one lookup per message.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use super::client::TdClient;
use crate::cache::images::{
    base64_decode, decode_base64_image, decode_image_bytes, encode_png, DecodedImage,
};
use crate::cache::lru::ByteBoundedLru;
use crate::platform::files;

pub const PAGE_SIZE: i32 = 100;
/// Older pages are intentionally smaller than the bounded open window. Prepending half a
/// window keeps the visible anchor inside the 100-message window after the newest rows are
/// dropped; a full 100+100 merge would evict the very message the user is looking at.
pub const OLDER_PAGE_LIMIT: i32 = 40;

#[derive(Debug, Clone)]
pub struct Message {
    pub id: i64,
    pub chat_id: i64,
    pub sender_name: String,
    pub text: String,
    pub date_unix: i64,
    pub is_outgoing: bool,
    /// Low-resolution preview embedded in the message (photo/video minithumbnail).
    pub photo: Option<DecodedImage>,
    /// Set only for photo/video messages; the actual full-size bytes are fetched lazily through
    /// cache::images, never eagerly here.
    pub photo_file_id: Option<i32>,
    /// A ~320px file id used for the in-bubble thumbnail that is downloaded in the background.
    pub thumb_file_id: Option<i32>,
    /// "", "pending" or "failed" - from TDLib's `sending_state`.
    pub sending_state: String,
    pub views: i64,
    pub reply_to_message_id: Option<i64>,
    pub reply_sender: String,
    pub reply_preview: String,
    /// TDLib file id of the full media (photo/video/...), used by the deletion archive.
    pub media_file_id: Option<i32>,
    pub media_kind: String,
    pub file_name: String,
    pub mime_type: String,
    /// Duration of voice/audio/video-note media in seconds (0 when unknown).
    pub duration_secs: i32,
    /// 5-bit waveform amplitudes (1-31), resampled for the in-bubble voice waveform.
    pub waveform: Vec<i32>,
    pub is_voice: bool,
    pub is_video_note: bool,
    pub is_audio: bool,
    pub is_document: bool,
    pub is_service: bool,
    /// Readable text for `messageService` rows (e.g. "pinned a message").
    pub service_text: String,
    /// Size of the full media file in bytes, when TDLib already knows it.
    pub media_size: i64,
    /// TDLib's local cache path when the file is already downloaded.
    pub local_path: String,
    pub downloaded_size: i64,
    pub download_completed: bool,
    /// Human-readable reaction summary, e.g. "👍 3  ❤️ 1".
    pub reactions_label: String,
    /// The reaction chosen by the current user, if any. Used to toggle it off.
    pub chosen_reaction: String,
    /// Kept visible in the conversation after Telegram deletes it.
    pub is_deleted: bool,
    pub sender_user_id: Option<i64>,
    pub sender_chat_id: Option<i64>,
    /// Custom emoji entities in document order (TDLib `textEntityTypeCustomEmoji`).
    pub custom_emoji_ids: Vec<i64>,
    /// True when the message consists only of custom emoji (and whitespace), so the large
    /// bubble-free renderer can use the real TDLib artwork.
    pub custom_emoji_only: bool,
}

#[derive(Debug, Clone, Copy)]
pub enum MediaKind {
    Photo,
    Video,
    Animation,
    Document,
}

#[derive(Clone)]
pub struct Messages {
    client: TdClient,
    page_size: Arc<std::sync::atomic::AtomicI32>,
    user_names: Arc<Mutex<HashMap<i64, String>>>,
    chat_names: Arc<Mutex<HashMap<i64, String>>>,
    /// Keyed by (chat_id, message_id), never by TDLib file id: a file id can be reused for
    /// different media after TDLib recreates its local file database.
    photo_thumbs: Arc<Mutex<ByteBoundedLru<(i64, i64), DecodedImage>>>,
    /// Real custom-emoji thumbnails keyed by TDLib `custom_emoji_id` (global, not per chat).
    custom_emojis: Arc<Mutex<ByteBoundedLru<i64, DecodedImage>>>,
    /// Last `total_count` reported by TDLib for each chat's history. Used to avoid painting a
    /// one-message page while TDLib is still opening the chat.
    chat_totals: Arc<Mutex<HashMap<i64, i64>>>,
}

impl Messages {
    pub fn new(client: TdClient) -> Self {
        Self {
            client,
            page_size: Arc::new(std::sync::atomic::AtomicI32::new(PAGE_SIZE)),
            user_names: Arc::new(Mutex::new(HashMap::new())),
            chat_names: Arc::new(Mutex::new(HashMap::new())),
            photo_thumbs: Arc::new(Mutex::new(ByteBoundedLru::new(48 * 1024 * 1024))),
            custom_emojis: Arc::new(Mutex::new(ByteBoundedLru::new(8 * 1024 * 1024))),
            chat_totals: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Change the history page size without rebuilding the client. Settings exposes this to
    /// users who want fewer rows per request or a larger window.
    pub fn set_page_size(&self, size: i32) {
        self.page_size
            .store(size.clamp(20, 500), std::sync::atomic::Ordering::Relaxed);
    }

    pub fn page_size(&self) -> i32 {
        self.page_size.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Download and decode a photo/video thumbnail (~320px) through TDLib. Cached by the
    /// owning chat+message, so a reused TDLib file id can never paint another message's photo.
    pub async fn load_photo_thumb(
        &self,
        chat_id: i64,
        message_id: i64,
        file_id: i32,
    ) -> Option<DecodedImage> {
        let key = (chat_id, message_id);
        {
            let mut cache = self.photo_thumbs.lock().unwrap();
            if let Some(cached) = cache.get(&key).cloned() {
                return Some(cached);
            }
        }

        let cache_path = files::thumb_cache_dir().join(format!("{chat_id}_{message_id}.png"));
        if let Ok(bytes) = tokio::fs::read(&cache_path).await {
            if let Some(decoded) = crate::cache::images::decode_image_bytes(&bytes) {
                let size = decoded.rgba8.len();
                self.photo_thumbs
                    .lock()
                    .unwrap()
                    .put(key, decoded.clone(), size);
                return Some(decoded);
            }
        }

        // Network hiccups shouldn't leave a channel photo blurry forever. Retry once with a
        // fresh TDLib request; the second attempt usually hits the already-started download.
        for attempt in 0..2 {
            let Ok(resp) = self
                .client
                .call(
                    "downloadFile",
                    json!({
                        "file_id": file_id,
                        "priority": 16,
                        "offset": 0,
                        "limit": 0,
                        "synchronous": true,
                    }),
                    std::time::Duration::from_secs(15),
                )
                .await
            else {
                if attempt == 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                }
                continue;
            };

            let Some(path) = resp
                .get("local")
                .and_then(|l| l.get("path"))
                .and_then(Value::as_str)
                .filter(|p| !p.is_empty())
            else {
                if attempt == 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                }
                continue;
            };
            if let Ok(bytes) = tokio::fs::read(path).await {
                if let Some(decoded) = crate::cache::images::decode_image_bytes(&bytes) {
                    if let Some(png) = encode_png(&decoded) {
                        let _ = tokio::fs::write(&cache_path, png).await;
                    }
                    let size = decoded.rgba8.len();
                    self.photo_thumbs
                        .lock()
                        .unwrap()
                        .put(key, decoded.clone(), size);
                    return Some(decoded);
                }
            }
            if attempt == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            }
        }
        None
    }

    /// Fetch the static thumbnail TDLib exposes for a premium custom emoji. Custom emoji files
    /// can be TGS/WebM Lottie animations; the thumbnail is a static WebP/PNG that Slint can
    /// paint in the large-emoji row without pulling a Lottie runtime into the app.
    pub async fn load_custom_emoji(&self, custom_emoji_id: i64) -> Option<DecodedImage> {
        if let Some(cached) = self
            .custom_emojis
            .lock()
            .unwrap()
            .get(&custom_emoji_id)
            .cloned()
        {
            return Some(cached);
        }
        let resp = self
            .client
            .call(
                "getCustomEmojiStickers",
                json!({ "custom_emoji_ids": [custom_emoji_id] }),
                Duration::from_secs(10),
            )
            .await
            .ok()?;
        if resp.get("@type").and_then(Value::as_str) == Some("error") {
            log::debug!("getCustomEmojiStickers({custom_emoji_id}) failed: {resp}");
            return None;
        }
        let sticker = resp
            .get("stickers")
            .and_then(Value::as_array)
            .and_then(|items| items.first())?;
        let mut decoded = None;
        if let Some(file_id) = sticker
            .get("thumbnail")
            .and_then(|t| t.get("file"))
            .and_then(|f| f.get("id"))
            .and_then(Value::as_i64)
        {
            let file_id = file_id as i32;
            if let Ok(download) = self
                .client
                .call(
                    "downloadFile",
                    json!({
                        "file_id": file_id,
                        "priority": 32,
                        "offset": 0,
                        "limit": 0,
                        "synchronous": true,
                    }),
                    Duration::from_secs(60),
                )
                .await
            {
                if let Some(path) = download
                    .get("local")
                    .and_then(|l| l.get("path"))
                    .and_then(Value::as_str)
                    .filter(|p| !p.is_empty())
                {
                    if let Ok(bytes) = tokio::fs::read(path).await {
                        decoded = decode_image_bytes(&bytes);
                    }
                }
            }
        }
        if decoded.is_none() {
            decoded = sticker
                .get("minithumbnail")
                .and_then(|t| t.get("data"))
                .and_then(Value::as_str)
                .and_then(decode_base64_image);
        }
        if let Some(image) = &decoded {
            self.custom_emojis.lock().unwrap().put(
                custom_emoji_id,
                image.clone(),
                image.rgba8.len(),
            );
        }
        decoded
    }

    /// Download the full-size photo into TDLib's local file cache without decoding it.
    /// Only called while the auto-download setting is on: by the time the user taps the
    /// preview, the file is already on disk, so opening it needs no extra network wait.
    pub async fn prefetch_full_photo(&self, file_id: i32) {
        let Ok(info) = self
            .client
            .call(
                "getFile",
                json!({ "file_id": file_id }),
                std::time::Duration::from_secs(5),
            )
            .await
        else {
            return;
        };
        if info
            .get("local")
            .and_then(|local| local.get("is_downloading_completed"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return;
        }
        let size = info.get("size").and_then(Value::as_i64).unwrap_or(0);
        // Don't silently burn data on pathological files; normal Telegram photos are far below
        // this. Videos and documents are never auto-fetched here.
        if size > 64 * 1024 * 1024 {
            return;
        }
        let _ = self
            .client
            .call(
                "downloadFile",
                json!({
                    "file_id": file_id,
                    "priority": 4,
                    "offset": 0,
                    "limit": 0,
                    "synchronous": true,
                }),
                std::time::Duration::from_secs(300),
            )
            .await;
    }

    /// TDLib's date jump. Returns the newest message at or before `date`.
    pub async fn message_by_date(&self, chat_id: i64, date: i64) -> Option<Message> {
        let resp = self
            .client
            .call(
                "getChatMessageByDate",
                json!({ "chat_id": chat_id, "date": date as i32 }),
                Duration::from_secs(10),
            )
            .await
            .ok()?;
        if resp.get("@type").and_then(Value::as_str) == Some("error") {
            log::debug!("getChatMessageByDate({date}) failed: {resp}");
            return None;
        }
        parse_message(chat_id, &resp)
    }

    /// Find the oldest message date without walking all history. getChatMessageByDate is
    /// monotonic: it returns 404 before the first message and a message thereafter.
    pub async fn oldest_message_date(&self, chat_id: i64, newest: i64) -> i64 {
        if newest <= 0 {
            return 0;
        }
        let mut lo = 1_000_000_000i64.min(newest);
        let mut hi = newest;
        for _ in 0..20 {
            if hi.saturating_sub(lo) <= 86_400 {
                break;
            }
            let mid = lo + (hi - lo) / 2;
            if self.message_by_date(chat_id, mid).await.is_some() {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        self.message_by_date(chat_id, hi)
            .await
            .map(|m| m.date_unix)
            .unwrap_or(lo)
    }

    pub fn total_count(&self, chat_id: i64) -> i64 {
        self.chat_totals
            .lock()
            .unwrap()
            .get(&chat_id)
            .copied()
            .unwrap_or(0)
    }

    /// First page for a chat: the most recent `PAGE_SIZE` messages.
    pub async fn load_latest(&self, chat_id: i64) -> Result<Vec<Message>, String> {
        self.load_page(chat_id, 0, 0).await
    }

    /// Like `load_latest`, but waits briefly for TDLib to finish opening the chat. TDLib often
    /// answers the first `getChatHistory` with the single locally known message, then 51, then
    /// the full page. Painting that first message and immediately replacing it made the whole
    /// conversation visibly jump. Wait until the page is at least a screenful or has reached the
    /// chat's reported total count, with a hard 1.5 s cap.
    pub async fn load_latest_for_open(&self, chat_id: i64) -> Result<Vec<Message>, String> {
        let mut best = self.load_latest(chat_id).await?;
        let mut last_total = self
            .chat_totals
            .lock()
            .unwrap()
            .get(&chat_id)
            .copied()
            .unwrap_or(0);
        if best.len() >= self.page_size() as usize {
            return Ok(best);
        }
        for _ in 0..5 {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let Ok(page) = self.load_latest(chat_id).await else {
                break;
            };
            if page.len() > best.len() {
                best = page;
            }
            let total = self
                .chat_totals
                .lock()
                .unwrap()
                .get(&chat_id)
                .copied()
                .unwrap_or(0);
            if total > 0 && best.len() as i64 >= total && total <= 10 {
                break;
            }
            // Require one stable total probe before accepting a page. TDLib often reports
            // total=51 for a 100-message chat first; breaking there left the first paint at 51
            // and then visibly replaced it with 100.
            if best.len() >= 20 && total > 0 && total == last_total && best.len() as i64 >= total {
                break;
            }
            last_total = total;
        }
        Ok(best)
    }

    /// Next page older than `oldest_loaded_message_id` (pass the smallest `id` you currently
    /// have for this chat). TDLib message IDs decrease going back in time within a chat.
    pub async fn load_older(
        &self,
        chat_id: i64,
        oldest_loaded_message_id: i64,
    ) -> Result<Vec<Message>, String> {
        self.load_page(chat_id, oldest_loaded_message_id, 0).await
    }

    /// Load messages newer than the last loaded one. Used after jumping to a pinned message,
    /// where the initial window may be in the middle of history.
    pub async fn load_newer(
        &self,
        chat_id: i64,
        newest_loaded_message_id: i64,
    ) -> Result<Vec<Message>, String> {
        if newest_loaded_message_id == 0 {
            return Ok(Vec::new());
        }
        // TDLib's getChatHistory supports a negative offset: from the given message it also
        // returns `-offset` newer messages. Paging forward this way keeps a date-jump window
        // local instead of walking from the latest message and then throwing the old window
        // away (which used to dump the user at the bottom of the chat).
        let limit = OLDER_PAGE_LIMIT;
        let page = self
            .load_page(chat_id, newest_loaded_message_id, -(limit - 1))
            .await?;
        let mut newer: Vec<Message> = page
            .into_iter()
            .filter(|message| message.id > newest_loaded_message_id)
            .collect();
        newer.sort_by_key(|m| (m.date_unix, m.id));
        newer.dedup_by_key(|m| m.id);
        Ok(newer)
    }

    async fn load_page(
        &self,
        chat_id: i64,
        from_message_id: i64,
        offset: i32,
    ) -> Result<Vec<Message>, String> {
        // TDLib sometimes answers the very first getChatHistory for a freshly opened chat with
        // just the one locally known message, then has the full page a moment later. That was
        // the "one message until I re-enter the chat" bug. Keep the largest answer from a few
        // short retries; for real one-message chats this only costs a quarter second.
        let mut best: Vec<Message> = Vec::new();
        let mut limit = self
            .page_size
            .load(std::sync::atomic::Ordering::Relaxed);
        if from_message_id != 0 {
            limit = limit.min(OLDER_PAGE_LIMIT);
        }
        for attempt in 0..5 {
            let resp = self
                .client
                .call(
                    "getChatHistory",
                    json!({
                        "chat_id": chat_id,
                        "from_message_id": from_message_id,
                        "offset": offset,
                        "limit": limit,
                        "only_local": false,
                    }),
                    std::time::Duration::from_secs(15),
                )
                .await
                .map_err(|e| e.to_string())?;

            if resp.get("@type").and_then(Value::as_str) == Some("error") {
                return Err(resp
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("getChatHistory failed")
                    .to_string());
            }

            let raws: Vec<&Value> = resp
                .get("messages")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().collect())
                .unwrap_or_default();

            let mut page = Vec::with_capacity(raws.len());
            for raw in raws {
                if let Some(mut message) = parse_message(chat_id, raw) {
                    // Cache-only: resolving 50 names with getUser calls here was what made the
                    // first open slow and the second (cached) open fast. The names are filled
                    // in asynchronously after the page is already on screen.
                    message.sender_name = self.cached_sender_name(raw);
                    page.push(message);
                }
            }
            let total = resp.get("total_count").and_then(Value::as_i64).unwrap_or(0);
            if total > 0 {
                self.chat_totals
                    .lock()
                    .unwrap()
                    .insert(chat_id, total);
            }
            log::debug!(
                "history chat {chat_id} from {from_message_id}: got {} (total {total})",
                page.len()
            );
            if page.len() > best.len() {
                best = page;
            }
            // A fresh chat can get a locally-known partial page even though the server has
            // more history. Keep retrying until the page is full or TDLib's total_count says
            // we already have everything; breaking at 20 used to leave the window at 51/100.
            let complete = best.len() >= limit as usize
                || (total > 0 && best.len() >= total as usize);
            if from_message_id != 0 || complete {
                break;
            }
            if attempt < 4 {
                let delay = [200u64, 350, 600, 900][attempt as usize];
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            }
        }

        // Fill reply previews from messages already in this page.
        let by_id: HashMap<i64, (String, String)> = best
            .iter()
            .map(|m| (m.id, (m.sender_name.clone(), message_preview_text(m))))
            .collect();
        for message in &mut best {
            if let Some(reply_id) = message.reply_to_message_id {
                if let Some((sender, preview)) = by_id.get(&reply_id) {
                    message.reply_sender = sender.clone();
                    message.reply_preview = preview.clone();
                } else if message.reply_preview.is_empty() {
                    message.reply_preview = "Message".to_string();
                }
            }
        }

        // TDLib returns newest-first; the UI list runs oldest at the top to newest at the
        // bottom (like every chat app).
        best.reverse();
        if std::env::var_os("TG_TRACE_SCROLL").is_some() {
            log::warn!(
                "history_ids from={from_message_id} offset={offset} first={} last={} count={}",
                best.first().map(|m| m.id).unwrap_or(0),
                best.last().map(|m| m.id).unwrap_or(0),
                best.len()
            );
        }
        // If sharp previews are already in our disk cache, put them into the page before the
        // first paint. Reopening a cached chat then shows real photos immediately instead of
        // flashing the 20px minithumbnail until the background task runs.
        for message in best.iter_mut() {
            hydrate_cached_thumbnail(message);
        }
        Ok(best)
    }

    /// Loads a window around an arbitrary message so search results can jump into history that
    /// is not currently in the UI model. TDLib returns newest-first; the caller gets oldest-first
    /// like every other page in this module.
    pub async fn load_around(
        &self,
        chat_id: i64,
        message_id: i64,
    ) -> Result<Vec<Message>, String> {
        // Make sure TDLib has the message locally before asking for history around it. Search
        // can return a server-index hit that was never downloaded by this client; without this
        // getChatHistory may silently answer with the latest page instead of the target.
        let _ = self
            .client
            .call(
                "getMessage",
                json!({ "chat_id": chat_id, "message_id": message_id }),
                std::time::Duration::from_secs(10),
            )
            .await;

        let mut best: Vec<Message> = Vec::new();
        for (from, offset) in [(message_id, -40i32), (message_id, -20i32), (message_id, 0i32)] {
            let resp = self
                .client
                .call(
                    "getChatHistory",
                    json!({
                        "chat_id": chat_id,
                        "from_message_id": from,
                        "offset": offset,
                        "limit": 80,
                        "only_local": false,
                    }),
                    std::time::Duration::from_secs(15),
                )
                .await
                .map_err(|e| e.to_string())?;
            let raws = resp
                .get("messages")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut page = Vec::with_capacity(raws.len());
            for raw in &raws {
                if let Some(mut message) = parse_message(chat_id, raw) {
                    message.sender_name = self.cached_sender_name(raw);
                    page.push(message);
                }
            }
            if page.len() > best.len() {
                best = page;
            }
            if best.iter().any(|message| message.id == message_id) {
                break;
            }
        }
        if !best.iter().any(|message| message.id == message_id) {
            return Err("message is no longer available".to_string());
        }
        best.reverse();
        for message in best.iter_mut() {
            hydrate_cached_thumbnail(message);
        }
        Ok(best)
    }

    /// Full-chat search through TDLib's index, so results are not limited to the ~300 messages
    /// currently loaded in the UI. Returns newest-first.
    pub async fn search_chat(
        &self,
        chat_id: i64,
        query: &str,
        limit: i32,
    ) -> Result<Vec<Message>, String> {
        let resp = self
            .client
            .call(
                "searchChatMessages",
                json!({
                    "chat_id": chat_id,
                    "topic_id": null,
                    "query": query,
                    "sender_id": null,
                    "from_message_id": 0,
                    "offset": 0,
                    "limit": limit.clamp(1, 100),
                    "filter": null,
                }),
                std::time::Duration::from_secs(20),
            )
            .await
            .map_err(|e| e.to_string())?;
        if resp.get("@type").and_then(Value::as_str) == Some("error") {
            return Err(resp
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("searchChatMessages failed")
                .to_string());
        }

        let raws = resp
            .get("messages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut out = Vec::with_capacity(raws.len());
        for raw in &raws {
            if let Some(mut message) = parse_message(chat_id, raw) {
                // Never block search on dozens of getUser calls. Use names already resolved
                // for this chat; the result row falls back to "Message" when unknown.
                message.sender_name = self.cached_sender_name(raw);
                out.push(message);
            }
        }
        Ok(out)
    }

    /// Re-reads one message after a reaction/forward so the bubble shows the server's current
    /// interaction info instead of a guessed local value.
    pub async fn get_message(&self, chat_id: i64, message_id: i64) -> Option<Message> {
        let raw = self
            .client
            .call(
                "getMessage",
                json!({ "chat_id": chat_id, "message_id": message_id }),
                std::time::Duration::from_secs(10),
            )
            .await
            .ok()?;
        let mut message = parse_message(chat_id, &raw)?;
        message.sender_name = self.sender_name_for(&raw).await;
        hydrate_cached_thumbnail(&mut message);
        Some(message)
    }

    /// Lightweight liveness check used before restoring an archived deletion. `Ok(None)` means
    /// TDLib explicitly has no such message (so the archive row is genuine); `Err` means the
    /// lookup itself failed and the caller should not resurrect a potentially live message.
    pub async fn live_message_date(
        &self,
        chat_id: i64,
        message_id: i64,
    ) -> Result<Option<i64>, super::client::TdError> {
        let raw = self
            .client
            .call(
                "getMessage",
                json!({ "chat_id": chat_id, "message_id": message_id }),
                std::time::Duration::from_secs(4),
            )
            .await?;
        if raw.get("@type").and_then(Value::as_str) == Some("error") {
            return Ok(None);
        }
        Ok(raw.get("date").and_then(Value::as_i64))
    }

    /// Forwards a single message into another chat. Returns the number of messages TDLib
    /// actually created (0 means the message could not be forwarded).
    pub async fn forward_messages(
        &self,
        from_chat_id: i64,
        to_chat_id: i64,
        message_id: i64,
    ) -> Result<usize, String> {
        let resp = self
            .client
            .call(
                "forwardMessages",
                json!({
                    "chat_id": to_chat_id,
                    "topic_id": null,
                    "from_chat_id": from_chat_id,
                    "message_ids": [message_id],
                    "options": null,
                    "send_copy": false,
                    "remove_caption": false,
                }),
                std::time::Duration::from_secs(20),
            )
            .await
            .map_err(|e| e.to_string())?;
        if resp.get("@type").and_then(Value::as_str) == Some("error") {
            return Err(resp
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("forwardMessages failed")
                .to_string());
        }
        Ok(resp
            .get("messages")
            .and_then(Value::as_array)
            .map(|messages| messages.iter().filter(|m| !m.is_null()).count())
            .unwrap_or(0))
    }

    pub async fn add_reaction(
        &self,
        chat_id: i64,
        message_id: i64,
        emoji: &str,
    ) -> Result<(), String> {
        let resp = self
            .client
            .call(
                "addMessageReaction",
                json!({
                    "chat_id": chat_id,
                    "message_id": message_id,
                    "reaction_type": { "@type": "reactionTypeEmoji", "emoji": emoji },
                    "is_big": false,
                    "update_recent_reactions": true,
                }),
                std::time::Duration::from_secs(10),
            )
            .await
            .map_err(|e| e.to_string())?;
        if resp.get("@type").and_then(Value::as_str) == Some("error") {
            return Err(resp
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("reaction failed")
                .to_string());
        }
        Ok(())
    }

    pub async fn remove_reaction(
        &self,
        chat_id: i64,
        message_id: i64,
        emoji: &str,
    ) -> Result<(), String> {
        let resp = self
            .client
            .call(
                "removeMessageReaction",
                json!({
                    "chat_id": chat_id,
                    "message_id": message_id,
                    "reaction_type": { "@type": "reactionTypeEmoji", "emoji": emoji },
                }),
                std::time::Duration::from_secs(10),
            )
            .await
            .map_err(|e| e.to_string())?;
        if resp.get("@type").and_then(Value::as_str) == Some("error") {
            return Err(resp
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("reaction removal failed")
                .to_string());
        }
        Ok(())
    }

    /// Cache-only lookup used on the live update path: never blocks on a network call. Unknown
    /// senders come back empty (never as a numeric id) until `sender_name_for` resolves them in
    /// the background.
    pub fn cached_sender_name(&self, raw: &Value) -> String {
        let Some(sender) = raw.get("sender_id") else { return String::new() };
        if let Some(user_id) = sender.get("user_id").and_then(Value::as_i64) {
            return self
                .user_names
                .lock()
                .unwrap()
                .get(&user_id)
                .cloned()
                .unwrap_or_default();
        }
        if let Some(chat_id) = sender.get("chat_id").and_then(Value::as_i64) {
            return self
                .chat_names
                .lock()
                .unwrap()
                .get(&chat_id)
                .cloned()
                .unwrap_or_default();
        }
        String::new()
    }

    /// Resolve a parsed message's sender name (used after a page is already visible).
    pub async fn resolved_sender_name(&self, message: &Message) -> String {
        if let Some(user_id) = message.sender_user_id {
            if let Some(name) = self.user_names.lock().unwrap().get(&user_id).cloned() {
                return name;
            }
            let name = self.fetch_user_name(user_id).await;
            if !name.is_empty() {
                self.user_names.lock().unwrap().insert(user_id, name.clone());
            }
            return name;
        }
        if let Some(chat_id) = message.sender_chat_id {
            if let Some(name) = self.chat_names.lock().unwrap().get(&chat_id).cloned() {
                return name;
            }
            let name = self.fetch_chat_name(chat_id).await;
            if !name.is_empty() {
                self.chat_names.lock().unwrap().insert(chat_id, name.clone());
            }
            return name;
        }
        String::new()
    }

    /// Resolve `sender_id` from a raw TDLib message into a human-readable name. Cached per
    /// process; also used by the live `updateNewMessage` path in core::app.
    pub async fn sender_name_for(&self, raw: &Value) -> String {
        let Some(sender) = raw.get("sender_id") else { return String::new() };

        if let Some(user_id) = sender.get("user_id").and_then(Value::as_i64) {
            if let Some(name) = self.user_names.lock().unwrap().get(&user_id).cloned() {
                return name;
            }
            let name = self.fetch_user_name(user_id).await;
            if !name.is_empty() {
                self.user_names.lock().unwrap().insert(user_id, name.clone());
            }
            return name;
        }

        if let Some(chat_id) = sender.get("chat_id").and_then(Value::as_i64) {
            if let Some(name) = self.chat_names.lock().unwrap().get(&chat_id).cloned() {
                return name;
            }
            let name = self.fetch_chat_name(chat_id).await;
            if !name.is_empty() {
                self.chat_names.lock().unwrap().insert(chat_id, name.clone());
            }
            return name;
        }

        String::new()
    }

    async fn fetch_user_name(&self, user_id: i64) -> String {
        let user = self
            .client
            .call("getUser", json!({ "user_id": user_id }), std::time::Duration::from_secs(5))
            .await
            .unwrap_or(Value::Null);

        let first = user.get("first_name").and_then(Value::as_str).unwrap_or("");
        let last = user.get("last_name").and_then(Value::as_str).unwrap_or("");
        let full = format!("{first} {last}").trim().to_string();
        if !full.is_empty() {
            return full;
        }
        if let Some(username) = user
            .get("usernames")
            .and_then(|u| u.get("active_usernames"))
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_str)
        {
            return format!("@{username}");
        }
        String::new()
    }

    async fn fetch_chat_name(&self, chat_id: i64) -> String {
        self.client
            .call("getChat", json!({ "chat_id": chat_id }), std::time::Duration::from_secs(5))
            .await
            .ok()
            .and_then(|chat| chat.get("title").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_default()
    }

    /// Sends a plain text message and returns the pending message TDLib created, so the UI can
    /// show it immediately instead of waiting for the server round-trip.
    pub async fn send_text(
        &self,
        chat_id: i64,
        text: &str,
        reply_to: Option<i64>,
    ) -> Result<Option<Message>, String> {
        let mut payload = json!({
            "chat_id": chat_id,
            "input_message_content": {
                "@type": "inputMessageText",
                "text": { "@type": "formattedText", "text": text }
            }
        });
        if let Some(message_id) = reply_to {
            payload["reply_to"] = json!({
                "@type": "inputMessageReplyToMessage",
                "message_id": message_id,
            });
        }
        let resp = self
            .client
            .call(
                "sendMessage",
                payload,
                std::time::Duration::from_secs(15),
            )
            .await
            .map_err(|e| e.to_string())?;

        if resp.get("@type").and_then(Value::as_str) == Some("error") {
            return Err(resp
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("sendMessage failed")
                .to_string());
        }
        Ok(parse_message(chat_id, &resp))
    }

    /// Sends a local photo / GIF / video / arbitrary file. TDLib uploads it in the background
    /// and reports the resulting message through the normal update stream.
    pub async fn send_media(
        &self,
        chat_id: i64,
        path: &str,
        kind: MediaKind,
        reply_to: Option<i64>,
    ) -> Result<Option<Message>, String> {
        let file = json!({ "@type": "inputFileLocal", "path": path });
        let caption = json!({ "@type": "formattedText", "text": "" });
        let content = match kind {
            MediaKind::Photo => json!({
                "@type": "inputMessagePhoto",
                "photo": file,
                "caption": caption,
                "width": 0,
                "height": 0,
            }),
            MediaKind::Video => json!({
                "@type": "inputMessageVideo",
                "video": file,
                "caption": caption,
                "supports_streaming": true,
                "width": 0,
                "height": 0,
                "duration": 0,
            }),
            MediaKind::Animation => json!({
                "@type": "inputMessageAnimation",
                "animation": file,
                "caption": caption,
                "width": 0,
                "height": 0,
                "duration": 0,
            }),
            MediaKind::Document => json!({
                "@type": "inputMessageDocument",
                "document": file,
                "caption": caption,
            }),
        };

        let mut payload = json!({ "chat_id": chat_id, "input_message_content": content });
        if let Some(message_id) = reply_to {
            payload["reply_to"] = json!({
                "@type": "inputMessageReplyToMessage",
                "message_id": message_id,
            });
        }
        let resp = self
            .client
            .call(
                "sendMessage",
                payload,
                std::time::Duration::from_secs(30),
            )
            .await
            .map_err(|e| e.to_string())?;

        if resp.get("@type").and_then(Value::as_str) == Some("error") {
            return Err(resp
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("sending media failed")
                .to_string());
        }
        Ok(parse_message(chat_id, &resp))
    }

    pub async fn edit_text(
        &self,
        chat_id: i64,
        message_id: i64,
        text: &str,
    ) -> Result<(), String> {
        let resp = self
            .client
            .call(
                "editMessageText",
                json!({
                    "chat_id": chat_id,
                    "message_id": message_id,
                    "input_message_content": {
                        "@type": "inputMessageText",
                        "text": { "@type": "formattedText", "text": text }
                    }
                }),
                std::time::Duration::from_secs(15),
            )
            .await
            .map_err(|e| e.to_string())?;
        if resp.get("@type").and_then(Value::as_str) == Some("error") {
            return Err(resp
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("editMessageText failed")
                .to_string());
        }
        Ok(())
    }

    pub async fn delete_message(&self, chat_id: i64, message_id: i64) {
        self.client
            .send(
                "deleteMessages",
                json!({
                    "chat_id": chat_id,
                    "message_ids": [message_id],
                    "revoke": true,
                }),
            )
            .await;
    }

    /// Download a full media file for the deletion archive and copy it to `dest`. Large videos
    /// are skipped so the archive can't silently eat tens of gigabytes.
    pub async fn download_media_to(&self, file_id: i32, dest: &std::path::Path) -> bool {
        const MAX_ARCHIVE_MEDIA: i64 = 100 * 1024 * 1024;

        if dest.exists() {
            return true;
        }
        if let Ok(info) = self
            .client
            .call("getFile", json!({ "file_id": file_id }), std::time::Duration::from_secs(5))
            .await
        {
            if info.get("size").and_then(Value::as_i64).unwrap_or(0) > MAX_ARCHIVE_MEDIA {
                log::info!("archive: skipping {file_id}, larger than 100 MB");
                return false;
            }
        }

        let resp = match self
            .client
            .call(
                "downloadFile",
                json!({
                    "file_id": file_id,
                    "priority": 1,
                    "offset": 0,
                    "limit": 0,
                    "synchronous": true,
                }),
                std::time::Duration::from_secs(120),
            )
            .await
        {
            Ok(v) => v,
            Err(_) => return false,
        };
        let Some(local) = resp
            .get("local")
            .and_then(|l| l.get("path"))
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
        else {
            return false;
        };
        if let Some(parent) = dest.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        tokio::fs::copy(local, dest).await.is_ok()
    }

    pub async fn pinned_message(&self, chat_id: i64) -> Option<(i64, String)> {
        let resp = self
            .client
            .call(
                "getChatPinnedMessage",
                json!({ "chat_id": chat_id }),
                std::time::Duration::from_secs(5),
            )
            .await
            .ok()?;
        if resp.get("@type").and_then(Value::as_str) != Some("message") {
            return None;
        }
        let message_id = resp.get("id").and_then(Value::as_i64)?;
        let preview = resp
            .get("content")
            .map(crate::telegram::chats::summarize_content)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Pinned message".to_string());
        Some((message_id, preview))
    }

    /// All pinned messages in the chat, newest first. `getChatPinnedMessage` only returns the
    /// latest pin, which made it impossible to navigate between several pinned messages.
    pub async fn pinned_messages(&self, chat_id: i64) -> Vec<(i64, String)> {
        let resp = match self
            .client
            .call(
                "searchChatMessages",
                json!({
                    "chat_id": chat_id,
                    "topic_id": null,
                    "query": "",
                    "sender_id": null,
                    "from_message_id": 0,
                    "offset": 0,
                    "limit": 100,
                    "filter": { "@type": "searchMessagesFilterPinned" },
                }),
                std::time::Duration::from_secs(15),
            )
            .await
        {
            Ok(v) => v,
            Err(_) => return Vec::new(),
        };
        if resp.get("@type").and_then(Value::as_str) == Some("error") {
            return Vec::new();
        }
        resp.get("messages")
            .and_then(Value::as_array)
            .map(|messages| {
                messages
                    .iter()
                    .filter_map(|raw| {
                        let id = raw.get("id").and_then(Value::as_i64)?;
                        let preview = raw
                            .get("content")
                            .map(crate::telegram::chats::summarize_content)
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| "Pinned message".to_string());
                        Some((id, preview))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub async fn message_preview(&self, chat_id: i64, message_id: i64) -> Option<String> {
        let resp = self
            .client
            .call(
                "getMessage",
                json!({ "chat_id": chat_id, "message_id": message_id }),
                std::time::Duration::from_secs(5),
            )
            .await
            .ok()?;
        let message = parse_message(chat_id, &resp)?;
        if !message.text.is_empty() {
            Some(message.text)
        } else {
            resp.get("content")
                .map(crate::telegram::chats::summarize_content)
                .filter(|s| !s.is_empty())
        }
    }

    /// Download a file into TDLib's own cache and return the local path. Used by the in-app
    /// media viewer so opening a photo/video doesn't create a duplicate in Downloads.
    pub async fn download_file_path(&self, file_id: i32) -> Option<std::path::PathBuf> {
        let resp = self
            .client
            .call(
                "downloadFile",
                json!({
                    "file_id": file_id,
                    "priority": 32,
                    "offset": 0,
                    "limit": 0,
                    "synchronous": true,
                }),
                std::time::Duration::from_secs(180),
            )
            .await
            .ok()?;
        let local = resp
            .get("local")
            .and_then(|l| l.get("path"))
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())?;
        Some(std::path::PathBuf::from(local))
    }

    /// Read TDLib's local file state. Used before auto-cache to avoid showing "Queued" for
    /// files that are already on disk.
    pub async fn file_state(&self, file_id: i32) -> Option<(bool, String, i64, i64)> {
        let info = self
            .client
            .call("getFile", json!({ "file_id": file_id }), std::time::Duration::from_secs(5))
            .await
            .ok()?;
        let local = info.get("local")?;
        let path = local.get("path").and_then(Value::as_str).unwrap_or("").to_string();
        let completed = local
            .get("is_downloading_completed")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || (!path.is_empty()
                && !local
                    .get("is_downloading_active")
                    .and_then(Value::as_bool)
                    .unwrap_or(false));
        let downloaded = local.get("downloaded_size").and_then(Value::as_i64).unwrap_or(0);
        let total = info
            .get("size")
            .and_then(Value::as_i64)
            .or_else(|| info.get("expected_size").and_then(Value::as_i64))
            .unwrap_or(0);
        Some((completed, path, downloaded, total))
    }

    /// Start a low-priority TDLib download without waiting for completion. `updateFile`
    /// events drive the progress UI; this is the auto-cache entry point.
    pub async fn start_download(&self, file_id: i32, priority: i32) {
        let _ = self
            .client
            .call(
                "downloadFile",
                json!({
                    "file_id": file_id,
                    "priority": priority,
                    "offset": 0,
                    "limit": 0,
                    "synchronous": false,
                }),
                std::time::Duration::from_secs(5),
            )
            .await;
    }

    /// Download through TDLib's cache and copy the finished file to an exact path chosen by
    /// the user in the save dialog.
    pub async fn download_to_path(
        &self,
        file_id: i32,
        dest: &str,
    ) -> Option<std::path::PathBuf> {
        let source = self.download_file_path(file_id).await?;
        let dest = std::path::PathBuf::from(dest);
        if let Some(parent) = dest.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        tokio::fs::copy(&source, &dest).await.ok()?;
        Some(dest)
    }

    /// Download a file through TDLib and copy it to the user's Downloads folder.
    pub async fn download_to_downloads(
        &self,
        file_id: i32,
        suggested_name: &str,
    ) -> Option<std::path::PathBuf> {
        let resp = self
            .client
            .call(
                "downloadFile",
                json!({
                    "file_id": file_id,
                    "priority": 1,
                    "offset": 0,
                    "limit": 0,
                    "synchronous": true,
                }),
                std::time::Duration::from_secs(120),
            )
            .await
            .ok()?;
        let local = resp
            .get("local")
            .and_then(|l| l.get("path"))
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())?;

        let base = std::env::var_os("USERPROFILE")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join("Downloads")
            .join("Mortal");
        let _ = tokio::fs::create_dir_all(&base).await;

        let mut name = suggested_name.trim().to_string();
        if name.is_empty() {
            name = std::path::Path::new(local)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("telegram_file")
                .to_string();
        }
        let name: String = name
            .chars()
            .map(|c| if "<>:\"/\\|?*".contains(c) { '_' } else { c })
            .collect();
        let mut dest = base.join(&name);
        if dest.exists() {
            let stem = std::path::Path::new(&name)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("file");
            let ext = std::path::Path::new(&name)
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            let mut i = 1;
            loop {
                let candidate = if ext.is_empty() {
                    base.join(format!("{stem} ({i})"))
                } else {
                    base.join(format!("{stem} ({i}).{ext}"))
                };
                if !candidate.exists() {
                    dest = candidate;
                    break;
                }
                i += 1;
            }
        }
        tokio::fs::copy(local, &dest).await.ok()?;
        Some(dest)
    }

    pub async fn delete_local_file(&self, file_id: i32) {
        self.client
            .send("deleteFile", json!({ "file_id": file_id }))
            .await;
    }

    /// Tell TDLib the chat is open *before* asking for history; this is what makes it
    /// prioritize loading the full page from the server.
    pub async fn mark_open(&self, chat_id: i64) {
        self.client.send("openChat", json!({ "chat_id": chat_id })).await;
    }

    pub async fn mark_read(&self, chat_id: i64, message_ids: &[i64]) {
        if message_ids.is_empty() {
            return;
        }
        self.client
            .send(
                "viewMessages",
                json!({
                    "chat_id": chat_id,
                    "message_ids": message_ids,
                    "force_read": true,
                }),
            )
            .await;
    }

    /// Tell TDLib the user is looking at this chat, and mark the given messages as read.
    pub async fn open_chat(&self, chat_id: i64, message_ids: &[i64]) {
        self.mark_open(chat_id).await;
        self.mark_read(chat_id, message_ids).await;
    }

    pub async fn close_chat(&self, chat_id: i64) {
        self.client.send("closeChat", json!({ "chat_id": chat_id })).await;
    }
}

/// Number of emoji when the whole message is 1-3 emoji (whitespace ignored).
///
/// This is intentionally a small, dependency-free scanner: it accepts ZWJ sequences, skin
/// tones, variation selectors, flags and keycaps, and rejects mixed text so a sentence with an
/// emoji never becomes "large emoji".
pub fn emoji_only_clusters(text: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = text.chars().filter(|c| !c.is_whitespace()).collect();
    if chars.is_empty() {
        return None;
    }
    let is_regional = |c: char| matches!(c, '\u{1F1E6}'..='\u{1F1FF}');
    let is_keycap_base = |c: char| c.is_ascii_digit() || c == '#' || c == '*';
    let is_emoji_base = |c: char| {
        matches!(
            c as u32,
            0x1F000..=0x1FAFF
                | 0x1FC00..=0x1FFFD
                | 0x2600..=0x27BF
                | 0x231A..=0x231B
                | 0x23E9..=0x23F3
                | 0x23F8..=0x23FA
                | 0x25AA..=0x25AB
                | 0x25B6
                | 0x25C0
                | 0x25FB..=0x25FE
                | 0x2934..=0x2935
                | 0x2B05..=0x2B07
                | 0x2B1B..=0x2B1C
                | 0x2B50
                | 0x2B55
                | 0x3030
                | 0x303D
                | 0x3297
                | 0x3299
                | 0x00A9
                | 0x00AE
                | 0x203C
                | 0x2049
                | 0x2122
                | 0x2139
        )
    };

    let mut clusters: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        let start = i;
        let c = chars[i];
        if is_regional(c) {
            // Two regional indicators form one flag cluster.
            i += 1;
            if i < chars.len() && is_regional(chars[i]) {
                i += 1;
            }
        } else if is_keycap_base(c) {
            let mut j = i + 1;
            if j < chars.len() && chars[j] == '\u{FE0F}' {
                j += 1;
            }
            if j < chars.len() && chars[j] == '\u{20E3}' {
                i = j + 1;
            } else {
                return None;
            }
        } else if is_emoji_base(c) {
            i += 1;
            loop {
                while i < chars.len()
                    && matches!(
                        chars[i],
                        '\u{FE0E}' | '\u{FE0F}' | '\u{20E3}' | '\u{1F3FB}'..='\u{1F3FF}'
                    )
                {
                    i += 1;
                }
                if i < chars.len() && chars[i] == '\u{200D}' {
                    i += 1;
                    if i < chars.len()
                        && (is_emoji_base(chars[i]) || is_keycap_base(chars[i]))
                    {
                        i += 1;
                    } else {
                        return None;
                    }
                } else {
                    break;
                }
            }
        } else {
            return None;
        }
        clusters.push(chars[start..i].iter().collect());
        if clusters.len() > 3 {
            return None;
        }
    }
    Some(clusters)
}

/// Number of emoji when the whole message is 1-3 emoji (whitespace ignored).
pub fn emoji_only_count(text: &str) -> Option<usize> {
    emoji_only_clusters(text).map(|clusters| clusters.len())
}

/// One-line label used for reply previews. Media without a caption must not degrade to
/// "[media]": Telegram shows a readable type there, and reply-to-voice/photo previews rely on it.
pub(crate) fn message_preview_text(message: &Message) -> String {
    let text = message.text.trim();
    if message.is_voice {
        return "Voice message".to_string();
    }
    if message.is_video_note {
        return "Video message".to_string();
    }
    if message.media_kind == "sticker" {
        return "Sticker".to_string();
    }
    if !text.is_empty() {
        return text.chars().take(80).collect();
    }
    match message.media_kind.as_str() {
        "photo" => "Photo".to_string(),
        "video" => "Video".to_string(),
        "animation" => "GIF".to_string(),
        "audio" => "Audio".to_string(),
        "document" => {
            if message.file_name.is_empty() {
                "Document".to_string()
            } else {
                message.file_name.clone()
            }
        }
        _ if message.is_service && !message.service_text.is_empty() => {
            message.service_text.clone()
        }
        _ => "Message".to_string(),
    }
}

/// Number of waveform bars for a voice note. Short clips get fewer bars so the bubble is
/// narrower; long clips cap at 36 bars (~276px with the current bar metrics).
pub(crate) fn voice_waveform_bars(duration_secs: i32) -> usize {
    let secs = duration_secs.max(0) as usize;
    (30 + secs / 5).clamp(30, 36)
}

/// Deterministic fallback waveform for voice notes whose TDLib `waveform` is empty. Seeded by
/// the message id so it never changes between repaints/scrolls.
pub(crate) fn fallback_waveform(seed: i64, bars: usize) -> Vec<i32> {
    let bars = bars.max(1);
    let mut x = (seed as u64)
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(0x2545_f491_4f6c_dd1d);
    (0..bars)
        .map(|i| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let base = 5 + (x % 18) as i32;
            let envelope =
                ((i as f32 / bars as f32) * std::f32::consts::PI * 2.0).sin().abs();
            (base + (envelope * 7.0) as i32).clamp(4, 31)
        })
        .collect()
}

fn parse_voice_waveform(content: &Value, message_id: i64, duration_secs: i32) -> Vec<i32> {
    let bars = voice_waveform_bars(duration_secs);
    let encoded = content
        .get("voice_note")
        .and_then(|v| v.get("waveform"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let bytes = base64_decode(encoded).unwrap_or_default();
    let samples = unpack_5bit_waveform(&bytes);
    if samples.is_empty() {
        fallback_waveform(message_id, bars)
    } else {
        resample_waveform(&samples, bars)
    }
}

/// TDLib stores waveform amplitudes packed as consecutive 5-bit values, LSB-first.
fn unpack_5bit_waveform(bytes: &[u8]) -> Vec<i32> {
    let count = bytes.len() * 8 / 5;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let bit = i * 5;
        let byte = bit / 8;
        let shift = bit % 8;
        let next = if byte + 1 < bytes.len() {
            bytes[byte + 1] as u16
        } else {
            0
        };
        let word = bytes[byte] as u16 | (next << 8);
        out.push(((word >> shift) & 0x1f) as i32);
    }
    out
}

fn resample_waveform(samples: &[i32], target: usize) -> Vec<i32> {
    if samples.is_empty() || target == 0 {
        return Vec::new();
    }
    (0..target)
        .map(|i| {
            let start = i * samples.len() / target;
            let end = (((i + 1) * samples.len() + target - 1) / target).clamp(start + 1, samples.len());
            samples[start..end]
                .iter()
                .copied()
                .max()
                .unwrap_or(1)
                .clamp(1, 31)
        })
        .collect()
}

/// Read `formattedText.entities` and collect TDLib custom-emoji ids in document order.
/// Also reports whether every non-whitespace UTF-16 unit is covered by a custom emoji entity,
/// which is what enables the large emoji renderer for premium emoji-only messages.
fn parse_custom_emoji_info(formatted: Option<&Value>) -> (Vec<i64>, bool) {
    let Some(formatted) = formatted else {
        return (Vec::new(), false);
    };
    let Some(text) = formatted.get("text").and_then(Value::as_str) else {
        return (Vec::new(), false);
    };
    let Some(entities) = formatted.get("entities").and_then(Value::as_array) else {
        return (Vec::new(), false);
    };

    let mut ranges = Vec::new();
    for entity in entities {
        let Some(kind) = entity
            .get("type")
            .and_then(|t| t.get("@type"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        if kind != "textEntityTypeCustomEmoji" {
            continue;
        }
        let Some(id) = entity
            .get("type")
            .and_then(|t| t.get("custom_emoji_id"))
            .and_then(Value::as_i64)
        else {
            continue;
        };
        let offset = entity.get("offset").and_then(Value::as_i64).unwrap_or(-1);
        let length = entity.get("length").and_then(Value::as_i64).unwrap_or(0);
        if offset >= 0 && length > 0 {
            ranges.push((offset as usize, length as usize, id));
        }
    }
    if ranges.is_empty() {
        return (Vec::new(), false);
    }

    let units = text.encode_utf16().count();
    let mut covered = vec![false; units];
    for &(offset, length, _) in &ranges {
        for unit in offset..offset.saturating_add(length).min(units) {
            covered[unit] = true;
        }
    }
    let mut only = true;
    let mut cursor = 0usize;
    for ch in text.chars() {
        let width = ch.len_utf16();
        if !ch.is_whitespace() {
            for unit in cursor..cursor + width {
                if unit >= units || !covered[unit] {
                    only = false;
                    break;
                }
            }
        }
        cursor += width;
        if !only {
            break;
        }
    }
    (ranges.into_iter().map(|(_, _, id)| id).collect(), only)
}

pub fn parse_message(chat_id: i64, raw: &Value) -> Option<Message> {
    let id = raw.get("id").and_then(Value::as_i64)?;
    let date_unix = raw.get("date").and_then(Value::as_i64).unwrap_or(0);
    let is_outgoing = raw.get("is_outgoing").and_then(Value::as_bool).unwrap_or(false);
    let sending_state = raw
        .get("sending_state")
        .and_then(|s| s.get("@type"))
        .and_then(Value::as_str)
        .map(|t| match t {
            "messageSendingStatePending" => "pending",
            "messageSendingStateFailed" => "failed",
            _ => "",
        })
        .unwrap_or("")
        .to_string();

    let content = raw.get("content")?;
    let content_type = content.get("@type").and_then(Value::as_str).unwrap_or("");

    let caption = content
        .get("caption")
        .and_then(|c| c.get("text"))
        .and_then(Value::as_str)
        .unwrap_or("");

    let formatted_for_emoji = if content_type == "messageText" {
        content.get("text")
    } else {
        content.get("caption")
    };
    let (custom_emoji_ids, custom_emoji_only) =
        parse_custom_emoji_info(formatted_for_emoji);

    let (text, photo, photo_file_id, thumb_file_id) = match content_type {
        "messageText" => (
            content
                .get("text")
                .and_then(|t| t.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            None,
            None,
            None,
        ),
        "messagePhoto" => {
            let sizes = content
                .get("photo")
                .and_then(|p| p.get("sizes"))
                .and_then(Value::as_array);
            let full_id = sizes
                .and_then(|s| s.last())
                .and_then(|s| s.get("photo"))
                .and_then(|f| f.get("id"))
                .and_then(Value::as_i64)
                .map(|v| v as i32);
            let thumb_id = sizes
                .and_then(|sizes| photo_thumb_id(sizes))
                .and_then(|s| s.get("photo"))
                .and_then(|f| f.get("id"))
                .and_then(Value::as_i64)
                .map(|v| v as i32);
            (caption.to_string(), thumbnail(content.get("photo")), full_id, thumb_id)
        }
        "messageVideo" => (
            caption.to_string(),
            thumbnail(content.get("video")),
            None,
            video_thumb_id(content.get("video")),
        ),
        "messageAnimation" => (
            if caption.is_empty() { "GIF".to_string() } else { caption.to_string() },
            thumbnail(content.get("animation")),
            None,
            video_thumb_id(content.get("animation")),
        ),
        "messageVoiceNote" => (
            if caption.is_empty() { String::new() } else { caption.to_string() },
            None,
            None,
            None,
        ),
        "messageVideoNote" => (
            String::new(),
            thumbnail(content.get("video_note")),
            None,
            video_thumb_id(content.get("video_note")),
        ),
        "messageAudio" => {
            let audio = content.get("audio");
            let titled = audio
                .and_then(|a| a.get("title"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    audio
                        .and_then(|a| a.get("file_name"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                });
            (
                if !caption.is_empty() {
                    caption.to_string()
                } else {
                    titled.unwrap_or_else(|| "Audio".to_string())
                },
                None,
                None,
                None,
            )
        }
        "messageDocument" => {
            let name = content
                .get("document")
                .and_then(|d| d.get("file_name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            (format!("{name}").trim().to_string(), None, None, None)
        }
        "messageSticker" => {
            let sticker = content.get("sticker");
            (String::new(), thumbnail(sticker), None, video_thumb_id(sticker))
        }
        "messagePoll" => (poll_preview(content), None, None, None),
        "messageLocation" => (location_preview(content.get("location")), None, None, None),
        "messageVenue" => {
            let venue = content.get("venue");
            let title = venue.and_then(|v| v.get("title")).and_then(Value::as_str).unwrap_or("");
            let address = venue.and_then(|v| v.get("address")).and_then(Value::as_str).unwrap_or("");
            (format!("Venue: {} {}", title, address).trim().to_string(), None, None, None)
        }
        "messageContact" => {
            let contact = content.get("contact");
            let first = contact.and_then(|c| c.get("first_name")).and_then(Value::as_str).unwrap_or("");
            let last = contact.and_then(|c| c.get("last_name")).and_then(Value::as_str).unwrap_or("");
            let phone = contact.and_then(|c| c.get("phone_number")).and_then(Value::as_str).unwrap_or("");
            (format!("Contact: {} {}\n{}", first, last, phone).trim().to_string(), None, None, None)
        }
        "messageService" => (String::new(), None, None, None),
        other => (format!("[{}]", other.trim_start_matches("message")), None, None, None),
    };

    let mut text = text;
    if raw.get("forward_info").is_some() {
        if text.is_empty() {
            text = "Forwarded message".to_string();
        } else {
            text = format!("Forwarded message\n{text}");
        }
    }
    if content_type == "messageText" {
        if let Some(preview) = content.get("link_preview") {
            let title = preview.get("title").and_then(Value::as_str).unwrap_or("");
            let description = preview.get("description").and_then(Value::as_str).unwrap_or("");
            let url = preview.get("url").and_then(Value::as_str).unwrap_or("");
            let mut extra = String::new();
            for part in [title, description, url] {
                if !part.is_empty() && !text.contains(part) {
                    if !extra.is_empty() {
                        extra.push('\n');
                    }
                    extra.push_str(part);
                }
            }
            if !extra.is_empty() {
                if !text.is_empty() {
                    text.push_str("\n\n");
                }
                text.push_str(&extra);
            }
        }
    }

    let mime_type = match content_type {
        "messageDocument" => content.get("document").and_then(|d| d.get("mime_type")).and_then(Value::as_str),
        "messageVideo" => content.get("video").and_then(|v| v.get("mime_type")).and_then(Value::as_str),
        "messageAnimation" => content.get("animation").and_then(|a| a.get("mime_type")).and_then(Value::as_str),
        "messageAudio" => content.get("audio").and_then(|a| a.get("mime_type")).and_then(Value::as_str),
        "messageVoiceNote" => content.get("voice_note").and_then(|v| v.get("mime_type")).and_then(Value::as_str),
        _ => None,
    }.unwrap_or("").to_string();
    let duration_secs = match content_type {
        "messageVoiceNote" => content.get("voice_note").and_then(|v| v.get("duration")).and_then(Value::as_i64),
        "messageAudio" => content.get("audio").and_then(|a| a.get("duration")).and_then(Value::as_i64),
        "messageVideoNote" => content.get("video_note").and_then(|v| v.get("duration")).and_then(Value::as_i64),
        "messageVideo" => content.get("video").and_then(|v| v.get("duration")).and_then(Value::as_i64),
        "messageAnimation" => content.get("animation").and_then(|a| a.get("duration")).and_then(Value::as_i64),
        _ => None,
    }.unwrap_or(0) as i32;
    let is_voice = content_type == "messageVoiceNote";
    let waveform = if is_voice {
        parse_voice_waveform(content, id, duration_secs)
    } else {
        Vec::new()
    };
    let is_video_note = content_type == "messageVideoNote";
    let is_audio = content_type == "messageAudio";
    let is_document = content_type == "messageDocument";
    let document_is_media = is_document && {
        let file_name = content.get("document").and_then(|d| d.get("file_name")).and_then(Value::as_str).unwrap_or("");
        let extension = file_name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
        mime_type.starts_with("audio/")
            || mime_type.starts_with("video/")
            || matches!(extension.as_str(), "mp3" | "m4a" | "aac" | "ogg" | "opus" | "flac" | "wav" | "mp4" | "mkv" | "webm" | "mov" | "avi")
    };
    let service_text = if content_type == "messageService" {
        service_description(&content)
    } else {
        String::new()
    };

    let media_file_value: Option<&Value> = match content_type {
        "messagePhoto" => content
            .get("photo")
            .and_then(|p| p.get("sizes"))
            .and_then(Value::as_array)
            .and_then(|sizes| sizes.last())
            .and_then(|s| s.get("photo")),
        "messageVideo" => content.get("video").and_then(|v| v.get("video")),
        "messageAnimation" => content.get("animation").and_then(|a| a.get("animation")),
        "messageDocument" => content.get("document").and_then(|d| d.get("document")),
        "messageAudio" => content.get("audio").and_then(|a| a.get("audio")),
        "messageVoiceNote" => content.get("voice_note").and_then(|v| v.get("voice")),
        "messageVideoNote" => content.get("video_note").and_then(|v| v.get("video")),
        _ => None,
    };
    let local_path = media_file_value
        .and_then(|f| f.get("local"))
        .and_then(|l| l.get("path"))
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
        .unwrap_or("")
        .to_string();
    let downloaded_size = media_file_value
        .and_then(|f| f.get("local"))
        .and_then(|l| l.get("downloaded_size"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let completed_flag = media_file_value
        .and_then(|f| f.get("local"))
        .and_then(|l| l.get("is_downloading_completed"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let download_active = media_file_value
        .and_then(|f| f.get("local"))
        .and_then(|l| l.get("is_downloading_active"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // Some TDLib versions return a usable local.path without the completed flag. A path with
    // no active download is a cached file, not a queued one.
    let download_completed = completed_flag || (!local_path.is_empty() && !download_active);

    let (media_file_id, media_kind) = match content_type {
        "messagePhoto" => (photo_file_id, "photo".to_string()),
        "messageVideo" => (
            content
                .get("video")
                .and_then(|v| v.get("video"))
                .and_then(|f| f.get("id"))
                .and_then(Value::as_i64)
                .map(|v| v as i32),
            "video".to_string(),
        ),
        "messageAnimation" => (
            content
                .get("animation")
                .and_then(|a| a.get("animation"))
                .and_then(|f| f.get("id"))
                .and_then(Value::as_i64)
                .map(|v| v as i32),
            "animation".to_string(),
        ),
        "messageDocument" => (
            content
                .get("document")
                .and_then(|d| d.get("document"))
                .and_then(|f| f.get("id"))
                .and_then(Value::as_i64)
                .map(|v| v as i32),
            if document_is_media {
                if mime_type.starts_with("video/") {
                    "video".to_string()
                } else if mime_type.starts_with("audio/") {
                    "audio".to_string()
                } else {
                    let file_name = content.get("document").and_then(|d| d.get("file_name")).and_then(Value::as_str).unwrap_or("");
                    let extension = file_name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
                    if matches!(extension.as_str(), "mp4" | "mkv" | "webm" | "mov" | "avi") {
                        "video".to_string()
                    } else {
                        "audio".to_string()
                    }
                }
            } else {
                "document".to_string()
            },
        ),
        "messageAudio" => (
            content
                .get("audio")
                .and_then(|a| a.get("audio"))
                .and_then(|f| f.get("id"))
                .and_then(Value::as_i64)
                .map(|v| v as i32),
            "audio".to_string(),
        ),
        "messageVoiceNote" => (
            content
                .get("voice_note")
                .and_then(|v| v.get("voice"))
                .and_then(|f| f.get("id"))
                .and_then(Value::as_i64)
                .map(|v| v as i32),
            "voice".to_string(),
        ),
        "messageVideoNote" => (
            content
                .get("video_note")
                .and_then(|v| v.get("video"))
                .and_then(|f| f.get("id"))
                .and_then(Value::as_i64)
                .map(|v| v as i32),
            "video_note".to_string(),
        ),
        "messageSticker" => (
            content
                .get("sticker")
                .and_then(|s| s.get("sticker"))
                .and_then(|f| f.get("id"))
                .and_then(Value::as_i64)
                .map(|v| v as i32),
            "sticker".to_string(),
        ),
        _ => (None, String::new()),
    };

    let media_size = match content_type {
        "messagePhoto" => content
            .get("photo")
            .and_then(|p| p.get("sizes"))
            .and_then(Value::as_array)
            .and_then(|sizes| sizes.last())
            .and_then(|s| s.get("photo"))
            .and_then(|f| f.get("size"))
            .and_then(Value::as_i64)
            .unwrap_or(0),
        "messageVideo" => content
            .get("video")
            .and_then(|v| v.get("video"))
            .and_then(|f| f.get("size"))
            .and_then(Value::as_i64)
            .unwrap_or(0),
        "messageAnimation" => content
            .get("animation")
            .and_then(|v| v.get("animation"))
            .and_then(|f| f.get("size"))
            .and_then(Value::as_i64)
            .unwrap_or(0),
        "messageDocument" => content
            .get("document")
            .and_then(|v| v.get("document"))
            .and_then(|f| f.get("size"))
            .and_then(Value::as_i64)
            .unwrap_or(0),
        "messageAudio" => content
            .get("audio")
            .and_then(|v| v.get("audio"))
            .and_then(|f| f.get("size"))
            .and_then(Value::as_i64)
            .unwrap_or(0),
        "messageVoiceNote" => content
            .get("voice_note")
            .and_then(|v| v.get("voice"))
            .and_then(|f| f.get("size"))
            .and_then(Value::as_i64)
            .unwrap_or(0),
        "messageVideoNote" => content
            .get("video_note")
            .and_then(|v| v.get("video"))
            .and_then(|f| f.get("size"))
            .and_then(Value::as_i64)
            .unwrap_or(0),
        _ => 0,
    };

    let (reactions_label, chosen_reaction) = reaction_summary(raw);

    Some(Message {
        id,
        chat_id,
        sender_name: String::new(),
        text,
        date_unix,
        is_outgoing,
        photo,
        photo_file_id,
        thumb_file_id,
        sending_state,
        reply_sender: String::new(),
        reply_preview: String::new(),
        reply_to_message_id: raw
            .get("reply_to")
            .and_then(|r| r.get("message_id"))
            .and_then(Value::as_i64),
        views: raw
            .get("views")
            .and_then(Value::as_i64)
            .or_else(|| {
                raw.get("interaction_info")
                    .and_then(|i| i.get("view_count"))
                    .and_then(Value::as_i64)
            })
            .unwrap_or(0),
        file_name: {
            let from = |key: &str| {
                content
                    .get(key)
                    .and_then(|v| v.get("file_name"))
                    .and_then(Value::as_str)
            };
            from("document")
                .or_else(|| from("video"))
                .or_else(|| from("animation"))
                .or_else(|| from("audio"))
                .unwrap_or("")
                .to_string()
        },
        media_file_id,
        media_kind,
        mime_type,
        duration_secs,
        waveform,
        is_voice,
        is_video_note,
        is_audio,
        is_document,
        is_service: content_type == "messageService",
        service_text,
        media_size,
        local_path,
        downloaded_size,
        download_completed,
        reactions_label,
        chosen_reaction,
        is_deleted: false,
        sender_user_id: raw
            .get("sender_id")
            .and_then(|s| s.get("user_id"))
            .and_then(Value::as_i64),
        sender_chat_id: raw
            .get("sender_id")
            .and_then(|s| s.get("chat_id"))
            .and_then(Value::as_i64),
        custom_emoji_ids,
        custom_emoji_only,
    })
}

/// Turns TDLib's `interaction_info.reactions` into a compact line for the bubble and records
/// which reaction (if any) the current account has chosen, so the UI can toggle it.
fn reaction_summary(raw: &Value) -> (String, String) {
    let Some(reactions) = raw
        .get("interaction_info")
        .and_then(|info| info.get("reactions"))
        .and_then(|r| r.get("reactions"))
        .and_then(Value::as_array)
    else {
        return (String::new(), String::new());
    };

    let mut label = String::new();
    let mut chosen = String::new();
    for reaction in reactions {
        let count = reaction.get("total_count").and_then(Value::as_i64).unwrap_or(0);
        if count <= 0 {
            continue;
        }
        let Some(kind) = reaction.get("type") else { continue };
        let emoji = match kind.get("@type").and_then(Value::as_str) {
            Some("reactionTypeEmoji") => kind
                .get("emoji")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            Some("reactionTypeCustomEmoji") => "⭐".to_string(),
            Some("reactionTypePaid") => "💎".to_string(),
            _ => String::new(),
        };
        if emoji.is_empty() {
            continue;
        }
        if reaction
            .get("is_chosen")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            chosen = emoji.clone();
        }
        if !label.is_empty() {
            label.push_str("  ");
        }
        label.push_str(&format!("{emoji} {count}"));
    }
    (label, chosen)
}

fn hydrate_cached_thumbnail(message: &mut Message) {
    let path = files::thumb_cache_dir().join(format!(
        "{}_{}.png",
        message.chat_id, message.id
    ));
    if let Ok(bytes) = std::fs::read(path) {
        if let Some(image) = decode_image_bytes(&bytes) {
            message.photo = Some(image);
        }
    }
}

/// Pick a fast, good-enough preview size instead of the largest (often 1280-2560px) file.
/// The bubble is ~240px wide, so a 320-480px file looks sharp and downloads several times
/// faster, especially in channels with many photos.
fn photo_thumb_id(sizes: &[Value]) -> Option<&Value> {
    let width = |s: &Value| s.get("width").and_then(Value::as_i64).unwrap_or(0);
    sizes
        .iter()
        .filter(|s| (200..=480).contains(&width(s)))
        .max_by_key(|s| width(s))
        .or_else(|| {
            sizes
                .iter()
                .filter(|s| width(s) <= 800)
                .max_by_key(|s| width(s))
        })
        .or_else(|| sizes.first())
}

/// Readable one-liner for TDLib `messageService` actions.
fn service_description(content: &Value) -> String {
    let action = content.get("action").unwrap_or(&Value::Null);
    let kind = action.get("@type").and_then(Value::as_str).unwrap_or("");
    let text = |key: &str| action.get(key).and_then(Value::as_str).unwrap_or("");
    match kind {
        "messageActionChatAddMember" => "added a member".to_string(),
        "messageActionChatDeleteMember" => "removed a member".to_string(),
        "messageActionChatJoinedByLink" => "joined via invite link".to_string(),
        "messageActionChatJoinedByRequest" => "joined by request".to_string(),
        "messageActionChatCreate" => {
            let title = text("title");
            if title.is_empty() { "created the chat".to_string() } else { format!("created the chat \"{title}\"") }
        }
        "messageActionChannelCreate" => {
            let title = text("title");
            if title.is_empty() { "created the channel".to_string() } else { format!("created the channel \"{title}\"") }
        }
        "messageActionChatEditTitle" => {
            let title = text("title");
            if title.is_empty() { "changed the chat title".to_string() } else { format!("changed the title to \"{title}\"") }
        }
        "messageActionChatEditPhoto" => "changed the chat photo".to_string(),
        "messageActionChatDeletePhoto" => "removed the chat photo".to_string(),
        "messageActionPinMessage" => "pinned a message".to_string(),
        "messageActionChatMigrateTo" => "migrated the chat to a supergroup".to_string(),
        "messageActionChatMigrateFrom" => "migrated the chat from a group".to_string(),
        "messageActionScreenshotTaken" => "took a screenshot".to_string(),
        "messageActionSetMessageTTL" => "changed the auto-delete timer".to_string(),
        "messageActionCustomAction" => {
            let custom = text("text");
            if custom.is_empty() { "service message".to_string() } else { custom.to_string() }
        }
        "messageActionPhoneCall" => "call".to_string(),
        "messageActionGroupCall" => "started a group call".to_string(),
        "messageActionGroupCallScheduled" => "scheduled a group call".to_string(),
        "messageActionGameScore" => "updated the game score".to_string(),
        "messageActionPaymentSent" | "messageActionPaymentSentMe" => "payment".to_string(),
        "messageActionBotAllowed" => "allowed a bot".to_string(),
        "messageActionSetChatTheme" => "changed the chat theme".to_string(),
        other if !other.is_empty() => other.trim_start_matches("messageAction").to_string(),
        _ => "service message".to_string(),
    }
}

fn formatted_text(value: Option<&Value>) -> String {
    value
        .and_then(|v| v.get("text").and_then(Value::as_str).or_else(|| v.as_str()))
        .unwrap_or("")
        .to_string()
}

fn poll_preview(content: &Value) -> String {
    let poll = content.get("poll");
    let question = formatted_text(poll.and_then(|p| p.get("question")));
    let mut result = if question.is_empty() { "Poll".to_string() } else { question };
    if let Some(options) = poll.and_then(|p| p.get("options")).and_then(Value::as_array) {
        for option in options.iter().take(5) {
            let text = formatted_text(option.get("text"));
            if !text.is_empty() {
                result.push_str("\n• ");
                result.push_str(&text);
            }
        }
    }
    result
}

fn location_preview(location: Option<&Value>) -> String {
    let Some(location) = location else { return "Location".to_string() };
    let lat = location.get("latitude").and_then(Value::as_f64).unwrap_or(0.0);
    let lon = location.get("longitude").and_then(Value::as_f64).unwrap_or(0.0);
    format!("Location: {lat:.5}, {lon:.5}")
}

fn thumbnail(media: Option<&Value>) -> Option<DecodedImage> {
    media
        .and_then(|m| m.get("minithumbnail"))
        .and_then(|t| t.get("data"))
        .and_then(Value::as_str)
        .and_then(decode_base64_image)
}

fn video_thumb_id(media: Option<&Value>) -> Option<i32> {
    media
        .and_then(|m| m.get("thumbnail"))
        .and_then(|t| t.get("file"))
        .and_then(|f| f.get("id"))
        .and_then(Value::as_i64)
        .map(|v| v as i32)
}





#[cfg(test)]
mod wrapper_tests {
    use super::*;

    fn raw_message(content: Value) -> Value {
        json!({
            "id": 10,
            "date": 1_700_000_000,
            "is_outgoing": false,
            "sender_id": { "@type": "messageSenderUser", "user_id": 7 },
            "content": content,
        })
    }

    #[test]
    fn service_action_becomes_readable_text() {
        let raw = raw_message(json!({
            "@type": "messageService",
            "action": {
                "@type": "messageActionChatEditTitle",
                "title": "New title",
            },
        }));
        let message = parse_message(1, &raw).expect("service message parses");
        assert!(message.is_service);
        assert_eq!(message.service_text, "changed the title to \"New title\"");
        assert!(message.text.is_empty());
    }

    #[test]
    fn audio_document_is_classified_as_playable_audio() {
        let raw = raw_message(json!({
            "@type": "messageDocument",
            "document": {
                "file_name": "track.mp3",
                "mime_type": "audio/mpeg",
                "document": { "id": 5, "size": 1024 },
            },
            "caption": { "text": "" },
        }));
        let message = parse_message(1, &raw).expect("document parses");
        assert!(message.is_document);
        assert_eq!(message.media_kind, "audio");
        assert_eq!(message.mime_type, "audio/mpeg");
    }

    #[test]
    fn poll_location_contact_and_unknown_have_readable_text() {
        let poll = parse_message(1, &raw_message(json!({
            "@type": "messagePoll",
            "poll": {
                "question": { "text": "Best option?" },
                "options": [ { "text": { "text": "One" } }, { "text": { "text": "Two" } } ]
            }
        }))).unwrap();
        assert!(poll.text.contains("Best option?"));
        assert!(poll.text.contains("One"));

        let location = parse_message(1, &raw_message(json!({
            "@type": "messageLocation",
            "location": { "latitude": 1.25, "longitude": 2.5 }
        }))).unwrap();
        assert!(location.text.contains("1.25000"));

        let contact = parse_message(1, &raw_message(json!({
            "@type": "messageContact",
            "contact": { "first_name": "Ada", "last_name": "Lovelace", "phone_number": "+100" }
        }))).unwrap();
        assert!(contact.text.contains("Ada"));
        assert!(contact.text.contains("+100"));

        let unknown = parse_message(1, &raw_message(json!({ "@type": "messageNewThing" }))).unwrap();
        assert_eq!(unknown.text, "[NewThing]");
    }

    #[test]
    fn forwarded_link_preview_is_visible() {
        let raw = json!({
            "id": 12,
            "date": 1_700_000_000,
            "is_outgoing": false,
            "sender_id": { "@type": "messageSenderUser", "user_id": 7 },
            "forward_info": { "origin": { "@type": "messageOriginUser", "sender_user_id": 7 } },
            "content": {
                "@type": "messageText",
                "text": { "text": "Look at this" },
                "link_preview": {
                    "title": "Example",
                    "description": "Preview",
                    "url": "https://example.com"
                }
            }
        });
        let message = parse_message(1, &raw).unwrap();
        assert!(message.text.starts_with("Forwarded message"));
        assert!(message.text.contains("Example"));
        assert!(message.text.contains("https://example.com"));
    }

    #[test]
    fn pdf_document_stays_external_document() {
        let raw = raw_message(json!({
            "@type": "messageDocument",
            "document": {
                "file_name": "report.pdf",
                "mime_type": "application/pdf",
                "document": { "id": 6, "size": 2048 },
            },
            "caption": { "text": "" },
        }));
        let message = parse_message(1, &raw).expect("document parses");
        assert!(message.is_document);
        assert_eq!(message.media_kind, "document");
    }

    #[test]
    fn custom_emoji_only_message_keeps_tdlib_ids() {
        let raw = raw_message(json!({
            "@type": "messageText",
            "text": {
                "text": "\u{1F600}",
                "entities": [{
                    "offset": 0,
                    "length": 2,
                    "type": {
                        "@type": "textEntityTypeCustomEmoji",
                        "custom_emoji_id": 5123456789i64
                    }
                }]
            }
        }));
        let message = parse_message(1, &raw).expect("custom emoji message parses");
        assert_eq!(message.custom_emoji_ids, vec![5123456789i64]);
        assert!(message.custom_emoji_only);
    }

    #[test]
    fn inline_custom_emoji_is_collected_but_not_big_emoji_only() {
        let raw = raw_message(json!({
            "@type": "messageText",
            "text": {
                "text": "hi \u{1F600}",
                "entities": [{
                    "offset": 3,
                    "length": 2,
                    "type": {
                        "@type": "textEntityTypeCustomEmoji",
                        "custom_emoji_id": 7
                    }
                }]
            }
        }));
        let message = parse_message(1, &raw).expect("message parses");
        assert_eq!(message.custom_emoji_ids, vec![7]);
        assert!(!message.custom_emoji_only);
    }
}

#[cfg(test)]
mod cache_state_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn local_path_without_flags_is_treated_as_cached() {
        let raw = json!({
            "id": 11,
            "date": 1_700_000_000,
            "is_outgoing": false,
            "sender_id": { "@type": "messageSenderUser", "user_id": 7 },
            "content": {
                "@type": "messageDocument",
                "document": {
                    "file_name": "cached.pdf",
                    "mime_type": "application/pdf",
                    "document": {
                        "id": 9,
                        "size": 1024,
                        "local": {
                            "path": "/tmp/cached.pdf",
                            "downloaded_size": 1024,
                            "is_downloading_completed": false,
                            "is_downloading_active": false
                        }
                    }
                },
                "caption": { "text": "" }
            }
        });
        let message = parse_message(1, &raw).expect("message");
        assert_eq!(message.local_path, "/tmp/cached.pdf");
        assert!(message.download_completed);
    }
}

#[cfg(test)]
mod emoji_tests {
    use super::emoji_only_count;

    #[test]
    fn emoji_only_messages_are_detected_with_clusters() {
        assert_eq!(emoji_only_count("\u{1F600}"), Some(1));
        assert_eq!(emoji_only_count("  \u{1F600}  \u{1F389}  "), Some(2));
        assert_eq!(emoji_only_count("\u{1F600}\u{1F389}\u{2764}\u{FE0F}"), Some(3));
        assert_eq!(emoji_only_count("\u{2764}\u{FE0F}"), Some(1));
        assert_eq!(emoji_only_count("\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}"), Some(1));
        assert_eq!(emoji_only_count("\u{1F1FA}\u{1F1E6}"), Some(1));
        assert_eq!(emoji_only_count("1\u{FE0F}\u{20E3}"), Some(1));
    }

    #[test]
    fn mixed_text_and_long_runs_are_not_big_emoji() {
        assert_eq!(emoji_only_count("hello \u{1F600}"), None);
        assert_eq!(emoji_only_count("\u{1F600}\u{1F600}\u{1F600}\u{1F600}"), None);
        assert_eq!(emoji_only_count("123"), None);
        assert_eq!(emoji_only_count(""), None);
    }
}

#[cfg(test)]
mod waveform_tests {
    use super::*;
    use serde_json::json;

    const SAMPLE: &str = "MQAAAAgCgBACCCCAAIIIIYAQQgghhBBCACCEEEIIIYQQQhAihBBECEGIEIQQQwQQAgAhiCBCACGEAEAIIYQA";

    #[test]
    fn unpacks_tdlib_5bit_waveform() {
        let bytes = base64_decode(SAMPLE).expect("base64");
        let samples = unpack_5bit_waveform(&bytes);
        assert_eq!(samples.len(), bytes.len() * 8 / 5);
        assert!(samples.iter().all(|v| (0..=31).contains(v)));
    }

    #[test]
    fn voice_waveform_is_resampled_to_bar_count() {
        let content = json!({ "voice_note": { "waveform": SAMPLE } });
        let bars = parse_voice_waveform(&content, 42, 10);
        assert_eq!(bars.len(), voice_waveform_bars(10));
        assert!(bars.iter().all(|v| (1..=31).contains(v)));
    }

    #[test]
    fn missing_waveform_fallback_is_deterministic() {
        let a = fallback_waveform(55, 30);
        let b = fallback_waveform(55, 30);
        assert_eq!(a, b);
        assert_eq!(a.len(), 30);
        assert!(a.iter().all(|v| (4..=31).contains(v)));
    }
}

