# Building Mortal natively on Windows

Cross-building from Linux with `build-windows.sh` still works, but this is the
native Windows path. Use a Rust GNU toolchain plus a MinGW-w64 toolchain.

## Toolchain

1. Install Rust from <https://rustup.rs>.
2. Install a MinGW toolchain:
   - **w64devkit** (simplest): <https://github.com/skeeto/w64devkit/releases>
     Unpack to `C:\w64devkit`; `gcc.exe` must be in `C:\w64devkit\bin`.
   - or **MSYS2**: install the `mingw-w64-x86_64-gcc` package and use
     `C:\msys64\mingw64\bin`.
3. Add the GNU Rust target:

```powershell
rustup target add x86_64-pc-windows-gnu
```

## Runtime dependencies

Tracked in the repository:

```text
tdlib/lib/libtdjson.dll.a
mpv-win/libmpv.dll.a
```

Not tracked (too large): `tdjson.dll`, `libmpv-2.dll`, OpenSSL and zlib DLLs.

Stage them once with an existing release folder:

```powershell
.\fetch-win-deps.ps1 -FromDir C:\path\to\dist-win
```

or download them:

```powershell
.\fetch-win-deps.ps1 `
  -TdjsonUrl https://example.invalid/tdjson.dll `
  -MpvUrl https://example.invalid/libmpv-2.dll `
  -OpenSslZipUrl https://example.invalid/openssl-win64.zip `
  -ZlibUrl https://example.invalid/libz.dll
```

`libz.dll` is also picked up automatically if the OpenSSL bundle contains it; otherwise
pass `-ZlibUrl` or copy it next to the other runtime DLLs.

The expected locations are:

```text
tdlib\bin\tdjson.dll
tdlib\bin\libcrypto-3-x64.dll
tdlib\bin\libssl-3-x64.dll
tdlib\bin\libz.dll
mpv-win\libmpv-2.dll
```

`libz.dll` can be copied from the same OpenSSL/zlib runtime bundle used by the
project. Do not commit the DLLs.

## Build

From PowerShell in the repository root:

```powershell
.\build-windows.ps1 -MinGWBin C:\w64devkit\bin
```

For MSYS2:

```powershell
.\build-windows.ps1 -MinGWBin C:\msys64\mingw64\bin
```

Output:

```text
dist-win-natural\mortal.exe
dist-win-natural\*.dll
```

The script sets:

- `CC_x86_64_pc_windows_gnu`, `AR_x86_64_pc_windows_gnu`
- `CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER`
- `WINDRES`
- `TDJSON_LIB_DIR=tdlib\lib`
- optional `MORTAL_API_ID` / `MORTAL_API_HASH` from the process environment, or the local
  `src/private_credentials.rs` source file (gitignored), baking the credentials into this
  build. A public checkout only has `src/private_credentials.example.rs`; do not publish a
  binary built with your personal credentials.

## Notes

- `rusqlite` builds bundled SQLite through the MinGW C compiler.
- Keep `tdlib\lib\libtdjson.dll.a` and `mpv-win\libmpv.dll.a`; they are small
  import libraries and make the native link deterministic.
- Older revisions accidentally tracked a text stub named `tdlib\lib\libpthread.a`.
  `build-windows.ps1` detects and removes it; the real `libpthread.a` from the MinGW
  toolchain is used instead.
- The script refuses to build when a runtime DLL is missing and prints the
  `fetch-win-deps.ps1` command to stage it.
- If `windres` is not on `PATH`, pass a toolchain whose `bin` contains it.
- The native Windows release is built and smoke-tested with the layout/wrapper harnesses;
  the Linux cross-build remains available through `build-windows.sh`.
