#!/usr/bin/env pwsh
<#
.SYNOPSIS
    Installs mold-link.exe after `cargo build --release` on Windows.
.DESCRIPTION
    Windows counterpart to install-mold.sh. Installs mold-link.exe into
    <Prefix>\bin and LICENSE into <Prefix>\share\doc\mold\LICENSE.

    By default, <Prefix> is $env:CARGO_HOME (or $env:USERPROFILE\.cargo),
    so mold-link.exe lands in a bin directory that is already on PATH
    without modifying the registry or restarting your shell.

    Pass -CreateLldLinkAlias to also install an lld-link.exe hard link
    (falling back to a copy on filesystems without hard-link support) in
    <Prefix>\bin for drop-in lld-link replacement.

    Pass -AddToPath when using a custom -Prefix whose bin directory is not
    yet on the current user's PATH.
.EXAMPLE
    pwsh -File install-mold.ps1
.EXAMPLE
    pwsh -File install-mold.ps1 -Prefix C:\tools\mold -AddToPath
#>
[CmdletBinding()]
param(
    [string]$Prefix = $(
        if ($env:CARGO_HOME) { $env:CARGO_HOME }
        elseif ($env:USERPROFILE) { Join-Path $env:USERPROFILE '.cargo' }
        elseif ($env:LOCALAPPDATA) { Join-Path $env:LOCALAPPDATA 'Programs\mold' }
        else { 'C:\Program Files\mold' }
    ),
    [string]$Profile = 'release',
    [switch]$CreateLldLinkAlias,
    [switch]$AddToPath
)

$ErrorActionPreference = 'Stop'

$srcDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$targetRoot = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $srcDir 'target' }
$artifactDir = Join-Path $targetRoot $Profile
$exeSrc = Join-Path $artifactDir 'mold-link.exe'
$licenseSrc = Join-Path $srcDir 'LICENSE'

if (-not (Test-Path -LiteralPath $exeSrc -PathType Leaf)) {
    [Console]::Error.WriteLine("install-mold.ps1: $exeSrc is missing")
    [Console]::Error.WriteLine("Run 'cargo build --release' first.")
    exit 1
}

$binDir = Join-Path $Prefix 'bin'
$docDir = Join-Path $Prefix 'share\doc\mold'
New-Item -ItemType Directory -Path $binDir, $docDir -Force | Out-Null

$exeDst = Join-Path $binDir 'mold-link.exe'
Copy-Item -LiteralPath $exeSrc -Destination $exeDst -Force

if (Test-Path -LiteralPath $licenseSrc -PathType Leaf) {
    Copy-Item -LiteralPath $licenseSrc -Destination (Join-Path $docDir 'LICENSE') -Force
}

if ($CreateLldLinkAlias) {
    $aliasDst = Join-Path $binDir 'lld-link.exe'
    if (Test-Path -LiteralPath $aliasDst) {
        Remove-Item -LiteralPath $aliasDst -Force
    }
    try {
        New-Item -ItemType HardLink -Path $aliasDst -Target $exeDst | Out-Null
    } catch {
        Copy-Item -LiteralPath $exeDst -Destination $aliasDst -Force
    }
}

$normalizedBin = $binDir.TrimEnd('\')
$inProcessPath = ($env:PATH -split ';' | Where-Object { $_ -ne '' }) |
    Where-Object { $_.TrimEnd('\').Equals($normalizedBin, [System.StringComparison]::OrdinalIgnoreCase) }

if ($AddToPath) {
    $currentPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    $entries = @()
    if ($currentPath) {
        $entries = $currentPath -split ';' | Where-Object { $_ -ne '' }
    }
    $alreadyPresent = $entries | Where-Object { $_.TrimEnd('\').Equals($normalizedBin, [System.StringComparison]::OrdinalIgnoreCase) }
    if (-not $alreadyPresent) {
        $newPath = if ($currentPath) { "$currentPath;$binDir" } else { $binDir }
        [Environment]::SetEnvironmentVariable('Path', $newPath, 'User')
        Write-Host "Added to user PATH: $binDir (restart your shell to pick it up)"
    }
}

Write-Host "Installed mold-link to $exeDst"
if ($CreateLldLinkAlias) {
    Write-Host "Installed alias: $(Join-Path $binDir 'lld-link.exe')"
}
if (-not $inProcessPath -and -not $AddToPath) {
    Write-Host "Note: $binDir is not on PATH (re-run with -AddToPath or invoke by full path)."
}
