<#
.SYNOPSIS
  Work out the release version and check it against the crate. Prints it, and in GitHub Actions writes
  "version=<X.Y.Z>" to $GITHUB_OUTPUT.
.DESCRIPTION
  Tag push (-EventName push): -RefName must be v<X.Y.Z> and X.Y.Z must equal [package] version of
  crates/nekoterm/Cargo.toml and, when present, [workspace.package] version of Cargo.toml.
  Anything else (a manual dry run): the version is the crate's, and no tag is needed.
#>
#requires -Version 7
[CmdletBinding()]
param([string]$RefName = '', [string]$EventName = '')
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2.0
$root = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path

function Get-TomlTableValue([string]$File, [string]$Table, [string]$Key) {
    $in = $false
    foreach ($line in (Get-Content -LiteralPath $File)) {
        $t = $line.Trim()
        if ($t -match '^\[\[?\s*([^\]]+?)\s*\]\]?\s*(#.*)?$') { $in = ($Matches[1] -eq $Table); continue }
        if ($in -and $t -match ('^' + [regex]::Escape($Key) + '\s*=\s*(.+?)\s*(#.*)?$')) { return $Matches[1] }
    }
    return $null
}
function Unquote([string]$v) { if ($v -and $v -match '^"([^"]+)"$') { $Matches[1] } else { $null } }

$crateToml = Join-Path $root 'crates\nekoterm\Cargo.toml'
$rootToml = Join-Path $root 'Cargo.toml'
$wsVersion = Unquote (Get-TomlTableValue $rootToml 'workspace.package' 'version')
$crateRaw = Get-TomlTableValue $crateToml 'package' 'version'
$crateWs = Get-TomlTableValue $crateToml 'package' 'version.workspace'
if ($crateWs -eq 'true' -or ($crateRaw -and $crateRaw -match '^\{\s*workspace\s*=\s*true\s*\}$')) { $crateVersion = $wsVersion }
else { $crateVersion = Unquote $crateRaw }
if (-not $crateVersion) { throw 'no version found in [package] of crates/nekoterm/Cargo.toml (or [workspace.package] of Cargo.toml)' }
if ($crateVersion -notmatch '^[0-9]+\.[0-9]+\.[0-9]+$') { throw "crate version '$crateVersion' is not X.Y.Z (releases are named and signed with exactly that)" }
if ($wsVersion -and $wsVersion -ne $crateVersion) { throw "[workspace.package] version $wsVersion differs from the nekoterm crate version $crateVersion" }

$version = $crateVersion
if ($EventName -eq 'push') {
    if ($RefName -notmatch '^v([0-9]+\.[0-9]+\.[0-9]+)$') { throw "tag '$RefName' is not v<X.Y.Z>" }
    $tagVersion = $Matches[1]
    if ($tagVersion -ne $crateVersion) { throw "tag $RefName says $tagVersion but Cargo.toml says $crateVersion. Fix the version or the tag." }
    Write-Host "tag $RefName matches Cargo.toml ($crateVersion)"
} else {
    Write-Host "no tag push (event '$EventName'): dry run with the Cargo.toml version $crateVersion"
}
if ($env:GITHUB_OUTPUT) { Add-Content -LiteralPath $env:GITHUB_OUTPUT -Value "version=$version" -Encoding utf8 }
Write-Output $version
