<#
.SYNOPSIS
  Add the macOS and Linux files that GitHub Actions built for a release tag to a signed Windows upload folder, and sign them
  with the same local key. Run it after release.ps1 -Sign and before publish-github-release.ps1.
.DESCRIPTION
  The tag push v<version> starts .github/workflows/release.yml on the GitHub mirror, which builds the macOS DMGs and Linux
  tarballs and keeps them as run artifacts (dist-<os>-<arch>) with SHA-256 manifests (manifest-<os>-<arch>). It signs and
  publishes nothing. This script:
    - checks the folder first: exactly the signed Windows files, every signature verifies, and the commit record next to it
      (<Dir>.commit.txt) names the tag's commit (the same checks publish-github-release.ps1 makes);
    - finds that workflow's run for the tag (event push, head branch v<version>, head commit = the tag's commit), waiting up to
      -WaitMinutes for it to appear and finish; its tag check job and the build job of every file taken must have succeeded;
    - downloads each dist and manifest artifact of that run into a new temporary folder, takes from each zip only the one
      expected file name (any other entry stops the script), and checks the file against the run's manifest;
    - copies the files into -Dir, signs only them (scripts\ci\sign-release-assets.ps1 -KeyFromStore) and verifies the whole
      folder (Windows, macOS and Linux) against packaging\minisign.pub.
  If anything fails after files were copied, the copied files and their signatures are removed again, so -Dir is back to the
  Windows set. Nothing is changed on GitHub. The token is read from the User environment variable GITHUB_TOKEN and is never
  printed.
  Then publish with: publish-github-release.ps1 -Dir <Dir> -Version <version> -MacOsArches arm64,x64 -LinuxArches x64,arm64
.PARAMETER Dir          Signed Windows upload folder from release.ps1 -Sign.
.PARAMETER NoBackgrounds  The folder has no background pictures (a release made before they existed). Without this switch the pictures (each with its signature) are required and checked
                      exactly; their ids come from assets/backgrounds of this checkout, so run the script from a checkout of the release tag.
.PARAMETER Version      X.Y.Z-rc.N or X.Y.Z (with -AllowFinal).
.PARAMETER WaitMinutes  How long to wait for the run to appear and finish (default 60; the macOS and Linux builds took about
                        22 minutes for v0.2.0-rc.5).
.PARAMETER HttpInvoker  Tests only: replaces the HTTP function (parameters Method, Url, OutFile).
.PARAMETER PubKeyFile, KeyId, KeyStorePath  Tests only.
#>
#requires -Version 7
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Dir,
    [Parameter(Mandatory)][string]$Version,
    [string]$Repo = 'nekoguntai-castle/nekoterm',
    [string[]]$Arches = @('arm64', 'x64'),
    [string[]]$MacOsArches = @('arm64', 'x64'),
    [string[]]$LinuxArches = @('x64', 'arm64'),
    [string]$Minisign = '',
    [string]$ExpectedCommit = '',
    [string]$PubKeyFile = '',
    [string]$KeyId = 'EA8BA53E8E3CAB99',
    [string]$KeyStorePath = '',
    [int]$WaitMinutes = 60,
    [int]$PollSeconds = 30,
    [scriptblock]$HttpInvoker = $null,
    [switch]$AllowFinal,
    [switch]$NoBackgrounds
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2.0
. (Join-Path $PSScriptRoot 'publish-lib.ps1')
$Arches = Split-ArchList $Arches '-Arches'
$MacOsArches = Split-ArchList $MacOsArches '-MacOsArches'
$LinuxArches = Split-ArchList $LinuxArches '-LinuxArches'
$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$Tag = "v$Version"
$Workflow = '.github/workflows/release.yml'

Assert-VersionAllowed $Version ([bool]$AllowFinal)
if (-not $MacOsArches.Count -and -not $LinuxArches.Count) { throw 'nothing to add: -MacOsArches and -LinuxArches are both empty' }
$Dir = (Resolve-Path -LiteralPath $Dir).Path
$Minisign = Resolve-Minisign $Minisign
$pubFile = if ($PubKeyFile) { (Resolve-Path -LiteralPath $PubKeyFile).Path } else { Join-Path $RepoRoot 'packaging\minisign.pub' }
$verify = Join-Path $RepoRoot 'scripts\ci\verify-release-assets.ps1'
# The background pictures are part of the exact file set unless -NoBackgrounds (re-publishing a release made without them).
$Backgrounds = -not $NoBackgrounds

Write-Host '== Local checks =='
& $verify -Dir $Dir -Version $Version -Minisign $Minisign -Arches $Arches -Backgrounds:$Backgrounds -KeyId $KeyId -PubKeyFile $pubFile
if (-not $ExpectedCommit) {
    $ExpectedCommit = (& git -C $RepoRoot rev-parse --verify --quiet "$Tag^{commit}" 2>$null | Select-Object -First 1)
    if ($LASTEXITCODE -ne 0 -or -not $ExpectedCommit) { throw "tag $Tag does not exist in this repository (git rev-parse $Tag^{commit})" }
}
if ($ExpectedCommit -notmatch '^[0-9a-f]{40}$') { throw "commit '$ExpectedCommit' is not a 40-digit hash" }
Assert-CommitRecord $Dir $ExpectedCommit
Write-Host "the Windows files were built at $ExpectedCommit, the commit of $Tag"

# The files to add: (os, arch, asset name).
$wanted = @(
    foreach ($a in $MacOsArches) { [pscustomobject]@{ Os = 'macos'; Arch = $a; Name = (Get-ReleaseAssetNames $Version @() @($a) @()) } }
    foreach ($a in $LinuxArches) { [pscustomobject]@{ Os = 'linux'; Arch = $a; Name = (Get-ReleaseAssetNames $Version @() @() @($a)) } }
)
foreach ($w in $wanted) {
    foreach ($n in $w.Name, "$($w.Name).minisig") { if (Test-Path -LiteralPath (Join-Path $Dir $n)) { throw "$n is already in $Dir" } }
}

# ---- network ----
if (-not $HttpInvoker) {
    $tokenText = [Environment]::GetEnvironmentVariable('GITHUB_TOKEN', 'User')
    if (-not $tokenText) { throw 'the User environment variable GITHUB_TOKEN is not set' }
    $token = ConvertTo-SecureString $tokenText -AsPlainText -Force
    $tokenText = $null
    $HttpInvoker = {
        param($Method, $Url, $OutFile = '')
        # Invoke-RestMethod drops the Authorization header when an artifact download redirects to another host.
        $p = @{ Method = $Method; Uri = $Url; Authentication = 'Bearer'; Token = $token; Headers = @{ Accept = 'application/vnd.github+json'; 'X-GitHub-Api-Version' = '2022-11-28'; 'User-Agent' = 'nekoterm-release-script' } }
        if ($OutFile) { $p.OutFile = $OutFile }
        Invoke-RestMethod @p
    }.GetNewClosure()
}
$api = "https://api.github.com/repos/$Repo"

Write-Host "`n== Release workflow run for $Tag ($Repo) =="
$deadline = (Get-Date).AddMinutes($WaitMinutes)
$run = $null
while ($true) {
    $runs = @((& $HttpInvoker -Method GET -Url "$api/actions/runs?event=push&head_sha=$ExpectedCommit&per_page=50").workflow_runs)
    $mine = @($runs | Where-Object { $_.path -ceq $Workflow -and $_.head_branch -ceq $Tag -and $_.head_sha -ceq $ExpectedCommit } | Sort-Object { [long]$_.run_number } -Descending)
    $run = if ($mine.Count) { $mine[0] } else { $null }
    if ($run -and $run.status -ceq 'completed') { break }
    if ((Get-Date) -ge $deadline) {
        if ($run) { throw "the release run for $Tag ($($run.html_url)) has not finished after $WaitMinutes minutes (status $($run.status))" }
        throw "no release workflow run for $Tag at $ExpectedCommit on $Repo after $WaitMinutes minutes (has the mirror pushed the tag, and are Actions enabled?)"
    }
    $state = if ($run) { "run $($run.run_number) is $($run.status)" } else { 'no run yet' }
    Write-Host "$state; checking again in $PollSeconds s"
    Start-Sleep -Seconds $PollSeconds
}
# The jobs this depends on must have succeeded: the tag check and the build of every file taken. The run as a whole may
# have failed elsewhere (a manual-only job, or a Windows build on a run made before Windows was left to the release machine).
$jobs = @((& $HttpInvoker -Method GET -Url "$api/actions/runs/$($run.id)/jobs?per_page=100").jobs)
$need = @('check tag and version') + @($wanted | ForEach-Object { "build $($_.Os) $($_.Arch)" })
foreach ($n in $need) {
    $j = @($jobs | Where-Object { $_.name -ceq $n })
    if ($j.Count -ne 1 -or $j[0].conclusion -cne 'success') {
        $c = if ($j.Count -eq 1) { $j[0].conclusion } else { "$($j.Count) jobs of that name" }
        throw "job '$n' of the release run for $Tag did not succeed ($c): $($run.html_url)"
    }
}
Write-Host "run $($run.run_number) ($($run.conclusion)): the tag check and the $($wanted.Count) builds succeeded: $($run.html_url)"

$arts = @((& $HttpInvoker -Method GET -Url "$api/actions/runs/$($run.id)/artifacts?per_page=100").artifacts)
function Get-RunArtifact([string]$Name) {
    # Expired ones are left out first: after "Re-run all jobs" on an old tag run, the run may list both.
    $m = @($arts | Where-Object { $_.name -ceq $Name -and -not $_.expired })
    if ($m.Count -eq 0 -and @($arts | Where-Object { $_.name -ceq $Name }).Count) { throw "artifact $Name of run $($run.run_number) has expired (artifacts of a tag run are kept 7 days; re-run all jobs of that run on GitHub, then run this again)" }
    if ($m.Count -ne 1) { throw "run $($run.run_number) has $($m.Count) artifacts named $Name, expected 1" }
    $a = $m[0]
    if ($a.PSObject.Properties['workflow_run'] -and $a.workflow_run -and $a.workflow_run.head_sha -cne $ExpectedCommit) { throw "artifact $Name was built from $($a.workflow_run.head_sha), not $ExpectedCommit" }
    $a
}
# The one file of a downloaded artifact zip. Any other entry (a folder, a second file, another name) stops the script.
function Expand-OneEntry([string]$Zip, [string]$Name, [string]$OutFile) {
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $z = [IO.Compression.ZipFile]::OpenRead($Zip)
    try {
        $entries = @($z.Entries)
        if ($entries.Count -ne 1 -or $entries[0].FullName -cne $Name) { throw "artifact zip $(Split-Path -Leaf $Zip) holds [$(@($entries | ForEach-Object FullName) -join ', ')], expected only $Name" }
        $in = $entries[0].Open()
        try { $out = [IO.File]::Open($OutFile, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None); try { $in.CopyTo($out) } finally { $out.Dispose() } }
        finally { $in.Dispose() }
    } finally { $z.Dispose() }
}

$stage = Join-Path ([IO.Path]::GetTempPath()) ('nekoterm-unix-assets-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $stage | Out-Null
# Names this run may have put into -Dir. Recorded BEFORE each copy (none of them existed: checked above), and removed in
# `finally` unless the run got to the end: `catch` does not run on Ctrl+C, `finally` does.
$copied = [System.Collections.Generic.List[string]]::new()
$done = $false
try {
    Write-Host "`n== Download and check =="
    foreach ($w in $wanted) {
        $dist = Get-RunArtifact "dist-$($w.Os)-$($w.Arch)"
        $man = Get-RunArtifact "manifest-$($w.Os)-$($w.Arch)"
        $distZip = Join-Path $stage "dist-$($w.Os)-$($w.Arch).zip"
        $manZip = Join-Path $stage "manifest-$($w.Os)-$($w.Arch).zip"
        [void](& $HttpInvoker -Method GET -Url $dist.archive_download_url -OutFile $distZip)
        [void](& $HttpInvoker -Method GET -Url $man.archive_download_url -OutFile $manZip)
        $file = Join-Path $stage $w.Name
        $sums = Join-Path $stage "SHA256SUMS-$($w.Os)-$($w.Arch).txt"
        Expand-OneEntry $distZip $w.Name $file
        Expand-OneEntry $manZip (Split-Path -Leaf $sums) $sums
        $lines = @(Get-Content -LiteralPath $sums | Where-Object { $_.Trim() })
        if ($lines.Count -ne 1 -or $lines[0] -notmatch '^([0-9a-f]{64}) [ *](.+)$' -or $Matches[2] -cne $w.Name) { throw "$(Split-Path -Leaf $sums) is not one line '<sha256>  $($w.Name)'" }
        $want = $Matches[1]
        $have = Get-FileSha256 $file
        if ($have -cne $want) { throw "$($w.Name) has SHA-256 $have, but the run's manifest says $want" }
        Write-Host "$($w.Name): $((Get-Item -LiteralPath $file).Length) bytes, matches the run's manifest"
    }

    Write-Host "`n== Sign =="
    foreach ($w in $wanted) {
        $copied.Add($w.Name)
        $copied.Add("$($w.Name).minisig")
        Copy-Item -LiteralPath (Join-Path $stage $w.Name) -Destination $Dir
    }
    $signArgs = @{ Dir = $Dir; Version = $Version; Minisign = $Minisign; Arches = @(); MacOsArches = $MacOsArches; LinuxArches = $LinuxArches; KeyId = $KeyId; KeyFromStore = $true }
    if ($KeyStorePath) { $signArgs.StorePath = $KeyStorePath }
    & (Join-Path $RepoRoot 'scripts\ci\sign-release-assets.ps1') @signArgs
    & $verify -Dir $Dir -Version $Version -Minisign $Minisign -Arches $Arches -MacOsArches $MacOsArches -LinuxArches $LinuxArches -Backgrounds:$Backgrounds -KeyId $KeyId -PubKeyFile $pubFile
    $done = $true
    $extra = if ($AllowFinal) { ' -AllowFinal' } else { '' }
    Write-Host "`nAdded and signed $($wanted.Count) files in $Dir. Publish with:" -ForegroundColor Green
    Write-Host "  publish-github-release.ps1 -Dir `"$Dir`" -Version $Version -Arches $($Arches -join ',') -MacOsArches $($MacOsArches -join ',') -LinuxArches $($LinuxArches -join ',')$extra"
} finally {
    if (-not $done -and $copied.Count) {
        foreach ($n in $copied) { Remove-Item -LiteralPath (Join-Path $Dir $n) -Force -ErrorAction SilentlyContinue }
        Write-Host "removed the added files again; $Dir holds the Windows files only" -ForegroundColor Yellow
    }
    Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
}
