<#
.SYNOPSIS
  Refuses an exe that must not be packaged: one built with the update test hooks, or one whose version is not the expected one.

.DESCRIPTION
  Runs `<exe> --version`. It must print exactly `nekoterm <version>`; a build with the cargo feature `update-test-hooks`
  prints `nekoterm <version> (update test hooks ON ...)` and is refused. Every script that puts the exe into something
  shipped (package.ps1 for the zip and the setup payload, build-portable.ps1, release.ps1) runs this first.
  Exit code 0 when fine; any problem throws (exit 1 when run as a script). An exe built for an architecture this host
  cannot run (an arm64 exe on an x64 host) cannot be asked; that is a warning, not a pass-through of a bad exe,
  and CI builds each architecture natively.

.PARAMETER Exe      The nekoterm.exe to check.
.PARAMETER Version  The version it must report. Default: [package] version of crates/nekoterm/Cargo.toml (or the workspace one).
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Exe,
    [string]$Version = ''
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2.0

function Get-ExpectedVersion {
    $repo = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
    $crate = Get-Content -LiteralPath (Join-Path $repo 'crates\nekoterm\Cargo.toml') -Raw
    $pkg = [regex]::Match($crate, '(?ms)^\[package\]\s*$(.*?)(?=^\[|\z)').Groups[1].Value
    $m = [regex]::Match($pkg, '(?m)^\s*version\s*=\s*"([^"]+)"')
    if ($m.Success) { return $m.Groups[1].Value }
    $root = Get-Content -LiteralPath (Join-Path $repo 'Cargo.toml') -Raw
    $ws = [regex]::Match($root, '(?ms)^\[workspace\.package\]\s*$(.*?)(?=^\[|\z)').Groups[1].Value
    $m = [regex]::Match($ws, '(?m)^\s*version\s*=\s*"([^"]+)"')
    if ($m.Success) { return $m.Groups[1].Value }
    throw 'check-exe-version.ps1: no version found in crates/nekoterm/Cargo.toml or Cargo.toml'
}

function Get-PeMachineName([string]$Path) {
    $fs = [System.IO.File]::OpenRead($Path)
    try {
        $br = New-Object System.IO.BinaryReader($fs)
        if ($fs.Length -lt 0x40 -or $br.ReadUInt16() -ne 0x5A4D) { throw "check-exe-version.ps1: $Path is not a PE file" }
        $fs.Position = 0x3C
        $pe = $br.ReadUInt32()
        $fs.Position = $pe + 4
        $m = $br.ReadUInt16()
    } finally { $fs.Dispose() }
    switch ($m) { 0xAA64 { 'arm64' } 0x8664 { 'x64' } default { 'other' } }
}

$Exe = [System.IO.Path]::GetFullPath($ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Exe))
if (-not (Test-Path -LiteralPath $Exe -PathType Leaf)) { throw "check-exe-version.ps1: exe not found: $Exe" }
if (-not $Version) { $Version = Get-ExpectedVersion }

$hostArch = switch ([System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()) { 'Arm64' { 'arm64' } 'X64' { 'x64' } default { 'other' } }
$exeArch = Get-PeMachineName $Exe
if ($exeArch -eq 'arm64' -and $hostArch -ne 'arm64') {
    Write-Warning "check-exe-version.ps1: $Exe is an arm64 exe and this host is $hostArch, so --version cannot be run; the test-hooks check was NOT done."
    return
}

$out = (& $Exe --version 2>&1 | ForEach-Object { "$_" }) -join "`n"
$code = $LASTEXITCODE
$out = $out.Trim()
if ($code -ne 0) { throw "check-exe-version.ps1: '$Exe --version' exited $code (output: $out)" }
if ($out -match 'test hooks') {
    throw "check-exe-version.ps1: REFUSING to package ${Exe}: it was built with the update test hooks (--version says: $out). Build without --features update-test-hooks."
}
if ($out -cne "nekoterm $Version") {
    throw "check-exe-version.ps1: REFUSING to package ${Exe}: --version says '$out', expected 'nekoterm $Version'."
}
Write-Host "  ok  $Exe reports '$out' (no test hooks)"
