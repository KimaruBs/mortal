#!/bin/sh
# Кросс-сборка Windows-версии (x86_64-pc-windows-gnu) без установки MinGW в систему.
# Toolchain root is overridable:
#   MORTAL_WIN_TOOLCHAIN=/path/to/tl-win   (default: $HOME/tl-win)
#   MORTAL_ZIGCC=/path/to/zigcc            (default: $MORTAL_WIN_TOOLCHAIN/bin/zigcc)
# Windows-TDLib stays in tdlib/ of this repository.
set -e
cd "$(dirname "$0")"

# Fedora's cross-GCC lacks the C frontend (cc1), so use Zig's bundled clang/lld for both
# compiling C (rusqlite) and linking the final exe. Binutils only provides `ar`.
WIN_TOOLCHAIN="${MORTAL_WIN_TOOLCHAIN:-$HOME/tl-win}"
ZIGCC="${MORTAL_ZIGCC:-$WIN_TOOLCHAIN/bin/zigcc}"
MINGW_BIN="$WIN_TOOLCHAIN/root/usr/bin"
export PATH="$WIN_TOOLCHAIN/bin:$MINGW_BIN:$HOME/.cargo/bin:$PATH"
export CC_x86_64_pc_windows_gnu="$ZIGCC"
# C (sqlite) is compiled by Zig (Fedora's cross-GCC has no cc1), but linking is done by
# MinGW-GCC: it knows the MinGW CRT/import-library layout, and linking does not need cc1.
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER="$MINGW_BIN/x86_64-w64-mingw32-gcc"
export AR_x86_64_pc_windows_gnu="$MINGW_BIN/x86_64-w64-mingw32-ar"
export WINDRES="${WINDRES:-$MINGW_BIN/x86_64-w64-mingw32-windres}"
export TDJSON_LIB_DIR="$PWD/tdlib/lib"
# Linux rpath-флаги для Windows не нужны; only the path remapping applies.
REMAP="--remap-path-prefix=$PWD=/mortal --remap-path-prefix=$HOME/.cargo/registry=/cargo/registry --remap-path-prefix=$HOME/.rustup=/rustup"
export RUSTFLAGS="${RUSTFLAGS:-} $REMAP"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}"

cargo build --release --target x86_64-pc-windows-gnu

mkdir -p dist-win
cp -f target/x86_64-pc-windows-gnu/release/mortal.exe dist-win/mortal.exe
cp -f tdlib/bin/*.dll dist-win/
# libmpv (in-window player) and its import library are vendored under mpv-win/.
cp -f mpv-win/*.dll dist-win/
echo "Готово: $(pwd)/dist-win"
ls -lh dist-win
