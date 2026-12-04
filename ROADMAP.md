# Mortal — roadmap / status

Legend: `[x]` done · `[~]` partial · `[ ]` planned.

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
- [~] Bounded open window (120 messages) + image cache cap (64) — RSS down ~46%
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
- [x] Ctrl+V image → photo send; file attachment dialog
- [~] Full 599 animated emoji set (fetch script exists); real TDLib custom emoji entities not parsed
- [ ] Bigger fonts / readable meta everywhere
- [ ] More animations and interactions (profile links → message, etc.)
- [x] Full-chat date jump (getChatMessageByDate; 10/50/90% verified; oldest-date search 10–15 s, not cached yet)
- [x] Virtualized message list (Slint ListView; only visible rows realized; opens at bottom, pin jumps, both scroll directions)

## Player

- [x] In-window libmpv player (video/audio)
- [x] Inline voice/video-note playback, waveform, progress
- [x] Circular seek on paused video notes
- [x] Exact timeline at EOF (position = duration, no reserve)
- [~] Animated emoji media wrapper (working for bundled set)

## Settings / performance

- [x] Auto-download toggle, cache pruning
- [x] Settings: unlimited cache, cache cap, messages per page
- [~] Loading older/newer preserves per-session anchor; reopen position not exact yet
- [~] Unlimited cache fully honored after restart
- [~] RAM: idle 322 MB / chat 338 MB / scroll 351 MB (targets <200/<300 missed, <400 met); profiling TDLib/Slint floor
- [~] TDLib tuned (unload=60, closeChat, optimizeStorage); two idle mpv cores still to unify

## Builds / release

- [x] Linux build, Windows cross-build
- [x] GPL-3.0-only license
- [x] No developer paths in binaries
- [x] GitHub repo + release v0.9.19
- [ ] Update release with current build
- [x] Native Windows build scripts + docs (build-windows.ps1, fetch-win-deps.ps1, BUILD-WINDOWS.md)
- [ ] CI for automated builds (optional)

## Known issues

- True virtualization and the full-chat slider are not implemented yet; the
  ScrollView still realizes all loaded rows.
- Unlimited cache is not fully unlimited across a restart (startup pruning).
- Complex inline ZWJ emoji sequences in mixed text are best-effort.
- Grouping is implemented but still needs a real consecutive-message stress test.
