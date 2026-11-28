<#
.SYNOPSIS
  Download the pinned minisign zip, check its SHA-256 against scripts/ci/minisign.sha256, extract it, and
  print the path of the minisign.exe that matches this machine. In GitHub Actions it also sets MINISIGN.
.PARAMETER OutDir  Empty or missing folder to extract into.
#>
#requires -Version 7
[CmdletBinding()]
param([Parameter(Mandatory)][string]$OutDir)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.IO.Compression.FileSystem
Set-StrictMode -Version 2.0
. (Join-Path $PSScriptRoot 'pins.ps1')

$pin = Read-Pin (Join-Path $PSScriptRoot 'minisign.sha256')
$OutDir = [IO.Path]::GetFullPath($OutDir)
if ((Test-Path -LiteralPath $OutDir) -and (Get-ChildItem -LiteralPath $OutDir -Force | Select-Object -First 1)) { throw "$OutDir is not empty" }
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$zip = Join-Path ([IO.Path]::GetTempPath()) ("minisign-" + [guid]::NewGuid().ToString('N') + '.zip')
try {
    Save-Verified $pin $zip
    [IO.Compression.ZipFile]::ExtractToDirectory($zip, $OutDir)
} finally { Remove-Item -LiteralPath $zip -Force -ErrorAction SilentlyContinue }
$sub = if ([System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture -eq 'Arm64') { 'aarch64' } else { 'x86_64' }
$exe = Join-Path $OutDir "minisign-win64\$sub\minisign.exe"
if (-not (Test-Path -LiteralPath $exe)) { throw "package $($pin.Version) has no $exe" }
& $exe -v
if ($env:GITHUB_ENV) { Add-Content -LiteralPath $env:GITHUB_ENV -Value "MINISIGN=$exe" -Encoding utf8 }
Write-Host "minisign $($pin.Version): $exe"
