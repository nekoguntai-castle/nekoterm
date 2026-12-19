<#
.SYNOPSIS
  Add the Linux files of a release to a signed Windows upload folder and sign them with the same local key: x64 from the
  Forgejo release run of the tag, arm64 built here in a Docker container. Run it after release.ps1 -Sign and before
  publish-github-release.ps1.
.DESCRIPTION
  The tag push v<version> starts .forgejo/workflows/release.yml on Forgejo, which builds NekoTerm-<version>-linux-x64.tar.gz
  with scripts/linux/release-build.sh and keeps it as a run artifact (dist-linux-x64) with a SHA-256 manifest
  (manifest-linux-x64). It signs and publishes nothing. This script:
    - checks the folder first: exactly the signed Windows files, every signature verifies, and the commit record next to it
      (<Dir>.commit.txt) names the tag's commit (the same checks the publish scripts make);
    - for each arch in -LocalArches (default arm64): exports the tag's tree (git archive of the commit, line endings as in the
      repository) and runs scripts/linux/release-build.sh on it in a -DockerImage container (Docker Desktop on this ARM64
      machine runs linux/arm64 natively); the container sees only that export and an output folder;
    - for the other arches of -LinuxArches (default x64): finds the Forgejo run of release.yml for the tag (event push, commit =
      the tag's commit), waiting up to -WaitMinutes for it to finish; its job "build linux <arch>" must have succeeded; downloads
      the dist and manifest artifacts into a new temporary folder and takes from each zip only the one expected file name (any
      other entry stops the script);
    - checks every file against its manifest, copies it into -Dir, signs only the added files
      (scripts\ci\sign-release-assets.ps1 -KeyFromStore) and verifies the whole folder against packaging\minisign.pub.
  If anything fails after files were copied, they and their signatures are removed again, so -Dir is back to the Windows set.
  Nothing is changed on Forgejo. Where Forgejo is comes from the git remote (as for publish-forgejo-release.ps1); the token is
  read from FORGEJO_TOKEN and is never printed.
  Then publish with: publish-github-release.ps1 -Dir <Dir> -Version <version> -LinuxArches x64,arm64 -Forgejo
  A tag made before .forgejo/workflows/release.yml existed (v0.2.1 and older) has no Forgejo release run: this script waits and
  then stops. Such a release needs its Linux files some other way.
.PARAMETER Dir           Signed Windows upload folder from release.ps1 -Sign.
.PARAMETER Version       X.Y.Z-rc.N or X.Y.Z (with -AllowFinal).
.PARAMETER LinuxArches   The Linux files to add (default x64,arm64).
.PARAMETER LocalArches   Which of them to build here (default arm64); the rest come from the Forgejo run.
.PARAMETER DockerImage   Image for the local build, pinned by digest (Ubuntu 22.04: the binary must not need glibc newer than 2.35).
.PARAMETER CacheVolume   Docker volume for the toolchain, crate downloads and build folder between runs (default nekoterm-linux-release).
.PARAMETER NoBackgrounds The folder has no background pictures (a release made before they existed).
.PARAMETER WaitMinutes   How long to wait for the Forgejo run to appear and finish (default 120).
.PARAMETER HttpInvoker   Tests only: replaces the HTTP function (parameters Method, Url, Body, InFile, OutFile, Accept).
.PARAMETER LocalBuilder  Tests only: replaces the Docker build (parameters Arch, Commit, WorkDir, OutDir; writes the tarball and its manifest into OutDir).
.PARAMETER RemoteUrl, PubKeyFile, KeyId, KeyStorePath  Tests only.
#>
#requires -Version 7
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Dir,
    [Parameter(Mandatory)][string]$Version,
    [string[]]$Arches = @('arm64', 'x64'),
    [string[]]$LinuxArches = @('x64', 'arm64'),
    [string[]]$LocalArches = @('arm64'),
    [string]$DockerImage = 'ubuntu:22.04@sha256:f8094bc50f643efc04935a4bc01e4050c7e117cfaefc6653c8215aa876f7762f',
    [string]$CacheVolume = 'nekoterm-linux-release',
    [string]$Minisign = '',
    [string]$ExpectedCommit = '',
    [string]$PubKeyFile = '',
    [string]$KeyId = 'EA8BA53E8E3CAB99',
    [string]$KeyStorePath = '',
    [string]$Remote = 'origin',
    [string]$RemoteUrl = '',
    [string]$ForgejoHost = '',
    [int]$WaitMinutes = 120,
    [int]$PollSeconds = 30,
    [scriptblock]$HttpInvoker = $null,
    [scriptblock]$LocalBuilder = $null,
    [switch]$AllowFinal,
    [switch]$NoBackgrounds
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2.0
. (Join-Path $PSScriptRoot 'publish-lib.ps1')
$Arches = Split-ArchList $Arches '-Arches'
$LinuxArches = Split-ArchList $LinuxArches '-LinuxArches'
$LocalArches = Split-ArchList $LocalArches '-LocalArches'
$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$Tag = "v$Version"
$Workflow = 'release.yml'

Assert-VersionAllowed $Version ([bool]$AllowFinal)
if (-not $LinuxArches.Count) { throw 'nothing to add: -LinuxArches is empty' }
foreach ($a in $LocalArches) { if ($LinuxArches -notcontains $a) { throw "-LocalArches names $a, which -LinuxArches does not" } }
$Dir = (Resolve-Path -LiteralPath $Dir).Path
$Minisign = Resolve-Minisign $Minisign
$pubFile = if ($PubKeyFile) { (Resolve-Path -LiteralPath $PubKeyFile).Path } else { Join-Path $RepoRoot 'packaging\minisign.pub' }
$verify = Join-Path $RepoRoot 'scripts\ci\verify-release-assets.ps1'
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

$wanted = @(foreach ($a in $LinuxArches) {
        [pscustomobject]@{ Arch = $a; Name = (Get-ReleaseAssetNames $Version @() @() @($a)); Local = ($LocalArches -contains $a) }
    })
foreach ($w in $wanted) {
    foreach ($n in $w.Name, "$($w.Name).minisig") { if (Test-Path -LiteralPath (Join-Path $Dir $n)) { throw "$n is already in $Dir" } }
}
$remoteArches = @($wanted | Where-Object { -not $_.Local })
$localWanted = @($wanted | Where-Object { $_.Local })

if (-not $LocalBuilder) {
    $LocalBuilder = {
        param([string]$Arch, [string]$Commit, [string]$WorkDir, [string]$OutDir)
        # The commit's tree as stored (LF line endings: core.autocrlf would turn the shell scripts into CRLF).
        $src = Join-Path $WorkDir "src-$Arch.tar"
        & git -C $RepoRoot -c core.autocrlf=false archive --format=tar --output $src $Commit
        if ($LASTEXITCODE -ne 0) { throw "git archive $Commit failed" }
        $platform = if ($Arch -eq 'arm64') { 'linux/arm64' } else { 'linux/amd64' }
        # git archive gives every file the commit's time; touch them so cargo never takes the cached build folder's objects
        # for an older commit as up to date.
        $inner = "set -eu; rm -rf /src; mkdir /src; tar -xf /work/$(Split-Path -Leaf $src) -C /src; find /src -exec touch {} +; " +
        "CARGO_TARGET_DIR=/cache/target bash /src/scripts/linux/release-build.sh --arch $Arch --out-dir /work/$(Split-Path -Leaf $OutDir) --commit $Commit"
        $name = 'nekoterm-release-' + [guid]::NewGuid().ToString('N')
        # Only WorkDir (this build's export and output folder) is mounted: not the folder with the other downloaded files.
        $dockerArgs = @('run', '--rm', '--name', $name, '--platform', $platform,
            '-v', "${WorkDir}:/work", '-v', "${CacheVolume}-cargo:/root/.cargo", '-v', "${CacheVolume}-rustup:/root/.rustup", '-v', "${CacheVolume}-target:/cache",
            $DockerImage, 'bash', '-c', $inner)
        try {
            & docker @dockerArgs
            if ($LASTEXITCODE -ne 0) { throw "the local linux-$Arch build failed (docker exit $LASTEXITCODE)" }
        } finally {
            # Ctrl+C stops the docker client, not the container: remove it (no-op when --rm already did).
            & docker rm -f $name 2>&1 | Out-Null
        }
    }.GetNewClosure()
}

# One file and its one-line manifest: the line must name the file, and the file's SHA-256 must match it.
function Assert-Manifest([string]$File, [string]$Sums, [string]$Name, [string]$Where) {
    $lines = @(Get-Content -LiteralPath $Sums | Where-Object { $_.Trim() })
    if ($lines.Count -ne 1 -or $lines[0] -notmatch '^([0-9a-f]{64}) [ *](.+)$' -or $Matches[2] -cne $Name) { throw "$(Split-Path -Leaf $Sums) is not one line '<sha256>  $Name'" }
    $want = $Matches[1]
    $have = Get-FileSha256 $File
    if ($have -cne $want) { throw "$Name has SHA-256 $have, but the $Where manifest says $want" }
    $script:checked[$Name] = $have
    Write-Host "${Name}: $((Get-Item -LiteralPath $File).Length) bytes, matches the $Where manifest"
}
# What is inside a Linux tarball, read here before it is signed (the build checked it too, but on another machine): every entry
# under nekoterm-<version>-linux-<arch>/ (no absolute path, no ..), regular files and folders only; the nekoterm binary is a
# 64-bit little-endian ELF for the arch and holds no NEKOTERM_UPDATE_TEST_ string (the update test hooks); install-manifest.txt
# starts with the header, version and arch lines.
function Assert-LinuxTarball([string]$File, [string]$Arch, [string]$Version) {
    $top = "nekoterm-$Version-linux-$Arch/"
    $machine = @{ x64 = 0x3E; arm64 = 0xB7 }[$Arch]
    $fs = [IO.File]::OpenRead($File)
    try {
        $gz = [IO.Compression.GZipStream]::new($fs, [IO.Compression.CompressionMode]::Decompress)
        $tr = [Formats.Tar.TarReader]::new($gz)
        $bin = $null; $manifest = $null; $n = 0
        while ($null -ne ($e = $tr.GetNextEntry($true))) {
            $n++
            $p = $e.Name
            if (-not ($p -ceq $top.TrimEnd('/') -or $p -ceq $top -or $p.StartsWith($top, [StringComparison]::Ordinal)) -or $p -match '(^|/)\.\.(/|$)' -or $p.StartsWith('/')) { throw "$(Split-Path -Leaf $File) has an entry outside $top : $p" }
            if ($e.EntryType -notin @([Formats.Tar.TarEntryType]::RegularFile, [Formats.Tar.TarEntryType]::V7RegularFile, [Formats.Tar.TarEntryType]::Directory)) { throw "$(Split-Path -Leaf $File) has a $($e.EntryType) entry: $p" }
            if ($p -ceq "${top}nekoterm" -or $p -ceq "${top}install-manifest.txt") {
                $ms = [IO.MemoryStream]::new(); if ($e.DataStream) { $e.DataStream.CopyTo($ms) }
                if ($p.EndsWith('nekoterm')) { $bin = $ms.ToArray() } else { $manifest = [Text.Encoding]::UTF8.GetString($ms.ToArray()) }
            }
        }
    } finally { $fs.Dispose() }
    if (-not $bin) { throw "$(Split-Path -Leaf $File) has no ${top}nekoterm" }
    if ($bin.Length -lt 64 -or $bin[0] -ne 0x7F -or $bin[1] -ne 0x45 -or $bin[2] -ne 0x4C -or $bin[3] -ne 0x46 -or $bin[4] -ne 2 -or $bin[5] -ne 1 -or ($bin[18] + 256 * $bin[19]) -ne $machine) { throw "the nekoterm binary in $(Split-Path -Leaf $File) is not a 64-bit little-endian ELF for $Arch" }
    if ([Text.Encoding]::Latin1.GetString($bin).Contains('NEKOTERM_UPDATE_TEST_', [StringComparison]::Ordinal)) { throw "the nekoterm binary in $(Split-Path -Leaf $File) was built with the update test hooks" }
    $ml = @(if ($manifest) { $manifest -split "`n" | Select-Object -First 3 })
    if ($ml.Count -lt 3 -or $ml[0] -cne 'NekoTerm-linux-install-manifest 1' -or $ml[1] -cne "version=$Version" -or $ml[2] -cne "arch=$Arch") { throw "install-manifest.txt in $(Split-Path -Leaf $File) does not name version $Version and arch $Arch" }
    Write-Host "$(Split-Path -Leaf $File): $n entries under $top, ELF $Arch, no test hooks, manifest names $Version"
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

$script:checked = @{}
$stage = Join-Path ([IO.Path]::GetTempPath()) ('nekoterm-linux-assets-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $stage | Out-Null
# Names this run may have put into -Dir. Recorded BEFORE each copy (none of them existed: checked above), and removed in
# `finally` unless the run got to the end: `catch` does not run on Ctrl+C, `finally` does.
$copied = [System.Collections.Generic.List[string]]::new()
$done = $false
try {
    # ---- Forgejo run (x64) ----
    if ($remoteArches.Count) {
        $fj = Get-ForgejoRemoteFromGit $RepoRoot $Remote $RemoteUrl $ForgejoHost
        $RemoteUrl = $null
        if (-not $HttpInvoker) {
            $fjToken = Get-EnvSecret 'FORGEJO_TOKEN'
            if (-not $fjToken) { throw 'the environment variable FORGEJO_TOKEN is not set' }
            $HttpInvoker = New-HttpInvoker $fj.Base $fjToken
            $fjToken = $null
        }
        $api = "$($fj.Base)/api/v1/repos/$($fj.Owner)/$($fj.Repo)"
        Write-Host "`n== Forgejo release run for $Tag ($($fj.Owner)/$($fj.Repo)) =="
        $deadline = (Get-Date).AddMinutes($WaitMinutes)
        $finished = @('success', 'failure', 'cancelled', 'skipped')
        while ($true) {
            $runs = @((& $HttpInvoker -Method GET -Url "$api/actions/runs?event=push&workflow_id=$Workflow&head_sha=$ExpectedCommit&limit=50").workflow_runs)
            $mine = @($runs | Where-Object { $_.workflow_id -ceq $Workflow -and $_.event -ceq 'push' -and $_.commit_sha -ceq $ExpectedCommit } | Sort-Object { [long]$_.index_in_repo } -Descending)
            $run = if ($mine.Count) { $mine[0] } else { $null }
            if ($run -and $finished -ccontains $run.status) { break }
            if ((Get-Date) -ge $deadline) {
                if ($run) { throw "the Forgejo release run for $Tag ($($run.html_url)) has not finished after $WaitMinutes minutes (status $($run.status))" }
                throw "no Forgejo release run for $Tag at $ExpectedCommit after $WaitMinutes minutes (was the tag pushed to Forgejo?)"
            }
            $state = if ($run) { "run $($run.index_in_repo) is $($run.status)" } else { 'no run yet' }
            Write-Host "$state; checking again in $PollSeconds s"
            Start-Sleep -Seconds $PollSeconds
        }
        # Forgejo answers with a plain array of jobs; an object with a `jobs` list is accepted too.
        $jobsResp = @(& $HttpInvoker -Method GET -Url "$api/actions/runs/$($run.id)/jobs")
        $jobs = if ($jobsResp.Count -eq 1 -and $null -ne $jobsResp[0] -and $jobsResp[0].PSObject.Properties['jobs']) { @($jobsResp[0].jobs) } else { $jobsResp }
        foreach ($w in $remoteArches) {
            $n = "build linux $($w.Arch)"
            $j = @($jobs | Where-Object { $_.name -ceq $n })
            if ($j.Count -ne 1 -or $j[0].status -cne 'success') {
                $c = if ($j.Count -eq 1) { $j[0].status } else { "$($j.Count) jobs of that name" }
                throw "job '$n' of the Forgejo release run for $Tag did not succeed ($c): $($run.html_url)"
            }
        }
        Write-Host "run $($run.index_in_repo): the build of $(@($remoteArches | ForEach-Object Arch) -join ', ') succeeded: $($run.html_url)"
        $arts = @(& $HttpInvoker -Method GET -Url "$api/actions/runs/$($run.id)/artifacts")
        foreach ($w in $remoteArches) {
            foreach ($kind in 'dist', 'manifest') {
                $an = "$kind-linux-$($w.Arch)"
                $m = @($arts | Where-Object { $_.name -ceq $an -and -not $_.expired })
                if ($m.Count -eq 0 -and @($arts | Where-Object { $_.name -ceq $an }).Count) { throw "artifact $an of run $($run.index_in_repo) has expired (the release run keeps them 14 days; re-run it on Forgejo, then run this again)" }
                if ($m.Count -ne 1) { throw "run $($run.index_in_repo) has $($m.Count) artifacts named $an, expected 1" }
                if ([string]$m[0].run_id -cne [string]$run.id) { throw "artifact $an belongs to run $($m[0].run_id), not $($run.id)" }
                [void](& $HttpInvoker -Method GET -Url (Get-RebasedUrl $fj.Base $m[0].archive_download_url) -OutFile (Join-Path $stage "$an.zip") -Accept 'application/zip')
            }
            $file = Join-Path $stage $w.Name
            $sums = Join-Path $stage "SHA256SUMS-linux-$($w.Arch).txt"
            Expand-OneEntry (Join-Path $stage "dist-linux-$($w.Arch).zip") $w.Name $file
            Expand-OneEntry (Join-Path $stage "manifest-linux-$($w.Arch).zip") (Split-Path -Leaf $sums) $sums
            Assert-Manifest $file $sums $w.Name "Forgejo run's"
        }
    }

    # ---- local builds (arm64) ----
    if ($localWanted.Count) {
        Write-Host "`n== Local build of $(@($localWanted | ForEach-Object Arch) -join ', ') from $ExpectedCommit =="

        foreach ($w in $localWanted) {
            $wd = Join-Path $stage "local-$($w.Arch)"
            $out = Join-Path $wd 'out'
            New-Item -ItemType Directory -Path $out | Out-Null
            & $LocalBuilder -Arch $w.Arch -Commit $ExpectedCommit -WorkDir $wd -OutDir $out
            $file = Join-Path $out $w.Name
            $sums = Join-Path $out "SHA256SUMS-linux-$($w.Arch).txt"
            foreach ($f in $file, $sums) { if (-not (Test-Path -LiteralPath $f -PathType Leaf)) { throw "the local build did not write $(Split-Path -Leaf $f)" } }
            $extra = @(Get-ChildItem -LiteralPath $out -Force | Where-Object { $_.Name -cne $w.Name -and $_.Name -cne (Split-Path -Leaf $sums) })
            if ($extra.Count) { throw "the local build wrote more than expected: $(@($extra | ForEach-Object Name) -join ', ')" }
            Move-Item -LiteralPath $file -Destination (Join-Path $stage $w.Name)
            Assert-Manifest (Join-Path $stage $w.Name) $sums $w.Name 'local build'
        }
    }

    Write-Host "`n== Contents =="
    foreach ($w in $wanted) { Assert-LinuxTarball (Join-Path $stage $w.Name) $w.Arch $Version }

    Write-Host "`n== Sign =="
    foreach ($w in $wanted) {
        # The bytes signed are the bytes checked: nothing may have changed them since.
        if ((Get-FileSha256 (Join-Path $stage $w.Name)) -cne $script:checked[$w.Name]) { throw "$($w.Name) changed after it was checked" }
        $copied.Add($w.Name)
        $copied.Add("$($w.Name).minisig")
        Copy-Item -LiteralPath (Join-Path $stage $w.Name) -Destination $Dir
    }
    $signArgs = @{ Dir = $Dir; Version = $Version; Minisign = $Minisign; Arches = @(); LinuxArches = $LinuxArches; KeyId = $KeyId; KeyFromStore = $true }
    if ($KeyStorePath) { $signArgs.StorePath = $KeyStorePath }
    & (Join-Path $RepoRoot 'scripts\ci\sign-release-assets.ps1') @signArgs
    & $verify -Dir $Dir -Version $Version -Minisign $Minisign -Arches $Arches -LinuxArches $LinuxArches -Backgrounds:$Backgrounds -KeyId $KeyId -PubKeyFile $pubFile
    $done = $true
    $extra = if ($AllowFinal) { ' -AllowFinal' } else { '' }
    Write-Host "`nAdded and signed $($wanted.Count) files in $Dir. Publish with:" -ForegroundColor Green
    Write-Host "  publish-github-release.ps1 -Dir `"$Dir`" -Version $Version -Arches $($Arches -join ',') -LinuxArches $($LinuxArches -join ',') -Forgejo$extra"
} finally {
    if (-not $done -and $copied.Count) {
        foreach ($n in $copied) { Remove-Item -LiteralPath (Join-Path $Dir $n) -Force -ErrorAction SilentlyContinue }
        Write-Host "removed the added files again; $Dir holds the Windows files only" -ForegroundColor Yellow
    }
    Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
}
