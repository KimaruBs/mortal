# Mortal вЂ” roadmap / status

Legend: `[x]` done В· `[~]` partial В· `[ ]` planned.

## Core client

- [x] TDLib login (code + 2FA), session persistence
- [x] Chat list, history, sending text, read receipts
- [x] Photos, videos, files, voice, video notes
- [x] In-chat search, pinned messages, forward paging
- [x] Profiles with Info / Media / Files / Voice / Links / Chats tabs
- [x] Shared-chat opening from profiles
- [x] Deleted-message archive (per-chat, liveness check, no false DELETED)
- [x] Auto-cache with visible state, manual save dialog
- [x] Native message layout (no estimates / absolute row math)
- [~] Bounded open window (160 messages, directional incremental merges) + image cache cap (64) - RSS down ~46%
- [x] Message actions (reply, forward, copy, edit, delete, reactions)
- [x] Message grouping (same sender/direction within 5 min)
- [ ] Folders
- [ ] Deleted chats / kicked-banned chat tombstones
- [ ] Scheduled messages
- [ ] Mass forward selection

## UI / UX

- [x] Vector icons, Mortal icon (Linux + Windows resource)
- [x] Dark theme, 4px message gaps, 8px right margin
- [x] Large emoji messages outside bubbles (72/52/40 px)
- [x] Telegram-style static emoji (all 3900) + animated subset (64)
- [x] Context menu on text/photo/sticker/voice/circle/document; fade animation
- [x] Bubbleless photos/stickers; compact caption plate (~31 px for one line)
- [x] Composer input: typing, caret, selection, Ctrl+C/V/X/A, right-click menu
- [x] Explicit clipboard insertion (text at caret, replaces selection)
- [x] Ctrl+V image в†’ photo send; file attachment dialog
- [~] Full 599 animated emoji set (fetch script exists); real TDLib custom emoji parsed and
  rendered for emoji-only messages (inline mixed text still falls back to Unicode)
- [ ] Bigger fonts / readable meta everywhere
- [ ] More animations and interactions (profile links в†’ message, etc.)
- [x] Full-chat date jump (getChatMessageByDate; 150-day jump and newer paging verified)
- [~] Virtualization: stable bounded ScrollView window instead of ListView; page events are
  merged directionally and the Slint ListView trace still shows backward jumps at page
  boundaries, so it is not shipped.

## Player

- [x] In-window libmpv player (video/audio)
- [x] Inline voice/video-note playback, waveform, progress
- [x] Circular seek on paused video notes
- [x] Exact timeline at EOF (position = duration, no reserve)
- [~] Animated emoji media wrapper (working for bundled set)

## Settings / performance

- [x] Auto-download toggle, cache pruning
- [x] Settings: unlimited cache, cache cap, messages per page
- [x] Loading older/newer preserves the settled message-id + pixel anchor; reopen restores the exact top row
- [x] Incremental page merging + smooth loaded-window scrollbar; edge scroll loads more history
- [x] Clipboard shortcuts on non-US keyboard layouts (vendored Slint winit backend fix)
- [~] Unlimited cache fully honored after restart
- [~] RAM (0.9.20 native Windows, warm data): idle 178-236 MiB WS, chat 205-245, 34 threads; target <300 met
- [x] TDLib tuned (unload=60, closeChat, optimizeStorage); lazy mpv cores, idle release after 5 s, at most one active

## Builds / release

- [x] Linux build, Windows cross-build
- [x] GPL-3.0-only license
- [x] No developer paths in binaries
- [x] GitHub repo + release v0.9.19
- [ ] Update release with current build
- [x] Native Windows build scripts + docs (build-windows.ps1, fetch-win-deps.ps1, BUILD-WINDOWS.md)
- [x] Linux build from Windows via WSL/Docker (build-linux.ps1, Dockerfile.linux-build, BUILD-LINUX.md)
- [x] CI for both platforms (.github/workflows/build-linux.yml, build-windows.yml)
- [ ] Run the Linux build/CI once on a machine with WSL/Docker or after pushing

## Known issues

- True virtualization is not implemented yet; the bounded ScrollView window still realizes
  all loaded rows. The scrollbar covers the loaded window and pages at its edges.
- Unlimited cache is not fully unlimited across a restart (startup pruning).
- Complex inline ZWJ emoji sequences in mixed text are best-effort.
- Grouping is implemented but still needs a real consecutive-message stress test.
- Custom emoji mixed inline with regular text use the fallback Unicode glyph.





