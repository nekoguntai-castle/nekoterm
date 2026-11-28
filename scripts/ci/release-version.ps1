<#
.SYNOPSIS
  Work out the release version and check it against the crate. Prints it, and in GitHub Actions writes
  "version=<version>" and "prerelease=<true|false>" to $GITHUB_OUTPUT.
.DESCRIPTION
  The version is X.Y.Z (a final release) or X.Y.Z-rc.N (a release candidate; N a positive integer, no other
  pre-release form). Tag push (-EventName push): -RefName must be v<version> and the version must equal [package]
  version of crates/nekoterm/Cargo.toml and, when present, [workspace.package] version of Cargo.toml.
  Anything else (a manual dry run): the version is the crate's, and no tag is needed.
  prerelease is "true" for X.Y.Z-rc.N: the publish step then marks the GitHub release a pre-release, never "latest".
.PARAMETER RepoRoot  Test only: read the Cargo.toml files of this folder instead of this repository's.
#>
#requires -Version 7
[CmdletBinding()]
param([string]$RefName = '', [string]$EventName = '', [string]$RepoRoot = '')
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2.0
if (-not $RepoRoot) { $RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path }
$root = $RepoRoot
. (Join-Path $PSScriptRoot 'release-assets.ps1')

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
if ($crateVersion -notmatch $ReleaseVersionPattern) { throw "crate version '$crateVersion' is not X.Y.Z or X.Y.Z-rc.N (releases are named and signed with exactly that)" }
if ($wsVersion -and $wsVersion -ne $crateVersion) { throw "[workspace.package] version $wsVersion differs from the nekoterm crate version $crateVersion" }

# The setup exe has its own crate and shows its own version in Properties: it must be the release version too.
$setupToml = Join-Path $root 'crates\nekoterm-setup\Cargo.toml'
if (Test-Path -LiteralPath $setupToml) {
    $setupRaw = Get-TomlTableValue $setupToml 'package' 'version'
    $setupWs = Get-TomlTableValue $setupToml 'package' 'version.workspace'
    $setupVersion = if ($setupWs -eq 'true' -or ($setupRaw -and $setupRaw -match '^\{\s*workspace\s*=\s*true\s*\}$')) { $wsVersion } else { Unquote $setupRaw }
    if (-not $setupVersion) { throw "no version found in [package] of crates/nekoterm-setup/Cargo.toml (or it is not a plain string)" }
    if ($setupVersion -ne $crateVersion) { throw "crates/nekoterm-setup version $setupVersion differs from the nekoterm crate version $crateVersion (the setup exe's Properties would show the wrong version)" }
}

$version = $crateVersion
if ($EventName -eq 'push') {
    $tagVersion = if ($RefName -match "^v(.+)$") { $Matches[1] } else { $null }
    if (-not $tagVersion -or $tagVersion -notmatch $ReleaseVersionPattern) { throw "tag '$RefName' is not v<X.Y.Z> or v<X.Y.Z-rc.N>" }
    if ($tagVersion -ne $crateVersion) { throw "tag $RefName says $tagVersion but Cargo.toml says $crateVersion. Fix the version or the tag." }
    Write-Host "tag $RefName matches Cargo.toml ($crateVersion)"
} else {
    Write-Host "no tag push (event '$EventName'): dry run with the Cargo.toml version $crateVersion"
}
$prerelease = if ($version -match '-rc\.') { 'true' } else { 'false' }
Write-Host "release kind: $(if ($prerelease -eq 'true') { 'release candidate (GitHub pre-release, never latest)' } else { 'final release' })"
if ($env:GITHUB_OUTPUT) {
    Add-Content -LiteralPath $env:GITHUB_OUTPUT -Value "version=$version" -Encoding utf8
    Add-Content -LiteralPath $env:GITHUB_OUTPUT -Value "prerelease=$prerelease" -Encoding utf8
}
Write-Output $version
