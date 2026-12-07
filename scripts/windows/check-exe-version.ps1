<#
.SYNOPSIS
  Refuses an exe that must not be packaged: one built with the update test hooks, or one whose version is not the expected one.

.DESCRIPTION
  Two checks on the one file, both on the same bytes:
  1. Static, always, on any host architecture: the exe's bytes must not contain the name of a test-hook environment
     variable (NEKOTERM_UPDATE_TEST_*). Those names are referenced only under #[cfg(feature = "update-test-hooks")]
     (crates/nekoterm/src/update/hooks.rs, crates/nekoterm-core/src/update/platform/mod.rs), so a normal build has none.
  2. Dynamic: `<exe> --version` must print exactly `nekoterm <version>` (X.Y.Z or X.Y.Z-rc.N, whatever -Version is); a hooks build prints
     `nekoterm <version> (update test hooks ON ...)`.
  An exe this host cannot run (an arm64 exe on an x64 host) cannot be asked. That is a FAILURE (only the static check
  could be done) unless -AllowUnchecked is given, which turns it into a warning and says so in the result.

  Every script that puts the exe into something shipped (package.ps1 for the zip and the setup payload, build-setup.ps1,
  build-portable.ps1, release.ps1) runs this. It returns an object: Path, Sha256 (of the bytes that were checked; callers
  compare it with the file they actually ship after copying it), Version, VersionChecked ($false when it could not be run).
  Any problem throws (exit 1 when run as a script).

.PARAMETER Exe      The nekoterm.exe to check.
.PARAMETER Version  The version it must report. Default: get-nekoterm-version.ps1.
.PARAMETER AllowUnchecked  Accept an exe that cannot be run on this host (the static scan still applies).
.PARAMETER SimulateHostArch  Test only: act as if the host were this architecture (arm64, x64) when deciding whether the exe can be run.
.PARAMETER SkipVersionEquality  TEST ONLY (setup-smoke.ps1, through build-setup.ps1 -TestPayloadVersionMismatch): do not require `--version` to equal -Version. The test-hooks refusal (static scan and the "test hooks" text of `--version`) stays active. Never passed by release.ps1, package.ps1 or build-portable.ps1.
.PARAMETER SkipStaticScan  Test only: skip step 1, to show that step 2 refuses a hooks exe by itself. Never passed by the packaging scripts.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Exe,
    [string]$Version = '',
    [switch]$AllowUnchecked,
    [ValidateSet('', 'arm64', 'x64')][string]$SimulateHostArch = '',
    [switch]$SkipStaticScan,
    [switch]$SkipVersionEquality
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2.0

function Get-PeMachineName([byte[]]$Bytes, [string]$Path) {
    if ($Bytes.Length -lt 0x40 -or $Bytes[0] -ne 0x4D -or $Bytes[1] -ne 0x5A) { throw "check-exe-version.ps1: $Path is not a PE file" }
    $pe = [BitConverter]::ToUInt32($Bytes, 0x3C)
    if ($pe + 6 -gt $Bytes.Length) { throw "check-exe-version.ps1: $Path has a bad PE header offset" }
    switch ([BitConverter]::ToUInt16($Bytes, $pe + 4)) { 0xAA64 { 'arm64' } 0x8664 { 'x64' } default { 'other' } }
}

$Exe = [System.IO.Path]::GetFullPath($ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Exe))
if (-not (Test-Path -LiteralPath $Exe -PathType Leaf)) { throw "check-exe-version.ps1: exe not found: $Exe" }
if (-not $Version) { $Version = & (Join-Path $PSScriptRoot 'get-nekoterm-version.ps1') }

# The bytes are read once; the hash, the scan and the architecture are all of these bytes.
$bytes = [System.IO.File]::ReadAllBytes($Exe)
$sha = [System.Security.Cryptography.SHA256]::Create()
try { $hash = ([BitConverter]::ToString($sha.ComputeHash($bytes)) -replace '-', '').ToLowerInvariant() } finally { $sha.Dispose() }
$exeArch = Get-PeMachineName $bytes $Exe

# 1. Static: a hooks build names its test environment variables, a normal build does not.
$text = [System.Text.Encoding]::Latin1.GetString($bytes)
$found = @(@('BASE', 'KEY', 'TARGET', 'DELAY_MS', 'INSTALLER_LOG', 'INSTALLER_FAIL') | Where-Object { $text.Contains("NEKOTERM_UPDATE_TEST_$_") })
$other = @('NEKOTERM_FILES_RATE_LIMIT', 'NEKOTERM_OFFER_SECONDS', 'NEKOTERM_AUTOLOCK_SECONDS', 'NEKOTERM_NO_SHELL_HINT', 'NEKOTERM_NO_WELCOME') | Where-Object { $text.Contains($_) }
$found = @($found) + @($other)
$hook = $found.Count -gt 0 -or $text.Contains('NEKOTERM_UPDATE_TEST_')
if (-not $SkipStaticScan -and $hook) {
    throw "check-exe-version.ps1: REFUSING to package ${Exe}: it contains the test-hook names NEKOTERM_UPDATE_TEST_* ($($found -join ', ')), which only a build with the update test hooks has. Build without --features update-test-hooks or test-hooks."
}
$text = $null

# 2. Dynamic: ask the exe.
$hostName = if ($SimulateHostArch) { $SimulateHostArch } else {
    switch ([System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()) { 'Arm64' { 'arm64' } 'X64' { 'x64' } default { 'other' } }
}
$canRun = -not ($exeArch -eq 'arm64' -and $hostName -ne 'arm64') -and -not ($exeArch -eq 'x64' -and $hostName -notin 'x64', 'arm64')
if (-not $canRun) {
    $why = "$Exe is an $exeArch exe and this host is $hostName, so '--version' cannot be run: the version was NOT checked (the test-hooks scan of its bytes passed)."
    if (-not $AllowUnchecked) { throw "check-exe-version.ps1: $why Pass -AllowUnchecked to accept that." }
    Write-Warning "check-exe-version.ps1: $why (-AllowUnchecked)"
    return [pscustomobject]@{ Path = $Exe; Sha256 = $hash; Version = $Version; VersionChecked = $false }
}

$out = (& $Exe --version 2>&1 | ForEach-Object { "$_" }) -join "`n"
$code = $LASTEXITCODE
$out = $out.Trim()
if ($code -ne 0) { throw "check-exe-version.ps1: '$Exe --version' exited $code (output: $out)" }
if ($out -match 'test hooks') {
    throw "check-exe-version.ps1: REFUSING to package ${Exe}: it was built with the update test hooks (--version says: $out). Build without --features update-test-hooks or test-hooks."
}
if (-not $SkipVersionEquality -and $out -cne "nekoterm $Version") {
    throw "check-exe-version.ps1: REFUSING to package ${Exe}: --version says '$out', expected 'nekoterm $Version'."
}
# The file must still be the one that was read.
$sha = [System.Security.Cryptography.SHA256]::Create()
try { $again = ([BitConverter]::ToString($sha.ComputeHash([System.IO.File]::ReadAllBytes($Exe))) -replace '-', '').ToLowerInvariant() } finally { $sha.Dispose() }
if ($again -ne $hash) { throw "check-exe-version.ps1: $Exe changed while it was being checked" }
Write-Host "  ok  $Exe reports '$out' (no test hooks; sha256 $hash)"
[pscustomobject]@{ Path = $Exe; Sha256 = $hash; Version = $Version; VersionChecked = $true }
