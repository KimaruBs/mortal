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
