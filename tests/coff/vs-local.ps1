param([string]$Image, [string]$Source, [string]$ExpectedPdb, [string]$OtherPdb,
      [int]$Line = 7, [string]$ExpectFunction = 'answer',
      [string]$Expression = 'x', [string]$ExpectType = 'int', [string]$ExpectValue = '42')
$ErrorActionPreference='Stop'
$Image=(Resolve-Path -LiteralPath $Image).Path
$Source=(Resolve-Path -LiteralPath $Source).Path
function Invoke-Dte([scriptblock]$Call) {
    $limit=[DateTime]::UtcNow.AddSeconds(45)
    do {
        try {return (& $Call)} catch {
            if ($_.Exception.GetBaseException().HResult -notin -2147418111,-2147417846 -or [DateTime]::UtcNow -ge $limit) {throw}
            Start-Sleep -Milliseconds 250
        }
    } while ($true)
}
$dte=New-Object -ComObject VisualStudio.DTE.18.0
try {
    Invoke-Dte { $dte.SuppressUI=$true }
    Start-Sleep -Seconds 2
    Invoke-Dte { $dte.Solution.AddFromFile($Image,$false) | Out-Null }
    "project opened"
    $dbg=Invoke-Dte { $dte.Debugger }
    Invoke-Dte { $dbg.Breakpoints.Add('', $Source, 7) | Out-Null }
    Invoke-Dte { $dbg.Go($false) }
    $limit=[DateTime]::UtcNow.AddSeconds(60)
    do {
        Start-Sleep -Milliseconds 250
        $mode=Invoke-Dte { [int]$dbg.CurrentMode }
    } while ($mode -ne 2 -and [DateTime]::UtcNow -lt $limit)
    if ($mode -ne 2) {throw "No breakpoint stop (debugger mode $mode)"}
    $frame=Invoke-Dte { $dbg.CurrentStackFrame.FunctionName }
    $pos=Invoke-Dte { $dte.ActiveDocument.Selection.ActivePoint.Line }
    $file=Invoke-Dte { $dte.ActiveDocument.FullName }
    $expr=Invoke-Dte { $dbg.GetExpression('x', $true, 5000) }
    $type=Invoke-Dte { $expr.Type }
    $value=Invoke-Dte { $expr.Value }
    "$Image | $frame | ${file}:$pos | x = $value ($type)"
    foreach ($pair in @(@('named-in-image', $ExpectedPdb), @('other-candidate', $OtherPdb))) {
        if (-not $pair[1]) { continue }
        $pdbPath=(Resolve-Path -LiteralPath $pair[1]).Path
        try {
            $exclusive=[IO.File]::Open($pdbPath, 'Open', 'Read', 'None')
            $exclusive.Dispose()
            "PDB free at breakpoint ($($pair[0])): $pdbPath"
        } catch [IO.IOException] {
            if (($_.Exception.HResult -band 0xffff) -ne 32) {throw}
            "PDB held by the debugger ($($pair[0])): $pdbPath"
        }
    }
    $bad = @()
    if ($file -ne $Source) { $bad += "file $file" }
    if ($pos -ne $Line) { $bad += "line $pos (期待 $Line)" }
    if ($ExpectFunction -and $frame -notmatch $ExpectFunction) { $bad += "function $frame" }
    if ($ExpectType -and $ExpectType -ne '*' -and $type -ne $ExpectType) { $bad += "type $type" }
    if ($ExpectValue -and $ExpectValue -ne '*' -and $value -ne $ExpectValue) { $bad += "value $value" }
    if ($bad.Count) {throw ("Unexpected debugger result: " + ($bad -join ', '))}
} finally {
    if ($dbg -and (Invoke-Dte { [int]$dbg.CurrentMode }) -ne 1) { Invoke-Dte { $dbg.Stop($true) } }
    Invoke-Dte { $dte.Quit() }
}
