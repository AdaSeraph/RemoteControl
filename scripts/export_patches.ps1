<#
.SYNOPSIS
  Sync RemotoControl overlay files back to overlay/, verify zero unregistered untracked files,
  and export minimal patches for upstream modified files only.
#>
param(
  [string]$RootDir = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
)

$ErrorActionPreference = "Stop"
$rustdeskDir = Join-Path $RootDir "rustdesk"
$hbbDir = Join-Path $rustdeskDir "libs\hbb_common"
$overlayRustdesk = Join-Path $RootDir "overlay\rustdesk"
$overlayHbb = Join-Path $RootDir "overlay\hbb_common"

$knownRustdeskOverlayRelPaths = @(
  "flutter/lib/desktop/pages/remoto_uu_shell.dart",
  "flutter/lib/models/cursor_lock_model.dart",
  "flutter/lib/utils/remoto_updater.dart",
  "flutter/lib/utils/remoto_i18n.dart",
  "flutter/test/cursor_lock_reengage_pointer_regression_test.dart",
  "flutter/test/cursor_lock_state_machine_test.dart",
  "flutter/test/relative_mouse_accumulator_test.dart",
  "flutter/test/remote_rect_mapping_test.dart",
  "flutter/windows/runner/remoto_input_host.h",
  "flutter/windows/runner/remoto_input_host.cpp",
  "flutter/windows/runner/resources/app_icon.ico",
  "flutter/windows/runner/updater_main.cpp",
  "res/tray-icon.ico",
  "src/remoto_input.rs",
  "src/remoto_lifecycle.rs",
  "src/remoto_updater_service.rs",
  "src/remoto_privacy.rs",
  "src/remoto_superscreen.rs"
)

$knownHbbOverlayRelPaths = @(
  "src/vpn_bypass.rs"
)

function Get-MergedOverlayRelPaths([string]$OverlayDir, [string[]]$KnownPaths) {
  $set = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)
  foreach ($p in $KnownPaths) {
    [void]$set.Add(($p -replace '\\', '/').TrimStart('/'))
  }
  if (Test-Path $OverlayDir) {
    Get-ChildItem -Path $OverlayDir -Recurse -File | ForEach-Object {
      $rel = ($_.FullName.Substring($OverlayDir.Length) -replace '\\', '/').TrimStart('/')
      [void]$set.Add($rel)
    }
  }
  $arr = [string[]]::new($set.Count)
  $set.CopyTo($arr)
  [System.Array]::Sort($arr, [System.StringComparer]::Ordinal)
  return ,$arr
}

function Sync-ToOverlay([string]$RepoDir, [string]$OverlayDir, [string[]]$RelPaths) {
  foreach ($rel in $RelPaths) {
    $src = Join-Path $RepoDir ($rel -replace '/', '\')
    $dst = Join-Path $OverlayDir ($rel -replace '/', '\')
    if (Test-Path $src) {
      $dstDir = Split-Path -Parent $dst
      if (-not (Test-Path $dstDir)) {
        New-Item -ItemType Directory -Force -Path $dstDir | Out-Null
      }
      Copy-Item -Path $src -Destination $dst -Force
    } elseif (-not (Test-Path $dst)) {
      throw "Overlay file missing in both repo and overlay/: $rel"
    }
  }
}

function Assert-OverlayParity([string]$RepoDir, [string]$OverlayDir, [string]$Label) {
  if (-not (Test-Path $OverlayDir)) { return }
  Get-ChildItem -Path $OverlayDir -Recurse -File | ForEach-Object {
    $rel = ($_.FullName.Substring($OverlayDir.Length) -replace '\\', '/').TrimStart('/')
    $repoFile = Join-Path $RepoDir ($rel -replace '/', '\')
    if (-not (Test-Path $repoFile)) {
      throw "[$Label] Overlay file missing from working tree: $rel"
    }
    $hOverlay = (Get-FileHash -Path $_.FullName -Algorithm SHA256).Hash
    $hRepo = (Get-FileHash -Path $repoFile -Algorithm SHA256).Hash
    if ($hOverlay -ne $hRepo) {
      throw "[$Label] Hash mismatch after sync for $rel ($hOverlay != $hRepo)"
    }
  }
}

function Assert-NoUnregisteredNewFiles([string]$RepoDir, [string[]]$OverlayRelPaths, [string]$Label) {
  $overlaySet = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)
  foreach ($p in $OverlayRelPaths) {
    [void]$overlaySet.Add(($p -replace '\\', '/').TrimStart('/'))
  }
  $statusLines = & git -C $RepoDir status --porcelain -u
  if ($LASTEXITCODE -ne 0) { throw "git status failed in $RepoDir" }

  $unregistered = @()
  foreach ($line in $statusLines) {
    if ([string]::IsNullOrWhiteSpace($line) -or $line.Length -lt 4) { continue }
    $xy = $line.Substring(0, 2)
    $rel = ($line.Substring(3).Trim().Trim('"') -replace '\\', '/')
    if ($xy -eq '??' -or $xy.Contains('A')) {
      if (-not $overlaySet.Contains($rel)) {
        $unregistered += "$xy $rel"
      }
    }
  }
  if ($unregistered.Count -gt 0) {
    throw "[$Label] Found untracked/new files not registered in overlay/:`n  - " + ($unregistered -join "`n  - ")
  }
}

$rustdeskOverlayRelPaths = Get-MergedOverlayRelPaths $overlayRustdesk $knownRustdeskOverlayRelPaths
$hbbOverlayRelPaths = Get-MergedOverlayRelPaths $overlayHbb $knownHbbOverlayRelPaths

Write-Host "==> Syncing overlay files from rustdesk/ and hbb_common/"
Sync-ToOverlay $rustdeskDir $overlayRustdesk $rustdeskOverlayRelPaths
Sync-ToOverlay $hbbDir $overlayHbb $hbbOverlayRelPaths

Assert-OverlayParity $rustdeskDir $overlayRustdesk "rustdesk"
Assert-OverlayParity $hbbDir $overlayHbb "hbb_common"
Assert-NoUnregisteredNewFiles $rustdeskDir $rustdeskOverlayRelPaths "rustdesk"
Assert-NoUnregisteredNewFiles $hbbDir $hbbOverlayRelPaths "hbb_common"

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
