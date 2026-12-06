// Window-mode on Windows release builds: no console window behind the GUI. Debug builds keep
// the console so `log`/`env_logger` output and panics are visible while developing.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod cache;
mod core;
mod emoji;
mod emoji_assets;
mod platform;
mod storage;
mod telegram;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::sync::{Arc, Mutex, OnceLock};

use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::cache::images::DecodedImage;
use crate::cache::lru::ByteBoundedLru;
use crate::core::{App, CoreEvent, UiCommand};
use crate::telegram::{AuthStep, MediaKind};

slint::include_modules!();

/// Decoded sharp previews kept in memory, by message. The byte budget is what matters:
/// a screenful of old photos costs far more than a screenful of stickers, and a fixed
/// entry count either wastes memory or drops the wrong pictures. Least recently used
/// entries go first; a chat switch drops the whole cache (see `clear_message_photos`).
const MESSAGE_PHOTO_BYTES: usize = 16 * 1024 * 1024;

#[derive(Default)]
struct MessagePhotos {
    images: HashMap<(i64, i64), DecodedImage>,
    order: VecDeque<(i64, i64)>,
    bytes: usize,
}

impl MessagePhotos {
    fn get(&mut self, key: (i64, i64)) -> Option<DecodedImage> {
        let image = self.images.get(&key)?.clone();
        self.order.retain(|known| *known != key);
        self.order.push_back(key);
        Some(image)
    }

    fn insert(&mut self, key: (i64, i64), image: DecodedImage) {
        if let Some(old) = self.images.insert(key, image.clone()) {
            self.bytes = self.bytes.saturating_sub(old.rgba8.len());
        }
        self.bytes += image.rgba8.len();
        self.order.retain(|known| *known != key);
        self.order.push_back(key);
        while self.bytes > MESSAGE_PHOTO_BYTES && self.order.len() > 1 {
            let Some(old) = self.order.pop_front() else { break };
            if let Some(image) = self.images.remove(&old) {
                self.bytes = self.bytes.saturating_sub(image.rgba8.len());
            }
        }
    }
}

thread_local! {
    /// Sharp previews already delivered to the UI. TDLib's fresh `getMessage` and page
    /// rebuilds only carry the 20px minithumbnail, so this cache keeps the painted image
    /// stable across reactions, edits, jumps and prefetch rewrites.
    static MESSAGE_PHOTOS: RefCell<MessagePhotos> = RefCell::new(MessagePhotos::default());
    /// Real TDLib custom-emoji artwork, keyed by custom_emoji_id, byte-bounded so premium
    /// emoji cannot grow without limit.
    static CUSTOM_EMOJIS: RefCell<ByteBoundedLru<i64, DecodedImage>> =
        RefCell::new(ByteBoundedLru::new(8 * 1024 * 1024));
    static MEDIA_LOADS: RefCell<HashSet<(i64, i64)>> = RefCell::new(HashSet::new());
    static THUMB_REQUESTS: RefCell<HashSet<(i64, i64)>> = RefCell::new(HashSet::new());
    /// Per-chat last visible anchor:
    /// (viewport content-y epoch, row index, message_id, viewport offset, follow_bottom).
    /// Within one viewport position the topmost visible row is the one with the smallest
    /// offset; a changed content-y starts a new selection instead of comparing against a row
    /// from the previous scroll position.
    static SCROLL_ANCHORS: RefCell<HashMap<i64, (f32, i32, i64, f32, bool)>> =
        RefCell::new(HashMap::new());
    /// Snapshot taken only after the scroll/layout has been quiet for a moment. Closing a chat
    /// mid-page-load must not save a half-updated row geometry as the reopen position.
    static STABLE_ANCHORS: RefCell<HashMap<i64, (i64, f32, bool)>> =
        RefCell::new(HashMap::new());
    static RESTORE_ANCHOR: RefCell<Option<(i64, i64, f32)>> = RefCell::new(None);
}

fn cached_message_photo(chat_id: i64, message_id: i64) -> Option<DecodedImage> {
    MESSAGE_PHOTOS.with(|cache| cache.borrow_mut().get((chat_id, message_id)))
}

fn remember_message_photo(chat_id: i64, message_id: i64, image: &DecodedImage) {
    MESSAGE_PHOTOS.with(|cache| {
        cache.borrow_mut().insert((chat_id, message_id), image.clone());
    });
}

fn cached_custom_emoji(custom_emoji_id: i64) -> Option<DecodedImage> {
    CUSTOM_EMOJIS.with(|cache| cache.borrow_mut().get(&custom_emoji_id).cloned())
}

fn remember_custom_emoji(custom_emoji_id: i64, image: &DecodedImage) {
    CUSTOM_EMOJIS.with(|cache| {
        cache
            .borrow_mut()
            .put(custom_emoji_id, image.clone(), image.rgba8.len());
    });
}

fn is_media_loading(chat_id: i64, message_id: i64) -> bool {
    MEDIA_LOADS.with(|set| set.borrow().contains(&(chat_id, message_id)))
}

fn set_media_loading_memory(chat_id: i64, message_id: i64, loading: bool) {
    MEDIA_LOADS.with(|set| {
        if loading {
            set.borrow_mut().insert((chat_id, message_id));
        } else {
            set.borrow_mut().remove(&(chat_id, message_id));
        }
    });
}

fn clear_message_photos() {
    MESSAGE_PHOTOS.with(|cache| *cache.borrow_mut() = MessagePhotos::default());
    MEDIA_LOADS.with(|set| set.borrow_mut().clear());
    THUMB_REQUESTS.with(|set| set.borrow_mut().clear());
}

fn waveform_model(values: Vec<i32>) -> ModelRc<i32> {
    ModelRc::from(std::rc::Rc::new(VecModel::from(values)))
}

/// TDLib custom emoji ids are 64-bit; Slint's `int` is 32-bit, so the model carries strings.
fn string_model(values: Vec<String>) -> ModelRc<slint::SharedString> {
    let values: Vec<slint::SharedString> = values.into_iter().map(Into::into).collect();
    ModelRc::from(std::rc::Rc::new(VecModel::from(values)))
}

/// UI-agnostic chat row data. Kept separate from Slint's `ChatItem` so the state can live in a
/// `Send`/`Sync` container (the event pump crosses from the Tokio thread to the UI thread).
#[derive(Clone)]
struct ChatRow {
    chat_id: i64,
    title: String,
    preview: String,
    unread_count: i32,
    initial: String,
    time_label: String,
    last_message_date: i64,
    last_message_id: i64,
    last_message_outgoing: bool,
    is_muted: bool,
    is_pinned: bool,
    last_read_outbox: i64,
    can_send: bool,
    can_send_media: bool,
    is_channel: bool,
    avatar: Option<DecodedImage>,
    avatar_file_id: Option<i32>,
}

#[derive(Default)]
struct ChatListState {
    all: Vec<ChatRow>,
    filter: String,
    hide_muted: bool,
    search_results: Option<Vec<ChatRow>>,
}

type SharedChats = Arc<Mutex<ChatListState>>;

/// Older versions cached images by TDLib file id. Those ids can be reused for another chat
/// or message after TDLib rebuilds its local file database, so such files are worse than no
/// cache at all. New files are owner-keyed (`chat_<id>.png`, `<chat>_<message>.png`).
fn clear_legacy_image_caches() {
    for dir in [
        platform::files::avatar_cache_dir(),
        platform::files::thumb_cache_dir(),
    ] {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_new_avatar = dir.ends_with("avatars") && name.starts_with("chat_");
            let is_new_thumb = dir.ends_with("thumbs") && name.contains('_');
            if !is_new_avatar && !is_new_thumb {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        use std::io::Write;

        let dir = platform::files::log_dir();
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("crash.log");
        if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let _ = writeln!(file, "=== panic (unix {ts}) ===\n{info}\n");
        }
    }));
}

/// The system usually provides Noto Color Emoji as COLRv1, but the renderer's color path
/// handles COLRv0/bitmap glyphs. Bundling Twemoji Mozilla (COLRv0) gives the same colorful
/// emoji on Linux and Windows instead of falling back to monochrome outlines.
fn register_bundled_emoji_font() {
    use slint::fontique_012::fontique;
    const TWEMOJI: &[u8] = include_bytes!("../assets/MortalSansEmoji.ttf");
    let mut collection = slint::fontique_012::shared_collection();
    let blob = fontique::Blob::new(std::sync::Arc::new(TWEMOJI.to_vec()));
    let fonts = collection.register_fonts(blob, None);
    if fonts.is_empty() {
        log::warn!("bundled Twemoji font could not be registered");
        return;
    }
    collection.set_generic_families(
        fontique::GenericFamily::Emoji,
        fonts.iter().map(|(family, _)| *family),
    );
    log::info!("bundled Mortal Sans Emoji (Apple Color Emoji + Noto Sans) registered");
}

/// Test-only deterministic close/reopen cycle for the per-chat anchor. Run with
/// `TG_TEST_ANCHOR_CHAT=<chat_id>`; the driver opens that chat, waits for its first page,
/// closes it, and reopens it after a short pause. The external screenshot/scroll harness can
/// move the viewport while it is open.
fn install_anchor_test_driver(window: &AppWindow) {
    let Ok(chat_id) = std::env::var("TG_TEST_ANCHOR_CHAT") else { return };
    let trigger = std::env::var("TG_TEST_ANCHOR_TRIGGER").ok();
    let weak = window.as_weak();
    let mut stage = 0u8;
    let mut opened_at: Option<std::time::Instant> = None;
    let mut closed_at: Option<std::time::Instant> = None;
    let mut reopened_at: Option<std::time::Instant> = None;
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        std::time::Duration::from_millis(50),
        move || {
            let Some(window) = weak.upgrade() else { return };
            let now = std::time::Instant::now();
            match stage {
                0 => {
                    if window.get_chats().row_count() > 0 && window.get_open_chat_id().is_empty() {
                        log::warn!("anchor_test_open chat={chat_id}");
                        window.invoke_open_chat(chat_id.as_str().into());
                        stage = 1;
                    }
                }
                1 => {
                    if window.get_open_chat_id().as_str() == chat_id
                        && window.get_open_chat_messages().row_count() > 0
                    {
                        log::warn!("anchor_test_ready chat={chat_id}");
                        if let Ok(days) = std::env::var("TG_TEST_DATE_PRESET") {
                            if let Ok(days) = days.parse::<i32>() {
                                log::warn!("anchor_test_date_preset days={days}");
                                window.invoke_date_preset(days);
                            }
                        }
                        opened_at = Some(now);
                        stage = 2;
                    }
                }
                2 => {
                    let triggered = trigger
                        .as_ref()
                        .map(|path| std::path::Path::new(path).exists())
                        .unwrap_or(false);
                    let timed_out = opened_at.is_some_and(|t| {
                        now.duration_since(t) > std::time::Duration::from_secs(60)
                    });
                    if triggered || timed_out {
                        log::warn!("anchor_test_close chat={chat_id}");
                        window.invoke_close_chat();
                        closed_at = Some(now);
                        stage = 3;
                    }
                }
                3 => {
                    if closed_at.is_some_and(|t| now.duration_since(t) > std::time::Duration::from_secs(2)) {
                        log::warn!("anchor_test_reopen chat={chat_id}");
                        window.invoke_open_chat(chat_id.as_str().into());
                        reopened_at = Some(now);
                        stage = 4;
                    }
                }
                4 => {
                    if reopened_at.is_some_and(|t| now.duration_since(t) > std::time::Duration::from_secs(4)) {
                        log::warn!("anchor_test_done chat={chat_id}");
                        stage = 5;
                    }
                }
                _ => {}
            }
        },
    );
    std::mem::forget(timer);
}

struct LogTee {
    file: std::fs::File,
    stderr: std::io::Stderr,
}

impl Write for LogTee {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let _ = self.stderr.write_all(buf);
        self.file.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let _ = self.stderr.flush();
        self.file.flush()
    }
}

fn init_logging() {
    let dir = platform::files::log_dir();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("mortal.log");
    if std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > 8 * 1024 * 1024 {
        let old = dir.join("mortal.log.old");
        let _ = std::fs::remove_file(&old);
        let _ = std::fs::rename(&path, old);
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path);
    let stderr = std::io::stderr();
    match file {
        Ok(file) => {
            env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
                .target(env_logger::Target::Pipe(Box::new(LogTee { file, stderr })))
                .format_timestamp_secs()
                .init();
            log::info!("log file: {}", path.display());
        }
        Err(error) => {
            env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
                .format_timestamp_secs()
                .init();
            log::warn!("cannot open {}: {error}", path.display());
        }
    }
}

fn main() {
    install_panic_hook();
    register_bundled_emoji_font();

    let runtime: &'static tokio::runtime::Runtime = Box::leak(Box::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .expect("failed to build the Tokio runtime"),
    ));

    let _ = RUNTIME.set(runtime.handle().clone());

    // Must happen before the core opens TDLib or the SQLite archive.
    platform::files::migrate_legacy_data_dir();
    // A second process would fight over the same TDLib database and look like an endless
    // "Connecting…"; reject it and bring the existing window forward.
    if !platform::single_instance::acquire() {
        platform::single_instance::focus_existing();
        return;
    }
    init_logging();
    log::info!(
        "Mortal {} starting, data {}",
        env!("CARGO_PKG_VERSION"),
        platform::files::app_data_dir().display()
    );

    let app_core = core::App::spawn(runtime);

    // Stable WM_CLASS / Wayland app-id used by mortal.desktop's StartupWMClass.
    let _ = slint::set_xdg_app_id("mortal");
    let window = AppWindow::new().expect("failed to construct the Slint window");
    install_window_icon(&window);
    window.set_app_version(env!("CARGO_PKG_VERSION").into());
    window.set_data_folder(platform::files::app_data_dir().to_string_lossy().into_owned().into());

    #[cfg(target_os = "windows")]
    {
        platform::tray::install(0);
    }

    if let Ok(path) = std::env::var("TG_TEST_PLAYER") {
        let kind = std::env::var("TG_TEST_PLAYER_KIND").unwrap_or_else(|_| "video".to_string());
        crate::platform::player::open(&window, &path, "Test video", &kind);
        install_player_test_driver(&window);
    }

    clear_legacy_image_caches();
    platform::files::prune_cache_dir(&platform::files::avatar_cache_dir(), 32 * 1024 * 1024);
    platform::files::prune_cache_dir(&platform::files::thumb_cache_dir(), 64 * 1024 * 1024);

    // TDLib's file cache is separate from our DB. Cap the big buckets so downloaded videos
    // don't quietly take several GB; opening an evicted file makes TDLib fetch it again.
    let td_files = platform::files::tdlib_files_dir();
    platform::files::prune_cache_dir(&td_files.join("videos"), 800 * 1024 * 1024);
    platform::files::prune_cache_dir(&td_files.join("photos"), 512 * 1024 * 1024);
    platform::files::prune_cache_dir(&td_files.join("documents"), 256 * 1024 * 1024);
    platform::files::prune_cache_dir(&td_files.join("animations"), 128 * 1024 * 1024);
    platform::files::prune_cache_dir(&td_files.join("music"), 128 * 1024 * 1024);
    platform::files::prune_cache_dir(&td_files.join("voice"), 64 * 1024 * 1024);

    let chats_state: SharedChats = Arc::new(Mutex::new(ChatListState::default()));

    if std::env::var("TG_OPEN_SETTINGS").is_ok() {
        window.set_showing_settings(true);
    }

    wire_callbacks(&window, app_core.clone(), chats_state.clone());
    if std::env::var_os("TG_TEST_ANCHOR_CHAT").is_some() {
        install_anchor_test_driver(&window);
    }
    if std::env::var_os("TG_TEST_WRAPPERS").is_some() {
        install_wrapper_preview(&window);
    }
    if let Ok(path) = std::env::var("TG_TEST_INLINE") {
        let kind = std::env::var("TG_TEST_INLINE_KIND").unwrap_or_else(|_| "audio".to_string());
        install_inline_preview(&window, &path, &kind);
    }
    if std::env::var("TG_OPEN_ARCHIVE").is_ok() {
        window.invoke_open_archive();
    }
    spawn_event_pump(&window, app_core, runtime, chats_state);

    window.run().expect("Slint event loop exited with an error");

    #[cfg(target_os = "windows")]
    platform::tray::remove();
}

/// Test-only automation for the in-window player (used by the headless/X11 smoke tests where
/// synthetic pointer input is unavailable under a Wayland session).
///
/// `TG_TEST_PLAYER_ACTIONS` is a comma-separated list of `millis:action[:value]`, where action
/// is `seek` (exact commit, seconds), `seek_preview` (fast keyframe preview, seconds), `toggle`,
/// `volume` (0-100) or `close`. The actions invoke the same Slint callbacks the player controls
/// use, after the media opened via `TG_TEST_PLAYER`.
fn install_player_test_driver(window: &AppWindow) {
    let Ok(script) = std::env::var("TG_TEST_PLAYER_ACTIONS") else { return };
    let mut actions: Vec<(u64, String, f32)> = Vec::new();
    for item in script.split(',') {
        let mut parts = item.trim().split(':');
        let Some(at) = parts.next().and_then(|v| v.parse::<u64>().ok()) else { continue };
        let Some(action) = parts.next() else { continue };
        let value = parts.next().and_then(|v| v.parse::<f32>().ok()).unwrap_or(0.0);
        actions.push((at, action.to_string(), value));
    }
    if actions.is_empty() {
        return;
    }
    let start = std::time::Instant::now();
    let weak = window.as_weak();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, std::time::Duration::from_millis(25), move || {
        let Some(window) = weak.upgrade() else { return };
        let elapsed = start.elapsed().as_millis() as u64;
        loop {
            let Some((at, _, _)) = actions.first() else { break };
            if *at > elapsed {
                break;
            }
            let (_, action, value) = actions.remove(0);
            match action.as_str() {
                "seek" => window.invoke_player_seek_commit(value),
                "seek_preview" => window.invoke_player_seek(value),
                "toggle" => window.invoke_player_toggle(),
                "volume" => window.invoke_player_volume_changed(value as i32),
                "close" => window.invoke_player_close(),
                other => log::warn!("unknown player test action: {other}"),
            }
        }
    });
    // The timer must stay alive for the lifetime of the test; leaking one timer is harmless
    // because this hook only runs when the explicit environment variable is present.
    std::mem::forget(timer);
}

/// Test-only conversation used to eyeball service/voice/video-note/document wrappers without
/// depending on which media happens to be in the account's history.
fn install_wrapper_preview(window: &AppWindow) {
    fn base(id: i64) -> MessageItem {
        MessageItem {
            message_id: id.to_string().into(),
            sender_name: "Alice".into(),
            text: slint::SharedString::default(),
            text_columns: 20,
            custom_emoji_ids: string_model(Vec::new()),
            custom_emoji_only: false,
            is_big_emoji: false,
            big_emoji_size: 0,
            big_emoji_width: 0,
            big_emoji_count: 0,
            big_emoji_0: slint::Image::default(),
            big_emoji_1: slint::Image::default(),
            big_emoji_2: slint::Image::default(),
            is_outgoing: id % 2 == 0,
            time_label: "12:00".into(),
            date_unix: 0,
            show_sender: true,
            grouped: false,
            is_read: true,
            sending: slint::SharedString::default(),
            views_label: slint::SharedString::default(),
            reply_sender: slint::SharedString::default(),
            reply_preview: slint::SharedString::default(),
            reply_to_message_id: slint::SharedString::default(),
            has_photo: false,
            photo: slint::Image::default(),
            photo_aspect: 0.0,
            photo_file_id: 0,
            media_file_id: 0,
            media_kind: slint::SharedString::default(),
            file_name: slint::SharedString::default(),
            media_size_label: slint::SharedString::default(),
            media_progress: 0.0,
            media_progress_label: slint::SharedString::default(),
            media_cached: false,
            local_path: slint::SharedString::default(),
            is_service: false,
            service_text: slint::SharedString::default(),
            is_voice: false,
            is_video_note: false,
            is_audio: false,
            is_document: false,
            media_duration_label: slint::SharedString::default(),
            waveform: waveform_model(Vec::new()),
            inline_active: false,
            inline_playing: false,
            inline_progress: 0.0,
            inline_time_label: slint::SharedString::default(),
            inline_frame: slint::Image::default(),
            inline_has_frame: false,
            media_loading: false,
            reactions_label: slint::SharedString::default(),
            chosen_reaction: slint::SharedString::default(),
            is_deleted: false,
            date_key: "2026-12-02".into(),
            date_label: "Today".into(),
            show_date: false,
            photo_loading: false,
            reveal: true,
        }
    }
    let preview = slint::Image::load_from_data(
        include_bytes!("../assets/mortal.png"),
        Some("png"),
    )
    .ok();

    let mut items = Vec::new();
    let mut service = base(1);
    service.is_service = true;
    service.service_text = "Alice pinned a message".into();
    service.show_date = true;
    items.push(service);

    let mut voice = base(2);
    voice.is_outgoing = false;
    voice.is_voice = true;
    voice.media_file_id = 42;
    voice.media_kind = "voice".into();
    voice.media_duration_label = "0:10".into();
    voice.waveform = waveform_model(crate::telegram::messages::fallback_waveform(
        2,
        crate::telegram::messages::voice_waveform_bars(10),
    ));
    items.push(voice);

    let mut voice_idle = base(8);
    voice_idle.is_outgoing = false;
    voice_idle.is_voice = true;
    voice_idle.media_file_id = 48;
    voice_idle.media_kind = "voice".into();
    voice_idle.media_duration_label = "0:02".into();
    voice_idle.waveform = waveform_model(crate::telegram::messages::fallback_waveform(
        8,
        crate::telegram::messages::voice_waveform_bars(2),
    ));
    items.push(voice_idle);

    let mut voice_idle2 = base(9);
    voice_idle2.is_outgoing = true;
    voice_idle2.is_voice = true;
    voice_idle2.media_file_id = 49;
    voice_idle2.media_kind = "voice".into();
    voice_idle2.media_duration_label = "0:12".into();
    voice_idle2.waveform = waveform_model(crate::telegram::messages::fallback_waveform(
        9,
        crate::telegram::messages::voice_waveform_bars(12),
    ));
    items.push(voice_idle2);

    let mut note = base(3);
    note.is_outgoing = false;
    note.is_video_note = true;
    note.has_photo = preview.is_some();
    note.photo = preview.clone().unwrap_or_default();
    note.photo_aspect = 1.0;
    note.media_file_id = 43;
    note.media_kind = "video_note".into();
    note.media_duration_label = "0:12".into();
    items.push(note);

    let mut document = base(4);
    document.is_document = true;
    document.file_name = "quarterly-report.pdf".into();
    document.media_size_label = "2.4 MB".into();
    document.media_file_id = 44;
    document.media_kind = "document".into();
    items.push(document);

    let mut audio = base(5);
    audio.is_audio = true;
    audio.text = "Midnight City - M83".into();
    audio.media_file_id = 45;
    audio.media_kind = "audio".into();
    audio.media_duration_label = "3:21".into();
    items.push(audio);

    let mut text = base(6);
    text.text = "Regular text message still renders normally.".into();
    items.push(text);

    let mut photo = base(7);
    photo.has_photo = preview.is_some();
    photo.photo = preview.clone().unwrap_or_default();
    photo.photo_aspect = 1.0;
    photo.media_file_id = 46;
    photo.media_kind = "photo".into();
    photo.media_size_label = "2.4 MB".into();
    photo.text = "Photo with caption".into();
    items.push(photo);

    if std::env::var_os("TG_TEST_MEDIA_LAYOUT").is_some() {
        let mut bare = base(8);
        bare.has_photo = preview.is_some();
        bare.photo = preview.clone().unwrap_or_default();
        bare.photo_aspect = 1.0;
        bare.media_kind = "photo".into();
        bare.text = "".into();
        items.push(bare);

        let mut long_caption = base(10);
        long_caption.has_photo = preview.is_some();
        long_caption.photo = preview.clone().unwrap_or_default();
        long_caption.photo_aspect = 1.0;
        long_caption.media_kind = "photo".into();
        long_caption.text = "A longer photo caption that wraps to several lines without turning the image into a tall card, and still keeps the time and ticks compact.".into();
        items.push(long_caption);

        let mut sticker = base(9);
        sticker.has_photo = preview.is_some();
        sticker.photo = preview.unwrap_or_default();
        sticker.photo_aspect = 1.0;
        sticker.media_kind = "sticker".into();
        sticker.text = "".into();
        items.push(sticker);
    }

    if std::env::var_os("TG_TEST_WIDTHS").is_some() {
        items.clear();
        let long_out = concat!(
            "This is a long outgoing message that must wrap inside the bubble without ",
            "touching the window edge or running under the scrollbar. Here is a URL: ",
            "https://example.com/a/very/long/path/that/keeps/going/without/spaces?parameter=abcdefghijklmnopqrstuvwxyz0123456789"
        );
        let mut outgoing = base(20);
        outgoing.is_outgoing = true;
        outgoing.text = long_out.into();
        outgoing.text_columns = text_max_columns(long_out);
        outgoing.time_label = "12:34".into();
        items.push(outgoing);

        let long_in = concat!(
            "This is a long incoming message from Alice. It should wrap cleanly inside ",
            "the bubble too, with the rounded corners and the scrollbar gutter visible. ",
            "https://example.org/incoming/very/long/path/without/any/spaces/abcdefghijklmnopqrstuvwxyz"
        );
        let mut incoming = base(21);
        incoming.is_outgoing = false;
        incoming.sender_name = "Alice".into();
        incoming.text = long_in.into();
        incoming.text_columns = text_max_columns(long_in);
        incoming.views_label = "1.2K views".into();
        items.push(incoming);

        let mut doc_short = base(22);
        doc_short.is_outgoing = false;
        doc_short.is_document = true;
        doc_short.file_name = "a.pdf".into();
        doc_short.media_size_label = "12 KB".into();
        doc_short.media_file_id = 50;
        doc_short.media_kind = "document".into();
        items.push(doc_short);

        let mut doc_long = base(23);
        doc_long.is_outgoing = true;
        doc_long.is_document = true;
        doc_long.file_name = "annual-financial-report-2026-final-signed.pdf".into();
        doc_long.media_size_label = "2.4 MB".into();
        doc_long.media_file_id = 51;
        doc_long.media_kind = "document".into();
        items.push(doc_long);

        let mut audio_short = base(24);
        audio_short.is_outgoing = false;
        audio_short.is_audio = true;
        audio_short.text = "Song".into();
        audio_short.media_duration_label = "0:30".into();
        audio_short.media_file_id = 52;
        audio_short.media_kind = "audio".into();
        items.push(audio_short);

        let mut audio_long = base(25);
        audio_long.is_outgoing = true;
        audio_long.is_audio = true;
        audio_long.text = "This Is A Very Long Audio Track Title That Should Elide Nicely".into();
        audio_long.media_duration_label = "3:21".into();
        audio_long.media_file_id = 53;
        audio_long.media_kind = "audio".into();
        items.push(audio_long);

        let mut voice_short = base(26);
        voice_short.is_outgoing = false;
        voice_short.is_voice = true;
        voice_short.media_duration_label = "0:02".into();
        voice_short.media_file_id = 54;
        voice_short.media_kind = "voice".into();
        voice_short.waveform = waveform_model(crate::telegram::messages::fallback_waveform(
            26,
            crate::telegram::messages::voice_waveform_bars(2),
        ));
        items.push(voice_short);

        let mut voice_long = base(27);
        voice_long.is_outgoing = true;
        voice_long.is_voice = true;
        voice_long.media_duration_label = "1:00".into();
        voice_long.media_file_id = 55;
        voice_long.media_kind = "voice".into();
        voice_long.waveform = waveform_model(crate::telegram::messages::fallback_waveform(
            27,
            crate::telegram::messages::voice_waveform_bars(60),
        ));
        items.push(voice_long);
    }

    if std::env::var_os("TG_TEST_SPACING").is_some() {
        items.clear();
        let mut out1 = base(30);
        out1.is_outgoing = true;
        out1.sender_name = String::new().into();
        out1.text = "First short outgoing message".into();
        out1.text_columns = text_max_columns(&out1.text);
        out1.time_label = "12:00".into();
        items.push(out1);
        let mut out2 = base(31);
        out2.is_outgoing = true;
        out2.sender_name = String::new().into();
        out2.text = "Second short outgoing message".into();
        out2.text_columns = text_max_columns(&out2.text);
        out2.time_label = "12:01".into();
        items.push(out2);
        let mut in1 = base(32);
        in1.is_outgoing = false;
        in1.sender_name = "Alice".into();
        in1.text = "First short incoming message".into();
        in1.text_columns = text_max_columns(&in1.text);
        in1.time_label = "12:02".into();
        items.push(in1);
        let mut in2 = base(33);
        in2.is_outgoing = false;
        in2.sender_name = "Alice".into();
        in2.text = "Second short incoming message".into();
        in2.text_columns = text_max_columns(&in2.text);
        in2.time_label = "12:03".into();
        items.push(in2);
    }

    if std::env::var_os("TG_TEST_LAYOUT_STRESS").is_some() {
        items.clear();
        let mut live1 = base(40);
        live1.is_outgoing = true;
        live1.sender_name = String::new().into();
        live1.text = "Live own message".into();
        live1.text_columns = text_max_columns(&live1.text);
        live1.time_label = "08:14".into();
        items.push(live1);

        let mut live2 = base(41);
        live2.is_outgoing = true;
        live2.sender_name = String::new().into();
        live2.text = "Second live own message".into();
        live2.text_columns = text_max_columns(&live2.text);
        live2.time_label = "08:15".into();
        items.push(live2);

        let long_out = "This is a long outgoing live message that must wrap without overlapping the next bubble or touching the scrollbar. https://example.com/long/path/without/spaces";
        let mut live3 = base(42);
        live3.is_outgoing = true;
        live3.sender_name = String::new().into();
        live3.text = long_out.into();
        live3.text_columns = text_max_columns(long_out);
        live3.time_label = "08:16".into();
        items.push(live3);

        let mut deleted1 = base(43);
        deleted1.is_outgoing = true;
        deleted1.sender_name = String::new().into();
        deleted1.text = "Genuine deleted message".into();
        deleted1.text_columns = text_max_columns(&deleted1.text);
        deleted1.time_label = "08:17".into();
        deleted1.is_deleted = true;
        items.push(deleted1);

        let mut incoming = base(44);
        incoming.is_outgoing = false;
        incoming.sender_name = "Alice".into();
        incoming.text = "Long incoming message with several words to verify that the bubble keeps a sane width and does not overlap the next row.".into();
        incoming.text_columns = text_max_columns(&incoming.text);
        incoming.time_label = "08:18".into();
        items.push(incoming);

        let mut deleted_old = base(45);
        deleted_old.is_outgoing = false;
        deleted_old.sender_name = "Alice".into();
        deleted_old.text = "Second archived deletion from an older date".into();
        deleted_old.text_columns = text_max_columns(&deleted_old.text);
        deleted_old.time_label = "08:19".into();
        deleted_old.date_key = "2026-12-01".into();
        deleted_old.date_label = "Yesterday".into();
        deleted_old.is_deleted = true;
        items.push(deleted_old);
    }

    if std::env::var_os("TG_TEST_VOICE_ONLY").is_some() {
        items.retain(|item| item.is_service || item.is_voice);
    }
    if std::env::var_os("TG_TEST_CACHED_ONLY").is_some() {
        items.retain(|item| item.is_document || item.is_voice || item.is_audio);
        for item in &mut items {
            item.media_cached = true;
            item.media_loading = false;
            item.media_progress = 1.0;
            item.media_progress_label = "Cached".into();
            item.local_path = "/tmp/opencode/voice10.mp3".into();
        }
    }
    if std::env::var_os("TG_TEST_BIG_EMOJI").is_some() {
        for (id, text, outgoing, time) in [
            (9001, "\u{1F600}", false, "12:01"),
            (9002, "\u{1F389}\u{1F525}", true, "12:02"),
            (9003, "\u{2764}\u{FE0F}\u{1F600}\u{1F525}", false, "12:03"),
            (9004, "Inline \u{1F389}\u{2764}\u{FE0F}\u{1F600} exact art", false, "12:04"),
            (9005, "Outgoing \u{1F525}\u{1F44D}\u{1F60D}", true, "12:05"),
        ] {
            let mut item = base(id);
            item.text = text.into();
            item.text_columns = text_max_columns(text);
            item.is_outgoing = outgoing;
            item.time_label = time.into();
            item.date_key = "2026-12-03".into();
            item.date_label = "Today".into();
            apply_big_emoji(&mut item);
            items.push(item);
        }
    }
    let mut model = Vec::<MessageItem>::new();
    for item in items {
        model.push(item);
    }
    window.set_screen(window.global::<Screens>().get_main());
    // Numeric chat id so the same manual-download marker path used in production is exercised.
    window.set_open_chat_id("1".into());
    window.set_open_chat_title("Message wrappers".into());
    window.set_open_chat_status("service / voice / video note / document / audio".into());
    window.set_open_chat_messages(ModelRc::from(std::rc::Rc::new(VecModel::from(model))));

    if std::env::var_os("TG_TEST_FILEPROGRESS").is_some() {
        if std::env::var_os("TG_TEST_MANUAL").is_some() {
            set_message_media_loading(&window, 4, true);
            set_message_media_loading(&window, 7, true);
        }
        let weak = window.as_weak();
        let started = std::time::Instant::now();
        let progress_timer = slint::Timer::default();
        progress_timer.start(
            slint::TimerMode::Repeated,
            std::time::Duration::from_millis(250),
            move || {
                let Some(window) = weak.upgrade() else { return };
                let elapsed = started.elapsed().as_millis();
                let total = 2_400_000;
                if elapsed < 2500 {
                    apply_file_progress(&window, 44, 0, total, false, false, "");
                    apply_file_progress(&window, 46, 0, total, false, false, "");
                } else if elapsed < 6500 {
                    apply_file_progress(&window, 44, total / 4, total, false, true, "");
                    apply_file_progress(&window, 46, total / 4, total, false, true, "");
                } else if elapsed < 10500 {
                    apply_file_progress(&window, 44, total * 3 / 4, total, false, true, "");
                    apply_file_progress(&window, 46, total * 3 / 4, total, false, true, "");
                } else if elapsed < 14000 {
                    apply_file_progress(
                        &window,
                        44,
                        total,
                        total,
                        true,
                        false,
                        "/tmp/opencode/fake-report.pdf",
                    );
                    apply_file_progress(&window, 46, total, total, true, false, "/tmp/opencode/fake-photo.png");
                }
            },
        );
        std::mem::forget(progress_timer);
    }

    if let Ok(path) = std::env::var("TG_TEST_WRAPPER_PLAY") {
        crate::platform::player::inline_start(&window, &path, 1, 2, "voice", "");
    }

    // The account may not be authorized in this test instance; keep the preview visible.
    let weak = window.as_weak();
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        std::time::Duration::from_millis(500),
        move || {
            if let Some(window) = weak.upgrade() {
                window.set_screen(window.global::<Screens>().get_main());
                if window.get_open_chat_id().is_empty() {
                    // Numeric chat id so the same manual-download marker path used in production is exercised.
    window.set_open_chat_id("1".into());
                }
            }
        },
    );
    std::mem::forget(timer);
}

/// Test-only one-message conversation that starts inline playback immediately.
fn install_inline_preview(window: &AppWindow, path: &str, kind: &str) {
    let mut item = MessageItem {
        message_id: "1".into(),
        sender_name: "Alice".into(),
        text: if kind == "audio" { "Inline audio track".into() } else { slint::SharedString::default() },
        text_columns: 20,
        custom_emoji_ids: string_model(Vec::new()),
        custom_emoji_only: false,
        is_big_emoji: false,
        big_emoji_size: 0,
        big_emoji_width: 0,
        big_emoji_count: 0,
        big_emoji_0: slint::Image::default(),
        big_emoji_1: slint::Image::default(),
        big_emoji_2: slint::Image::default(),
        is_outgoing: false,
        time_label: "12:00".into(),
        date_unix: 0,
        show_sender: true,
        grouped: false,
        is_read: true,
        sending: slint::SharedString::default(),
        views_label: slint::SharedString::default(),
        reply_sender: slint::SharedString::default(),
        reply_preview: slint::SharedString::default(),
        reply_to_message_id: slint::SharedString::default(),
        has_photo: false,
        photo: slint::Image::default(),
        photo_aspect: 0.0,
        photo_file_id: 0,
        media_file_id: 0,
        media_kind: kind.into(),
        file_name: slint::SharedString::default(),
        media_size_label: slint::SharedString::default(),
        media_progress: 0.0,
        media_progress_label: slint::SharedString::default(),
        media_cached: false,
        local_path: slint::SharedString::default(),
        is_service: false,
        service_text: slint::SharedString::default(),
        is_voice: kind == "voice",
        is_video_note: kind == "video_note",
        is_audio: kind == "audio",
        is_document: false,
        media_duration_label: "0:30".into(),
        waveform: if kind == "voice" {
            waveform_model(crate::telegram::messages::fallback_waveform(
                1,
                crate::telegram::messages::voice_waveform_bars(30),
            ))
        } else {
            waveform_model(Vec::new())
        },
        inline_active: false,
        inline_playing: false,
        inline_progress: 0.0,
        inline_time_label: slint::SharedString::default(),
        inline_frame: slint::Image::default(),
        inline_has_frame: false,
        media_loading: std::env::var_os("TG_TEST_INLINE_LOADING").is_some(),
        reactions_label: slint::SharedString::default(),
        chosen_reaction: slint::SharedString::default(),
        is_deleted: false,
        date_key: "2026-12-02".into(),
        date_label: "Today".into(),
        show_date: true,
        photo_loading: false,
        reveal: true,
    };
    let model = vec![item];

    window.set_screen(window.global::<Screens>().get_main());
    window.set_open_chat_id("1".into());
    window.set_open_chat_title("Inline playback".into());
    window.set_open_chat_status("voice / audio / video note".into());
    window.set_open_chat_messages(ModelRc::from(std::rc::Rc::new(VecModel::from(model))));

    let weak = window.as_weak();
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        std::time::Duration::from_millis(500),
        move || {
            if let Some(window) = weak.upgrade() {
                window.set_screen(window.global::<Screens>().get_main());
            }
        },
    );
    std::mem::forget(timer);

    crate::platform::player::inline_start(window, path, 1, 1, kind, "");
}

/// Taskbar/titlebar icon. The same PNG is embedded in the Windows exe as a resource, but
/// setting it on the Slint window covers Linux and ensures the icon is live immediately.
fn install_window_icon(window: &AppWindow) {
    let bytes = include_bytes!("../assets/mortal.png");
    let Ok(image) = image::load_from_memory(bytes) else { return };
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    let raw = rgba.into_raw();
    // Set it through winit after the native window exists. The Slint Window.icon property is
    // intentionally not bound: when it stays empty, the winit backend never overwrites this.
    use slint::winit_030::WinitWindowAccessor;
    let weak = window.as_weak();
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::SingleShot,
        std::time::Duration::from_millis(500),
        move || {
            let Some(window) = weak.upgrade() else { return };
            let raw = raw.clone();
            window.window().with_winit_window(move |native| {
                if let Ok(icon) = slint::winit_030::winit::window::Icon::from_rgba(raw, width, height)
                {
                    native.set_window_icon(Some(icon));
                }
            });
        },
    );
    std::mem::forget(timer);
}

fn apply_theme(window: &AppWindow, mode: i32) {
    let theme = window.global::<Theme>();
    theme.set_mode(mode);
    window.set_theme_mode(mode);
}

fn wire_callbacks(window: &AppWindow, app: Arc<App>, chats: SharedChats) {

    let weak = window.as_weak();
    window.on_player_toggle(move || {
        if let Some(window) = weak.upgrade() {
            crate::platform::player::toggle(&window);
        }
    });
    let weak = window.as_weak();
    window.on_player_seek(move |seconds: f32| {
        if let Some(window) = weak.upgrade() {
            crate::platform::player::seek_preview(&window, seconds);
        }
    });
    let weak = window.as_weak();
    window.on_player_seek_commit(move |seconds: f32| {
        if let Some(window) = weak.upgrade() {
            crate::platform::player::seek_commit(&window, seconds);
        }
    });
    let weak = window.as_weak();
    window.on_player_close(move || {
        if let Some(window) = weak.upgrade() {
            crate::platform::player::close(&window);
        }
    });
    let weak = window.as_weak();
    window.on_player_volume_changed(move |volume: i32| {
        if let Some(window) = weak.upgrade() {
            crate::platform::player::set_volume(&window, volume);
        }
    });
    let rt_app = app.clone();
    let weak = window.as_weak();
    window.on_submit_phone({
        let app = rt_app.clone();
        move || {
            let Some(window) = weak.upgrade() else { return };
            let phone = window.get_phone_input();
            fire(&app, UiCommand::SubmitPhoneNumber(phone.to_string()));
        }
    });

    let weak = window.as_weak();
    window.on_submit_code({
        let app = rt_app.clone();
        move || {
            let Some(window) = weak.upgrade() else { return };
            let code = window.get_code_input();
            fire(&app, UiCommand::SubmitCode(code.to_string()));
        }
    });

    let weak = window.as_weak();
    window.on_submit_password({
        let app = rt_app.clone();
        move || {
            let Some(window) = weak.upgrade() else { return };
            let password = window.get_password_input();
            fire(&app, UiCommand::SubmitPassword(password.to_string()));
        }
    });

    let weak = window.as_weak();
    let search_chats = chats.clone();
    window.on_chat_search_changed({
        let app = rt_app.clone();
        move |text: slint::SharedString| {
            let Some(window) = weak.upgrade() else { return };
            let query = text.to_string();
            {
                let mut state = search_chats.lock().unwrap();
                state.filter = query.clone();
                if query.trim().is_empty() {
                    state.search_results = None;
                }
            }
            refresh_chat_model(&window, &search_chats);
            if !query.trim().is_empty() {
                fire(&app, UiCommand::SearchChats(query));
            }
        }
    });

    let weak = window.as_weak();
    window.on_open_chat({
        let app = rt_app.clone();
        move |chat_id: slint::SharedString| {
            let Some(window) = weak.upgrade() else { return };
            let Ok(chat_id_i64) = chat_id.parse::<i64>() else { return };

            // Clicking/opening the already visible chat must not clear and reload history.
            if window.get_open_chat_id().as_str() == chat_id.as_str()
                && window.get_open_chat_messages().row_count() > 0
                && !window.get_messages_loading()
            {
                return;
            }

            let selected = window.get_chats().iter().find(|c| c.chat_id == chat_id);
            let previous_chat = window.get_open_chat_id().to_string();
            request_anchor(&window);
            if std::env::var_os("TG_TRACE_ANCHOR").is_some() {
                log::warn!("open_chat request chat={chat_id} previous={previous_chat}");
            }

            crate::platform::player::inline_stop();
            if !previous_chat.is_empty() && previous_chat != chat_id.as_str() {
                if let Ok(previous) = previous_chat.parse::<i64>() {
                    fire(&app, UiCommand::CloseChat(previous));
                }
            }
            window.set_open_chat_id(chat_id.clone());
            window.set_open_chat_title(selected.as_ref().map(|c| c.title.clone()).unwrap_or_default());
            window.set_open_chat_status("".into());
            window.set_open_chat_pinned_id("".into());
            window.set_open_chat_pinned_preview("".into());
            window.set_open_chat_restore_message_id("".into());
            window.set_open_chat_restore_offset(40.0);
            window.set_open_chat_window_at_live_end(true);
            window.set_open_chat_initial(selected.as_ref().map(|c| c.initial.clone()).unwrap_or_default());
            window.set_open_chat_has_avatar(selected.as_ref().map(|c| c.has_avatar).unwrap_or(false));
            window.set_open_chat_read_outbox(
                selected.as_ref().map(|c| c.last_read_outbox.clone()).unwrap_or_default(),
            );
            window.set_open_chat_can_send(selected.as_ref().map(|c| c.can_send).unwrap_or(true));
            window.set_open_chat_can_send_media(
                selected.as_ref().map(|c| c.can_send_media).unwrap_or(true),
            );
            window.set_open_chat_is_channel(
                selected.as_ref().map(|c| c.is_channel).unwrap_or(false),
            );
            window.set_open_chat_avatar(selected.map(|c| c.avatar).unwrap_or_default());
            clear_message_photos();
            window.set_open_chat_messages(ModelRc::from(std::rc::Rc::new(VecModel::default())));
            window.set_editing_message_id("".into());
            window.set_reply_to_id("".into());
            window.set_reply_preview("".into());
            window.set_chat_search_visible(false);
            window.set_chat_search_query("".into());
            window.set_chat_search_loading(false);
            window.set_forward_picker_visible(false);
            window.set_messages_loading(true);
            fire(&app, UiCommand::OpenChat(chat_id_i64));
            fire(&app, UiCommand::RequestChatStatus(chat_id_i64));
        }
    });

    let weak = window.as_weak();
    window.on_close_chat({
        let app = rt_app.clone();
        move || {
            let Some(window) = weak.upgrade() else { return };
            let chat_id = window.get_open_chat_id();
            request_anchor(&window);
            crate::platform::player::inline_stop();
            window.set_open_chat_id("".into());
            window.set_open_chat_restore_message_id("".into());
            window.set_open_chat_restore_offset(40.0);
            window.set_open_chat_window_at_live_end(true);
            window.set_messages_loading(false);
            window.set_editing_message_id("".into());
            window.set_reply_to_id("".into());
            window.set_reply_preview("".into());
            window.set_chat_search_visible(false);
            window.set_chat_search_query("".into());
            window.set_chat_search_loading(false);
            window.set_forward_picker_visible(false);
            if let Ok(chat_id_i64) = chat_id.parse::<i64>() {
                fire(&app, UiCommand::CloseChat(chat_id_i64));
            }
        }
    });

    let weak = window.as_weak();
    window.on_load_newer_messages({
        let app = rt_app.clone();
        move || {
            let Some(window) = weak.upgrade() else { return };
            let Ok(chat_id) = window.get_open_chat_id().parse::<i64>() else { return };
            fire(
                &app,
                UiCommand::LoadNewerMessages {
                    chat_id,
                    force: false,
                },
            );
        }
    });
    let weak = window.as_weak();
    window.on_load_older_messages({
        let app = rt_app.clone();
        move || {
            let Some(window) = weak.upgrade() else { return };
            let chat_id = window.get_open_chat_id();
            if let Ok(chat_id_i64) = chat_id.parse::<i64>() {
                fire(
                    &app,
                    UiCommand::LoadOlderMessages {
                        chat_id: chat_id_i64,
                        force: false,
                    },
                );
            }
        }
    });

    let weak = window.as_weak();
    window.on_scrollbar_paging({
        let app = rt_app.clone();
        move |direction: i32| {
            let Some(window) = weak.upgrade() else { return };
            let Ok(chat_id) = window.get_open_chat_id().parse::<i64>() else { return };
            if std::env::var_os("TG_TRACE_SCROLL").is_some() {
                log::warn!("scrollbar_paging chat={chat_id} dir={direction}");
            }
            if direction == 1 {
                fire(
                    &app,
                    UiCommand::LoadOlderMessages {
                        chat_id,
                        force: true,
                    },
                );
            } else if direction == 2 {
                fire(
                    &app,
                    UiCommand::LoadNewerMessages {
                        chat_id,
                        force: true,
                    },
                );
            }
        }
    });

    let weak = window.as_weak();
    window.on_date_preset({
        let app = rt_app.clone();
        move |days: i32| {
            let Some(window) = weak.upgrade() else { return };
            let Ok(chat_id) = window.get_open_chat_id().parse::<i64>() else { return };
            let date = chrono::Utc::now().timestamp() - (days as i64) * 86_400;
            fire(&app, UiCommand::JumpToDate { chat_id, date });
        }
    });

    let weak = window.as_weak();
    window.on_jump_to_latest({
        let app = rt_app.clone();
        move || {
            let Some(window) = weak.upgrade() else { return };
            let Ok(chat_id) = window.get_open_chat_id().parse::<i64>() else { return };
            reset_anchor_tracking(chat_id, true);
            window.set_chat_follow_bottom(true);
            window.set_open_chat_restore_message_id("".into());
            fire(&app, UiCommand::JumpToLatest { chat_id });
        }
    });

    let weak = window.as_weak();
    window.on_row_visible({
        let app = rt_app.clone();
        move |message_id: slint::SharedString| {
            let Some(window) = weak.upgrade() else { return };
            let Ok(chat_id) = window.get_open_chat_id().parse::<i64>() else { return };
            let Ok(message_id) = message_id.parse::<i64>() else { return };
            let item = window
                .get_open_chat_messages()
                .iter()
                .find(|m| m.message_id == message_id.to_string().as_str());
            let Some(item) = item else { return };
            if !item.has_photo || cached_message_photo(chat_id, message_id).is_some() {
                return;
            }
            let fresh = THUMB_REQUESTS.with(|set| set.borrow_mut().insert((chat_id, message_id)));
            if fresh {
                fire(&app, UiCommand::LoadMessageThumb { chat_id, message_id });
            }
        }
    });

    let weak = window.as_weak();
    window.on_row_anchor(move |index: i32, message_id: slint::SharedString, offset: f32, content_y: f32| {
        let Some(window) = weak.upgrade() else { return };
        let Ok(chat_id) = window.get_open_chat_id().parse::<i64>() else { return };
        let raw_id = message_id.to_string();
        let Ok(message_id) = raw_id.parse::<i64>() else { return };
        let follow = window.get_chat_follow_bottom();
        SCROLL_ANCHORS.with(|anchors| {
            let mut anchors = anchors.borrow_mut();
            let entry = anchors
                .entry(chat_id)
                .or_insert((f32::MIN, i32::MAX, 0, f32::MIN, follow));
            let same_viewport = (entry.0 - content_y).abs() <= 0.1;
            if !same_viewport
                || offset < entry.3 - 0.1
                || ((offset - entry.3).abs() <= 0.1 && index < entry.1)
            {
                *entry = (content_y, index, message_id, offset, follow);
            }
        });
        if std::env::var_os("TG_TRACE_ANCHOR").is_some() {
            let wanted = raw_id.clone();
            let text: String = window
                .get_open_chat_messages()
                .iter()
                .find(|m| m.message_id.as_str() == wanted)
                .map(|m| {
                    format!(
                        "{} {} {}",
                        m.date_key,
                        m.time_label,
                        m.text.chars().take(28).collect::<String>()
                    )
                })
                .unwrap_or_default();
            log::warn!("anchor chat={chat_id} cy={content_y:.1} index={index} id={message_id} offset={offset:.1} follow={follow} text={text:?}");
        }
    });

    let weak = window.as_weak();
    window.on_anchor_settled(move || {
        let Some(window) = weak.upgrade() else { return };
        let Ok(chat_id) = window.get_open_chat_id().parse::<i64>() else { return };
        if let Some((_, _, id, offset, follow)) =
            SCROLL_ANCHORS.with(|anchors| anchors.borrow().get(&chat_id).copied())
        {
            if id != 0 {
                if std::env::var_os("TG_TRACE_ANCHOR").is_some() {
                    log::warn!("anchor_settled chat={chat_id} id={id} offset={offset:.1} follow={follow}");
                }
                STABLE_ANCHORS.with(|anchors| {
                    anchors.borrow_mut().insert(chat_id, (id, offset, follow));
                });
            }
        }
    });

    let weak = window.as_weak();
    window.on_scroll_state(move |y: f32, height: f32, visible: f32, follow: bool, pending: bool, user: bool, restore: bool| {
        if std::env::var_os("TG_TRACE_SCROLL").is_some() {
            log::warn!("lay y={y:.1} h={height:.1} v={visible:.1} follow={follow} pending={pending} user={user} restore={restore}");
        }
    });

    let weak = window.as_weak();
    window.on_send_message({
        let app = rt_app.clone();
        move || {
            let Some(window) = weak.upgrade() else { return };
            let chat_id = window.get_open_chat_id();
            let text = window.get_draft_text();
            let editing = window.get_editing_message_id();
            let reply_to = window.get_reply_to_id().parse::<i64>().ok();
            if let (Ok(chat_id_i64), false) = (chat_id.parse::<i64>(), text.trim().is_empty()) {
                if let Ok(message_id) = editing.parse::<i64>() {
                    fire(
                        &app,
                        UiCommand::EditMessage {
                            chat_id: chat_id_i64,
                            message_id,
                            text: text.to_string(),
                        },
                    );
                    window.set_editing_message_id("".into());
                } else {
                    fire(
                        &app,
                        UiCommand::SendText {
                            chat_id: chat_id_i64,
                            text: text.to_string(),
                            reply_to,
                        },
                    );
                }
                window.set_draft_text("".into());
                window.set_reply_to_id("".into());
                window.set_reply_preview("".into());
            }
        }
    });

    let weak = window.as_weak();
    window.on_attach_clicked({
        let app = rt_app.clone();
        move || {
            let Some(window) = weak.upgrade() else { return };
            let Ok(chat_id) = window.get_open_chat_id().parse::<i64>() else { return };
            let file = rfd::FileDialog::new()
                .add_filter("Media", &["jpg", "jpeg", "png", "webp", "gif", "mp4", "mov", "webm", "mkv"])
                .add_filter("All files", &["*"])
                .pick_file();
            let Some(path) = file else { return };
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_lowercase();
            let kind = match ext.as_str() {
                "gif" => MediaKind::Animation,
                "jpg" | "jpeg" | "png" | "webp" => MediaKind::Photo,
                "mp4" | "mov" | "webm" | "mkv" => MediaKind::Video,
                _ => MediaKind::Document,
            };
            let reply_to = window.get_reply_to_id().parse::<i64>().ok();
            fire(
                &app,
                UiCommand::SendMedia {
                    chat_id,
                    path: path.to_string_lossy().into_owned(),
                    kind,
                    reply_to,
                },
            );
            window.set_reply_to_id("".into());
            window.set_reply_preview("".into());
        }
    });

    let weak = window.as_weak();
    window.on_composer_paste({
        let app = rt_app.clone();
        move || {
            let Some(window) = weak.upgrade() else { return };
            let Ok(chat_id) = window.get_open_chat_id().parse::<i64>() else { return };
            let Ok(mut clipboard) = arboard::Clipboard::new() else { return };

            match clipboard.get_image() {
                Ok(image) => {
                log::debug!("composer paste image {}x{}", image.width, image.height);
                let stamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0);
                let path = std::env::temp_dir().join(format!("mortal-paste-{stamp}.png"));
                let Some(buffer) = image::RgbaImage::from_raw(
                    image.width as u32,
                    image.height as u32,
                    image.bytes.into_owned(),
                ) else {
                    return;
                };
                if buffer.save(&path).is_err() {
                    return;
                }
                let reply_to = window.get_reply_to_id().parse::<i64>().ok();
                fire(
                    &app,
                    UiCommand::SendMedia {
                        chat_id,
                        path: path.to_string_lossy().into_owned(),
                        kind: MediaKind::Photo,
                        reply_to,
                    },
                );
                return;
                }
                Err(error) => {
                    log::debug!("composer clipboard has no image: {error}");
                }
            }

            // Text paste is handled by TextInput.paste() in Slint; only images need Rust.
        }
    });

    let weak = window.as_weak();
    window.on_composer_check_clipboard(move || {
        let Some(window) = weak.upgrade() else { return };
        let available = arboard::Clipboard::new()
            .and_then(|mut clipboard| clipboard.get_text())
            .map(|text| !text.is_empty())
            .unwrap_or(false);
        window.set_open_chat_clipboard_has_text(available);
    });

    let weak = window.as_weak();
    window.on_pinned_clicked({
        let app = rt_app.clone();
        move || {
            let Some(window) = weak.upgrade() else { return };
            let Ok(chat_id) = window.get_open_chat_id().parse::<i64>() else { return };
            let Ok(message_id) = window.get_open_chat_pinned_id().parse::<i64>() else { return };
            fire(&app, UiCommand::JumpToMessage { chat_id, message_id });
        }
    });

    let weak = window.as_weak();
    window.on_pinned_prev({
        let app = rt_app.clone();
        move || {
            if let Some(window) = weak.upgrade() {
                navigate_pin(&window, &app, -1);
            }
        }
    });

    let weak = window.as_weak();
    window.on_pinned_next({
        let app = rt_app.clone();
        move || {
            if let Some(window) = weak.upgrade() {
                navigate_pin(&window, &app, 1);
            }
        }
    });

    let weak = window.as_weak();
    window.on_cancel_edit(move || {
        if let Some(window) = weak.upgrade() {
            window.set_editing_message_id("".into());
            window.set_draft_text("".into());
        }
    });

    let weak = window.as_weak();
    window.on_message_edit(move |message_id: slint::SharedString| {
        let Some(window) = weak.upgrade() else { return };
        let text = window
            .get_open_chat_messages()
            .iter()
            .find(|m| m.message_id == message_id)
            .map(|m| m.text)
            .unwrap_or_default();
        window.set_draft_text(text);
        window.set_editing_message_id(message_id);
        window.set_reply_to_id("".into());
        window.set_reply_preview("".into());
    });

    let weak = window.as_weak();
    window.on_message_reply(move |message_id: slint::SharedString| {
        let Some(window) = weak.upgrade() else { return };
        let preview = window
            .get_open_chat_messages()
            .iter()
            .find(|m| m.message_id == message_id)
            .map(|m| message_item_preview(&m))
            .unwrap_or_else(|| "Message".to_string());
        window.set_editing_message_id("".into());
        window.set_reply_to_id(message_id);
        window.set_reply_preview(preview.into());
    });

    let weak = window.as_weak();
    window.on_message_jump({
        let app = rt_app.clone();
        move |message_id: slint::SharedString| {
            let Some(window) = weak.upgrade() else { return };
            let model = window.get_open_chat_messages();
            let index = (0..model.row_count())
                .find(|&i| model.row_data(i).map(|m| m.message_id == message_id).unwrap_or(false));
            if index.is_some() {
                if let Ok(message_id_i64) = message_id.parse::<i64>() {
                    begin_restore(&window, message_id_i64, 40.0);
                }
            } else if let (Ok(chat_id), Ok(message_id_i64)) = (
                window.get_open_chat_id().parse::<i64>(),
                message_id.parse::<i64>(),
            ) {
                fire(
                    &app,
                    UiCommand::JumpToMessage {
                        chat_id,
                        message_id: message_id_i64,
                    },
                );
            }
        }
    });

    let weak = window.as_weak();
    window.on_message_search_changed({
        let app = rt_app.clone();
        move |query: slint::SharedString| {
            let Some(window) = weak.upgrade() else { return };
            let needle = query.to_lowercase();
            window.set_chat_search_query(query.clone());
            window.set_chat_search_visible(true);
            let model = window.get_open_chat_messages();
            let results: Vec<MessageItem> = if needle.trim().is_empty() {
                Vec::new()
            } else {
                (0..model.row_count())
                    .filter_map(|i| model.row_data(i))
                    .filter(|m| {
                        m.text.to_lowercase().contains(&needle)
                            || m.sender_name.to_lowercase().contains(&needle)
                    })
                    .collect()
            };
            window.set_chat_search_results(ModelRc::from(std::rc::Rc::new(VecModel::from(results))));
            window.set_chat_search_loading(!needle.trim().is_empty());
            if !needle.trim().is_empty() {
                if let Ok(chat_id) = window.get_open_chat_id().parse::<i64>() {
                    fire(
                        &app,
                        UiCommand::SearchChatMessages {
                            chat_id,
                            query: query.to_string(),
                        },
                    );
                }
            }
        }
    });

    let weak = window.as_weak();
    window.on_message_search_result({
        let app = rt_app.clone();
        move |message_id: slint::SharedString| {
            let Some(window) = weak.upgrade() else { return };
            let model = window.get_open_chat_messages();
            let index = (0..model.row_count())
                .find(|&i| model.row_data(i).map(|m| m.message_id == message_id).unwrap_or(false));
            if index.is_some() {
                if let Ok(message_id_i64) = message_id.parse::<i64>() {
                    begin_restore(&window, message_id_i64, 40.0);
                }
            } else if let (Ok(chat_id), Ok(message_id_i64)) = (
                window.get_open_chat_id().parse::<i64>(),
                message_id.parse::<i64>(),
            ) {
                fire(
                    &app,
                    UiCommand::JumpToMessage {
                        chat_id,
                        message_id: message_id_i64,
                    },
                );
            }
            window.set_chat_search_visible(false);
            window.set_chat_search_query("".into());
            window.set_chat_search_loading(false);
            window.set_chat_search_results(ModelRc::from(std::rc::Rc::new(VecModel::default())));
        }
    });

    let weak = window.as_weak();
    window.on_close_message_search(move || {
        if let Some(window) = weak.upgrade() {
            window.set_chat_search_visible(false);
            window.set_chat_search_query("".into());
            window.set_chat_search_loading(false);
            window.set_chat_search_results(ModelRc::from(std::rc::Rc::new(VecModel::default())));
        }
    });

    let weak = window.as_weak();
    window.on_message_download({
        let app = rt_app.clone();
        move |message_id: slint::SharedString| {
            let Some(window) = weak.upgrade() else { return };
            let Ok(chat_id) = window.get_open_chat_id().parse::<i64>() else { return };
            let Ok(message_id_i64) = message_id.parse::<i64>() else { return };
            let item = window
                .get_open_chat_messages()
                .iter()
                .find(|m| m.message_id == message_id);
            let Some(item) = item else { return };
            if item.media_file_id == 0 {
                return;
            }
            let file_name = if !item.file_name.is_empty() {
                item.file_name.to_string()
            } else {
                let extension = match item.media_kind.as_str() {
                    "photo" => "jpg",
                    "video" | "video_note" | "animation" => "mp4",
                    "voice" => "ogg",
                    "audio" => "mp3",
                    _ => "bin",
                };
                format!("telegram-{}.{}", item.media_file_id, extension)
            };
            let Some(dest) = rfd::FileDialog::new()
                .set_file_name(&file_name)
                .save_file()
            else {
                return;
            };
            fire(
                &app,
                UiCommand::DownloadMedia {
                    chat_id,
                    message_id: message_id_i64,
                    file_id: item.media_file_id,
                    file_name,
                    dest: Some(dest.to_string_lossy().into_owned()),
                },
            );
        }
    });

    let weak = window.as_weak();
    window.on_message_forward({
        let chats = chats.clone();
        move |message_id: slint::SharedString| {
            let Some(window) = weak.upgrade() else { return };
            let items: Vec<ChatItem> = chats
                .lock()
                .unwrap()
                .all
                .iter()
                .map(row_to_item)
                .collect();
            window.set_forward_items(ModelRc::from(std::rc::Rc::new(VecModel::from(items))));
            window.set_forward_query("".into());
            window.set_forward_message_id(message_id);
            window.set_forward_picker_visible(true);
        }
    });

    let weak = window.as_weak();
    window.on_forward_query_changed({
        let app = rt_app.clone();
        let chats = chats.clone();
        move |query: slint::SharedString| {
            let Some(window) = weak.upgrade() else { return };
            window.set_forward_query(query.clone());
            let needle = query.to_lowercase();
            let items: Vec<ChatItem> = chats
                .lock()
                .unwrap()
                .all
                .iter()
                .filter(|c| needle.trim().is_empty() || c.title.to_lowercase().contains(&needle))
                .map(row_to_item)
                .collect();
            window.set_forward_items(ModelRc::from(std::rc::Rc::new(VecModel::from(items))));
            if needle.trim().len() >= 2 {
                fire(&app, UiCommand::SearchForwardTargets(query.to_string()));
            }
        }
    });

    let weak = window.as_weak();
    window.on_forward_target({
        let app = rt_app.clone();
        move |to_chat_id: slint::SharedString| {
            let Some(window) = weak.upgrade() else { return };
            let Ok(from_chat_id) = window.get_open_chat_id().parse::<i64>() else { return };
            let Ok(to_chat_id) = to_chat_id.parse::<i64>() else { return };
            let Ok(message_id) = window.get_forward_message_id().parse::<i64>() else { return };
            window.set_forward_picker_visible(false);
            window.set_forward_message_id("".into());
            fire(
                &app,
                UiCommand::ForwardMessage {
                    from_chat_id,
                    to_chat_id,
                    message_id,
                },
            );
        }
    });

    let weak = window.as_weak();
    window.on_close_forward(move || {
        if let Some(window) = weak.upgrade() {
            window.set_forward_picker_visible(false);
            window.set_forward_message_id("".into());
            window.set_forward_query("".into());
        }
    });

    let weak = window.as_weak();
    window.on_message_reaction({
        let app = rt_app.clone();
        move |message_id: slint::SharedString, emoji: slint::SharedString| {
            let Some(window) = weak.upgrade() else { return };
            let Ok(chat_id) = window.get_open_chat_id().parse::<i64>() else { return };
            let Ok(message_id_i64) = message_id.parse::<i64>() else { return };
            let chosen = window
                .get_open_chat_messages()
                .iter()
                .find(|m| m.message_id == message_id)
                .map(|m| m.chosen_reaction.to_string())
                .unwrap_or_default();
            let command = if chosen == emoji.to_string() {
                UiCommand::RemoveReaction {
                    chat_id,
                    message_id: message_id_i64,
                    emoji: emoji.to_string(),
                }
            } else {
                UiCommand::AddReaction {
                    chat_id,
                    message_id: message_id_i64,
                    emoji: emoji.to_string(),
                }
            };
            fire(&app, command);
        }
    });

    let weak = window.as_weak();
    window.on_dismiss_status(move || {
        if let Some(window) = weak.upgrade() {
            window.set_status_message("".into());
        }
    });

    let weak = window.as_weak();
    window.on_cancel_reply(move || {
        if let Some(window) = weak.upgrade() {
            window.set_reply_to_id("".into());
            window.set_reply_preview("".into());
        }
    });

    let weak = window.as_weak();
    window.on_message_copy(move |message_id: slint::SharedString| {
        let Some(window) = weak.upgrade() else { return };
        let text = window
            .get_open_chat_messages()
            .iter()
            .find(|m| m.message_id == message_id)
            .map(|m| m.text.to_string())
            .unwrap_or_default();
        if !text.is_empty() {
            if let Ok(mut clipboard) = arboard::Clipboard::new() {
                let _ = clipboard.set_text(text);
            }
        }
    });

    let weak = window.as_weak();
    window.on_message_delete({
        let app = rt_app.clone();
        move |message_id: slint::SharedString| {
            let Some(window) = weak.upgrade() else { return };
            let Ok(chat_id) = window.get_open_chat_id().parse::<i64>() else { return };
            let Ok(message_id) = message_id.parse::<i64>() else { return };
            fire(&app, UiCommand::DeleteMessage { chat_id, message_id });
            if window.get_editing_message_id().to_string() == message_id.to_string() {
                window.set_editing_message_id("".into());
            }
        }
    });

    let weak = window.as_weak();
    window.on_chat_visible_range({
        let app = rt_app.clone();
        move |start: i32, end: i32| {
            let Some(window) = weak.upgrade() else { return };
            let model = window.get_chats();
            let mut ids = Vec::new();
            for i in start.max(0)..=end {
                if let Some(row) = model.row_data(i as usize) {
                    if let Ok(id) = row.chat_id.parse::<i64>() {
                        ids.push(id);
                    }
                }
            }
            if !ids.is_empty() {
                fire(&app, UiCommand::LoadChatAvatars(ids));
            }
        }
    });

    window.on_load_more_chats({
        let app = rt_app.clone();
        move || {
            fire(&app, UiCommand::LoadMoreChats);
        }
    });

    let weak = window.as_weak();
    window.on_profile_tab_changed({
        let app = rt_app.clone();
        move |tab: i32| {
            let Some(window) = weak.upgrade() else { return };
            let Ok(chat_id) = window.get_open_chat_id().parse::<i64>() else { return };
            if tab == 0 {
                return;
            }
            if tab == 5 {
                let Ok(user_id) = window.get_profile_user_id().parse::<i64>() else { return };
                window.set_profile_chat_loading(true);
                fire(&app, UiCommand::RequestProfileChats { user_id });
            } else {
                window.set_profile_media_loading(true);
                fire(&app, UiCommand::RequestProfileMedia { chat_id, tab });
            }
        }
    });
    let weak = window.as_weak();
    window.on_profile_chat_clicked(move |chat_id: slint::SharedString| {
        let Some(window) = weak.upgrade() else { return };
        window.set_profile_visible(false);
        window.invoke_open_chat(chat_id);
    });

    let weak = window.as_weak();
    window.on_profile_pin_toggled({
        let app = rt_app.clone();
        move |pinned: bool| {
            let Some(window) = weak.upgrade() else { return };
            let Ok(chat_id) = window.get_open_chat_id().parse::<i64>() else { return };
            window.set_profile_is_pinned(pinned);
            fire(&app, UiCommand::SetChatPinned { chat_id, pinned });
        }
    });

    let weak = window.as_weak();
    window.on_open_settings(move || {
        if let Some(window) = weak.upgrade() {
            window.set_showing_settings(true);
        }
    });

    let weak = window.as_weak();
    window.on_close_settings(move || {
        if let Some(window) = weak.upgrade() {
            window.set_showing_settings(false);
        }
    });

    let weak = window.as_weak();
    window.on_notifications_changed({
        let app = rt_app.clone();
        move |enabled: bool| {
            if let Some(window) = weak.upgrade() {
                window.set_notifications_enabled(enabled);
            }
            fire(&app, UiCommand::SetNotificationsEnabled(enabled));
        }
    });

    let weak = window.as_weak();
    window.on_notification_sound_changed({
        let app = rt_app.clone();
        move |enabled: bool| {
            if let Some(window) = weak.upgrade() {
                window.set_notification_sound(enabled);
            }
            platform::notifications::set_sound_enabled(enabled);
            fire(&app, UiCommand::SetNotificationSound(enabled));
        }
    });

    let weak = window.as_weak();
    window.on_auto_download_media_changed({
        let app = rt_app.clone();
        move |enabled: bool| {
            if let Some(window) = weak.upgrade() {
                window.set_auto_download_media(enabled);
            }
            fire(&app, UiCommand::SetAutoDownloadMedia(enabled));
        }
    });

    let weak = window.as_weak();
    window.on_unlimited_cache_changed({
        let app = rt_app.clone();
        move |enabled: bool| {
            if let Some(window) = weak.upgrade() {
                window.set_unlimited_cache(enabled);
            }
            fire(&app, UiCommand::SetUnlimitedCache(enabled));
        }
    });

    let weak = window.as_weak();
    window.on_cache_limit_changed({
        let app = rt_app.clone();
        move |mb: i32| {
            if let Some(window) = weak.upgrade() {
                window.set_cache_limit_mb(mb);
            }
            fire(&app, UiCommand::SetCacheLimitMb(mb));
        }
    });

    let weak = window.as_weak();
    window.on_message_page_size_changed({
        let app = rt_app.clone();
        move |size: i32| {
            if let Some(window) = weak.upgrade() {
                window.set_message_page_size(size);
            }
            fire(&app, UiCommand::SetMessagePageSize(size));
        }
    });

    let weak = window.as_weak();
    let hide_chats = chats.clone();
    window.on_hide_muted_chats_changed({
        let app = rt_app.clone();
        move |hidden: bool| {
            let Some(window) = weak.upgrade() else { return };
            hide_chats.lock().unwrap().hide_muted = hidden;
            refresh_chat_model(&window, &hide_chats);
            fire(&app, UiCommand::SetHideMutedChats(hidden));
        }
    });

    let weak = window.as_weak();
    window.on_archive_keep_forever_changed({
        let app = rt_app.clone();
        move |keep: bool| {
            if let Some(window) = weak.upgrade() {
                window.set_archive_keep_forever(keep);
            }
            fire(&app, UiCommand::SetArchiveKeepForever(keep));
        }
    });

    let weak = window.as_weak();
    window.on_theme_changed({
        let app = rt_app.clone();
        move |mode: i32| {
            if let Some(window) = weak.upgrade() {
                apply_theme(&window, mode);
            }
            fire(&app, UiCommand::SetTheme(mode));
        }
    });

    window.on_clear_cache({
        let app = rt_app.clone();
        move || {
            let _ = std::fs::remove_dir_all(platform::files::avatar_cache_dir());
            let _ = std::fs::remove_dir_all(platform::files::thumb_cache_dir());
            let _ = platform::files::ensure_dirs_exist();
            fire(&app, UiCommand::ClearCache);
        }
    });

    window.on_open_data_folder(|| {
        let dir = platform::files::app_data_dir();
        #[cfg(target_os = "windows")]
        {
            let _ = std::process::Command::new("explorer").arg(dir).spawn();
        }
        #[cfg(target_os = "linux")]
        {
            let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
        }
        #[cfg(target_os = "macos")]
        {
            let _ = std::process::Command::new("open").arg(dir).spawn();
        }
    });

    window.on_log_out({
        let app = rt_app.clone();
        move || {
            fire(&app, UiCommand::Shutdown);
        }
    });

    let weak = window.as_weak();
    window.on_image_clicked({
        let app = rt_app.clone();
        move |message_id: slint::SharedString, file_id: i32| {
            let Some(window) = weak.upgrade() else { return };
            let Ok(chat_id) = window.get_open_chat_id().parse::<i64>() else { return };
            let Ok(message_id_i64) = message_id.parse::<i64>() else { return };
            let Some(item) = window
                .get_open_chat_messages()
                .iter()
                .find(|m| m.message_id == message_id)
            else {
                return;
            };
            // A fully cached file opens instantly; no TDLib request is needed.
            if !item.local_path.is_empty() && std::path::Path::new(item.local_path.as_str()).is_file() {
                if let Ok(image) = slint::Image::load_from_path(std::path::Path::new(item.local_path.as_str())) {
                    window.set_viewer_message_id(message_id.clone());
                    window.set_viewer_image(image);
                    window.set_viewer_loading(false);
                    window.set_viewer_visible(true);
                    return;
                }
            }
            // Open the already-loaded preview immediately. If a full-size file exists, it is
            // downloaded in the background and swaps into the open viewer when ready.
            window.set_viewer_message_id(message_id.clone());
            window.set_viewer_image(item.photo);
            window.set_viewer_loading(file_id != 0);
            window.set_viewer_visible(true);
            if file_id != 0 {
                fire(
                    &app,
                    UiCommand::RequestFullSizeImage {
                        chat_id,
                        message_id: message_id_i64,
                        file_id,
                    },
                );
            }
        }
    });

    let weak = window.as_weak();
    window.on_media_clicked({
        let app = rt_app.clone();
        move |message_id: slint::SharedString| {
            let Some(window) = weak.upgrade() else { return };
            let Ok(chat_id) = window.get_open_chat_id().parse::<i64>() else { return };
            let Ok(message_id_i64) = message_id.parse::<i64>() else { return };
            let item = window
                .get_open_chat_messages()
                .iter()
                .find(|m| m.message_id == message_id);
            let Some(item) = item else { return };
            if item.media_file_id == 0 {
                // Deleted/archived media often has only the stored preview; still let the
                // user open that preview instead of doing nothing.
                if item.has_photo {
                    window.set_viewer_message_id("".into());
                    window.set_viewer_image(item.photo);
                    window.set_viewer_loading(false);
                    window.set_viewer_visible(true);
                }
                return;
            }
            let kind = item.media_kind.to_string();
            if !item.local_path.is_empty() && std::path::Path::new(item.local_path.as_str()).is_file() {
                set_message_media_loading(&window, message_id_i64, false);
                match kind.as_str() {
                    "document" => open_file_with_default_app(item.local_path.as_str()),
                    "voice" | "audio" | "video_note" => crate::platform::player::inline_start(
                        &window,
                        item.local_path.as_str(),
                        chat_id,
                        message_id_i64,
                        &kind,
                        "",
                    ),
                    _ => crate::platform::player::open(
                        &window,
                        item.local_path.as_str(),
                        "",
                        &kind,
                    ),
                }
                return;
            }
            set_message_media_loading(&window, message_id_i64, true);
            fire(
                &app,
                UiCommand::OpenMedia {
                    chat_id,
                    message_id: message_id_i64,
                    file_id: item.media_file_id,
                    file_name: item.file_name.to_string(),
                    kind: item.media_kind.to_string(),
                },
            );
        }
    });

    let weak = window.as_weak();
    window.on_inline_toggle(move |message_id: slint::SharedString| {
        let Some(window) = weak.upgrade() else { return };
        let Ok(chat_id) = window.get_open_chat_id().parse::<i64>() else { return };
        let Ok(message_id_i64) = message_id.parse::<i64>() else { return };
        if crate::platform::player::inline_active_message() == Some((chat_id, message_id_i64)) {
            crate::platform::player::inline_toggle();
        } else {
            window.invoke_media_clicked(message_id);
        }
    });
    let weak = window.as_weak();
    window.on_inline_seek(move |message_id: slint::SharedString, fraction: f32| {
        let Some(window) = weak.upgrade() else { return };
        let Ok(chat_id) = window.get_open_chat_id().parse::<i64>() else { return };
        let Ok(message_id_i64) = message_id.parse::<i64>() else { return };
        if crate::platform::player::inline_active_message() == Some((chat_id, message_id_i64)) {
            crate::platform::player::inline_seek_fraction(fraction);
        }
    });
    let weak = window.as_weak();
    window.on_inline_seek_begin(move |message_id: slint::SharedString| {
        let Some(window) = weak.upgrade() else { return };
        let Ok(chat_id) = window.get_open_chat_id().parse::<i64>() else { return };
        let Ok(message_id_i64) = message_id.parse::<i64>() else { return };
        if crate::platform::player::inline_active_message() == Some((chat_id, message_id_i64)) {
            crate::platform::player::inline_pause();
        }
    });
    let weak = window.as_weak();
    window.on_inline_seek_at(move |message_id: slint::SharedString, x: f32, y: f32, size: f32| {
        let Some(window) = weak.upgrade() else { return };
        let Ok(chat_id) = window.get_open_chat_id().parse::<i64>() else { return };
        let Ok(message_id_i64) = message_id.parse::<i64>() else { return };
        if size <= 0.0 {
            return;
        }
        if crate::platform::player::inline_active_message() == Some((chat_id, message_id_i64)) {
            let center = size * 0.5;
            let dx = x - center;
            let dy = y - center;
            let mut angle = dx.atan2(-dy);
            if angle < 0.0 {
                angle += std::f32::consts::TAU;
            }
            let fraction = (angle / std::f32::consts::TAU).clamp(0.0, 1.0);
            crate::platform::player::inline_seek_fraction(fraction);
        }
    });
    window.on_scroll_position(move |y: f32, height: f32, count: i32| {
        if std::env::var_os("TG_TRACE_SCROLL").is_some() {
            log::warn!("scroll_trace y={y:.1} height={height:.1} count={count}");
        }
    });
    window.on_inline_stop(move || {
        crate::platform::player::inline_stop();
    });

    let weak = window.as_weak();
    window.on_close_viewer(move || {
        if let Some(window) = weak.upgrade() {
            window.set_viewer_visible(false);
            window.set_viewer_loading(false);
            window.set_viewer_message_id("".into());
        }
    });

    let weak = window.as_weak();
    window.on_profile_clicked({
        let app = rt_app.clone();
        move || {
            let Some(window) = weak.upgrade() else { return };
            let Ok(chat_id) = window.get_open_chat_id().parse::<i64>() else { return };
            window.set_profile_title(window.get_open_chat_title());
            window.set_profile_initial(window.get_open_chat_initial());
            window.set_profile_avatar(window.get_open_chat_avatar());
            window.set_profile_has_avatar(window.get_open_chat_has_avatar());
            window.set_profile_subtitle("".into());
            window.set_profile_username("".into());
            window.set_profile_bio("".into());
            window.set_profile_id("".into());
            window.set_profile_phone("".into());
            window.set_profile_members("".into());
            window.set_profile_online("".into());
            window.set_profile_kind("".into());
            window.set_profile_user_id("".into());
            window.set_profile_media_items(ModelRc::from(std::rc::Rc::new(VecModel::default())));
            window.set_profile_media_loading(false);
            window.set_profile_chat_items(ModelRc::from(std::rc::Rc::new(VecModel::default())));
            window.set_profile_chat_loading(false);
            window.set_profile_is_pinned(
                window
                    .get_chats()
                    .iter()
                    .find(|c| c.chat_id == window.get_open_chat_id())
                    .map(|c| c.is_pinned)
                    .unwrap_or(false),
            );
            window.set_profile_loading(true);
            window.set_profile_visible(true);
            fire(&app, UiCommand::RequestProfile(chat_id));
        }
    });

    let weak = window.as_weak();
    window.on_close_profile(move || {
        if let Some(window) = weak.upgrade() {
            window.set_profile_visible(false);
            window.set_profile_loading(false);
        }
    });

    let weak = window.as_weak();
    window.on_open_sessions({
        let app = rt_app.clone();
        move || {
            let Some(window) = weak.upgrade() else { return };
            window.set_sessions_visible(true);
            window.set_sessions_loading(true);
            fire(&app, UiCommand::RequestSessions);
        }
    });

    let weak = window.as_weak();
    window.on_close_sessions(move || {
        if let Some(window) = weak.upgrade() {
            window.set_sessions_visible(false);
        }
    });

    let weak = window.as_weak();
    window.on_terminate_session({
        let app = rt_app.clone();
        move |session_id: slint::SharedString| {
            let Some(window) = weak.upgrade() else { return };
            let Ok(session_id) = session_id.parse::<i64>() else { return };
            window.set_sessions_loading(true);
            fire(&app, UiCommand::TerminateSession(session_id));
        }
    });

    let weak = window.as_weak();
    window.on_open_archive({
        let app = rt_app.clone();
        move || {
            let Some(window) = weak.upgrade() else { return };
            window.set_archive_visible(true);
            window.set_archive_loading(true);
            fire(&app, UiCommand::RequestArchive);
        }
    });

    let weak = window.as_weak();
    window.on_close_archive(move || {
        if let Some(window) = weak.upgrade() {
            window.set_archive_visible(false);
        }
    });

    let weak = window.as_weak();
    window.on_refresh_archive({
        let app = rt_app.clone();
        move || {
            let Some(window) = weak.upgrade() else { return };
            window.set_archive_loading(true);
            fire(&app, UiCommand::RequestArchive);
        }
    });

    let weak = window.as_weak();
    let archive_app = rt_app.clone();
    window.on_archive_open_media(move |index: i32| {
        let Some(window) = weak.upgrade() else { return };
        let Some(item) = window.get_archive_items().row_data(index as usize) else { return };
        let path = item.media_path.to_string();
        let kind = item.media_kind.to_string();
        if !path.is_empty() {
            open_archive_path(&window, &path, &kind);
            return;
        }
        // No full file was saved when this message was deleted: show the stored preview
        // immediately, then ask TDLib whether the original file is still in its cache.
        if item.has_photo {
            window.set_viewer_message_id("".into());
            window.set_viewer_image(item.photo);
            window.set_viewer_visible(true);
        }
        let file_id = item.media_file_id;
        if file_id != 0 {
            window.set_viewer_loading(true);
            let chat_id = item.chat_id.parse::<i64>().unwrap_or(0);
            let message_id = item.message_id.parse::<i64>().unwrap_or(0);
            fire(
                &archive_app,
                UiCommand::OpenArchiveMedia { chat_id, message_id, file_id, kind },
            );
        }
    });
}

static RUNTIME: OnceLock<tokio::runtime::Handle> = OnceLock::new();
static STATUS_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Last media-open request: guards against a double click launching two players.
static LAST_MEDIA_OPEN: std::sync::Mutex<Option<(i64, std::time::Instant)>> =
    std::sync::Mutex::new(None);

/// (chat_id, pinned messages newest-first, current index) for the open chat.
static PINNED_STATE: std::sync::Mutex<(i64, Vec<(i64, String)>, usize)> =
    std::sync::Mutex::new((0, Vec::new(), 0));

fn open_archive_path(window: &AppWindow, path: &str, kind: &str) {
    if kind == "photo" {
        if let Ok(image) = image::open(path) {
            let rgba = image.to_rgba8();
            let (width, height) = rgba.dimensions();
            window.set_viewer_message_id("".into());
            window.set_viewer_image(rgba_image(rgba.as_raw(), width, height));
            window.set_viewer_loading(false);
            window.set_viewer_visible(true);
        }
    } else if kind == "document" {
        open_file_with_default_app(path);
    } else {
        crate::platform::player::open(window, path, "", kind);
    }
}

fn open_file_with_default_app(path: &str) {
    #[cfg(target_os = "windows")]
    {
        // `cmd /C start` flashes a console window; explorer.exe is a GUI process and hands
        // the file to the registered application without a CMD window.
        let _ = std::process::Command::new("explorer").arg(path).spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(path).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(path).spawn();
    }
}

fn fire(app: &Arc<App>, cmd: UiCommand) {
    let app = app.clone();
    let handle = RUNTIME.get().expect("runtime handle was not initialized").clone();
    handle.spawn(async move {
        app.send_command(cmd).await;
    });
}

fn spawn_event_pump(
    window: &AppWindow,
    app: Arc<App>,
    runtime: &'static tokio::runtime::Runtime,
    chats: SharedChats,
) {
    let weak = window.as_weak();
    runtime.spawn(async move {
        loop {
            let Some(event) = app.next_event().await else { break };
            let weak = weak.clone();
            let chats = chats.clone();
            let app = app.clone();
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = weak.upgrade() else { return };
                apply_event(&window, event, &chats, &app);
                // Any event can rebuild a row from a raw message and reset its date label.
                // Recompute separators once per event so only the first message of a day
                // carries one.
                reannotate_open_chat_dates(&window);
            });
        }
    });
}

fn request_anchor(window: &AppWindow) {
    let token = window.get_open_chat_capture_token() + 1;
    window.set_open_chat_capture_token(token);
}

fn saved_anchor(window: &AppWindow) -> Option<(i64, f32, bool)> {
    let chat_id = window.get_open_chat_id().parse::<i64>().ok()?;
    if let Some(saved) =
        STABLE_ANCHORS.with(|anchors| anchors.borrow().get(&chat_id).copied())
    {
        return Some(saved);
    }
    request_anchor(window);
    SCROLL_ANCHORS
        .with(|anchors| anchors.borrow().get(&chat_id).copied())
        .filter(|(_, _, id, _, _)| *id != 0)
        .map(|(_, _, id, offset, follow)| (id, offset, follow))
}

fn begin_restore(window: &AppWindow, message_id: i64, offset: f32) {
    if std::env::var_os("TG_TRACE_ANCHOR").is_some() {
        log::warn!("restore_request id={message_id} offset={offset:.1}");
    }
    window.set_open_chat_restore_offset(offset);
    window.set_open_chat_restore_message_id(message_id.to_string().into());
}

fn merge_full_window(
    window: &AppWindow,
    new_items: &[MessageItem],
    follow: bool,
    saved: Option<(i64, f32, bool)>,
    append: bool,
) -> bool {
    let model = window.get_open_chat_messages();
    let Some(vec_model) = model.as_any().downcast_ref::<VecModel<MessageItem>>() else {
        return false;
    };
    let old_len = vec_model.row_count();
    if old_len == 0 || new_items.is_empty() {
        return false;
    }
    let old_ids: HashSet<String> = (0..old_len)
        .filter_map(|i| vec_model.row_data(i))
        .map(|m| m.message_id.to_string())
        .collect();
    let old_first = (0..old_len)
        .filter_map(|i| vec_model.row_data(i))
        .find_map(|m| m.message_id.parse::<i64>().ok())
        .unwrap_or(0);
    let old_last = (0..old_len)
        .rev()
        .filter_map(|i| vec_model.row_data(i))
        .find_map(|m| m.message_id.parse::<i64>().ok())
        .unwrap_or(0);

    if append {
        let mut index = old_len;
        for item in new_items {
            let id = item.message_id.parse::<i64>().unwrap_or(0);
            if id <= old_last || old_ids.contains(item.message_id.as_str()) {
                continue;
            }
            vec_model.insert(index, item.clone());
            index += 1;
        }
    } else {
        let mut index = 0;
        for item in new_items {
            let id = item.message_id.parse::<i64>().unwrap_or(0);
            if id >= old_first {
                break;
            }
            if old_ids.contains(item.message_id.as_str()) {
                continue;
            }
            vec_model.insert(index, item.clone());
            index += 1;
        }
    }

    // Drop rows that are outside the new bounded window. Directional paging only trims the
    // far end, so the visible anchor stays in the model.
    let wanted: HashSet<String> = new_items
        .iter()
        .map(|m| m.message_id.to_string())
        .collect();
    while vec_model.row_count() > 0 {
        let last = vec_model.row_count() - 1;
        let keep = vec_model
            .row_data(last)
            .map(|m| wanted.contains(m.message_id.as_str()))
            .unwrap_or(false);
        if keep {
            break;
        }
        vec_model.remove(last);
    }
    while vec_model.row_count() > 0 {
        let keep = vec_model
            .row_data(0)
            .map(|m| wanted.contains(m.message_id.as_str()))
            .unwrap_or(false);
        if keep {
            break;
        }
        vec_model.remove(0);
    }

    if vec_model.row_count() != new_items.len() {
        return false;
    }
    let first_ok = vec_model
        .row_data(0)
        .map(|m| m.message_id == new_items[0].message_id)
        .unwrap_or(false);
    let last_ok = vec_model
        .row_data(new_items.len() - 1)
        .map(|m| m.message_id == new_items[new_items.len() - 1].message_id)
        .unwrap_or(false);
    if !first_ok || !last_ok {
        return false;
    }

    if follow {
        let token = window.get_open_chat_scroll_token() + 1;
        window.set_open_chat_scroll_token(token);
    } else if let Some((anchor_id, offset, _)) = saved {
        if (0..vec_model.row_count()).any(|i| {
            vec_model
                .row_data(i)
                .map(|m| m.message_id.parse::<i64>().ok() == Some(anchor_id))
                .unwrap_or(false)
        }) {
            begin_restore(window, anchor_id, offset);
        }
    }
    true
}

fn check_duplicate_message_ids(window: &AppWindow, where_: &str) {
    if std::env::var_os("TG_TRACE_ANCHOR").is_none() {
        return;
    }
    let mut seen = HashSet::new();
    let mut duplicates = 0usize;
    for item in window.get_open_chat_messages().iter() {
        if !seen.insert(item.message_id.to_string()) {
            duplicates += 1;
            log::warn!("duplicate message id {} after {where_}", item.message_id);
        }
    }
    if duplicates > 0 {
        log::warn!("model has {duplicates} duplicate rows after {where_}");
    }
}

fn reset_anchor_tracking(chat_id: i64, follow: bool) {
    // A stable snapshot describes the previous page/window. It must not survive a jump or a
    // window replacement, otherwise a later full-window load can restore a stale follow=true
    // and snap the user to the bottom (observed after a date jump a year back).
    STABLE_ANCHORS.with(|anchors| {
        anchors.borrow_mut().remove(&chat_id);
    });
    SCROLL_ANCHORS.with(|anchors| {
        anchors
            .borrow_mut()
            .insert(chat_id, (f32::MIN, i32::MAX, 0, f32::MIN, follow));
    });
}

fn apply_event(window: &AppWindow, event: CoreEvent, chats: &SharedChats, app: &Arc<App>) {
    match event {
        CoreEvent::AuthStepChanged(step) => apply_auth_step(window, step),
        CoreEvent::AuthError(message) => {
            window.set_status_message(message.into());
        }
        CoreEvent::SettingsLoaded {
            notifications_enabled,
            hide_muted_chats,
            theme_mode,
            archive_keep_forever,
            notification_sound,
            auto_download_media,
            unlimited_cache,
            cache_limit_mb,
            message_page_size,
        } => {
            window.set_notifications_enabled(notifications_enabled);
            window.set_notification_sound(notification_sound);
            window.set_auto_download_media(auto_download_media);
            window.set_unlimited_cache(unlimited_cache);
            window.set_cache_limit_mb(cache_limit_mb);
            window.set_message_page_size(message_page_size);
            platform::notifications::set_sound_enabled(notification_sound);
            window.set_hide_muted_chats(hide_muted_chats);
            window.set_archive_keep_forever(archive_keep_forever);
            chats.lock().unwrap().hide_muted = hide_muted_chats;
            apply_theme(window, theme_mode);
            refresh_chat_model(window, chats);
        }
        CoreEvent::ChatListLoading(loading) => {
            window.set_chats_loading(loading);
        }
        CoreEvent::ChatSearchResults { query, chats: list } => {
            if window.get_chat_search().to_string() != query {
                return; // a newer query is already in flight
            }
            let mut rows: Vec<ChatRow> = list.iter().map(to_chat_row).collect();
            let needle = query.trim().to_lowercase();
            {
                let state = chats.lock().unwrap();
                for local in &state.all {
                    if rows.iter().any(|r| r.chat_id == local.chat_id) {
                        continue;
                    }
                    if local.title.to_lowercase().contains(&needle)
                        || local.preview.to_lowercase().contains(&needle)
                    {
                        rows.push(local.clone());
                    }
                }
            }
            chats.lock().unwrap().search_results = Some(rows);
            refresh_chat_model(window, chats);
        }
        CoreEvent::ChatListLoaded(list) => {
            let rows: Vec<ChatRow> = list.iter().map(to_chat_row).collect();
            {
                let mut state = chats.lock().unwrap();
                let old = std::mem::take(&mut state.all);
                state.all = rows
                    .into_iter()
                    .map(|row| {
                        let previous = old.iter().find(|c| c.chat_id == row.chat_id);
                        merge_chat_row(previous, row)
                    })
                    .collect();
            }
            refresh_chat_model(window, chats);
            let token = window.get_chat_list_reset_token() + 1;
            window.set_chat_list_reset_token(token);

            if std::env::var("TG_LOAD_MORE").is_ok() {
                window.invoke_load_more_chats();
            }

            if let Ok(wanted) = std::env::var("TG_OPEN_CHAT_ON_START") {
                let chat_id = if wanted == "first" {
                    chats.lock().unwrap().all.first().map(|c| c.chat_id.to_string())
                } else {
                    Some(wanted)
                };
                if let Some(chat_id) = chat_id {
                    window.invoke_open_chat(chat_id.into());
                }
            }
        }
        CoreEvent::ChatAvatarReady { chat_id, image } => {
            let (row, search_active) = {
                let mut state = chats.lock().unwrap();
                let row = state
                    .all
                    .iter_mut()
                    .find(|c| c.chat_id == chat_id)
                    .map(|c| {
                        c.avatar = Some(image.clone());
                        c.clone()
                    });
                let search_active = if let Some(results) = &mut state.search_results {
                    for item in results.iter_mut().filter(|c| c.chat_id == chat_id) {
                        item.avatar = Some(image.clone());
                    }
                    true
                } else {
                    false
                };
                (row, search_active)
            };
            if search_active {
                refresh_chat_model(window, chats);
            } else if let Some(row) = row.clone() {
                replace_chat_row(window, &row_to_item(&row));
            }
            if window.get_forward_picker_visible() {
                if let Some(row) = &row {
                    let item = row_to_item(row);
                    let model = window.get_forward_items();
                    if let Some(vec_model) =
                        model.as_any().downcast_ref::<VecModel<ChatItem>>()
                    {
                        if let Some(idx) = (0..vec_model.row_count()).find(|&i| {
                            vec_model
                                .row_data(i)
                                .map(|c| c.chat_id == item.chat_id)
                                .unwrap_or(false)
                        }) {
                            vec_model.remove(idx);
                            vec_model.insert(idx, item);
                        }
                    }
                }
            }
            if window.get_open_chat_id().parse::<i64>() == Ok(chat_id) {
                window.set_open_chat_has_avatar(true);
                window.set_open_chat_avatar(to_slint_image(&image));
            }
        }
        CoreEvent::ProfileLoaded(profile) => {
            window.set_profile_loading(false);
            window.set_profile_title(profile.title.into());
            window.set_profile_subtitle(profile.subtitle.into());
            window.set_profile_username(profile.username.into());
            window.set_profile_bio(profile.bio.into());
            window.set_profile_id(profile.telegram_id.into());
            window.set_profile_phone(profile.phone.into());
            window.set_profile_members(profile.members_label.into());
            window.set_profile_online(profile.online_label.into());
            window.set_profile_kind(profile.kind_label.into());
            window.set_profile_user_id(
                profile.user_id.map(|id| id.to_string()).unwrap_or_default().into(),
            );
            window.set_profile_initial(profile.initial.into());
            // Keep the avatar we already have from the chat list if the profile download has
            // not finished yet, instead of blanking it to the letter fallback.
            if let Some(avatar) = &profile.avatar {
                window.set_profile_has_avatar(true);
                window.set_profile_avatar(to_slint_image(avatar));
            }
        }
        CoreEvent::FileProgress {
            file_id,
            downloaded,
            total,
            completed,
            active,
            path,
        } => {
            apply_file_progress(&window, file_id, downloaded, total, completed, active, &path);
        }
        CoreEvent::DownloadFinished { path } => {
            #[cfg(target_os = "windows")]
            {
                let _ = std::process::Command::new("explorer")
                    .arg(format!("/select,{path}"))
                    .spawn();
            }
            #[cfg(target_os = "linux")]
            {
                let _ = std::process::Command::new("xdg-open")
                    .arg(std::path::Path::new(&path).parent().unwrap_or(std::path::Path::new(".")))
                    .spawn();
            }
        }
        CoreEvent::MediaOpened {
            chat_id,
            message_id,
            path,
            kind,
        } => {
            if window.get_open_chat_id().parse::<i64>() == Ok(chat_id) {
                set_message_media_loading(window, message_id, false);
            }
            if kind == "photo" {
                if let Ok(image) = slint::Image::load_from_path(std::path::Path::new(&path)) {
                    window.set_viewer_message_id("".into());
                    window.set_viewer_image(image);
                    window.set_viewer_loading(false);
                    window.set_viewer_visible(true);
                }
            } else if kind == "document" {
                open_file_with_default_app(&path);
            } else if matches!(kind.as_str(), "voice" | "audio" | "video_note") {
                crate::platform::player::inline_start(
                    window,
                    &path,
                    chat_id,
                    message_id,
                    &kind,
                    "",
                );
            } else {
                crate::platform::player::inline_stop();
                crate::platform::player::open(window, &path, "", &kind);
            }
        }
        CoreEvent::ArchiveMediaReady { chat_id, message_id, path, kind } => {
            if matches!(kind.as_str(), "voice" | "audio" | "video_note") {
                crate::platform::player::inline_start(
                    window,
                    &path,
                    chat_id,
                    message_id,
                    &kind,
                    "",
                );
            } else {
                open_archive_path(window, &path, &kind);
            }
            if kind == "photo" {
                window.set_viewer_loading(false);
            }
        }
        CoreEvent::ArchiveMediaFailed { chat_id: _, message_id: _ } => {
            window.set_viewer_loading(false);
            window.set_status_message(
                "Full media is no longer available; showing the saved preview.".into(),
            );
        }
        CoreEvent::MediaOpenFailed { chat_id, message_id } => {
            if window.get_open_chat_id().parse::<i64>() == Ok(chat_id) {
                set_message_media_loading(window, message_id, false);
            }
            window.set_status_message("Could not download this media file.".into());
        }
        CoreEvent::MessageSearchResults { chat_id, query, messages } => {
            if window.get_open_chat_id().parse::<i64>() != Ok(chat_id)
                || window.get_chat_search_query().to_string() != query
            {
                return;
            }
            let chat_title = window.get_open_chat_title().to_string();
            let read_outbox = window
                .get_open_chat_read_outbox()
                .parse::<i64>()
                .unwrap_or(0);
            let is_channel = window.get_open_chat_is_channel();
            let auto_download = window.get_auto_download_media();
            let items: Vec<MessageItem> = messages
                .iter()
                .map(|m| to_message_item(m, &chat_title, read_outbox, is_channel, auto_download, false))
                .collect();
            window.set_chat_search_results(ModelRc::from(std::rc::Rc::new(VecModel::from(items))));
            window.set_chat_search_loading(false);
        }
        CoreEvent::MessageJumped { chat_id, messages, target_id } => {
            if window.get_open_chat_id().parse::<i64>() != Ok(chat_id) {
                return;
            }
            window.set_open_chat_window_at_live_end(false);
            let chat_title = window.get_open_chat_title().to_string();
            let read_outbox = window
                .get_open_chat_read_outbox()
                .parse::<i64>()
                .unwrap_or(0);
            let is_channel = window.get_open_chat_is_channel();
            let auto_download = window.get_auto_download_media();
            let mut items: Vec<MessageItem> = messages
                .iter()
                .map(|m| to_message_item(m, &chat_title, read_outbox, is_channel, auto_download, true))
                .collect();
            annotate_dates(&mut items);
            let restore_offset = RESTORE_ANCHOR.with(|pending| {
                let mut pending = pending.borrow_mut();
                if let Some((pending_chat, pending_id, offset)) = *pending {
                    if pending_chat == chat_id && pending_id == target_id {
                        *pending = None;
                        Some(offset)
                    } else {
                        None
                    }
                } else {
                    None
                }
            });
            let offset = restore_offset.unwrap_or(40.0);
            reset_anchor_tracking(chat_id, false);
            // Start the measured restore before the model swap so the first layout pass
            // already has the target row and there is no flash at the top of the window.
            begin_restore(window, target_id, offset);
            window.set_open_chat_messages(ModelRc::from(std::rc::Rc::new(VecModel::from(items))));
            window.set_chat_follow_bottom(false);
            window.set_chat_search_loading(false);
            check_duplicate_message_ids(window, "message jump");
        }
        CoreEvent::MessageReactionUpdated { chat_id, message } => {
            if window.get_open_chat_id().parse::<i64>() != Ok(chat_id) {
                return;
            }
            let chat_title = window.get_open_chat_title().to_string();
            let read_outbox = window
                .get_open_chat_read_outbox()
                .parse::<i64>()
                .unwrap_or(0);
            let mut item = to_message_item(
                &message,
                &chat_title,
                read_outbox,
                window.get_open_chat_is_channel(),
                window.get_auto_download_media(),
                true,
            );
            // A reaction rebuilds one row in place; keep the date separator only if this row
            // is still the first one of its day.
            if let Some(model) = window.get_open_chat_messages()
                .as_any()
                .downcast_ref::<VecModel<MessageItem>>()
            {
                if let Some(idx) = find_message_row(model, message.id) {
                    if idx > 0 {
                        if let Some(prev) = model.row_data(idx - 1) {
                            if prev.date_key == item.date_key {
                                item.date_label = slint::SharedString::default();
                            }
                        }
                    }
                }
            }
            let model = window.get_open_chat_messages();
            if let Some(vec_model) = model.as_any().downcast_ref::<VecModel<MessageItem>>() {
                if let Some(idx) = (0..vec_model.row_count()).find(|&i| {
                    vec_model
                        .row_data(i)
                        .map(|m| m.message_id == item.message_id)
                        .unwrap_or(false)
                }) {
                    if let Some(existing) = vec_model.row_data(idx) {
                        preserve_loaded_photo(&mut item, &existing);
                    }
                    // Rebuild the row so Slint doesn't keep the old image texture when the
                    // reaction line changes the bubble's height.
                    vec_model.remove(idx);
                    vec_model.insert(idx, item);
                }
            }
        }
        CoreEvent::Forwarded { to_chat_id, count } => {
            let title = chats
                .lock()
                .unwrap()
                .all
                .iter()
                .find(|c| c.chat_id == to_chat_id)
                .map(|c| c.title.clone())
                .unwrap_or_else(|| "chat".to_string());
            window.set_forward_picker_visible(false);
            window.set_forward_message_id("".into());
            window.set_status_message(format!("Forwarded {count} message(s) to {title}").into());
        }
        CoreEvent::ForwardTargets { query, chats: results } => {
            if !window.get_forward_picker_visible()
                || window.get_forward_query().to_string() != query
            {
                return;
            }
            let items: Vec<ChatItem> = results
                .iter()
                .map(|c| row_to_item(&to_chat_row(c)))
                .collect();
            window.set_forward_items(ModelRc::from(std::rc::Rc::new(VecModel::from(items))));
        }
        CoreEvent::Info(message) => {
            window.set_status_message(message.into());
        }
        CoreEvent::SessionsLoaded(sessions) => {
            let items: Vec<SessionItem> = sessions
                .iter()
                .map(|s| SessionItem {
                    session_id: s.id.to_string().into(),
                    device: s.device.clone().into(),
                    location: s.location.clone().into(),
                    last_active: s.last_active.clone().into(),
                    is_current: s.is_current,
                })
                .collect();
            window.set_sessions_items(ModelRc::from(std::rc::Rc::new(VecModel::from(items))));
            window.set_sessions_loading(false);
        }
        CoreEvent::ProfileMediaLoaded { tab: _, items } => {
            window.set_profile_media_loading(false);
            let rows: Vec<ProfileMediaRow> = items
                .into_iter()
                .map(|item| ProfileMediaRow {
                    title: item.title.into(),
                    subtitle: item.subtitle.into(),
                    kind: item.kind.into(),
                })
                .collect();
            window.set_profile_media_items(ModelRc::from(std::rc::Rc::new(VecModel::from(rows))));
        }
        CoreEvent::ProfileChatsLoaded { items } => {
            window.set_profile_chat_loading(false);
            let rows: Vec<ProfileChatRow> = items
                .into_iter()
                .map(|item| ProfileChatRow {
                    chat_id: item.chat_id.to_string().into(),
                    title: item.title.into(),
                    subtitle: item.subtitle.into(),
                    initial: item.initial.into(),
                })
                .collect();
            window.set_profile_chat_items(ModelRc::from(std::rc::Rc::new(VecModel::from(rows))));
        }
        CoreEvent::ArchiveLoaded(entries) => {
            let items: Vec<ArchivedItem> = entries
                .iter()
                .map(|e| {
                    // The SQLite preview is the 20px minithumbnail for older rows. The ~320px
                    // thumbnail cache is written as soon as the chat was opened, so prefer it
                    // here: the archive list gets a sharp image immediately, without spawning
                    // any TDLib work.
                    let thumb_path = platform::files::thumb_cache_dir()
                        .join(format!("{}_{}.png", e.chat_id, e.message_id));
                    let thumb = if thumb_path.is_file() {
                        slint::Image::load_from_path(&thumb_path).ok()
                    } else {
                        None
                    };
                    let (photo, has_photo, media_aspect) = match thumb {
                        Some(image) => {
                            let aspect = image::image_dimensions(&thumb_path)
                                .ok()
                                .filter(|(w, _)| *w > 0)
                                .map(|(w, h)| h as f32 / w as f32)
                                .unwrap_or(0.0);
                            (image, true, aspect)
                        }
                        None => {
                            let aspect = if e.media_width > 0 {
                                e.media_height as f32 / e.media_width as f32
                            } else {
                                0.0
                            };
                            (
                                e.image.as_ref().map(to_slint_image).unwrap_or_default(),
                                e.image.is_some(),
                                aspect,
                            )
                        }
                    };
                    ArchivedItem {
                        chat_id: e.chat_id.to_string().into(),
                        message_id: e.message_id.to_string().into(),
                        chat_title: e.chat_title.clone().into(),
                        sender_name: e.sender_name.clone().into(),
                        text: e.text.clone().into(),
                        time_label: platform::timefmt::message_time(e.date).into(),
                        has_photo,
                        photo,
                        media_path: e.media_path.clone().unwrap_or_default().into(),
                        media_kind: e.media_kind.clone().into(),
                        media_file_id: e.media_file_id.unwrap_or(0),
                        media_aspect,
                    }
                })
                .collect();
            window.set_archive_items(ModelRc::from(std::rc::Rc::new(VecModel::from(items))));
            window.set_archive_loading(false);
        }
        CoreEvent::ChatUpdated(chat) => {
            let previous = chats
                .lock()
                .unwrap()
                .all
                .iter()
                .find(|c| c.chat_id == chat.id)
                .cloned();
            let row = merge_chat_row(previous.as_ref(), to_chat_row(&chat));
            let is_open = window.get_open_chat_id().parse::<i64>() == Ok(chat.id);
            let known = chats
                .lock()
                .unwrap()
                .all
                .iter()
                .any(|c| c.chat_id == row.chat_id);
            if !known && !is_open {
                // The list is lazy: don't let background updates silently grow it back to "all
                // chats". Unknown chats will appear when the user scrolls that far.
                return;
            }
            let (filtered, moved, search_active) = {
                let mut state = chats.lock().unwrap();
                let search_active = state.search_results.is_some();
                let old = state.all.iter().find(|c| c.chat_id == row.chat_id).cloned();
                let moved = old
                    .as_ref()
                    .map(|o| o.last_message_date < row.last_message_date || o.is_pinned != row.is_pinned)
                    .unwrap_or(true);

                if !moved && old.is_some() {
                    if let Some(existing) = state.all.iter_mut().find(|c| c.chat_id == row.chat_id) {
                        *existing = row.clone();
                    }
                } else {
                    state.all.retain(|c| c.chat_id != row.chat_id);
                    let insert_at = if row.is_pinned {
                        0
                    } else {
                        state.all.iter().take_while(|c| c.is_pinned).count()
                    };
                    let len = state.all.len();
                    state.all.insert(insert_at.min(len), row.clone());
                }
                (!state.filter.trim().is_empty(), moved, search_active)
            };

            if search_active {
                // Update the matching search-result row too (unread badge, preview, pin state).
                let changed = {
                    let mut state = chats.lock().unwrap();
                    if let Some(results) = &mut state.search_results {
                        if let Some(existing) = results.iter_mut().find(|c| c.chat_id == row.chat_id) {
                            *existing = row.clone();
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                };
                if changed {
                    refresh_chat_model(window, chats);
                }
            } else if filtered {
                refresh_chat_model(window, chats);
            } else {
                let item = row_to_item(&row);
                if moved {
                    move_chat_row(window, &item);
                } else {
                    update_chat_row(window, &item);
                }
            }

            if window.get_open_chat_id().parse::<i64>() == Ok(chat.id) {
                // Shared chats are opened from the profile before they exist in the lazy
                // chat list; the fetched summary must also fill the open-chat header.
                if !chat.title.is_empty() {
                    window.set_open_chat_title(chat.title.clone().into());
                    let initial = chat
                        .title
                        .chars()
                        .next()
                        .map(|c| c.to_uppercase().collect::<String>())
                        .unwrap_or_default();
                    window.set_open_chat_initial(initial.into());
                }
                window.set_open_chat_has_avatar(chat.avatar.is_some());
                window.set_open_chat_avatar(
                    chat.avatar.as_ref().map(to_slint_image).unwrap_or_default(),
                );
                window.set_open_chat_read_outbox(chat.last_read_outbox_message_id.to_string().into());
                window.set_open_chat_can_send(chat.can_send);
                window.set_open_chat_can_send_media(chat.can_send_media);
                if window.get_profile_visible() {
                    window.set_profile_is_pinned(chat.is_pinned);
                }
                apply_read_state(window, chat.last_read_outbox_message_id);
            }
        }
        CoreEvent::ChatListAppended(list) => {
            let rows: Vec<ChatRow> = list.iter().map(to_chat_row).collect();
            let (filtered, search_active) = {
                let mut state = chats.lock().unwrap();
                state.all.extend(rows.clone());
                (
                    !state.filter.trim().is_empty() || state.hide_muted,
                    state.search_results.is_some(),
                )
            };
            if search_active {
                return;
            }
            if filtered {
                refresh_chat_model(window, chats);
            } else {
                let model = window.get_chats();
                if let Some(vec_model) = model.as_any().downcast_ref::<VecModel<ChatItem>>() {
                    for row in &rows {
                        vec_model.push(row_to_item(row));
                    }
                }
            }
        }
        CoreEvent::MessagesLoaded { chat_id, messages, is_initial_page, full_window, at_live_end } => {
            if window.get_open_chat_id().parse::<i64>() != Ok(chat_id) {
                return;
            }
            window.set_open_chat_window_at_live_end(at_live_end);
            let chat_title = window.get_open_chat_title().to_string();
            let read_outbox = window
                .get_open_chat_read_outbox()
                .parse::<i64>()
                .unwrap_or(0);
            let is_channel = window.get_open_chat_is_channel();
            let len = messages.len();
            let mut new_items: Vec<MessageItem> = messages
                .iter()
                .enumerate()
                .map(|(i, m)| {
                    let visible = i + 12 >= len;
                    to_message_item(
                        m,
                        &chat_title,
                        read_outbox,
                        is_channel,
                        window.get_auto_download_media(),
                        visible,
                    )
                })
                .collect();
            annotate_dates(&mut new_items);

            if full_window {
                // Page events carry the whole bounded window. Apply a directional delta to
                // the Slint model instead of replacing it: rebuilding all 160 rows on every
                // page was what made mouse paging visibly jump and repaint.
                let saved = saved_anchor(window);
                let current_follow = window.get_chat_follow_bottom();
                let follow = if is_initial_page {
                    saved.map_or(true, |(_, _, follow)| follow)
                } else {
                    // Paging older/newer must never resurrect a follow flag saved before a
                    // date/message jump. The live viewport is authoritative while the chat is
                    // open.
                    current_follow
                };

                if !is_initial_page && !new_items.is_empty() {
                    let model = window.get_open_chat_messages();
                    let old_len = model.row_count();
                    if old_len > 0 {
                        let old_first = (0..old_len)
                            .filter_map(|i| model.row_data(i))
                            .find_map(|m| m.message_id.parse::<i64>().ok())
                            .unwrap_or(0);
                        let old_last = (0..old_len)
                            .rev()
                            .filter_map(|i| model.row_data(i))
                            .find_map(|m| m.message_id.parse::<i64>().ok())
                            .unwrap_or(0);
                        let new_first = new_items[0]
                            .message_id
                            .parse::<i64>()
                            .unwrap_or(0);
                        let new_last = new_items[new_items.len() - 1]
                            .message_id
                            .parse::<i64>()
                            .unwrap_or(0);
                        let prepend = new_first < old_first && new_last <= old_last;
                        let append = new_last > old_last && new_first >= old_first;
                        if (prepend || append)
                            && merge_full_window(window, &new_items, follow, saved, append)
                        {
                            log::debug!(
                                "merged window chat={chat_id} append={append} rows={}",
                                new_items.len()
                            );
                            window.set_messages_loading(false);
                            reset_anchor_tracking(chat_id, follow);
                            check_duplicate_message_ids(window, "merged window");
                            return;
                        }
                    }
                }

                if is_initial_page || !follow {
                    log::debug!(
                        "full window chat={chat_id} initial={is_initial_page} current_follow={current_follow} saved={saved:?} rows={}",
                        new_items.len()
                    );
                }
                let saved_in_window = saved.filter(|(id, _, _)| {
                    new_items
                        .iter()
                        .any(|m| m.message_id.parse::<i64>().ok() == Some(*id))
                });
                let mut jump_anchor = None;
                reset_anchor_tracking(chat_id, follow);
                if follow {
                    window.set_chat_follow_bottom(true);
                } else if let Some((anchor_id, offset, _)) = saved_in_window {
                    window.set_chat_follow_bottom(false);
                    begin_restore(window, anchor_id, offset);
                } else if is_initial_page {
                    if let Some((anchor_id, offset, _)) = saved {
                        window.set_chat_follow_bottom(false);
                        jump_anchor = Some((anchor_id, offset));
                    }
                }
                let photo = new_items
                    .iter()
                    .find(|m| m.has_photo && m.photo_file_id != 0)
                    .map(|m| (m.message_id.clone(), m.photo_file_id));
                window.set_open_chat_messages(ModelRc::from(std::rc::Rc::new(VecModel::from(new_items))));
                window.set_messages_loading(false);
                check_duplicate_message_ids(window, "full window");
                if let Some((anchor_id, offset)) = jump_anchor {
                    RESTORE_ANCHOR.with(|pending| {
                        *pending.borrow_mut() = Some((chat_id, anchor_id, offset));
                    });
                    fire(&app, UiCommand::JumpToMessage { chat_id, message_id: anchor_id });
                } else if follow {
                    let token = window.get_open_chat_scroll_token() + 1;
                    window.set_open_chat_scroll_token(token);
                }
                if is_initial_page && std::env::var("TG_OPEN_FIRST_PHOTO").is_ok() {
                    if let Some((message_id, file_id)) = photo {
                        window.invoke_image_clicked(message_id, file_id);
                    }
                }
                if is_initial_page && std::env::var("TG_OPEN_PROFILE").is_ok() {
                    window.invoke_profile_clicked();
                }
                return;
            }

            let model = window.get_open_chat_messages();

            if is_initial_page {
                let photo = new_items
                    .iter()
                    .find(|m| m.has_photo && m.photo_file_id != 0)
                    .map(|m| (m.message_id.clone(), m.photo_file_id));
                let saved = STABLE_ANCHORS
                    .with(|anchors| anchors.borrow().get(&chat_id).copied())
                    .map(|(id, offset, follow)| (f32::MIN, i32::MAX, id, offset, follow))
                    .or_else(|| {
                        SCROLL_ANCHORS.with(|anchors| anchors.borrow().get(&chat_id).copied())
                    })
                    .filter(|(_, _, id, _, _)| *id != 0);
                let follow = saved.map_or(true, |(_, _, _, _, follow)| follow);
                reset_anchor_tracking(chat_id, follow);

                let mut jump_anchor = None;
                if follow {
                    window.set_chat_follow_bottom(true);
                } else if let Some((_, _, anchor_id, offset, _)) = saved {
                    window.set_chat_follow_bottom(false);
                    if new_items
                        .iter()
                        .any(|m| m.message_id.parse::<i64>().ok() == Some(anchor_id))
                    {
                        begin_restore(window, anchor_id, offset);
                    } else {
                        jump_anchor = Some((anchor_id, offset));
                    }
                }
                window.set_open_chat_messages(ModelRc::from(std::rc::Rc::new(VecModel::from(new_items))));
                window.set_messages_loading(false);
                check_duplicate_message_ids(window, "initial page");
                if let Some((anchor_id, offset)) = jump_anchor {
                    RESTORE_ANCHOR.with(|pending| {
                        *pending.borrow_mut() = Some((chat_id, anchor_id, offset));
                    });
                    fire(&app, UiCommand::JumpToMessage { chat_id, message_id: anchor_id });
                } else if follow {
                    let token = window.get_open_chat_scroll_token() + 1;
                    window.set_open_chat_scroll_token(token);
                }
                if std::env::var("TG_OPEN_FIRST_PHOTO").is_ok() {
                    if let Some((message_id, file_id)) = photo {
                        window.invoke_image_clicked(message_id, file_id);
                    }
                }
                if std::env::var("TG_OPEN_PROFILE").is_ok() {
                    window.invoke_profile_clicked();
                }
            } else if let Some(vec_model) = model.as_any().downcast_ref::<VecModel<MessageItem>>() {
                // Legacy page-delta path (no core event sets full_window=false now).
                if let Some((anchor_id, offset, _)) = saved_anchor(window) {
                    begin_restore(window, anchor_id, offset);
                }
                let existing: std::collections::HashSet<String> = (0..vec_model.row_count())
                    .filter_map(|i| vec_model.row_data(i))
                    .map(|m| m.message_id.to_string())
                    .collect();
                for (i, item) in new_items
                    .into_iter()
                    .filter(|m| !existing.contains(m.message_id.as_str()))
                    .enumerate()
                {
                    vec_model.insert(i, item);
                }
                check_duplicate_message_ids(window, "older page");
            }
        }
        CoreEvent::ArchivedMessages { chat_id, messages } => {
            if window.get_open_chat_id().parse::<i64>() != Ok(chat_id) {
                return;
            }
            let chat_title = window.get_open_chat_title().to_string();
            let read_outbox = window
                .get_open_chat_read_outbox()
                .parse::<i64>()
                .unwrap_or(0);
            let is_channel = window.get_open_chat_is_channel();
            let model = window.get_open_chat_messages();
            let mut items: Vec<MessageItem> = (0..model.row_count())
                .filter_map(|i| model.row_data(i))
                .collect();
            let existing: std::collections::HashSet<String> =
                items.iter().map(|item| item.message_id.to_string()).collect();
            let mut added = false;
            for message in messages {
                let id = message.id.to_string();
                if existing.contains(&id) {
                    continue;
                }
                items.push(to_message_item(
                    &message,
                    &chat_title,
                    read_outbox,
                    is_channel,
                    window.get_auto_download_media(),
                    true,
                ));
                added = true;
            }
            if !added {
                return;
            }
            items.sort_by_key(|item| item.message_id.parse::<i64>().unwrap_or(0));
            annotate_dates(&mut items);
            if items.len() > crate::core::state::MAX_OPEN_MESSAGES {
                items.truncate(crate::core::state::MAX_OPEN_MESSAGES);
            }
            if let Some((anchor_id, offset, _)) = saved_anchor(window) {
                if items
                    .iter()
                    .any(|m| m.message_id.parse::<i64>().ok() == Some(anchor_id))
                {
                    begin_restore(window, anchor_id, offset);
                }
            }
            window.set_open_chat_messages(ModelRc::from(std::rc::Rc::new(VecModel::from(items))));
            check_duplicate_message_ids(window, "archive merge");
        }
        CoreEvent::MessagesAppended { chat_id, messages } => {
            if window.get_open_chat_id().parse::<i64>() != Ok(chat_id) {
                return;
            }
            let chat_title = window.get_open_chat_title().to_string();
            let read_outbox = window
                .get_open_chat_read_outbox()
                .parse::<i64>()
                .unwrap_or(0);
            let model = window.get_open_chat_messages();
            if let Some(vec_model) = model.as_any().downcast_ref::<VecModel<MessageItem>>() {
                let mut items: Vec<MessageItem> = messages
                    .iter()
                    .map(|m| {
                        to_message_item(
                            m,
                            &chat_title,
                            read_outbox,
                            window.get_open_chat_is_channel(),
                            window.get_auto_download_media(),
                            true,
                        )
                    })
                    .collect();
                annotate_dates(&mut items);
                let follow = window.get_chat_follow_bottom();
                if !follow {
                    if let Some((anchor_id, offset, _)) = saved_anchor(window) {
                        begin_restore(window, anchor_id, offset);
                    }
                }
                let existing: std::collections::HashSet<String> = (0..vec_model.row_count())
                    .filter_map(|i| vec_model.row_data(i))
                    .map(|m| m.message_id.to_string())
                    .collect();
                items.retain(|m| !existing.contains(m.message_id.as_str()));
                if items.is_empty() {
                    return;
                }
                let start = vec_model.row_count();
                let added = items.len();
                for (i, item) in items.into_iter().enumerate() {
                    vec_model.insert(start + i, item);
                }
                let count = start + added;
                if count > crate::core::state::MAX_OPEN_MESSAGES {
                    let excess = count - crate::core::state::MAX_OPEN_MESSAGES;
                    for _ in 0..excess {
                        if vec_model.row_count() > 0 {
                            vec_model.remove(0);
                        }
                    }
                }
                if follow {
                    let token = window.get_open_chat_scroll_token() + 1;
                    window.set_open_chat_scroll_token(token);
                }
                check_duplicate_message_ids(window, "newer page");
            }
        }
        CoreEvent::NewMessage { message, notify } => {
            let is_open = window.get_open_chat_id().parse::<i64>() == Ok(message.chat_id);
            if is_open {
                let chat_title = window.get_open_chat_title().to_string();
                let read_outbox = window.get_open_chat_read_outbox().parse::<i64>().unwrap_or(0);
                let model = window.get_open_chat_messages();
                if let Some(vec_model) = model.as_any().downcast_ref::<VecModel<MessageItem>>() {
                    let follow = window.get_chat_follow_bottom();
                    let mut item = to_message_item(
                        &message,
                        &chat_title,
                        read_outbox,
                        window.get_open_chat_is_channel(),
                        window.get_auto_download_media(),
                        true,
                    );
                    if let Some(idx) = find_message_row(vec_model, message.id) {
                        if let Some(existing) = vec_model.row_data(idx) {
                            preserve_reply_fields(&mut item, &existing);
                        }
                        vec_model.set_row_data(idx, item);
                    } else if window.get_open_chat_window_at_live_end() {
                        let last_row = vec_model.row_data(vec_model.row_count().saturating_sub(1));
                        if last_row.map(|last| last.date_key == item.date_key).unwrap_or(false) {
                            item.date_label = slint::SharedString::default();
                        }
                        if !follow {
                            if let Some((anchor_id, offset, _)) = saved_anchor(window) {
                                begin_restore(window, anchor_id, offset);
                            }
                        }
                        item.reveal = false;
                        vec_model.push(item);
                        let count = vec_model.row_count();
                        let limit = if follow {
                            crate::core::state::MAX_OPEN_MESSAGES
                        } else {
                            crate::core::state::MAX_OPEN_MESSAGES * 2
                        };
                        if count > limit {
                            let excess = count - limit;
                            for _ in 0..excess {
                                if vec_model.row_count() > 0 {
                                    vec_model.remove(0);
                                }
                            }
                        }
                        reannotate_model_dates(vec_model);
                        reveal_message_later(&window, message.chat_id, message.id);
                        check_duplicate_message_ids(window, "new message");
                    }
                }
                // Strict follow rule: only a user who was already at the bottom follows a
                // newly arrived message. Sending while reading history must not yank the view.
                if window.get_chat_follow_bottom() {
                    let token = window.get_open_chat_scroll_token() + 1;
                    window.set_open_chat_scroll_token(token);
                }
            }

            if notify && !is_open {
                let chat_title = window
                    .get_chats()
                    .iter()
                    .find(|c| c.chat_id.as_str().parse::<i64>().ok() == Some(message.chat_id))
                    .map(|c| c.title.to_string())
                    .unwrap_or_else(|| message.sender_name.clone());
                platform::notifications::notify(
                    &chat_title,
                    if message.text.is_empty() { "New message" } else { &message.text },
                );
            }
        }
        CoreEvent::MessageSent { chat_id, old_message_id, message, failed } => {
            if window.get_open_chat_id().parse::<i64>() != Ok(chat_id) {
                return;
            }
            let chat_title = window.get_open_chat_title().to_string();
            let read_outbox = window.get_open_chat_read_outbox().parse::<i64>().unwrap_or(0);
            let mut item = to_message_item(
                &message,
                &chat_title,
                read_outbox,
                window.get_open_chat_is_channel(),
                window.get_auto_download_media(),
                true,
            );
            let model = window.get_open_chat_messages();
            if let Some(vec_model) = model.as_any().downcast_ref::<VecModel<MessageItem>>() {
                let idx = find_message_row(vec_model, old_message_id)
                    .or_else(|| find_message_row(vec_model, message.id));
                if let Some(idx) = idx {
                    if let Some(existing) = vec_model.row_data(idx) {
                        preserve_reply_fields(&mut item, &existing);
                        preserve_loaded_photo(&mut item, &existing);
                    }
                    vec_model.set_row_data(idx, item);
                } else if !failed {
                    item.reveal = false;
                    vec_model.push(item);
                    reveal_message_later(&window, chat_id, message.id);
                }
            }
        }
        CoreEvent::MessageSenderResolved { chat_id, message_id, sender_name } => {
            if window.get_open_chat_id().parse::<i64>() != Ok(chat_id) {
                return;
            }
            let chat_title = window.get_open_chat_title().to_string();
            let numeric = sender_name
                .chars()
                .all(|c| c.is_ascii_digit() || c == '-');
            let name = if sender_name == chat_title || numeric {
                String::new()
            } else {
                sender_name
            };
            let model = window.get_open_chat_messages();
            if let Some(vec_model) = model.as_any().downcast_ref::<VecModel<MessageItem>>() {
                if let Some(idx) = find_message_row(vec_model, message_id) {
                    if let Some(mut item) = vec_model.row_data(idx) {
                        if !item.is_outgoing && item.sender_name.as_str() != name {
                            item.sender_name = name.into();
                            vec_model.set_row_data(idx, item);
                        }
                    }
                }
            }
        }
        CoreEvent::MessageSendersResolved { chat_id, names } => {
            if window.get_open_chat_id().parse::<i64>() != Ok(chat_id) {
                return;
            }
            let chat_title = window.get_open_chat_title().to_string();
            let names: HashMap<i64, String> = names
                .into_iter()
                .filter(|(_, name)| {
                    !name.is_empty()
                        && name != &chat_title
                        && !name.chars().all(|c| c.is_ascii_digit() || c == '-')
                })
                .collect();
            if names.is_empty() {
                return;
            }
            let model = window.get_open_chat_messages();
            if let Some(vec_model) = model.as_any().downcast_ref::<VecModel<MessageItem>>() {
                let mut changed = false;
                for idx in 0..vec_model.row_count() {
                    let Some(mut item) = vec_model.row_data(idx) else { continue };
                    if item.is_outgoing {
                        continue;
                    }
                    let Ok(id) = item.message_id.parse::<i64>() else { continue };
                    let Some(name) = names.get(&id) else { continue };
                    if item.sender_name.as_str() == name {
                        continue;
                    }
                    item.sender_name = name.as_str().into();
                    vec_model.set_row_data(idx, item);
                    changed = true;
                }
                let _ = changed;
            }
        }
        CoreEvent::MessageEdited { chat_id, message_id, text } => {
            if window.get_open_chat_id().parse::<i64>() != Ok(chat_id) {
                return;
            }
            let model = window.get_open_chat_messages();
            if let Some(vec_model) = model.as_any().downcast_ref::<VecModel<MessageItem>>() {
                if let Some(idx) = find_message_row(vec_model, message_id) {
                    if let Some(mut item) = vec_model.row_data(idx) {
                        item.text = text.into();
                        vec_model.set_row_data(idx, item);
                    }
                }
            }
        }
        CoreEvent::MessageViews { chat_id, message_id, views } => {
            if window.get_open_chat_id().parse::<i64>() != Ok(chat_id) {
                return;
            }
            let model = window.get_open_chat_messages();
            if let Some(vec_model) = model.as_any().downcast_ref::<VecModel<MessageItem>>() {
                if let Some(idx) = find_message_row(vec_model, message_id) {
                    if let Some(mut item) = vec_model.row_data(idx) {
                        item.views_label = format_views(views).into();
                        vec_model.set_row_data(idx, item);
                    }
                }
            }
        }
        CoreEvent::MessageRemoved { chat_id, message_id } => {
            if window.get_open_chat_id().parse::<i64>() != Ok(chat_id) {
                return;
            }
            let model = window.get_open_chat_messages();
            if let Some(vec_model) = model.as_any().downcast_ref::<VecModel<MessageItem>>() {
                if let Some(idx) = find_message_row(vec_model, message_id) {
                    // Keep a tombstone in the conversation instead of making the message
                    // vanish. The archive screen keeps the full deleted entry as well.
                    if let Some(mut item) = vec_model.row_data(idx) {
                        item.is_deleted = true;
                        vec_model.set_row_data(idx, item);
                    }
                }
            }
        }
        CoreEvent::PinnedMessage { chat_id, message_id, preview } => {
            if window.get_open_chat_id().parse::<i64>() == Ok(chat_id) {
                window.set_open_chat_pinned_id(message_id.to_string().into());
                window.set_open_chat_pinned_preview(preview.into());
            }
        }
        CoreEvent::PinnedList { chat_id, items } => {
            if window.get_open_chat_id().parse::<i64>() != Ok(chat_id) {
                return;
            }
            if items.is_empty() {
                *PINNED_STATE.lock().unwrap() = (chat_id, Vec::new(), 0);
                window.set_open_chat_pinned_id("".into());
                window.set_open_chat_pinned_preview("".into());
                window.set_open_chat_pinned_index(0);
                window.set_open_chat_pinned_total(0);
                return;
            }
            let total = items.len() as i32;
            let (message_id, preview) = items[0].clone();
            *PINNED_STATE.lock().unwrap() = (chat_id, items, 0);
            window.set_open_chat_pinned_id(message_id.to_string().into());
            window.set_open_chat_pinned_preview(preview.into());
            window.set_open_chat_pinned_index(1);
            window.set_open_chat_pinned_total(total);
        }
        CoreEvent::ChatCanSend { chat_id, can_send, can_send_media } => {
            if window.get_open_chat_id().parse::<i64>() == Ok(chat_id) {
                window.set_open_chat_can_send(can_send);
                window.set_open_chat_can_send_media(can_send_media);
            }
        }
        CoreEvent::ChatStatus { chat_id, text } => {
            if window.get_open_chat_id().parse::<i64>() == Ok(chat_id) {
                window.set_open_chat_status(text.into());
            }
        }
        CoreEvent::ChatAction { chat_id, text } => {
            // Typing is shown in the chat-list preview as well as the open-chat subtitle.
            let typing_row = {
                let state = chats.lock().unwrap();
                state.all.iter().find(|c| c.chat_id == chat_id).cloned()
            };
            if let Some(mut row) = typing_row {
                if !text.is_empty() {
                    row.preview = text.clone();
                }
                update_chat_row(window, &row_to_item(&row));
            }
            if window.get_open_chat_id().parse::<i64>() == Ok(chat_id) {
                window.set_open_chat_status(text.clone().into());
                if !text.is_empty() {
                    // TDLib doesn't reliably send chatActionCancel; clear the "typing..." hint
                    // after a few seconds and restore the last message preview.
                    let gen = STATUS_GEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    let weak = window.as_weak();
                    let app = app.clone();
                    let chats = chats.clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(std::time::Duration::from_secs(6));
                        if STATUS_GEN.load(std::sync::atomic::Ordering::SeqCst) != gen {
                            return;
                        }
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(window) = weak.upgrade() {
                                if window.get_open_chat_status().as_str() == text {
                                    window.set_open_chat_status("".into());
                                }
                                refresh_chat_row_from_state(&window, &chats, chat_id);
                                fire(&app, UiCommand::RequestChatStatus(chat_id));
                            }
                        });
                    });
                } else {
                    refresh_chat_row_from_state(window, chats, chat_id);
                }
            } else if text.is_empty() {
                refresh_chat_row_from_state(window, chats, chat_id);
            }
        }
        CoreEvent::CustomEmojiReady { custom_emoji_id, image } => {
            remember_custom_emoji(custom_emoji_id, &image);
            let wanted = custom_emoji_id.to_string();
            let model = window.get_open_chat_messages();
            if let Some(vec_model) = model.as_any().downcast_ref::<VecModel<MessageItem>>() {
                let mut updated = Vec::new();
                for idx in 0..vec_model.row_count() {
                    let Some(mut item) = vec_model.row_data(idx) else { continue };
                    if !item.custom_emoji_only
                        || !(1..=3).contains(&item.custom_emoji_ids.row_count())
                        || !item.custom_emoji_ids.iter().any(|id| id.as_str() == wanted.as_str())
                    {
                        continue;
                    }
                    let all_ready = item
                        .custom_emoji_ids
                        .iter()
                        .filter_map(|id| id.parse::<i64>().ok())
                        .take(3)
                        .all(|id| cached_custom_emoji(id).is_some());
                    if !all_ready {
                        continue;
                    }
                    apply_big_emoji(&mut item);
                    if item.is_big_emoji {
                        updated.push((idx, item));
                    }
                }
                // Rebuild changed rows: Slint keeps the previous texture when only an image
                // property changes, same as the photo-preview path above.
                for (idx, item) in updated.into_iter().rev() {
                    vec_model.remove(idx);
                    vec_model.insert(idx, item);
                }
            }
        }
        CoreEvent::MessagePhotoReady { chat_id, message_id, image } => {
            THUMB_REQUESTS.with(|set| { set.borrow_mut().remove(&(chat_id, message_id)); });
            remember_message_photo(chat_id, message_id, &image);
            if window.get_open_chat_id().parse::<i64>() != Ok(chat_id) {
                return;
            }
            // If the viewer was opened from a click that beat the thumbnail download, upgrade
            // the visible preview as soon as the sharp 320px version arrives.
            if window.get_viewer_visible()
                && window.get_viewer_loading()
                && window.get_viewer_message_id().to_string() == message_id.to_string()
            {
                window.set_viewer_image(to_slint_image(&image));
            }
            let model = window.get_open_chat_messages();
            if let Some(vec_model) = model.as_any().downcast_ref::<VecModel<MessageItem>>() {
                let wanted = message_id.to_string();
                if let Some(idx) = (0..vec_model.row_count()).find(|&i| {
                    vec_model
                        .row_data(i)
                        .map(|m| m.message_id.as_str() == wanted)
                        .unwrap_or(false)
                }) {
                    if let Some(mut item) = vec_model.row_data(idx) {
                        item.photo = to_slint_image(&image);
                        item.has_photo = true;
                        item.photo_loading = false;
                        // Slint's recycled ListView row does not always notice that an `image`
                        // property changed from a 20px minithumbnail to a sharp preview. Replace
                        // the row instead of mutating it so the component is rebuilt.
                        vec_model.remove(idx);
                        vec_model.insert(idx, item);
                        // Row height is fixed at 170px for photos, so loading the sharper
                        // preview must never move the scroll position.
                    }
                }
            }
        }
        CoreEvent::MessagePhotoFailed { chat_id, message_id } => {
            THUMB_REQUESTS.with(|set| { set.borrow_mut().remove(&(chat_id, message_id)); });
            if window.get_open_chat_id().parse::<i64>() != Ok(chat_id) {
                return;
            }
            let model = window.get_open_chat_messages();
            if let Some(vec_model) = model.as_any().downcast_ref::<VecModel<MessageItem>>() {
                let wanted = message_id.to_string();
                if let Some(idx) = (0..vec_model.row_count()).find(|&i| {
                    vec_model
                        .row_data(i)
                        .map(|m| m.message_id.as_str() == wanted)
                        .unwrap_or(false)
                }) {
                    if let Some(mut item) = vec_model.row_data(idx) {
                        item.photo_loading = false;
                        vec_model.set_row_data(idx, item);
                    }
                }
            }
        }
        CoreEvent::FullSizeImageReady { chat_id, message_id, rgba8, width, height } => {
            set_message_media_loading(window, message_id, false);
            if window.get_viewer_visible()
                && window.get_open_chat_id().parse::<i64>() == Ok(chat_id)
                && window.get_viewer_message_id().to_string() == message_id.to_string()
            {
                window.set_viewer_image(rgba_image(&rgba8, width, height));
                window.set_viewer_loading(false);
            }
        }
        CoreEvent::FullSizeImageFailed { chat_id, message_id } => {
            set_message_media_loading(window, message_id, false);
            if window.get_open_chat_id().parse::<i64>() == Ok(chat_id)
                && window.get_viewer_message_id().to_string() == message_id.to_string()
            {
                window.set_viewer_loading(false);
            }
        }
        CoreEvent::MessageDeleted { .. } => {
            if window.get_archive_visible() {
                // Keep the archive view fresh if it is open while a deletion arrives.
                window.set_archive_loading(true);
                fire(app, UiCommand::RequestArchive);
            }
        }
        CoreEvent::Error(message) => {
            log::error!("core error: {message}");
            window.set_messages_loading(false);
            window.set_chats_loading(false);
        }
    }
}

fn navigate_pin(window: &AppWindow, app: &Arc<App>, direction: i32) {
    let (chat_id, message_id, index, total) = {
        let mut state = PINNED_STATE.lock().unwrap();
        let (chat_id, items, current) = &mut *state;
        if items.is_empty() {
            return;
        }
        let len = items.len() as i32;
        *current = ((*current as i32 + direction).rem_euclid(len)) as usize;
        let (message_id, _) = items[*current].clone();
        (*chat_id, message_id, *current, items.len())
    };
    window.set_open_chat_pinned_id(message_id.to_string().into());
    let preview = {
        let state = PINNED_STATE.lock().unwrap();
        state.1.get(index).map(|(_, preview)| preview.clone()).unwrap_or_default()
    };
    window.set_open_chat_pinned_preview(preview.into());
    window.set_open_chat_pinned_index(index as i32 + 1);
    window.set_open_chat_pinned_total(total as i32);
    fire(app, UiCommand::JumpToMessage { chat_id, message_id });
}

/// Keep a date separator only on the first message of each day.
fn annotate_dates(items: &mut [MessageItem]) {
    let mut last_key = String::new();
    let mut previous: Option<(String, bool, i32, bool)> = None;
    for item in items.iter_mut() {
        item.show_date = item.date_key.as_str() != last_key && !item.date_key.is_empty();
        if !item.date_key.is_empty() {
            last_key = item.date_key.to_string();
        }
        let grouped = previous.as_ref().is_some_and(|(sender, outgoing, date, service)| {
            !item.show_date
                && !item.is_service
                && !*service
                && *outgoing == item.is_outgoing
                && sender == item.sender_name.as_str()
                && (item.date_unix - *date).abs() <= 300
        });
        item.grouped = grouped;
        item.show_sender = !grouped;
        previous = Some((
            item.sender_name.to_string(),
            item.is_outgoing,
            item.date_unix,
            item.is_service,
        ));
    }
}

/// Recompute separators after any row was rebuilt from a raw message (new/sent/reaction).
/// Without this, every such row gets a full "Today" label again.
fn reannotate_open_chat_dates(window: &AppWindow) {
    let model = window.get_open_chat_messages();
    if let Some(vec_model) = model.as_any().downcast_ref::<VecModel<MessageItem>>() {
        reannotate_model_dates(vec_model);
    }
}

fn reannotate_model_dates(vec_model: &VecModel<MessageItem>) {
    let mut last_key = String::new();
    for i in 0..vec_model.row_count() {
        let Some(mut item) = vec_model.row_data(i) else { continue };
        let show = item.date_key.as_str() != last_key && !item.date_key.is_empty();
        if !item.date_key.is_empty() {
            last_key = item.date_key.to_string();
        }
        if item.show_date != show {
            item.show_date = show;
            vec_model.set_row_data(i, item);
        }
    }
}

/// Appended bubbles are created with `reveal = false` so they start invisible, then this
/// flips the flag a frame later. That property change is what triggers Slint's opacity
/// animation; setting both in the same frame (or using a Timer inside a repeater) does not
/// reliably animate.
fn reveal_message_later(window: &AppWindow, chat_id: i64, message_id: i64) {
    let weak = window.as_weak();
    slint::Timer::single_shot(std::time::Duration::from_millis(32), move || {
        let Some(window) = weak.upgrade() else { return };
        if window.get_open_chat_id().parse::<i64>() != Ok(chat_id) {
            return;
        }
        let model = window.get_open_chat_messages();
        if let Some(vec_model) = model.as_any().downcast_ref::<VecModel<MessageItem>>() {
            if let Some(idx) = find_message_row(vec_model, message_id) {
                if let Some(mut item) = vec_model.row_data(idx) {
                    if !item.reveal {
                        item.reveal = true;
                        vec_model.set_row_data(idx, item);
                    }
                }
            }
        }
    });
}

fn set_message_media_loading(window: &AppWindow, message_id: i64, loading: bool) {
    if let Ok(chat_id) = window.get_open_chat_id().parse::<i64>() {
        set_media_loading_memory(chat_id, message_id, loading);
    }
    let model = window.get_open_chat_messages();
    if let Some(vec_model) = model.as_any().downcast_ref::<VecModel<MessageItem>>() {
        if let Some(idx) = find_message_row(vec_model, message_id) {
            if let Some(mut item) = vec_model.row_data(idx) {
                item.media_loading = loading;
                vec_model.set_row_data(idx, item);
            }
        }
    }
}

fn find_message_row(vec_model: &VecModel<MessageItem>, message_id: i64) -> Option<usize> {
    let wanted = message_id.to_string();
    (0..vec_model.row_count()).find(|&i| {
        vec_model
            .row_data(i)
            .map(|m| m.message_id.as_str() == wanted)
            .unwrap_or(false)
    })
}

/// A reaction/edit update rebuilds `MessageItem` from a fresh TDLib message, which only has the
/// 20px embedded minithumbnail. Keep the sharp preview that is already painted instead of
/// downgrading the bubble every time the user taps a reaction.
fn preserve_reply_fields(item: &mut MessageItem, existing: &MessageItem) {
    if item.reply_preview.is_empty() && !existing.reply_preview.is_empty() {
        item.reply_preview = existing.reply_preview.clone();
        item.reply_sender = existing.reply_sender.clone();
        item.reply_to_message_id = existing.reply_to_message_id.clone();
    }
}

fn preserve_loaded_photo(item: &mut MessageItem, existing: &MessageItem) {
    if item.photo_loading && !existing.photo_loading && existing.has_photo {
        item.photo = existing.photo.clone();
        item.has_photo = existing.has_photo;
        item.photo_loading = false;
    }
    item.media_loading = existing.media_loading;
}

fn apply_read_state(window: &AppWindow, read_outbox: i64) {
    let model = window.get_open_chat_messages();
    if let Some(vec_model) = model.as_any().downcast_ref::<VecModel<MessageItem>>() {
        for i in 0..vec_model.row_count() {
            if let Some(mut item) = vec_model.row_data(i) {
                if item.is_outgoing {
                    let id = item.message_id.parse::<i64>().unwrap_or(i64::MAX);
                    let read = id <= read_outbox;
                    if item.is_read != read {
                        item.is_read = read;
                        vec_model.set_row_data(i, item);
                    }
                }
            }
        }
    }
}

fn apply_auth_step(window: &AppWindow, step: AuthStep) {
    window.set_status_message("".into());
    match step {
        AuthStep::Connecting => {
            let connecting = window.global::<Screens>().get_connecting();
            window.set_screen(connecting.clone());
            let weak = window.as_weak();
            slint::Timer::single_shot(std::time::Duration::from_secs(20), move || {
                let Some(window) = weak.upgrade() else { return };
                if window.get_screen() == connecting {
                    window.set_status_message(
                        "Still connecting. Check the network/proxy/VPN and the API credentials in src/private_credentials.rs (or TG_API_ID / TG_API_HASH)."
                            .into(),
                    );
                }
            });
        }
        AuthStep::WaitPhoneNumber => window.set_screen(window.global::<Screens>().get_wait_phone()),
        AuthStep::WaitCode { .. } => window.set_screen(window.global::<Screens>().get_wait_code()),
        AuthStep::WaitPassword { hint } => {
            window.set_password_hint(hint.into());
            window.set_screen(window.global::<Screens>().get_wait_password());
        }
        AuthStep::Ready => window.set_screen(window.global::<Screens>().get_main()),
        AuthStep::LoggedOut => window.set_screen(window.global::<Screens>().get_wait_phone()),
        AuthStep::Error(message) => {
            window.set_status_message(message.into());
            window.set_screen(window.global::<Screens>().get_error());
        }
    }
}

fn refresh_chat_model(window: &AppWindow, chats: &SharedChats) {
    let state = chats.lock().unwrap();
    if let Some(results) = &state.search_results {
        let items: Vec<ChatItem> = results.iter().map(row_to_item).collect();
        window.set_chats(ModelRc::from(std::rc::Rc::new(VecModel::from(items))));
        return;
    }
    let filter = state.filter.trim().to_lowercase();
    let mut rows: Vec<&ChatRow> = state
        .all
        .iter()
        .filter(|c| !state.hide_muted || !c.is_muted)
        .filter(|c| {
            filter.is_empty()
                || c.title.to_lowercase().contains(&filter)
                || c.preview.to_lowercase().contains(&filter)
        })
        .collect();
    // Pinned chats first, preserving TDLib's order inside each group.
    rows.sort_by_key(|c| !c.is_pinned);
    let items: Vec<ChatItem> = rows.into_iter().map(row_to_item).collect();
    window.set_chats(ModelRc::from(std::rc::Rc::new(VecModel::from(items))));
}

fn update_chat_row(window: &AppWindow, item: &ChatItem) -> bool {
    let model = window.get_chats();
    if let Some(vec_model) = model.as_any().downcast_ref::<VecModel<ChatItem>>() {
        if let Some(idx) = (0..vec_model.row_count())
            .find(|&i| vec_model.row_data(i).map(|c| c.chat_id) == Some(item.chat_id.clone()))
        {
            // Rebuild the row: set_row_data can leave the previous avatar texture painted
            // when the photo changes (same Slint issue as message photos).
            vec_model.remove(idx);
            vec_model.insert(idx, item.clone());
            return true;
        }
    }
    false
}

fn refresh_chat_row_from_state(window: &AppWindow, chats: &SharedChats, chat_id: i64) {
    let row = chats
        .lock()
        .unwrap()
        .all
        .iter()
        .find(|c| c.chat_id == chat_id)
        .cloned();
    if let Some(row) = row {
        update_chat_row(window, &row_to_item(&row));
    }
}

/// Replacing the row makes Slint rebuild the avatar Image. `set_row_data` alone can keep
/// painting the old minithumbnail texture when the sharp avatar arrives.
fn replace_chat_row(window: &AppWindow, item: &ChatItem) -> bool {
    let model = window.get_chats();
    if let Some(vec_model) = model.as_any().downcast_ref::<VecModel<ChatItem>>() {
        if let Some(idx) = (0..vec_model.row_count())
            .find(|&i| vec_model.row_data(i).map(|c| c.chat_id) == Some(item.chat_id.clone()))
        {
            vec_model.remove(idx);
            vec_model.insert(idx, item.clone());
            return true;
        }
    }
    false
}

fn move_chat_row(window: &AppWindow, item: &ChatItem) {
    let model = window.get_chats();
    if let Some(vec_model) = model.as_any().downcast_ref::<VecModel<ChatItem>>() {
        if let Some(idx) = (0..vec_model.row_count())
            .find(|&i| vec_model.row_data(i).map(|c| c.chat_id) == Some(item.chat_id.clone()))
        {
            vec_model.remove(idx);
        }
        let target = if item.is_pinned {
            0
        } else {
            (0..vec_model.row_count())
                .take_while(|&i| vec_model.row_data(i).map(|c| c.is_pinned).unwrap_or(false))
                .count()
        };
        vec_model.insert(target.min(vec_model.row_count()), item.clone());
    }
}

fn to_chat_row(chat: &telegram::ChatSummary) -> ChatRow {
    let preview = if chat.last_message_outgoing && !chat.last_message_preview.is_empty() {
        format!("You: {}", chat.last_message_preview)
    } else {
        chat.last_message_preview.clone()
    };
    ChatRow {
        chat_id: chat.id,
        title: chat.title.clone(),
        preview,
        unread_count: chat.unread_count,
        initial: chat
            .title
            .chars()
            .next()
            .map(|c| c.to_uppercase().collect::<String>())
            .unwrap_or_default(),
        time_label: platform::timefmt::chat_time(chat.last_message_date),
        last_message_date: chat.last_message_date,
        last_message_id: chat.last_message_id,
        last_message_outgoing: chat.last_message_outgoing,
        is_muted: chat.is_muted,
        is_pinned: chat.is_pinned,
        last_read_outbox: chat.last_read_outbox_message_id,
        can_send: chat.can_send,
        can_send_media: chat.can_send_media,
        is_channel: chat.is_channel,
        avatar: chat.avatar.clone(),
        avatar_file_id: chat.avatar_file_id,
    }
}

/// Fills fields that a partial TDLib summary may omit (title, preview, time, avatar) from the
/// row already on screen. This prevents an update/refresh from blanking a painted chat until
/// the next network round-trip.
fn merge_chat_row(previous: Option<&ChatRow>, mut row: ChatRow) -> ChatRow {
    if let Some(prev) = previous {
        if row.title.trim().is_empty() {
            row.title = prev.title.clone();
        }
        if row.last_message_date == 0 && prev.last_message_date > 0 {
            row.preview = prev.preview.clone();
            row.last_message_date = prev.last_message_date;
            row.time_label = prev.time_label.clone();
        }
        let new_avatar_is_tiny = row
            .avatar
            .as_ref()
            .map(|image| image.width <= 32 || image.height <= 32)
            .unwrap_or(true);
        if new_avatar_is_tiny {
            if let Some(prev_avatar) = &prev.avatar {
                if prev_avatar.width > 32 && prev_avatar.height > 32 {
                    row.avatar = Some(prev_avatar.clone());
                }
            }
        }
        if row.avatar_file_id.is_none() {
            row.avatar_file_id = prev.avatar_file_id;
        }
    }
    if row.title.trim().is_empty() {
        row.title = "Chat".to_string();
    }
    if row.initial.is_empty() {
        row.initial = row
            .title
            .chars()
            .next()
            .map(|c| c.to_uppercase().collect::<String>())
            .unwrap_or_default();
    }
    row
}

fn row_to_item(row: &ChatRow) -> ChatItem {
    let avatar_path =
        platform::files::avatar_cache_dir().join(format!("chat_{}.png", row.chat_id));
    let cached_sharp = avatar_path
        .is_file()
        .then(|| slint::Image::load_from_path(&avatar_path).ok())
        .flatten();
    let avatar = cached_sharp
        .clone()
        .or_else(|| row.avatar.as_ref().map(to_slint_image));
    ChatItem {
        chat_id: row.chat_id.to_string().into(),
        title: row.title.clone().into(),
        preview: row.preview.clone().into(),
        unread_count: row.unread_count,
        initial: row.initial.clone().into(),
        time_label: row.time_label.clone().into(),
        last_message_outgoing: row.last_message_outgoing,
        last_message_read: row.last_message_id != 0
            && row.last_message_id <= row.last_read_outbox,
        is_muted: row.is_muted,
        is_pinned: row.is_pinned,
        last_read_outbox: row.last_read_outbox.to_string().into(),
        can_send: row.can_send,
        can_send_media: row.can_send_media,
        is_channel: row.is_channel,
        has_avatar: avatar.is_some(),
        avatar_loading: row.avatar_file_id.is_some() && cached_sharp.is_none(),
        avatar: avatar.unwrap_or_default(),
    }
}

/// Mark text-only 1-3 emoji messages for the large, bubble-free renderer.
fn apply_big_emoji(item: &mut MessageItem) {
    item.is_big_emoji = false;
    item.big_emoji_size = 0;
    item.big_emoji_width = 0;
    item.big_emoji_count = 0;
    item.big_emoji_0 = slint::Image::default();
    item.big_emoji_1 = slint::Image::default();
    item.big_emoji_2 = slint::Image::default();
    if item.is_service
        || item.is_deleted
        || item.has_photo
        || item.is_voice
        || item.is_video_note
        || item.is_audio
        || item.is_document
        || !item.media_kind.is_empty()
    {
        return;
    }
    // Prefer the real TDLib custom-emoji artwork when the whole message is premium emoji.
    // While downloads are still in flight, fall through to the bundled static fallback.
    if item.custom_emoji_only && (1..=3).contains(&item.custom_emoji_ids.row_count()) {
        let ids: Vec<i64> = item
            .custom_emoji_ids
            .iter()
            .filter_map(|id| id.parse::<i64>().ok())
            .take(3)
            .collect();
        let size: i32 = match ids.len() {
            1 => 72,
            2 => 52,
            _ => 40,
        };
        let mut images =
            [slint::Image::default(), slint::Image::default(), slint::Image::default()];
        let mut all_ready = !ids.is_empty();
        for (slot, id) in images.iter_mut().zip(ids.iter()) {
            if let Some(decoded) = cached_custom_emoji(*id) {
                *slot = to_slint_image(&decoded);
            } else {
                all_ready = false;
            }
        }
        if all_ready {
            item.is_big_emoji = true;
            item.big_emoji_size = size;
            item.big_emoji_count = ids.len() as i32;
            item.big_emoji_width =
                ids.len() as i32 * size + (ids.len() as i32 - 1) * 2 + 8;
            item.big_emoji_0 = images[0].clone();
            item.big_emoji_1 = images[1].clone();
            item.big_emoji_2 = images[2].clone();
            return;
        }
    }
    let Some(clusters) = crate::telegram::messages::emoji_only_clusters(item.text.as_str()) else {
        return;
    };
    let size: i32 = match clusters.len() {
        1 => 72,
        2 => 52,
        _ => 40,
    };
    let mut images = [slint::Image::default(), slint::Image::default(), slint::Image::default()];
    for (slot, cluster) in images.iter_mut().zip(clusters.iter()) {
        let key = crate::emoji::key_for_text(cluster);
        let Some(image) = crate::emoji::image_for_key(&key, size as u32) else {
            // Keep the text fallback rather than rendering a half-emoji row.
            return;
        };
        *slot = image;
    }
    item.is_big_emoji = true;
    item.big_emoji_size = size;
    item.big_emoji_count = clusters.len() as i32;
    item.big_emoji_width = clusters.len() as i32 * size + (clusters.len() as i32 - 1) * 2 + 8;
    item.big_emoji_0 = images[0].clone();
    item.big_emoji_1 = images[1].clone();
    item.big_emoji_2 = images[2].clone();
}

/// Reply preview for a row already loaded in the UI, including media that has no caption.
fn message_item_preview(item: &MessageItem) -> String {
    if item.is_voice {
        return "Voice message".to_string();
    }
    if item.is_video_note {
        return "Video message".to_string();
    }
    if item.media_kind == "sticker" {
        return "Sticker".to_string();
    }
    let text = item.text.trim();
    if !text.is_empty() {
        return text.chars().take(80).collect();
    }
    match item.media_kind.as_str() {
        "photo" => "Photo".to_string(),
        "video" => "Video".to_string(),
        "animation" => "GIF".to_string(),
        "audio" => "Audio".to_string(),
        "document" => {
            if item.file_name.is_empty() {
                "Document".to_string()
            } else {
                item.file_name.to_string()
            }
        }
        _ => "Message".to_string(),
    }
}

fn to_message_item(
    message: &telegram::Message,
    chat_title: &str,
    read_outbox: i64,
    is_channel: bool,
    auto_download: bool,
    load_media: bool,
) -> MessageItem {
    // Channel posts look like incoming messages (left, no ticks), even when we are the author.
    let outgoing = message.is_outgoing && !is_channel;
    let numeric_sender = message
        .sender_name
        .chars()
        .all(|c| c.is_ascii_digit() || c == '-');
    let sender_name = if outgoing
        || is_channel
        || message.sender_name == chat_title
        || numeric_sender
    {
        String::new()
    } else {
        message.sender_name.clone()
    };
    let cached = if load_media {
        cached_message_photo(message.chat_id, message.id)
    } else {
        None
    };
    let cached_thumb = if load_media {
        cached_message_thumb(message.chat_id, message.id)
    } else {
        None
    };
    let mut hydrated = message.clone();
    if let Some(image) = &cached {
        hydrated.photo = Some(image.clone());
    }
    let has_cached_thumb = cached_thumb.is_some();
    // Aspect of the image TDLib knows about (minithumbnail or cached full preview). The
    // ~320px thumbnail shown in the bubble has the same aspect, so one value serves both.
    let photo_aspect = hydrated
        .photo
        .as_ref()
        .filter(|img| img.width > 0)
        .map(|img| img.height as f32 / img.width as f32)
        .unwrap_or(0.0);
    let photo = cached_thumb
        .or_else(|| hydrated.photo.as_ref().map(to_slint_image));
    let service_text = if message.is_service {
        if sender_name.is_empty() {
            message.service_text.clone()
        } else {
            format!("{} {}", sender_name, message.service_text)
        }
    } else {
        String::new()
    };

    let mut item = MessageItem {
        message_id: message.id.to_string().into(),
        sender_name: sender_name.into(),
        text: message.text.clone().into(),
        text_columns: text_max_columns(&message.text),
        custom_emoji_ids: string_model(
            message.custom_emoji_ids.iter().map(|id| id.to_string()).collect(),
        ),
        custom_emoji_only: message.custom_emoji_only,
        is_big_emoji: false,
        big_emoji_size: 0,
        big_emoji_width: 0,
        big_emoji_count: 0,
        big_emoji_0: slint::Image::default(),
        big_emoji_1: slint::Image::default(),
        big_emoji_2: slint::Image::default(),
        is_outgoing: outgoing,
        time_label: platform::timefmt::message_time(message.date_unix).into(),
        date_unix: message.date_unix as i32,
        show_sender: true,
        grouped: false,
        is_read: outgoing && message.id <= read_outbox,
        sending: if outgoing {
            message.sending_state.clone().into()
        } else {
            slint::SharedString::default()
        },
        views_label: format_views(message.views).into(),
        reply_sender: message.reply_sender.clone().into(),
        reply_preview: message.reply_preview.clone().into(),
        reply_to_message_id: message
            .reply_to_message_id
            .map(|id| id.to_string())
            .unwrap_or_default()
            .into(),
        has_photo: photo.is_some(),
        photo: photo.unwrap_or_default(),
        photo_aspect,
        photo_file_id: message.photo_file_id.unwrap_or(0),
        media_file_id: message.media_file_id.unwrap_or(0),
        media_kind: message.media_kind.clone().into(),
        file_name: message.file_name.clone().into(),
        media_size_label: format_file_size(message.media_size).into(),
        media_progress: if message.download_completed {
            1.0
        } else if message.media_size > 0 {
            (message.downloaded_size as f64 / message.media_size as f64).clamp(0.0, 1.0) as f32
        } else {
            0.0
        },
        media_progress_label: if message.download_completed {
            "Cached".into()
        } else if message.downloaded_size > 0 && message.media_size > 0 {
            format!(
                "{:.0}% · {}",
                message.downloaded_size as f64 / message.media_size as f64 * 100.0,
                format_file_size(message.downloaded_size)
            )
            .into()
        } else {
            slint::SharedString::default()
        },
        media_cached: message.download_completed,
        local_path: message.local_path.clone().into(),
        is_service: message.is_service,
        service_text: service_text.into(),
        is_voice: message.is_voice,
        is_video_note: message.is_video_note,
        is_audio: message.is_audio,
        is_document: message.is_document,
        media_duration_label: if message.is_voice {
            platform::timefmt::voice_duration_label(message.duration_secs).into()
        } else {
            platform::timefmt::duration_label(message.duration_secs).into()
        },
        waveform: waveform_model(message.waveform.clone()),
        inline_active: false,
        inline_playing: false,
        inline_progress: 0.0,
        inline_time_label: slint::SharedString::default(),
        inline_frame: slint::Image::default(),
        inline_has_frame: false,
        media_loading: is_media_loading(message.chat_id, message.id),
        reactions_label: message.reactions_label.clone().into(),
        chosen_reaction: message.chosen_reaction.clone().into(),
        is_deleted: message.is_deleted,
        date_key: platform::timefmt::day_key(message.date_unix).into(),
        date_label: platform::timefmt::date_label(message.date_unix).into(),
        show_date: false,
        // The spinner is a small corner badge in the UI, so it can stay visible while the
        // minithumbnail is shown underneath instead of hiding the preview.
        photo_loading: load_media
            && cached.is_none()
            && !has_cached_thumb
            && auto_download
            && hydrated.thumb_file_id.is_some(),
        reveal: true,
    };
    apply_big_emoji(&mut item);
    item
}

/// Widest physical line of a message in rough screen columns; used only to choose the
/// bubble's preferred width. Row heights are owned entirely by Slint.
fn text_max_columns(text: &str) -> i32 {
    text.split('\n')
        .map(|line| line.chars().map(display_columns).sum::<i32>())
        .max()
        .unwrap_or(0)
}

/// Rough on-screen column width of a character: emoji and CJK glyphs are about twice as wide
/// as Latin letters at the same font size, so counting them as one column underestimates the
/// number of wrapped lines.
fn display_columns(c: char) -> i32 {
    let cp = c as u32;
    let wide = cp >= 0x1F000
        || (0x1100..=0x115F).contains(&cp)
        || (0x2E80..=0xA4CF).contains(&cp)
        || (0xAC00..=0xD7A3).contains(&cp)
        || (0xF900..=0xFAFF).contains(&cp)
        || (0xFE30..=0xFE4F).contains(&cp)
        || (0xFF00..=0xFF60).contains(&cp)
        || (0xFFE0..=0xFFE6).contains(&cp);
    if wide {
        2
    } else {
        1
    }
}

fn format_views(views: i64) -> String {
    if views <= 0 {
        return String::new();
    }
    if views >= 1_000_000 {
        format!("{:.1}M views", views as f64 / 1_000_000.0)
    } else if views >= 1_000 {
        format!("{:.1}K views", views as f64 / 1_000.0)
    } else {
        format!("{views} views")
    }
}

/// Apply one TDLib `updateFile` snapshot to every visible row using that file.
fn apply_file_progress(
    window: &AppWindow,
    file_id: i32,
    downloaded: i64,
    total: i64,
    completed: bool,
    active: bool,
    path: &str,
) {
    let model = window.get_open_chat_messages();
    let Some(vec_model) = model.as_any().downcast_ref::<VecModel<MessageItem>>() else { return };
    let chat_id = window.get_open_chat_id().parse::<i64>().ok();
    for i in 0..vec_model.row_count() {
        let Some(mut item) = vec_model.row_data(i) else { continue };
        if item.media_file_id != file_id && item.photo_file_id != file_id {
            continue;
        }
        let message_id = item.message_id.parse::<i64>().ok();
        // Auto-cache is silent: only show progress when this row was opened manually, or when
        // it finally completes (then just the small Cached state).
        let manual = chat_id
            .zip(message_id)
            .map(|(chat_id, message_id)| is_media_loading(chat_id, message_id))
            .unwrap_or(false);
        if !manual && !completed {
            continue;
        }
        if item.media_cached && !completed {
            continue;
        }
        item.media_loading = if completed { false } else { active || downloaded > 0 || total > 0 };
        item.media_cached = completed;
        item.media_progress = if completed {
            1.0
        } else if total > 0 {
            (downloaded as f64 / total as f64).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };
        item.media_progress_label = if completed {
            "Cached".into()
        } else if !active && downloaded == 0 {
            "Queued...".into()
        } else if total > 0 {
            format!("{:.0}%", item.media_progress * 100.0).into()
        } else {
            "Downloading...".into()
        };
        if completed {
            if !path.is_empty() {
                item.local_path = path.into();
            }
            if let Ok(message_id) = item.message_id.parse::<i64>() {
                set_message_media_loading(window, message_id, false);
            }
        }
        vec_model.set_row_data(i, item);
        log::debug!(
            "file progress file={file_id} completed={completed} active={active} pct={:.0}",
            (downloaded as f64 / total.max(1) as f64) * 100.0
        );
    }
}

fn format_file_size(bytes: i64) -> String {
    if bytes <= 0 {
        return String::new();
    }
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.1} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn cached_message_thumb(chat_id: i64, message_id: i64) -> Option<slint::Image> {
    let path = platform::files::thumb_cache_dir().join(format!("{chat_id}_{message_id}.png"));
    if path.is_file() {
        slint::Image::load_from_path(&path).ok()
    } else {
        None
    }
}

fn to_slint_image(image: &DecodedImage) -> slint::Image {
    rgba_image(&image.rgba8, image.width, image.height)
}

fn rgba_image(rgba8: &[u8], width: u32, height: u32) -> slint::Image {
    let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
        rgba8, width, height,
    );
    slint::Image::from_rgba8(buffer)
}









