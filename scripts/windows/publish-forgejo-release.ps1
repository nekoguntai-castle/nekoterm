<#
.SYNOPSIS
  Mirror a published GitHub release to the owner's Forgejo: the same tag, the same files, the same name and notes. GitHub stays
  the release the updater reads; this is the second copy. Run it after publish-github-release.ps1 (or let that script run it:
  publish-github-release.ps1 -Forgejo).
.DESCRIPTION
  Where Forgejo is comes from `git remote get-url <Remote>` (credentials in the URL are dropped; no host name is written in this
  repository). The token is read from the environment variable FORGEJO_TOKEN (process, then User), is sent only as an
  Authorization header to that host, and is never printed, put in a URL or on a command line.

  Checks (nothing changes on Forgejo before they pass):
    - the version is X.Y.Z-rc.N, or X.Y.Z with -AllowFinal (the same guard as the GitHub script);
    - from a folder (-UploadDir): the folder holds exactly the signed release files and every signature verifies, and the commit
      record next to it (<UploadDir>.commit.txt) names the tag's commit;
    - with -FromGitHub: the GitHub release for the tag is published; its assets are downloaded to a temporary folder and used
      (name and notes are the GitHub release's); each download is compared with the SHA-256 digest GitHub's API gives, when it
      gives one;
    - the tag exists on Forgejo (it has to be pushed there first), and from a folder it points at the same commit as the record;
    - no release for the tag exists on Forgejo, unless -ReplaceMissingAssets.
  Then: creates a DRAFT release, uploads every file, downloads each back and compares its SHA-256 with the local file, and only
  then publishes (prerelease=true for -rc.N). On any failure the draft is left as it is, nothing is published and the exit code
  is 1. -DryRun makes no network call: it runs the local checks and prints the plan.
.PARAMETER UploadDir  Signed upload folder (as for publish-github-release.ps1 -Dir). Not used with -FromGitHub.
.PARAMETER NoBackgrounds  The folder has no background pictures (a release made before they existed). Without this switch the pictures (each with its signature) are required and checked
                      exactly; their ids come from assets/backgrounds of this checkout, so run the script from a checkout of the release tag.
.PARAMETER Version    X.Y.Z-rc.N or X.Y.Z.
.PARAMETER FromGitHub Use the assets, name and notes of the published GitHub release (to backfill a release that GitHub already has).
.PARAMETER ReplaceMissingAssets  A Forgejo release for the tag may exist: upload only the assets it lacks. An existing asset is never
                      replaced; one whose content differs from the local file stops the run. A draft is published at the end; a
                      published release is left published.
.PARAMETER Remote     Git remote that names the Forgejo repository (default origin). An ssh remote maps to https on the same host name.
.PARAMETER ForgejoHost  Optional pin (default: the FORGEJO_URL environment variable): the remote's host must be this host (or https URL).
                      GitHub's own hosts are always refused as the Forgejo host.
.PARAMETER HttpInvoker  Tests only: replaces the HTTP function (parameters Method, Url, Body, InFile, OutFile, Accept).
.PARAMETER RemoteUrl  Tests only: used instead of `git remote get-url`.
#>
#requires -Version 7
[CmdletBinding()]
param(
    [Alias('Dir')][string]$UploadDir = '',
    [Parameter(Mandatory)][string]$Version,
    [string]$Notes = '',
    [string]$GitHubRepo = 'nekoguntai-castle/nekoterm',
    [string[]]$Arches = @('arm64', 'x64'),
    # macOS and Linux files of the release (as for publish-github-release.ps1); default none.
    [string[]]$MacOsArches = @(),
    [string[]]$LinuxArches = @(),
    [string]$Minisign = '',
    [string]$ExpectedCommit = '',
    [string]$PubKeyFile = '',
    [string]$KeyId = 'EA8BA53E8E3CAB99',
    [string]$Remote = 'origin',
    [string]$RemoteUrl = '',
    [string]$ForgejoHost = '',
    [scriptblock]$HttpInvoker = $null,
    [switch]$FromGitHub,
    [switch]$ReplaceMissingAssets,
    [switch]$AllowFinal,
    [switch]$NoBackgrounds,
    [switch]$DryRun
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2.0
. (Join-Path $PSScriptRoot 'publish-lib.ps1')
$Arches = Split-ArchList $Arches '-Arches'
$MacOsArches = Split-ArchList $MacOsArches '-MacOsArches'
$LinuxArches = Split-ArchList $LinuxArches '-LinuxArches'
$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$Tag = "v$Version"

Assert-VersionAllowed $Version ([bool]$AllowFinal)
$isRc = -not (Test-FinalVersion $Version)
$rcText = $isRc.ToString().ToLower()
if ($FromGitHub -and $Notes) { throw '-Notes cannot be used with -FromGitHub: the notes are the GitHub release''s' }

# ---- where Forgejo is: from the git remote, credentials dropped ----
$fj = Get-ForgejoRemoteFromGit $RepoRoot $Remote $RemoteUrl $ForgejoHost
$RemoteUrl = $null
Write-Host "Forgejo repository: $($fj.Base)/$($fj.Owner)/$($fj.Repo)"

# ---- local checks (folder mode) ----
$files = @()
$ReleaseName = "NekoTerm $Version"
if ($FromGitHub) {
    if ($UploadDir) { throw '-UploadDir and -FromGitHub exclude each other: -FromGitHub takes the files from the GitHub release' }
    $ExpectedCommit = ''
    $Minisign = Resolve-Minisign $Minisign
    $pubFile = if ($PubKeyFile) { (Resolve-Path -LiteralPath $PubKeyFile).Path } else { Join-Path $RepoRoot 'packaging\minisign.pub' }
} else {
    if (-not $UploadDir) { throw 'give -UploadDir (the signed folder), or -FromGitHub' }
    $UploadDir = (Resolve-Path -LiteralPath $UploadDir).Path
    $Minisign = Resolve-Minisign $Minisign
    $pubFile = if ($PubKeyFile) { (Resolve-Path -LiteralPath $PubKeyFile).Path } else { Join-Path $RepoRoot 'packaging\minisign.pub' }
    # The background pictures are part of the exact file set unless -NoBackgrounds (re-publishing a release made without them).
    $Backgrounds = -not $NoBackgrounds
    Write-Host '== Local checks =='
    & (Join-Path $RepoRoot 'scripts\ci\verify-release-assets.ps1') -Dir $UploadDir -Version $Version -Minisign $Minisign -Arches $Arches -MacOsArches $MacOsArches -LinuxArches $LinuxArches -Backgrounds:$Backgrounds -KeyId $KeyId -PubKeyFile $pubFile
    if (-not $ExpectedCommit) {
        $ExpectedCommit = (& git -C $RepoRoot rev-parse --verify --quiet "$Tag^{commit}" 2>$null | Select-Object -First 1)
        if ($LASTEXITCODE -ne 0 -or -not $ExpectedCommit) { throw "tag $Tag does not exist in this repository (git rev-parse $Tag^{commit})" }
    }
    if ($ExpectedCommit -notmatch '^[0-9a-f]{40}$') { throw "commit '$ExpectedCommit' is not a 40-digit hash" }
    Assert-CommitRecord $UploadDir $ExpectedCommit
    Write-Host "the files were built at commit $ExpectedCommit (record: $(Get-CommitRecordPath $UploadDir))"
    $pubLine = Get-Content -LiteralPath $pubFile | Where-Object { $_.Trim() -match '^RW[A-Za-z0-9+/]{54}$' } | Select-Object -First 1
    if (-not $Notes) { $Notes = Get-ReleaseNotesText $Version $pubLine.Trim() $Arches $MacOsArches $LinuxArches $Backgrounds }
    $files = @(Get-ChildItem -LiteralPath $UploadDir -File | Sort-Object Name)
}

if ($DryRun) {
    Write-Host "`n== DRY RUN: no network call is made =="
    $atCommit = if ($ExpectedCommit) { " at $ExpectedCommit" } else { '' }
    $replaceNote = if ($ReplaceMissingAssets) { ' (-ReplaceMissingAssets: an existing one gets only its missing assets)' } else { '' }
    Write-Host "would check on $($fj.Owner)/$($fj.Repo) (Forgejo): tag $Tag exists$atCommit, and that no release for $Tag exists$replaceNote"
    if ($FromGitHub) {
        Write-Host "would read the published GitHub release of $Tag in $GitHubRepo and download its assets to a temporary folder (checked against GitHub's digests when it gives them)"
        Write-Host "would create a draft '$Tag' with that release's name and notes (prerelease=$rcText)"
    } else {
        Write-Host "would create a draft '$Tag' titled '$ReleaseName' (prerelease=$rcText)"
        foreach ($f in $files) { Write-Host "would upload $($f.Name) ($($f.Length) bytes)" }
    }
    Write-Host 'would download every asset back, compare its SHA-256 with the local file, then publish'
    if (-not $FromGitHub) { Write-Host "`nrelease notes:`n$Notes" }
    exit 0
}

# ---- network ----
$fjToken = Get-EnvSecret 'FORGEJO_TOKEN'
$ghToken = Get-EnvSecret 'GITHUB_TOKEN'
if (-not $HttpInvoker -and -not $fjToken) { throw 'the environment variable FORGEJO_TOKEN is not set' }
$secrets = @($fjToken, $ghToken)
$http = if ($HttpInvoker) { $HttpInvoker } else { New-HttpInvoker $fj.Base $fjToken $ghToken }
$fjToken = $null; $ghToken = $null
$api = $fj.Api
$ghApi = "https://api.github.com/repos/$GitHubRepo"
$getJson = { param($u) & $http -Method GET -Url $u }.GetNewClosure()
# Everything from a server is printed through this: secrets hidden, control and ANSI characters removed.
function Safe([string]$t) { Hide-Secret $t $secrets }
$stage = Join-Path ([IO.Path]::GetTempPath()) ('nekoterm-forgejo-' + [guid]::NewGuid().ToString('N'))
$back = Join-Path $stage 'back'
$draftId = $null
$releaseId = $null
$failure = $null
try {
    New-Item -ItemType Directory -Path $back -Force | Out-Null

    # The GitHub release to copy from.
    $ghAssets = @()
    if ($FromGitHub) {
        Write-Host "`n== GitHub release ($GitHubRepo) =="
        $gh = & $getJson "$ghApi/releases/tags/$Tag"
        if (-not $gh -or $gh.tag_name -cne $Tag) { throw "GitHub has no release for $Tag" }
        if ($gh.draft) { throw "the GitHub release for $Tag is still a draft; publish it first" }
        $ReleaseName = [string]$gh.name
        $Notes = [string]$gh.body
        $ghAssets = @($gh.assets)
        if ($ghAssets.Count -eq 0) { throw "the GitHub release for $Tag has no assets" }
    }

    Write-Host "`n== Forgejo checks =="
    $remoteCommit = $null
    try { $remoteCommit = (& $getJson "$api/tags/$([uri]::EscapeDataString($Tag))").commit.sha }
    catch { if (Test-HttpNotFound $_.Exception) { $remoteCommit = $null } else { throw } }
    if ($FromGitHub) {
        if (-not $remoteCommit) { throw "tag $Tag does not exist on Forgejo yet (push it there first)" }
        Write-Host "tag $Tag exists on Forgejo at $remoteCommit"
        $ExpectedCommit = $remoteCommit
        $ghRef = & $getJson "$ghApi/git/ref/tags/$([uri]::EscapeDataString($Tag))"
        $ghCommit = [string]$ghRef.object.sha
        if ($ghRef.object.type -eq 'tag') { $ghCommit = [string](& $getJson "$ghApi/git/tags/$ghCommit").object.sha }
        if ($ghCommit -cne $remoteCommit) { throw "tag $Tag points at $ghCommit on GitHub but at $remoteCommit on Forgejo; the two differ, so the files may not belong to the Forgejo tag" }
        Write-Host 'the GitHub tag is at the same commit'
    } else {
        Assert-TagMatches $Tag $ExpectedCommit $remoteCommit 'Forgejo'
        Write-Host "tag $Tag exists on Forgejo at the same commit"
    }
    $existing = Find-ReleaseForTag $getJson $api $Tag
    if ($existing -and -not $ReplaceMissingAssets) { Assert-NoExistingRelease @($existing) $Tag 'Forgejo' }
    if ($existing) { Write-Host "a Forgejo release for $Tag exists (id $($existing.id)): only missing assets are uploaded" }
    else { Write-Host "no release for $Tag on Forgejo yet" }

    # The files: downloaded from GitHub, or the folder's.
    if ($FromGitHub) {
        Write-Host "`n== Downloading the GitHub assets =="
        $dl = Join-Path $stage 'github'
        New-Item -ItemType Directory -Path $dl | Out-Null
        foreach ($a in $ghAssets) {
            $n = [string]$a.name
            if (-not $n -or $n -ne (Split-Path -Leaf $n) -or $n -in @('.', '..') -or $n -match '[\x00-\x1f\x7f-\x9f]') { throw 'the GitHub release has an asset with an unsafe name' }
            $target = Join-Path $dl $n
            [void](& $http -Method GET -Url "$ghApi/releases/assets/$($a.id)" -OutFile $target -Accept 'application/octet-stream')
            if (-not (Test-Path -LiteralPath $target -PathType Leaf)) { throw "$n was not downloaded from GitHub" }
            $digest = if ($a.PSObject.Properties['digest']) { [string]$a.digest } else { '' }
            if ($digest -match '^sha256:([0-9a-fA-F]{64})$') {
                if ((Get-FileSha256 $target) -ne $Matches[1].ToLowerInvariant()) { throw "$n does not match the SHA-256 digest that GitHub gives" }
                Write-Host "downloaded $(Safe $n) (matches GitHub's digest)"
            } else { Write-Host "downloaded $(Safe $n) (GitHub gave no SHA-256 digest; mirrored as it is)" }
        }
        $files = @(Get-ChildItem -LiteralPath $dl -File | Sort-Object Name)
        # The expected release files (assets and signatures) are verified like a folder release; any other asset is mirrored as it is.
        # A GitHub release may carry macOS and Linux files too: without -MacOsArches/-LinuxArches, take those it has, so they are
        # signature-checked like the Windows files instead of being mirrored as extra assets.
        if (-not ($MacOsArches.Count + $LinuxArches.Count)) {
            $ghNames = @($files | ForEach-Object Name)
            $MacOsArches = @(@('arm64', 'x64') | Where-Object { $ghNames -ccontains "NekoTerm-$Version-macos-$_.dmg" })
            $LinuxArches = @(@('x64', 'arm64') | Where-Object { $ghNames -ccontains "NekoTerm-$Version-linux-$_.tar.gz" })
        }
        $expect = @(Get-ReleaseAssetNames $Version $Arches $MacOsArches $LinuxArches)
        $ghNames = @($files | ForEach-Object Name)
        $Backgrounds = -not $NoBackgrounds
        if ($Backgrounds) { $expect += @(Get-BackgroundAssetNames $Version) }
        $expect = $expect + @($expect | ForEach-Object { "$_.minisig" })
        $vd = Join-Path $stage 'verify'
        New-Item -ItemType Directory -Path $vd | Out-Null
        foreach ($f in $files) { if ($expect -ccontains $f.Name) { Copy-Item -LiteralPath $f.FullName -Destination $vd } }
        & (Join-Path $RepoRoot 'scripts\ci\verify-release-assets.ps1') -Dir $vd -Version $Version -Minisign $Minisign -Arches $Arches -MacOsArches $MacOsArches -LinuxArches $LinuxArches -Backgrounds:$Backgrounds -KeyId $KeyId -PubKeyFile $pubFile
        foreach ($f in $files) { if ($expect -cnotcontains $f.Name) { Write-Host "note: $(Safe $f.Name) is not a standard release file; mirrored without a signature check" } }
    }
    $want = @{}
    foreach ($f in $files) { $want[$f.Name] = Get-FileSha256 $f.FullName }

    # Download an asset of a Forgejo release back and return the SHA-256 of what came back.
    # Keep this as a script-scoped function (not .GetNewClosure()) so dot-sourced helpers
    # from publish-lib.ps1 (Get-RebasedUrl, Test-HttpNotFound, Get-FileSha256) still resolve
    # when publish-forgejo-release.ps1 is invoked inside a child scope.
    function Get-RemoteAssetSha256($Asset, $Rid) {
        # The path the server gives, on this script's own base (ROOT_URL may differ in case or port); on a 404 the asset endpoint.
        $u = Get-RebasedUrl $fj.Base ([string]$Asset.browser_download_url)
        $o = Join-Path $back ([guid]::NewGuid().ToString('N'))
        try { [void](& $http -Method GET -Url $u -OutFile $o -Accept 'application/octet-stream') }
        catch {
            if (-not (Test-HttpNotFound $_.Exception)) { throw }
            [void](& $http -Method GET -Url "$api/releases/$Rid/assets/$($Asset.id)" -OutFile $o -Accept 'application/octet-stream')
        }
        if (-not (Test-Path -LiteralPath $o -PathType Leaf)) { throw "$($Asset.name) was not downloaded from Forgejo" }
        $h = Get-FileSha256 $o
        Remove-Item -LiteralPath $o -Force
        $h
    }

    # An existing release: an asset that is there must be the same file; only the missing ones are uploaded.
    $have = @{}
    if ($existing) {
        $releaseId = $existing.id
        $isDraft = [bool]$existing.draft
        foreach ($a in @((& $getJson "$api/releases/$releaseId").assets)) { $have[[string]$a.name] = $a }
        foreach ($f in $files) {
            if ($have.ContainsKey($f.Name)) {
                if ((Get-RemoteAssetSha256 $have[$f.Name] $releaseId) -ne $want[$f.Name]) { throw "the asset $($f.Name) on Forgejo differs from the local file; it is never overwritten (delete it there first if it is wrong)" }
                Write-Host "$(Safe $f.Name) is already there and identical"
            }
        }
        foreach ($n in $have.Keys) { if (-not $want.ContainsKey($n)) { Write-Host "note: Forgejo has the extra asset $(Safe $n); left alone" } }
    } else {
        Write-Host "`n== Draft =="
        $draft = & $http -Method POST -Url "$api/releases" -Body @{ tag_name = $Tag; target_commitish = $ExpectedCommit; name = $ReleaseName; body = $Notes; draft = $true; prerelease = $isRc }
        $releaseId = $draft.id
        $draftId = $releaseId
        $isDraft = $true
        Write-Host "draft created (id $releaseId); it stays a draft until every check below passes"
    }

    foreach ($f in $files) {
        if ($have.ContainsKey($f.Name)) { continue }
        Write-Host "uploading $(Safe $f.Name)"
        [void](& $http -Method POST -Url ("$api/releases/$releaseId/assets?name=" + [uri]::EscapeDataString($f.Name)) -InFile $f.FullName)
    }

    Write-Host "`n== Checking what Forgejo holds =="
    $assets = @((& $getJson "$api/releases/$releaseId").assets)
    $seen = @{}
    foreach ($a in $assets) {
        $n = [string]$a.name
        if (-not $want.ContainsKey($n)) { if ($existing) { continue }; throw "Forgejo has an unexpected asset $n" }
        if ($seen.ContainsKey($n)) { throw "Forgejo lists $n twice" }
        $seen[$n] = $true
        if ((Get-RemoteAssetSha256 $a $releaseId) -ne $want[$n]) { throw "$n differs from the local file after the upload (SHA-256 mismatch)" }
        Write-Host "$(Safe $n) verified (SHA-256 $($want[$n].Substring(0, 12))...)"
    }
    foreach ($n in $want.Keys) { if (-not $seen.ContainsKey($n)) { throw "Forgejo does not list $n after the upload" } }

    if ($isDraft) {
        Write-Host "`n== Publish =="
        $final = & $http -Method PATCH -Url "$api/releases/$releaseId" -Body @{ draft = $false; prerelease = $isRc }
        $draftId = $null
        Write-Host "published on Forgejo: $(Safe ([string]$final.html_url))"
    } else { Write-Host "`nThe Forgejo release for $Tag was already published; its missing assets are added and verified." }
} catch {
    $failure = Hide-Secret $_.Exception.Message $secrets
} finally {
    Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
}
if ($failure) {
    Write-Host "FAILED: $failure" -ForegroundColor Red
    if ($draftId) { Write-Host "The Forgejo release $Tag is still a DRAFT (id $draftId) and was not published. Look at it on Forgejo, delete it, and run this again." -ForegroundColor Yellow }
    elseif ($releaseId) { Write-Host "The Forgejo release $Tag (id $releaseId) was left as it is." -ForegroundColor Yellow }
    exit 1
}
exit 0
