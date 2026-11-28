<#
.SYNOPSIS
  Download the pinned ConPTY package, check its SHA-256 against scripts/ci/conpty-nupkg.sha256, extract it.
.PARAMETER OutDir  Empty or missing folder to extract into; pass it to release.ps1 as -ConptyDir.
#>
#requires -Version 7
[CmdletBinding()]
param([Parameter(Mandatory)][string]$OutDir)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.IO.Compression.FileSystem
Set-StrictMode -Version 2.0
. (Join-Path $PSScriptRoot 'pins.ps1')

$pin = Read-Pin (Join-Path $PSScriptRoot 'conpty-nupkg.sha256')
$OutDir = [IO.Path]::GetFullPath($OutDir)
if ((Test-Path -LiteralPath $OutDir) -and (Get-ChildItem -LiteralPath $OutDir -Force | Select-Object -First 1)) { throw "$OutDir is not empty" }
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$pkg = Join-Path ([IO.Path]::GetTempPath()) ("conpty-" + [guid]::NewGuid().ToString('N') + '.nupkg')
try {
    Save-Verified $pin $pkg
    [IO.Compression.ZipFile]::ExtractToDirectory($pkg, $OutDir)
} finally { Remove-Item -LiteralPath $pkg -Force -ErrorAction SilentlyContinue }
foreach ($a in 'arm64', 'x64') {
    foreach ($f in "runtimes\win-$a\native\conpty.dll", "build\native\runtimes\$a\OpenConsole.exe") {
        if (-not (Test-Path -LiteralPath (Join-Path $OutDir $f))) { throw "package $($pin.Version) has no $f" }
    }
}
Write-Host "ConPTY $($pin.Version) extracted to $OutDir"
