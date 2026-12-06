Mortal 0.9.20 - one-folder build

Run mortal.exe. Keep the DLLs in this folder.

This folder contains the full source and local.env. Rebuild with:
  powershell -ExecutionPolicy Bypass -File .\build.ps1
local.env is read by build.rs on every build, so the resulting exe has
TG_API_ID / TG_API_HASH baked in and needs no separate env file.

Do not publish this folder or the exe: local.env and the binary contain
the owner's Telegram API credentials. For a public build, remove local.env
and build with your own keys (or CI secrets).
