# Mortal — roadmap / status

Legend: `[x]` done · `[ ]` planned · **(in progress)** currently being worked on.
Updated as work lands.

## Core client

- [x] TDLib login (code + 2FA), session persistence
- [x] Chat list, message history, sending text
- [x] Photos, videos, files, voice, video notes
- [x] In-chat search, pinned messages, forward paging
- [x] Profiles with Info / Media / Files / Voice / Links / Chats tabs
- [x] Shared-chat opening from profiles
- [x] Deleted-message archive (per-chat, liveness check)
- [x] Auto-cache with visible state, manual save dialog
- [x] Native message list (no estimated heights / absolute row math)
- [x] Message actions (reply, forward, copy, edit, delete, reactions)
- [ ] Folders
- [ ] Deleted chats / kicked-banned chat tombstones
- [ ] Scheduled messages
- [ ] Mass forward selection

## UI / UX

- [x] Vector icons, Mortal icon (Linux + Windows resource)
- [x] Dark theme, compact message layout, 4px gaps
- [x] Large emoji messages outside bubbles
- [x] Telegram-style static emoji (all 3900) + animated subset
- [ ] Animated emoji wrapper everywhere (in progress)
- [ ] Context menu on every message type + grouping (in progress)
- [ ] Animated, polished context menus
- [ ] Bubbleless photos/stickers with compact caption plate (in progress)
- [ ] Bigger fonts / readable meta everywhere
- [ ] More animations and interactions (profile links → message, etc.)
- [ ] Full-chat quick jump slider
- [ ] Virtualized message list (visible rows only)

## Composer

- [x] Multiline input, internal scrolling, autofocus
- [x] Enter send / Shift+Enter newline
- [ ] Reliable Ctrl+C/V/X/A and right-click Cut/Copy/Paste/Select All (in progress)
- [x] Ctrl+V image → send as photo
- [x] File attachment via dialog
- [ ] Paste reliability on all desktops (in progress)

## Player

- [x] In-window libmpv player (video/audio)
- [x] Inline voice/video-note playback, waveform, progress
- [x] Circular seek on paused video notes
- [ ] Exact timeline at EOF, no reserve (in progress)
- [ ] Animated emoji media wrapper (in progress)

## Settings / performance

- [x] Auto-download toggle, cache pruning
- [ ] Settings for cache/message-window limits + unlimited mode (in progress)
- [ ] Invisible load/unload without scroll jumps (in progress)
- [ ] RAM profiling and reduction
- [ ] Bounded TDLib/libmpv memory

## Builds / release

- [x] Linux build
- [x] Windows cross-build
- [x] GPL-3.0-only license
- [x] No developer paths in binaries
- [x] GitHub repo + release v0.9.19
- [ ] Update release with current build
- [ ] CI for automated builds (optional)

## Known issues

- Composer paste/interaction still unreliable for the user.
- Some animated emoji lack a proper wrapper.
- Right-click menu missing on some message types.
- Video timeline shows remaining time at EOF.
- Not all Telegram wrappers/features are implemented yet.
