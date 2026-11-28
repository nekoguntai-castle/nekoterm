# Pure helpers of publish-github-release.ps1 (no network calls here); dot-sourced by it and by test-local-signing.ps1.
. (Join-Path $PSScriptRoot '..\ci\release-assets.ps1')

function Test-FinalVersion([string]$Version) { $Version -match '^[0-9]+\.[0-9]+\.[0-9]+$' }

# A final release needs the owner's go, which is given by -AllowFinal.
function Assert-VersionAllowed([string]$Version, [bool]$AllowFinal) {
    if ($Version -notmatch $ReleaseVersionPattern) { throw "version '$Version' is not X.Y.Z or X.Y.Z-rc.N" }
    if ((Test-FinalVersion $Version) -and -not $AllowFinal) { throw "$Version is a final version: a final release needs the owner's go. Add -AllowFinal once he has given it." }
}

# $Releases: the releases of the repository (objects with tag_name and draft). A published one for the tag stops us; a
# draft for the tag also does (resuming a half-uploaded draft is not done automatically: delete it on GitHub first).
function Assert-NoExistingRelease([object[]]$Releases, [string]$Tag) {
    foreach ($r in @($Releases)) {
        if ($r.tag_name -ceq $Tag) {
            if ($r.draft) { throw "a draft release for $Tag already exists. Check it on GitHub and delete it, then run this again." }
            throw "a release for $Tag is already published. A published release is never replaced (clients may already have its files); release the next version."
        }
    }
}

function Assert-TagMatches([string]$Tag, [string]$LocalCommit, [string]$RemoteCommit) {
    if (-not $RemoteCommit) { throw "tag $Tag does not exist on GitHub yet (the Forgejo mirror has to copy it first)" }
    if ($RemoteCommit -cne $LocalCommit) { throw "tag $Tag points at $RemoteCommit on GitHub but at $LocalCommit locally" }
}

# The release notes text. Edit this template to change what every release says.
function Get-ReleaseNotesText([string]$Version, [string]$PubKeyLine) {
    $nl = "`n"
    $names = (@(Get-ReleaseAssetNames $Version @('arm64', 'x64')) | ForEach-Object { "- ``$_``" }) -join $nl
    $fence = '```'
    $lines = @("NekoTerm $Version for Windows.", '')
    if (-not (Test-FinalVersion $Version)) { $lines += @('This is a release candidate: a test build, not for general use.', '') }
    $lines += @(
        'Files: a zip, a setup installer and a single-file portable exe, each for Windows ARM64 and for Windows x64. Every file has a matching `.minisig` signature.',
        '',
        $names,
        '',
        'Check a download with minisign (https://jedisct1.github.io/minisign/); the public key id is EA8BA53E8E3CAB99:',
        '',
        $fence,
        "minisign -Vm <file> -P $PubKeyLine",
        $fence,
        '',
        "The printed trusted comment must read ``file:<file name> version:$Version``. The signature covers the file; there are no separate checksum files. The programs are not Authenticode-signed, so SmartScreen may warn. NekoTerm's in-app update check verifies these signatures itself."
    )
    ($lines -join $nl) + $nl
}

# make_latest for the GitHub API: never for a candidate; a final release goes by the usual rule (date and version order).
function Get-MakeLatest([bool]$IsRc) { if ($IsRc) { 'false' } else { 'legacy' } }

# True when an exception from Invoke-RestMethod / HttpClient is an HTTP 404.
function Test-HttpNotFound([Exception]$E) {
    $code = $null
    if ($E.PSObject.Properties['Response'] -and $E.Response -and $E.Response.PSObject.Properties['StatusCode']) { $code = [int]$E.Response.StatusCode }
    elseif ($E.PSObject.Properties['StatusCode'] -and $null -ne $E.StatusCode) { $code = [int]$E.StatusCode }
    $code -eq 404
}

# $Get: a script block taking a URL and returning the parsed JSON. The first 100 releases are listed (this also finds a draft,
# which the tag lookup does not return), and the tag is looked up by name too, so more than 100 releases cannot hide one.
function Assert-NoReleaseForTag([scriptblock]$Get, [string]$Api, [string]$Tag) {
    Assert-NoExistingRelease @(& $Get "$Api/releases?per_page=100") $Tag
    try { $one = & $Get "$Api/releases/tags/$Tag" }
    catch { if (Test-HttpNotFound $_.Exception) { return }; throw }
    if ($one -and $one.tag_name -ceq $Tag) { Assert-NoExistingRelease @($one) $Tag }
}

# The built files must come from the tagged commit: no uncommitted changes (untracked files under -ExcludePath, such as the
# output folder, do not count) and HEAD is exactly the commit of tag v<Version>. Returns that commit.
function Assert-BuildMatchesTag([string]$RepoRoot, [string]$Version, [string[]]$ExcludePath = @()) {
    $tag = "v$Version"
    $tagCommit = @(& git -C $RepoRoot rev-parse --verify --quiet "$tag^{commit}" 2>$null)[0]
    if ($LASTEXITCODE -ne 0 -or -not $tagCommit) { throw "tag $tag does not exist in this repository (git rev-parse $tag^{commit}); create the tag on the commit to release first" }
    $head = @(& git -C $RepoRoot rev-parse --verify HEAD 2>$null)[0]
    if ($LASTEXITCODE -ne 0 -or -not $head) { throw 'cannot read HEAD of this repository' }
    $spec = @('.') + @($ExcludePath | ForEach-Object { ':(exclude)' + ($_ -replace '\\', '/') })
    $dirty = @(& git -C $RepoRoot status --porcelain -- @spec 2>&1)
    if ($LASTEXITCODE -ne 0) { throw "git status failed: $($dirty -join ' ')" }
    if ($dirty.Count) { throw "the working tree has uncommitted changes ($($dirty.Count) entries, first: $($dirty[0])); a release is built from the tagged commit only" }
    if ($head -cne $tagCommit) { throw "HEAD $head is not the commit of tag $tag ($tagCommit); check out the tag before building" }
    $head
}

# The commit the files in -Dir were built at is recorded next to the folder (not inside it: the folder holds exactly the assets).
function Get-CommitRecordPath([string]$Dir) { $Dir.TrimEnd('\', '/') + '.commit.txt' }

function Assert-CommitRecord([string]$Dir, [string]$TagCommit) {
    $p = Get-CommitRecordPath $Dir
    if (-not (Test-Path -LiteralPath $p -PathType Leaf)) { throw "no commit record at ${p}: it is written by release.ps1 -Sign next to the folder, and says which commit the files were built at. Without it nothing ties these files to the tag." }
    $c = (Get-Content -LiteralPath $p -Raw).Trim()
    if ($c -notmatch '^[0-9a-f]{40}$') { throw "the commit record $p does not hold a 40-digit commit hash" }
    if ($c -cne $TagCommit) { throw "the files in $Dir were built at $c but the tag points at $TagCommit; build again from the tagged commit" }
}
