# HANDOFF — Mortal

Current state for the next agent/session (Linux or Windows).

## Repo / branch

- https://github.com/KimaruBs/mortal — branch `master`
- License: GPL-3.0-only.
- Latest chat/scroll state is WIP: stable ScrollView fallback, not the final virtualized list.
- Read `ROADMAP.md` for status and `ADOPT.md` for the oxigram audit.

## Stack

Rust + Slint + TDLib 1.8.71 + libmpv. TDLib stays; libmpv stays for media.
API credentials are env-only: `TG_API_ID`, `TG_API_HASH`.

## Build

Linux:
```sh
./build-linux.sh
./dist-linux/run.sh
```

Windows native (see `BUILD-WINDOWS.md`):
```powershell
rustup target add x86_64-pc-windows-gnu
.\fetch-win-deps.ps1 -FromDir C:\path\to\dist-win
.\build-windows.ps1
```
Scripts are not yet executed on a real Windows box — expect small fixes.

## Verified state

- TDLib PSS baseline: ~62–69 MiB.
- Real Wayland, chat open: ~195 MiB RSS (Xvfb/llvmpipe inflated it to 300+).
- TDLib: `message_unload_delay=60`, `closeChat` on leave/switch, `optimizeStorage` 300 MB/500 files.
- Image caches: sharp preview LRU 16 MiB, mini 4 MiB, full 48 MiB, avatar 32 MiB, thumbs 64 MiB.
- ListView virtualization attempted and reverted: content-height churn caused backward jumps.
- Current chat list: ScrollView + bounded 100-message window; 4px gaps/8px right gutter.

## Known blockers (priority order)

1. Reopen position is not exact (e.g. 12:22 → 10:44). Need exact per-chat anchor restore by message id + pixel offset.
2. No true virtualization/full-history scrollbar. ListView unstable in our Slint version; custom measured-height virtual window not implemented.
3. Two idle mpv cores (full viewer + inline); unify or release idle contexts.
4. Sharp thumbnails for old visible media need pixel verification; `row_visible` requests implemented.
5. Real custom/animated emoji from TDLib `textEntityTypeCustomEmoji` not parsed.
6. Sticker/GIF/voice real-account action audit incomplete.
7. Date jump removed; no full-history navigation right now.

## User principles

- Stability first: chat scrolling/position must feel invisible; no jerks, no experiments on the user.
- Minimal RAM for a TDLib client (~200 MB real target); no unnecessary features/assets.
- Keep unique advantages: deleted-message archive, inline voice/circles, in-window libmpv, own API keys, native Rust/Slint.
- No crutches: no layout estimates, no timer-based fixes, no duplicate state.
- Test on the real account, both Linux and Windows builds; report measured evidence.

## Rules

- No layout estimates for final positions; no absolute row math.
- Do not reintroduce ListView unless scroll traces pass (no backward jumps at edges).
- Keep TDLib and libmpv; do not port oxigram’s MTProto/GStreamer/software renderer/UI.
- Test on a real account, not only synthetic; record RSS/scroll traces.
- Keep both builds passing; no `/home/kirill` paths in binaries.
