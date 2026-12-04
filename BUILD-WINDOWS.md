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
  -OpenSslZipUrl https://example.invalid/openssl-win64.zip
```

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

## Notes

- `rusqlite` builds bundled SQLite through the MinGW C compiler.
- Keep `tdlib\lib\libtdjson.dll.a` and `mpv-win\libmpv.dll.a`; they are small
  import libraries and make the native link deterministic.
- If `windres` is not on `PATH`, pass a toolchain whose `bin` contains it.
- The Linux cross-build still validates the windows-gnu target in CI; the native
  script cannot be executed from this Linux workspace, so its syntax is shipped
  for the user to run after rebooting into Windows.
