//! Wires everything together, matching brief point C ("no lots of threads"):
//!   - the Slint UI event loop owns the main thread (started from main.rs, not here)
//!   - ONE Tokio multi-thread runtime, built with a small worker cap, runs everything async:
//!     the TDLib update/command loop below, image decode/download work, and disk IO. Tokio's
//!     own thread pool is the "small pool for image processing + background disk tasks" from
//!     the brief - we don't hand-roll a second pool on top of it.
//!   - the TDLib receive thread (telegram::client) is the one necessary exception: TDLib
//!     requires it to be a single dedicated OS thread, not a pool.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use tokio::sync::{mpsc, Mutex};

use crate::cache::ImageCache;
use crate::core::events::{CoreEvent, SessionInfo, UiCommand};
use crate::core::state::AppState;
use crate::platform::files;
use crate::storage::{Archive, ChatCache, Database, Settings};
use crate::telegram::{Auth, AuthStep, Chats, Messages, TdClient};
use crate::telegram::messages::PAGE_SIZE;

pub struct App {
    pub to_core: mpsc::Sender<UiCommand>,
    pub from_core: Mutex<mpsc::Receiver<CoreEvent>>,
}

/// Credentials default to this build's own api_id/api_hash from https://my.telegram.org so the
/// app can be started without setting environment variables. TG_API_ID / TG_API_HASH still take
/// precedence when set, which is handy for a separate/test build.
fn load_credentials() -> Result<crate::telegram::auth::AppCredentials, String> {
    // No credentials are baked into the source. Get your own api_id/api_hash at
    // https://my.telegram.org and export them before starting Mortal.
    let api_id: i32 = std::env::var("TG_API_ID")
        .map_err(|_| {
            "TG_API_ID is not set. Get api_id/api_hash at https://my.telegram.org and export TG_API_ID / TG_API_HASH."
                .to_string()
        })?
        .parse()
        .map_err(|_| "TG_API_ID is not a valid integer".to_string())?;
    let api_hash = std::env::var("TG_API_HASH")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            "TG_API_HASH is not set. Get api_id/api_hash at https://my.telegram.org and export TG_API_ID / TG_API_HASH."
                .to_string()
        })?;

    Ok(crate::telegram::auth::AppCredentials {
        api_id,
        api_hash,
        database_directory: files::tdlib_database_dir().to_string_lossy().into_owned(),
        files_directory: files::tdlib_files_dir().to_string_lossy().into_owned(),
        use_test_dc: std::env::var("TG_USE_TEST_DC").as_deref() == Ok("1"),
    })
}

/// Handle to the local SQLite database for background workers (currently the photo-thumbnail
/// task, which upgrades archived previews from 20px to ~320px).
static ARCHIVE_DB: std::sync::OnceLock<Arc<std::sync::Mutex<Database>>> = std::sync::OnceLock::new();

impl App {
    /// Builds the whole async side and starts it running on `runtime`. Returns the two channel
    /// ends the UI thread uses to talk to it. `runtime` is a `&'static Runtime` created once in
    /// main.rs and kept alive for the process lifetime (see main.rs for why it's 'static).
    pub fn spawn(runtime: &'static tokio::runtime::Runtime) -> Arc<App> {
        let (to_core, mut command_rx) = mpsc::channel::<UiCommand>(64);
        let (event_tx, event_rx) = mpsc::channel::<CoreEvent>(256);

        let app = Arc::new(App { to_core, from_core: Mutex::new(event_rx) });

        runtime.spawn(async move {
            files::ensure_dirs_exist().ok();

            let creds = match load_credentials() {
                Ok(c) => c,
                Err(e) => {
                    let _ = event_tx.send(CoreEvent::Error(e)).await;
                    return;
                }
            };

            // TG_TDLIB_VERBOSITY raises TDLib's own logging (0 fatal .. 5 everything); it
            // writes to stderr. Handy when the client sticks on "Connecting".
            let verbosity = std::env::var("TG_TDLIB_VERBOSITY")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(1);
            let client = TdClient::new(verbosity);
            // These options are only accepted after setTdlibParameters, so they are sent once
            // authorization reaches Ready (see below), not here.
            let client_for_ready = client.clone();
            let auth = Auth::new(client.clone());
            let chats_api = Chats::new(client.clone());
            let messages_api = Messages::new(client.clone());
            let mut images = ImageCache::new(client.clone());

            let db = match Database::open(&files::sqlite_path().to_string_lossy()) {
                Ok(db) => Arc::new(std::sync::Mutex::new(db)),
                Err(e) => {
                    let _ = event_tx.send(CoreEvent::Error(format!("local database: {e}"))).await;
                    return;
                }
            };

            // Thumbnail worker needs a handle to upgrade the archived preview to 320px.
            let _ = ARCHIVE_DB.set(db.clone());

            let archive_keep_forever = {
                let db = db.lock().unwrap();
                Settings::new(&db).get_bool("archive_keep_forever", true)
            };
            let sqlite_size = std::fs::metadata(files::sqlite_path())
                .map(|m| m.len())
                .unwrap_or(0);
            {
                let db = db.lock().unwrap();
                let archive = Archive::new(&db);
                if let Ok(changed) = archive.trim_bloated_previews() {
                    if changed && sqlite_size > 128 * 1024 * 1024 {
                        log::info!("compacting bloated message cache (VACUUM)");
                        let _ = db.vacuum();
                    }
                }
                if archive_keep_forever {
                    // "Keep everything": retain the text + tiny preview of every message the
                    // app has seen, so even a deletion months later can still be shown.
                } else {
                    let _ = archive.prune_seen(30);
                    let _ = archive.prune_deleted(2000);
                }
            }
            cleanup_archive_media(&db, archive_keep_forever);
            {
                let db = db.lock().unwrap();
                let settings = Settings::new(&db);
                if !settings.get_bool("owner_keyed_media_cache_v1", false) {
                    // Older builds stored avatars keyed only by TDLib file id. After a TDLib
                    // file-database rebuild those ids can point at different chats, so drop
                    // the potentially contaminated cached rows once.
                    let _ = db
                        .conn()
                        .execute("UPDATE chat_summary_cache SET avatar_png = NULL", []);
                    let _ = settings.set_bool("owner_keyed_media_cache_v1", true);
                }
            }
            let cached_chats = {
                let db = db.lock().unwrap();
                let _ = ChatCache::new(&db).prune(100);
                ChatCache::new(&db).load(100).unwrap_or_default()
            };

            let (
                notifications_enabled,
                hide_muted_chats,
                theme_mode,
                notification_sound,
                auto_download_media,
                unlimited_cache,
                cache_limit_mb,
                message_page_size,
            ) = {
                let db = db.lock().unwrap();
                let settings = Settings::new(&db);
                (
                    settings.get_bool("notifications_enabled", true),
                    settings.get_bool("hide_muted_chats", false),
                    settings
                        .get("theme_mode")
                        .ok()
                        .flatten()
                        .and_then(|v| v.parse::<i32>().ok())
                        .unwrap_or(0),
                    settings.get_bool("notification_sound", true),
                    settings.get_bool("auto_download_media", true),
                    settings.get_bool("unlimited_cache", false),
                    settings
                        .get("cache_limit_mb")
                        .ok()
                        .flatten()
                        .and_then(|v| v.parse::<i32>().ok())
                        .unwrap_or(512),
                    settings
                        .get("message_page_size")
                        .ok()
                        .flatten()
                        .and_then(|v| v.parse::<i32>().ok())
                        .unwrap_or(PAGE_SIZE),
                )
            };
            messages_api.set_page_size(message_page_size);
            let state = Arc::new(Mutex::new(AppState::new()));
            {
                let mut state = state.lock().await;
                state.set_notifications_enabled(notifications_enabled);
                state.set_auto_download_media(auto_download_media);
            }
            let _ = event_tx
                .send(CoreEvent::SettingsLoaded {
                    notifications_enabled,
                    hide_muted_chats,
                    theme_mode,
                    archive_keep_forever,
                    notification_sound,
                    auto_download_media,
                    unlimited_cache,
                    cache_limit_mb,
                    message_page_size,
                })
                .await;

            // Auth state machine -> CoreEvent::AuthStepChanged. Once this reaches Ready we load
            // the chat list for the first time.
            let (auth_tx, mut auth_rx) = mpsc::channel(8);
            auth.watch(creds, auth_tx);

            let event_tx_auth = event_tx.clone();
            let chats_api_for_ready = chats_api.clone();
            let state_for_ready = state.clone();
            let db_for_auth = db.clone();
            tokio::spawn(async move {
                while let Some(step) = auth_rx.recv().await {
                    let is_ready = matches!(step, AuthStep::Ready);
                    let _ = event_tx_auth.send(CoreEvent::AuthStepChanged(step)).await;
                    if is_ready {
                        // Let TDLib drop message objects that have been out of view for a
                        // while; the main knob for its own RAM usage on large chats.
                        client_for_ready
                            .send(
                                "setOption",
                                serde_json::json!({
                                    "name": "message_unload_delay",
                                    "value": { "@type": "optionValueInteger", "value": 60 }
                                }),
                            )
                            .await;
                        if let Ok(value) = client_for_ready
                            .call(
                                "getOption",
                                serde_json::json!({ "name": "message_unload_delay" }),
                                std::time::Duration::from_secs(5),
                            )
                            .await
                        {
                            log::warn!("TDLib message_unload_delay option: {value}");
                        }
                        // Keep TDLib's own file cache bounded too: photos/videos otherwise
                        // accumulate in tdlib-files and can easily reach several GB.
                        client_for_ready
                            .send(
                                "optimizeStorage",
                                serde_json::json!({
                                    "size": 300_000_000i64,
                                    "ttl": 3 * 86_400,
                                    "count": 500,
                                    "immunity_delay": 30,
                                    "file_types": [],
                                    "chat_ids": [],
                                    "exclude_chat_ids": [],
                                    "chat_limit": 0,
                                }),
                            )
                            .await;
                        if !cached_chats.is_empty() {
                            // Paint the last known list immediately; TDLib replaces it below.
                            state_for_ready
                                .lock()
                                .await
                                .set_chat_list(cached_chats.clone());
                            let _ = event_tx_auth
                                .send(CoreEvent::ChatListLoaded(cached_chats.clone()))
                                .await;
                        }
                        if cached_chats.is_empty() {
                            let _ = event_tx_auth.send(CoreEvent::ChatListLoading(true)).await;
                        } else {
                            let _ = event_tx_auth.send(CoreEvent::ChatListLoading(false)).await;
                        }
                        if let Ok(list) = chats_api_for_ready.load_page(0, 20).await {
                            let avatars: Vec<(i64, i32)> = list
                                .iter()
                                .filter_map(|c| c.avatar_file_id.map(|f| (c.id, f)))
                                .collect();
                            state_for_ready.lock().await.set_chat_list(list.clone());
                            let _ = event_tx_auth.send(CoreEvent::ChatListLoaded(list.clone())).await;
                            if let Ok(db) = db_for_auth.lock() {
                                let cache = ChatCache::new(&db);
                                let _ = cache.save(&list);
                                let _ = cache.prune(100);
                            }
                            // Warm only the first screen. Later pages stay lazy and are
                            // requested by the visible-range callback.
                            for (chat_id, file_id) in avatars {
                                let chats = chats_api_for_ready.clone();
                                let tx = event_tx_auth.clone();
                                let sem = avatar_semaphore().clone();
                                let state = state_for_ready.clone();
                                tokio::spawn(async move {
                                    let _permit = sem.acquire_owned().await.ok();
                                    if let Some(image) = chats.load_avatar(chat_id, file_id).await {
                                        remember_chat_avatar(&state, chat_id, &image).await;
                                        let _ = tx
                                            .send(CoreEvent::ChatAvatarReady { chat_id, image })
                                            .await;
                                    }
                                });
                            }
                        }
                        let _ = event_tx_auth.send(CoreEvent::ChatListLoading(false)).await;
                    }
                }
            });

            // Raw TDLib updates not already handled by the auth watcher: new/edited/deleted
            // messages, chat last-message changes. These feed both the archive (storage) and
            // the UI (CoreEvent).
            {
                let mut updates = client.subscribe();
                let event_tx_updates = event_tx.clone();
                let state_for_updates = state.clone();
                let chats_for_updates = chats_api.clone();
                let messages_for_updates = messages_api.clone();
                let db_for_updates = db.clone();
                tokio::spawn(async move {
                    // The connection lives behind a std Mutex and is never held across an await,
                    // so this future stays Send while the update path can still archive messages.
                    loop {
                        let value = match updates.recv().await {
                            Ok(v) => v,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        };
                        handle_update(
                            &value,
                            &event_tx_updates,
                            &state_for_updates,
                            &chats_for_updates,
                            &messages_for_updates,
                            &db_for_updates,
                        )
                        .await;
                    }
                });
            }

            // Auto-load-older debounce: the Slint ListView fires `scrolled` continuously while
            // the user drags near the top, and prepending a page can itself change scroll
            // position. One page per chat per 800ms is plenty.
            let mut last_older_load: std::collections::HashMap<i64, std::time::Instant> =
                std::collections::HashMap::new();
            let mut last_newer_load: std::collections::HashMap<i64, std::time::Instant> =
                std::collections::HashMap::new();
            let resolved_dates: Arc<Mutex<std::collections::HashMap<(i64, i64), i64>>> =
                Arc::new(Mutex::new(std::collections::HashMap::new()));
            // When TDLib says there is nothing newer, remember the newest loaded id so a user
            // parked at the bottom doesn't hammer getChatHistory on every wheel event. A new
            // message changes the id and automatically re-enables paging.
            let mut newer_exhausted: std::collections::HashMap<i64, i64> =
                std::collections::HashMap::new();
            let mut loading_more_chats = false;
            let mut chats_exhausted = false;
            let mut requested_avatars: std::collections::HashSet<i64> =
                std::collections::HashSet::new();
            let chat_search_generation = Arc::new(AtomicU64::new(0));
            let chat_search_lock = Arc::new(tokio::sync::Mutex::new(()));
            let message_search_generation = Arc::new(AtomicU64::new(0));

            // UI commands -> actual TDLib calls / cache work.
            while let Some(cmd) = command_rx.recv().await {
                match cmd {
                    UiCommand::SubmitPhoneNumber(phone) => {
                        if let Err(e) = auth.submit_phone_number(&phone).await {
                            let _ = event_tx.send(CoreEvent::AuthError(e)).await;
                        }
                    }
                    UiCommand::SubmitCode(code) => {
                        if let Err(e) = auth.submit_code(&code).await {
                            let _ = event_tx.send(CoreEvent::AuthError(e)).await;
                        }
                    }
                    UiCommand::SubmitPassword(password) => {
                        if let Err(e) = auth.submit_password(&password).await {
                            let _ = event_tx.send(CoreEvent::AuthError(e)).await;
                        }
                    }
                    UiCommand::OpenChat(chat_id) => {
                        // Shared chats (profile -> Chats) are often not in the lazy main chat
                        // list. Resolve their summary first, otherwise the header stays blank
                        // and the list has no row to merge later updates into.
                        let known = state.lock().await.chat_list.iter().any(|c| c.id == chat_id);
                        if !known {
                            if let Some(summary) = chats_api.fetch_chat(chat_id).await {
                                state.lock().await.update_chat_summary(summary.clone());
                                let _ = event_tx.send(CoreEvent::ChatUpdated(summary)).await;
                            }
                        }
                        // Clear the chat-list badge immediately; TDLib's read-inbox update will
                        // confirm it a moment later.
                        let cleared = {
                            let mut state = state.lock().await;
                            state.chat_list.iter_mut().find(|c| c.id == chat_id).map(|chat| {
                                chat.unread_count = 0;
                                chat.clone()
                            })
                        };
                        if let Some(summary) = cleared {
                            let _ = event_tx.send(CoreEvent::ChatUpdated(summary)).await;
                        }
                        messages_api.mark_open(chat_id).await;
                        match messages_api.load_latest(chat_id).await {
                            Ok(page) => {
                                let ids: Vec<i64> = page.iter().map(|m| m.id).collect();
                                messages_api.mark_read(chat_id, &ids).await;
                                {
                                    let chats = chats_api.clone();
                                    let tx = event_tx.clone();
                                    tokio::spawn(async move {
                                        let (can_send, can_send_media) = chats.can_post(chat_id).await;
                                        let _ = tx
                                            .send(CoreEvent::ChatCanSend {
                                                chat_id,
                                                can_send,
                                                can_send_media,
                                            })
                                            .await;
                                    });
                                }
                                state.lock().await.open_chat(chat_id, page.clone());
                                {
                                    let messages = messages_api.clone();
                                    let tx = event_tx.clone();
                                    tokio::spawn(async move {
                                        let items = messages.pinned_messages(chat_id).await;
                                        if !items.is_empty() {
                                            let _ = tx
                                                .send(CoreEvent::PinnedList { chat_id, items })
                                                .await;
                                        }
                                    });
                                }
                                let _ = event_tx
                                    .send(CoreEvent::MessagesLoaded {
                                        chat_id,
                                        messages: page.clone(),
                                        is_initial_page: true,
                                    })
                                    .await;
                                let title = chat_title(&state, chat_id).await;
                                archive_page(&db, &title, chat_id, &page);
                                if state.lock().await.auto_download_media() {
                                    spawn_photo_downloads(messages_api.clone(), event_tx.clone(), chat_id, &page);
                                }
                                spawn_sender_resolution(messages_api.clone(), event_tx.clone(), chat_id, &page);
                                spawn_archived_merge(
                                    messages_api.clone(),
                                    db.clone(),
                                    event_tx.clone(),
                                    chat_id,
                                    page.iter().map(|m| m.id).collect(),
                                );

                                if page.len() < 10 {
                                    // TDLib can keep returning a tiny page for a moment after
                                    // openChat. Re-ask in the background and replace the list
                                    // when more messages appear, instead of making the user
                                    // leave and re-enter the chat.
                                    let messages = messages_api.clone();
                                    let tx = event_tx.clone();
                                    let state = state.clone();
                                    let db = db.clone();
                                    let initial_len = page.len();
                                    tokio::spawn(async move {
                                        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
                                        if let Ok(more) = messages.load_latest(chat_id).await {
                                            if more.len() > initial_len {
                                                let more_ids = more.iter().map(|m| m.id).collect();
                                                let photos = more.clone();
                                                state.lock().await.open_chat(chat_id, more.clone());
                                                let _ = tx
                                                    .send(CoreEvent::MessagesLoaded {
                                                        chat_id,
                                                        messages: more,
                                                        is_initial_page: true,
                                                    })
                                                    .await;
                                                spawn_archived_merge(
                                                    messages.clone(),
                                                    db.clone(),
                                                    tx.clone(),
                                                    chat_id,
                                                    more_ids,
                                                );
                                                if state.lock().await.auto_download_media() {
                                                    spawn_photo_downloads(
                                                        messages.clone(),
                                                        tx.clone(),
                                                        chat_id,
                                                        &photos,
                                                    );
                                                }
                                            }
                                        }
                                    });
                                }
                            }
                            Err(e) => {
                                let _ = event_tx.send(CoreEvent::Error(e)).await;
                            }
                        }
                    }
                    UiCommand::CloseChat(chat_id) => {
                        state.lock().await.close_chat(chat_id);
                        messages_api.close_chat(chat_id).await;
                    }
                    UiCommand::LoadOlderMessages(chat_id) => {
                        let now = std::time::Instant::now();
                        if let Some(last) = last_older_load.get(&chat_id) {
                            if now.duration_since(*last) < std::time::Duration::from_millis(800) {
                                continue;
                            }
                        }
                        last_older_load.insert(chat_id, now);

                        let oldest = state.lock().await.oldest_loaded_id(chat_id);
                        if let Some(oldest_id) = oldest {
                            log::debug!("loading older messages in chat {chat_id} before id {oldest_id}");
                            match messages_api.load_older(chat_id, oldest_id).await {
                                Ok(page) => {
                                    if page.is_empty() {
                                        log::debug!("no more history in chat {chat_id}");
                                        continue;
                                    }
                                    log::debug!("loaded {} older messages in chat {chat_id}", page.len());
                                    let older_ids: Vec<i64> = page.iter().map(|m| m.id).collect();
                                    messages_api.mark_read(chat_id, &older_ids).await;
                                    state.lock().await.prepend_older(chat_id, page.clone());
                                    let _ = event_tx
                                        .send(CoreEvent::MessagesLoaded {
                                            chat_id,
                                            messages: page.clone(),
                                            is_initial_page: false,
                                        })
                                        .await;
                                    let title = chat_title(&state, chat_id).await;
                                    archive_page(&db, &title, chat_id, &page);
                                    if state.lock().await.auto_download_media() {
                                    spawn_photo_downloads(messages_api.clone(), event_tx.clone(), chat_id, &page);
                                }
                                    spawn_sender_resolution(messages_api.clone(), event_tx.clone(), chat_id, &page);
                                }
                                Err(e) => {
                                    let _ = event_tx.send(CoreEvent::Error(e)).await;
                                }
                            }
                        }
                    }
                    UiCommand::LoadNewerMessages(chat_id) => {
                        let now = std::time::Instant::now();
                        if let Some(last) = last_newer_load.get(&chat_id) {
                            // Only collapse duplicate scroll events; don't block deliberate
                            // repeated paging at the bottom.
                            if now.duration_since(*last) < std::time::Duration::from_millis(150) {
                                continue;
                            }
                        }
                        last_newer_load.insert(chat_id, now);

                        let (newest, loaded) = {
                            let state = state.lock().await;
                            (
                                state.newest_loaded_id(chat_id),
                                state.open_message_count(chat_id),
                            )
                        };
                        if loaded > 1000 {
                            continue;
                        }
                        if let Some(newest_id) = newest {
                            if newer_exhausted.get(&chat_id) == Some(&newest_id) {
                                continue;
                            }
                            log::debug!("load newer chat {chat_id}: newest={newest_id} loaded={loaded}");
                            match messages_api.load_newer(chat_id, newest_id).await {
                                Ok(page) => {
                                    log::debug!("load newer chat {chat_id}: got {} messages", page.len());
                                    if page.is_empty() {
                                        newer_exhausted.insert(chat_id, newest_id);
                                        continue;
                                    }
                                    newer_exhausted.remove(&chat_id);
                                    let ids: Vec<i64> = page.iter().map(|m| m.id).collect();
                                    messages_api.mark_read(chat_id, &ids).await;
                                    state.lock().await.append_newer(chat_id, page.clone());
                                    let _ = event_tx
                                        .send(CoreEvent::MessagesAppended {
                                            chat_id,
                                            messages: page.clone(),
                                        })
                                        .await;
                                    let title = chat_title(&state, chat_id).await;
                                    archive_page(&db, &title, chat_id, &page);
                                    if state.lock().await.auto_download_media() {
                                        spawn_photo_downloads(
                                            messages_api.clone(),
                                            event_tx.clone(),
                                            chat_id,
                                            &page,
                                        );
                                    }
                                    spawn_sender_resolution(
                                        messages_api.clone(),
                                        event_tx.clone(),
                                        chat_id,
                                        &page,
                                    );
                                }
                                Err(e) => {
                                    let _ = event_tx.send(CoreEvent::Error(e)).await;
                                }
                            }
                        }
                    }
                    UiCommand::SetNotificationsEnabled(enabled) => {
                        {
                            let db = db.lock().unwrap();
                            let _ = Settings::new(&db).set_bool("notifications_enabled", enabled);
                        }
                        state
                            .lock()
                            .await
                            .set_notifications_enabled(enabled);
                    }
                    UiCommand::SetHideMutedChats(hidden) => {
                        {
                            let db = db.lock().unwrap();
                            let _ = Settings::new(&db).set_bool("hide_muted_chats", hidden);
                        }
                    }
                    UiCommand::LoadMoreChats => {
                        if loading_more_chats || chats_exhausted {
                            continue;
                        }
                        loading_more_chats = true;
                        let offset = state.lock().await.chat_list.len();
                        match chats_api.load_page(offset, 60).await {
                            Ok(list) => {
                                if list.is_empty() {
                                    chats_exhausted = true;
                                } else {
                                    log::debug!("loaded {} more chats", list.len());
                                    state.lock().await.chat_list.extend(list.clone());
                                    if let Ok(db) = db.lock() {
                                        let _ = ChatCache::new(&db).save(&list);
                                    }
                                    // Add the rows to the UI *before* starting avatar
                                    // downloads. A cached avatar can otherwise finish before
                                    // ChatListAppended reaches the UI and be dropped because no
                                    // row with that chat id exists yet.
                                    let _ = event_tx.send(CoreEvent::ChatListAppended(list)).await;
                                }
                            }
                            Err(e) => log::warn!("loading more chats: {e}"),
                        }
                        loading_more_chats = false;
                    }
                    UiCommand::LoadChatAvatars(chat_ids) => {
                        for chat_id in chat_ids {
                            if !requested_avatars.insert(chat_id) {
                                continue;
                            }
                            let avatar_file_id = state
                                .lock()
                                .await
                                .chat_list
                                .iter()
                                .find(|c| c.id == chat_id)
                                .and_then(|c| c.avatar_file_id);
                            let Some(file_id) = avatar_file_id else { continue };
                            let chats = chats_api.clone();
                            let tx = event_tx.clone();
                            let state = state.clone();
                            let sem = avatar_semaphore().clone();
                            tokio::spawn(async move {
                                let _permit = sem.acquire_owned().await.ok();
                                if let Some(image) = chats.load_avatar(chat_id, file_id).await {
                                    remember_chat_avatar(&state, chat_id, &image).await;
                                    let _ = tx
                                        .send(CoreEvent::ChatAvatarReady { chat_id, image })
                                        .await;
                                }
                            });
                        }
                    }
                    UiCommand::SearchChats(query) => {
                        let generation = chat_search_generation.fetch_add(1, Ordering::Relaxed) + 1;
                        let chats = chats_api.clone();
                        let tx = event_tx.clone();
                        let state = state.clone();
                        let search_generation = chat_search_generation.clone();
                        let search_lock = chat_search_lock.clone();
                        tokio::spawn(async move {
                            // Debounce before touching TDLib. Typing quickly now cancels the
                            // older requests here instead of queueing one full remote search
                            // (local + server + dozens of getChat calls) per keypress.
                            tokio::time::sleep(std::time::Duration::from_millis(180)).await;
                            if search_generation.load(Ordering::Relaxed) != generation {
                                return;
                            }
                            // Only one remote search at a time: a newer keystroke must not
                            // pile another 40 getChat calls on top of the running one.
                            let _search_guard = search_lock.lock().await;
                            if search_generation.load(Ordering::Relaxed) != generation {
                                return;
                            }
                            let list = chats.search(&query).await;
                            if search_generation.load(Ordering::Relaxed) != generation {
                                return;
                            }
                            let avatars: Vec<(i64, i32)> = list
                                .iter()
                                .filter_map(|c| c.avatar_file_id.map(|f| (c.id, f)))
                                .collect();
                            let _ = tx
                                .send(CoreEvent::ChatSearchResults { query, chats: list })
                                .await;
                            for (chat_id, file_id) in avatars {
                                let chats = chats.clone();
                                let tx = tx.clone();
                                let sem = avatar_semaphore().clone();
                                let state = state.clone();
                                tokio::spawn(async move {
                                    let _permit = sem.acquire_owned().await.ok();
                                    if let Some(image) = chats.load_avatar(chat_id, file_id).await {
                                        remember_chat_avatar(&state, chat_id, &image).await;
                                        let _ = tx
                                            .send(CoreEvent::ChatAvatarReady { chat_id, image })
                                            .await;
                                    }
                                });
                            }
                        });
                    }
                    UiCommand::SetChatPinned { chat_id, pinned } => {
                        chats_api.set_pinned(chat_id, pinned).await;
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                        if let Some(summary) = chats_api.fetch_chat(chat_id).await {
                            let summary = keep_sharp_avatar(&state, summary).await;
                            state.lock().await.update_chat_summary(summary.clone());
                            let _ = event_tx.send(CoreEvent::ChatUpdated(summary)).await;
                        }
                    }
                    UiCommand::SendMedia { chat_id, path, kind, reply_to } => {
                        match messages_api.send_media(chat_id, &path, kind, reply_to).await {
                            Ok(Some(message)) => {
                                let _ = event_tx
                                    .send(CoreEvent::NewMessage { message, notify: false })
                                    .await;
                            }
                            Ok(None) => {}
                            Err(e) => {
                                let _ = event_tx.send(CoreEvent::Error(e)).await;
                            }
                        }
                    }
                    UiCommand::EditMessage { chat_id, message_id, text } => {
                        if let Err(e) = messages_api.edit_text(chat_id, message_id, &text).await {
                            let _ = event_tx.send(CoreEvent::Error(e)).await;
                        }
                    }
                    UiCommand::DeleteMessage { chat_id, message_id } => {
                        messages_api.delete_message(chat_id, message_id).await;
                    }
                    UiCommand::RequestChatStatus(chat_id) => {
                        let text = chats_api.peer_status(chat_id).await;
                        let _ = event_tx.send(CoreEvent::ChatStatus { chat_id, text }).await;
                    }
                    UiCommand::RequestProfile(chat_id) => {
                        if let Some(profile) = chats_api.load_profile(chat_id).await {
                            let _ = event_tx.send(CoreEvent::ProfileLoaded(profile)).await;
                        }
                    }
                    UiCommand::RequestProfileMedia { chat_id, tab } => {
                        let chats = chats_api.clone();
                        let tx = event_tx.clone();
                        tokio::spawn(async move {
                            let items = chats.load_profile_media(chat_id, tab).await;
                            let _ = tx.send(CoreEvent::ProfileMediaLoaded { tab, items }).await;
                        });
                    }
                    UiCommand::RequestProfileChats { user_id } => {
                        let chats = chats_api.clone();
                        let tx = event_tx.clone();
                        tokio::spawn(async move {
                            let items = chats.load_groups_in_common(user_id).await;
                            let _ = tx.send(CoreEvent::ProfileChatsLoaded { items }).await;
                        });
                    }
                    UiCommand::RequestArchive => {
                        let rows = {
                            let db = db.lock().unwrap();
                            Archive::new(&db).deleted_messages(2000).unwrap_or_default()
                        };
                        let _ = event_tx.send(CoreEvent::ArchiveLoaded(rows)).await;
                    }
                    UiCommand::ClearCache => {
                        if let Ok(db) = db.lock() {
                            let _ = ChatCache::new(&db).clear();
                        }
                    }
                    UiCommand::SetTheme(mode) => {
                        let db = db.lock().unwrap();
                        let _ = Settings::new(&db).set("theme_mode", &mode.to_string());
                    }
                    UiCommand::SetArchiveKeepForever(enabled) => {
                        let db = db.lock().unwrap();
                        let _ = Settings::new(&db).set_bool("archive_keep_forever", enabled);
                    }
                    UiCommand::SetNotificationSound(enabled) => {
                        let db = db.lock().unwrap();
                        let _ = Settings::new(&db).set_bool("notification_sound", enabled);
                    }
                    UiCommand::SetAutoDownloadMedia(enabled) => {
                        {
                            let db = db.lock().unwrap();
                            let _ = Settings::new(&db).set_bool("auto_download_media", enabled);
                        }
                        state.lock().await.set_auto_download_media(enabled);
                    }
                    UiCommand::SetUnlimitedCache(enabled) => {
                        let cap = {
                            let db = db.lock().unwrap();
                            let settings = Settings::new(&db);
                            let _ = settings.set_bool("unlimited_cache", enabled);
                            settings
                                .get("cache_limit_mb")
                                .ok()
                                .flatten()
                                .and_then(|v| v.parse::<i32>().ok())
                                .unwrap_or(512)
                        };
                        if !enabled {
                            apply_cache_limit(cap);
                        }
                    }
                    UiCommand::SetCacheLimitMb(mb) => {
                        let mb = mb.clamp(64, 4096);
                        let unlimited = {
                            let db = db.lock().unwrap();
                            let settings = Settings::new(&db);
                            let _ = settings.set("cache_limit_mb", &mb.to_string());
                            settings.get_bool("unlimited_cache", false)
                        };
                        if !unlimited {
                            apply_cache_limit(mb);
                        }
                    }
                    UiCommand::SetMessagePageSize(size) => {
                        let size = size.clamp(20, 500);
                        {
                            let db = db.lock().unwrap();
                            let _ = Settings::new(&db).set("message_page_size", &size.to_string());
                        }
                        messages_api.set_page_size(size);
                    }
                    UiCommand::DownloadMedia { chat_id: _chat_id, message_id: _message_id, file_id, file_name, dest } => {
                        let path = match dest {
                            Some(dest) => messages_api.download_to_path(file_id, &dest).await,
                            None => messages_api.download_to_downloads(file_id, &file_name).await,
                        };
                        match path {
                            Some(path) => {
                                let _ = event_tx
                                    .send(CoreEvent::DownloadFinished {
                                        path: path.to_string_lossy().into_owned(),
                                    })
                                    .await;
                            }
                            None => {
                                let _ = event_tx
                                    .send(CoreEvent::Error(
                                        "failed to download file".to_string(),
                                    ))
                                    .await;
                            }
                        }
                    }
                    UiCommand::OpenMedia {
                        chat_id,
                        message_id,
                        file_id,
                        file_name,
                        kind,
                    } => {
                        let messages = messages_api.clone();
                        let tx = event_tx.clone();
                        tokio::spawn(async move {
                            let _ = file_name;
                            match messages.download_file_path(file_id).await {
                                Some(path) => {
                                    let _ = tx
                                        .send(CoreEvent::MediaOpened {
                                            chat_id,
                                            message_id,
                                            path: path.to_string_lossy().into_owned(),
                                            kind,
                                        })
                                        .await;
                                }
                                None => {
                                    let _ = tx
                                        .send(CoreEvent::MediaOpenFailed {
                                            chat_id,
                                            message_id,
                                        })
                                        .await;
                                }
                            }
                        });
                    }
                    UiCommand::OpenArchiveMedia { chat_id, message_id, file_id, kind } => {
                        let messages = messages_api.clone();
                        let tx = event_tx.clone();
                        tokio::spawn(async move {
                            match messages.download_file_path(file_id).await {
                                Some(path) => {
                                    let _ = tx
                                        .send(CoreEvent::ArchiveMediaReady {
                                            chat_id,
                                            message_id,
                                            path: path.to_string_lossy().into_owned(),
                                            kind,
                                        })
                                        .await;
                                }
                                None => {
                                    let _ = tx
                                        .send(CoreEvent::ArchiveMediaFailed { chat_id, message_id })
                                        .await;
                                }
                            }
                        });
                    }
                    UiCommand::SearchChatMessages { chat_id, query } => {
                        let generation =
                            message_search_generation.fetch_add(1, Ordering::Relaxed) + 1;
                        let messages = messages_api.clone();
                        let tx = event_tx.clone();
                        let search_generation = message_search_generation.clone();
                        tokio::spawn(async move {
                            // A short debounce keeps typing from firing one TDLib search per
                            // keystroke. The UI also ignores results whose query no longer
                            // matches the search box.
                            tokio::time::sleep(std::time::Duration::from_millis(240)).await;
                            if search_generation.load(Ordering::Relaxed) != generation {
                                return;
                            }
                            match messages.search_chat(chat_id, &query, 60).await {
                                Ok(found) => {
                                    if search_generation.load(Ordering::Relaxed) != generation {
                                        return;
                                    }
                                    let _ = tx
                                        .send(CoreEvent::MessageSearchResults {
                                            chat_id,
                                            query,
                                            messages: found,
                                        })
                                        .await;
                                }
                                Err(e) => {
                                    let _ = tx
                                        .send(CoreEvent::Info(format!("Search failed: {e}")))
                                        .await;
                                }
                            }
                        });
                    }
                    UiCommand::JumpToDate { chat_id, date } => {
                        if let Some(message_id) = resolved_dates.lock().await.get(&(chat_id, date)).copied() {
                            let messages = messages_api.clone();
                            let tx = event_tx.clone();
                            let state = state.clone();
                            tokio::spawn(async move {
                                if let Ok(page) = messages.load_around(chat_id, message_id).await {
                                    state.lock().await.replace_messages(chat_id, page.clone());
                                    let _ = tx
                                        .send(CoreEvent::MessageJumped { chat_id, messages: page, target_id: message_id })
                                        .await;
                                }
                            });
                        } else {
                            let messages = messages_api.clone();
                            let tx = event_tx.clone();
                            let state = state.clone();
                            let resolved_dates = resolved_dates.clone();
                            tokio::spawn(async move {
                                if let Some(target) = messages.message_by_date(chat_id, date).await {
                                    resolved_dates.lock().await.insert((chat_id, date), target.id);
                                    if let Ok(page) = messages.load_around(chat_id, target.id).await {
                                        let target_id = target.id;
                                        state.lock().await.replace_messages(chat_id, page.clone());
                                        let _ = tx
                                            .send(CoreEvent::MessageJumped { chat_id, messages: page, target_id })
                                            .await;
                                    }
                                }
                            });
                        }
                    }
                    UiCommand::LoadMessageThumb { chat_id, message_id } => {
                        let thumb = state
                            .lock()
                            .await
                            .find_message(chat_id, message_id)
                            .and_then(|m| m.thumb_file_id);
                        if let Some(file_id) = thumb {
                            let messages = messages_api.clone();
                            let tx = event_tx.clone();
                            tokio::spawn(async move {
                                match messages.load_photo_thumb(chat_id, message_id, file_id).await {
                                    Some(image) => {
                                        let _ = tx
                                            .send(CoreEvent::MessagePhotoReady { chat_id, message_id, image })
                                            .await;
                                    }
                                    None => {
                                        let _ = tx
                                            .send(CoreEvent::MessagePhotoFailed { chat_id, message_id })
                                            .await;
                                    }
                                }
                            });
                        }
                    }
                    UiCommand::JumpToMessage { chat_id, message_id } => {
                        let messages = messages_api.clone();
                        let tx = event_tx.clone();
                        let state = state.clone();
                        tokio::spawn(async move {
                            match messages.load_around(chat_id, message_id).await {
                                Ok(page) => {
                                    let photos = page.clone();
                                    state
                                        .lock()
                                        .await
                                        .replace_messages(chat_id, page.clone());
                                    let _ = tx
                                        .send(CoreEvent::MessageJumped {
                                            chat_id,
                                            messages: page,
                                            target_id: message_id,
                                        })
                                        .await;
                                    if state.lock().await.auto_download_media() {
                                        spawn_photo_downloads(
                                            messages.clone(),
                                            tx.clone(),
                                            chat_id,
                                            &photos,
                                        );
                                    }
                                    spawn_sender_resolution(
                                        messages.clone(),
                                        tx.clone(),
                                        chat_id,
                                        &photos,
                                    );
                                }
                                Err(e) => {
                                    let _ = tx
                                        .send(CoreEvent::Info(format!("Can't open message: {e}")))
                                        .await;
                                }
                            }
                        });
                    }
                    UiCommand::ForwardMessage {
                        from_chat_id,
                        to_chat_id,
                        message_id,
                    } => {
                        let messages = messages_api.clone();
                        let chats = chats_api.clone();
                        let tx = event_tx.clone();
                        let state = state.clone();
                        tokio::spawn(async move {
                            match messages
                                .forward_messages(from_chat_id, to_chat_id, message_id)
                                .await
                            {
                                Ok(count) if count > 0 => {
                                    if let Some(summary) = chats.fetch_chat(to_chat_id).await {
                                        let summary = keep_sharp_avatar(&state, summary).await;
                                        state
                                            .lock()
                                            .await
                                            .update_chat_summary(summary.clone());
                                        let _ = tx.send(CoreEvent::ChatUpdated(summary)).await;
                                    }
                                    let _ = tx
                                        .send(CoreEvent::Forwarded { to_chat_id, count })
                                        .await;
                                }
                                Ok(_) => {
                                    let _ = tx
                                        .send(CoreEvent::Info(
                                            "This message can't be forwarded.".to_string(),
                                        ))
                                        .await;
                                }
                                Err(e) => {
                                    let _ = tx
                                        .send(CoreEvent::Info(format!("Forward failed: {e}")))
                                        .await;
                                }
                            }
                        });
                    }
                    UiCommand::AddReaction {
                        chat_id,
                        message_id,
                        emoji,
                    } => {
                        let messages = messages_api.clone();
                        let tx = event_tx.clone();
                        tokio::spawn(async move {
                            if let Err(e) = messages.add_reaction(chat_id, message_id, &emoji).await {
                                let _ = tx
                                    .send(CoreEvent::Info(format!("Reaction failed: {e}")))
                                    .await;
                                return;
                            }
                            if let Some(message) = messages.get_message(chat_id, message_id).await {
                                let _ = tx
                                    .send(CoreEvent::MessageReactionUpdated {
                                        chat_id,
                                        message,
                                    })
                                    .await;
                            }
                        });
                    }
                    UiCommand::RemoveReaction {
                        chat_id,
                        message_id,
                        emoji,
                    } => {
                        let messages = messages_api.clone();
                        let tx = event_tx.clone();
                        tokio::spawn(async move {
                            if let Err(e) =
                                messages.remove_reaction(chat_id, message_id, &emoji).await
                            {
                                let _ = tx
                                    .send(CoreEvent::Info(format!("Reaction failed: {e}")))
                                    .await;
                                return;
                            }
                            if let Some(message) = messages.get_message(chat_id, message_id).await {
                                let _ = tx
                                    .send(CoreEvent::MessageReactionUpdated {
                                        chat_id,
                                        message,
                                    })
                                    .await;
                            }
                        });
                    }
                    UiCommand::SearchForwardTargets(query) => {
                        let chats = chats_api.clone();
                        let tx = event_tx.clone();
                        let state_for_targets = state.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(std::time::Duration::from_millis(260)).await;
                            let list = if query.trim().is_empty() {
                                state_for_targets.lock().await.chat_list.clone()
                            } else {
                                chats.search(&query).await
                            };
                            let _ = tx
                                .send(CoreEvent::ForwardTargets {
                                    query: query.clone(),
                                    chats: list.clone(),
                                })
                                .await;
                            for summary in &list {
                                if let Some(file_id) = summary.avatar_file_id {
                                    if summary.avatar.is_none() {
                                        let chats = chats.clone();
                                        let tx = tx.clone();
                                        let chat_id = summary.id;
                                        let sem = avatar_semaphore().clone();
                                        let state = state_for_targets.clone();
                                        tokio::spawn(async move {
                                            let _permit = sem.acquire_owned().await.ok();
                                            if let Some(image) = chats.load_avatar(chat_id, file_id).await {
                                                remember_chat_avatar(&state, chat_id, &image).await;
                                                let _ = tx
                                                    .send(CoreEvent::ChatAvatarReady {
                                                        chat_id,
                                                        image,
                                                    })
                                                    .await;
                                            }
                                        });
                                    }
                                }
                            }
                        });
                    }
                    UiCommand::RequestSessions => {
                        match client
                            .call(
                                "getActiveSessions",
                                serde_json::json!({}),
                                std::time::Duration::from_secs(10),
                            )
                            .await
                        {
                            Ok(resp) => {
                                let sessions = sessions_from_response(&resp);
                                let _ = event_tx
                                    .send(CoreEvent::SessionsLoaded(sessions.clone()))
                                    .await;
                                if sessions.is_empty() {
                                    let message = resp
                                        .get("message")
                                        .and_then(serde_json::Value::as_str)
                                        .unwrap_or("No active sessions returned by Telegram.");
                                    let _ = event_tx
                                        .send(CoreEvent::Info(message.to_string()))
                                        .await;
                                }
                            }
                            Err(e) => {
                                let _ = event_tx
                                    .send(CoreEvent::Info(format!(
                                        "Could not load sessions: {e}"
                                    )))
                                    .await;
                            }
                        }
                    }
                    UiCommand::TerminateSession(session_id) => {
                        client
                            .send(
                                "terminateSession",
                                serde_json::json!({ "session_id": session_id }),
                            )
                            .await;
                        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                        if let Ok(resp) = client
                            .call(
                                "getActiveSessions",
                                serde_json::json!({}),
                                std::time::Duration::from_secs(10),
                            )
                            .await
                        {
                            let _ = event_tx
                                .send(CoreEvent::SessionsLoaded(sessions_from_response(&resp)))
                                .await;
                        }
                    }
                    UiCommand::SendText { chat_id, text, reply_to } => {
                        match messages_api.send_text(chat_id, &text, reply_to).await {
                            Ok(Some(mut message)) => {
                                fill_reply_preview(&state, chat_id, &mut message).await;
                                let _ = event_tx
                                    .send(CoreEvent::NewMessage { message, notify: false })
                                    .await;
                            }
                            Ok(None) => {}
                            Err(e) => {
                                let _ = event_tx.send(CoreEvent::Error(e)).await;
                            }
                        }
                    }
                    UiCommand::RequestFullSizeImage { chat_id, message_id, file_id } => {
                        match images.load_full_size(file_id).await {
                            Ok(decoded) => {
                                let _ = event_tx
                                    .send(CoreEvent::FullSizeImageReady {
                                        chat_id,
                                        message_id,
                                        rgba8: decoded.rgba8.clone(),
                                        width: decoded.width,
                                        height: decoded.height,
                                    })
                                    .await;
                            }
                            Err(e) => {
                                log::warn!("full-size image {file_id} failed: {e}");
                                let _ = event_tx
                                    .send(CoreEvent::FullSizeImageFailed { chat_id, message_id })
                                    .await;
                            }
                        }
                    }
                    UiCommand::Shutdown => break,
                }
            }

            let _ = db; // kept alive for the duration of the command loop above
        });

        app
    }

    pub async fn send_command(&self, cmd: UiCommand) {
        let _ = self.to_core.send(cmd).await;
    }

    pub async fn next_event(&self) -> Option<CoreEvent> {
        self.from_core.lock().await.recv().await
    }
}

/// Parse a TDLib `updateFile` payload. Kept separate so the exact wire shape can be tested
/// without a live account.
fn file_progress_event(value: &serde_json::Value) -> Option<CoreEvent> {
    use serde_json::Value;
    let file = value.get("file")?;
    let file_id = file.get("id").and_then(Value::as_i64)?;
    let local = file.get("local").unwrap_or(&Value::Null);
    let downloaded = local.get("downloaded_size").and_then(Value::as_i64).unwrap_or(0);
    let total = file
        .get("size")
        .and_then(Value::as_i64)
        .or_else(|| file.get("expected_size").and_then(Value::as_i64))
        .unwrap_or(0);
    let completed = local
        .get("is_downloading_completed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let active = local
        .get("is_downloading_active")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let path = local
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Some(CoreEvent::FileProgress {
        file_id: file_id as i32,
        downloaded,
        total,
        completed,
        active,
        path,
    })
}

async fn handle_update(
    value: &serde_json::Value,
    event_tx: &mpsc::Sender<CoreEvent>,
    state: &Arc<Mutex<AppState>>,
    chats: &Chats,
    messages: &Messages,
    db: &Arc<std::sync::Mutex<Database>>,
) {
    use serde_json::Value;
    let Some(kind) = value.get("@type").and_then(Value::as_str) else { return };

    match kind {
        "updateFile" => {
            if let Some(event) = file_progress_event(value) {
                let _ = event_tx.send(event).await;
            }
        }
        "updateNewMessage" => {
            if let Some(raw) = value.get("message") {
                let Some(chat_id) = raw.get("chat_id").and_then(Value::as_i64) else { return };
                if let Some(mut msg) = crate::telegram::messages::parse_message(chat_id, raw) {
                    // Never block the live update on a getUser/getChat name lookup: show the
                    // cached name (or the numeric id) immediately, resolve in the background.
                    msg.sender_name = messages.cached_sender_name(raw);
                    if let Some(reply_id) = msg.reply_to_message_id {
                        let reply = {
                            let state = state.lock().await;
                            state.find_message(chat_id, reply_id)
                        };
                        if let Some(reply) = reply {
                            msg.reply_sender = reply.sender_name;
                            msg.reply_preview = if reply.text.is_empty() {
                                "[media]".to_string()
                            } else {
                                reply.text.chars().take(80).collect()
                            };
                        }
                    }
                    let title = chat_title(state, chat_id).await;
                    archive_one(db, &title, &msg);
                    let (notify, visible, auto_download) = {
                        let mut state = state.lock().await;
                        let visible = state.is_chat_visible(msg.chat_id);
                        state.append_new(msg.chat_id, msg.clone());
                        (state.should_notify(&msg), visible, state.auto_download_media())
                    };
                    let _ = event_tx
                        .send(CoreEvent::NewMessage { message: msg.clone(), notify })
                        .await;
                    if visible {
                        // The user is looking at this chat: mark the message read immediately,
                        // exactly like Telegram does while the conversation is open.
                        messages.mark_read(chat_id, &[msg.id]).await;
                    }

                    {
                        let messages = messages.clone();
                        let event_tx = event_tx.clone();
                        let raw = raw.clone();
                        let message_id = msg.id;
                        tokio::spawn(async move {
                            let name = messages.sender_name_for(&raw).await;
                            if !name.is_empty() {
                                let _ = event_tx
                                    .send(CoreEvent::MessageSenderResolved {
                                        chat_id,
                                        message_id,
                                        sender_name: name,
                                    })
                                    .await;
                            }
                        });
                    }

                    if auto_download && msg.thumb_file_id.is_some() {
                        spawn_photo_downloads(
                            messages.clone(),
                            event_tx.clone(),
                            chat_id,
                            std::slice::from_ref(&msg),
                        );
                    }

                    // Update the chat list immediately instead of waiting for the extra
                    // updateChatLastMessage -> getChat round-trip.
                    let preview = raw
                        .get("content")
                        .map(crate::telegram::chats::summarize_content)
                        .unwrap_or_default();
                    let updated = {
                        let mut state = state.lock().await;
                        state.chat_list.iter_mut().find(|c| c.id == chat_id).map(|chat| {
                            chat.last_message_preview = preview;
                            chat.last_message_date = msg.date_unix;
                            chat.last_message_id = msg.id;
                            chat.last_message_outgoing = msg.is_outgoing;
                            if visible {
                                chat.unread_count = 0;
                            } else if !msg.is_outgoing {
                                chat.unread_count = chat.unread_count.saturating_add(1);
                            }
                            chat.clone()
                        })
                    };
                    if let Some(summary) = updated {
                        let _ = event_tx.send(CoreEvent::ChatUpdated(summary)).await;
                    }
                }
            }
        }
        "updateMessageSendSucceeded" | "updateMessageSendFailed" => {
            let failed = kind == "updateMessageSendFailed";
            let old_message_id = value
                .get("old_message_id")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            if let Some(raw) = value.get("message") {
                let Some(chat_id) = raw.get("chat_id").and_then(Value::as_i64) else { return };
                if let Some(mut message) = crate::telegram::messages::parse_message(chat_id, raw) {
                    message.sender_name = String::new();
                    if failed {
                        message.sending_state = "failed".to_string();
                    }
                    fill_reply_preview(&state, chat_id, &mut message).await;
                    let _ = event_tx
                        .send(CoreEvent::MessageSent {
                            chat_id,
                            old_message_id,
                            message,
                            failed,
                        })
                        .await;
                }
            }
        }
        "updateMessageContent" => {
            let chat_id = value.get("chat_id").and_then(Value::as_i64).unwrap_or(0);
            let message_id = value.get("message_id").and_then(Value::as_i64).unwrap_or(0);
            if let Some(content) = value.get("new_content") {
                let text = content
                    .get("text")
                    .and_then(|t| t.get("text"))
                    .and_then(Value::as_str)
                    .or_else(|| {
                        content
                            .get("caption")
                            .and_then(|t| t.get("text"))
                            .and_then(Value::as_str)
                    })
                    .unwrap_or("");
                let _ = event_tx
                    .send(CoreEvent::MessageEdited { chat_id, message_id, text: text.to_string() })
                    .await;
            }
        }
        "updateMessageViews" | "updateMessageInteractionInfo" => {
            let chat_id = value.get("chat_id").and_then(Value::as_i64).unwrap_or(0);
            let message_id = value.get("message_id").and_then(Value::as_i64).unwrap_or(0);
            let views = value
                .get("views")
                .and_then(Value::as_i64)
                .or_else(|| {
                    value
                        .get("interaction_info")
                        .and_then(|i| i.get("view_count"))
                        .and_then(Value::as_i64)
                })
                .unwrap_or(0);
            let _ = event_tx
                .send(CoreEvent::MessageViews { chat_id, message_id, views })
                .await;
        }
        "updateChatReadOutbox" => {
            let chat_id = value.get("chat_id").and_then(Value::as_i64).unwrap_or(0);
            let last = value
                .get("last_read_outbox_message_id")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let updated = {
                let mut state = state.lock().await;
                state.chat_list.iter_mut().find(|c| c.id == chat_id).map(|chat| {
                    chat.last_read_outbox_message_id = last;
                    chat.clone()
                })
            };
            if let Some(summary) = updated {
                let _ = event_tx.send(CoreEvent::ChatUpdated(summary)).await;
            }
        }
        "updateChatReadInbox" => {
            let chat_id = value.get("chat_id").and_then(Value::as_i64).unwrap_or(0);
            let unread = value
                .get("unread_count")
                .and_then(Value::as_i64)
                .unwrap_or(0) as i32;
            let updated = {
                let mut state = state.lock().await;
                state.chat_list.iter_mut().find(|c| c.id == chat_id).map(|chat| {
                    chat.unread_count = unread;
                    chat.clone()
                })
            };
            if let Some(summary) = updated {
                let _ = event_tx.send(CoreEvent::ChatUpdated(summary)).await;
            }
        }
        "updateUserStatus" => {
            let Some(user_id) = value.get("user_id").and_then(Value::as_i64) else { return };
            let text = value
                .get("status")
                .map(crate::telegram::chats::status_text)
                .unwrap_or_default();
            let chat_id = state
                .lock()
                .await
                .chat_list
                .iter()
                .find(|c| c.peer_user_id == Some(user_id))
                .map(|c| c.id);
            if let Some(chat_id) = chat_id {
                let _ = event_tx.send(CoreEvent::ChatStatus { chat_id, text }).await;
            }
        }
        "updateChatAction" => {
            let chat_id = value.get("chat_id").and_then(Value::as_i64).unwrap_or(0);
            let action = value
                .get("action")
                .and_then(|a| a.get("@type"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let text = match action {
                "chatActionTyping" => "typing\u{2026}",
                "chatActionRecordingVideo" => "recording video\u{2026}",
                "chatActionRecordingVoiceNote" => "recording voice\u{2026}",
                "chatActionUploadingPhoto" => "sending photo\u{2026}",
                "chatActionUploadingVideo" => "sending video\u{2026}",
                "chatActionChoosingSticker" => "choosing a sticker\u{2026}",
                _ => "",
            };
            let _ = event_tx.send(CoreEvent::ChatAction { chat_id, text: text.to_string() }).await;
        }
        "updateDeleteMessages" => {
            let chat_id = value.get("chat_id").and_then(Value::as_i64).unwrap_or(0);
            let ids: Vec<i64> = value
                .get("message_ids")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_i64).collect())
                .unwrap_or_default();
            state.lock().await.mark_deleted(chat_id, &ids);
            for message_id in ids {
                // Content is gone from TDLib by now; we flip the row we stored when the message
                // was first seen. If we never saw it, there's nothing to show - unavoidable.
                let media = {
                    let db = db.lock().unwrap();
                    let archive = Archive::new(&db);
                    let _ = archive.mark_deleted(chat_id, message_id);
                    archive.media_info(chat_id, message_id)
                };
                if let Some((Some(file_id), kind)) = media {
                    spawn_archive_media_deleted(
                        messages.clone(),
                        db,
                        chat_id,
                        message_id,
                        file_id,
                        kind,
                    );
                }
                let _ = event_tx.send(CoreEvent::MessageDeleted { chat_id, message_id }).await;
                let _ = event_tx.send(CoreEvent::MessageRemoved { chat_id, message_id }).await;
            }
        }
        "updateChatLastMessage" => {
            // Directly patch the row from the payload. Doing a getChat per update here was
            // enough to fall behind a busy account (and lag every other update behind it).
            let Some(chat_id) = value.get("chat_id").and_then(Value::as_i64) else { return };
            let Some(last) = value.get("last_message") else { return };
            let preview = last
                .get("content")
                .map(crate::telegram::chats::summarize_content)
                .unwrap_or_default();
            let date = last.get("date").and_then(Value::as_i64).unwrap_or(0);
            let outgoing = last
                .get("is_outgoing")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let updated = {
                let mut state = state.lock().await;
                state.chat_list.iter_mut().find(|c| c.id == chat_id).map(|chat| {
                    let last_message_id = last
                        .get("id")
                        .and_then(Value::as_i64)
                        .unwrap_or(chat.last_message_id);
                    chat.last_message_preview = preview;
                    chat.last_message_date = date;
                    chat.last_message_id = last_message_id;
                    chat.last_message_outgoing = outgoing;
                    chat.clone()
                })
            };
            if let Some(summary) = updated {
                let _ = event_tx.send(CoreEvent::ChatUpdated(summary)).await;
            }
        }
        "updateChatPosition" => {
            let Some(chat_id) = value.get("chat_id").and_then(Value::as_i64) else { return };
            let Some(position) = value.get("position") else { return };
            if position
                .get("list")
                .and_then(|l| l.get("@type"))
                .and_then(Value::as_str)
                != Some("chatListMain")
            {
                return;
            }
            let pinned = position.get("is_pinned").and_then(Value::as_bool).unwrap_or(false);
            let updated = {
                let mut state = state.lock().await;
                state.chat_list.iter_mut().find(|c| c.id == chat_id).map(|chat| {
                    chat.is_pinned = pinned;
                    chat.clone()
                })
            };
            if let Some(summary) = updated {
                let _ = event_tx.send(CoreEvent::ChatUpdated(summary)).await;
            }
        }
        "updateChatPermissions" => {
            let Some(chat_id) = value.get("chat_id").and_then(Value::as_i64) else { return };
            let permissions = value.get("permissions");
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
            let updated = {
                let mut state = state.lock().await;
                state.chat_list.iter_mut().find(|c| c.id == chat_id).map(|chat| {
                    chat.can_send = can_send;
                    chat.can_send_media = can_send_media;
                    chat.clone()
                })
            };
            if let Some(summary) = updated {
                let _ = event_tx.send(CoreEvent::ChatUpdated(summary)).await;
            }
        }
        "updateChatNotificationSettings" => {
            let Some(chat_id) = value.get("chat_id").and_then(Value::as_i64) else { return };
            let known = state.lock().await.chat_list.iter().any(|c| c.id == chat_id);
            if known {
                if let Some(summary) = chats.fetch_chat(chat_id).await {
                    let summary = keep_sharp_avatar(&state, summary).await;
                    state.lock().await.update_chat_summary(summary.clone());
                    let _ = event_tx.send(CoreEvent::ChatUpdated(summary)).await;
                }
            }
        }
        "updateChatTitle" | "updateChatPhoto" => {
            if let Some(chat_id) = value.get("chat_id").and_then(Value::as_i64) {
                let known = state.lock().await.chat_list.iter().any(|c| c.id == chat_id);
                if known {
                    if let Some(summary) = chats.fetch_chat(chat_id).await {
                        let summary = keep_sharp_avatar(&state, summary).await;
                        state.lock().await.update_chat_summary(summary.clone());
                        let _ = event_tx.send(CoreEvent::ChatUpdated(summary)).await;
                    }
                }
            }
        }
        _ => {}
    }
}

/// Remove full media files that aren't referenced by an actually-deleted archive row. Older
/// versions downloaded media eagerly for every seen message; those files can be several GB.
fn cleanup_archive_media(db: &Arc<std::sync::Mutex<Database>>, keep_forever: bool) {
    const ARCHIVE_MEDIA_CAP: u64 = 256 * 1024 * 1024;

    let keep: std::collections::HashSet<String> = {
        let db = db.lock().unwrap();
        Archive::new(&db).deleted_media_paths().into_iter().collect()
    };
    let dir = files::archive_media_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else { return };

    let mut kept_files: Vec<(std::time::SystemTime, u64, std::path::PathBuf)> = Vec::new();
    let mut removed = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let path_string = path.to_string_lossy().to_string();
        if !keep.contains(&path_string) {
            if std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let modified = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
        kept_files.push((modified, meta.len(), path));
    }

    let mut total: u64 = kept_files.iter().map(|(_, len, _)| *len).sum();
    if !keep_forever && total > ARCHIVE_MEDIA_CAP {
        kept_files.sort_by_key(|(modified, _, _)| *modified); // oldest first
        for (_, len, path) in kept_files {
            if total <= ARCHIVE_MEDIA_CAP {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                total = total.saturating_sub(len);
                removed += 1;
                if let Ok(db) = db.lock() {
                    let _ = Archive::new(&db)
                        .clear_media_path(&path.to_string_lossy());
                }
            }
        }
    }

    if removed > 0 {
        log::info!("archive: removed {removed} media files (cache cap/cleanup)");
    }
}

fn sessions_from_response(resp: &serde_json::Value) -> Vec<SessionInfo> {
    let Some(arr) = resp.get("sessions").and_then(|s| s.as_array()) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|s| {
            let id = s
                .get("id")
                .and_then(|v| {
                    v.as_i64()
                        .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
                })?;
            let device = s
                .get("device_model")
                .and_then(serde_json::Value::as_str)
                .filter(|v| !v.is_empty())
                .or_else(|| s.get("application_name").and_then(serde_json::Value::as_str))
                .unwrap_or("Unknown device");
            let platform = s
                .get("platform")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let device = if platform.is_empty() {
                device.to_string()
            } else {
                format!("{device} · {platform}")
            };
            let mut location_parts = Vec::new();
            if let Some(location) = s.get("location").and_then(serde_json::Value::as_str) {
                if !location.is_empty() {
                    location_parts.push(location.to_string());
                }
            }
            for key in ["country", "region", "ip_address"] {
                if let Some(value) = s.get(key).and_then(serde_json::Value::as_str) {
                    if !value.is_empty() {
                        location_parts.push(value.to_string());
                    }
                }
            }
            let last_active = s
                .get("last_active_date")
                .and_then(serde_json::Value::as_i64)
                .map(crate::platform::timefmt::chat_time)
                .unwrap_or_default();
            Some(SessionInfo {
                id,
                device,
                location: location_parts.join(" · "),
                last_active: if last_active.is_empty() {
                    "Last active: unknown".to_string()
                } else {
                    format!("Last active: {last_active}")
                },
                is_current: s
                    .get("is_current")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
            })
        })
        .collect()
}

async fn chat_title(state: &Arc<Mutex<AppState>>, chat_id: i64) -> String {
    state
        .lock()
        .await
        .chat_list
        .iter()
        .find(|c| c.id == chat_id)
        .map(|c| c.title.clone())
        .unwrap_or_default()
}

async fn fill_reply_preview(
    state: &Arc<Mutex<AppState>>,
    chat_id: i64,
    message: &mut crate::telegram::Message,
) {
    if message.reply_preview.is_empty() {
        if let Some(reply_id) = message.reply_to_message_id {
            let reply = {
                let state = state.lock().await;
                state.find_message(chat_id, reply_id)
            };
            if let Some(reply) = reply {
                message.reply_sender = reply.sender_name;
                message.reply_preview = if reply.text.is_empty() {
                    "[media]".to_string()
                } else {
                    reply.text.chars().take(80).collect()
                };
            }
        }
    }
}

fn archive_one(db: &std::sync::Mutex<Database>, chat_title: &str, message: &crate::telegram::Message) {
    let db = db.lock().unwrap();
    let archive = Archive::new(&db);
    let _ = archive.record_message(
        message.chat_id,
        chat_title,
        message.id,
        &message.sender_name,
        &message.text,
        message.date_unix,
        message.is_outgoing,
        message.photo.as_ref(),
        message.media_file_id,
        &message.media_kind,
    );
}

/// Merge every message archived as deleted into the chat's first page. The archive rows carry
/// their original dates, and the state layer sorts the combined list, so a deleted message
/// appears exactly where it used to be instead of only inside the currently loaded window.
async fn collect_deleted_messages(
    messages: &Messages,
    db: &std::sync::Mutex<Database>,
    chat_id: i64,
    page_ids: &std::collections::HashSet<i64>,
) -> Vec<crate::telegram::Message> {
    let deleted = {
        let db = db.lock().unwrap();
        Archive::new(&db)
            .deleted_for_chat(chat_id, 5000)
            .unwrap_or_default()
    };
    if deleted.is_empty() {
        return Vec::new();
    }

    let mut to_check = Vec::new();
    for entry in deleted {
        if page_ids.contains(&entry.message_id) {
            // Already present live in this page: clean a stale false deletion row.
            if let Ok(db) = db.lock() {
                let _ = Archive::new(&db).clear_deleted(chat_id, entry.message_id);
            }
            continue;
        }
        to_check.push(entry);
    }
    if to_check.is_empty() {
        return Vec::new();
    }

    // Ask TDLib about the full loaded state, not just the current page. Messages that still
    // exist live must never be resurrected with a DELETED label.
    let mut live = std::collections::HashSet::new();
    let mut missing = std::collections::HashSet::new();
    for chunk in to_check.chunks(16) {
        let mut set = tokio::task::JoinSet::new();
        for entry in chunk {
            let messages = messages.clone();
            let message_id = entry.message_id;
            set.spawn(async move {
                (message_id, messages.live_message_date(chat_id, message_id).await)
            });
        }
        while let Some(result) = set.join_next().await {
            let Ok((message_id, state)) = result else { continue };
            match state {
                Ok(Some(_date)) => {
                    live.insert(message_id);
                }
                Ok(None) => {
                    missing.insert(message_id);
                }
                Err(error) => {
                    // Don't show a possibly-live message as deleted on a transient lookup
                    // failure. It will be retried next time the chat is opened.
                    log::warn!(
                        "archive liveness check failed for chat {chat_id} message {message_id}: {error}"
                    );
                }
            }
        }
    }

    let mut restored = Vec::new();
    for entry in to_check {
        if live.contains(&entry.message_id) {
            if let Ok(db) = db.lock() {
                let _ = Archive::new(&db).clear_deleted(chat_id, entry.message_id);
            }
            continue;
        }
        if !missing.contains(&entry.message_id) {
            continue;
        }
        restored.push(crate::telegram::Message {
            id: entry.message_id,
            chat_id,
            sender_name: entry.sender_name,
            text: entry.text,
            date_unix: entry.date,
            is_outgoing: entry.is_outgoing,
            photo: entry.image,
            photo_file_id: None,
            thumb_file_id: None,
            sending_state: String::new(),
            views: 0,
            reply_to_message_id: None,
            reply_sender: String::new(),
            reply_preview: String::new(),
            media_file_id: None,
            media_kind: entry.media_kind,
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
            is_deleted: true,
            sender_user_id: None,
            sender_chat_id: None,
        });
    }
    restored.sort_by_key(|message| (message.date_unix, message.id));
    restored.dedup_by_key(|message| message.id);
    restored
}

fn spawn_archived_merge(
    messages: Messages,
    db: Arc<std::sync::Mutex<Database>>,
    event_tx: mpsc::Sender<CoreEvent>,
    chat_id: i64,
    page_ids: std::collections::HashSet<i64>,
) {
    tokio::spawn(async move {
        let archived = collect_deleted_messages(&messages, &db, chat_id, &page_ids).await;
        if !archived.is_empty() {
            let _ = event_tx
                .send(CoreEvent::ArchivedMessages { chat_id, messages: archived })
                .await;
        }
    });
}

/// Apply the persisted media-cache cap without restarting. Unlimited mode skips this.
fn apply_cache_limit(cap_mb: i32) {
    let cap = (cap_mb.clamp(64, 4096) as u64) * 1024 * 1024;
    files::prune_cache_dir(&files::avatar_cache_dir(), cap);
    files::prune_cache_dir(&files::thumb_cache_dir(), cap);
    let td = files::tdlib_files_dir();
    for bucket in ["videos", "photos", "documents", "animations", "music", "voice"] {
        files::prune_cache_dir(&td.join(bucket), cap);
    }
}

fn archive_page(
    db: &std::sync::Mutex<Database>,
    chat_title: &str,
    _chat_id: i64,
    page: &[crate::telegram::Message],
) {
    let db = db.lock().unwrap();
    let archive = Archive::new(&db);
    for message in page {
        // Restored archive rows carry is_deleted=true and are not live TDLib messages:
        // recording them must not clear their deleted_at flag.
        if message.is_deleted || message.is_service {
            continue;
        }
        let _ = archive.record_message(
            message.chat_id,
            chat_title,
            message.id,
            &message.sender_name,
            &message.text,
            message.date_unix,
            message.is_outgoing,
            message.photo.as_ref(),
            message.media_file_id,
            &message.media_kind,
        );
    }
}

fn spawn_sender_resolution(
    messages: Messages,
    event_tx: mpsc::Sender<CoreEvent>,
    chat_id: i64,
    page: &[crate::telegram::Message],
) {
    use std::collections::HashMap;

    // Resolve each distinct sender once, then send all names to the UI in one event.
    // Previously this spawned one task and one CoreEvent per message, and every event
    // re-laid out the whole conversation on the UI thread.
    let mut groups: HashMap<(Option<i64>, Option<i64>), (crate::telegram::Message, Vec<i64>)> =
        HashMap::new();
    for message in page {
        if message.is_outgoing {
            continue;
        }
        if message.sender_user_id.is_none() && message.sender_chat_id.is_none() {
            continue;
        }
        let key = (message.sender_user_id, message.sender_chat_id);
        groups
            .entry(key)
            .or_insert_with(|| (message.clone(), Vec::new()))
            .1
            .push(message.id);
    }
    if groups.is_empty() {
        return;
    }

    tokio::spawn(async move {
        const MAX_CONCURRENT: usize = 6;
        let mut pending = groups.into_values();
        let mut set = tokio::task::JoinSet::new();
        for (message, ids) in pending.by_ref().take(MAX_CONCURRENT) {
            let messages = messages.clone();
            set.spawn(async move {
                let name = messages.resolved_sender_name(&message).await;
                (ids, name)
            });
        }

        let mut resolved = Vec::new();
        while let Some(result) = set.join_next().await {
            if let Ok((ids, name)) = result {
                if !name.is_empty() {
                    for id in ids {
                        resolved.push((id, name.clone()));
                    }
                }
            }
            if let Some((message, ids)) = pending.next() {
                let messages = messages.clone();
                set.spawn(async move {
                    let name = messages.resolved_sender_name(&message).await;
                    (ids, name)
                });
            }
        }

        if !resolved.is_empty() {
            let _ = event_tx
                .send(CoreEvent::MessageSendersResolved {
                    chat_id,
                    names: resolved,
                })
                .await;
        }
    });
}

fn media_extension(kind: &str) -> &'static str {
    match kind {
        "photo" => "jpg",
        "video" => "mp4",
        "animation" => "gif",
        "audio" => "mp3",
        "voice" => "ogg",
        _ => "bin",
    }
}

/// Keep the core's chat summaries in sync with the sharp avatar shown in the UI. Without this,
/// the next `updateNewMessage`/`ChatUpdated` would carry the old minithumbnail and silently
/// downgrade the visible avatar again.
async fn remember_chat_avatar(
    state: &Arc<Mutex<crate::core::state::AppState>>,
    chat_id: i64,
    image: &crate::cache::images::DecodedImage,
) {
    let mut state = state.lock().await;
    if let Some(chat) = state.chat_list.iter_mut().find(|c| c.id == chat_id) {
        chat.avatar = Some(image.clone());
    }
}

/// If a fresh `getChat` only knows the 20px minithumbnail (because TDLib dropped the cached
/// file metadata), keep the sharp avatar we already have instead of downgrading the row.
async fn keep_sharp_avatar(
    state: &Arc<Mutex<crate::core::state::AppState>>,
    mut summary: crate::telegram::ChatSummary,
) -> crate::telegram::ChatSummary {
    let tiny = summary
        .avatar
        .as_ref()
        .map(|image| image.width <= 32 || image.height <= 32)
        .unwrap_or(true);
    if tiny {
        let state = state.lock().await;
        if let Some(chat) = state.chat_list.iter().find(|c| c.id == summary.id) {
            if let Some(avatar) = &chat.avatar {
                if avatar.width > 32 && avatar.height > 32 {
                    summary.avatar = Some(avatar.clone());
                }
            }
        }
    }
    summary
}

fn avatar_semaphore() -> &'static Arc<tokio::sync::Semaphore> {
    static SEM: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    SEM.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(8)))
}

fn photo_semaphore() -> &'static Arc<tokio::sync::Semaphore> {
    static SEM: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    SEM.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(5)))
}

/// Deliberately small: full-size photos are prefetched in the background, but they must never
/// starve the visible thumbnails that make the chat feel instant.
fn full_photo_semaphore() -> &'static Arc<tokio::sync::Semaphore> {
    static SEM: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    SEM.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(2)))
}

fn archive_media_semaphore() -> &'static Arc<tokio::sync::Semaphore> {
    static SEM: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    SEM.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(2)))
}

/// Only called when a message is actually deleted: try to fetch the full file *then*, instead of
/// eagerly copying media for every message the user merely read.
fn spawn_archive_media_deleted(
    messages: Messages,
    db: &Arc<std::sync::Mutex<Database>>,
    chat_id: i64,
    message_id: i64,
    file_id: i32,
    kind: String,
) {
    if kind.is_empty() {
        return;
    }
    let dest = files::archive_media_dir().join(format!(
        "{}_{}.{}",
        chat_id,
        message_id,
        media_extension(&kind)
    ));
    let messages = messages.clone();
    let db = db.clone();
    let sem = archive_media_semaphore().clone();
    tokio::spawn(async move {
        let _permit = sem.acquire().await.ok();
        if dest.exists() {
            if let Ok(db) = db.lock() {
                let _ = Archive::new(&db).set_media_path(
                    chat_id,
                    message_id,
                    &dest.to_string_lossy(),
                    &kind,
                );
            }
            return;
        }
        if messages.download_media_to(file_id, &dest).await {
            if let Ok(db) = db.lock() {
                let _ = Archive::new(&db).set_media_path(
                    chat_id,
                    message_id,
                    &dest.to_string_lossy(),
                    &kind,
                );
            }
            // The archive has its own copy; don't keep a second one in TDLib's cache.
            messages.delete_local_file(file_id).await;
        }
    });
}

/// Download the ~320-480px thumbnail for each photo/video in a page in the background and emit
/// `MessagePhotoReady` per message. The embedded minithumbnail is shown immediately in the UI;
/// this replaces it with something that actually looks like a photo.
///
/// Newest messages are queued first because that is what the user is looking at when a chat
/// opens. A small semaphore keeps a 100-photo channel page from opening 100 simultaneous TDLib
/// downloads and starving avatars/text.
/// Start visible auto-cache downloads for every eligible media file in a freshly loaded page.
/// This is independent of the thumbnail path: videos/voice/audio/video notes/documents often
/// have no usable in-bubble thumbnail, and previously those were silently skipped.
fn spawn_auto_cache(
    messages: Messages,
    event_tx: mpsc::Sender<CoreEvent>,
    page: &[crate::telegram::Message],
) {
    use std::sync::Mutex;
    static STARTED: Mutex<Option<std::collections::HashSet<i32>>> = Mutex::new(None);
    let mut started = STARTED.lock().unwrap();
    let started = started.get_or_insert_with(std::collections::HashSet::new);
    if started.len() > 1000 {
        started.clear();
    }

    let mut budget_files = 40usize;
    let mut budget_bytes = 400i64 * 1024 * 1024;
    for message in page.iter().rev() {
        if budget_files == 0 || budget_bytes <= 0 {
            break;
        }
        if message.download_completed || !message.local_path.is_empty() {
            continue;
        }
        let file_id = message.media_file_id.or(message.photo_file_id);
        let Some(file_id) = file_id else { continue };
        if message.media_size > 100 * 1024 * 1024 || !started.insert(file_id) {
            continue;
        }
        // Photos, videos, animations, voice/audio, video notes and small documents.
        let eligible = matches!(
            message.media_kind.as_str(),
            "photo" | "video" | "animation" | "voice" | "audio" | "video_note" | "document"
        ) || message.is_document;
        if !eligible {
            continue;
        }
        budget_files -= 1;
        budget_bytes -= message.media_size.max(0);
        let total = message.media_size;
        let messages = messages.clone();
        let event_tx = event_tx.clone();
        tokio::spawn(async move {
            if let Some((completed, path, got, size)) = messages.file_state(file_id).await {
                if completed {
                    let _ = event_tx
                        .send(CoreEvent::FileProgress {
                            file_id,
                            downloaded: size.max(got),
                            total: size.max(total),
                            completed: true,
                            active: false,
                            path,
                        })
                        .await;
                    return;
                }
            }
            // Auto-cache stays silent. Only a completion is reported, so existing rows never
            // flash "Queued" or 0% and a manual download cannot be reset by this task.
            messages.start_download(file_id, 4).await;
        });
    }
}

fn spawn_photo_downloads(
    messages: Messages,
    event_tx: mpsc::Sender<CoreEvent>,
    chat_id: i64,
    page: &[crate::telegram::Message],
) {
    spawn_auto_cache(messages.clone(), event_tx.clone(), page);
    for message in page.iter().rev().take(12) {
        // Voice notes/audio/video notes often have no in-bubble thumbnail. They still need
        // to visibly auto-cache after the chat page loads.
        if message.thumb_file_id.is_none() {
            // Media without a bubble thumbnail is already covered by spawn_auto_cache.
            continue;
        }
        let Some(file_id) = message.thumb_file_id else { continue };
        let message_id = message.id;
        let messages = messages.clone();
        let event_tx = event_tx.clone();
        let sem = photo_semaphore().clone();
        tokio::spawn(async move {
            let _permit = sem.acquire_owned().await.ok();
            match messages.load_photo_thumb(chat_id, message_id, file_id).await {
                Some(image) => {
                    // Remember the sharp ~320px preview in the deletion archive, so a message
                    // deleted later does not fall back to the 20px minithumbnail.
                    if let Some(db) = ARCHIVE_DB.get() {
                        if let Ok(db) = db.lock() {
                            let _ = Archive::new(&db).update_media(chat_id, message_id, &image);
                        }
                    }
                    let _ = event_tx
                        .send(CoreEvent::MessagePhotoReady { chat_id, message_id, image })
                        .await;
                    // Full photo/media caching is handled once by spawn_auto_cache above.
                }
                None => {
                    // Stop the little corner spinner and keep the minithumbnail instead of
                    // leaving the row looking like it is loading forever.
                    let _ = event_tx
                        .send(CoreEvent::MessagePhotoFailed { chat_id, message_id })
                        .await;
                }
            }
        });
    }
}

// Archive helper exposed for the UI layer (which has recently-seen message content on hand) -
// see the updateDeleteMessages note above for why this isn't called from handle_update itself.
pub fn archive_deleted_message(
    db: &Database,
    chat_id: i64,
    message_id: i64,
    sender_name: &str,
    text: &str,
    original_date: i64,
) -> Result<(), String> {
    Archive::new(db)
        .record(chat_id, message_id, sender_name, text, original_date)
        .map_err(|e| e.to_string())
}

#[allow(dead_code)]
pub fn settings_handle(db: &Database) -> Settings<'_> {
    Settings::new(db)
}











#[cfg(test)]
mod file_progress_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn completed_update_file_maps_to_cached_event() {
        let update = json!({
            "@type": "updateFile",
            "file": {
                "id": 44,
                "size": 2_400_000,
                "expected_size": 2_400_000,
                "local": {
                    "downloaded_size": 2_400_000,
                    "is_downloading_completed": true,
                    "is_downloading_active": false,
                    "path": "/tmp/fake-report.pdf"
                }
            }
        });
        match file_progress_event(&update).expect("event") {
            CoreEvent::FileProgress { file_id, downloaded, total, completed, active, path } => {
                assert_eq!(file_id, 44);
                assert_eq!(downloaded, 2_400_000);
                assert_eq!(total, 2_400_000);
                assert!(completed);
                assert!(!active);
                assert_eq!(path, "/tmp/fake-report.pdf");
            }
            _ => panic!("wrong event"),
        }
    }

    #[test]
    fn partial_update_file_maps_progress() {
        let update = json!({
            "@type": "updateFile",
            "file": {
                "id": 45,
                "expected_size": 1000,
                "local": {
                    "downloaded_size": 500,
                    "is_downloading_completed": false,
                    "is_downloading_active": true
                }
            }
        });
        match file_progress_event(&update).expect("event") {
            CoreEvent::FileProgress { downloaded, total, completed, active, .. } => {
                assert_eq!(downloaded, 500);
                assert_eq!(total, 1000);
                assert!(!completed);
                assert!(active);
            }
            _ => panic!("wrong event"),
        }
    }
}
