# Builds the release plugin and lays it out as a plugin root for Rust Panel's
# dev mode: target\plugin-root\RustPanel.Battery\{RustPanel.Battery.exe, plugin.toml}.
# Point Rust Panel's dev plugin root at target\plugin-root.
$ErrorActionPreference = 'Stop'

$repo = Split-Path -Parent $PSScriptRoot
$dest = Join-Path $repo 'target\plugin-root\RustPanel.Battery'

Push-Location $repo
try {
    cargo build --release
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed ($LASTEXITCODE)" }
} finally {
    Pop-Location
}

New-Item -ItemType Directory -Force -Path $dest | Out-Null
# Rust Panel expects <Name>\<Name>.exe; cargo cannot name a binary with a dot.
Copy-Item (Join-Path $repo 'target\release\rustpanel-battery.exe') (Join-Path $dest 'RustPanel.Battery.exe') -Force
Copy-Item (Join-Path $repo 'plugin.toml') (Join-Path $dest 'plugin.toml') -Force
Write-Host "Plugin root: $(Join-Path $repo 'target\plugin-root')"
