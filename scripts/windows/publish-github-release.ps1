<#
.SYNOPSIS
  Publish a signed release folder to the GitHub mirror through the REST API, from this machine (for when GitHub Actions is
  not available). Make the folder with: release.ps1 -Arch all ... -Sign.
.DESCRIPTION
  Checks (nothing is changed on GitHub before all local checks pass):
    - the version is X.Y.Z-rc.N, or X.Y.Z with -AllowFinal (a final release needs the owner's go);
    - -Dir holds exactly the signed release files and every signature verifies with packaging\minisign.pub
      (scripts\ci\verify-release-assets.ps1);
    - the commit record next to -Dir (<Dir>.commit.txt, written by release.ps1 -Sign) names the tag's commit: the files were
      built from the tagged commit;
    - the tag v<version> exists locally (git rev-parse v<version>^{commit}) and on GitHub, and points at the same commit;
    - no release for the tag exists yet (published or draft).
  Then: creates a DRAFT release (a pre-release and not "latest" for -rc.N), uploads every file, downloads the files back from
  GitHub, checks that they are byte-identical to the local ones and that every signature verifies, and only then publishes.
  Any failure before that leaves the draft in place (never published) and says so.
  The token is read from the User environment variable GITHUB_TOKEN and is never printed. -DryRun makes no network call at
  all: it runs the local checks and prints what it would do.
.PARAMETER Dir       Signed upload folder (the 6 assets per architecture and their .minisig; no .sha256 files).
.PARAMETER NoBackgrounds  The folder has no background pictures (a release made before they existed). Without this switch the pictures (each with its signature) are required and checked
                      exactly; their ids come from assets/backgrounds of this checkout, so run the script from a checkout of the release tag.
.PARAMETER Version   X.Y.Z-rc.N or X.Y.Z.
.PARAMETER Notes     Release notes text. Default: the template in publish-lib.ps1 (Get-ReleaseNotesText).
.PARAMETER Repo      owner/name on GitHub.
.PARAMETER Arches    Windows architectures in -Dir.
.PARAMETER LinuxArches  Linux files in -Dir, added and signed by add-linux-release-assets.ps1 (normally -LinuxArches x64,arm64).
                      It, or -WindowsOnly, is required. Releases carry no macOS files any more (owner's decision, 2026-12-17).
.PARAMETER MacOsArches  macOS files in -Dir: only to publish again a release made when there were macOS builds.
.PARAMETER WindowsOnly  Publish the Windows files only (the release cannot get macOS or Linux files afterwards with this script).
.PARAMETER ExpectedCommit  Commit the tag must point at; default: git rev-parse v<version>^{commit} in this repository.
.PARAMETER PubKeyFile  Public key to verify with (default packaging/minisign.pub; tests only).
.PARAMETER KeyId     Expected key id (tests only).
.PARAMETER Forgejo   After a successful publish (or, with -DryRun, in the dry run), also run publish-forgejo-release.ps1 for the same
                      folder and version: the mirror on the owner's Forgejo. Without it nothing about this script changes. If the mirror
                      step fails, the GitHub release stays as published and this script exits non-zero. Before GitHub is touched (also in
                      -DryRun) it checks that FORGEJO_TOKEN is set and that the tag is on Forgejo at the expected commit (one read-only
                      request), so a mirror that cannot work stops the run first. -Remote, -ForgejoHost and -Repo (as the GitHub
                      repository) are passed on; -RemoteUrl and -HttpInvoker are for tests.
#>
#requires -Version 7
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Dir,
    [Parameter(Mandatory)][string]$Version,
    [string]$Notes = '',
    [string]$Repo = 'nekoguntai-castle/nekoterm',
    [string[]]$Arches = @('arm64', 'x64'),
    [string[]]$MacOsArches = @(),
    [string[]]$LinuxArches = @(),
    [string]$Minisign = '',
    [string]$ExpectedCommit = '',
    [string]$PubKeyFile = '',
    [string]$KeyId = 'EA8BA53E8E3CAB99',
    [switch]$AllowFinal,
    [switch]$NoBackgrounds,
    [switch]$WindowsOnly,
    [switch]$Forgejo,
    [string]$Remote = 'origin',
    [string]$RemoteUrl = '',
    [string]$ForgejoHost = '',
    [scriptblock]$HttpInvoker = $null,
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
# Releases carry Linux too (add-linux-release-assets.ps1). Publishing without them cannot be undone by adding them later
# (a release that exists is refused), so a Windows-only release has to be asked for.
if ($WindowsOnly -and ($MacOsArches.Count + $LinuxArches.Count)) { throw '-WindowsOnly together with -MacOsArches or -LinuxArches' }
if (-not $WindowsOnly -and -not ($MacOsArches.Count + $LinuxArches.Count)) { throw 'no Linux files named: run add-linux-release-assets.ps1 first and pass -LinuxArches x64,arm64, or pass -WindowsOnly for a Windows-only release' }
$isRc = -not (Test-FinalVersion $Version)
$makeLatest = Get-MakeLatest $isRc
$Dir = (Resolve-Path -LiteralPath $Dir).Path
$Minisign = Resolve-Minisign $Minisign
$pubFile = if ($PubKeyFile) { (Resolve-Path -LiteralPath $PubKeyFile).Path } else { Join-Path $RepoRoot 'packaging\minisign.pub' }
# The background pictures are part of the exact file set unless -NoBackgrounds (re-publishing a release made without them).
$Backgrounds = -not $NoBackgrounds

Write-Host '== Local checks =='
& (Join-Path $RepoRoot 'scripts\ci\verify-release-assets.ps1') -Dir $Dir -Version $Version -Minisign $Minisign -Arches $Arches -MacOsArches $MacOsArches -LinuxArches $LinuxArches -Backgrounds:$Backgrounds -KeyId $KeyId -PubKeyFile $pubFile
if (-not $ExpectedCommit) {
    $ExpectedCommit = (& git -C $RepoRoot rev-parse --verify --quiet "$Tag^{commit}" 2>$null | Select-Object -First 1)
    if ($LASTEXITCODE -ne 0 -or -not $ExpectedCommit) { throw "tag $Tag does not exist in this repository (git rev-parse $Tag^{commit})" }
}
if ($ExpectedCommit -notmatch '^[0-9a-f]{40}$') { throw "commit '$ExpectedCommit' is not a 40-digit hash" }
Write-Host "tag $Tag is commit $ExpectedCommit locally"
Assert-CommitRecord $Dir $ExpectedCommit
Write-Host "the files were built at that commit (record: $(Get-CommitRecordPath $Dir))"
if ($Forgejo) {
    Write-Host "`n== Forgejo preflight =="
    $fjInfo = Get-ForgejoRemoteFromGit $RepoRoot $Remote $RemoteUrl $ForgejoHost
    $fjTokenText = Get-EnvSecret 'FORGEJO_TOKEN'
    if (-not $HttpInvoker -and -not $fjTokenText) { throw 'with -Forgejo the environment variable FORGEJO_TOKEN must be set (checked now, before GitHub is touched)' }
    $pre = if ($HttpInvoker) { $HttpInvoker } else { New-HttpInvoker $fjInfo.Base $fjTokenText '' }
    try { Assert-ForgejoPreflight $fjInfo $pre $Tag $ExpectedCommit }
    catch { throw (Hide-Secret $_.Exception.Message @($fjTokenText)) }
    $fjTokenText = $null
    Write-Host "Forgejo is ready: tag $Tag is there at the same commit"
}
$forgejoArgs = @{ UploadDir = $Dir; Version = $Version; Minisign = $Minisign; Arches = $Arches; MacOsArches = $MacOsArches; LinuxArches = $LinuxArches; ExpectedCommit = $ExpectedCommit; PubKeyFile = $pubFile; KeyId = $KeyId; AllowFinal = [bool]$AllowFinal; NoBackgrounds = [bool]$NoBackgrounds; Remote = $Remote; GitHubRepo = $Repo }
if ($Notes) { $forgejoArgs.Notes = $Notes }
if ($RemoteUrl) { $forgejoArgs.RemoteUrl = $RemoteUrl }
if ($ForgejoHost) { $forgejoArgs.ForgejoHost = $ForgejoHost }
if ($HttpInvoker) { $forgejoArgs.HttpInvoker = $HttpInvoker }
$pubLine = Get-Content -LiteralPath $pubFile | Where-Object { $_.Trim() -match '^RW[A-Za-z0-9+/]{54}$' } | Select-Object -First 1
if (-not $Notes) { $Notes = Get-ReleaseNotesText $Version $pubLine.Trim() $Arches $MacOsArches $LinuxArches $Backgrounds }
$files = @(Get-ChildItem -LiteralPath $Dir -File | Sort-Object Name)

if ($DryRun) {
    Write-Host "`n== DRY RUN: no network call is made =="
    Write-Host "would check on ${Repo}: tag $Tag -> $ExpectedCommit, and that no release for $Tag exists"
    Write-Host "would create a draft '$Tag' titled 'NekoTerm $Version' (prerelease=$($isRc.ToString().ToLower()), make_latest=$makeLatest)"
    foreach ($f in $files) { Write-Host "would upload $($f.Name) ($($f.Length) bytes)" }
    Write-Host 'would download every asset back, compare it with the local file, verify all signatures, then publish'
    Write-Host "`nrelease notes:`n$Notes"
    if ($Forgejo) {
        Write-Host "`n== Forgejo mirror (dry run) =="
        & (Join-Path $PSScriptRoot 'publish-forgejo-release.ps1') @forgejoArgs -DryRun
        exit $LASTEXITCODE
    }
    exit 0
}

# ---- network ----
$tokenText = [Environment]::GetEnvironmentVariable('GITHUB_TOKEN', 'User')
if (-not $tokenText) { throw 'the User environment variable GITHUB_TOKEN is not set' }
$token = ConvertTo-SecureString $tokenText -AsPlainText -Force
$tokenText = $null
$api = "https://api.github.com/repos/$Repo"
function Invoke-Gh([string]$Method, [string]$Url, $Body = $null, [string]$InFile = '', [string]$OutFile = '', [string]$Accept = 'application/vnd.github+json') {
    $p = @{ Method = $Method; Uri = $Url; Authentication = 'Bearer'; Token = $token; Headers = @{ Accept = $Accept; 'X-GitHub-Api-Version' = '2022-11-28'; 'User-Agent' = 'nekoterm-release-script' } }
    if ($null -ne $Body) { $p.Body = ($Body | ConvertTo-Json -Depth 5); $p.ContentType = 'application/json' }
    if ($InFile) { $p.InFile = $InFile; $p.ContentType = 'application/octet-stream' }
    if ($OutFile) { $p.OutFile = $OutFile }
    Invoke-RestMethod @p
}

Write-Host "`n== GitHub checks ($Repo) =="
$remote = $null
try {
    $ref = Invoke-Gh GET "$api/git/ref/tags/$Tag"
    $remote = $ref.object.sha
    if ($ref.object.type -eq 'tag') { $remote = (Invoke-Gh GET "$api/git/tags/$($ref.object.sha)").object.sha }
} catch {
    if (Test-HttpNotFound $_.Exception) { $remote = $null } else { throw }
}
Assert-TagMatches $Tag $ExpectedCommit $remote
Write-Host "tag $Tag exists on GitHub at the same commit"
Assert-NoReleaseForTag { param($url) Invoke-Gh GET $url } $api $Tag
Write-Host "no release for $Tag yet"

Write-Host "`n== Draft =="
$draft = Invoke-Gh POST "$api/releases" @{ tag_name = $Tag; target_commitish = $ExpectedCommit; name = "NekoTerm $Version"; body = $Notes; draft = $true; prerelease = $isRc; make_latest = $makeLatest }
Write-Host "draft created (id $($draft.id)); it stays a draft until every check below passes"
$upload = ($draft.upload_url -replace '\{.*$', '')
try {
    foreach ($f in $files) {
        Write-Host "uploading $($f.Name)"
        [void](Invoke-Gh POST ($upload + '?name=' + [uri]::EscapeDataString($f.Name)) -InFile $f.FullName)
    }
    $back = Join-Path ([IO.Path]::GetTempPath()) ('nekoterm-roundtrip-' + [guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $back | Out-Null
    try {
        $assets = @((Invoke-Gh GET "$api/releases/$($draft.id)").assets)
        if ($assets.Count -ne $files.Count) { throw "GitHub lists $($assets.Count) assets, expected $($files.Count)" }
        foreach ($a in $assets) {
            [void](Invoke-Gh GET "$api/releases/assets/$($a.id)" -OutFile (Join-Path $back $a.name) -Accept 'application/octet-stream')
            $local = Join-Path $Dir $a.name
            if (-not (Test-Path -LiteralPath $local)) { throw "GitHub has an unexpected asset $($a.name)" }
            if ((Get-FileHash -LiteralPath $local -Algorithm SHA256).Hash -ne (Get-FileHash -LiteralPath (Join-Path $back $a.name) -Algorithm SHA256).Hash) { throw "$($a.name) differs after the round trip" }
        }
        & (Join-Path $RepoRoot 'scripts\ci\verify-release-assets.ps1') -Dir $back -Version $Version -Minisign $Minisign -Arches $Arches -MacOsArches $MacOsArches -LinuxArches $LinuxArches -Backgrounds:$Backgrounds -KeyId $KeyId -PubKeyFile $pubFile
    } finally { Remove-Item -LiteralPath $back -Recurse -Force -ErrorAction SilentlyContinue }

    Write-Host "`n== Publish =="
    $final = Invoke-Gh PATCH "$api/releases/$($draft.id)" @{ draft = $false; prerelease = $isRc; make_latest = $makeLatest }
    Write-Host "published: $($final.html_url)"
} catch {
    Write-Host "FAILED: $($_.Exception.Message)" -ForegroundColor Red
    Write-Host "The release $Tag is still a DRAFT (id $($draft.id)) and was not published. Look at it on GitHub, delete it, and run this again." -ForegroundColor Yellow
    exit 1
}
if ($Forgejo) {
    Write-Host "`n== Forgejo mirror =="
    if (-not (Invoke-ForgejoMirror (Join-Path $PSScriptRoot 'publish-forgejo-release.ps1') $forgejoArgs @((Get-EnvSecret 'FORGEJO_TOKEN')))) { exit 1 }
}
exit 0
