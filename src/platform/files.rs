//! Where our files live, per OS, without pulling in the `directories` crate - it's three
//! environment-variable lookups per platform and not worth a dependency for.

use std::path::{Path, PathBuf};

/// Base directory for everything this app owns: TDLib's database/files dirs, our own SQLite
/// file, logs. One folder so "delete the app's data" is one `rm -rf`, not a hunt across the
/// filesystem.
pub fn app_data_dir() -> PathBuf {
    let base = platform_base_dir();
    base.join("Mortal")
}

/// One-time rename of the pre-Mortal data directory. Must run before TDLib or SQLite opens.
/// If both directories exist, the new one wins and the old one is left untouched.
pub fn migrate_legacy_data_dir() {
    let base = platform_base_dir();
    migrate_legacy_data_dir_at(&base);
}

fn migrate_legacy_data_dir_at(base: &Path) {
    // Legacy pre-Mortal names. Kept only for one-time migration of existing sessions.
    let old = base.join("TelegramLite");
    let new = base.join("Mortal");
    if new.exists() {
        migrate_sqlite_filename(&new);
        return;
    }
    if !old.exists() {
        return;
    }
    match std::fs::rename(&old, &new) {
        Ok(()) => log::info!("migrated app data {} -> {}", old.display(), new.display()),
        Err(error) => {
            log::warn!("could not rename {} ({error}); copying instead", old.display());
            if let Err(copy_error) = copy_dir_all(&old, &new) {
                log::error!("app data migration failed: {copy_error}");
                return;
            }
        }
    }
    migrate_sqlite_filename(&new);
}

fn migrate_sqlite_filename(dir: &Path) {
    // Legacy pre-Mortal SQLite filenames; required to preserve the local archive.
    for suffix in ["", "-wal", "-shm"] {
        let old = dir.join(format!("telegram-lite.sqlite3{suffix}"));
        let new = dir.join(format!("mortal.sqlite3{suffix}"));
        if old.exists() && !new.exists() {
            if let Err(error) = std::fs::rename(&old, &new) {
                log::warn!("could not rename {}: {error}", old.display());
            }
        }
    }
}

fn copy_dir_all(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let source = entry.path();
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_all(&source, &target)?;
        } else {
            std::fs::copy(&source, &target)?;
        }
    }
    Ok(())
}

pub fn tdlib_database_dir() -> PathBuf {
    app_data_dir().join("tdlib-db")
}

pub fn tdlib_files_dir() -> PathBuf {
    app_data_dir().join("tdlib-files")
}

pub fn sqlite_path() -> PathBuf {
    app_data_dir().join("mortal.sqlite3")
}

pub fn log_dir() -> PathBuf {
    app_data_dir().join("logs")
}

/// Full copies of media from messages that were actually deleted.
pub fn archive_media_dir() -> PathBuf {
    app_data_dir().join("archive-media")
}

/// On-disk cache for downloaded avatars and message thumbnails. Keeping the original file
/// bytes means a restart doesn't re-download every face and photo.
pub fn avatar_cache_dir() -> PathBuf {
    app_data_dir().join("cache").join("avatars")
}

pub fn thumb_cache_dir() -> PathBuf {
    app_data_dir().join("cache").join("thumbs")
}

/// Keep a directory of cache files under `max_bytes`, deleting oldest files first.
pub fn prune_cache_dir(dir: &std::path::Path, max_bytes: u64) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            Some((
                meta.modified().ok()?,
                meta.len(),
                e.path(),
            ))
        })
        .collect();
    let total: u64 = files.iter().map(|(_, len, _)| *len).sum();
    if total <= max_bytes {
        return;
    }
    files.sort_by_key(|(modified, _, _)| *modified); // oldest first
    let mut excess = total - max_bytes;
    for (_, len, path) in files {
        if excess == 0 {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            excess = excess.saturating_sub(len);
        }
    }
}

/// Creates every directory this module hands out a path for. Call once at startup before
/// anything tries to open a file in one of them.
pub fn ensure_dirs_exist() -> std::io::Result<()> {
    migrate_legacy_data_dir();
    for dir in [
        tdlib_database_dir(),
        tdlib_files_dir(),
        log_dir(),
        archive_media_dir(),
        avatar_cache_dir(),
        thumb_cache_dir(),
    ] {
        std::fs::create_dir_all(dir)?;
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn platform_base_dir() -> PathBuf {
    // %APPDATA%\Mortal - same convention every native Windows app uses for
    // non-roaming-sensitive, per-user app data.
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(target_os = "macos")]
fn platform_base_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join("Library/Application Support"))
        .unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn platform_base_dir() -> PathBuf {
    // XDG Base Directory spec: $XDG_DATA_HOME, falling back to ~/.local/share.
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
        return PathBuf::from(xdg);
    }
    std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join(".local/share"))
        .unwrap_or_else(|| PathBuf::from("."))
}


#[cfg(test)]
mod migration_tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("mortal-migration-{name}-{stamp}"));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn renames_legacy_dir_and_sqlite_sidecars() {
        let base = scratch("rename");
        let old = base.join("TelegramLite");
        std::fs::create_dir_all(old.join("tdlib-db")).unwrap();
        std::fs::write(old.join("tdlib-db").join("db.sqlite"), b"tdlib").unwrap();
        std::fs::write(old.join("telegram-lite.sqlite3"), b"sqlite").unwrap();
        std::fs::write(old.join("telegram-lite.sqlite3-wal"), b"wal").unwrap();

        migrate_legacy_data_dir_at(&base);

        let new = base.join("Mortal");
        assert!(!old.exists());
        assert_eq!(std::fs::read(new.join("tdlib-db/db.sqlite")).unwrap(), b"tdlib");
        assert_eq!(std::fs::read(new.join("mortal.sqlite3")).unwrap(), b"sqlite");
        assert_eq!(std::fs::read(new.join("mortal.sqlite3-wal")).unwrap(), b"wal");
        assert!(!new.join("telegram-lite.sqlite3").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn keeps_both_dirs_when_new_already_exists() {
        let base = scratch("both");
        let old = base.join("TelegramLite");
        let new = base.join("Mortal");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(old.join("legacy.txt"), b"legacy").unwrap();
        std::fs::write(new.join("current.txt"), b"current").unwrap();
        std::fs::write(new.join("telegram-lite.sqlite3"), b"sqlite").unwrap();

        migrate_legacy_data_dir_at(&base);

        assert!(old.join("legacy.txt").is_file());
        assert!(new.join("current.txt").is_file());
        assert_eq!(std::fs::read(new.join("mortal.sqlite3")).unwrap(), b"sqlite");
        let _ = std::fs::remove_dir_all(&base);
    }
}
