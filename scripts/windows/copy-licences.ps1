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

& (Join-Path $PSScriptRoot 'gen-third-party.ps1') -Check
if ($LASTEXITCODE -ne 0) { Fail 'THIRD-PARTY-RUST.txt is stale or could not be checked' }

$out = Join-Path ([System.IO.Path]::GetFullPath($ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Dest))) 'licenses'
New-Item -ItemType Directory -Force -Path $out | Out-Null
foreach ($k in $files.Keys) { Copy-Item -LiteralPath $files[$k] -Destination (Join-Path $out $k) -Force }
Write-Host "Copied $($files.Count) licence files to $out"
