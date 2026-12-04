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

$env:PATH = "$MinGWBin;$env:USERPROFILE\.cargo\bin;$env:PATH"
$env:CC_x86_64_pc_windows_gnu = $gcc
$env:AR_x86_64_pc_windows_gnu = $ar
$env:CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER = $gcc
$env:WINDRES = $windres
$env:TDJSON_LIB_DIR = Join-Path $PSScriptRoot "tdlib\lib"
$env:CARGO_BUILD_JOBS = if ($env:CARGO_BUILD_JOBS) { $env:CARGO_BUILD_JOBS } else { "4" }

$installed = (& rustup target list --installed) -split "`r?`n"
if ($installed -notcontains $Target) {
    throw "Rust target $Target is not installed. Run: rustup target add $Target"
}

& cargo build --release --target $Target
if ($LASTEXITCODE -ne 0) { throw "cargo build failed with exit code $LASTEXITCODE" }

$out = Join-Path $PSScriptRoot "dist-win-natural"
New-Item -ItemType Directory -Force -Path $out | Out-Null
Copy-Item -Force "target\$Target\release\mortal.exe" (Join-Path $out "mortal.exe")
Copy-Item -Force "tdlib\bin\*.dll" $out
Copy-Item -Force "mpv-win\*.dll" $out

Write-Host ""
Write-Host "Built: $out\mortal.exe"
Get-ChildItem $out | Select-Object Name, Length | Format-Table -AutoSize
