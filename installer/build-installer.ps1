<#
.SYNOPSIS
  Builds CloudMount and packages it into dist\CloudMount-Setup-<version>.exe

.DESCRIPTION
  1. cargo build --release, in a folder outside your user profile, then checks that
     the binaries don't contain your user folder path (and so your Windows username)
  2. Downloads the WinFsp installer (verified by SHA-256) so it can be bundled
  3. Compiles installer\cloudmount.iss with Inno Setup

  Needs Inno Setup:  winget install JRSoftware.InnoSetup

.EXAMPLE
  powershell -ExecutionPolicy Bypass -File installer\build-installer.ps1
.EXAMPLE
  # Smaller installer that does not include WinFsp:
  powershell -ExecutionPolicy Bypass -File installer\build-installer.ps1 -NoWinFsp
#>
param(
    [switch]$NoWinFsp,
    # Package the binaries already in BuildDir instead of building.
    [switch]$SkipBuild,
    # Dependencies and build output are kept here, so later builds are quicker.
    # Must be outside your user profile. Safe to delete.
    [string]$BuildDir = (Join-Path $env:PUBLIC "cloudmount-build")
)
$ErrorActionPreference = "Stop"

# WinFsp 2.1 (WinFsp 2025). Update both lines together when a new release comes out;
# the hash is listed on https://github.com/winfsp/winfsp/releases
$WinFspUrl  = "https://github.com/winfsp/winfsp/releases/download/v2.1/winfsp-2.1.25156.msi"
$WinFspHash = "073A70E00F77423E34BED98B86E600DEF93393BA5822204FAC57A29324DB9F7A"

$root = Split-Path $PSScriptRoot -Parent
$BuildDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($BuildDir)
$bin = Join-Path $BuildDir "target\release"
$savedEnv = @{}
foreach ($n in "CARGO_HOME", "CARGO_ENCODED_RUSTFLAGS") { $savedEnv[$n] = [Environment]::GetEnvironmentVariable($n) }

# True if the file contains this user's profile path (C:\Users\<name>), in UTF-8 or UTF-16.
function Test-ContainsUserPath([string]$Path) {
    $latin1 = [Text.Encoding]::GetEncoding(28591)   # maps every byte to one character
    $text = $latin1.GetString([IO.File]::ReadAllBytes($Path))
    $userDir = $env:USERPROFILE
    foreach ($needle in $userDir, $userDir.Replace("\", "/"), $userDir.Replace("\", "\\")) {
        foreach ($enc in [Text.Encoding]::UTF8, [Text.Encoding]::Unicode) {
            $bytes = $latin1.GetString($enc.GetBytes($needle))
            if ($text.IndexOf($bytes, [StringComparison]::OrdinalIgnoreCase) -ge 0) { return $true }
        }
    }
    return $false
}

Push-Location $root
try {
    if (-not $SkipBuild) {
        # Compilers embed source paths in the exe. The C libraries ignore Rust's
        # --remap-path-prefix, so dependencies are kept and built outside the user profile.
        if (-not (Test-Path $BuildDir)) {
            New-Item -ItemType Directory $BuildDir | Out-Null
            # Only this user, administrators and SYSTEM may touch the build files.
            $sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
            icacls $BuildDir /inheritance:r /grant:r "*${sid}:(OI)(CI)F" "*S-1-5-32-544:(OI)(CI)F" "*S-1-5-18:(OI)(CI)F" | Out-Null
            if ($LASTEXITCODE -ne 0) { throw "could not set permissions on $BuildDir" }
        }
        $rustup = if ($env:RUSTUP_HOME) { $env:RUSTUP_HOME } else { Join-Path $env:USERPROFILE ".rustup" }
        $env:CARGO_HOME = Join-Path $BuildDir "cargo"
        $env:CARGO_ENCODED_RUSTFLAGS = "--remap-path-prefix=$rustup=rustup"

        Write-Host "Building CloudMount (release) in $BuildDir..." -ForegroundColor Cyan
        cargo build --release --locked --target-dir (Join-Path $BuildDir "target")
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
    }
    foreach ($exe in "CloudMount.exe", "cloudmount-cli.exe") {
        $file = Join-Path $bin $exe
        if (-not (Test-Path $file)) { throw "$file not found" }
        if (Test-ContainsUserPath $file) { throw "$file contains your user folder path ($env:USERPROFILE); not packaging it" }
    }
    Write-Host "No user folder path in the binaries."

    $meta = cargo metadata --no-deps --format-version 1 | ConvertFrom-Json
    $version = ($meta.packages | Where-Object name -eq "cloudmount-tray").version
    Write-Host "Version $version"

    $deps = Join-Path $PSScriptRoot "deps"
    $msi = Join-Path $deps "winfsp.msi"
    if ($NoWinFsp) {
        if (Test-Path $msi) { Remove-Item $msi }
        Write-Host "Not bundling WinFsp." -ForegroundColor Yellow
    } else {
        New-Item -ItemType Directory -Force $deps | Out-Null
        $ok = (Test-Path $msi) -and ((Get-FileHash $msi -Algorithm SHA256).Hash -eq $WinFspHash)
        if (-not $ok) {
            Write-Host "Downloading WinFsp..." -ForegroundColor Cyan
            Invoke-WebRequest $WinFspUrl -OutFile $msi -UseBasicParsing
            $hash = (Get-FileHash $msi -Algorithm SHA256).Hash
            if ($hash -ne $WinFspHash) {
                Remove-Item $msi
                throw "WinFsp download failed verification (got $hash)"
            }
        }
        Write-Host "WinFsp verified and will be bundled."
    }

    $candidates = @(
        "$env:ProgramFiles\Inno Setup 7\ISCC.exe",
        "${env:ProgramFiles(x86)}\Inno Setup 7\ISCC.exe",
        "$env:LOCALAPPDATA\Programs\Inno Setup 7\ISCC.exe",
        "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
        "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe"
    )
    $iscc = $candidates | Where-Object { Test-Path $_ } | Select-Object -First 1
    if (-not $iscc) {
        $cmd = Get-Command ISCC.exe -ErrorAction SilentlyContinue
        if ($cmd) { $iscc = $cmd.Source }
    }
    if (-not $iscc) { throw "Inno Setup not found. Install it with:  winget install JRSoftware.InnoSetup" }

    Write-Host "Compiling installer with $iscc" -ForegroundColor Cyan
    & $iscc "/DAppVersion=$version" "/DBinDir=$bin" (Join-Path $PSScriptRoot "cloudmount.iss")
    if ($LASTEXITCODE -ne 0) { throw "Inno Setup failed" }

    $out = Join-Path $root "dist\CloudMount-Setup-$version.exe"
    Write-Host "`nDone: $out" -ForegroundColor Green
} finally {
    foreach ($n in $savedEnv.Keys) {
        if ($null -eq $savedEnv[$n]) { Remove-Item "env:$n" -ErrorAction SilentlyContinue }
        else { Set-Item "env:$n" $savedEnv[$n] }
    }
    Pop-Location
}
