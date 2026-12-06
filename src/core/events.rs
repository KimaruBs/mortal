//! The two event enums that cross the UI-thread / async-core boundary.
//!
//! `UiCommand` flows UI -> core (user did something, go make it happen).
//! `CoreEvent` flows core -> UI (something changed, go redraw it). The UI thread's handler for
//! `CoreEvent` is the ONLY place allowed to touch Slint model state - every async task that
//! produces one of these sends it through `slint::invoke_from_event_loop` rather than touching
//! UI models directly from a Tokio task (see core/app.rs).

use crate::cache::images::DecodedImage;
use crate::storage::archive::ArchivedEntry;
use crate::telegram::{AuthStep, ChatProfile, ChatSummary, MediaKind, Message, ProfileChatItem, ProfileMediaItem};

#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub id: i64,
    pub device: String,
    pub location: String,
    pub last_active: String,
    pub is_current: bool,
}

#[derive(Debug, Clone)]
pub enum UiCommand {
    SubmitPhoneNumber(String),
    SubmitCode(String),
    SubmitPassword(String),
    OpenChat(i64),
    CloseChat(i64),
    /// `force` bypasses the wheel-scroll debounce; it is used by a deliberate scrollbar
    /// drag, where one request is issued per merged page and the UI already serializes them.
    LoadOlderMessages { chat_id: i64, force: bool },
    LoadNewerMessages { chat_id: i64, force: bool },
    SendText { chat_id: i64, text: String, reply_to: Option<i64> },
    SendMedia { chat_id: i64, path: String, kind: MediaKind, reply_to: Option<i64> },
    RequestFullSizeImage { chat_id: i64, message_id: i64, file_id: i32 },
    LoadMoreChats,
    LoadChatAvatars(Vec<i64>),
    SearchChats(String),
    SetChatPinned { chat_id: i64, pinned: bool },
    EditMessage { chat_id: i64, message_id: i64, text: String },
    DeleteMessage { chat_id: i64, message_id: i64 },
    RequestChatStatus(i64),
    RequestProfile(i64),
    RequestProfileMedia { chat_id: i64, tab: i32 },
    RequestProfileChats { user_id: i64 },
    RequestArchive,
    ClearCache,
    SetNotificationsEnabled(bool),
    SetHideMutedChats(bool),
    SetTheme(i32),
    SetArchiveKeepForever(bool),
    SetNotificationSound(bool),
    SetAutoDownloadMedia(bool),
    SetUnlimitedCache(bool),
    SetCacheLimitMb(i32),
    SetMessagePageSize(i32),
    RequestSessions,
    TerminateSession(i64),
    DownloadMedia { chat_id: i64, message_id: i64, file_id: i32, file_name: String, dest: Option<String> },
    OpenMedia { chat_id: i64, message_id: i64, file_id: i32, file_name: String, kind: String },
    /// Re-fetch a full media file for an archived (already deleted) message.
    OpenArchiveMedia { chat_id: i64, message_id: i64, file_id: i32, kind: String },
    SearchChatMessages { chat_id: i64, query: String },
    JumpToMessage { chat_id: i64, message_id: i64 },
    JumpToDate { chat_id: i64, date: i64 },
    JumpToLatest { chat_id: i64 },
    LoadMessageThumb { chat_id: i64, message_id: i64 },
    ForwardMessage { from_chat_id: i64, to_chat_id: i64, message_id: i64 },
    AddReaction { chat_id: i64, message_id: i64, emoji: String },
    RemoveReaction { chat_id: i64, message_id: i64, emoji: String },
    SearchForwardTargets(String),
    Shutdown,
}

#[derive(Debug, Clone)]
pub enum CoreEvent {
    AuthStepChanged(AuthStep),
    AuthError(String),
    SettingsLoaded {
        notifications_enabled: bool,
        hide_muted_chats: bool,
        theme_mode: i32,
        archive_keep_forever: bool,
        notification_sound: bool,
        auto_download_media: bool,
        unlimited_cache: bool,
        cache_limit_mb: i32,
        message_page_size: i32,
    },
    ChatListLoading(bool),
    ChatListLoaded(Vec<ChatSummary>),
    ChatListAppended(Vec<ChatSummary>),
    ChatSearchResults { query: String, chats: Vec<ChatSummary> },
    ChatAvatarReady { chat_id: i64, image: DecodedImage },
    ProfileLoaded(ChatProfile),
    ProfileMediaLoaded { tab: i32, items: Vec<ProfileMediaItem> },
    ProfileChatsLoaded { items: Vec<ProfileChatItem> },
    ArchiveLoaded(Vec<ArchivedEntry>),
    SessionsLoaded(Vec<SessionInfo>),
    DownloadFinished { path: String },
    MediaOpened { chat_id: i64, message_id: i64, path: String, kind: String },
    ArchiveMediaReady { chat_id: i64, message_id: i64, path: String, kind: String },
    ArchiveMediaFailed { chat_id: i64, message_id: i64 },
    MediaOpenFailed { chat_id: i64, message_id: i64 },
    MessageSearchResults {
        chat_id: i64,
        query: String,
        messages: Vec<Message>,
    },
    MessageJumped {
        chat_id: i64,
        messages: Vec<Message>,
        target_id: i64,
    },
    MessageReactionUpdated { chat_id: i64, message: Message },
    Forwarded { to_chat_id: i64, count: usize },
    ForwardTargets { query: String, chats: Vec<ChatSummary> },
    Info(String),
    ChatUpdated(ChatSummary),
    MessagesLoaded {
        chat_id: i64,
        messages: Vec<Message>,
        is_initial_page: bool,
        /// True when `messages` is the complete bounded window, not just a page delta. The UI
        /// replaces the model atomically and restores the saved anchor by message id.
        full_window: bool,
        /// True when the last row in this window is the chat's newest message. Follow mode is
        /// allowed only at the live end; reaching the bottom of an old date window must not
        /// start chasing the present.
        at_live_end: bool,
    },
    /// Verified archived deletions, merged after the live page has already painted.
    ArchivedMessages { chat_id: i64, messages: Vec<Message> },
    MessagesAppended { chat_id: i64, messages: Vec<Message> },
    /// `notify` is the core's notification policy decision (not outgoing, chat not muted, not
    /// a stale backlog message, rate-limited). The UI additionally skips the currently open chat.
    NewMessage { message: Message, notify: bool },
    MessageSent { chat_id: i64, old_message_id: i64, message: Message, failed: bool },
    MessageSenderResolved { chat_id: i64, message_id: i64, sender_name: String },
    /// One downloaded custom-emoji artwork. Not chat-scoped: custom emoji ids are global.
    CustomEmojiReady { custom_emoji_id: i64, image: DecodedImage },
    /// Batched variant used after loading/prefetching a page or jumping to a search hit:
    /// resolving 60 names one by one made each resolution trigger a full message-list
    /// relayout on the UI thread, which looked like a freeze.
    MessageSendersResolved { chat_id: i64, names: Vec<(i64, String)> },
    MessageEdited { chat_id: i64, message_id: i64, text: String },
    MessageViews { chat_id: i64, message_id: i64, views: i64 },
    MessageRemoved { chat_id: i64, message_id: i64 },
    ChatCanSend { chat_id: i64, can_send: bool, can_send_media: bool },
    PinnedMessage { chat_id: i64, message_id: i64, preview: String },
    PinnedList { chat_id: i64, items: Vec<(i64, String)> },
    ChatStatus { chat_id: i64, text: String },
    ChatAction { chat_id: i64, text: String },
    MessageDeleted { chat_id: i64, message_id: i64 },
    FullSizeImageReady { chat_id: i64, message_id: i64, rgba8: Vec<u8>, width: u32, height: u32 },
    FullSizeImageFailed { chat_id: i64, message_id: i64 },
    MessagePhotoReady {
        chat_id: i64,
        message_id: i64,
        image: crate::cache::images::DecodedImage,
    },
    MessagePhotoFailed {
        chat_id: i64,
        message_id: i64,
    },
    /// Progress for a TDLib file download. `file_id` lets the UI update every row that uses
    /// the file (media, full photo, document). Sent from `updateFile`, not by polling.
    FileProgress {
        file_id: i32,
        downloaded: i64,
        total: i64,
        completed: bool,
        active: bool,
        path: String,
    },
    Error(String),
}
