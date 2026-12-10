# Helpers shared by the scripts in this folder and by scripts/ci/release-version.ps1. Dot-source it, do not run it:
#   . (Join-Path $PSScriptRoot 'lib.ps1')
# Get-PeMachine reports a bad file through the caller's Fail function.

# Machine of a PE file (e_lfanew at 0x3C, "PE\0\0", then the 16-bit Machine): arm64, x64, x86, arm64ec or unknown(0x....).
function Get-PeMachine([string]$Path) {
    $fs = [IO.File]::OpenRead($Path)
    try {
        $br = New-Object IO.BinaryReader($fs)
        if ($fs.Length -lt 0x40 -or $br.ReadUInt16() -ne 0x5A4D) { Fail "$Path is not a PE file (no MZ header)" }
        $fs.Position = 0x3C
        $pe = $br.ReadUInt32()
        if ($pe + 6 -gt $fs.Length) { Fail "$Path has a bad PE header offset" }
        $fs.Position = $pe
        if ($br.ReadUInt32() -ne 0x00004550) { Fail "$Path has no PE signature" }
        $m = $br.ReadUInt16()
    } finally { $fs.Dispose() }
    switch ($m) {
        0xAA64 { 'arm64' } 0x8664 { 'x64' } 0x014C { 'x86' } 0xA641 { 'arm64ec' }
        default { 'unknown(0x{0:X4})' -f $m }
    }
}

# Run vcvarsall.bat of the Visual Studio at $VsRoot for $VcArg (for example arm64 or x64) and copy the
# environment it sets into this process.
function Enter-VsEnvironment([string]$VsRoot, [string]$VcArg) {
    $bat = Join-Path $VsRoot 'VC\Auxiliary\Build\vcvarsall.bat'
    if (-not (Test-Path -LiteralPath $bat)) { throw "vcvarsall.bat not found: $bat" }
    # A temporary .cmd file avoids cmd.exe quoting rules for install paths with spaces and parentheses
    # (an inline `cmd /c "<quoted path>" ...` also worked on the test machine, with such a path).
    $cmdFile = Join-Path ([IO.Path]::GetTempPath()) ('nekoterm-vcvars-' + [guid]::NewGuid().ToString('N') + '.cmd')
    try {
        [IO.File]::WriteAllText($cmdFile, "@echo off`r`ncall `"$bat`" $VcArg >nul`r`nif errorlevel 1 exit /b 1`r`nset`r`n")
        $lines = & cmd.exe /d /c $cmdFile 2>&1
        $code = $LASTEXITCODE
    } finally { Remove-Item -LiteralPath $cmdFile -Force -ErrorAction SilentlyContinue }
    if ($code -ne 0) { throw "vcvarsall.bat $VcArg failed (exit $code)" }
    foreach ($l in $lines) {
        if ($l -match '^([^=]+)=(.*)$') { Set-Item -LiteralPath "Env:$($Matches[1])" -Value $Matches[2] }
    }
}

# The window of a started program ($run has Proc and a running Watch): $null if it exits or $TimeoutMs pass first.
# The calling script defines the PsWin type (Add-Type) with FindMain.
function Wait-Window($run, [int]$TimeoutMs = 20000) {
    while ($run.Watch.ElapsedMilliseconds -lt $TimeoutMs) {
        if ($run.Proc.HasExited) { return $null }
        $h = [PsWin]::FindMain([uint32]$run.Proc.Id)
        if ($h -ne [IntPtr]::Zero) { return @{ Hwnd = $h; Ms = $run.Watch.Elapsed.TotalMilliseconds } }
        Start-Sleep -Milliseconds 5
    }
    $null
}

# Value (as written, after the = and before a comment) of $Key in the [$Table] table of a TOML file, or $null.
function Get-TomlTableValue([string]$File, [string]$Table, [string]$Key) {
    $in = $false
    foreach ($line in (Get-Content -LiteralPath $File)) {
        $t = $line.Trim()
        if ($t -match '^\[\[?\s*([^\]]+?)\s*\]\]?\s*(#.*)?$') { $in = ($Matches[1] -eq $Table); continue }
        if ($in -and $t -match ('^' + [regex]::Escape($Key) + '\s*=\s*(.+?)\s*(#.*)?$')) { return $Matches[1] }
    }
    return $null
}
