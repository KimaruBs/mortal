# Building the Linux binary from Windows

Mortal links against Linux builds of TDLib, libmpv, fontconfig/freetype and the
system C library. Windows has none of those, so a direct "cross-link" from a
Windows shell is not possible without shipping an entire Linux sysroot. The
supported path is to run the normal `build-linux.sh` inside a Linux environment:

1. **WSL2** (recommended on Windows 10/11)
2. **Docker Desktop**
3. **GitHub Actions** (`.github/workflows/build-linux.yml`) after pushing

`build-linux.ps1` wraps options 1 and 2 and writes the result to `dist-linux\`.

## WSL2

One-time setup (Administrator PowerShell, then reboot once if Windows asks):

```powershell
wsl --install -d Ubuntu
```

Inside Ubuntu install the build dependencies and Rust once:

```sh
sudo apt-get update
sudo apt-get install -y build-essential pkg-config \
  libfontconfig1-dev libfreetype6-dev \
  libx11-dev libxcb1-dev libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev \
  libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev \
  libgl1-mesa-dev libegl1-mesa-dev libgles2-mesa-dev \
  libdbus-1-dev libssl-dev zlib1g-dev
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
```

Then, from this repository:

```powershell
.\build-linux.ps1 -Engine wsl
```

The script converts the current directory with `wslpath`, runs
`bash build-linux.sh` in the selected distribution, and checks that
`dist-linux/mortal` exists. Pass `-Distro Ubuntu-24.04` to select a specific
distribution.

## Docker Desktop

```powershell
.\build-linux.ps1 -Engine docker
```

This builds `Dockerfile.linux-build` (Rust + the Slint/TDLib/mpv development
packages) and runs `build-linux.sh` with the repository mounted at `/work`.
The Docker daemon must be running.

## CI

`.github/workflows/build-linux.yml` runs the same `build-linux.sh` on
`ubuntu-24.04` and uploads `dist-linux/` as an artifact. This is the simplest
path when no local Linux environment is available.

## Notes

- The repository already contains `tdlib-linux/` (libtdjson, headers, and the
  `mpv` runtime directory), so the Linux build does not download TDLib.
- `build-linux.sh` sets an `$ORIGIN` rpath: the binary loads `libtdjson` and
  `libmpv` from its own directory. Keep `dist-linux/` together when copying it.
- The reverse direction (Linux → Windows) is `build-windows.sh`, which uses a
  MinGW/zig toolchain and is unrelated to this script.
