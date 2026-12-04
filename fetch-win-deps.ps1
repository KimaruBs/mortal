#requires -Version 5.1
<#
.SYNOPSIS
  Stage the Windows runtime DLLs Mortal needs.

  The import libraries are tracked in git:
    tdlib\lib\libtdjson.dll.a
    mpv-win\libmpv.dll.a

  The DLLs themselves are intentionally not tracked. Use one of:
    .\fetch-win-deps.ps1 -FromDir C:\path\to\existing\dist-win
    .\fetch-win-deps.ps1 -TdjsonUrl <url> -MpvUrl <url> -OpenSslZipUrl <url>
    copy them manually into tdlib\bin\ and mpv-win\
#>
param(
    [string]$FromDir,
    [string]$TdjsonUrl,
    [string]$MpvUrl,
    [string]$OpenSslZipUrl
)

$ErrorActionPreference = "Stop"
Set-Location -LiteralPath $PSScriptRoot
New-Item -ItemType Directory -Force tdlib\bin, mpv-win | Out-Null

$files = @(
    "tdlib\bin\tdjson.dll",
    "tdlib\bin\libcrypto-3-x64.dll",
    "tdlib\bin\libssl-3-x64.dll",
    "tdlib\bin\libz.dll",
    "mpv-win\libmpv-2.dll"
)

if ($FromDir) {
    foreach ($rel in $files) {
        $name = Split-Path $rel -Leaf
        $src = Join-Path $FromDir $name
        if (-not (Test-Path -LiteralPath $src)) { throw "Missing $src" }
        Copy-Item -Force $src $rel
    }
}
if ($TdjsonUrl) {
    Invoke-WebRequest -Uri $TdjsonUrl -OutFile "tdlib\bin\tdjson.dll"
}
if ($MpvUrl) {
    Invoke-WebRequest -Uri $MpvUrl -OutFile "mpv-win\libmpv-2.dll"
}
if ($OpenSslZipUrl) {
    $tmp = Join-Path $env:TEMP "mortal-openssl.zip"
    $dst = Join-Path $env:TEMP "mortal-openssl"
    Invoke-WebRequest -Uri $OpenSslZipUrl -OutFile $tmp
    Remove-Item -Recurse -Force $dst -ErrorAction SilentlyContinue
    Expand-Archive -Path $tmp -DestinationPath $dst
    foreach ($name in @("libcrypto-3-x64.dll", "libssl-3-x64.dll")) {
        $found = Get-ChildItem $dst -Recurse -Filter $name | Select-Object -First 1
        if (-not $found) { throw "$name not found in OpenSSL archive" }
        Copy-Item -Force $found.FullName (Join-Path "tdlib\bin" $name)
    }
}
if (-not $FromDir -and -not $TdjsonUrl -and -not $MpvUrl -and -not $OpenSslZipUrl) {
    Write-Host "No sources given. Place these files manually:"
    $files | ForEach-Object {
        $state = if (Test-Path $_) { "present" } else { "MISSING" }
        Write-Host ("  {0,-40} {1}" -f $_, $state)
    }
}

foreach ($rel in $files) {
    if (-not (Test-Path -LiteralPath $rel)) { throw "Still missing $rel" }
}
Write-Host "Windows runtime DLLs staged."
