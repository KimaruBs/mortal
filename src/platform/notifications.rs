//! Desktop notifications.
//!
//! Deliberately not pulling in a notification crate (most either spin up their own D-Bus
//! connection/background thread on Linux, or wrap a large WinRT surface on Windows for a
//! feature we use maybe once a minute). Instead we go straight to each OS's own, already-running
//! notification service:
//!   - Windows: a balloon tip on the tray icon (see platform::tray) via Shell_NotifyIconW,
//!     which we already need for the tray icon itself - no second mechanism required.
//!   - Linux: `notify-send` (part of libnotify-bin on every mainstream distro, talks to the
//!     desktop's already-running notification daemon over D-Bus - we don't open our own D-Bus
//!     connection).
//!   - macOS: `osascript -e 'display notification'` (built into the OS, no extra process stays
//!     running after the call returns).
//!
//! The work runs on a short-lived plain OS thread, NOT a tokio task: `notify` is called from the
//! Slint UI thread (main.rs::apply_event), which has no Tokio runtime context, so `tokio::spawn`
//! there panics with "there is no reactor running" and (with panic=abort in release) closes the
//! whole app. A thread also keeps a slow notifier from blocking the UI.

/// True when one of this process's windows is in the foreground. Notifications are pointless
/// (and annoying) while the user is already looking at the app.
#[cfg(target_os = "windows")]
fn app_is_foreground() -> bool {
    use std::ffi::c_void;

    extern "system" {
        fn GetForegroundWindow() -> *mut c_void;
        fn GetWindowThreadProcessId(hwnd: *mut c_void, pid: *mut u32) -> u32;
        fn GetCurrentProcessId() -> u32;
    }

    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        pid == GetCurrentProcessId()
    }
}

static SOUND_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(true);

pub fn set_sound_enabled(enabled: bool) {
    SOUND_ENABLED.store(enabled, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(target_os = "windows")]
fn play_sound() {
    extern "system" {
        fn MessageBeep(utype: u32) -> i32;
    }
    unsafe {
        let _ = MessageBeep(0xFFFF_FFFF); // MB_OK / default system sound
    }
}

pub fn notify(title: &str, body: &str) {
    #[cfg(target_os = "windows")]
    if app_is_foreground() {
        log::debug!("notification suppressed (app window is focused): {title}");
        return;
    }

    log::debug!("desktop notification: {title}: {body}");
    let title = title.to_string();
    let body = body.to_string();
    let _ = std::thread::Builder::new()
        .name("notification".into())
        .spawn(move || {
            #[cfg(target_os = "windows")]
            {
                super::tray::show_balloon(&title, &body);
                if SOUND_ENABLED.load(std::sync::atomic::Ordering::Relaxed) {
                    play_sound();
                }
            }

            #[cfg(target_os = "linux")]
            {
                let _ = std::process::Command::new("notify-send")
                    .arg(&title)
                    .arg(&body)
                    .status();
            }

            #[cfg(target_os = "macos")]
            {
                // osascript's AppleScript string literals: escape " and \ so a message containing
                // either doesn't break out of the quoted string.
                let escape = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
                let script = format!(
                    r#"display notification "{}" with title "{}""#,
                    escape(&body),
                    escape(&title)
                );
                let _ = std::process::Command::new("osascript")
                    .arg("-e")
                    .arg(script)
                    .status();
            }
        });
}
