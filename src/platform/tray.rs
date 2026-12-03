//! System tray icon.
//!
//! Windows: implemented directly against Shell_NotifyIconW (shell32.dll), the same API every
//! native Windows tray app uses - no extra crate, no extra process. This is the one truly
//! OS-specific, FFI-level piece of this file; everything else in the project is portable Rust.
//!
//! Linux and macOS: NOT implemented here on purpose rather than faked. A real tray icon on
//! Linux means either the StatusNotifierItem D-Bus interface or legacy XEmbed, and on macOS
//! means an NSStatusBar item via Objective-C/Cocoa bindings - both are substantial, desktop-
//! environment-specific surfaces I'm not going to hand-write blind without being able to build
//! and test against a real GNOME/KDE session or a real Mac. Two honest paths forward: the
//! `tray-icon` crate (handles all three platforms, actively maintained) if pulling in one more
//! dependency for this is acceptable, or implement Linux/macOS natively later as their own
//! focused pass. Until either happens, `install()` on those platforms is a no-op - the app
//! still runs and still notifies (see notifications.rs's non-Windows paths), it just has no
//! tray icon to minimize to.

#[cfg(target_os = "windows")]
mod windows_impl {
    use std::sync::OnceLock;

    #[allow(non_camel_case_types)]
    type HWND = isize;
    #[allow(non_camel_case_types)]
    type HICON = isize;

    const NIM_ADD: u32 = 0x00000000;
    const NIM_MODIFY: u32 = 0x00000001;
    const NIM_DELETE: u32 = 0x00000002;
    const NIF_ICON: u32 = 0x00000002;
    const NIF_MESSAGE: u32 = 0x00000001;
    const NIF_TIP: u32 = 0x00000004;
    const NIF_INFO: u32 = 0x00000010;

    #[repr(C)]
    struct NOTIFYICONDATAW {
        cb_size: u32,
        hwnd: HWND,
        u_id: u32,
        u_flags: u32,
        u_callback_message: u32,
        h_icon: HICON,
        sz_tip: [u16; 128],
        dw_state: u32,
        dw_state_mask: u32,
        sz_info: [u16; 256],
        u_timeout_or_version: u32,
        sz_info_title: [u16; 64],
        dw_info_flags: u32,
        guid_item: [u8; 16],
        h_balloon_icon: HICON,
    }

    extern "system" {
        fn Shell_NotifyIconW(message: u32, data: *mut NOTIFYICONDATAW) -> i32;
    }

    fn to_wide<const N: usize>(s: &str) -> [u16; N] {
        let mut buf = [0u16; N];
        for (dst, src) in buf.iter_mut().zip(s.encode_utf16().chain(std::iter::once(0))) {
            *dst = src;
        }
        buf
    }

    // The HWND the icon is attached to. In a Slint app this should be the native window handle
    // (available via slint's winit backend, `window().window_handle()` -> raw-window-handle) -
    // wired here as a cell so main.rs can supply it once the window exists.
    static HWND_CELL: OnceLock<HWND> = OnceLock::new();

    pub fn install(hwnd: isize) {
        let _ = HWND_CELL.set(hwnd);
        let mut data = base_data(hwnd);
        data.u_flags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        data.sz_tip = to_wide("Mortal");
        let ok = unsafe { Shell_NotifyIconW(NIM_ADD, &mut data) };
        log::debug!("tray icon install (hwnd={hwnd}): {ok}");
    }

    pub fn remove() {
        if let Some(&hwnd) = HWND_CELL.get() {
            let mut data = base_data(hwnd);
            unsafe {
                Shell_NotifyIconW(NIM_DELETE, &mut data);
            }
        }
    }

    pub fn show_balloon(title: &str, body: &str) {
        let Some(&hwnd) = HWND_CELL.get() else { return };
        let mut data = base_data(hwnd);
        data.u_flags = NIF_INFO;
        data.sz_info_title = to_wide(title);
        data.sz_info = to_wide(body);
        let ok = unsafe { Shell_NotifyIconW(NIM_MODIFY, &mut data) };
        log::debug!("tray balloon (hwnd={hwnd}): {ok}");
    }

    fn base_data(hwnd: HWND) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cb_size: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hwnd,
            u_id: 1,
            u_flags: 0,
            u_callback_message: 0,
            h_icon: 0, // FILL: a real HICON loaded via LoadIconW - 0 shows the default system icon
            sz_tip: [0; 128],
            dw_state: 0,
            dw_state_mask: 0,
            sz_info: [0; 256],
            u_timeout_or_version: 0,
            sz_info_title: [0; 64],
            dw_info_flags: 0,
            guid_item: [0; 16],
            h_balloon_icon: 0,
        }
    }
}

#[cfg(target_os = "windows")]
pub use windows_impl::{install, remove, show_balloon};

#[cfg(not(target_os = "windows"))]
pub fn install(_native_window_handle: isize) {
    log::info!("tray icon not implemented on this platform yet - see platform/tray.rs");
}

#[cfg(not(target_os = "windows"))]
pub fn remove() {}

#[cfg(not(target_os = "windows"))]
pub fn show_balloon(_title: &str, _body: &str) {}
