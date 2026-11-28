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
