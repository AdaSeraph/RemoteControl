<#
.SYNOPSIS
  Apply RemotoControl overlay source files and minimal patches onto a clean rustdesk checkout.
#>
param(
  [string]$RootDir = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
)

$ErrorActionPreference = "Stop"
$rustdeskDir = Join-Path $RootDir "rustdesk"
$hbbDir = Join-Path $rustdeskDir "libs\hbb_common"
$overlayRustdesk = Join-Path $RootDir "overlay\rustdesk"
$overlayHbb = Join-Path $RootDir "overlay\hbb_common"

if (-not (Test-Path $rustdeskDir)) {
  throw "rustdesk directory not found at $rustdeskDir"
}

function Copy-OverlayTree([string]$Src, [string]$Dst) {
  if (-not (Test-Path $Src)) { return }
  Get-ChildItem -Path $Src -Recurse -File | ForEach-Object {
    $rel = $_.FullName.Substring($Src.Length).TrimStart('\', '/')
    $target = Join-Path $Dst $rel
    $targetDir = Split-Path -Parent $target
    if (-not (Test-Path $targetDir)) {
      New-Item -ItemType Directory -Force -Path $targetDir | Out-Null
    }
    Copy-Item -Path $_.FullName -Destination $target -Force
  }
}

Write-Host "==> Applying overlay/rustdesk -> rustdesk"
Copy-OverlayTree $overlayRustdesk $rustdeskDir

Write-Host "==> Applying overlay/hbb_common -> rustdesk/libs/hbb_common"
Copy-OverlayTree $overlayHbb $hbbDir

$rdPatch = Join-Path $RootDir "patches\rustdesk.patch"
if ((Test-Path $rdPatch) -and ((Get-Item $rdPatch).Length -gt 0)) {
  Write-Host "==> Applying patches/rustdesk.patch"
  git -C $rustdeskDir apply --ignore-whitespace $rdPatch
  if ($LASTEXITCODE -ne 0) { throw "Failed to apply patches/rustdesk.patch" }
}

$hbbPatch = Join-Path $RootDir "patches\hbb_common.patch"
if ((Test-Path $hbbPatch) -and ((Get-Item $hbbPatch).Length -gt 0)) {
  Write-Host "==> Applying patches/hbb_common.patch"
  git -C $hbbDir apply --ignore-whitespace $hbbPatch
  if ($LASTEXITCODE -ne 0) { throw "Failed to apply patches/hbb_common.patch" }
}

Write-Host "==> Overlay + minimal patches applied successfully."
