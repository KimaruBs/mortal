# HANDOFF — Mortal

Current state for the next agent/session (Linux or Windows).

## Repo / branch

- https://github.com/KimaruBs/mortal — branch `master`
- License: GPL-3.0-only.
- This workspace is a downloaded source tree, not a git checkout: the 0.9.20 changes are built
  and tested locally but not committed/pushed.
- Latest chat/scroll state is WIP: stable ScrollView fallback, not the final virtualized list.
- Read `ROADMAP.md` for status and `ADOPT.md` for the oxigram audit.

## Stack

Rust + Slint + TDLib 1.8.71 + libmpv. TDLib stays; libmpv stays for media.
API credentials: `src/private_credentials.rs` (a gitignored Rust source file) contains
`API_ID` / `API_HASH` constants. `build.rs` copies it into `OUT_DIR` and `core/app.rs`
includes it, so every debug/release/test build bakes the keys into the binary. There is **no
runtime credential file**: only `TG_API_ID` / `TG_API_HASH` environment variables can override
it. `src/private_credentials.example.rs` is the public template. Do not publish a binary built
with your own credentials.

## Build

Linux:
```sh
./build-linux.sh
./dist-linux/run.sh
```

Windows → Linux (from a Windows box): `build-linux.ps1` runs `build-linux.sh` inside WSL2
or a Docker Desktop container; `Dockerfile.linux-build` and
`.github/workflows/build-linux.yml` provide the same environment. Direct Windows→Linux
linking is not supported: Slint, TDLib and libmpv need a real Linux sysroot.
```powershell
.\build-linux.ps1                 # auto: WSL if present, otherwise Docker
.\build-linux.ps1 -Engine wsl
.\build-linux.ps1 -Engine docker
```
Output: `dist-linux\mortal` (+ `dist-linux\mpv` and the `run.sh` launcher).

Windows native (see `BUILD-WINDOWS.md`):
```powershell
rustup target add x86_64-pc-windows-gnu
.\fetch-win-deps.ps1 -FromDir C:\path\to\dist-win
.\build-windows.ps1
```
The native path was executed on Windows for 0.9.20: the invalid tracked
`tdlib/lib/libpthread.a` stub was removed, runtime DLLs are preflighted, and build-host
paths are remapped out of the binary. Output: `dist-win-natural\mortal.exe`.

## Verified state

- TDLib PSS baseline: ~62–69 MiB.
- Real Wayland, chat open: ~195 MiB RSS (Xvfb/llvmpipe inflated it to 300+).
- TDLib: `message_unload_delay=60`, `closeChat` on leave/switch, `optimizeStorage` 300 MB/500 files.
- Image caches: sharp preview LRU 16 MiB, mini 4 MiB, full 48 MiB, avatar 32 MiB, thumbs 64 MiB.
- Chat window: bounded 160-message ScrollView window; older pages are 40 messages. Initial
  loads and jumps replace the model; normal page events are merged directionally (insert the
  new prefix/suffix, drop the trimmed far end) so the rows under the viewport are not rebuilt
  and the measured anchor stays put.
- Initial loading waits for TDLib's 1→51→100 growth before the first paint (capped at ~1.5 s
  and cached per chat), so the conversation no longer visibly replaces a one-message page.
- Older/newer paging after a date jump uses TDLib's negative `getChatHistory` offset; it no
  longer walks from the latest page and throws the historical window away. Follow mode is
  only enabled when the window really ends at the chat's newest message (`at_live_end`), so
  scrolling down from an old date does not snap to the present.
- The custom scrollbar maps to the loaded window and moves the viewport smoothly. A deliberate
  drag into the top/bottom zone sends a forced page request (`scrollbar_paging`) that bypasses
  the wheel debounce; after each merged page the UI issues exactly one next request while the
  thumb is still held. No timer guesses when the page arrives. Releasing snapshots the stable
  anchor, so a page still in flight cannot restore the pre-drag row, and follow mode is never
  enabled by a scrollbar grab. The bottom button reloads the actual latest page.
- Page timers are armed with `running = true` when stopped and `restart()` only when already
  running (Slint's `restart()` is a no-op on a never-started timer). That old bug kept
  `user_scrolling` true and prevented older-page prefetch forever.
- Boundary `scrolled` frames with unchanged content-y are ignored; they used to re-arm the
  prefetch every frame while the Flickable bounced at the top/bottom.
- Text fields: Slint's winit backend is vendored with a local patch. It tracks the real
  modifier state and normalizes every Ctrl/Meta+letter to its physical Latin key before Slint
  sees it, preserving Shift for Ctrl+Shift+Z. On a Russian (or other non-US) layout,
  Ctrl+C/V/X/A/Z/Y reach every TextInput/LineEdit. Verified in the composer and the global/chat
  search fields under ru-RU; Ctrl+A, Ctrl+X, Ctrl+V round-trip text in the composer.
- ListView virtualization remains rejected; the stable ScrollView is the shipping list.
- Media: at most one mpv core while a viewer/inline clip plays; both are lazy and an idle core
  is released after 5 s.
- Custom emoji: TDLib custom-emoji entities are parsed; emoji-only premium messages render the
  real sticker thumbnail fetched via `getCustomEmojiStickers`.
- Native Windows build scripts were executed on a real Windows box and fixed (invalid
  `tdlib/lib/libpthread.a` stub removed, runtime DLL preflight, path remapping).
- Startup: missing credentials switch the UI to the error screen with a setup hint instead of
  staying on "Connecting…"; credentials come from `src/private_credentials.rs` (baked) or
  `TG_API_ID`/`TG_API_HASH` env overrides. `setTdlibParameters` and
  `checkDatabaseEncryptionKey` failures now return `AuthStep::Error` (with the TDLib message)
  instead of looping on the spinner; after 20 s on the connecting screen a network/proxy hint
  is also shown.
- Mortal 0.9.20 native Windows release (warm account/data, built 2026-12-06 17:22:12):
  latest measured release sessions: `Vostok BYBIT Impulses` after a scrollbar drag through
  old pages 223.8 MiB WS / 250.6 private, 33 threads; private chat `Глеб` after clipboard
  editing 250.4 / 248.1, 35 threads. The previous 0.9.19 release measured 279 MiB WS / 286 MiB
  private idle. No idle mpv core is present.
- 0.9.20 startup verified with the release exe after removing `%APPDATA%\Mortal\env` and with
  no exported `TG_API_*`: the keys came from the compiled `private_credentials.rs` and the
  chat still opened at its newest message. `AuthorizationStateReady` and
  `connectionStateReady` were written to `%APPDATA%\Mortal\logs\mortal.log`.
- A second instance is rejected by the PID lock and restores the existing "Mortal" window;
  this prevents two TDLib instances from fighting over the same database (the old
  endless-Connecting failure mode). The log rotates at 8 MiB.
- `src/private_credentials.rs` is a gitignored .rs file; `src/private_credentials.example.rs`
  is the only credential-shaped file in git. There is no credentials file in app data.
- Clipboard verified in the final release exe under the Russian keyboard layout: typing
  physical A/B/C then Ctrl+A, Ctrl+X, Ctrl+V round-tripped `фис` in the composer. The same
  backend normalization applies to every TextInput/LineEdit; Ctrl+C/X/V/A/Z no longer depend
  on the layout.
- Scrollbar/paging verified in the final release exe on the real account: dragging the thumb
  from the bottom to the top of `Vostok BYBIT Impulses` loaded page after page (40-message
  pages, `merged window append=false`, rows capped at 160) and moved from the newest messages
  to `Yesterday 12:57`; releasing kept that window and did not snap to the live end. The
  requests are event-driven (one in flight, next after the merge), with no paging timer.
  A date jump to 2026-07-08 then scrolling down merged a 38-message newer page
  (`append=true`, rows 80 -> 118) and stayed in July with `follow=false`.
- `cargo test --target x86_64-pc-windows-gnu`: 26/26 pass, including the new live-end gating
  tests (a historical window rejects live appends and keeps `open_at_live_end=false` when the
  chat summary is not in the lazy list).
- Per-chat settled anchor trace: same message id and pixel offset before close and after
  reopen (debug trace on the same code path; the anchor is never saved during an in-flight
  page replacement).

## One folder (2026-12-06)

`C:\Users\Kirill\Mortal` is the single self-contained folder: `mortal.exe` (51,137,536 bytes),
runtime DLLs, the full source (including `src/private_credentials.rs`), and `build.ps1`. Run
the exe directly; rebuild in place with `powershell -ExecutionPolicy Bypass -File .\build.ps1`.
There is no `local.env` or `%APPDATA%` credential file. SHA256 of the exe:
`E1D6AC2B1FAB3C5F2B16852E9EFBCFAB5DAB764CF8739893BEED453B13164D8F`.

Do not publish this folder or its exe: both contain personal API credentials. The older
`mortal-0.9.20-win64-final.zip`/`mortal-0.9.20-src.zip` artifacts were removed because they
predate these fixes.

## Known blockers (priority order)

1. True ListView virtualization is still not shipped; the bounded ScrollView window is the
   stable fallback. Any new ListView attempt must pass the same anchor/settle trace.
2. The scrollbar maps to the loaded window, not the whole chat history. Dragging it into the
   top/bottom zone loads pages and keeps chaining while held, but reaching a year-old date
   still involves many pages or the Date popup. A pixel-continuous full-history scrollbar is
   not implemented.
3. Custom emoji mixed inline with regular text use the fallback Unicode glyph; only emoji-only
   premium messages currently draw the fetched custom artwork.
4. Sharp thumbnails for old visible media still need a deterministic pixel-diff test.
5. Sticker/GIF/voice wrapper audit has a manual preview harness; no automated pixel test yet.
6. Linux build is not executable on this box: `wsl.exe` is present but has no distribution,
   `wsl --install -d Ubuntu` needs an elevated/UAC install (and possibly one reboot), and
   Docker is absent. `build-linux.ps1`, `Dockerfile.linux-build` and
   `.github/workflows/build-linux.yml` are ready and upload `mortal-linux-x86_64`; install
   WSL Ubuntu/Docker locally or run the workflow after pushing to produce `dist-linux`.

## User principles

- Stability first: chat scrolling/position must feel invisible; no jerks, no experiments on the user.
- Minimal RAM for a TDLib client (~200 MB real target); no unnecessary features/assets.
- Keep unique advantages: deleted-message archive, inline voice/circles, in-window libmpv, own API keys, native Rust/Slint.
- No crutches: no layout estimates, no duplicate state, no timer-based paging. The scrollbar
  chain is driven by the actual merge event, and page requests are serialized by an explicit
  in-flight flag. Timers are used only for UI settle/animation, never to guess data or layout.
- Test on the real account, both Linux and Windows builds; report measured evidence.

## Rules

- No layout estimates for final positions; no absolute row math.
- Do not reintroduce ListView unless scroll traces pass (no backward jumps at edges).
- Keep TDLib and libmpv; do not port oxigram’s MTProto/GStreamer/software renderer/UI.
- Test on a real account, not only synthetic; record RSS/scroll traces.
- Keep both builds passing; no `/home/kirill` paths in binaries.
