<#
.SYNOPSIS
  Refuse to release a commit that is not on main, or a tag that has moved.
.DESCRIPTION
  1. The commit -Sha must be reachable from origin/main (git merge-base --is-ancestor). The checkout must have
     full history (fetch-depth: 0), which also fetches main.
  2. The tag -Tag in -Repo must still point at -Sha (read through the GitHub API; an annotated tag is followed to its commit).
  Needs GH_TOKEN for step 2. This is a guard against mistakes. The workflow file that runs is the one in the
  tagged commit, so it is not a defence against someone who can push tags: that is the tag ruleset and the
  deployment-tag rule of the "release" environment (docs/windows-arm64.md, "What only the owner can do").
#>
#requires -Version 7
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Sha,
    [Parameter(Mandatory)][string]$Tag,
    [Parameter(Mandatory)][string]$Repo
)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
Set-StrictMode -Version 2.0
if ($Sha -notmatch '^[0-9a-f]{40}$') { throw "not a commit SHA: '$Sha'" }

& git rev-parse --verify --quiet 'refs/remotes/origin/main^{commit}' | Out-Null
if ($LASTEXITCODE -ne 0) { throw 'origin/main is not in this checkout (use actions/checkout with fetch-depth: 0)' }
& git merge-base --is-ancestor $Sha 'refs/remotes/origin/main'
if ($LASTEXITCODE -ne 0) { throw "commit $Sha is not reachable from origin/main: releases are cut from main only" }
Write-Host "commit $Sha is on origin/main"

$out = & gh api "repos/$Repo/git/ref/tags/$Tag"
if ($LASTEXITCODE -ne 0) { throw "cannot read tag $Tag of $Repo" }
$obj = ($out | ConvertFrom-Json).object
if ($obj.type -eq 'tag') {
    $out = & gh api "repos/$Repo/git/tags/$($obj.sha)"
    if ($LASTEXITCODE -ne 0) { throw "cannot read annotated tag $Tag of $Repo" }
    $obj = ($out | ConvertFrom-Json).object
}
if ($obj.type -ne 'commit' -or $obj.sha -ne $Sha) { throw "tag $Tag points at $($obj.sha) ($($obj.type)), not at the built commit ${Sha}: the tag moved after the run started" }
Write-Host "tag $Tag still points at $Sha"
