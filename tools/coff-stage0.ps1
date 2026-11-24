#!/usr/bin/env pwsh
<#
.SYNOPSIS
    Stage 0: measure the link step alone on native Windows.
.DESCRIPTION
    Fixes one link input and one option set, then runs it through
    link.exe and lld-link.exe so the two can be compared on identical
    work. The input is a corpus of AMD64 COFF objects built by clang for
    the Windows MSVC target, and the arguments are what clang's own
    driver would pass when linking that corpus - the CRT and SDK
    libraries included - so both linkers get a realistic, reproducible
    command line.

    What varies between runs is only the linker and the options under
    study: debug info on or off, and link.exe's incremental link, which
    lld-link does not offer. Each configuration runs $Reps times; the
    first run is reported apart from the others because it pays for the
    file system cache the later ones reuse. The incremental pass is
    measured with the previous image and .ilk left in place, which is
    its best case: a relink with unchanged input.

    Output: a table on the console and results.json under -Work, with
    the manifest (object count, function count, options, tool versions)
    next to the numbers, so a later mold-link run is compared against
    exactly the same input.
.EXAMPLE
    pwsh -File bench/coff-stage0.ps1 -Units 300 -Functions 30 -Reps 3
#>
[CmdletBinding()]
param(
    # Objects to link, one per translation unit.
    [int]$Units = 300,
    # Functions per translation unit.
    [int]$Functions = 30,
    [int]$Reps = 3,
    [string]$Work = 'target/bench/stage0',
    [switch]$SkipGenerate
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$work = Join-Path $root $Work
$srcDir = Join-Path $work 'src'
$objDir = Join-Path $work 'obj'
New-Item -ItemType Directory -Force -Path $work, $srcDir, $objDir | Out-Null

function Get-Vcvars {
    $pattern = Join-Path ${env:ProgramFiles} 'Microsoft Visual Studio\*\*\VC\Auxiliary\Build\vcvars64.bat'
    $alt = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\*\*\VC\Auxiliary\Build\vcvars64.bat'
    $found = @(Get-ChildItem $pattern, $alt -File -ErrorAction SilentlyContinue) |
        Sort-Object FullName -Descending | Select-Object -First 1
    if (-not $found) { throw 'vcvars64.bat not found: link.exe cannot be set up' }
    $found.FullName
}

# link.exe needs the MSVC and SDK environment (INCLUDE, LIB), which
# vcvars64.bat computes. Running it in cmd and reading the resulting
# environment is the portable way to get those values.
function Enter-MsvcEnvironment {
    $vcvars = Get-Vcvars
    $dump = cmd.exe /c "`"$vcvars`" > nul 2>&1 && set"
    foreach ($line in $dump) {
        if ($line -match '^([^=]+)=(.*)$') { Set-Item -Path "env:$($Matches[1])" -Value $Matches[2] }
    }
    $link = Get-Command link.exe -CommandType Application -ErrorAction SilentlyContinue
    if (-not $link) { throw 'link.exe is not on PATH after vcvars64' }
    Write-Host "MSVC linker: $($link.Source)"
}

# The corpus: $Units files of $Functions functions each. Bodies are
# deliberately identical across files, so the linkers get the COMDAT and
# folding work a real program gives them; the calls into the CRT give them
# import tables, and each unit calls one function of the previous unit so
# symbol resolution and relocation have real cross-object work to do. The
# first unit holds `main`, which the CRT startup looks for.
function New-Sources {
    $paths = @()
    for ($unit = 0; $unit -lt $Units; $unit++) {
        $path = Join-Path $srcDir ('unit_{0:D4}.c' -f $unit)
        $text = [System.Text.StringBuilder]::new()
        [void]$text.AppendLine('#include <stdlib.h>')
        [void]$text.AppendLine("void *keep_$unit;")
        for ($fn = 0; $fn -lt $Functions; $fn++) {
            [void]$text.AppendLine(
                "void f${unit}_$fn(void) { void *p = malloc(64); free(p); keep_$unit = p; }")
        }
        if ($unit -eq 0) {
            [void]$text.AppendLine('int main(void) { f0_0(); return 0; }')
        } else {
            [void]$text.AppendLine("void f$($unit - 1)_0(void);")
            [void]$text.AppendLine("void probe_$unit(void) { f$($unit - 1)_0(); }")
        }
        Set-Content -Path $path -Value $text.ToString() -Encoding ascii -NoNewline
        $paths += $path
    }
    $paths
}

function Compile-Sources($sources) {
    $produced = @()
    $done = 0
    foreach ($source in $sources) {
        $object = Join-Path $objDir ([IO.Path]::GetFileNameWithoutExtension($source) + '.obj')
        clang --target=x86_64-pc-windows-msvc -c -O1 -o $object $source
        if ($LASTEXITCODE -ne 0) { throw "compiling $source failed" }
        $produced += $object
        $done++
        if ($done % 100 -eq 0) { Write-Host "  compiled $done/$($sources.Count)" }
    }
    $produced
}

# What clang's driver would pass to link.exe for this corpus, minus the
# options this measurement controls itself.
function Get-LinkArguments($produced) {
    $probe = clang --target=x86_64-pc-windows-msvc @produced -o (Join-Path $work 'probe.exe') -### 2>&1
    # clang's default linker for the MSVC target is lld-link; either name
    # gives the same argument list, and link.exe takes the same switches
    # with a `-` in place of a `/`.
    $line = $probe | Where-Object { $_ -match '(lld-)?link(\.exe)?\\?"' } | Select-Object -First 1
    if (-not $line) { throw 'clang did not report a linker invocation' }
    $tokens = [regex]::Matches($line, '"([^"]*)"') | ForEach-Object {
        $_.Groups[1].Value.Replace('\\', '\')
    }
    # The driver may hand link.exe a response file of its own when the
    # command line would be too long; unfold it so the input is the same
    # list of arguments either way.
    $tokens = $tokens | ForEach-Object {
        if ($_.StartsWith('@') -and (Test-Path $_.Substring(1))) {
            Get-Content $_.Substring(1) | ForEach-Object { $_.Trim().Trim('"') } | Where-Object { $_ }
        } else { $_ }
    }
    $controlled = @('/DEBUG', '-DEBUG', '/DEBUG:NONE', '-DEBUG:NONE', '/INCREMENTAL', '-INCREMENTAL',
        '/INCREMENTAL:NO', '-INCREMENTAL:NO', '/OUT', '-OUT', '/NOLOGO', '-NOLOGO')
    , @($tokens | Select-Object -Skip 1 | Where-Object {
        $token = $_
        -not ($controlled | Where-Object {
            $token -eq $_ -or $token.StartsWith("$($_.Substring(0, $_.Length))`:", 'OrdinalIgnoreCase')
        })
    })
}

function Write-ResponseFile($path, $arguments) {
    $quoted = $arguments | ForEach-Object { if ($_ -match '\s') { "`"$_`"" } else { $_ } }
    Set-Content -Path $path -Value $quoted -Encoding ascii
    $path
}

function Measure-Link {
    param([string]$Label, [string]$Linker, [string]$Rsp, [int]$Times, [string]$Out, [string]$Pdb,
          [switch]$KeepImage)

    $runs = @()
    $imageBytes = 0
    $pdbBytes = 0
    for ($n = 0; $n -lt $Times; $n++) {
        if (-not $KeepImage) { Remove-Item $Out, $Pdb -Force -ErrorAction SilentlyContinue }
        $watch = [System.Diagnostics.Stopwatch]::StartNew()
        & $Linker "@$Rsp" 2>$null | Out-Null
        $code = $LASTEXITCODE
        $watch.Stop()
        if ($code -ne 0 -or -not (Test-Path $Out)) { throw "$Label failed with exit code $code" }
        $runs += [math]::Round($watch.Elapsed.TotalSeconds * 1000, 1)
        $imageBytes = (Get-Item $Out).Length
        $pdbBytes = if (Test-Path $Pdb) { (Get-Item $Pdb).Length } else { 0 }
    }
    $sorted = $runs | Sort-Object
    [pscustomobject]@{
        configuration = $Label
        first_ms = $runs[0]
        best_ms = $sorted[0]
        median_ms = $sorted[[int]($sorted.Count / 2)]
        image_bytes = $imageBytes
        pdb_bytes = $pdbBytes
    }
}

"stage 0: corpus of $Units objects x $Functions functions"
if (-not $SkipGenerate) {
    'generating and compiling the corpus...'
    Remove-Item $srcDir, $objDir -Recurse -Force -ErrorAction SilentlyContinue
    New-Item -ItemType Directory -Force -Path $srcDir, $objDir | Out-Null
    $objects = Compile-Sources (New-Sources)
} else {
    $objects = @(Get-ChildItem $objDir -Filter '*.obj' | Sort-Object Name).FullName
    "reusing $($objects.Count) objects"
}
if ($objects.Count -ne $Units) { throw "expected $Units objects, found $($objects.Count)" }

Enter-MsvcEnvironment

$base = Get-LinkArguments $objects
"arguments handed to the linker: $($base.Count)"

$exe = Join-Path $work 'bench.exe'
$pdb = Join-Path $work 'bench.pdb'
$configurations = @(
    @{ Label = 'link.exe /INCREMENTAL:NO /DEBUG:NONE'; Linker = 'link.exe'
       Add = @('/INCREMENTAL:NO', '/DEBUG:NONE') },
    @{ Label = 'link.exe /INCREMENTAL:NO /DEBUG'; Linker = 'link.exe'
       Add = @('/INCREMENTAL:NO', '/DEBUG') },
    @{ Label = 'lld-link /INCREMENTAL:NO /DEBUG:NONE'; Linker = 'lld-link.exe'
       Add = @('/INCREMENTAL:NO', '/DEBUG:NONE') },
    @{ Label = 'lld-link /INCREMENTAL:NO /DEBUG'; Linker = 'lld-link.exe'
       Add = @('/INCREMENTAL:NO', '/DEBUG') },
    # link.exe's incremental link: the first pass builds the .ilk the
    # later ones reuse.
    @{ Label = 'link.exe /INCREMENTAL /DEBUG (pass 1)'; Linker = 'link.exe'
       Add = @('/INCREMENTAL', '/DEBUG'); Times = 1 },
    @{ Label = 'link.exe /INCREMENTAL /DEBUG (pass 2..)'; Linker = 'link.exe'
       Add = @('/INCREMENTAL', '/DEBUG'); Reuse = $true }
)

$results = @()
foreach ($config in $configurations) {
    $rsp = (Join-Path $work (($config.Label -replace '[^A-Za-z0-9]+', '_') + '.rsp'))
    Write-ResponseFile $rsp ($base + @('/NOLOGO') + $config.Add + @("/OUT:$exe")) | Out-Null
    $times = if ($config.ContainsKey('Times')) { $config.Times } else { $Reps }
    if (-not $config.ContainsKey('Reuse')) {
        Remove-Item (Join-Path $work 'bench.ilk') -Force -ErrorAction SilentlyContinue
    }
    $results += Measure-Link -Label $config.Label -Linker $config.Linker -Rsp $rsp -Times $times `
        -Out $exe -Pdb $pdb -KeepImage:([bool]$config.ContainsKey('Reuse'))
}

$results | Format-Table -AutoSize | Out-String
[pscustomobject]@{
    measured_at = (Get-Date).ToString('s')
    units = $Units
    functions_per_unit = $Functions
    repetitions = $Reps
    clang = (clang --version | Select-Object -First 1)
    lld = (lld-link --version | Select-Object -First 1)
    results = $results
} | ConvertTo-Json -Depth 4 | Set-Content -Path (Join-Path $work 'results.json') -Encoding utf8
"wrote $(Join-Path $work 'results.json')"
