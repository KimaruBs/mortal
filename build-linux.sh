#!/bin/sh
# Сборка релизного бинарника под Linux (x86_64) и обновление dist-linux/
# Всё нужное лежит внутри проекта: tdlib-linux/ (libtdjson + заголовки fontconfig).
set -e
cd "$(dirname "$0")"

# GitHub source ZIPs and non-symlink Windows checkouts turn symlinks into tiny text files
# containing the link target. Recreate the real symlinks the linker needs.
resolve_system_lib() {
    name="$1"
    for p in "/usr/lib/x86_64-linux-gnu/$name" "/usr/lib64/$name" "/usr/lib/$name"; do
        if [ -e "$p" ]; then
            echo "$p"
            return 0
        fi
    done
    if command -v ldconfig >/dev/null 2>&1; then
        ldconfig -p 2>/dev/null | awk -v n="$name" '$1 == n { print $NF; exit }'
    fi
}
materialize_link() {
    path="$1"
    target="$2"
    content=""
    if [ -L "$path" ]; then
        # A git checkout has real symlinks; leave them alone unless they are dangling
        # (the Fedora /usr/lib64 targets do not exist on Debian/Ubuntu).
        [ -e "$path" ] && return 0
        content=$(readlink "$path")
    elif [ -f "$path" ]; then
        # A ZIP or non-symlink checkout stores the target as a tiny text file.
        size=$(wc -c < "$path" | tr -d ' ')
        [ "$size" -lt 256 ] || return 0
        content=$(tr -d '\r\n' < "$path")
    else
        return 0
    fi
    case "$content" in
        /*)
            if [ ! -e "$content" ]; then
                resolved=$(resolve_system_lib "$(basename "$content")")
                [ -n "$resolved" ] && content="$resolved"
            fi
            ;;
    esac
    if [ "$content" = "$target" ] || [ -e "$content" ]; then
        rm -f "$path"
        ln -s "$content" "$path"
    fi
}
materialize_link tdlib-linux/lib/libtdjson.so libtdjson.so.1.8.71
materialize_link tdlib-linux/lib/libfontconfig.so /usr/lib64/libfontconfig.so.1
materialize_link tdlib-linux/lib/libfreetype.so /usr/lib64/libfreetype.so.6
materialize_link tdlib-linux/mpv/libmpv.so libmpv.so.2
materialize_link tdlib-linux/mpv/libmpv.so.2 libmpv.so.2.5.0

export PATH="$HOME/.cargo/bin:$PATH"
# Credentials are compiled from src/private_credentials.rs when present. CI can provide
# MORTAL_API_ID / MORTAL_API_HASH instead; no runtime credential file is read.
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
