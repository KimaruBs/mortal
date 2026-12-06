Mortal 0.9.20 - one-folder build

Run mortal.exe. Keep the DLLs in this folder.

This folder contains the full source and src/private_credentials.rs.
Rebuild in place with:
  powershell -ExecutionPolicy Bypass -File .\build.ps1
build.rs compiles that source file into every build, so the exe has
TG_API_ID / TG_API_HASH baked in. There is no local.env or AppData env file.

dist-linux/ is the Linux CI artifact (built without local secrets): run it with
TG_API_ID / TG_API_HASH in the environment, or rebuild it from this folder on Linux/WSL
so src/private_credentials.rs is baked in.

Do not publish this folder or the exe: src/private_credentials.rs and the
binary contain the owner's Telegram API credentials.
