<#
.SYNOPSIS
  Builds the single-file portable NekoTerm: NekoTerm-portable-<version>-<arch>.exe (+ .sha256).

.DESCRIPTION
  Builds the normal release exe (cargo build --release -p nekoterm) and ships it as one file. The exe
  needs nothing beside it: without conpty.dll + OpenConsole.exe next to it, it uses the Windows
  built-in ConPTY (kernel32) automatically. Settings stay in the standard per-user data folder the
  installed build uses (%APPDATA%\nekoterm, or NEKOTERM_DATA_DIR); there is no separate portable
  data mode.

  Per architecture it enters the Visual Studio developer environment for the target in this process
  (as release.ps1 does), builds, copies the exe to OutDir under its release name, writes the .sha256
  (`<hash>  <name>`), and checks the PE machine type of the copy. Nothing is downloaded or installed.
  Prerequisites: Rust with the target installed, Visual Studio Build Tools with the MSVC tools for the
  target, clang-cl, and the Windows SDK fxc.exe (GPUI_FXC_PATH is set from the SDK when unset).

.PARAMETER Arch    arm64, x64, or all. Default: the architecture of this machine.
.PARAMETER OutDir  Where the exe and .sha256 go. Default: <repo>\dist.
.PARAMETER SkipBuild  Use the exe already in the target directory (built without extra features).
.PARAMETER AllowUnchecked  Accept an exe that cannot be run on this host (an arm64 exe on an x64 host): its version is then not checked (see check-exe-version.ps1).
#>
#requires -Version 7
[CmdletBinding()]
param(
    [ValidateSet('arm64', 'x64', 'all')][string]$Arch = '',
    [string]$OutDir = '',
    [switch]$SkipBuild,
    [switch]$AllowUnchecked
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2.0

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
if (-not $OutDir) { $OutDir = Join-Path $RepoRoot 'dist' }
$OutDir = [IO.Path]::GetFullPath($ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutDir))
if (-not $IsWindows) { Write-Host 'build-portable.ps1 runs on Windows only.' -ForegroundColor Red; exit 2 }
$HostArch = switch ([Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()) { 'Arm64' { 'arm64' } 'X64' { 'x64' } default { 'unsupported' } }
if ($HostArch -eq 'unsupported') { Write-Host 'Unsupported host architecture (need arm64 or x64).' -ForegroundColor Red; exit 2 }
if (-not $Arch) { $Arch = $HostArch }
$Arches = if ($Arch -eq 'all') { @('arm64', 'x64') } else { @($Arch) }
$Triples = @{ arm64 = 'aarch64-pc-windows-msvc'; x64 = 'x86_64-pc-windows-msvc' }
$VcArgs = @{
    arm64 = @{ arm64 = 'arm64'; x64 = 'arm64_amd64' }
    x64   = @{ arm64 = 'amd64_arm64'; x64 = 'amd64' }
}
$env:RUSTUP_AUTO_INSTALL = '0'   # a child rustup never installs anything behind the user's back
function Step([string]$m) { Write-Host "`n== $m ==" -ForegroundColor Cyan }
function Fail([string]$m) { throw "build-portable.ps1: $m" }

# PE machine field of a file: e_lfanew at 0x3C, "PE\0\0", then the 16-bit Machine.
function Get-PeMachine([string]$Path) {
    $fs = [IO.File]::OpenRead($Path)
    try {
        $br = New-Object IO.BinaryReader($fs)
        if ($fs.Length -lt 0x40 -or $br.ReadUInt16() -ne 0x5A4D) { Fail "$Path is not a PE file" }
        $fs.Position = 0x3C
        $pe = $br.ReadUInt32()
        if ($pe + 6 -gt $fs.Length) { Fail "$Path has a bad PE header offset" }
        $fs.Position = $pe
        if ($br.ReadUInt32() -ne 0x00004550) { Fail "$Path has no PE signature" }
        $m = $br.ReadUInt16()
    } finally { $fs.Dispose() }
    switch ($m) { 0xAA64 { 'arm64' } 0x8664 { 'x64' } 0x014C { 'x86' } default { 'unknown(0x{0:X4})' -f $m } }
}

# Version: the one parser (get-nekoterm-version.ps1).
function Get-Version { & (Join-Path $PSScriptRoot get-nekoterm-version.ps1) }

function Find-VsRoot {
    $pf86 = ${env:ProgramFiles(x86)}
    $vswhere = if ($pf86) { Join-Path $pf86 'Microsoft Visual Studio\Installer\vswhere.exe' }
    if ($vswhere -and (Test-Path -LiteralPath $vswhere)) {
        $p = & $vswhere -latest -products '*' -property installationPath 2>$null | Select-Object -First 1
        if ($p -and (Test-Path -LiteralPath $p)) { return $p }
    }
    Fail 'Visual Studio Build Tools were not found (vswhere). Nothing was installed.'
}

function Enter-VsEnvironment([string]$VcArg) {
    $bat = Join-Path (Find-VsRoot) 'VC\Auxiliary\Build\vcvarsall.bat'
    if (-not (Test-Path -LiteralPath $bat)) { Fail "vcvarsall.bat not found: $bat" }
    $cmdFile = Join-Path ([IO.Path]::GetTempPath()) ('nekoterm-vcvars-' + [guid]::NewGuid().ToString('N') + '.cmd')
    try {
        [IO.File]::WriteAllText($cmdFile, "@echo off`r`ncall `"$bat`" $VcArg >nul`r`nif errorlevel 1 exit /b 1`r`nset`r`n")
        $lines = & cmd.exe /d /c $cmdFile 2>&1
        $code = $LASTEXITCODE
    } finally { Remove-Item -LiteralPath $cmdFile -Force -ErrorAction SilentlyContinue }
    if ($code -ne 0) { Fail "vcvarsall.bat $VcArg failed (exit $code)" }
    foreach ($l in $lines) { if ($l -match '^([^=]+)=(.*)$') { Set-Item -LiteralPath "Env:$($Matches[1])" -Value $Matches[2] } }
}

function Find-Fxc {
    $pf86 = ${env:ProgramFiles(x86)}
    $kits = if ($pf86) { Join-Path $pf86 'Windows Kits\10\bin' }
    if (-not $kits -or -not (Test-Path -LiteralPath $kits)) { return $null }
    foreach ($d in Get-ChildItem -LiteralPath $kits -Directory | Where-Object { $_.Name -match '^\d+\.' } | Sort-Object { [version]$_.Name } -Descending) {
        foreach ($a in $HostArch, 'x64') {   # the x64 fxc.exe also runs on an arm64 host
            $f = Join-Path $d.FullName "$a\fxc.exe"
            if (Test-Path -LiteralPath $f) { return $f }
        }
    }
    $null
}
if (-not ($env:GPUI_FXC_PATH -and (Test-Path -LiteralPath $env:GPUI_FXC_PATH))) {
    $fxc = Find-Fxc
    if (-not $fxc) { Write-Host 'fxc.exe (Windows SDK) not found; set GPUI_FXC_PATH. Nothing was installed.' -ForegroundColor Red; exit 2 }
    $env:GPUI_FXC_PATH = $fxc
}

$Version = Get-Version
# The single exe has no licenses folder, but it must not be built from a tree whose third-party notices are stale (the same check package.ps1 makes).
& (Join-Path $PSScriptRoot gen-third-party.ps1) -Check
if ($LASTEXITCODE -ne 0) { Fail 'THIRD-PARTY-RUST.txt is stale or could not be checked (scripts\windows\gen-third-party.ps1)' }
Push-Location $RepoRoot
try {
    $targetRoot = ((& cargo metadata --format-version 1 --no-deps 2>$null) -join '' | ConvertFrom-Json).target_directory
} finally { Pop-Location }
if (-not $targetRoot) { Fail 'could not read the target directory from cargo metadata' }
New-Item -ItemType Directory -Force $OutDir | Out-Null

$results = @()
foreach ($a in $Arches) {
    $built = Join-Path $targetRoot "$($Triples[$a])\release\nekoterm.exe"
    if ($SkipBuild) { Step "Build $a skipped (-SkipBuild)" }
    else {
        Step "Build $a ($($Triples[$a]))"
        Enter-VsEnvironment $VcArgs[$HostArch][$a]
        Push-Location $RepoRoot
        try { & cargo build --release -p nekoterm --target $Triples[$a]; $code = $LASTEXITCODE } finally { Pop-Location }
        if ($code -ne 0) { Fail "cargo build failed for $a (exit $code)" }
    }
    if (-not (Test-Path -LiteralPath $built)) { Fail "built exe not found: $built" }
    $chk = @(& (Join-Path $PSScriptRoot check-exe-version.ps1) -Exe $built -Version $Version -AllowUnchecked:$AllowUnchecked)[-1]
    $name = "NekoTerm-portable-$Version-$a.exe"
    $out = Join-Path $OutDir $name
    Copy-Item -LiteralPath $built -Destination $out -Force
    $machine = Get-PeMachine $out
    if ($machine -ne $a) { Remove-Item -LiteralPath $out -Force; Fail "$name has PE machine '$machine', expected '$a'" }
    $hash = (Get-FileHash -LiteralPath $out -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($hash -ne $chk.Sha256) { Remove-Item -LiteralPath $out -Force; Fail "$name is not the file that check-exe-version.ps1 checked (sha256 $($chk.Sha256), the copy has $hash)" }
    [IO.File]::WriteAllText("$out.sha256", "$hash  $name`n")
    $results += [pscustomobject]@{ Arch = $a; File = $out; SizeMB = [math]::Round((Get-Item -LiteralPath $out).Length / 1MB, 2); Machine = $machine; Sha256 = $hash }
}
Step 'Done'
foreach ($r in $results) { Write-Host ("Wrote {0} ({1} MB, PE {2})`n  sha256 {3}" -f $r.File, $r.SizeMB, $r.Machine, $r.Sha256) }
