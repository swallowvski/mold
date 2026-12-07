#!/usr/bin/env pwsh
<#
.SYNOPSIS
    Creates a Windows binary distribution archive for mold-link.
.DESCRIPTION
    Windows counterpart to dist.sh. Builds mold-link.exe in release mode
    (unless -SkipBuild is given), stages the layout via install-mold.ps1,
    and writes dist\mold-link-<version>-<arch>-windows.zip along with its
    .sha256 checksum file.
.EXAMPLE
    pwsh -File dist.ps1
.EXAMPLE
    pwsh -File dist.ps1 -SkipBuild
#>
[CmdletBinding()]
param(
    [string]$Arch = 'x86_64',
    [switch]$SkipBuild,
    [switch]$CreateLldLinkAlias
)

$ErrorActionPreference = 'Stop'

$srcDir = Split-Path -Parent $MyInvocation.MyCommand.Path
Push-Location $srcDir
try {
    $cargoToml = Get-Content -LiteralPath (Join-Path $srcDir 'Cargo.toml')
    $versionMatch = $cargoToml | Select-String -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1
    if (-not $versionMatch) {
        throw "dist.ps1: could not find workspace version in Cargo.toml"
    }
    $version = $versionMatch.Matches[0].Groups[1].Value

    if (-not $SkipBuild) {
        & cargo build --locked --release
        if ($LASTEXITCODE -ne 0) {
            exit $LASTEXITCODE
        }
    }

    $distName = "mold-link-$version-$Arch-windows"
    $distDir = Join-Path $srcDir 'dist'
    New-Item -ItemType Directory -Path $distDir -Force | Out-Null

    $stageRoot = Join-Path ([System.IO.Path]::GetTempPath()) ("mold-dist-" + [System.Guid]::NewGuid().ToString('N'))
    $stageDir = Join-Path $stageRoot $distName

    try {
        $installArgs = @{
            Prefix = $stageDir
            Profile = 'release'
        }
        if ($CreateLldLinkAlias) {
            $installArgs['CreateLldLinkAlias'] = $true
        }
        $global:LASTEXITCODE = 0
        & (Join-Path $srcDir 'install-mold.ps1') @installArgs
        if ($LASTEXITCODE -and $LASTEXITCODE -ne 0) {
            exit $LASTEXITCODE
        }

        $zipPath = Join-Path $distDir "$distName.zip"
        if (Test-Path -LiteralPath $zipPath) {
            Remove-Item -LiteralPath $zipPath -Force
        }
        Compress-Archive -Path $stageDir -DestinationPath $zipPath -CompressionLevel Optimal

        $hash = (Get-FileHash -LiteralPath $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
        $shaLine = "$hash  $distName.zip"
        $shaPath = "$zipPath.sha256"
        [System.IO.File]::WriteAllText($shaPath, "$shaLine`n", [System.Text.UTF8Encoding]::new($false))

        Write-Host ""
        Write-Host "Created $zipPath"
        Write-Host $shaLine
    } finally {
        if (Test-Path -LiteralPath $stageRoot) {
            Remove-Item -LiteralPath $stageRoot -Recurse -Force
        }
    }
} finally {
    Pop-Location
}
