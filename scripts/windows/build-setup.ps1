<#
.SYNOPSIS
  Builds NekoTerm-Setup-<version>-<arch>.exe (+ .sha256): the setup stub with the package zip appended.

.DESCRIPTION
  1. Builds crates/nekoterm-setup for -Arch (release, static CRT so the installer needs no Visual C++
     redistributable), unless -Stub names an already built stub.
  2. Checks the stub's PE machine field equals -Arch and equals arch.txt inside the zip, and that the stub
     does not import the VC runtime DLL.
  3. Writes <stub><zip><trailer> where trailer = "NEKOTERMSETUPv1\0" (16 bytes), zip length (u64, little
     endian), SHA-256 of the zip (32 bytes). The layout is read by crates/nekoterm-setup/src/payload.rs.
  Nothing is downloaded. The Visual Studio developer environment for -Arch must already be active (release.ps1
  does that); build tools are only needed for step 1.

.PARAMETER Arch    arm64 or x64.
.PARAMETER Zip     NekoTerm-<version>-windows-<arch>.zip made by package.ps1.
.PARAMETER OutDir  Where the setup exe and its .sha256 are written (created if missing).
.PARAMETER Stub    Use this nekoterm-setup.exe instead of building one (tests).
.PARAMETER TestPayloadVersionMismatch  TEST ONLY, passed by setup-smoke.ps1 only: the zip's version.txt was changed to make a test setup, so `nekoterm.exe --version` is not required to equal it. The test-hooks refusal stays active. release.ps1 and package.ps1 never pass it.
.PARAMETER AllowUnchecked  Accept a nekoterm.exe in the zip that cannot be run on this host (arm64 on x64): its version is then not checked (see check-exe-version.ps1).
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateSet('arm64', 'x64')][string]$Arch,
    [Parameter(Mandatory)][string]$Zip,
    [Parameter(Mandatory)][string]$OutDir,
    [string]$Stub = '',
    [switch]$AllowUnchecked,
    [switch]$TestPayloadVersionMismatch
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2.0

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
function Fail([string]$m) { throw "build-setup.ps1: $m" }
$full = { param($p) [System.IO.Path]::GetFullPath($ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($p)) }
$Zip = & $full $Zip
$OutDir = & $full $OutDir
if (-not (Test-Path -LiteralPath $Zip -PathType Leaf)) { Fail "zip not found: $Zip" }
$Triples = @{ arm64 = 'aarch64-pc-windows-msvc'; x64 = 'x86_64-pc-windows-msvc' }

function Get-PeMachine([string]$Path) {
    $b = [System.IO.File]::ReadAllBytes($Path)
    if ($b.Length -lt 0x40 -or $b[0] -ne 0x4D -or $b[1] -ne 0x5A) { Fail "$Path is not a PE file" }
    $pe = [BitConverter]::ToUInt32($b, 0x3C)
    if ($pe + 6 -gt $b.Length -or [BitConverter]::ToUInt32($b, $pe) -ne 0x00004550) { Fail "$Path has no PE signature" }
    switch ([BitConverter]::ToUInt16($b, $pe + 4)) { 0xAA64 { 'arm64' } 0x8664 { 'x64' } default { 'other' } }
}

# version.txt and arch.txt from the zip (one top-level folder).
Add-Type -AssemblyName System.IO.Compression, System.IO.Compression.FileSystem
function Read-ZipLine([string]$Name) {
    $z = [System.IO.Compression.ZipFile]::OpenRead($Zip)
    try {
        $e = $z.Entries | Where-Object { $_.FullName -match ('^[^/]+/' + [regex]::Escape($Name) + '$') } | Select-Object -First 1
        if (-not $e) { Fail "$Name is not in $Zip" }
        $r = New-Object System.IO.StreamReader($e.Open())
        try { return $r.ReadLine().Trim() } finally { $r.Dispose() }
    } finally { $z.Dispose() }
}
$Version = Read-ZipLine 'version.txt'
$ZipArch = Read-ZipLine 'arch.txt'
if ($Version -notmatch '^[0-9A-Za-z][0-9A-Za-z.+_-]*$') { Fail "version.txt in the zip holds '$Version'" }
if ($ZipArch -ne $Arch) { Fail "the zip is for $ZipArch, not $Arch" }

# The exe inside the payload is what the installer will install: check that one (extracted to a temp folder), however this
# script was started (package.ps1 and release.ps1 check the exe they were given, this checks what ended up in the zip).
$chkDir = Join-Path ([System.IO.Path]::GetTempPath()) ('nekoterm-setup-check-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $chkDir | Out-Null
try {
    $z = [System.IO.Compression.ZipFile]::OpenRead($Zip)
    try {
        $e = @($z.Entries | Where-Object { $_.FullName -match '^[^/]+/nekoterm\.exe$' })
        if ($e.Count -ne 1) { Fail "the zip must hold exactly one <folder>/nekoterm.exe (found $($e.Count))" }
        [System.IO.Compression.ZipFileExtensions]::ExtractToFile($e[0], (Join-Path $chkDir 'nekoterm.exe'))
    } finally { $z.Dispose() }
    $null = & (Join-Path $PSScriptRoot check-exe-version.ps1) -Exe (Join-Path $chkDir 'nekoterm.exe') -Version $Version -AllowUnchecked:$AllowUnchecked -SkipVersionEquality:$TestPayloadVersionMismatch
} finally { Remove-Item -LiteralPath $chkDir -Recurse -Force -ErrorAction SilentlyContinue }

if (-not $Stub) {
    $triple = $Triples[$Arch]
    Write-Host "  building nekoterm-setup for $triple (static CRT)"
    $oldFlags = $env:RUSTFLAGS
    $env:RUSTFLAGS = ("$oldFlags -C target-feature=+crt-static").Trim()
    Push-Location $RepoRoot
    try {
        & cargo build --release -p nekoterm-setup --target $triple
        if ($LASTEXITCODE -ne 0) { Fail "cargo build failed (exit $LASTEXITCODE)" }
        $meta = (& cargo metadata --format-version 1 --no-deps 2>$null) -join ''
        $targetRoot = ($meta | ConvertFrom-Json).target_directory
    } finally {
        Pop-Location
        if ($null -eq $oldFlags) { Remove-Item Env:RUSTFLAGS -ErrorAction SilentlyContinue } else { $env:RUSTFLAGS = $oldFlags }
    }
    $Stub = Join-Path $targetRoot "$triple\release\nekoterm-setup.exe"
} else { $Stub = & $full $Stub }
if (-not (Test-Path -LiteralPath $Stub -PathType Leaf)) { Fail "stub not found: $Stub" }

$m = Get-PeMachine $Stub
if ($m -ne $Arch) { Fail "the stub is $m, expected $Arch" }
$stubBytes = [System.IO.File]::ReadAllBytes($Stub)
$text = [System.Text.Encoding]::ASCII.GetString($stubBytes)
if ($text -match '(?i)VCRUNTIME\d*\.dll|MSVCP\d*\.dll') { Fail 'the stub imports the VC runtime DLL (build without the static CRT?); it would not start on a PC without the redistributable' }
$tail = $stubBytes.Length - 56
if ($tail -gt 0 -and [System.Text.Encoding]::ASCII.GetString($stubBytes, $tail, 15) -eq 'NEKOTERMSETUPv1') { Fail 'the stub already has a payload' }

$zipBytes = [System.IO.File]::ReadAllBytes($Zip)
$sha = [System.Security.Cryptography.SHA256]::Create()
try { $zipHash = $sha.ComputeHash($zipBytes) } finally { $sha.Dispose() }
$magic = [byte[]]([System.Text.Encoding]::ASCII.GetBytes('NEKOTERMSETUPv1') + [byte]0)
$trailer = [byte[]]($magic + [BitConverter]::GetBytes([uint64]$zipBytes.Length) + $zipHash)
if ($trailer.Length -ne 56) { Fail "internal error: trailer is $($trailer.Length) bytes" }

New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$name = "NekoTerm-Setup-$Version-$Arch.exe"
$out = Join-Path $OutDir $name
$tmp = "$out.tmp"
$fs = [System.IO.File]::Create($tmp)
try { $fs.Write($stubBytes, 0, $stubBytes.Length); $fs.Write($zipBytes, 0, $zipBytes.Length); $fs.Write($trailer, 0, $trailer.Length) } finally { $fs.Dispose() }
if (Test-Path -LiteralPath $out) { Remove-Item -LiteralPath $out -Force }
Move-Item -LiteralPath $tmp -Destination $out

$hash = (Get-FileHash -LiteralPath $out -Algorithm SHA256).Hash.ToLowerInvariant()
[System.IO.File]::WriteAllText("$out.sha256", "$hash *$name`n")
Write-Host ("Wrote {0} ({1} MB; stub {2} KB)" -f $out, [math]::Round((Get-Item -LiteralPath $out).Length / 1MB, 2), [math]::Round($stubBytes.Length / 1KB))
Write-Host "SHA-256 $hash"
