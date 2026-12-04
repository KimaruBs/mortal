# Mortal

Native Telegram client built with Rust, Slint, TDLib and libmpv. Single binary,
no Electron or web runtime.

Mortal focuses on a compact native interface and a local archive of deleted
messages.

## Run

```sh
export TG_API_ID=123456
export TG_API_HASH=0123456789abcdef0123456789abcdef
./dist-linux/run.sh
```

API credentials are created at <https://my.telegram.org>.


## Architecture notes

See [ADOPT.md](ADOPT.md) for the selective oxigram audit, adopted image/fetch ideas,
rejected media/network approaches, and TDLib-vs-UI RSS measurements.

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
