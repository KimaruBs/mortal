#requires -Version 5.1
<#
.SYNOPSIS
  Build Mortal natively on Windows with Rust GNU + a MinGW toolchain.

.DESCRIPTION
  Tested layout: w64devkit is unpacked at C:\w64devkit (gcc.exe, ar.exe and
  windres.exe in C:\w64devkit\bin), or use an MSYS2 MinGW64 shell and pass
  -MinGWBin C:\msys64\mingw64\bin.

  Prerequisites:
    rustup target add x86_64-pc-windows-gnu
    tdlib\lib\libtdjson.dll.a
    mpv-win\libmpv.dll.a
    tdlib\bin\*.dll and mpv-win\*.dll       (runtime DLLs; see BUILD-WINDOWS.md)
#>
param(
    [string]$MinGWBin = "C:\w64devkit\bin",
    [string]$Target = "x86_64-pc-windows-gnu"
)

$ErrorActionPreference = "Stop"
Set-Location -LiteralPath $PSScriptRoot

function Require-File([string]$Path, [string]$Hint) {
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        throw "Missing $Path. $Hint"
    }
}

$gcc = Join-Path $MinGWBin "gcc.exe"
$ar = Join-Path $MinGWBin "ar.exe"
$windres = Join-Path $MinGWBin "windres.exe"
Require-File $gcc "Install w64devkit or MSYS2 MinGW64 and pass -MinGWBin."
Require-File $ar "Install w64devkit or MSYS2 MinGW64 and pass -MinGWBin."
Require-File $windres "Install w64devkit or MSYS2 MinGW64 and pass -MinGWBin."
Require-File (Join-Path $PSScriptRoot "tdlib\lib\libtdjson.dll.a") "Tracked import library is missing."
Require-File (Join-Path $PSScriptRoot "mpv-win\libmpv.dll.a") "Tracked import library is missing."

# Older repository revisions accidentally tracked a text "linker script" named
# libpthread.a (it only contained a /home/kirill/tl-win/... path). GNU ld then picks it
# instead of the real MinGW archive and fails. Remove that invalid stub so -l:libpthread.a
# resolves from the toolchain.
$pthread = Join-Path $PSScriptRoot "tdlib\lib\libpthread.a"
if (Test-Path -LiteralPath $pthread -PathType Leaf) {
    $bytes = [System.IO.File]::ReadAllBytes($pthread)
    $isArchive = $bytes.Length -ge 8 -and [System.Text.Encoding]::ASCII.GetString($bytes, 0, 8) -eq "!<arch>`n"
    if (-not $isArchive) {
        Remove-Item -LiteralPath $pthread -Force
        Write-Host "Removed invalid tdlib\lib\libpthread.a stub; the MinGW toolchain archive is used instead."
    }
}

$runtime = @(
    "tdlib\bin\tdjson.dll",
    "tdlib\bin\libcrypto-3-x64.dll",
    "tdlib\bin\libssl-3-x64.dll",
    "tdlib\bin\libz.dll",
    "mpv-win\libmpv-2.dll"
)
$missingRuntime = $runtime | Where-Object { -not (Test-Path -LiteralPath (Join-Path $PSScriptRoot $_)) }
if ($missingRuntime) {
    throw ("Missing runtime DLLs: {0}. Stage them with .\fetch-win-deps.ps1 -FromDir C:\path\to\release." -f ($missingRuntime -join ", "))
}

$env:PATH = "$MinGWBin;$env:USERPROFILE\.cargo\bin;$env:PATH"
$env:CC_x86_64_pc_windows_gnu = $gcc
$env:AR_x86_64_pc_windows_gnu = $ar
$env:CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER = $gcc
$env:WINDRES = $windres
$env:TDJSON_LIB_DIR = Join-Path $PSScriptRoot "tdlib\lib"
$env:CARGO_BUILD_JOBS = if ($env:CARGO_BUILD_JOBS) { $env:CARGO_BUILD_JOBS } else { "4" }
# Keep build-host paths out of panic messages and debug strings.
$remap = "--remap-path-prefix=$PSScriptRoot=/mortal --remap-path-prefix=$env:USERPROFILE\.cargo\registry=/cargo/registry --remap-path-prefix=$env:USERPROFILE\.rustup=/rustup"
$env:RUSTFLAGS = if ($env:RUSTFLAGS) { "$env:RUSTFLAGS $remap" } else { $remap }

$cargo = Get-Command cargo.exe -ErrorAction SilentlyContinue
if (-not $cargo) {
    throw "cargo.exe was not found. Install Rust from https://rustup.rs and open a new terminal."
}

$installed = (& rustup target list --installed) -split "`r?`n"
if ($installed -notcontains $Target) {
    throw "Rust target $Target is not installed. Run: rustup target add $Target"
}

# Optional: bake the user's own API credentials into this local release build. local builds
# use src/private_credentials.rs; CI can provide MORTAL_API_ID / MORTAL_API_HASH through
# repository secrets. No runtime credential file is read.
if (-not $env:MORTAL_API_ID -and $env:TG_API_ID) { $env:MORTAL_API_ID = $env:TG_API_ID }
if (-not $env:MORTAL_API_HASH -and $env:TG_API_HASH) { $env:MORTAL_API_HASH = $env:TG_API_HASH }
$private = Join-Path $PSScriptRoot "src\private_credentials.rs"
if (Test-Path -LiteralPath $private) {
    Write-Host "Baking API credentials from src/private_credentials.rs."
} elseif ($env:MORTAL_API_ID -and $env:MORTAL_API_HASH) {
    Write-Host "Baking API credentials from MORTAL_API_* environment variables."
} else {
    Write-Host "No private_credentials.rs / MORTAL_API_*: the exe will need TG_API_ID / TG_API_HASH at runtime."
}

& cargo build --release --target $Target
if ($LASTEXITCODE -ne 0) { throw "cargo build failed with exit code $LASTEXITCODE" }

$out = Join-Path $PSScriptRoot "dist-win-natural"
New-Item -ItemType Directory -Force -Path $out | Out-Null
Copy-Item -Force "target\$Target\release\mortal.exe" (Join-Path $out "mortal.exe")
Copy-Item -Force "tdlib\bin\*.dll" $out
Copy-Item -Force "mpv-win\*.dll" $out
@(
    "Mortal 0.9.20"
    "built: $((Get-Date).ToString('yyyy-MM-dd HH:mm:ss'))"
    "features: incremental paging, scrollbar drag paging, non-US keyboard shortcuts, single instance, file log"
) | Set-Content -LiteralPath (Join-Path $out "build-info.txt") -Encoding ascii

Write-Host ""
Write-Host "Built: $out\mortal.exe"
Get-ChildItem $out | Select-Object Name, Length | Format-Table -AutoSize
