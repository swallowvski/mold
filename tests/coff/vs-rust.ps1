param(
    [Parameter(Mandatory = $true)][string]$Image,
    [Parameter(Mandatory = $true)][string]$Source,
    [string]$ExpectedPdb,
    # Each case is "line to ask for | expected function | expression | expected value".
    # One Visual Studio session, one run: every breakpoint is set up front and the
    # debugger walks through the hits, so the window appears only once.
    [string[]]$Case = @('3|compute|base|6', '4|compute|twice|12', '9|main|x|18', '10|main|y|19')
)
$ErrorActionPreference = 'Stop'
$Image = (Resolve-Path -LiteralPath $Image).Path
$Source = (Resolve-Path -LiteralPath $Source).Path

function Invoke-Dte([scriptblock]$Call) {
    $limit = [DateTime]::UtcNow.AddSeconds(60)
    do {
        try { return (& $Call) } catch {
            if ($_.Exception.GetBaseException().HResult -notin -2147418111, -2147417846 -or [DateTime]::UtcNow -ge $limit) { throw }
            Start-Sleep -Milliseconds 250
        }
    } while ($true)
}

$plan = foreach ($spec in $Case) {
    $line, $fn, $expr, $want = $spec.Split('|')
    [pscustomobject]@{ Line = [int]$line; Fn = $fn; Expr = $expr; Want = $want; Used = $false }
}

$dte = New-Object -ComObject VisualStudio.DTE.18.0
$failures = @()
try {
    Invoke-Dte { $dte.SuppressUI = $true }
    Start-Sleep -Seconds 2
    Invoke-Dte { $dte.Solution.AddFromFile($Image, $false) | Out-Null }
    ("project opened: " + $Image)
    $dbg = Invoke-Dte { $dte.Debugger }
    foreach ($entry in $plan) {
        $target = $entry.Line
        Invoke-Dte { $dbg.Breakpoints.Add('', $Source, $target) | Out-Null }
    }
    ("breakpoints: " + (($plan | ForEach-Object { $_.Line }) -join ','))
    Invoke-Dte { $dbg.Go($false) }
    $seen = @{}
    for ($guard = 0; $guard -lt 16; $guard++) {
        if (-not ($plan | Where-Object { -not $_.Used })) { break }
        $limit = [DateTime]::UtcNow.AddSeconds(90)
        do {
            Start-Sleep -Milliseconds 250
            $mode = Invoke-Dte { [int]$dbg.CurrentMode }
        } while ($mode -eq 0 -and [DateTime]::UtcNow -lt $limit)
        if ($mode -ne 2) { break }
        $frame = Invoke-Dte { $dbg.CurrentStackFrame.FunctionName }
        $pos = Invoke-Dte { $dte.ActiveDocument.Selection.ActivePoint.Line }
        $file = Invoke-Dte { $dte.ActiveDocument.FullName }
        $key = $frame + '@' + $pos
        if ($seen.ContainsKey($key)) {
            # The same place again: the debugger has nothing new to tell us.
            ("  repeat hit: " + $key)
            break
        }
        $seen[$key] = $true
        $entry = $plan | Where-Object { -not $_.Used -and $frame -match $_.Fn -and [Math]::Abs($pos - $_.Line) -le 2 } |
            Sort-Object { [Math]::Abs($pos - $_.Line) } | Select-Object -First 1
        if (-not $entry) {
            ("  hit with no planned case: " + $frame + " @ " + $pos)
        } else {
            $expr = $entry.Expr
            $got = Invoke-Dte { $dbg.GetExpression($expr, $true, 5000) }
            $type = Invoke-Dte { $got.Type }
            $value = Invoke-Dte { $got.Value }
            ("  " + $expr + " @ " + (Split-Path $file -Leaf) + ":" + $pos + " in " + $frame + " = " + $value + " (" + $type + ")")
            if ($file -ne $Source) { $failures += ($expr + ': file ' + $file) }
            if ($entry.Want -and $entry.Want -ne '*' -and $value -ne $entry.Want) {
                $failures += ($expr + ': value ' + $value + ' (want ' + $entry.Want + ')')
            }
            $entry.Used = $true
        }
        Invoke-Dte { $dbg.Go($false) }
    }
    foreach ($entry in ($plan | Where-Object { -not $_.Used })) {
        $failures += ($entry.Expr + ': no stop near line ' + $entry.Line + ' in ' + $entry.Fn)
    }
    if ($ExpectedPdb) {
        $pdbPath = (Resolve-Path -LiteralPath $ExpectedPdb).Path
        try {
            $exclusive = [IO.File]::Open($pdbPath, 'Open', 'Read', 'None')
            $exclusive.Dispose()
            ("PDB free (not held by the debugger): " + $pdbPath)
        } catch [IO.IOException] {
            if (($_.Exception.HResult -band 0xffff) -ne 32) { throw }
            ("PDB held by the debugger: " + $pdbPath)
        }
    }
    if ($failures.Count) { throw ('Unexpected debugger results: ' + ($failures -join '; ')) }
    'all cases as expected'
} finally {
    try {
        if ($dbg -and ((Invoke-Dte { [int]$dbg.CurrentMode }) -ne 1)) { Invoke-Dte { $dbg.Stop($true) } }
    } catch { 'stopping the debugger failed' }
    try { Invoke-Dte { $dte.Quit() } } catch { 'quitting Visual Studio failed' }
}

