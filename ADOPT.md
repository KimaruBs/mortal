# Oxigram audit and selective adoption

Audited source: <https://github.com/txtsamu/oxigram>, commit `9094e62` (2026-11-23),
MIT. Mortal remains GPL-3.0-only; no oxigram source is copied verbatim. The audit
looked for clean mechanisms that fit Mortal's stack: Slint + TDLib + libmpv + the
existing Apple/Noto emoji and font assets.

This is deliberately not a port of oxigram. Its UI, network/storage layer, media
players and renderer are rejected (see §2). Only the image-lifecycle and measurement
ideas survived review.

## 1. Good ideas, module by module

### 1.1 `native/ui/app.slint` — layout, history, input, emoji

- **History is a stock Slint `ListView`** (`history := ListView`, line 4548). Rows
  have content-driven heights; Slint realizes only on-screen rows plus its margin.
  This is the right shape for a virtualized chat and the reason oxigram's memory does
  not grow with loaded history.
- **Density** is restrained: Open Sans 15.5 px body text, 520 px maximum bubble,
  3–12 px spacing, a centered readable column on wide windows. Mortal's theme is
  already in the same range; there is nothing worth copying here.
- **Wheel motion** is a 16 ms timer with exponential easing (`smooth-scroll`,
  lines 3590–3620) instead of a large jump per notch. It is a UI preference, not a
  memory fix; Mortal keeps its own scroll feel.
- **No implicit `animate` declarations** were found. Rows appear without fades;
  the only motion is the wheel timer. Mortal keeps its short row fade because it
  hides decode/measurement pops; this is not a regression.
- **Emoji** uses a vendored software renderer with colour-emoji support, Twemoji
  flags and downloaded custom-emoji images (`app.slint:8`, `reactions.rs`). Mortal
  already has merged Noto/Apple fonts and its own custom-emoji path; mixing renderers
  or assets is rejected.
- **Input/shortcuts** (Ctrl+F, Ctrl+Tab, selection, context menus, fixed-height
  search rows) are conventional and already covered by Mortal. No code taken.

**Verdict:** the ListView *idea* is good, but see §2: it did not survive Mortal's
strict scroll trace. The layout and emoji specifics are not adopted.

### 1.2 `native/src/main.rs` — history model, paging, per-chat state

- `HISTORY_PAGE = 50` (line 70), `MAX_DIALOGS = 2000` (line 80), and an avatar
  cache of 160 decoded 48 px images (lines 75–78). The dialog list is capped while
  the open history page is small.
- `open_chat_at` bumps `app.generation`, clears `app.messages`, `app.message_model`,
  `app.thumbs`, replies and selection, then loads a cached page first and a fresh
  page second (lines 908–1048). Late replies are dropped when the generation no
  longer matches. This is a clean cancellation model; Mortal already has the same
  guard through `open_chat_id` and now also closes the previous TDLib chat.
- **Older pages** load 1.5 viewports before the top (`app.slint:4590–4605`) and
  `prepend` inserts rows into the model without rebuilding the list (lines 1248–1290,
  1675–1695). This is a good paging idea, but it depends on ListView re-anchoring.
- **Follow-bottom** is enabled only when the view is actually near the bottom
  (`stick-bottom`, `app.slint:4568`), and new messages do not force a jump when the
  user is reading older history (`main.rs:1706–1724`). Mortal already behaves this
  way; no change.
- **Per-chat state** is real for drafts, folders, search and typing, but **oxigram
  does not save a per-chat scroll position**. `open_chat_at` calls
  `scroll_to_bottom()` (line 958) and `set_messages` does the same (line 1670).
  Therefore Mortal's message-id + pixel-offset anchor is our own code, not an
  oxigram adoption. It is still under verification; see §4.
- **Drafts** (`drafts.rs`) are per-chat, debounced to disk, and cleared on sign-out.
  Mortal already has equivalent composer state; no code taken.
- **Folders** (`folders.rs`) persist the active tab and filter dialogs locally.
  Conventional; Mortal keeps its own.
- **Notifications/tray** (`notify.rs`, `tray.rs`) suppress toasts when the window is
  focused and use a tray timer. This is ordinary desktop behavior; no adoption.

**Verdict:** generation tokens, cached-then-fresh history, and at-bottom-only follow
are good ideas. Mortal already has the first and third; the second was not ported
because our paging path is bound to the stable ScrollView.

### 1.3 `native/src/pictures.rs` — the strongest part of oxigram

- A picture is requested from the cell's `init` (`wire`, lines 284–290), not when the
  chat opens. ListView only creates on-screen cells, so off-screen media is never
  decoded.
- `request` decodes at the cell's **drawn size** in device pixels (`px_w`, `px_h`,
  lines 444–480), including album cells and DPI scale.
- `Thumbs` has a **24 MiB byte budget**, an LRU order, and evicts until the budget is
  met (`THUMB_BUDGET`, lines 25 and 62–82). `clear()` drops every image when the
  chat changes.
- The generation token on each job (`generation`, lines 433–480; `current`, line 755)
  prevents a late download from the previous chat from painting into the new one.
- Album layout is computed once per bubble; cells have fixed dimensions, so arriving
  pictures do not change row height. The viewer opens the original at its exact
  display size (lines 639–735). This is the right separation: small thumbnails for
  the list, full image only in the viewer.

**Adopted:** the byte-bounded LRU lifecycle, not the renderer-specific parts. Mortal's
`MESSAGE_PHOTOS` now uses a 16 MiB byte budget and an LRU order instead of clearing the
whole map when it reaches 33 entries (`src/main.rs`). The old sharp-preview cache could
throw away every image on a reaction/edit; the LRU keeps the recently painted ones and
evicts the oldest. We did not port the CPU corner-rounding or the software-renderer
assumptions in `shape()`.

### 1.4 `native/src/video/*` and `audio.rs` — keep Mortal's libmpv

- Windows uses Media Foundation, macOS uses AVFoundation, Linux uses GStreamer behind
  the optional `gstreamer` feature (`video/mod.rs`, `video/linux.rs`,
  `video/windows.rs`, `video/macos.rs`). The Linux player is a `playbin` with an
  `appsink`, scaling frames to `max_width`/`max_height`; it needs the right GStreamer
  plugins and a working audio sink at runtime.
- The Linux path is exactly where the reported media problems live: plugin/codec
  availability, `appsink` caps and audio-device selection differ by distribution,
  and the pipeline is much less predictable than a single libmpv path. The release
  workflow builds it with `--features gstreamer`, so a missing plugin becomes a
  user-visible failure.
- Audio is pure Rust (`symphonia` + `opus-decoder` + `cpal`), with one decode thread
  per track and a half-second queue (`audio.rs`). That is memory-friendly, but it is
  a second media stack and not clearly better than Mortal's libmpv audio.

**Verdict:** do not adopt. Mortal keeps libmpv on Linux and Windows, its frame-size
cap, and its single-media-toolkit behavior. The only transferable idea is the
`max_width`/`max_height` cap, which Mortal already applies in `render_target`.

### 1.5 `core/` — MTProto, storage, session

- Oxigram uses `grammers` MTProto directly (`core/src/tg.rs`), one background sender
  pool, a single SQLite database in WAL mode with a 2 MiB page cache
  (`core/src/store/mod.rs`), session encryption and a passcode vault. The design is
  coherent, but replacing TDLib would discard Mortal's authentication, database,
  archive and update behavior. Rejected.
- The transferable storage ideas are already present in Mortal: one local database,
  WAL, capped caches, and a small settings/archive schema. No code change.

### 1.6 `core/src/mem.rs` and build/packaging

- `mem.rs` reports **PSS on Linux** and **private working set on Windows**, including
  child processes. This is the right metric; plain RSS double-counts shared libraries
  and made the old 322 MB figure hard to attribute. Mortal now uses the same PSS
  method for measurements (external probe; no code copied).
- Oxigram defaults to Slint's **software renderer** and makes OpenGL optional
  (`native/Cargo.toml`, `select_renderer` in `main.rs:193–210`). That is why its
  README can claim 10–30 MB; it also vendors a modified software renderer for colour
  emoji. Mortal keeps femtovg/OpenGL because its emoji quality and theme depend on it,
  and switching renderers is explicitly out of scope.
- The release workflow uses `cargo build --release` and `cargo packager`; oxigram's
  executable is ~15 MB because it has no TDLib/libmpv and uses the software renderer.
  Mortal's 54 MiB Linux / 49 MiB Windows binaries are not comparable. The useful
  packaging habits are the per-platform dependency lists and the explicit
  Windows/macOS/Linux modules; Mortal's Windows GNU scripts already document that.

**Verdict:** adopt PSS measurement; reject the renderer and the binary-size comparison.

### 1.7 Remaining modules reviewed (brief)

The smaller modules were read as well; none justifies replacing a Mortal subsystem.

| Module(s) | What it does | Verdict |
|---|---|---|
| `native/src/search.rs` | In-chat and global search; 60-row window around a hit, 25 newer rows | Clean generation/sequence guards; Mortal has its own search/jump path. No code. |
| `native/src/replies.rs` | Reply previews, batched fetch for older quoted messages, per-chat cache | Correct lazy fetch; Mortal's reply model is already equivalent. |
| `native/src/reactions.rs` | Reaction chips, custom emoji images at 20 px, paid reactions read-only | Custom emoji assets/rendering are explicitly out of scope. |
| `native/src/select.rs`, `sending.rs`, `files.rs`, `links.rs` | Multi-select, upload/send, file save/open, link handling | Feature work, not a memory/scroll mechanism; Mortal keeps its own. |
| `native/src/context_menu.rs`, `menus.rs`, `buttons.rs` | Native context menus, dialogs, SVG icons | UI implementation; no adoption. |
| `native/src/format.rs`, `i18n.rs`, `typing.rs` | Text formatting, gettext, typing state | Conventional; Mortal has equivalents. |
| `native/src/contacts.rs`, `profile.rs`, `phone.rs`, `signin.rs`, `countries.rs` | Contacts, profile, phone/country/sign-in UI | Auth/product code, not reusable under TDLib. |
| `native/src/settings.rs` | Per-feature memory switches, persisted native settings | The transparency idea is good; Mortal already exposes cache/page-size settings. |
| `native/src/notify.rs`, `tray.rs` | Focus-aware notifications, tray menu, hide-to-tray | Ordinary desktop behavior; Mortal keeps its own. |
| `native/src/folders.rs`, `drafts.rs` | Folder tabs, persisted per-chat drafts | Same behavior already in Mortal; no code. |
| `native/src/single.rs` | One process per profile via lock file + loopback wake-up | Clean single-instance design; separate concern, not adopted now. |
| `native/src/update.rs`, `core/src/update.rs` | GitHub release check, SHA-256-checked installer download | Useful release hygiene; Mortal has its own distribution/update policy. |
| `native/src/passcode.rs`, `core/src/vault.rs` | Argon2id key + ChaCha20-Poly1305 for local data, passcode UI | Strong local-encryption design, but a separate feature; not a scroll/memory fix. |
| `native/src/layout_shot.rs` | Offscreen software-renderer screenshot test at a given size | Interesting test harness, but tied to its renderer and `MinimalSoftwareWindow`. |
| `core/src/tg.rs`, `login.rs`, `service.rs`, `updates.rs`, `actions.rs`, `chats.rs` | grammers MTProto, login, update loop, message actions, paging | Rejected as a replacement for TDLib; paging/cancellation ideas are already mirrored. |
| `core/src/store/*`, `vault.rs` | Single SQLite DB, WAL, 2 MiB page cache, session/vault encryption | No replacement; Mortal's archive/TDLib storage stays. |
| `core/src/proxy*.rs` | SOCKS5, HTTP CONNECT bridge, Telegram WebSocket bypass | TDLib owns Mortal's proxy path; no adoption. |
| `core/src/media.rs` | Thumbnail selection, 800 px cap, download-to-partial-then-rename | The partial-file/atomic-rename and thumbnail-cap ideas are sound; Mortal's TDLib download path already gives atomic files. |
| `core/src/mem.rs` | PSS/private-working-set process-tree measurement | Adopted as the measurement method (see §4), not as code. |
| `core/src/markup.rs`, `timing.rs`, `i18n.rs`, `error.rs`, `config.rs` | Formatting parser, timing helper, gettext, errors, API keys | Utility modules; no adoption. |

## 2. Rejected or risky ideas

| Idea | Why rejected |
|---|---|
| Replace TDLib with grammers/MTProto | Throws away Mortal's auth, archive, update handling and years of migration behavior; no memory win that justifies it. |
| Replace libmpv with GStreamer/Media Foundation/AVFoundation | The Linux GStreamer path is the known-problem area; plugin/codec/audio-device variance. Mortal keeps libmpv. |
| Software renderer + vendored colour-emoji renderer | Mortal's font/emoji stack and theme depend on femtovg; user explicitly ruled out renderer experiments. |
| Oxigram UI/theme/feature set | Different product; no reason to regress Mortal's composer, menus, date jump or media UI. |
| `ListView` insertion as-is | Tested on the real account: content-height moved `8833 → 9567 → 9078` and content-y `-6775 → -7361 → -6768` while the row count stayed 51. That is a visible backward jump, so Mortal keeps the ScrollView + bounded 100-message window. |
| Oxigram's "always scroll to bottom on open" | It loses the reading position; Mortal wants exact per-chat restore. We keep our own anchor and report its current miss honestly. |
| 10–30 MB RAM claim | Measured with TDLib only, the baseline is already ~62–69 MiB PSS. The claim is not comparable to a TDLib client. |

## 3. What was actually adopted now (attribution)

Algorithmic ideas adapted from oxigram (MIT), no source copied verbatim:

1. **Byte-bounded LRU for sharp message previews** (`src/main.rs`):
   `MESSAGE_PHOTOS` is now a `MessagePhotos` map + `VecDeque` order + byte counter,
   capped at 16 MiB. This replaces clear-all-at-33 with oldest-first eviction. The
   idea and budget model come from `native/src/pictures.rs` (`THUMB_BUDGET`,
   `Thumbs::insert`).
2. **Visibility-driven thumbnail requests** (already present, confirmed and kept):
   `ui/conversation.slint` calls `row_visible` only for rows intersecting the
   viewport; `src/main.rs` turns that into `UiCommand::LoadMessageThumb` exactly once
   per `(chat_id, message_id)`. This mirrors oxigram's `want-picture`-from-cell-init
   without copying its ListView.
3. **Chat-generation guards** (existing, confirmed): late `MessagePhotoReady` and
   page replies are dropped when `open_chat_id` no longer matches; switching chats
   closes the previous TDLib chat. This is the same cancellation idea as oxigram's
   `generation` token.
4. **PSS-based memory measurement** (from `core/src/mem.rs`'s metric, not its code):
   a standalone TDLib probe and `/proc/<pid>/smaps_rollup` readings separate TDLib
   from UI/assets. See §4.
5. **Bounded per-chat window and drop on leave** (existing): `MAX_OPEN_MESSAGES = 100`
   in `src/core/state.rs`; `open_chat` evicts hidden chats; `clear_message_photos`
   runs on chat open. This is the same lifecycle oxigram gets from `Thumbs::clear`
   and its single open chat.

**Not attributed to oxigram:** Mortal's per-chat message-id/pixel-offset anchor,
date-preset jump, one-scrollbar UI, floating ↓ button and Go-to-date popup are our
own work. Oxigram has no saved per-chat scroll position.

## 4. Measured impact

### TDLib-only baseline (same authorized session, same database)

Probe: `libtdjson` only, no Slint, no libmpv, no Mortal UI.

| Phase | PSS | RSS |
|---|---:|---:|
| Authorization ready | 62.4 MiB | 66.4 MiB |
| `openChat` | 66.7 MiB | 70.7 MiB |
| 100-message `getChatHistory` | 67.5 MiB | 71.5 MiB |
| `closeChat` | 67.6 MiB | 71.6 MiB |

This isolates the floor: roughly three quarters of the app's idle PSS is **not** TDLib.
`message_unload_delay` is valid and active at 60 seconds; the app logs the TDLib echo:

```
TDLib message_unload_delay option:
{"@type":"optionValueInteger","value":"60"}
```

TDLib also receives `optimizeStorage` with a 300 MB global cap, 500 files, 3-day TTL
and a 30-second immunity delay (`src/core/app.rs:247–263`). On disk, `tdlib-files`
was 311 MiB at measurement time (videos 201, documents 71, photos 27, video_notes
14 MiB), so the cap is being exercised. Mortal additionally prunes its own avatar
(32 MiB) and thumbnail (64 MiB) directories at startup and the TDLib buckets in the
startup prune block in `src/main.rs`.

### Mortal release phases (Linux, Xvfb/llvmpipe, 980×680)

Clean process, first chat = “Глеб”; 100 wheel notches up; back; second chat =
“Kimar Stickers/Emoji па…”. RSS is `VmRSS`; PSS is `/proc/<pid>/smaps_rollup`.

| Phase | PSS | RSS |
|---|---:|---:|
| Idle, no chat | 278.1 MiB | 310.3 MiB |
| Chat open | 306.3 MiB | 338.7 MiB |
| 100 wheel notches up | 326.6 MiB | 359.0 MiB |
| Back to chat list | 323.2 MiB | 355.6 MiB |
| Second chat open | 347.6 MiB | 380.0 MiB |
| Back to chat list | 348.4 MiB | 380.9 MiB |

The previously reported release RSS was 322 / 338 / 351 MiB (idle / open /
scroll-100). The final build is close: idle is lower, open is nearly identical and
scroll is ~8 MiB higher. The second chat is heavier because its first screen contains
two autoplaying video previews. This is not a controlled A/B because the tree is
uncommitted. The target `<200 MiB` idle is **not met**; `<300 MiB` open is also
missed on PSS, while scroll stays below 400 MiB. The remaining floor is the UI
runtime, fonts/emoji assets, Slint scene/image buffers and (under Xvfb) llvmpipe:
a separate idle sample showed libtdjson ≈49.6 MiB PSS, libLLVM ≈44.6 MiB (software
GL), Mortal binary ≈29.7 MiB, libgallium ≈6.8 MiB, plus ≈204 MiB anonymous/heap.
A real desktop GPU avoids most of the libLLVM/libgallium cost, but not the font and
scene buffers.

### Media and cache state

- **Sharp previews:** 16 MiB byte-bounded LRU; requests only from visible rows;
  no eager decode of off-screen media. The cache is dropped on chat switch.
- **Image cache:** `src/cache/images.rs` keeps 4 MiB of minithumbnails and 48 MiB of
  opened full-size images, both byte-bounded.
- **mpv:** no per-row or per-message mpv. Mortal has two process-wide singleton
  players: one for the full-window viewer and one for inline playback. Both are
  created lazily and kept idle. Strictly this is **two** idle cores, not one; unifying
  them is a remaining task. No separate `mpv` process exists.
- **TDLib chat close:** `on_open_chat` in `src/main.rs` closes the previous chat on a
  switch, and `on_back` closes it on leaving; `src/core/app.rs` handles
  `UiCommand::CloseChat` by calling `messages_api.close_chat`, and
  `src/telegram/messages.rs` sends `closeChat`. PSS does not return to the pre-open
  value immediately, which is consistent with allocator/atlas retention rather than
  proof that TDLib still holds the messages.

### Builds and tests

- Linux release: `dist-linux/mortal` (~54 MiB).
- Windows GNU release: `dist-win/mortal.exe` (~49 MiB), built by `build-windows.sh`
  from Linux; the native Windows PowerShell scripts remain documentation-only here.
- `cargo test --bin mortal`: 21 passed, 0 failed.
- Both binaries contain no `/home/kirill` build-host paths.

## 5. Open defects and next safe steps

1. **Reopen anchor (fixed in 0.9.20).** The saved position is a settled (message id, viewport
   pixel offset) snapshot; the bounded window is replaced atomically and restored against the
   measured row. Verified on the real account by close/reopen of a scrolled chat: the settled
   anchor id and offset before and after were identical.
2. **True virtualization is still not adopted.** Mortal keeps an atomic 160-message window in
   a ScrollView; it does not realize only the viewport. The ListView trace failure above is
   still the reason; revisit only with a clean height/anchor invariant.
3. **Memory target is not met.** TDLib is ~62-69 MiB; the rest is UI/assets/GL. The 0.9.20
   native Windows numbers are recorded in HANDOFF.
4. **mpv idle cores (fixed in 0.9.20).** The inline core is created only when a voice/audio/
   video-note actually starts, the full viewer is lazy, and an idle core is released after 5 s.
   At most one core is alive while media plays.
5. **Custom emoji (partial in 0.9.20).** `textEntityTypeCustomEmoji` entities are parsed and the
   real sticker thumbnail is fetched and rendered for emoji-only premium messages. Mixed
   inline custom emoji in regular text still fall back to the Unicode glyph.
6. **Thumbnail sharpening** is visible on the tested old photo, but not pixel-diffed against the
   minithumbnail. Add a deterministic screenshot test before claiming it.
7. **TDLib storage statistics** were not echoed by the probe (`getStorageStatisticsFast`
   did not return in the short receive window); the on-disk directory sizes are the
   evidence used above. A dedicated synchronous query would make this exact.

## Update 2026-12-06: input and scrollbar paging

- Oxigram remaps Ctrl+non-Latin keys in a root `capture-key-pressed` handler and re-dispatches
  the Latin key with `Window::dispatch_event`. Slint 1.19's public `WindowEvent::KeyPressed`
  carries only text (no modifiers), so the re-dispatched key arrives without Ctrl and is typed
  as a character. Mortal therefore implements the same normalization in the vendored winit
  backend: it tracks the real modifier state and rewrites Ctrl/Meta+letter to the physical
  Latin key before Slint creates the event. This covers TextInput and LineEdit on Windows and
  Linux without a second synthetic event.
- Oxigram asks for older history 1.5 viewports before the top and serializes requests with
  `history_loading`. Mortal now mirrors the serialization for scrollbar drags: one explicit
  `scrollbar_paging` request in flight, the next request is issued only after the previous
  page actually merges. A deliberate drag bypasses the wheel debounce; a normal wheel still
  uses the 800 ms throttle. This is what makes dragging the thumb actually load messages
  instead of only moving inside the already loaded window.
- Oxigram's ListView remains unadopted: the measured backward-jump trace on Mortal's variable
  rows is still reproducible. The ScrollView window keeps the per-message anchor and applies
  page merges directionally.
