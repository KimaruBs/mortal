# Mortal

Native Telegram client built with Rust, Slint, TDLib and libmpv. Single binary,
no Electron or web runtime.

Mortal focuses on a compact native interface and a local archive of deleted
messages.

## Run

Linux:
```sh
# A local build already has src/private_credentials.rs baked in; env is optional.
./dist-linux/run.sh
```

Local builds: copy `src/private_credentials.example.rs` to
`src/private_credentials.rs` and fill in the two constants. `build.rs` compiles that source
file into every debug/release binary; there is no runtime credential file. `TG_API_ID` /
`TG_API_HASH` environment variables still override it for CI/tests.

API credentials are created at <https://my.telegram.org>. `src/private_credentials.rs` is
gitignored and must not be published; a binary built from it must not be published either.

## Build

- Linux: `./build-linux.sh`
- Windows: `.\build-windows.ps1` (see [BUILD-WINDOWS.md](BUILD-WINDOWS.md))
- Linux from Windows: `.\build-linux.ps1` (WSL2 or Docker; direct cross-linking needs a
  Linux sysroot and is not supported)

Both platform builds also run in GitHub Actions (`.github/workflows/`).


## Architecture notes

See [ADOPT.md](ADOPT.md) for the selective oxigram audit, adopted image/fetch ideas,
rejected media/network approaches, and TDLib-vs-UI RSS measurements.

The open chat is a bounded 160-message window. Page events are merged incrementally into the
model and the settled top message is kept by id plus measured pixel offset; initial loads and
jumps replace the window. Older pages are 40 messages. The chat uses a stable ScrollView, not
the Slint ListView that failed the backward-jump trace. The scrollbar moves the loaded window
smoothly; at an edge it requests the next history page, which is merged without rebuilding the
visible rows. Holding the thumb at the top keeps loading older pages until the history ends,
and releasing keeps the message you were looking at instead of snapping to the live end.
Media playback uses lazy mpv cores: at most one core while a video/voice clip is active and
zero idle cores after five seconds.

Text fields use Slint's `TextInput`/`LineEdit` clipboard path. The vendored
`i-slint-backend-winit` normalizes every Ctrl/Meta+letter to its physical Latin key and tracks
the modifier state, so Ctrl+C/V/X/A/Z/Y work on a Russian or other non-US layout on Windows and
Linux without switching to English.

## Emoji assets

Mortal bundles Telegram Desktop's Apple-style static emoji sheets (GPLv3
Telegram Desktop resources), a curated set of Telegram animated emoji rendered
to WebP by the Telemoji project, and a merged Noto Sans + Apple Color Emoji font
for inline text. See [assets/emoji/NOTICE.md](assets/emoji/NOTICE.md) for
provenance. The Telegram/Apple artwork keeps its original rights; it is not
relicensed by Mortal's GPL-3.0-only source.

Sticker, photo, video and GIF messages are bubbleless: the media is edge-to-edge,
and captions (when present) sit in a compact rounded plate with their own time/read
metadata. Text messages keep the normal bubble.

`tools/fetch_emoji_assets.py` rebuilds the static sheets and (optionally) the
animated subset. The full animated set is intentionally not vendored because it
is an order of magnitude larger than the curated common set.

## Build

Linux:

```sh
./build-linux.sh
```

Windows (cross-compile from Linux):

```sh
./build-windows.sh
```

Windows native build: see [BUILD-WINDOWS.md](BUILD-WINDOWS.md) and run
`build-windows.ps1` from PowerShell.

Prebuilt archives are attached to GitHub Releases.

## Data

`~/.local/share/Mortal` on Linux, `%APPDATA%\Mortal` on Windows.
## License

GPL-3.0-only. See [LICENSE](LICENSE).
