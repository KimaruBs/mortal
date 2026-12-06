#requires -Version 5.1
<#
.SYNOPSIS
  Build the Linux x86_64 Mortal binary from Windows.

.DESCRIPTION
  Windows cannot link a full Slint/TDLib/libmpv Linux executable without a Linux
  sysroot, so this wrapper runs the repository's real `build-linux.sh` in a Linux
  environment:
    * WSL2 with an installed distribution (preferred)
    * or Docker Desktop with the supplied Dockerfile.linux-build

  The output is written to .\dist-linux inside this repository.

.EXAMPLE
  .\build-linux.ps1
  .\build-linux.ps1 -Engine wsl -Distro Ubuntu
  .\build-linux.ps1 -Engine docker
#>
param(
    [ValidateSet("auto", "wsl", "docker")]
    [string]$Engine = "auto",
    [string]$Distro = ""
)

$ErrorActionPreference = "Stop"
Set-Location -LiteralPath $PSScriptRoot

function Find-WslDistro {
    $wsl = Get-Command wsl.exe -ErrorAction SilentlyContinue
    if (-not $wsl) { return $null }
    $raw = & wsl.exe -l -q 2>$null
    $code = $LASTEXITCODE
    if ($code -ne 0) { return $null }
    $distros = @($raw |
        ForEach-Object { ($_ -replace "\0", "").Trim() } |
        Where-Object {
            $_ -and
            $_ -notmatch "wsl\.exe" -and
            $_ -notmatch "\(c\)" -and
            $_ -notmatch "Microsoft Corporation" -and
            $_ -notmatch "^docker-desktop"
        })
    if ($Distro) {
        if ($distros -notcontains $Distro) {
            throw "WSL distribution '$Distro' is not installed. Installed: $($distros -join ', ')"
        }
        return $Distro
    }
    if ($distros.Count -gt 0) { return $distros[0] }
    return $null
}

function Invoke-WslBuild([string]$Name) {
    $linuxPath = (& wsl.exe -d $Name -- wslpath -a $PSScriptRoot).Trim()
    if (-not $linuxPath) { throw "wslpath failed for $PSScriptRoot" }
    & wsl.exe -d $Name -- bash -lc "export PATH=`"`$HOME/.cargo/bin:`$PATH`"; command -v cargo >/dev/null && command -v cc >/dev/null" 2>$null
    if ($LASTEXITCODE -ne 0) {
        throw "WSL '$Name' has no Rust/C toolchain. See BUILD-LINUX.md: install build-essential, the X11/fontconfig dev packages, and rustup inside WSL."
    }
    Write-Host "Building Linux binary in WSL '$Name' at $linuxPath"
    & wsl.exe -d $Name -- bash -lc "cd '$linuxPath' && bash build-linux.sh"
    if ($LASTEXITCODE -ne 0) { throw "Linux build failed with exit code $LASTEXITCODE" }
}

function Invoke-DockerBuild {
    $docker = Get-Command docker.exe -ErrorAction SilentlyContinue
    if (-not $docker) {
        throw "docker.exe was not found. Install WSL2+Ubuntu ('wsl --install -d Ubuntu') or Docker Desktop; see BUILD-LINUX.md."
    }
    & docker.exe info *> $null
    if ($LASTEXITCODE -ne 0) {
        throw "Docker is installed but the daemon is not running. Start Docker Desktop and retry, or use -Engine wsl."
    }
    Write-Host "Building Linux binary in Docker (Dockerfile.linux-build)"
    & docker.exe build -f Dockerfile.linux-build -t mortal-linux-builder .
    if ($LASTEXITCODE -ne 0) { throw "docker build failed with exit code $LASTEXITCODE" }
    & docker.exe run --rm -v "${PSScriptRoot}:/work" -w /work mortal-linux-builder bash build-linux.sh
    if ($LASTEXITCODE -ne 0) { throw "Linux build failed with exit code $LASTEXITCODE" }
}

$wslDistro = if ($Engine -in @("auto", "wsl")) { Find-WslDistro } else { $null }

if ($Engine -eq "wsl" -and -not $wslDistro) {
    throw "No WSL distribution found. Install one with: wsl --install -d Ubuntu  (then reboot once)."
}

if ($wslDistro -and $Engine -in @("auto", "wsl")) {
    Invoke-WslBuild $wslDistro
} elseif ($Engine -in @("auto", "docker")) {
    Invoke-DockerBuild
} else {
    throw "No Linux build backend. Install WSL2+Ubuntu (wsl --install -d Ubuntu) or Docker Desktop, then retry."
}

$out = Join-Path $PSScriptRoot "dist-linux\mortal"
if (-not (Test-Path $out)) { throw "Build reported success, but $out is missing." }
Write-Host ""
Write-Host "Built: $out"
Get-ChildItem (Split-Path $out) | Select-Object Name, Length | Format-Table -AutoSize
