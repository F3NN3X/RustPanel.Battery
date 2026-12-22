# Builds the release plugin and installs it where Rust Panel loads plugins from.
# Needs an elevated PowerShell: Rust Panel only trusts admin-writable folders.
$ErrorActionPreference = 'Stop'

$principal = [Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Error 'install.ps1 needs administrator rights (it writes to C:\Program Files). Run it from an elevated PowerShell.'
}

$repo = Split-Path -Parent $PSScriptRoot
$dest = Join-Path $env:ProgramFiles 'RustPanel\plugins\RustPanel.Battery'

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
Write-Host "Installed to $dest. Restart Rust Panel (or re-enable the plugin) and trust the new version in Settings > Plugins."
