#!/bin/sh
# Сборка релизного бинарника под Linux (x86_64) и обновление dist-linux/
# Всё нужное лежит внутри проекта: tdlib-linux/ (libtdjson + заголовки fontconfig).
set -e
cd "$(dirname "$0")"

export PATH="$HOME/.cargo/bin:$PATH"
export TDJSON_LIB_DIR="${TDJSON_LIB_DIR:-$PWD/tdlib-linux/lib}"
export PKG_CONFIG_PATH="${PKG_CONFIG_PATH:-$PWD/tdlib-linux/pkgconfig}"
# $ORIGIN -> бинарник ищет .so рядом с собой; --disable-new-dtags делает RPATH
# (а не RUNPATH), чтобы он работал и для зависимостей libtdjson/libmpv.
# $ORIGIN/mpv -> libmpv и его нестандартные зависимости (mujs, lua5.1, Xpresent).
# Keep developer paths out of panic messages / debug strings.
REMAP="--remap-path-prefix=$PWD=/mortal --remap-path-prefix=$HOME/.cargo/registry=/cargo/registry --remap-path-prefix=$HOME/.rustup=/rustup"
export RUSTFLAGS="${RUSTFLAGS:--C link-arg=-Wl,-rpath,\$ORIGIN -C link-arg=-Wl,-rpath,\$ORIGIN/mpv -C link-arg=-Wl,--disable-new-dtags} $REMAP"

cargo build --release

mkdir -p dist-linux
cp -f target/release/mortal dist-linux/mortal
# Clean libraries from previous TDLib versions, then copy the bundled 1.8.71 build.
rm -f dist-linux/libtdjson.so* dist-linux/libtdclient.so* dist-linux/libtdapi.so*
cp -f tdlib-linux/lib/libtdjson.so.1.8.71 dist-linux/
ln -sf libtdjson.so.1.8.71 dist-linux/libtdjson.so
chmod +x dist-linux/mortal

# libmpv + его недостающие в Fedora зависимости. Копируем каталог целиком, включая
# симлинки libmpv.so.2/libmpv.so (нужны линковке и dlopen-совместимости).
rm -rf dist-linux/mpv
cp -a tdlib-linux/mpv dist-linux/

cat > dist-linux/run.sh <<'EOF'
#!/bin/sh
# Launcher for the Linux build. Keeps the bundled TDLib and libmpv libraries discoverable
# even if the binary is moved together with this folder.
#
# RUST_LOG по умолчанию ограничен warn: без этого библиотеки zbus/accesskit
# засыпают терминал INFO-логами. Переопределить: RUST_LOG=info ./run.sh
HERE=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
# Optional private credentials: TG_API_ID / TG_API_HASH.
[ -f "$HOME/.config/mortal/env" ] && . "$HOME/.config/mortal/env"
exec env RUST_LOG="${RUST_LOG:-warn}" \
    LD_LIBRARY_PATH="$HERE/mpv:$HERE${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" \
    "$HERE/mortal" "$@"
EOF
chmod +x dist-linux/run.sh

# Desktop entry so taskbars can associate the window (WM_CLASS=mortal) with the icon.
# Exec=mortal assumes the installed binary/wrapper is on PATH; the portable dist folder is
# launched through run.sh.
cat > dist-linux/mortal.desktop <<EOF
[Desktop Entry]
Type=Application
Name=Mortal
Comment=Lightweight Telegram client
Exec=mortal
Icon=mortal
Terminal=false
Categories=Network;InstantMessaging;Chat;
StartupNotify=true
StartupWMClass=mortal
EOF
cp -f assets/mortal.png dist-linux/mortal.png

echo "Готово: $(pwd)/dist-linux"
ldd dist-linux/mortal | grep -Ei "tdjson|tdclient|tdapi" || true
echo "libmpv deps:"
LD_LIBRARY_PATH="$(pwd)/dist-linux/mpv" ldd dist-linux/mpv/libmpv.so.2 | grep -i "not found" || echo "  all resolved"
