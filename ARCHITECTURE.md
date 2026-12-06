# Mortal architecture

Mortal is one native process: Rust + Slint + TDLib + libmpv. There is no Electron/WebView
runtime, no separate backend process, and no second database copy of Telegram history.

## Layers

```
main.rs          Slint window, platform glue, UI event loop (main thread)
  core/app.rs    one Tokio runtime: TDLib command/update loop, paging, downloads, archive
  core/state.rs  bounded open-chat window, live-end gate, per-chat state
  telegram/*     tdjson FFI, auth, chat list, messages, files, custom emoji
  storage/*      SQLite archive/settings and chat-summary cache
  cache/*        byte-bounded image caches (avatars, previews, thumbs)
  platform/*     Windows/Linux paths, notifications, tray, mpv, single instance
  ui/*           Slint components; no business state duplicated here
```

The Slint UI owns no Telegram state beyond view properties. Page events carry the complete
bounded window; the model is merged directionally (prefix/suffix insert, far end trimmed) and
the measured top-message anchor is restored by message id + pixel offset.

## Credentials

`src/private_credentials.rs` is a **Rust source file** (gitignored) with:

```rust
pub const API_ID: Option<i32> = Some(...);
pub const API_HASH: Option<&str> = Some("...");
```

`build.rs` copies it to `OUT_DIR`, and `core/app.rs` includes the generated file. Every debug,
release and test build therefore contains the keys; there is **no runtime credentials file**
and no `%APPDATA%\Mortal\env` / `~/.config/Mortal/env` lookup. `TG_API_ID` / `TG_API_HASH`
environment variables remain as explicit CI/test overrides.

The public template is `src/private_credentials.example.rs`. A clean checkout builds without
keys and shows the setup error screen; CI supplies its own keys through repository secrets.

## Startup

- Data directory: per-user `%APPDATA%\Mortal` on Windows, XDG data dir on Linux.
- `mortal.lock` contains the running PID. A second launch detects the live PID, restores the
  existing window and exits; a stale lock from a crashed process is discarded. This prevents
  two TDLib instances fighting over the same SQLite/binlog database, which looks like an
  endless "Connecting…".
- `%APPDATA%\Mortal\logs\mortal.log` receives the same log as stderr (8 MiB rotation). Auth
  and TDLib connection state changes are logged at `info`, so an unresolved connection has a
  trace instead of a silent spinner. Rejected TDLib parameters / encryption-key errors become
  a visible error screen, not a permanent "Connecting…".

## Chat window, paging and scrollbar

- Open window is a bounded 160-message ScrollView; older pages are 40 messages.
- Initial load and date/search jumps replace the window; normal paging merges incrementally.
- `open_at_live_end` gates live appends and follow mode: a historical window never receives a
  present-day message across a gap.
- Normal wheel paging is throttled by the core (800 ms older / 150 ms newer). A deliberate
  scrollbar drag uses `force: true`, with exactly one request in flight; the next request is
  issued only after the previous page actually merges. There is no paging timer.
- Releasing the scrollbar snapshots the stable anchor immediately, so a late page cannot
  restore the pre-drag row. Follow-bottom is only enabled at the real newest message.

## Keyboard input

The vendored `i-slint-backend-winit` tracks the real Ctrl/Shift/Meta state and rewrites
Ctrl+letter to the physical Latin key before Slint creates the KeyEvent. Slint text fields
then run their normal copy/cut/paste/select-all/undo handling on any layout. There is no
application-level synthetic key dispatch (Slint 1.19 drops modifiers there).

## Cross-platform

| Target | How | Output |
| --- | --- | --- |
| Windows x86_64 | `build-windows.ps1` with Rust GNU + w64devkit | `dist-win-natural\mortal.exe` + DLLs |
| Linux x86_64 | `build-linux.sh` on Linux, or `build-linux.ps1` through WSL2/Docker | `dist-linux/mortal` + libs + `run.sh` |
| Linux CI | `.github/workflows/build-linux.yml` on Ubuntu 24.04 | `mortal-linux-x86_64` artifact |

Direct Windows→Linux linking is not supported: Slint/winit, TDLib and libmpv need a real Linux
sysroot. The wrapper refuses to fake it and selects WSL or Docker when available.

## Oxigram comparison

Oxigram is the closest stack (Rust + Slint, different Telegram layer), so its ideas were
audited in `ADOPT.md`. Adopted: physical-key shortcut normalization, one-in-flight paging, and
load-ahead near the top. Not adopted: its stock `ListView`; Mortal's variable-height rows still
show a measured backward jump when ListView re-estimates the total height. The ScrollView keeps
a deterministic per-message anchor instead. Other oxigram features (folders, passcode,
multi-select) are separate product work, not scrolling fixes.

## Known limits

- True ListView virtualization is not shipped; the bounded ScrollView still realizes loaded
  rows.
- The scrollbar maps the loaded window, not the whole chat history. Dragging at the edges keeps
  loading pages, but a pixel-continuous multi-year scrollbar is not implemented.
- Linux binaries require WSL/Docker/CI on this Windows box; see `HANDOFF.md`.
