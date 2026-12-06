#!/usr/bin/env python3
"""Rebuild Mortal's emoji assets.

Usage:
  python3 tools/fetch_emoji_assets.py --tdesktop /path/to/tdesktop
  python3 tools/fetch_emoji_assets.py --animated-all

The static sheets and emoji.txt must be present in a Telegram Desktop checkout.
Animated WebP files are fetched from Telemoji; only the curated common set is
downloaded unless --animated-all is passed. The full animated set is large
(roughly 100 MB after downscaling) and Telegram's original TGS files are not
redistributed here.
"""
import argparse, json, os, re, subprocess, urllib.request
from concurrent.futures import ThreadPoolExecutor
from io import BytesIO
from pathlib import Path
from PIL import Image

ROOT = Path(__file__).resolve().parent.parent
ASSETS = ROOT / "assets"
STATIC = ASSETS / "emoji" / "static"
ANIM = ASSETS / "emoji" / "anim"
COMMON = """😀 😂 🤣 😊 😍 🥰 😘 😎 🤔 🤨 😐 😑 😬 🙄 😴 😪 🤤 😮 😲 🥳 🤩 😭 😢 😡 🤬 😱 😨 😰 😅 😓 🤗 🤫 🤭 🫢 🫣 🫡 🥺 💩 🤡 💀 👻 👽 🤖 👍 👎 👏 🙏 💪 🤝 ❤️ 🔥 🎉 💯 ✅ ❌ ⭐ ✨ 💥 💔 👀 🙌 👌 ✌️ 🫶""".split()


def norm_emoji_key(seq: str) -> str:
    return "_".join(part for part in seq.split("_") if part not in ("FE0F", "FE0E"))


def key_of_text(text: str) -> str:
    return "_".join(f"{ord(c):X}" for c in text)


def build_static(tdesktop: Path) -> None:
    src = tdesktop / "Telegram" / "Resources" / "emoji"
    STATIC.mkdir(parents=True, exist_ok=True)
    for i in range(1, 9):
        (STATIC / f"emoji_{i}.webp").write_bytes((src / f"emoji_{i}.webp").read_bytes())
    raw = (tdesktop / "Telegram" / "lib_ui" / "emoji.txt").read_text(encoding="utf-8")
    items = re.findall(r'"((?:[^"\\\\]|\\\\.)*)"', raw)
    seen, ordered = set(), []
    for item in items:
        if item not in seen:
            seen.add(item)
            ordered.append(item)
    with (ASSETS / "emoji_static_map.tsv").open("w", encoding="utf-8") as f:
        for i, seq in enumerate(ordered):
            sheet, idx = i // 512 + 1, i % 512
            f.write(f"{key_of_text(seq)}\t{sheet}\t{idx}\t{idx % 32}\t{idx // 32}\n")
    print(f"static map: {len(ordered)} emoji, {sum((STATIC / f'emoji_{i}.webp').stat().st_size for i in range(1, 9)) // 1024} KiB")


def fetch_animated(manifest: Path, all_animated: bool) -> None:
    entries = [x for x in json.loads(manifest.read_text()) if x.get("type") == "animated"]
    by_norm = {}
    for entry in entries:
        by_norm.setdefault(norm_emoji_key(entry["emoji_code"]), entry)
    chosen = entries if all_animated else [by_norm[k] for k in (key_of_text(c) for c in COMMON) if k in by_norm]
    ANIM.mkdir(parents=True, exist_ok=True)

    def one(entry):
        url = "https://media.githubusercontent.com/media/saeedtahmtan/telemoji/main/" + entry["file_webp"]
        data = urllib.request.urlopen(urllib.request.Request(url, headers={"User-Agent": "mortal"}), timeout=120).read()
        im = Image.open(BytesIO(data))
        frames = []
        for i in range(0, im.n_frames, 2):
            im.seek(i)
            frames.append(im.convert("RGBA").resize((128, 128), Image.Resampling.LANCZOS))
        name = norm_emoji_key(entry["emoji_code"]) + ".webp"
        frames[0].save(ANIM / name, format="WEBP", save_all=True, append_images=frames[1:],
                       duration=133, loop=0, quality=58, method=6)
        return name, (ANIM / name).stat().st_size

    with ThreadPoolExecutor(max_workers=6) as pool:
        rows = [r for r in pool.map(one, chosen) if r]
    with (ANIM / "manifest.tsv").open("w") as f:
        for name, size in sorted(rows):
            f.write(f"{name[:-5]}\t{size}\n")
    print(f"animated: {len(rows)} files, {sum(s for _, s in rows) // 1024} KiB")


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("--tdesktop", type=Path, required=True)
    ap.add_argument("--telemoji", type=Path, help="path to a telemoji checkout with emojis.json")
    ap.add_argument("--animated-all", action="store_true")
    args = ap.parse_args()
    build_static(args.tdesktop)
    if args.telemoji:
        fetch_animated(args.telemoji / "emojis.json", args.animated_all)
