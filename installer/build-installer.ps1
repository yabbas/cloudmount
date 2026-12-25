<#
.SYNOPSIS
  Builds CloudMount and packages it into dist\CloudMount-Setup-<version>.exe

.DESCRIPTION
  1. cargo build --release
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
    [switch]$SkipBuild
)
$ErrorActionPreference = "Stop"

# WinFsp 2.1 (WinFsp 2025). Update both lines together when a new release comes out;
# the hash is listed on https://github.com/winfsp/winfsp/releases
$WinFspUrl  = "https://github.com/winfsp/winfsp/releases/download/v2.1/winfsp-2.1.25156.msi"
$WinFspHash = "073A70E00F77423E34BED98B86E600DEF93393BA5822204FAC57A29324DB9F7A"

$root = Split-Path $PSScriptRoot -Parent
Push-Location $root
try {
    if (-not $SkipBuild) {
        Write-Host "Building CloudMount (release)..." -ForegroundColor Cyan
        cargo build --release
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
    }
    foreach ($exe in "CloudMount.exe", "cloudmount-cli.exe") {
        if (-not (Test-Path "target\release\$exe")) { throw "target\release\$exe not found" }
    }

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
    & $iscc "/DAppVersion=$version" (Join-Path $PSScriptRoot "cloudmount.iss")
    if ($LASTEXITCODE -ne 0) { throw "Inno Setup failed" }

    $out = Join-Path $root "dist\CloudMount-Setup-$version.exe"
    Write-Host "`nDone: $out" -ForegroundColor Green
} finally {
    Pop-Location
}
