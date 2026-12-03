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

## Build

Linux:

```sh
./build-linux.sh
```

Windows (cross-compile from Linux):

```sh
./build-windows.sh
```

Prebuilt archives are attached to GitHub Releases.

## Data

`~/.local/share/Mortal` on Linux, `%APPDATA%\Mortal` on Windows.
On first launch, an existing data directory from the previous app name is migrated
automatically, including the TDLib session, SQLite archive and caches, so no re-login
is required.

## License

MIT.
