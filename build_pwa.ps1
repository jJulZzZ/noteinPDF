$ErrorActionPreference = "Stop"

$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
Set-Location $ScriptDir

$env:PATH = "$env:USERPROFILE\.cargo\bin;" + $env:PATH

if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    throw "cargo introuvable dans PATH ni dans $env:USERPROFILE\.cargo\bin"
}
if (-not (Get-Command wasm-bindgen -ErrorAction SilentlyContinue)) {
    throw "wasm-bindgen CLI introuvable. Installez-le avec : cargo install --locked wasm-bindgen-cli --version 0.2.100"
}

Write-Host "[1/3] Verification du target wasm32-unknown-unknown..." -ForegroundColor Cyan
$targets = rustup target list --installed
if (-not ($targets -contains "wasm32-unknown-unknown")) {
    rustup target add wasm32-unknown-unknown
}

Write-Host "[2/3] Compilation Rust -> WebAssembly (release)..." -ForegroundColor Cyan
$env:RUSTFLAGS = "--cfg getrandom_backend=`"wasm_js`" --remap-path-prefix=$env:USERPROFILE=/home --remap-path-prefix=$ScriptDir=/src"
cargo build --manifest-path wasm/Cargo.toml --target wasm32-unknown-unknown --release
if ($LASTEXITCODE -ne 0) {
    throw "Echec de cargo build wasm32-unknown-unknown"
}

Write-Host "[3/3] Generation des bindings JS dans docs/pkg/..." -ForegroundColor Cyan
New-Item -ItemType Directory -Force -Path "docs\pkg" | Out-Null
wasm-bindgen `
    --target web `
    --out-dir "docs\pkg" `
    --out-name "notein_wasm" `
    "wasm\target\wasm32-unknown-unknown\release\notein_wasm.wasm"
if ($LASTEXITCODE -ne 0) {
    throw "Echec de wasm-bindgen"
}

Write-Host ""
Write-Host "Build PWA Wasm termine :" -ForegroundColor Green
Get-ChildItem "docs\pkg" | ForEach-Object {
    $kb = [math]::Round($_.Length / 1024.0, 1)
    Write-Host ("  - docs/pkg/{0} ({1} Ko)" -f $_.Name, $kb)
}
