#requires -Version 5.1
<#
  Rebuild this folder in place.

  `build.rs` compiles src/private_credentials.rs into every binary, so the result starts
  without a separate env file. The built exe and its DLLs are copied next to this script,
  keeping one self-contained folder.
#>
param(
    [string]$MinGWBin = "$env:USERPROFILE\tools\w64devkit\bin"
)

$ErrorActionPreference = "Stop"
Set-Location -LiteralPath $PSScriptRoot

if (-not (Test-Path -LiteralPath (Join-Path $MinGWBin "gcc.exe"))) {
    throw "MinGW gcc not found at $MinGWBin. Pass -MinGWBin C:\path\to\w64devkit\bin."
}
if (-not (Test-Path -LiteralPath (Join-Path $PSScriptRoot "src\private_credentials.rs"))) {
    throw "src/private_credentials.rs is missing. Put the API_ID / API_HASH constants there."
}

& (Join-Path $PSScriptRoot "build-windows.ps1") -MinGWBin $MinGWBin
if ($LASTEXITCODE -ne 0) {
    throw "build-windows.ps1 failed with exit code $LASTEXITCODE"
}

Copy-Item -Force -Path (Join-Path $PSScriptRoot "dist-win-natural\*") -Destination $PSScriptRoot
Write-Host ""
Write-Host "Rebuilt in place: $PSScriptRoot\mortal.exe"
Write-Host "API credentials from src/private_credentials.rs are baked into this binary."
