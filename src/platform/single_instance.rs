//! One running instance per user.
//!
//! TDLib keeps a single SQLite/binlog database per data directory. Launching a second Mortal
//! while the first is still running can leave the second process waiting on the database and
//! looking like an endless "Connecting…". A PID lock in the app-data folder prevents that;
//! a stale lock left by a crash is detected by checking whether the PID is alive.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::OnceLock;

static LOCK_FILE: OnceLock<std::fs::File> = OnceLock::new();

pub fn acquire() -> bool {
    let path = lock_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    for _ in 0..2 {
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                let _ = writeln!(file, "{}", std::process::id());
                let _ = LOCK_FILE.set(file);
                return true;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                if lock_is_live(&path) {
                    return false;
                }
                // Stale lock from a killed process.
                let _ = fs::remove_file(&path);
            }
            Err(_) => return true,
        }
    }
    true
}

fn lock_path() -> PathBuf {
    crate::platform::files::app_data_dir().join("mortal.lock")
}

fn lock_is_live(path: &PathBuf) -> bool {
    let Ok(text) = fs::read_to_string(path) else { return false };
    let Ok(pid) = text.trim().parse::<u32>() else { return false };
    process_is_alive(pid)
}

#[cfg(target_os = "windows")]
fn process_is_alive(pid: u32) -> bool {
    use std::ffi::c_void;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            return false;
        }
        CloseHandle(handle);
        true
    }
}

#[cfg(target_os = "linux")]
fn process_is_alive(pid: u32) -> bool {
    std::path::Path::new("/proc").join(pid.to_string()).exists()
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn process_is_alive(_pid: u32) -> bool {
    true
}

/// If a second launch is rejected, bring the existing window forward instead of silently
/// doing nothing. Windows is the primary target; Linux falls back to a clear stderr message.
pub fn focus_existing() {
    #[cfg(target_os = "windows")]
    {
        use std::ffi::c_void;
        #[link(name = "user32")]
        extern "system" {
            fn FindWindowW(class: *const u16, title: *const u16) -> *mut c_void;
            fn ShowWindow(window: *mut c_void, command: i32) -> i32;
            fn SetForegroundWindow(window: *mut c_void) -> i32;
            fn MessageBoxW(
                owner: *mut c_void,
                text: *const u16,
                caption: *const u16,
                flags: u32,
            ) -> i32;
        }
        fn wide(value: &str) -> Vec<u16> {
            value.encode_utf16().chain(std::iter::once(0)).collect()
        }
        unsafe {
            let title = wide("Mortal");
            let window = FindWindowW(std::ptr::null(), title.as_ptr());
            if !window.is_null() {
                ShowWindow(window, 9); // SW_RESTORE
                SetForegroundWindow(window);
                return;
            }
            let text = wide("Mortal is already running.");
            let caption = wide("Mortal");
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                caption.as_ptr(),
                0x0000_0040, // MB_ICONINFORMATION
            );
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        eprintln!("Mortal is already running.");
    }
}
