# Run at the repository root. Each invocation builds a fresh four-way fixture.
$ErrorActionPreference = 'Stop'
cargo build --locked -p mold-link
if ($LASTEXITCODE) { throw 'mold-link build failed' }
$mold = (Resolve-Path target/debug/mold-link.exe).Path
$source = (Resolve-Path tests/coff/fixtures/codeview/one.c).Path
$work = New-Item -ItemType Directory (Join-Path (Resolve-Path target) ('cross-' + [guid]::NewGuid()))
Push-Location $work.FullName
try {
    clang --target=x86_64-pc-windows-msvc -O0 -g -gcodeview -c $source -o one.obj
    if ($LASTEXITCODE) { throw 'fixture compilation failed' }
    $records = @{}
    foreach ($name in 'lld','own') {
        $linker = if ($name -eq 'lld') { 'lld-link' } else { $mold }
        $pdb = Join-Path $work.FullName "$name.pdb"
        & $linker /machine:x64 /debug /nodefaultlib /entry:answer /subsystem:console "/pdb:$pdb" "/out:$name.exe" one.obj
        if ($LASTEXITCODE) { throw "$linker failed" }
        $dump = llvm-readobj --coff-debug-directory "$name.exe"
        if ($LASTEXITCODE) { throw "cannot inspect $name.exe" }
        $pointer = @($dump | Select-String '^\s*PointerToRawData: (0x[0-9A-Fa-f]+)')
        if ($pointer.Count -ne 1) { throw 'expected one debug directory entry' }
        $at = [Convert]::ToInt32($pointer[0].Matches[0].Groups[1].Value,16)
        $bytes = [IO.File]::ReadAllBytes((Join-Path $work.FullName "$name.exe"))
        $length = 25 + [Text.Encoding]::UTF8.GetByteCount($pdb)
        if ([Text.Encoding]::ASCII.GetString($bytes,$at,4) -ne 'RSDS' -or
            [Text.Encoding]::UTF8.GetString($bytes,$at+24,$length-25) -cne $pdb -or
            $bytes[$at+$length-1] -ne 0) { throw 'unexpected CodeView record' }
        $records[$name] = @{ Image=$bytes; At=$at; Length=$length }
    }
    foreach ($name in 'lld','own') {
        $other = if ($name -eq 'lld') { 'own' } else { 'lld' }
        $dst = $records[$name]
        $src = $records[$other]
        if ($src.Length -ne $dst.Length) { throw 'expected equal-size CodeView records' }
        $image = $dst.Image.Clone()
        [Array]::Copy($src.Image,$src.At,$image,$dst.At,$src.Length)
        [IO.File]::WriteAllBytes((Join-Path $work.FullName "$name-$other.exe"),$image)
    }
} finally {
    Pop-Location
}
$work.FullName
