# Emoji asset provenance

- `static/emoji_*.webp` and `static_map.tsv` come from Telegram Desktop's
  `Telegram/Resources/emoji` and `Telegram/lib_ui/emoji.txt`
  (https://github.com/telegramdesktop/tdesktop, GPL-3.0-only).
  They are the "Mac" (Apple-style) emoji set used by Telegram Desktop.
- `anim/*.webp` are Telegram's animated emoji TGS assets converted to animated WebP
  by the Telemoji project (https://github.com/saeedtahmtan/telemoji).
  The original TGS artwork is Telegram's; the converter and site are separate.
- `../MortalSansEmoji.ttf` is a Noto Sans Latin font merged with Apple Color Emoji
  (Low Quality TTC from https://github.com/PoomSmart/EmojiFonts) so inline text keeps
  normal Latin metrics while emoji use Apple's color artwork.

The Mortal source code is GPL-3.0-only. The Telegram/Apple emoji artwork is **not**
relicensed by Mortal; it retains the rights and terms of its original authors.
