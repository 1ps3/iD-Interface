# Build script for Windows (x64 & ARM64)
$ErrorActionPreference = "Stop"
Set-Location $PSScriptRoot

Write-Host "Checking Tauri CLI..." -ForegroundColor Cyan
if (-not (Get-Command cargo-tauri -ErrorAction SilentlyContinue)) {
    Write-Host "Installing tauri-cli..." -ForegroundColor Yellow
    cargo install tauri-cli --version "^2.0"
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}

Write-Host "Generating valid monochrome app icons..." -ForegroundColor Cyan
cargo tauri icon icon-source.png
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "Building native Windows NSIS installer (.exe)..." -ForegroundColor Cyan
cargo tauri build
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "`nDone! Your packaged installer is in:" -ForegroundColor Green
Write-Host "  src-tauri\target\release\bundle\nsis\"
