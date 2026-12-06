# Mortal 0.9.20

Native Telegram client built with Rust, Slint, TDLib and libmpv. Single binary,
no Electron or web runtime. Licensed under GPL-3.0-only.

## Scrolling and reopening

- Per-chat restore is by message id plus the row's measured pixel offset, not an index or
  estimated height. A settled-anchor snapshot avoids saving a half-finished page layout.
- The open window is 160 messages and older pages are 40 messages. Normal page events are
  merged directionally into the Slint model (new prefix/suffix inserted, trimmed far end
  dropped) instead of rebuilding all visible rows; only initial loads and jumps replace the
  window.
- Opening a chat with no saved anchor still lands at the latest message; the first paint waits
  for TDLib's 1→51→100 growth instead of flashing a one-message page.
- Newer paging uses TDLib's negative `getChatHistory` offset, so scrolling down after a date
  jump stays in that era instead of being thrown to the bottom of the chat.
- The scrollbar moves the loaded window smoothly. At the top/bottom edge a scroll event
  requests the next page directly; the core rate-limits and deduplicates it, and the UI merges
  the page incrementally. Dragging the thumb into the top/bottom zone requests the next page
  immediately and keeps chaining after each merge, with one request in flight; releasing
  snapshots the current anchor immediately, so a page that lands later cannot restore the
  pre-drag row. The bottom button reloads the actual latest page. Follow mode is only enabled
  when the loaded window really ends at the newest message.
- Fixed the Slint timer misuse that kept `user_scrolling` true and blocked older-page prefetch,
  and ignored boundary `scrolled` frames with unchanged content-y.

## Input

- Local builds compile `src/private_credentials.rs` (gitignored Rust source) into every
  debug/release binary. There is no runtime credential file; the `C:\Users\Kirill\Mortal`
  folder can be rebuilt in place with `build.ps1`.
- Vendored `i-slint-backend-winit` with a local patch: on a non-US keyboard layout,
  Ctrl+C/V/X/A/Z/Y arrived as Cyrillic characters or empty text and Slint's text fields
  dropped them. The backend now tracks the modifier state and normalizes every Ctrl/Meta+letter
  to its physical Latin key before Slint sees it, preserving Shift for redo. Clipboard
  shortcuts now work in the composer, search and auth fields on Windows and Linux without
  switching to English.
- Composer paste uses Slint's TextInput clipboard path for text and the Rust callback only for
  clipboard images, so selections, carets and undo behave like a normal text field.

## Media

- The inline mpv core is created only when a voice/audio/video-note actually starts. Closing
  the chat stops it, and an idle mpv core is released after 5 s. The full viewer is lazy too,
  so at most one mpv core is alive while media plays and zero remain idle.

## Custom emoji

- TDLib `textEntityTypeCustomEmoji` entities are parsed (64-bit ids, UTF-16 ranges) and the
  real custom-emoji thumbnail is fetched through `getCustomEmojiStickers` and cached in an
  8 MiB LRU. Emoji-only custom messages use the real artwork in the large-emoji renderer;
  the bundled static emoji remains the fallback while the thumbnail downloads.

## Windows build

- Removed the accidentally tracked text stub `tdlib/lib/libpthread.a` that made GNU ld fail.
- `build-windows.ps1` now validates runtime DLLs, removes legacy invalid stubs, and remaps
  build-host paths out of panic strings.
- `fetch-win-deps.ps1` supports `-ZlibUrl` and finds libz.dll inside OpenSSL bundles.

## Linux build from Windows

- `build-linux.ps1` builds `dist-linux/` through WSL2 or Docker Desktop by running the real
  `build-linux.sh`; direct Windows→Linux linking is not possible without a Linux sysroot.
- Added `Dockerfile.linux-build`, `BUILD-LINUX.md`, and GitHub Actions workflows for both
  Linux and Windows.
- `build-linux.sh` now recreates dangling/missing library symlinks from GitHub ZIP or
  non-symlink checkouts, so the same tree builds on Debian/Ubuntu as well as Fedora.

## Setup

```sh
# Local builds already have src/private_credentials.rs baked in.
./dist-linux/run.sh
```

Windows/Linux local builds: copy `src/private_credentials.example.rs` to
`src/private_credentials.rs` and fill in the constants. `build.rs` compiles that source file
into every binary; there is no runtime credential file. `TG_API_ID` / `TG_API_HASH` are
optional overrides for CI/tests. Missing credentials show the error screen instead of an
endless "Connecting…"; after 20 s without a connection a network/proxy hint is shown. Get
credentials at <https://my.telegram.org>. Do not publish a binary built with your own keys.

---

# Mortal 0.9.19

Native Telegram client built with Rust, Slint, TDLib and libmpv. Single binary,
no Electron or web runtime. Licensed under GPL-3.0-only.


## Emoji

- Emoji-only messages with 1-3 emoji now render large, outside the bubble, with
  minimal time/read metadata. Telegram Desktop's Apple-style static artwork is
  used for every emoji; single/very short messages animate where a bundled
  Telegram TGS-derived WebP exists.
- Inline message text and the composer use a merged Noto Sans + Apple Color Emoji
  font, so Latin text keeps normal spacing while emoji are color.
- Emoji assets and their original rights are documented in
  `assets/emoji/NOTICE.md`. Source code remains GPL-3.0-only.

## Media and input

- Composer paste is explicit: clipboard text is inserted at the caret (or replaces
  the selection), including multiline text and the right-click Paste action.
- Sticker/photo/video/GIF messages have no bubble; captions use a compact rounded
  plate. Captionless media overlays a tiny time/read line on the image.
- Video playback snaps to duration at EOF and pauses with the slider at 100%.
- Settings exposes page size, media cache cap and unlimited-cache mode.
- Loading older/newer pages preserves the visible scroll anchor.

## Assets

- `mortal-linux-x86_64.tar.gz`
- `mortal-windows-x86_64.zip`

## Setup

```sh
export TG_API_ID=123456
export TG_API_HASH=0123456789abcdef0123456789abcdef
```

Get your own credentials at <https://my.telegram.org>.
