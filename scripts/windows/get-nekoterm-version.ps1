<#
.SYNOPSIS
  Prints the NekoTerm version: [package] version of crates/nekoterm/Cargo.toml, or, for "version.workspace = true",
  [workspace.package] version of the root Cargo.toml. The one parser every Windows script uses
  (package.ps1, build-portable.ps1, check-exe-version.ps1); release.ps1 gets it through them.
  The version is X.Y.Z or X.Y.Z-rc.N (N a positive integer); anything else throws, as does a missing
  version.
#>
[CmdletBinding()]
param([string]$RepoRoot = '')
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2.0
if (-not $RepoRoot) { $RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path }

function Get-TomlTableValue([string]$File, [string]$Table, [string]$Key) {
    $in = $false
    foreach ($line in (Get-Content -LiteralPath $File)) {
        $t = $line.Trim()
        if ($t -match '^\[\[?\s*([^\]]+?)\s*\]\]?\s*(#.*)?$') { $in = ($Matches[1] -eq $Table); continue }
        if ($in -and $t -match ('^' + [regex]::Escape($Key) + '\s*=\s*(.+?)\s*(#.*)?$')) { return $Matches[1] }
    }
    return $null
}
$crateToml = Join-Path $RepoRoot 'crates\nekoterm\Cargo.toml'
$raw = Get-TomlTableValue $crateToml 'package' 'version'
$ws = Get-TomlTableValue $crateToml 'package' 'version.workspace'
if ($ws -eq 'true' -or ($raw -and $raw -match '^\{\s*workspace\s*=\s*true\s*\}$')) {
    $raw = Get-TomlTableValue (Join-Path $RepoRoot 'Cargo.toml') 'workspace.package' 'version'
}
if (-not $raw -or $raw -notmatch '^"([^"]+)"$') {
    throw 'get-nekoterm-version.ps1: no version found in [package] of crates/nekoterm/Cargo.toml (or [workspace.package] of Cargo.toml)'
}
$version = $Matches[1]
if ($version -notmatch '^[0-9]+\.[0-9]+\.[0-9]+(-rc\.[1-9][0-9]*)?$') {
    throw "get-nekoterm-version.ps1: version '$version' is not X.Y.Z or X.Y.Z-rc.N (N a positive integer). Release assets are named and signed with exactly that."
}
$version
