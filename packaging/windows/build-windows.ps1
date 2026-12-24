<#
.SYNOPSIS
    Package Flea for Windows (flea.exe + flea-gui.exe + canonical i18n + bundled plugins).
#>
[CmdletBinding()]
param(
    [string]$OutDir = "dist\windows"
)
Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$RepoRoot  = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$CrateDir  = Join-Path $RepoRoot "crates\flea-windows"
$OutPath   = Join-Path $RepoRoot $OutDir
$TargetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $CrateDir "target" }

Push-Location $CrateDir
try {
    cargo test
    cargo build --release
} finally {
    Pop-Location
}

New-Item -ItemType Directory -Force -Path $OutPath | Out-Null
Copy-Item (Join-Path $TargetDir "release\flea.exe") $OutPath -Force
Copy-Item (Join-Path $TargetDir "release\flea-gui.exe") $OutPath -Force
Copy-Item (Join-Path $RepoRoot "LICENSE") $OutPath -Force

$pluginsDst = Join-Path $OutPath "plugins"
if (Test-Path $pluginsDst) { Remove-Item -Recurse -Force $pluginsDst }
Copy-Item -Recurse -Force (Join-Path $RepoRoot "examples\plugins") $pluginsDst

Get-ChildItem (Join-Path $OutPath "*.exe") | ForEach-Object {
    $h = (Get-FileHash $_.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
    "$h  $($_.Name)"
} | Set-Content (Join-Path $OutPath "SHA256SUMS") -Encoding ASCII

Get-ChildItem $OutPath | Format-Table Name, Length
