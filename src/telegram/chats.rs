//! Chat list access.
//!
//! TDLib keeps the authoritative, ordered chat list itself (it's the whole point of using
//! TDLib instead of hand-rolling the MTProto layer) - we never store our own copy of "the chat
//! list" in SQLite. `loadChats` + `getChats` is TDLib's documented pagination pattern: you ask
//! it to make sure at least N chats are loaded into its internal list, then read them back.
//!
//! `load_main_list` now pages through the whole list (up to `MAX_MAIN_CHATS`) and fetches chat
//! summaries concurrently, instead of stopping after the first 30.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::Mutex;
use tokio::task::JoinSet;

use super::client::TdClient;
use crate::cache::images::{decode_base64_image, encode_png, DecodedImage};
use crate::cache::lru::ByteBoundedLru;
use crate::platform::files;

const MAX_MAIN_CHATS: usize = 500;
const PAGE: usize = 100;
const FETCH_CONCURRENCY: usize = 12;

#[derive(Debug, Clone)]
pub struct ChatSummary {
    pub id: i64,
    pub title: String,
    pub unread_count: i32,
    pub last_message_preview: String,
    pub last_message_date: i64,
    pub last_message_id: i64,
    pub last_message_outgoing: bool,
    pub avatar: Option<DecodedImage>,
    /// TDLib file id of the small profile photo, used to replace the blurry minithumbnail with
    /// a real avatar in the background.
    pub avatar_file_id: Option<i32>,
    /// True when notifications for this chat are muted, either by a per-chat setting or by the
    /// default scope setting for its chat type.
    pub is_muted: bool,
    pub is_pinned: bool,
    /// Newest outgoing message the peer has read; used for the ✓/✓✓ indicator.
    pub last_read_outbox_message_id: i64,
    pub can_send: bool,
    pub can_send_media: bool,
    /// For private chats: the peer user id, used for online/typing status updates.
    pub peer_user_id: Option<i64>,
    pub pinned_message_id: i64,
    pub is_channel: bool,
}

#[derive(Debug, Clone)]
pub struct ChatProfile {
    pub title: String,
    pub subtitle: String,
    pub username: String,
    pub bio: String,
    pub avatar: Option<DecodedImage>,
    pub initial: String,
    pub telegram_id: String,
    pub phone: String,
    pub members_label: String,
    pub online_label: String,
    pub kind_label: String,
    pub user_id: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct ProfileMediaItem {
    pub title: String,
    pub subtitle: String,
    pub kind: String,
}

#[derive(Debug, Clone)]
pub struct ProfileChatItem {
    pub chat_id: i64,
    pub title: String,
    pub subtitle: String,
    pub initial: String,
}

/// Effective default mute state of the private/group/channel scopes. A chat whose
/// `use_default_mute_for` is true follows the matching scope setting.
#[derive(Clone, Copy, Default)]
struct ScopeMutes {
    private: bool,
    group: bool,
    channel: bool,
}

#[derive(Clone)]
pub struct Chats {
    client: TdClient,
    scopes: Arc<Mutex<Option<ScopeMutes>>>,
    /// Keyed by chat id, not by TDLib file id: file ids can be reused after TDLib recreates
    /// its local file database, which used to show a photo from a different chat.
    avatars: Arc<std::sync::Mutex<ByteBoundedLru<(i64, i32), DecodedImage>>>,
    me_id: Arc<std::sync::Mutex<Option<i64>>>,
}

impl Chats {
    pub fn new(client: TdClient) -> Self {
        Self {
            client,
            scopes: Arc::new(Mutex::new(None)),
            avatars: Arc::new(std::sync::Mutex::new(ByteBoundedLru::new(32 * 1024 * 1024))),
            me_id: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    async fn my_user_id(&self) -> Option<i64> {
        if let Some(id) = *self.me_id.lock().unwrap() {
            return Some(id);
        }
        let me = self
            .client
            .call("getMe", json!({}), Duration::from_secs(5))
            .await
            .ok()?;
        let id = me.get("id").and_then(Value::as_i64)?;
        *self.me_id.lock().unwrap() = Some(id);
        Some(id)
    }

    /// Checks whether the current account may post in this chat. TDLib's chat permissions are
    /// for regular members; channel administrators can still post even when those are false,
    /// which is why the admin membership is checked as a fallback.
    pub async fn can_post(&self, chat_id: i64) -> (bool, bool) {
        let Ok(chat) = self
            .client
            .call("getChat", json!({ "chat_id": chat_id }), Duration::from_secs(5))
            .await
        else {
            return (true, true);
        };
        let permissions = chat.get("permissions");
        let mut can_send = permissions
            .and_then(|p| p.get("can_send_basic_messages"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let mut can_media = can_send
            && permissions
                .map(|p| {
                    ["can_send_photos", "can_send_videos", "can_send_documents"]
                        .iter()
                        .any(|k| p.get(*k).and_then(Value::as_bool).unwrap_or(true))
                })
                .unwrap_or(true);

        if !can_send
            && chat
                .get("type")
                .and_then(|t| t.get("@type"))
                .and_then(Value::as_str)
                == Some("chatTypeSupergroup")
        {
            if let Some(user_id) = self.my_user_id().await {
                if let Ok(member) = self
                    .client
                    .call(
                        "getChatMember",
                        json!({
                            "chat_id": chat_id,
                            "member_id": { "@type": "messageSenderUser", "user_id": user_id },
                        }),
                        Duration::from_secs(5),
                    )
                    .await
                {
                    let status = member
                        .get("status")
                        .and_then(|s| s.get("@type"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if status == "chatMemberStatusAdministrator"
                        || status == "chatMemberStatusCreator"
                    {
                        can_send = true;
                        can_media = true;
                    }
                }
            }
        }
        (can_send, can_media)
    }

    /// Download and decode a profile photo (the "small" file TDLib already tracks). Cached per
    /// file id; the chat list calls this in the background after the summaries arrive.
    pub async fn load_avatar(&self, chat_id: i64, file_id: i32) -> Option<DecodedImage> {
        let key = (chat_id, file_id);
        {
            let mut cache = self.avatars.lock().unwrap();
            if let Some(cached) = cache.get(&key).cloned() {
                return Some(cached);
            }
        }

        // Owner-keyed cache. Never read the legacy `{file_id}.img` files: those can point to
        // a different chat after TDLib reuses a file id.
        let cache_path = files::avatar_cache_dir().join(format!("chat_{chat_id}.png"));
        if let Ok(bytes) = tokio::fs::read(&cache_path).await {
            if let Some(decoded) = crate::cache::images::decode_image_bytes(&bytes) {
                let size = decoded.rgba8.len();
                self.avatars
                    .lock()
                    .unwrap()
                    .put(key, decoded.clone(), size);
                return Some(decoded);
            }
        }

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
                Duration::from_secs(15),
            )
            .await
            .ok()?;

        let path = resp
            .get("local")
            .and_then(|l| l.get("path"))
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())?;
        let bytes = tokio::fs::read(path).await.ok()?;
        let decoded = crate::cache::images::decode_image_bytes(&bytes)?;
        if let Some(png) = encode_png(&decoded) {
            let _ = tokio::fs::write(&cache_path, png).await;
        }
        let size = decoded.rgba8.len();
        self.avatars
            .lock()
            .unwrap()
            .put(key, decoded.clone(), size);
        Some(decoded)
    }

    /// Online / last-seen text for a private chat's peer.
    pub async fn peer_status(&self, chat_id: i64) -> String {
        let Ok(chat) = self
            .client
            .call("getChat", json!({ "chat_id": chat_id }), Duration::from_secs(5))
            .await
        else {
            return String::new();
        };
        let Some(user_id) = chat
            .get("type")
            .and_then(|t| t.get("user_id"))
            .and_then(Value::as_i64)
        else {
            return String::new();
        };
        let user = self
            .client
            .call("getUser", json!({ "user_id": user_id }), Duration::from_secs(5))
            .await
            .unwrap_or(Value::Null);
        user.get("status")
            .map(status_text)
            .unwrap_or_default()
    }

    pub async fn set_pinned(&self, chat_id: i64, pinned: bool) {
        self.client
            .send(
                "toggleChatIsPinned",
                json!({
                    "chat_id": chat_id,
                    "chat_list": { "@type": "chatListMain" },
                    "is_pinned": pinned,
                }),
            )
            .await;
    }

    /// Shared-media / shared-chat tabs. Each call is bounded and only happens when the user
    /// opens the corresponding tab.
    pub async fn load_profile_media(&self, chat_id: i64, tab: i32) -> Vec<ProfileMediaItem> {
        let filter = match tab {
            1 => json!({ "@type": "searchMessagesFilterPhotoAndVideo" }),
            2 => json!({ "@type": "searchMessagesFilterDocument" }),
            3 => json!({ "@type": "searchMessagesFilterVoiceNote" }),
            4 => json!({ "@type": "searchMessagesFilterUrl" }),
            _ => return Vec::new(),
        };
        let Ok(resp) = self
            .client
            .call(
                "searchChatMessages",
                json!({
                    "chat_id": chat_id,
                    "query": "",
                    "from_message_id": 0,
                    "offset": 0,
                    "limit": 30,
                    "filter": filter,
                }),
                Duration::from_secs(8),
            )
            .await
        else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for raw in resp.get("messages").and_then(Value::as_array).into_iter().flatten() {
            let Some(message) = crate::telegram::messages::parse_message(chat_id, raw) else { continue };
            let kind = if message.media_kind.is_empty() {
                "message".to_string()
            } else {
                message.media_kind.clone()
            };
            let title = if !message.text.is_empty() {
                message.text.chars().take(90).collect::<String>()
            } else if !message.file_name.is_empty() {
                message.file_name.clone()
            } else {
                match kind.as_str() {
                    "photo" => "Photo".to_string(),
                    "video" => "Video".to_string(),
                    "voice" => "Voice message".to_string(),
                    "document" => "Document".to_string(),
                    "url" => "Link".to_string(),
                    _ => "Media".to_string(),
                }
            };
            let date = crate::platform::timefmt::chat_time(message.date_unix);
            let subtitle = if message.is_outgoing {
                format!("You · {date}")
            } else {
                format!("{} · {date}", message.sender_name)
            };
            out.push(ProfileMediaItem { title, subtitle, kind });
        }
        out
    }

    pub async fn load_groups_in_common(&self, user_id: i64) -> Vec<ProfileChatItem> {
        let Ok(resp) = self
            .client
            .call(
                "getGroupsInCommon",
                json!({ "user_id": user_id, "offset_chat_id": 0, "limit": 30 }),
                Duration::from_secs(8),
            )
            .await
        else {
            return Vec::new();
        };
        let ids: Vec<i64> = resp
            .get("chat_ids")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_i64)
            .take(30)
            .collect();
        let order: HashMap<i64, usize> =
            ids.iter().enumerate().map(|(i, id)| (*id, i)).collect();
        let mut out: Vec<ProfileChatItem> = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(FETCH_CONCURRENCY) {
            let mut set = JoinSet::new();
            for &chat_id in chunk {
                let this = self.clone();
                set.spawn(async move { (chat_id, this.fetch_chat(chat_id).await) });
            }
            while let Some(result) = set.join_next().await {
                if let Ok((chat_id, Some(summary))) = result {
                    let initial = summary
                        .title
                        .chars()
                        .next()
                        .map(|c| c.to_uppercase().collect::<String>())
                        .unwrap_or_else(|| "#".to_string());
                    out.push(ProfileChatItem {
                        chat_id,
                        title: summary.title,
                        subtitle: summary.last_message_preview,
                        initial,
                    });
                }
            }
        }
        out.sort_by_key(|item| order.get(&item.chat_id).copied().unwrap_or(usize::MAX));
        out
    }

    /// Profile information for the profile panel: name, type, username, member count and bio.
    pub async fn load_profile(&self, chat_id: i64) -> Option<ChatProfile> {
        let chat = self
            .client
            .call("getChat", json!({ "chat_id": chat_id }), Duration::from_secs(5))
            .await
            .ok()?;
        let title = chat.get("title").and_then(Value::as_str).unwrap_or("").to_string();
        let initial = title
            .chars()
            .next()
            .map(|c| c.to_uppercase().collect::<String>())
            .unwrap_or_default();

        let chat_type = chat.get("type");
        let kind = chat_type
            .and_then(|t| t.get("@type"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let mut subtitle = "Private chat".to_string();
        let mut username = String::new();
        let mut bio = String::new();
        let mut telegram_id = chat_id.to_string();
        let mut phone = String::new();
        let mut members_label = String::new();
        let mut online_label = String::new();
        let mut kind_label = "Private chat".to_string();
        let mut profile_user_id = None;

        match kind {
            "chatTypePrivate" => {
                let user_id = chat_type
                    .and_then(|t| t.get("user_id"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                telegram_id = user_id.to_string();
                let user = self
                    .client
                    .call("getUser", json!({ "user_id": user_id }), Duration::from_secs(5))
                    .await
                    .unwrap_or(Value::Null);
                username = first_username(&user);
                profile_user_id = Some(user_id);
                phone = user
                    .get("phone_number")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                online_label = user
                    .get("status")
                    .map(user_status_label)
                    .unwrap_or_default();
                if !phone.is_empty() {
                    subtitle = "Private chat".to_string();
                }
                if let Ok(full) = self
                    .client
                    .call(
                        "getUserFullInfo",
                        json!({ "user_id": user_id }),
                        Duration::from_secs(5),
                    )
                    .await
                {
                    bio = full
                        .get("bio")
                        .and_then(|b| b.get("text"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                }
            }
            "chatTypeSupergroup" => {
                let supergroup_id = chat_type
                    .and_then(|t| t.get("supergroup_id"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let is_channel = chat_type
                    .and_then(|t| t.get("is_channel"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let sg = self
                    .client
                    .call(
                        "getSupergroup",
                        json!({ "supergroup_id": supergroup_id }),
                        Duration::from_secs(5),
                    )
                    .await
                    .unwrap_or(Value::Null);
                username = sg.get("username").and_then(Value::as_str).unwrap_or("").to_string();
                let mut members = 0i64;
                if let Ok(full) = self
                    .client
                    .call(
                        "getSupergroupFullInfo",
                        json!({ "supergroup_id": supergroup_id }),
                        Duration::from_secs(5),
                    )
                    .await
                {
                    bio = full
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    members = full.get("member_count").and_then(Value::as_i64).unwrap_or(0);
                }
                kind_label = if is_channel { "Channel".to_string() } else { "Group".to_string() };
                members_label = if is_channel {
                    format!("{members} subscribers")
                } else {
                    format!("{members} members")
                };
                subtitle = if is_channel {
                    format!("Channel · {members} subscribers")
                } else {
                    format!("Group · {members} members")
                };
            }
            "chatTypeBasicGroup" => {
                let basic_group_id = chat_type
                    .and_then(|t| t.get("basic_group_id"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let mut members = 0i64;
                if let Ok(full) = self
                    .client
                    .call(
                        "getBasicGroupFullInfo",
                        json!({ "basic_group_id": basic_group_id }),
                        Duration::from_secs(5),
                    )
                    .await
                {
                    bio = full
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    members = full
                        .get("members")
                        .and_then(Value::as_array)
                        .map(|m| m.len() as i64)
                        .unwrap_or(0);
                }
                kind_label = "Group".to_string();
                members_label = format!("{members} members");
                subtitle = format!("Group · {members} members");
            }
            _ => {}
        }

        let avatar_file_id = chat_photo_file_id(&chat);
        let avatar = match avatar_file_id {
            Some(file_id) => self.load_avatar(chat_id, file_id).await,
            None => None,
        };

        Some(ChatProfile {
            title,
            subtitle,
            username,
            bio,
            avatar,
            initial,
            telegram_id,
            phone,
            members_label,
            online_label,
            kind_label,
            user_id: profile_user_id,
        })
    }

    /// Loads one page of the main chat list. The UI only asks for the first
    /// `INITIAL_CHAT_PAGE` chats and requests more when the user scrolls, instead of resolving
    /// (and keeping in RAM) every chat up front.
    pub async fn load_page(&self, offset: usize, page_size: usize) -> Result<Vec<ChatSummary>, String> {
        let want = (offset + page_size).min(MAX_MAIN_CHATS);
        let ids = self.load_ids(want).await?;
        let slice: Vec<i64> = ids.iter().skip(offset).take(page_size).copied().collect();
        let order: HashMap<i64, usize> =
            slice.iter().enumerate().map(|(i, id)| (*id, i)).collect();

        let mut out = Vec::with_capacity(slice.len());
        for chunk in slice.chunks(FETCH_CONCURRENCY) {
            let mut set = JoinSet::new();
            for &id in chunk {
                let this = self.clone();
                set.spawn(async move { this.fetch_chat(id).await });
            }
            while let Some(result) = set.join_next().await {
                if let Ok(Some(summary)) = result {
                    out.push(summary);
                }
            }
        }

        out.sort_by_key(|c| order.get(&c.id).copied().unwrap_or(usize::MAX));
        Ok(out)
    }

    /// Global chat search: local TDLib index plus the server index (so chats that are not in
    /// the currently loaded 30-row window, and @usernames, are still found).
    pub async fn search(&self, query: &str) -> Vec<ChatSummary> {
        let mut ids = Vec::new();
        let mut seen = HashSet::new();
        let local = self.client.call(
            "searchChats",
            json!({ "query": query, "limit": 25 }),
            Duration::from_secs(10),
        );
        let server = self.client.call(
            "searchChatsOnServer",
            json!({ "query": query, "limit": 25 }),
            Duration::from_secs(10),
        );
        let (local, server) = tokio::join!(local, server);
        for resp in [local, server].into_iter().flatten() {
            if let Some(arr) = resp.get("chat_ids").and_then(Value::as_array) {
                for id in arr.iter().filter_map(Value::as_i64) {
                    if seen.insert(id) {
                        ids.push(id);
                    }
                }
            }
        }
        // The UI merges matching chats it already has, so a few dozen remote hits are plenty.
        // Fetching 100 summaries per keystroke used to keep TDLib busy long after the user
        // stopped typing, which made the next search/open feel frozen.
        ids.truncate(40);

        let mut out = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(FETCH_CONCURRENCY) {
            let mut set = JoinSet::new();
            for &id in chunk {
                let this = self.clone();
                set.spawn(async move { this.fetch_chat(id).await });
            }
            while let Some(result) = set.join_next().await {
                if let Ok(Some(summary)) = result {
                    out.push(summary);
                }
            }
        }
        out
    }

    async fn load_ids(&self, want: usize) -> Result<Vec<i64>, String> {
        let mut ids = Vec::new();
        let mut seen = HashSet::new();
        let mut get_limit = want.min(PAGE);

        loop {
            let load = self
                .client
                .call(
                    "loadChats",
                    json!({ "chat_list": { "@type": "chatListMain" }, "limit": PAGE }),
                    Duration::from_secs(10),
                )
                .await;
            let exhausted = load
                .as_ref()
                .map(|v| {
                    v.get("@type").and_then(Value::as_str) == Some("error")
                        && v.get("code").and_then(Value::as_i64) == Some(404)
                })
                .unwrap_or(false);

            let resp = self
                .client
                .call(
                    "getChats",
                    json!({ "chat_list": { "@type": "chatListMain" }, "limit": get_limit }),
                    Duration::from_secs(10),
                )
                .await
                .map_err(|e| e.to_string())?;

            if resp.get("@type").and_then(Value::as_str) == Some("error") {
                return Err(resp
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("getChats failed")
                    .to_string());
            }

            if let Some(arr) = resp.get("chat_ids").and_then(Value::as_array) {
                for id in arr.iter().filter_map(Value::as_i64) {
                    if seen.insert(id) {
                        ids.push(id);
                    }
                }
            }

            if exhausted || ids.len() >= want || ids.len() < get_limit || ids.len() >= MAX_MAIN_CHATS {
                break;
            }
            get_limit = (get_limit + PAGE).min(MAX_MAIN_CHATS);
        }

        Ok(ids)
    }

    /// Fetch (and cache) the effective mute settings for the three chat scopes.
    async fn scope_mutes(&self) -> ScopeMutes {
        let mut guard = self.scopes.lock().await;
        if let Some(cached) = *guard {
            return cached;
        }
        let scopes = ScopeMutes {
            private: self.scope_muted("notificationSettingsScopePrivateChats").await,
            group: self.scope_muted("notificationSettingsScopeGroupChats").await,
            channel: self.scope_muted("notificationSettingsScopeChannelChats").await,
        };
        log::debug!(
            "notification scopes: private_muted={} group_muted={} channel_muted={}",
            scopes.private,
            scopes.group,
            scopes.channel
        );
        *guard = Some(scopes);
        scopes
    }

    async fn scope_muted(&self, scope_type: &str) -> bool {
        self.client
            .call(
                "getNotificationSettings",
                json!({ "scope": { "@type": scope_type } }),
                Duration::from_secs(5),
            )
            .await
            .ok()
            .and_then(|v| v.get("mute_for").and_then(Value::as_i64))
            .map(|mute_for| mute_for > 0)
            .unwrap_or(false)
    }

    /// Resolve one chat into a UI-friendly summary. Public because `core::app` refreshes single
    /// chats when TDLib reports `updateChatLastMessage` / read-state changes.
    pub async fn fetch_chat(&self, chat_id: i64) -> Option<ChatSummary> {
        let chat = self
            .client
            .call("getChat", json!({ "chat_id": chat_id }), Duration::from_secs(5))
            .await
            .ok()?;
        if chat.get("@type").and_then(Value::as_str) == Some("error") {
            log::debug!("getChat({chat_id}) failed: {chat}");
            return None;
        }
        let scopes = self.scope_mutes().await;

        let mut title = chat.get("title").and_then(Value::as_str).unwrap_or("").to_string();
        if title.trim().is_empty() {
            title = "Deleted account".to_string();
        }
        let unread_count = chat.get("unread_count").and_then(Value::as_i64).unwrap_or(0) as i32;

        let last_message = chat.get("last_message");
        let last_message_date = last_message
            .and_then(|m| m.get("date"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let last_message_id = last_message
            .and_then(|m| m.get("id"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let last_message_outgoing = last_message
            .and_then(|m| m.get("is_outgoing"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let last_message_preview = last_message
            .and_then(|m| m.get("content"))
            .map(summarize_message_content)
            .unwrap_or_default();

        let avatar_file_id = chat_photo_file_id(&chat);

        // Prefer the cached high-quality face, but fall back to the embedded 20px
        // minithumbnail so every row has something immediately. The async avatar download
        // replaces it with the sharp version moments later.
        let avatar = avatar_file_id
            .and_then(|file_id| {
                let mut cache = self.avatars.lock().unwrap();
                cache.get(&(chat_id, file_id)).cloned()
            })
            .or_else(|| {
                chat.get("photo")
                    .and_then(|p| p.get("minithumbnail"))
                    .and_then(|t| t.get("data"))
                    .and_then(Value::as_str)
                    .and_then(decode_base64_image)
            });

        let permissions = chat.get("permissions");
        let can_send = permissions
            .and_then(|p| p.get("can_send_basic_messages"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let can_send_media = can_send
            && permissions
                .map(|p| {
                    ["can_send_photos", "can_send_videos", "can_send_documents"]
                        .iter()
                        .any(|k| p.get(*k).and_then(Value::as_bool).unwrap_or(true))
                })
                .unwrap_or(true);
        let peer_user_id = chat
            .get("type")
            .filter(|t| t.get("@type").and_then(Value::as_str) == Some("chatTypePrivate"))
            .and_then(|t| t.get("user_id"))
            .and_then(Value::as_i64);

        let is_pinned = chat
            .get("positions")
            .and_then(Value::as_array)
            .map(|positions| {
                positions.iter().any(|p| {
                    p.get("list")
                        .and_then(|l| l.get("@type"))
                        .and_then(Value::as_str)
                        == Some("chatListMain")
                        && p.get("is_pinned").and_then(Value::as_bool).unwrap_or(false)
                })
            })
            .unwrap_or(false);
        let last_read_outbox_message_id = chat
            .get("last_read_outbox_message_id")
            .and_then(Value::as_i64)
            .unwrap_or(0);

        let (use_default_mute, mute_for) = chat
            .get("notification_settings")
            .map(|settings| {
                let use_default = settings
                    .get("use_default_mute_for")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let mute_for = settings.get("mute_for").and_then(Value::as_i64).unwrap_or(0);
                (use_default, mute_for)
            })
            .unwrap_or((true, 0));
        let is_muted = if use_default_mute {
            default_scope_muted(&chat, scopes)
        } else {
            mute_for > 0
        };

        log::debug!("chat {chat_id} {title:?}: unread={unread_count} muted={is_muted}");

        Some(ChatSummary {
            id: chat_id,
            title,
            unread_count,
            last_message_preview,
            last_message_date,
            last_message_id,
            last_message_outgoing,
            avatar,
            avatar_file_id,
            is_muted,
            is_pinned,
            last_read_outbox_message_id,
            can_send,
            can_send_media,
            peer_user_id,
            pinned_message_id: chat
                .get("pinned_message_id")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            is_channel: chat
                .get("type")
                .map(|t| {
                    t.get("@type").and_then(Value::as_str) == Some("chatTypeSupergroup")
                        && t.get("is_channel").and_then(Value::as_bool).unwrap_or(false)
                })
                .unwrap_or(false),
        })
    }
}

pub fn status_text(status: &Value) -> String {
    match status.get("@type").and_then(Value::as_str).unwrap_or("") {
        "userStatusOnline" => "online".to_string(),
        "userStatusOffline" => status
            .get("was_online")
            .and_then(Value::as_i64)
            .map(|ts| format!("last seen {}", crate::platform::timefmt::chat_time(ts)))
            .unwrap_or_else(|| "offline".to_string()),
        "userStatusRecently" => "last seen recently".to_string(),
        "userStatusLastWeek" => "last seen last week".to_string(),
        "userStatusLastMonth" => "last seen last month".to_string(),
        _ => String::new(),
    }
}

fn first_username(user: &Value) -> String {
    user.get("usernames")
        .and_then(|u| u.get("active_usernames"))
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_default()
}

/// Some channels expose only a `big` profile photo, so prefer `small` but fall back to `big`
/// instead of showing a letter avatar for the whole session.
fn user_status_label(status: &Value) -> String {
    match status.get("@type").and_then(Value::as_str).unwrap_or("") {
        "userStatusOnline" => "online".to_string(),
        "userStatusOffline" => {
            let was = status.get("was_online").and_then(Value::as_i64).unwrap_or(0);
            if was > 0 {
                format!("last seen {}", crate::platform::timefmt::chat_time(was))
            } else {
                "offline".to_string()
            }
        }
        "userStatusRecently" => "last seen recently".to_string(),
        "userStatusLastWeek" => "last seen within a week".to_string(),
        "userStatusLastMonth" => "last seen within a month".to_string(),
        _ => String::new(),
    }
}

fn chat_photo_file_id(chat: &Value) -> Option<i32> {
    let photo = chat.get("photo")?;
    ["small", "big"]
        .iter()
        .find_map(|key| {
            photo
                .get(*key)
                .and_then(|f| f.get("id"))
                .and_then(Value::as_i64)
        })
        .map(|v| v as i32)
}

fn default_scope_muted(chat: &Value, scopes: ScopeMutes) -> bool {
    let chat_type = chat.get("type");
    let kind = chat_type
        .and_then(|t| t.get("@type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    match kind {
        "chatTypePrivate" | "chatTypeSecret" => scopes.private,
        "chatTypeSupergroup" => {
            let is_channel = chat_type
                .and_then(|t| t.get("is_channel"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if is_channel {
                scopes.channel
            } else {
                scopes.group
            }
        }
        // Basic groups and anything unknown follow the group scope.
        _ => scopes.group,
    }
}

/// Chat-list rows are one line tall, so collapse embedded newlines/whitespace from message
/// text and cap the length.
fn one_line(text: &str) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = joined.chars().take(120).collect();
    if joined.chars().count() > 120 {
        out.push('\u{2026}');
    }
    out
}

pub fn summarize_content(content: &Value) -> String {
    summarize_message_content(content)
}

fn summarize_message_content(content: &Value) -> String {
    let caption = one_line(
        content
            .get("caption")
            .and_then(|c| c.get("text"))
            .and_then(Value::as_str)
            .unwrap_or(""),
    );

    let with_caption = |label: &str| {
        if caption.is_empty() {
            label.to_string()
        } else {
            format!("{label} {caption}")
        }
    };

    match content.get("@type").and_then(Value::as_str) {
        Some("messageText") => one_line(
            content
                .get("text")
                .and_then(|t| t.get("text"))
                .and_then(Value::as_str)
                .unwrap_or(""),
        ),
        Some("messagePhoto") => with_caption("Photo"),
        Some("messageVideo") => with_caption("Video"),
        Some("messageVideoNote") => "Video message".to_string(),
        Some("messageVoiceNote") => "Voice message".to_string(),
        Some("messageAudio") => with_caption("Audio"),
        Some("messageDocument") => {
            let name = one_line(
                content
                    .get("document")
                    .and_then(|d| d.get("file_name"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("File"),
            );
            format!("{name}")
        }
        Some("messageSticker") => "Sticker".to_string(),
        Some("messageAnimation") => "GIF".to_string(),
        Some("messagePoll") => "Poll".to_string(),
        Some("messageLocation") | Some("messageVenue") => "Location".to_string(),
        Some("messageContact") => "Contact".to_string(),
        Some("messageCall") => "Call".to_string(),
        Some("messageGame") => "Game".to_string(),
        Some("messageService") => String::new(),
        Some(other) => other.trim_start_matches("message").to_string(),
        None => String::new(),
    }
}



