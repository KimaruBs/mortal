//! In-window media playback on top of libmpv.
//!
//! libmpv owns the whole pipeline: demuxing, decoding, A/V sync, audio output (PipeWire /
//! PulseAudio / ALSA) and seeking. Video frames are produced by mpv's *software* render API
//! (`MPV_RENDER_API_TYPE_SW`), copied into a Slint image and painted by the existing overlay.
//! There is no ffmpeg/ffplay helper process, no restart-the-decoder-on-seek hack and no
//! external player window.
//!
//! Threading model:
//!  * a dedicated player thread owns the `mpv_handle` and the render context; all libmpv calls
//!    happen there (the render API requires serialized access),
//!  * the UI thread only exchanges small messages (commands) and reads a shared state snapshot
//!    (`Shared`); a Slint timer repaints the latest frame and the time labels,
//!  * mpv's render update callback merely wakes the player thread, it never touches libmpv.
//!
//! Windows builds keep the previous "hand the file to the shell" behaviour: the vendored
//! libmpv here is a Linux build, and the in-window path is compiled only for Linux.

#[cfg(any(target_os = "linux", target_os = "windows"))]
use std::ffi::CString;
#[cfg(any(target_os = "linux", target_os = "windows"))]
use std::os::raw::{c_char, c_int, c_void};
#[cfg(any(target_os = "linux", target_os = "windows"))]
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
#[cfg(any(target_os = "linux", target_os = "windows"))]
use std::sync::{Mutex, OnceLock};
#[cfg(any(target_os = "linux", target_os = "windows"))]
use std::time::{Duration, Instant};

#[cfg(any(target_os = "linux", target_os = "windows"))]
use slint::{ComponentHandle, Rgba8Pixel, SharedPixelBuffer};

use crate::AppWindow;

#[cfg(any(target_os = "linux", target_os = "windows"))]
mod linux {
use super::*;

// -------------------------------------------------------------------------------------------
// libmpv FFI (the subset we use; declared manually so no extra crate/build step is needed)
// -------------------------------------------------------------------------------------------

#[repr(C)]
struct MpvRenderParam {
    type_: c_int,
    data: *mut c_void,
}

const MPV_FORMAT_FLAG: c_int = 3;
const MPV_FORMAT_INT64: c_int = 4;
const MPV_FORMAT_DOUBLE: c_int = 5;

const MPV_RENDER_PARAM_API_TYPE: c_int = 1;
const MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME: c_int = 12;
const MPV_RENDER_PARAM_SW_SIZE: c_int = 17;
const MPV_RENDER_PARAM_SW_FORMAT: c_int = 18;
const MPV_RENDER_PARAM_SW_STRIDE: c_int = 19;
const MPV_RENDER_PARAM_SW_POINTER: c_int = 20;
/// `mpv_render_context_update()` flag: a new frame should be rendered.
const MPV_RENDER_UPDATE_FRAME: u64 = 1;

extern "C" {
    fn mpv_create() -> *mut c_void;
    fn mpv_initialize(ctx: *mut c_void) -> c_int;
    fn mpv_terminate_destroy(ctx: *mut c_void);
    fn mpv_set_option_string(ctx: *mut c_void, name: *const c_char, data: *const c_char) -> c_int;
    fn mpv_set_property(
        ctx: *mut c_void,
        name: *const c_char,
        format: c_int,
        data: *mut c_void,
    ) -> c_int;
    fn mpv_get_property(
        ctx: *mut c_void,
        name: *const c_char,
        format: c_int,
        data: *mut c_void,
    ) -> c_int;
    fn mpv_command(ctx: *mut c_void, args: *const *const c_char) -> c_int;
    fn mpv_render_context_create(
        res: *mut *mut c_void,
        ctx: *mut c_void,
        params: *mut MpvRenderParam,
    ) -> c_int;
    fn mpv_render_context_set_update_callback(
        ctx: *mut c_void,
        callback: Option<extern "C" fn(*mut c_void)>,
        callback_ctx: *mut c_void,
    );
    fn mpv_render_context_render(ctx: *mut c_void, params: *mut MpvRenderParam) -> c_int;
    fn mpv_render_context_update(ctx: *mut c_void) -> u64;
    fn mpv_render_context_free(ctx: *mut c_void);
}

/// Set from mpv's render-update callback. The callback runs on an mpv thread and is not allowed
/// to call libmpv, so it only wakes the player thread through the command queue.
///
/// `Mutex<Option<..>>` instead of `OnceLock`: the engine thread releases its mpv core after a
/// period of idleness, so the sender has to be replaceable when the next file opens.
static WAKE_TX: Mutex<Option<Sender<Cmd>>> = Mutex::new(None);

extern "C" fn render_update_cb(_ctx: *mut c_void) {
    if let Ok(slot) = WAKE_TX.lock() {
        if let Some(tx) = slot.as_ref() {
            let _ = tx.send(Cmd::Wake);
        }
    }
}

fn cstr(s: &str) -> CString {
    CString::new(s.as_bytes()).unwrap_or_else(|_| CString::new("").unwrap())
}

fn set_option(mpv: *mut c_void, name: &str, value: &str) {
    unsafe {
        mpv_set_option_string(mpv, cstr(name).as_ptr(), cstr(value).as_ptr());
    }
}

fn set_flag(mpv: *mut c_void, name: &str, value: bool) -> bool {
    let mut raw: c_int = value as c_int;
    unsafe {
        mpv_set_property(
            mpv,
            cstr(name).as_ptr(),
            MPV_FORMAT_FLAG,
            &mut raw as *mut c_int as *mut c_void,
        ) >= 0
    }
}

fn set_double(mpv: *mut c_void, name: &str, value: f64) -> bool {
    let mut raw = value;
    unsafe {
        mpv_set_property(
            mpv,
            cstr(name).as_ptr(),
            MPV_FORMAT_DOUBLE,
            &mut raw as *mut f64 as *mut c_void,
        ) >= 0
    }
}

fn get_flag(mpv: *mut c_void, name: &str) -> Option<bool> {
    let mut raw: c_int = 0;
    let rc = unsafe {
        mpv_get_property(
            mpv,
            cstr(name).as_ptr(),
            MPV_FORMAT_FLAG,
            &mut raw as *mut c_int as *mut c_void,
        )
    };
    (rc >= 0).then_some(raw != 0)
}

fn get_double(mpv: *mut c_void, name: &str) -> Option<f64> {
    let mut raw: f64 = 0.0;
    let rc = unsafe {
        mpv_get_property(
            mpv,
            cstr(name).as_ptr(),
            MPV_FORMAT_DOUBLE,
            &mut raw as *mut f64 as *mut c_void,
        )
    };
    (rc >= 0 && raw.is_finite()).then_some(raw)
}

fn get_i64(mpv: *mut c_void, name: &str) -> Option<i64> {
    let mut raw: i64 = 0;
    let rc = unsafe {
        mpv_get_property(
            mpv,
            cstr(name).as_ptr(),
            MPV_FORMAT_INT64,
            &mut raw as *mut i64 as *mut c_void,
        )
    };
    (rc >= 0).then_some(raw)
}

fn command(mpv: *mut c_void, args: &[&str]) -> bool {
    let owned: Vec<CString> = args.iter().map(|a| cstr(a)).collect();
    let mut ptrs: Vec<*const c_char> = owned.iter().map(|c| c.as_ptr()).collect();
    ptrs.push(std::ptr::null());
    unsafe { mpv_command(mpv, ptrs.as_ptr()) >= 0 }
}

// -------------------------------------------------------------------------------------------
// Shared state between the player thread and the UI timer
// -------------------------------------------------------------------------------------------

struct Frame {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

struct Shared {
    playing: bool,
    loading: bool,
    has_video: bool,
    duration: f64,
    /// Playback position sampled from mpv; the UI extrapolates it with `pos_at` so the
    /// clock runs smoothly between the relatively infrequent property polls.
    pos_base: f64,
    pos_at: Option<Instant>,
    /// True from the moment a seek is issued until mpv has caught up. While set, the UI
    /// position is pinned to `seek_target` so mpv's stale `time-pos` cannot pull the handle
    /// backwards.
    seeking: bool,
    seek_target: f64,
    seek_started: Option<Instant>,
    /// Frame sequence at seek issue; completion also requires a newer frame.
    seek_frame_seq: u64,
    /// Consecutive polls where mpv reported a position close to the target.
    seek_near: u8,
    volume: i32,
    eof: bool,
    seq: u64,
    frame: Option<Frame>,
    /// Render buffers returned by the UI after painting; reused to avoid allocating a fresh
    /// multi-megabyte frame on every tick.
    spare: Option<Vec<u8>>,
}

impl Shared {
    fn new() -> Self {
        Self {
            playing: false,
            loading: false,
            has_video: true,
            duration: 0.0,
            pos_base: 0.0,
            pos_at: None,
            seeking: false,
            seek_target: 0.0,
            seek_started: None,
            seek_frame_seq: 0,
            seek_near: 0,
            volume: 80,
            eof: false,
            seq: 0,
            frame: None,
            spare: None,
        }
    }
}

/// Mark a seek as in flight and pin the exposed clock to its target.
fn begin_seek(s: &mut Shared, target: f64, now: Instant) {
    s.seeking = true;
    s.seek_target = target;
    s.pos_base = target;
    s.pos_at = Some(now);
    s.seek_started = Some(now);
    s.seek_frame_seq = s.seq;
    s.seek_near = 0;
}

fn shared() -> &'static Mutex<Shared> {
    static SHARED: OnceLock<Mutex<Shared>> = OnceLock::new();
    SHARED.get_or_init(|| Mutex::new(Shared::new()))
}

fn lock_shared() -> std::sync::MutexGuard<'static, Shared> {
    shared().lock().unwrap_or_else(|e| e.into_inner())
}

fn spawn_engine() -> Sender<Cmd> {
    let (tx, rx) = mpsc::channel();
    if let Err(err) = std::thread::Builder::new()
        .name("mpv-player".into())
        .spawn(move || engine_loop(rx))
    {
        log::error!("player: failed to start mpv thread: {err}");
    }
    tx
}

fn send(cmd: Cmd) {
    let wants_engine = matches!(cmd, Cmd::Open(_));
    let mut slot = WAKE_TX.lock().unwrap_or_else(|e| e.into_inner());
    if slot.is_none() {
        // Closing or changing the volume must not instantiate an idle mpv core.
        if !wants_engine {
            return;
        }
        *slot = Some(spawn_engine());
    }
    let sender = slot.as_ref().expect("just ensured").clone();
    if sender.send(cmd.clone()).is_err() {
        *slot = None;
        if wants_engine {
            let sender = spawn_engine();
            *slot = Some(sender.clone());
            let _ = sender.send(cmd);
        }
    }
}

#[derive(Debug, Clone)]
enum Cmd {
    Open(String),
    Toggle,
    /// Fast keyframe seek used continuously while the timeline is dragged.
    SeekPreview(f64),
    /// Precise seek issued when the pointer is released.
    SeekExact(f64),
    SetVolume(i32),
    Close,
    Wake,
}

// -------------------------------------------------------------------------------------------
// Player thread
// -------------------------------------------------------------------------------------------

struct Engine {
    mpv: *mut c_void,
    render: *mut c_void,
    /// Last known decoded video size (0x0 until mpv reports one).
    video: (u32, u32),
    target: (u32, u32),
    duration: f64,
    opened_at: Option<Instant>,
    /// While set, redraw repeatedly so a seek performed while paused still lands on screen
    /// even if mpv's update callback arrives late.
    force_until: Option<Instant>,
    next_force: Instant,
    next_poll: Instant,
    /// Mirrors mpv's pause state; used to avoid redrawing while nothing is playing.
    playing: bool,
    /// True once mpv reports duration but no video dimensions (music/audio file).
    audio_only: bool,
    /// True between pointer-down and pointer-up on the seek bar: previews are keyframe-only
    /// and rendered at a lower resolution.
    dragging: bool,
    /// Hash and size of the last frame handed to the UI. Repeated identical renders are
    /// dropped (Slint would repaint the whole window), but a newly decoded frame at the same
    /// time-pos (e.g. the exact seek result after a keyframe preview) is still published.
    last_publish: Option<(u64, u32, u32)>,
    /// Throttle pointer-move previews: keep only the latest target and issue at most ~8/s.
    deferred_preview: Option<f64>,
    next_preview_at: Instant,
}

fn render_target(video: (u32, u32), dragging: bool) -> (u32, u32) {
    if video.0 > 1 && video.1 > 1 {
        render_size(video.0, video.1, if dragging { 480.0 } else { 720.0 })
    } else {
        (640, 360)
    }
}

fn engine_loop(rx: mpsc::Receiver<Cmd>) {
    log::warn!("player: full-view mpv engine started");
    let mpv = unsafe { mpv_create() };
    if mpv.is_null() {
        log::error!("player: mpv_create() returned null");
        return;
    }

    // Options that must be set before mpv_initialize. `config=no` makes the app independent of
    // a user's ~/.config/mpv; `vo=libmpv` is required for the render API.
    set_option(mpv, "config", "no");
    set_option(mpv, "vo", "libmpv");
    set_option(mpv, "hwdec", "no");
    set_option(mpv, "idle", "yes");
    set_option(mpv, "keep-open", "yes");
    set_option(mpv, "terminal", "no");
    set_option(mpv, "input-default-bindings", "no");
    set_option(mpv, "input-vo-keyboard", "no");
    set_option(mpv, "load-scripts", "no");
    set_option(mpv, "osc", "no");
    set_option(mpv, "osd-level", "0");
    set_option(mpv, "audio-display", "no");
    set_option(mpv, "sub-auto", "no");
    set_option(mpv, "video-timing-offset", "0");
    // Local files only: keep seek latency low. Keyframe previews are requested explicitly with
    // absolute+keyframes; hr-seek=no stops mpv from silently doing expensive exact seeks.
    set_option(mpv, "hr-seek", "no");
    set_option(mpv, "cache", "no");
    set_option(mpv, "demuxer-readahead-secs", "0");
    set_option(mpv, "audio-client-name", "mortal");
    #[cfg(target_os = "linux")]
    set_option(mpv, "ao", "pipewire,pulse,alsa");
    #[cfg(target_os = "windows")]
    set_option(mpv, "ao", "wasapi");

    if unsafe { mpv_initialize(mpv) } < 0 {
        log::error!("player: mpv_initialize() failed");
        unsafe { mpv_terminate_destroy(mpv) };
        return;
    }

    let mut render: *mut c_void = std::ptr::null_mut();
    let api = b"sw\0".as_ptr() as *mut c_void;
    let mut params = [
        MpvRenderParam {
            type_: MPV_RENDER_PARAM_API_TYPE,
            data: api,
        },
        MpvRenderParam {
            type_: 0,
            data: std::ptr::null_mut(),
        },
    ];
    let rc = unsafe { mpv_render_context_create(&mut render, mpv, params.as_mut_ptr()) };
    if rc < 0 || render.is_null() {
        log::error!("player: mpv_render_context_create(sw) failed: {rc}");
        unsafe { mpv_terminate_destroy(mpv) };
        return;
    }
    unsafe {
        mpv_render_context_set_update_callback(render, Some(render_update_cb), std::ptr::null_mut());
    }

    let mut engine = Engine {
        mpv,
        render,
        video: (0, 0),
        target: (640, 360),
        duration: 0.0,
        opened_at: None,
        force_until: None,
        next_force: Instant::now(),
        next_poll: Instant::now(),
        playing: false,
        audio_only: false,
        dragging: false,
        last_publish: None,
        deferred_preview: None,
        next_preview_at: Instant::now(),
    };

    let mut idle_since = Instant::now();
    loop {
        let mut queued: Vec<Cmd> = Vec::new();
        // Keep this short while playing: `mpv_render_context_update` below is what actually
        // pulls new frames, and the update callback is only a hint (it can be coalesced or
        // delayed). 20 ms is enough for 50 fps software rendering.
        match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(cmd) => queued.push(cmd),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        while let Ok(cmd) = rx.try_recv() {
            queued.push(cmd);
        }

        let mut got_command = false;
        let mut pending_preview: Option<f64> = None;
        for cmd in queued {
            match cmd {
                Cmd::Wake => {}
                // A drag emits dozens of previews; only the newest one is worth sending to
                // mpv, otherwise the renderer trails behind the pointer.
                Cmd::SeekPreview(seconds) => pending_preview = Some(seconds),
                Cmd::SeekExact(seconds) => {
                    if let Some(preview) = pending_preview.take() {
                        handle_command(&mut engine, Cmd::SeekPreview(preview));
                    }
                    got_command = true;
                    handle_command(&mut engine, Cmd::SeekExact(seconds));
                }
                cmd => {
                    if let Some(preview) = pending_preview.take() {
                        handle_command(&mut engine, Cmd::SeekPreview(preview));
                    }
                    got_command = true;
                    handle_command(&mut engine, cmd);
                }
            }
        }
        if let Some(preview) = pending_preview.take() {
            got_command = true;
            let now = Instant::now();
            if now >= engine.next_preview_at {
                engine.deferred_preview = None;
                engine.next_preview_at = now + Duration::from_millis(120);
                handle_command(&mut engine, Cmd::SeekPreview(preview));
            } else {
                engine.deferred_preview = Some(preview);
            }
        } else if let Some(preview) = engine.deferred_preview.take() {
            let now = Instant::now();
            if now >= engine.next_preview_at {
                engine.next_preview_at = now + Duration::from_millis(120);
                got_command = true;
                handle_command(&mut engine, Cmd::SeekPreview(preview));
            } else {
                engine.deferred_preview = Some(preview);
            }
        }

        if got_command {
            idle_since = Instant::now();
            poll(&mut engine);
        }

        let now = Instant::now();
        let forced = engine.force_until.is_some_and(|until| {
            if now >= engine.next_force && now < until {
                engine.next_force = now + Duration::from_millis(20);
                true
            } else {
                false
            }
        });
        // Ask the render API whether a new frame is pending. Merely waiting for the update
        // callback is not enough: without this call mpv stops delivering updates in a timely
        // manner and the video visibly freezes/lags between one-second bursts.
        let flags = unsafe { mpv_render_context_update(engine.render) };
        let wants_frame = flags & MPV_RENDER_UPDATE_FRAME != 0
            && (engine.playing || engine.force_until.is_some());
        if (wants_frame || forced) && !(engine.audio_only && engine.video.0 <= 1) {
            render_frame(&mut engine);
        }

        if now >= engine.next_poll {
            poll(&mut engine);
            engine.next_poll = now + Duration::from_millis(50);
            if engine.force_until.is_some_and(|until| now >= until) {
                // Make sure the final state of a paused seek is on screen even if it is a
                // legitimately black frame that the blank-frame guard held back.
                engine.force_until = None;
                render_frame(&mut engine);
            }
        }
        if engine.opened_at.is_none()
            && Instant::now().duration_since(idle_since) > Duration::from_secs(5)
        {
            // No file has been open for a while: release the mpv core instead of keeping a
            // second idle media pipeline alive for the rest of the process lifetime.
            break;
        }
    }

    unsafe {
        mpv_render_context_free(render);
        mpv_terminate_destroy(mpv);
    }
    log::warn!("player: full-view mpv engine released after idle");
}

fn handle_command(engine: &mut Engine, cmd: Cmd) {
    match cmd {
        Cmd::Open(path) => {
            let now = Instant::now();
            engine.video = (0, 0);
            engine.duration = 0.0;
            engine.opened_at = Some(now);
            engine.force_until = None;
            engine.dragging = false;
            engine.playing = true;
            engine.audio_only = false;
            engine.last_publish = None;
            engine.target = (640, 360);
            {
                let mut s = lock_shared();
                s.playing = true;
                s.loading = true;
                s.has_video = true;
                s.duration = 0.0;
                s.pos_base = 0.0;
                s.pos_at = Some(now);
                s.eof = false;
                s.frame = None;
                s.spare = None;
            }
            command(engine.mpv, &["stop"]);
            // Volume is a global mpv property; re-apply in case the previous file changed it.
            let volume = lock_shared().volume;
            set_double(engine.mpv, "volume", volume as f64);
            command(engine.mpv, &["loadfile", &path]);
            set_flag(engine.mpv, "pause", false);
        }
        Cmd::Toggle => {
            let paused = get_flag(engine.mpv, "pause").unwrap_or(false);
            let eof = get_flag(engine.mpv, "eof-reached").unwrap_or(false);
            if eof && paused {
                // Replay from the start after the file ended.
                command(engine.mpv, &["seek", "0", "absolute+exact"]);
                set_flag(engine.mpv, "pause", false);
                engine.playing = true;
                let mut s = lock_shared();
                s.eof = false;
                s.playing = true;
                s.pos_base = 0.0;
                s.pos_at = Some(Instant::now());
            } else {
                set_flag(engine.mpv, "pause", !paused);
                engine.playing = paused;
                let mut s = lock_shared();
                s.eof = false;
                s.playing = paused;
                s.pos_at = Some(Instant::now());
            }
        }
        Cmd::SeekPreview(seconds) => seek_to(engine, seconds, false),
        Cmd::SeekExact(seconds) => {
            engine.deferred_preview = None;
            seek_to(engine, seconds, true);
        }
        Cmd::SetVolume(volume) => {
            let mut s = lock_shared();
            s.volume = volume.clamp(0, 100);
            drop(s);
            set_double(engine.mpv, "volume", volume.clamp(0, 100) as f64);
        }
        Cmd::Close => {
            command(engine.mpv, &["stop"]);
            engine.opened_at = None;
            engine.video = (0, 0);
            engine.duration = 0.0;
            engine.force_until = None;
            engine.dragging = false;
            engine.playing = false;
            engine.audio_only = false;
            engine.last_publish = None;
            let mut s = lock_shared();
            s.playing = false;
            s.loading = false;
            s.eof = false;
            s.frame = None;
            s.spare = None;
            s.pos_base = 0.0;
            s.pos_at = None;
        }
        Cmd::Wake => {}
    }
}

fn seek_to(engine: &mut Engine, seconds: f64, exact: bool) {
    let target = if engine.duration > 0.0 {
        seconds.clamp(0.0, engine.duration)
    } else {
        seconds.max(0.0)
    };
    let paused = get_flag(engine.mpv, "pause").unwrap_or(false);
    let now = Instant::now();
    engine.dragging = !exact;
    engine.playing = !paused;
    engine.target = render_target(engine.video, engine.dragging);
    // Previews are exact too: a keyframe seek can land seconds behind the requested point
    // (or at 0 for long-GOP files), which shows completely wrong frames while dragging.
    // Low-resolution rendering keeps the exact preview responsive.
    let _ = exact;
    command(engine.mpv, &["seek", &format!("{target:.3}"), "absolute+exact"]);
    engine.force_until = Some(now + Duration::from_secs(2));
    engine.next_force = now;
    let mut s = lock_shared();
    // Never show the loading overlay for a seek; keep the current frame until the new one
    // arrives. The UI clock is pinned to the target until a fresh frame confirms the seek.
    begin_seek(&mut s, target, now);
    s.eof = false;
    s.playing = !paused;
}

fn poll(engine: &mut Engine) {
    let now = Instant::now();
    let mut s = lock_shared();

    if let Some(duration) = get_double(engine.mpv, "duration") {
        if duration > 0.0 && (duration - engine.duration).abs() > 0.001 {
            engine.duration = duration;
            s.duration = duration;
        }
    }
    if let Some(pos) = get_double(engine.mpv, "time-pos") {
        if s.seeking {
            // mpv keeps reporting the old playback time for a while after an asynchronous
            // seek. Never let that reach the UI: the exposed position stays exactly on the
            // requested target until a new frame arrived and time-pos is close for two
            // consecutive polls (or a short safety timeout expires).
            let target = s.seek_target;
            if (pos - target).abs() <= 0.4 {
                s.seek_near = s.seek_near.saturating_add(1);
            } else {
                s.seek_near = 0;
            }
            let frame_arrived = s.seq > s.seek_frame_seq;
            let elapsed = s.seek_started.map(|t| now.duration_since(t)).unwrap_or_default();
            let complete = (s.seek_near >= 2 && frame_arrived)
                || elapsed > Duration::from_millis(750);
            if complete {
                s.seeking = false;
                // Finish exactly on the requested frame and stop extrapolating until the next
                // poll. If the UI thread was briefly busy, adding the whole elapsed time to
                // the target made the handle overshoot and then step back.
                s.pos_base = target;
                s.pos_at = None;
            } else {
                s.pos_base = target;
                s.pos_at = Some(now);
            }
        } else {
            let next = pos.clamp(0.0, if engine.duration > 0.0 { engine.duration } else { pos });
            // Playback time is monotonic between our seeks. mpv occasionally reports a
            // slightly older value right after a seek/underrun; accepting it made the handle
            // visibly jerk back. Intentional backward seeks go through `begin_seek`, which
            // resets `pos_base` explicitly.
            if !(engine.playing && next + 0.02 < s.pos_base) {
                s.pos_base = next;
            }
            s.pos_at = Some(now);
        }
    }

    let eof = get_flag(engine.mpv, "eof-reached").unwrap_or(false);
    if eof {
        let was_eof = s.eof;
        engine.playing = false;
        s.eof = true;
        s.playing = false;
        if engine.duration > 0.0 {
            s.pos_base = engine.duration;
            s.pos_at = Some(now);
        }
        if !was_eof {
            // Stop exactly on the final frame; the UI clock must show duration/duration.
            set_flag(engine.mpv, "pause", true);
        }
    } else {
        s.eof = false;
        if let Some(paused) = get_flag(engine.mpv, "pause") {
            engine.playing = !paused;
            s.playing = !paused;
            if paused {
                s.pos_at = Some(now);
            }
        }
    }

    let width = get_i64(engine.mpv, "width").unwrap_or(0).max(1) as u32;
    let height = get_i64(engine.mpv, "height").unwrap_or(0).max(1) as u32;
    if width > 1 && height > 1 {
        if engine.video != (width, height) {
            engine.video = (width, height);
            engine.target = render_target(engine.video, engine.dragging);
            engine.force_until = Some(now + Duration::from_millis(300));
            engine.next_force = now;
        }
        s.has_video = true;
    } else if engine.duration > 0.0 && engine.opened_at.is_some() {
        // Audio-only file: no video frame will ever arrive, so the spinner must go away when
        // the duration becomes known.
        engine.audio_only = true;
        s.has_video = false;
        s.loading = false;
    }

    // Safety net: never leave the overlay stuck on "Loading media" when a file cannot be
    // decoded or a live stream reports no duration.
    if s.loading && engine.opened_at.is_some_and(|t| now.duration_since(t) > Duration::from_secs(10)) {
        s.loading = false;
    }
}

/// Fit the video into at most 720 px width. The width is rounded up to a multiple of 16 so the
/// RGBA stride (width * 4) stays 64-byte aligned for mpv's software scaler.
fn render_size(video_w: u32, video_h: u32, max_w: f64) -> (u32, u32) {
    let scale = (max_w / video_w as f64).min(1.0);
    // Round the width up to a multiple of 16 so the RGBA stride stays 64-byte aligned, then
    // derive the height from the aligned width to keep the aspect ratio exact.
    let w = ((video_w as f64 * scale).round() as u32).max(16).next_multiple_of(16);
    let h = ((video_h as f64 * (w as f64 / video_w as f64)).round() as u32).max(2) & !1;
    (w, h)
}

/// True when the rendered surface is essentially black. mpv clears the video output while a
/// seek is being processed; publishing that would flash a black rectangle instead of keeping
/// the previous frame on screen.
fn is_blank_frame(buffer: &[u8]) -> bool {
    let mut lit = 0u32;
    // Sample every 8th pixel: a normal frame has plenty of non-black samples, while the empty
    // seek surface is all zeroes.
    for px in buffer.chunks_exact(4).step_by(8) {
        if px[0] > 8 || px[1] > 8 || px[2] > 8 {
            lit += 1;
        }
    }
    lit < 4
}

fn take_render_buffer(width: u32, height: u32) -> Vec<u8> {
    let size = (width as usize) * (height as usize) * 4;
    let mut s = lock_shared();
    if let Some(buf) = s.spare.take() {
        if buf.len() == size {
            return buf;
        }
    }
    vec![0u8; size]
}

fn render_frame(engine: &mut Engine) {
    // Nothing is loaded (or the player is closed): mpv would just hand back a black frame,
    // and painting it would dismiss the initial loading spinner too early.
    if engine.render.is_null() || engine.opened_at.is_none() {
        return;
    }
    let (width, height) = engine.target;
    let mut buffer = take_render_buffer(width, height);
    let mut size = [width as c_int, height as c_int];
    let format = b"rgb0\0".as_ptr() as *mut c_void;
    let mut stride: usize = width as usize * 4;
    let pointer = buffer.as_mut_ptr() as *mut c_void;
    let mut block_for_target_time: c_int = 0;
    let mut params = [
        MpvRenderParam {
            type_: MPV_RENDER_PARAM_SW_SIZE,
            data: size.as_mut_ptr() as *mut c_void,
        },
        MpvRenderParam {
            type_: MPV_RENDER_PARAM_SW_FORMAT,
            data: format,
        },
        MpvRenderParam {
            type_: MPV_RENDER_PARAM_SW_STRIDE,
            data: &mut stride as *mut usize as *mut c_void,
        },
        MpvRenderParam {
            type_: MPV_RENDER_PARAM_SW_POINTER,
            data: pointer,
        },
        MpvRenderParam {
            type_: MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME,
            data: &mut block_for_target_time as *mut c_int as *mut c_void,
        },
        MpvRenderParam {
            type_: 0,
            data: std::ptr::null_mut(),
        },
    ];

    let rc = unsafe { mpv_render_context_render(engine.render, params.as_mut_ptr()) };
    if rc < 0 {
        log::warn!("player: mpv_render_context_render failed: {rc}");
        return;
    }

    // mpv's "rgb0" leaves the fourth byte unspecified; Slint's RGBA image needs opaque alpha.
    for alpha in buffer.chunks_exact_mut(4).map(|p| &mut p[3]) {
        *alpha = 255;
    }

    // A seek in progress may hand us a cleared (black) surface before the target frame is
    // decoded. Keep the previous image instead of flashing black; the spinner is never shown.
    if engine.force_until.is_some() && is_blank_frame(&buffer) {
        let mut s = lock_shared();
        if s.spare.is_none() {
            s.spare = Some(buffer);
        }
        return;
    }

    // A frame counter isn't exposed by the render API. Hash a sparse sample of the pixels:
    // identical redraws are skipped (no window repaint), while a genuinely new frame with the
    // same time-pos (the usual keyframe-preview -> exact-seek handoff) is always published.
    let mut hash = 0xcbf29ce484222325u64;
    for &byte in buffer.iter().step_by(64) {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    if engine.last_publish == Some((hash, width, height)) {
        let mut s = lock_shared();
        if s.spare.is_none() {
            s.spare = Some(buffer);
        }
        return;
    }

    let mut s = lock_shared();
    let seq = s.seq + 1;
    s.seq = seq;
    if let Some(old) = s.frame.take() {
        if s.spare.is_none() {
            s.spare = Some(old.rgba);
        }
    }
    s.frame = Some(Frame { width, height, rgba: buffer });
    engine.last_publish = Some((hash, width, height));
    if engine.video.0 > 1 && engine.video.1 > 1 {
        // The first real video frame: dismiss the opening spinner. (A seek never turns it
        // back on, and audio-only files clear it from `poll` instead.)
        s.loading = false;
        s.has_video = true;
    }
}

// -------------------------------------------------------------------------------------------
// UI side
// -------------------------------------------------------------------------------------------

thread_local! {
    static TICK: std::cell::RefCell<Option<slint::Timer>> =
        const { std::cell::RefCell::new(None) };
}

fn ensure_tick(window: &AppWindow) {
    TICK.with(|slot| {
        if slot.borrow().is_some() {
            return;
        }
        let weak = window.as_weak();
        let timer = slint::Timer::default();
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(33),
            move || {
                let Some(window) = weak.upgrade() else { return };
                tick(&window);
            },
        );
        *slot.borrow_mut() = Some(timer);
    });
}

fn tick(window: &AppWindow) {
    // Snapshot only what the UI needs; never call libmpv from here.
    let (frame, playing, loading, has_video, duration, volume, position) = {
        let mut s = lock_shared();
        let frame = s.frame.take();
        let position = if s.seeking {
            // Pinned: during a seek neither mpv's old clock nor the local extrapolation may
            // move the handle away from the requested target.
            s.seek_target
        } else if s.playing {
            s.pos_base + s.pos_at.map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0)
        } else {
            s.pos_base
        };
        let position = if s.duration > 0.0 {
            position.min(s.duration)
        } else {
            position
        };
        (
            frame,
            s.playing,
            s.loading,
            s.has_video,
            s.duration,
            s.volume,
            position,
        )
    };

    if let Some(frame) = frame {
        let buffer =
            SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&frame.rgba, frame.width, frame.height);
        window.set_player_frame(slint::Image::from_rgba8(buffer));
        let mut s = lock_shared();
        if s.spare.is_none() {
            s.spare = Some(frame.rgba);
        }
    }

    if window.get_player_playing() != playing {
        window.set_player_playing(playing);
    }
    if window.get_player_loading() != loading {
        window.set_player_loading(loading);
    }
    if window.get_player_has_video() != has_video {
        window.set_player_has_video(has_video);
    }
    let duration_i = duration.round() as i32;
    if window.get_player_duration() != duration_i {
        window.set_player_duration(duration_i);
    }
    if window.get_player_volume() != volume {
        window.set_player_volume(volume);
    }
    // Only touch the position property when it actually moved: setting it to the same value
    // every tick marks the whole window dirty and burns CPU while paused.
    if (window.get_player_position() - position as f32).abs() >= 0.002 {
        window.set_player_position(position as f32);
    }
}

fn display_title(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Media".to_string())
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
pub fn open(window: &AppWindow, path: &str, title: &str, _kind: &str) {
    // Voice/audio/video-note playback is inline in the bubble. This full-screen player is only
    // for regular videos (and archived media that has no row to play into).
    window.set_player_compact(false);
    window.set_player_video_note(false);
    inline_stop();
    let title = if title.is_empty() {
        display_title(path)
    } else {
        title.to_string()
    };
    let volume = window.get_player_volume().clamp(0, 100);

    window.set_player_title(title.into());
    window.set_player_has_video(true);
    window.set_player_duration(0);
    window.set_player_position(0.0);
    window.set_player_playing(true);
    window.set_player_loading(true);
    window.set_player_visible(true);

    {
        let mut s = lock_shared();
        s.volume = volume;
        s.seq = 0;
        s.frame = None;
        s.spare = None;
    }
    send(Cmd::Open(path.to_string()));
    ensure_tick(window);
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
pub fn toggle(_window: &AppWindow) {
    send(Cmd::Toggle);
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn show_seek_position(window: &AppWindow, seconds: f64) {
    // Update the clock immediately and pin it there until the backend confirms the seek.
    {
        let mut s = lock_shared();
        begin_seek(&mut s, seconds, Instant::now());
    }
    window.set_player_position(seconds as f32);
}

/// Fast keyframe seek while the user drags the timeline. The displayed position moves at once
/// and the previous frame stays on screen until mpv delivers the keyframe.
#[cfg(any(target_os = "linux", target_os = "windows"))]
pub fn seek_preview(window: &AppWindow, seconds: f32) {
    let seconds = seconds.max(0.0) as f64;
    show_seek_position(window, seconds);
    send(Cmd::SeekPreview(seconds));
}

/// Precise seek when the pointer is released; restores the normal render resolution.
#[cfg(any(target_os = "linux", target_os = "windows"))]
pub fn seek_commit(window: &AppWindow, seconds: f32) {
    let seconds = seconds.max(0.0) as f64;
    show_seek_position(window, seconds);
    send(Cmd::SeekExact(seconds));
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
pub fn close(window: &AppWindow) {
    send(Cmd::Close);
    {
        let mut s = lock_shared();
        s.playing = false;
        s.loading = false;
        s.frame = None;
        s.spare = None;
        s.seq = 0;
        s.seeking = false;
    }
    window.set_player_visible(false);
    window.set_player_playing(false);
    window.set_player_loading(false);
    TICK.with(|slot| {
        *slot.borrow_mut() = None;
    });
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
pub fn set_volume(window: &AppWindow, volume: i32) {
    let volume = volume.clamp(0, 100);
    window.set_player_volume(volume);
    send(Cmd::SetVolume(volume));
}


// -------------------------------------------------------------------------------------------
// Inline playback for voice/audio messages and video notes.
//
// A second, lightweight mpv core owns only the currently playing bubble. Audio-only files use
// mpv without touching the video output; video notes get a small 320x320 software surface that
// the conversation row paints inside its circular clip. No overlay/full-screen is involved.
// -------------------------------------------------------------------------------------------

struct InlineShared {
    active: bool,
    chat_id: i64,
    message_id: i64,
    playing: bool,
    position: f64,
    duration: f64,
    volume: i32,
    video_note: bool,
    frame_seq: u64,
    frame: Option<Frame>,
}

impl InlineShared {
    fn new() -> Self {
        Self {
            active: false,
            chat_id: 0,
            message_id: 0,
            playing: false,
            position: 0.0,
            duration: 0.0,
            volume: 80,
            video_note: false,
            frame_seq: 0,
            frame: None,
        }
    }
}

fn inline_shared() -> &'static Mutex<InlineShared> {
    static SHARED: OnceLock<Mutex<InlineShared>> = OnceLock::new();
    SHARED.get_or_init(|| Mutex::new(InlineShared::new()))
}

fn lock_inline() -> std::sync::MutexGuard<'static, InlineShared> {
    inline_shared().lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Debug, Clone)]
enum InlineCmd {
    Open {
        chat_id: i64,
        message_id: i64,
        path: String,
        kind: String,
        volume: i32,
    },
    Toggle,
    Pause,
    Seek(f64),
    SetVolume(i32),
    Stop,
    Wake,
}

static INLINE_WAKE_TX: Mutex<Option<Sender<InlineCmd>>> = Mutex::new(None);

extern "C" fn inline_update_cb(_ctx: *mut c_void) {
    if let Ok(slot) = INLINE_WAKE_TX.lock() {
        if let Some(tx) = slot.as_ref() {
            let _ = tx.send(InlineCmd::Wake);
        }
    }
}

fn spawn_inline_engine() -> Sender<InlineCmd> {
    let (tx, rx) = mpsc::channel();
    if let Err(err) = std::thread::Builder::new()
        .name("mpv-inline".into())
        .spawn(move || inline_loop(rx))
    {
        log::error!("inline player: failed to start thread: {err}");
    }
    tx
}

fn inline_send(cmd: InlineCmd) {
    let wants_engine = matches!(cmd, InlineCmd::Open { .. });
    let mut slot = INLINE_WAKE_TX.lock().unwrap_or_else(|e| e.into_inner());
    if slot.is_none() {
        if !wants_engine {
            return;
        }
        *slot = Some(spawn_inline_engine());
    }
    let sender = slot.as_ref().expect("just ensured").clone();
    if sender.send(cmd.clone()).is_err() {
        *slot = None;
        if wants_engine {
            let sender = spawn_inline_engine();
            *slot = Some(sender.clone());
            let _ = sender.send(cmd);
        }
    }
}

struct InlineEngine {
    mpv: *mut c_void,
    render: *mut c_void,
    video_note: bool,
    opened_at: Option<Instant>,
    force_until: Option<Instant>,
    next_force: Instant,
    next_poll: Instant,
}

fn inline_loop(rx: mpsc::Receiver<InlineCmd>) {
    log::warn!("player: inline mpv engine started");
    let mpv = unsafe { mpv_create() };
    if mpv.is_null() {
        log::error!("inline player: mpv_create failed");
        return;
    }
    set_option(mpv, "config", "no");
    set_option(mpv, "vo", "libmpv");
    set_option(mpv, "hwdec", "no");
    set_option(mpv, "idle", "yes");
    set_option(mpv, "keep-open", "yes");
    set_option(mpv, "terminal", "no");
    set_option(mpv, "input-default-bindings", "no");
    set_option(mpv, "input-vo-keyboard", "no");
    set_option(mpv, "load-scripts", "no");
    set_option(mpv, "osc", "no");
    set_option(mpv, "osd-level", "0");
    set_option(mpv, "audio-display", "no");
    set_option(mpv, "sub-auto", "no");
    set_option(mpv, "hr-seek", "no");
    set_option(mpv, "cache", "no");
    set_option(mpv, "demuxer-readahead-secs", "0");
    set_option(mpv, "panscan", "1.0");
    set_option(mpv, "audio-client-name", "mortal");
    #[cfg(target_os = "linux")]
    set_option(mpv, "ao", "pipewire,pulse,alsa");
    #[cfg(target_os = "windows")]
    set_option(mpv, "ao", "wasapi");

    if unsafe { mpv_initialize(mpv) } < 0 {
        log::error!("inline player: mpv_initialize failed");
        unsafe { mpv_terminate_destroy(mpv) };
        return;
    }
    let mut render: *mut c_void = std::ptr::null_mut();
    let api = b"sw\0".as_ptr() as *mut c_void;
    let mut params = [
        MpvRenderParam { type_: MPV_RENDER_PARAM_API_TYPE, data: api },
        MpvRenderParam { type_: 0, data: std::ptr::null_mut() },
    ];
    if unsafe { mpv_render_context_create(&mut render, mpv, params.as_mut_ptr()) } < 0
        || render.is_null()
    {
        log::error!("inline player: render context creation failed");
        unsafe { mpv_terminate_destroy(mpv) };
        return;
    }
    unsafe {
        mpv_render_context_set_update_callback(render, Some(inline_update_cb), std::ptr::null_mut());
    }

    let mut engine = InlineEngine {
        mpv,
        render,
        video_note: false,
        opened_at: None,
        force_until: None,
        next_force: Instant::now(),
        next_poll: Instant::now(),
    };

    let mut idle_since = Instant::now();
    loop {
        let mut queued = Vec::new();
        match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(cmd) => queued.push(cmd),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        while let Ok(cmd) = rx.try_recv() {
            queued.push(cmd);
        }
        let mut latest_seek: Option<f64> = None;
        let mut got_command = false;
        for cmd in queued {
            match cmd {
                InlineCmd::Wake => {}
                InlineCmd::Seek(seconds) => {
                    latest_seek = Some(seconds);
                    got_command = true;
                }
                cmd => {
                    got_command = true;
                    inline_handle(&mut engine, cmd);
                }
            }
        }
        if let Some(seconds) = latest_seek {
            inline_seek_to(&mut engine, seconds);
        }
        if got_command {
            idle_since = Instant::now();
        }

        let now = Instant::now();
        if engine.video_note && engine.force_until.is_some_and(|until| now >= engine.next_force && now < until) {
            engine.next_force = now + Duration::from_millis(20);
            inline_render_frame(&mut engine, true);
        } else if engine.video_note {
            let flags = unsafe { mpv_render_context_update(engine.render) };
            if flags & MPV_RENDER_UPDATE_FRAME != 0 {
                inline_render_frame(&mut engine, false);
            }
        }

        if now >= engine.next_poll {
            inline_poll(&mut engine, now);
            engine.next_poll = now + Duration::from_millis(50);
            if engine.force_until.is_some_and(|until| now >= until) {
                engine.force_until = None;
            }
        }
        if engine.opened_at.is_none()
            && Instant::now().duration_since(idle_since) > Duration::from_secs(5)
        {
            // The bubble/voice clip is closed and the core has been idle for a while: release
            // the render context and mpv handle. Opening the next clip lazily recreates it.
            break;
        }
    }

    unsafe {
        mpv_render_context_free(render);
        mpv_terminate_destroy(mpv);
    }
    log::warn!("player: inline mpv engine released after idle");
}

fn inline_handle(engine: &mut InlineEngine, cmd: InlineCmd) {
    match cmd {
        InlineCmd::Open { chat_id, message_id, path, kind, volume } => {
            engine.video_note = kind == "video_note";
            engine.opened_at = Some(Instant::now());
            engine.force_until = None;
            command(engine.mpv, &["stop"]);
            command(engine.mpv, &["set", "vid", if engine.video_note { "auto" } else { "no" }]);
            set_double(engine.mpv, "volume", volume.clamp(0, 100) as f64);
            command(engine.mpv, &["loadfile", &path]);
            set_flag(engine.mpv, "pause", false);
            let mut s = lock_inline();
            s.active = true;
            s.chat_id = chat_id;
            s.message_id = message_id;
            s.playing = true;
            s.position = 0.0;
            s.duration = 0.0;
            s.volume = volume.clamp(0, 100);
            s.video_note = engine.video_note;
            s.frame_seq = 0;
            s.frame = None;
        }
        InlineCmd::Toggle => {
            let paused = get_flag(engine.mpv, "pause").unwrap_or(false);
            set_flag(engine.mpv, "pause", !paused);
            let eof = get_flag(engine.mpv, "eof-reached").unwrap_or(false);
            if eof && paused {
                command(engine.mpv, &["seek", "0", "absolute+exact"]);
                set_flag(engine.mpv, "pause", false);
            }
            let mut s = lock_inline();
            s.playing = !paused;
            s.position = get_double(engine.mpv, "time-pos").unwrap_or(s.position);
        }
        InlineCmd::Pause => {
            set_flag(engine.mpv, "pause", true);
            let mut s = lock_inline();
            s.playing = false;
            s.position = get_double(engine.mpv, "time-pos").unwrap_or(s.position);
        }
        InlineCmd::Seek(seconds) => inline_seek_to(engine, seconds),
        InlineCmd::SetVolume(volume) => {
            let volume = volume.clamp(0, 100);
            set_double(engine.mpv, "volume", volume as f64);
            lock_inline().volume = volume;
        }
        InlineCmd::Stop => {
            command(engine.mpv, &["stop"]);
            engine.opened_at = None;
            let mut s = lock_inline();
            s.active = false;
            s.playing = false;
            s.frame = None;
            s.frame_seq = 0;
        }
        InlineCmd::Wake => {}
    }
}

fn inline_seek_to(engine: &mut InlineEngine, seconds: f64) {
    let duration = lock_inline().duration;
    let target = if duration > 0.0 {
        seconds.clamp(0.0, duration)
    } else {
        seconds.max(0.0)
    };
    command(engine.mpv, &["seek", &format!("{target:.3}"), "absolute+exact"]);
    let now = Instant::now();
    engine.force_until = Some(now + Duration::from_secs(1));
    engine.next_force = now;
    let mut s = lock_inline();
    s.position = target;
    s.playing = !get_flag(engine.mpv, "pause").unwrap_or(false);
}

fn inline_poll(engine: &mut InlineEngine, now: Instant) {
    let mut s = lock_inline();
    if !s.active {
        return;
    }
    // Right after `loadfile`, mpv can still expose the previous file's time-pos/duration for a
    // few frames. Ignore that window, otherwise a 2 s voice note can start at 0:02/0:02 with
    // a full progress bar.
    if engine.opened_at.is_some_and(|t| now.duration_since(t) < Duration::from_millis(300)) {
        return;
    }
    let duration = get_double(engine.mpv, "duration").unwrap_or(0.0);
    if duration <= 0.0 {
        return;
    }
    let position = get_double(engine.mpv, "time-pos").unwrap_or(0.0).clamp(0.0, duration);
    let paused = get_flag(engine.mpv, "pause").unwrap_or(false);
    let eof = get_flag(engine.mpv, "eof-reached").unwrap_or(false);
    s.duration = duration;
    s.position = position;
    s.playing = !paused && !eof;
    if eof {
        // Finished clips return to idle: no full bar or 0:02/0:02 on the row after it ends.
        s.active = false;
        s.playing = false;
        s.position = 0.0;
        s.frame = None;
        s.frame_seq = 0;
    }
}

fn inline_render_frame(engine: &mut InlineEngine, forced: bool) {
    if engine.render.is_null() || !engine.video_note {
        return;
    }
    let (width, height) = (320u32, 320u32);
    let mut buffer = vec![0u8; width as usize * height as usize * 4];
    let mut size = [width as c_int, height as c_int];
    let format = b"rgb0\0".as_ptr() as *mut c_void;
    let mut stride: usize = width as usize * 4;
    let pointer = buffer.as_mut_ptr() as *mut c_void;
    let mut block_for_target_time: c_int = 0;
    let mut params = [
        MpvRenderParam { type_: MPV_RENDER_PARAM_SW_SIZE, data: size.as_mut_ptr() as *mut c_void },
        MpvRenderParam { type_: MPV_RENDER_PARAM_SW_FORMAT, data: format },
        MpvRenderParam { type_: MPV_RENDER_PARAM_SW_STRIDE, data: &mut stride as *mut usize as *mut c_void },
        MpvRenderParam { type_: MPV_RENDER_PARAM_SW_POINTER, data: pointer },
        MpvRenderParam { type_: MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME, data: &mut block_for_target_time as *mut c_int as *mut c_void },
        MpvRenderParam { type_: 0, data: std::ptr::null_mut() },
    ];
    let rc = unsafe { mpv_render_context_render(engine.render, params.as_mut_ptr()) };
    if rc < 0 {
        return;
    }
    for alpha in buffer.chunks_exact_mut(4).map(|p| &mut p[3]) {
        *alpha = 255;
    }
    if engine.force_until.is_some() && is_blank_frame(&buffer) {
        return;
    }
    let hash = {
        let mut h = 0xcbf29ce484222325u64;
        for &byte in buffer.iter().step_by(64) {
            h ^= byte as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        h
    };
    let mut s = lock_inline();
    if !s.active {
        return;
    }
    s.frame_seq += 1;
    s.frame = Some(Frame { width, height, rgba: buffer });
    let _ = (forced, hash);
}

// -------------------------------------------------------------------------------------------
// UI side of inline playback: pushes the current position/frame into just the active row.
// -------------------------------------------------------------------------------------------

thread_local! {
    static INLINE_TICK: std::cell::RefCell<Option<slint::Timer>> =
        const { std::cell::RefCell::new(None) };
    static INLINE_LAST_SEQ: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static INLINE_LAST_ROW: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}

fn inline_clock(seconds: f64) -> String {
    let s = seconds.max(0.0).round() as i64;
    format!("{}:{:02}", s / 60, s % 60)
}

fn inline_clear_stale_rows(window: &AppWindow, keep: Option<i64>) {
    use slint::Model as _;
    let model = window.get_open_chat_messages();
    let Some(vec_model) = model.as_any().downcast_ref::<slint::VecModel<crate::MessageItem>>() else {
        return;
    };
    for i in 0..vec_model.row_count() {
        let Some(mut item) = vec_model.row_data(i) else { continue };
        if !item.inline_active {
            continue;
        }
        if Some(item.message_id.parse::<i64>().unwrap_or(0)) == keep {
            continue;
        }
        item.inline_active = false;
        item.inline_playing = false;
        item.inline_progress = 0.0;
        item.inline_time_label = slint::SharedString::default();
        item.inline_has_frame = false;
        item.inline_frame = slint::Image::default();
        vec_model.set_row_data(i, item);
    }
}

fn inline_update_row(window: &AppWindow) {
    let (active, message_id, playing, position, duration, video_note, seq, frame) = {
        let mut s = lock_inline();
        let frame = if s.frame_seq != INLINE_LAST_SEQ.with(|v| v.get()) {
            INLINE_LAST_SEQ.with(|v| v.set(s.frame_seq));
            s.frame.take()
        } else {
            None
        };
        (s.active, s.message_id, s.playing, s.position, s.duration, s.video_note, s.frame_seq, frame)
    };

    let last_row = INLINE_LAST_ROW.with(|v| v.get());
    if !active {
        if last_row != 0 {
            inline_clear_stale_rows(window, None);
            INLINE_LAST_ROW.with(|v| v.set(0));
        }
        return;
    }
    if last_row != message_id {
        inline_clear_stale_rows(window, Some(message_id));
        INLINE_LAST_ROW.with(|v| v.set(message_id));
    }
    let progress = if duration > 0.0 { (position / duration).clamp(0.0, 1.0) } else { 0.0 };
    let label = if duration > 0.0 {
        format!("{} / {}", inline_clock(position), inline_clock(duration))
    } else {
        inline_clock(position)
    };
    let image = frame.and_then(|f| {
        if !video_note || f.width == 0 || f.height == 0 {
            return None;
        }
        let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
            &f.rgba,
            f.width,
            f.height,
        );
        Some(slint::Image::from_rgba8(buffer))
    });
    let _ = seq;
    inline_mark_row(window, message_id, true, playing, progress as f32, label, image);
}

fn inline_mark_row(
    window: &AppWindow,
    message_id: i64,
    active: bool,
    playing: bool,
    progress: f32,
    time_label: String,
    image: Option<slint::Image>,
) {
    use slint::Model as _;
    let model = window.get_open_chat_messages();
    let Some(vec_model) = model.as_any().downcast_ref::<slint::VecModel<crate::MessageItem>>() else {
        return;
    };
    for i in 0..vec_model.row_count() {
        let Some(mut item) = vec_model.row_data(i) else { continue };
        if item.message_id.as_str() != message_id.to_string() {
            continue;
        }
        let mut changed = false;
        if item.inline_active != active {
            item.inline_active = active;
            changed = true;
        }
        if item.inline_playing != playing {
            item.inline_playing = playing;
            changed = true;
        }
        if (item.inline_progress - progress).abs() > 0.001 {
            item.inline_progress = progress;
            changed = true;
        }
        if item.inline_time_label.as_str() != time_label {
            item.inline_time_label = time_label.into();
            changed = true;
        }
        if let Some(image) = image {
            item.inline_frame = image;
            item.inline_has_frame = true;
            changed = true;
        }
        if changed {
            vec_model.set_row_data(i, item);
        }
        return;
    }
}

fn ensure_inline_tick(window: &AppWindow) {
    INLINE_TICK.with(|slot| {
        if slot.borrow().is_some() {
            return;
        }
        let weak = window.as_weak();
        let timer = slint::Timer::default();
        timer.start(slint::TimerMode::Repeated, Duration::from_millis(33), move || {
            if let Some(window) = weak.upgrade() {
                inline_update_row(&window);
            }
        });
        *slot.borrow_mut() = Some(timer);
    });
}

pub fn inline_start(
    window: &AppWindow,
    path: &str,
    chat_id: i64,
    message_id: i64,
    kind: &str,
    title: &str,
) {
    let _ = title;
    let volume = window.get_player_volume().clamp(0, 100);
    // Reset immediately, before the player thread starts the new file. Otherwise the row can
    // keep showing the previous clip's 100% progress for a tick or two.
    {
        let mut s = lock_inline();
        s.active = true;
        s.chat_id = chat_id;
        s.message_id = message_id;
        s.playing = true;
        s.position = 0.0;
        s.duration = 0.0;
        s.volume = volume;
        s.video_note = kind == "video_note";
        s.frame_seq = 0;
        s.frame = None;
    }
    // Clear any previous row right away instead of waiting for the next poll tick.
    inline_clear_stale_rows(window, Some(message_id));
    inline_send(InlineCmd::Open {
        chat_id,
        message_id,
        path: path.to_string(),
        kind: kind.to_string(),
        volume,
    });
    ensure_inline_tick(window);
}

pub fn inline_toggle() {
    inline_send(InlineCmd::Toggle);
}

pub fn inline_pause() {
    inline_send(InlineCmd::Pause);
}

pub fn inline_seek_fraction(fraction: f32) {
    let fraction = fraction.clamp(0.0, 1.0) as f64;
    let duration = lock_inline().duration;
    if duration > 0.0 {
        inline_send(InlineCmd::Seek(fraction * duration));
    }
}

pub fn inline_stop() {
    inline_send(InlineCmd::Stop);
}

pub fn inline_active_message() -> Option<(i64, i64)> {
    let s = lock_inline();
    if s.active {
        Some((s.chat_id, s.message_id))
    } else {
        None
    }
}
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
pub use linux::{
    close, inline_active_message, inline_pause, inline_seek_fraction, inline_start, inline_stop,
    inline_toggle, open, seek_commit, seek_preview, set_volume, toggle,
};

// -------------------------------------------------------------------------------------------
// Non-Linux fallback: no bundled libmpv, hand the file to the system's default application.
// -------------------------------------------------------------------------------------------

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn open(_window: &AppWindow, path: &str, _title: &str, _kind: &str) {
    let _ = std::process::Command::new("open").arg(path).spawn();
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn toggle(_window: &AppWindow) {}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn inline_pause() {}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn seek_preview(_window: &AppWindow, _seconds: f32) {}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn seek_commit(_window: &AppWindow, _seconds: f32) {}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn close(_window: &AppWindow) {}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn set_volume(_window: &AppWindow, _volume: i32) {}

