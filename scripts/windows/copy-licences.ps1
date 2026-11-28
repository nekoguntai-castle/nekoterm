<#
.SYNOPSIS
  Copies the licence files of a Windows package into <Dest>\licenses.

.DESCRIPTION
  Copies LICENSE (as NekoTerm-LICENSE.txt), ConPTY-MIT-LICENSE.txt, ConPTY-NOTICE.txt and
  THIRD-PARTY-RUST.txt. Fails if any source is missing or if THIRD-PARTY-RUST.txt is stale
  (runs gen-third-party.ps1 -Check). Nothing is copied unless every check passes.

  Called by package.ps1 with the staged package folder as -Dest.

.PARAMETER Dest  The package folder; its licenses subfolder is created if needed.
#>
#requires -Version 7
[CmdletBinding()]
param([Parameter(Mandatory)][string]$Dest)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2.0

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$Lic = Join-Path $RepoRoot 'packaging\windows\licenses'
function Fail([string]$m) { throw "copy-licences.ps1: $m" }

$files = [ordered]@{
    'NekoTerm-LICENSE.txt'    = Join-Path $RepoRoot 'LICENSE'
    'ConPTY-MIT-LICENSE.txt'  = Join-Path $Lic 'ConPTY-MIT-LICENSE.txt'
    'ConPTY-NOTICE.txt'       = Join-Path $Lic 'ConPTY-NOTICE.txt'
    'THIRD-PARTY-RUST.txt'    = Join-Path $Lic 'THIRD-PARTY-RUST.txt'
}
foreach ($k in $files.Keys) {
    if (-not (Test-Path -LiteralPath $files[$k] -PathType Leaf)) { Fail "missing $($files[$k])" }
    if ((Get-Item -LiteralPath $files[$k]).Length -eq 0) { Fail "$($files[$k]) is empty" }
}


# ConPTY-NOTICE.txt must describe the ConPTY package the release ships: the version pinned in scripts/ci/conpty-nupkg.sha256.
$pin = Join-Path (Join-Path (Join-Path $RepoRoot 'scripts') 'ci') 'conpty-nupkg.sha256'
$pinLine = Get-Content -LiteralPath $pin | Where-Object { $_ -match '^version\s+\S+\s*$' } | Select-Object -First 1
if (-not $pinLine) { Fail "no 'version <x>' line in $pin" }
$conptyVersion = ($pinLine.Trim() -split '\s+')[1]
$noticeText = [System.IO.File]::ReadAllText($files['ConPTY-NOTICE.txt'])
if ($noticeText -notmatch ('(?m)^\s*Version:\s+' + [regex]::Escape($conptyVersion) + '\s*$')) {
    Fail "ConPTY-NOTICE.txt does not name the pinned ConPTY version $conptyVersion (scripts/ci/conpty-nupkg.sha256). Update the notice (and its pinned NOTICE.md) when the pin changes."
}

& (Join-Path $PSScriptRoot 'gen-third-party.ps1') -Check
if ($LASTEXITCODE -ne 0) { Fail 'THIRD-PARTY-RUST.txt is stale or could not be checked' }

$out = Join-Path ([System.IO.Path]::GetFullPath($ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Dest))) 'licenses'
New-Item -ItemType Directory -Force -Path $out | Out-Null
foreach ($k in $files.Keys) { Copy-Item -LiteralPath $files[$k] -Destination (Join-Path $out $k) -Force }
Write-Host "Copied $($files.Count) licence files to $out"
