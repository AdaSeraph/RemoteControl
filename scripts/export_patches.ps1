<#
.SYNOPSIS
  Sync RemotoControl overlay files back to overlay/ and export minimal patches for upstream modified files only.
#>
param(
  [string]$RootDir = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
)

$ErrorActionPreference = "Stop"
$rustdeskDir = Join-Path $RootDir "rustdesk"
$hbbDir = Join-Path $rustdeskDir "libs\hbb_common"
$overlayRustdesk = Join-Path $RootDir "overlay\rustdesk"
$overlayHbb = Join-Path $RootDir "overlay\hbb_common"

$rustdeskOverlayRelPaths = @(
  "flutter/lib/desktop/pages/remoto_uu_shell.dart",
  "flutter/lib/utils/remoto_updater.dart",
  "flutter/lib/utils/remoto_i18n.dart",
  "flutter/windows/runner/resources/app_icon.ico",
  "flutter/windows/runner/updater_main.cpp",
  "res/tray-icon.ico",
  "src/remoto_lifecycle.rs",
  "src/remoto_updater_service.rs",
  "src/remoto_privacy.rs",
  "src/remoto_superscreen.rs"
)

$hbbOverlayRelPaths = @(
  "src/vpn_bypass.rs"
)

function Sync-ToOverlay([string]$RepoDir, [string]$OverlayDir, [string[]]$RelPaths) {
  foreach ($rel in $RelPaths) {
    $src = Join-Path $RepoDir ($rel -replace '/', '\')
    if (Test-Path $src) {
      $dst = Join-Path $OverlayDir ($rel -replace '/', '\')
      $dstDir = Split-Path -Parent $dst
      if (-not (Test-Path $dstDir)) {
        New-Item -ItemType Directory -Force -Path $dstDir | Out-Null
      }
      Copy-Item -Path $src -Destination $dst -Force
    }
  }
}

Write-Host "==> Syncing overlay files from rustdesk/ and hbb_common/"
Sync-ToOverlay $rustdeskDir $overlayRustdesk $rustdeskOverlayRelPaths
Sync-ToOverlay $hbbDir $overlayHbb $hbbOverlayRelPaths

# Build pathspec exclusions so overlay files (and binary icons) are NOT duplicated in patches/*.patch
$rdArgs = @("-C", $rustdeskDir, "diff", "--", ".", ":!libs/hbb_common")
foreach ($rel in $rustdeskOverlayRelPaths) {
  $rdArgs += ":!$rel"
}
$hbbArgs = @("-C", $hbbDir, "diff", "--", ".")
foreach ($rel in $hbbOverlayRelPaths) {
  $hbbArgs += ":!$rel"
}

$utf8NoBom = [System.Text.UTF8Encoding]::new($false)

Write-Host "==> Exporting minimal patches/rustdesk.patch"
$rdDiff = & git @rdArgs
if ($LASTEXITCODE -ne 0) { throw "git diff failed in rustdesk" }
$rdPatchPath = Join-Path $RootDir "patches\rustdesk.patch"
[System.IO.File]::WriteAllText($rdPatchPath, (($rdDiff -join "`n") + "`n"), $utf8NoBom)

Write-Host "==> Exporting minimal patches/hbb_common.patch"
$hbbDiff = & git @hbbArgs
if ($LASTEXITCODE -ne 0) { throw "git diff failed in hbb_common" }
$hbbPatchPath = Join-Path $RootDir "patches\hbb_common.patch"
[System.IO.File]::WriteAllText($hbbPatchPath, (($hbbDiff -join "`n") + "`n"), $utf8NoBom)

Write-Host "Exported:"
Get-Item $rdPatchPath, $hbbPatchPath | Select-Object Name, Length
