<#
.SYNOPSIS
  Write or check a SHA-256 manifest of the release files (*.zip, *.exe, *.dmg, *.tar.gz) of a folder.
.DESCRIPTION
  Write (default): -Dir <folder> -Manifest <file>  writes "<sha256>  <name>" lines, sorted by name.
  Check:           -Dir <folder> -ManifestDir <folder of SHA256SUMS-*.txt> -Check
                   fails unless every listed file exists with the listed hash and no *.zip / *.exe / *.dmg / *.tar.gz in -Dir is unlisted.
  The build jobs write one manifest each; the publish job checks them before anything is signed, so a file
  that changed between the build and the signing (artifact storage, a bad download) is never signed.
#>
#requires -Version 7
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Dir,
    [string]$Manifest = '',
    [string]$ManifestDir = '',
    [switch]$Check
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2.0
$Dir = (Resolve-Path -LiteralPath $Dir).Path
$files = @(Get-ChildItem -LiteralPath $Dir -File | Where-Object { $_.Extension -in '.zip', '.exe', '.dmg' -or $_.Name.EndsWith('.tar.gz', [StringComparison]::OrdinalIgnoreCase) } | Sort-Object Name)

if (-not $Check) {
    if (-not $Manifest) { throw '-Manifest is required' }
    if (-not $files.Count) { throw "no .zip, .exe, .dmg or .tar.gz in $Dir" }
    $lines = $files | ForEach-Object { '{0}  {1}' -f (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToLowerInvariant(), $_.Name }
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent ([IO.Path]::GetFullPath($Manifest))) | Out-Null
    [IO.File]::WriteAllText([IO.Path]::GetFullPath($Manifest), (($lines -join "`n") + "`n"), [Text.UTF8Encoding]::new($false))
    $lines | ForEach-Object { Write-Host $_ }
    return
}

if (-not $ManifestDir) { throw '-ManifestDir is required with -Check' }
$mfiles = @(Get-ChildItem -LiteralPath $ManifestDir -File -Filter 'SHA256SUMS-*.txt')
if (-not $mfiles.Count) { throw "no SHA256SUMS-*.txt in $ManifestDir" }
$listed = @{}
foreach ($m in $mfiles) {
    foreach ($l in Get-Content -LiteralPath $m.FullName) {
        if (-not $l.Trim()) { continue }
        if ($l -notmatch '^([0-9a-f]{64})  ([^/\\]+)$') { throw "$($m.Name): bad line '$l'" }
        if ($listed.ContainsKey($Matches[2])) { throw "$($Matches[2]) is listed twice" }
        $listed[$Matches[2]] = $Matches[1]
    }
}
foreach ($name in $listed.Keys) {
    $p = Join-Path $Dir $name
    if (-not (Test-Path -LiteralPath $p)) { throw "$name is in the manifest but not in $Dir" }
    $got = (Get-FileHash -LiteralPath $p -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($got -ne $listed[$name]) { throw "$name changed after the build: manifest $($listed[$name]), now $got" }
}
foreach ($f in $files) { if (-not $listed.ContainsKey($f.Name)) { throw "$($f.Name) is in $Dir but not in any manifest" } }
Write-Host "manifest ok: $($listed.Count) files match the build jobs' SHA-256 lists"
