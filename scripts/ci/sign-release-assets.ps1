<#
.SYNOPSIS
  Sign every release asset in -Dir with minisign. One <asset>.minisig per asset, trusted comment
  "file:<asset name> version:<X.Y.Z or X.Y.Z-rc.N>".
.DESCRIPTION
  Where the secret key comes from (exactly one):
    - CI (default): the environment variable NEKOTERM_RELEASE_SIGNING_KEY (the contents of the minisign secret key file).
    - -KeyFromStore (local use on the owner's Windows machine): the DPAPI blob written by
      scripts\windows\store-release-key.ps1 (-StorePath, default %LOCALAPPDATA%\NekoTerm-release\signing-key.dpapi),
      decrypted for the current user only.
    - -Throwaway: a one-time key made here (dry run), never the release key.
  The key is written to a new owner-only file ($RUNNER_TEMP\release-signing.key, or -KeyFile, or for -KeyFromStore a random
  file in the temp folder; its ACL is set to the current user before any content goes in), checked for shape without printing
  it, used, and removed in the finally block. A path that already exists is refused (never truncated or deleted); only a file
  this run created is removed. Byte arrays that held the key are zeroed after use. A later always-run workflow
  step removes the CI file again in case this process was killed.
  The key may be unencrypted (minisign -G -W) or encrypted with an EMPTY password (minisign -G, Enter twice). minisign gets the
  empty password on stdin and is killed after 20 s; a key with any other password fails with a clear message instead of hanging.
.PARAMETER Throwaway  Dry run: ignore the secret, generate a one-time key (never the release key) and sign with it.
.PARAMETER KeyFromStore  Take the key from the DPAPI store instead of the environment variable.
.PARAMETER StorePath  Override the store location (tests).
.PARAMETER Minisign  Path of minisign.exe.
#>
#requires -Version 7
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Dir,
    [Parameter(Mandatory)][string]$Version,
    [Parameter(Mandatory)][string]$Minisign,
    [string[]]$Arches = @('arm64', 'x64'),
    [string[]]$MacOsArches = @(),
    [string[]]$LinuxArches = @(),
    # Also sign the four background pictures (NekoTerm-<version>-background-<id>.jpg).
    [switch]$Backgrounds,
    [string]$KeyId = 'EA8BA53E8E3CAB99',
    [string]$KeyFile = '',
    # Dry run: sign with a throwaway key made here (minisign -G -W), never the secret. The public half is written to
    # -PubOut and the key id goes to the step output key_id, for verify-release-assets.ps1.
    [switch]$Throwaway,
    [string]$PubOut = '',
    [switch]$KeyFromStore,
    [string]$StorePath = '',
    [int]$TimeoutSec = 20
)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
Set-StrictMode -Version 2.0
. (Join-Path $PSScriptRoot 'release-assets.ps1')

if ($Version -notmatch $ReleaseVersionPattern) { throw "version '$Version' is not X.Y.Z or X.Y.Z-rc.N" }
if ($Throwaway -and $KeyFromStore) { throw '-Throwaway and -KeyFromStore exclude each other' }
$secret = if ($Throwaway -or $KeyFromStore) { $null } else { $env:NEKOTERM_RELEASE_SIGNING_KEY }
if (-not $Throwaway -and -not $KeyFromStore -and (-not $secret -or -not $secret.Trim())) { throw 'NEKOTERM_RELEASE_SIGNING_KEY is empty or not set: add the release signing key as a repository secret of that name.' }
if (-not $KeyFile) {
    if ($KeyFromStore) { $KeyFile = Join-Path ([IO.Path]::GetTempPath()) ("nekoterm-signing-" + [guid]::NewGuid().ToString('N') + '.key') }
    else {
        if (-not $env:RUNNER_TEMP) { throw 'RUNNER_TEMP is not set; pass -KeyFile' }
        $KeyFile = Join-Path $env:RUNNER_TEMP 'release-signing.key'
    }
}
# The key file is always a NEW file: a path that exists (a caller's -KeyFile, a stale file) is refused, never truncated, and
# the finally block below deletes only a file this run created.
if (Test-Path -LiteralPath $KeyFile) { throw "the key file path $KeyFile already exists; this script only writes a new file there and deletes it afterwards. Pass a path that does not exist (or remove the stale file yourself)." }
$Dir = (Resolve-Path -LiteralPath $Dir).Path
$names = @(Get-ReleaseAssetNames $Version $Arches $MacOsArches $LinuxArches)
if ($Backgrounds) { $names += @(Get-BackgroundAssetNames $Version) }
foreach ($n in $names) { if (-not (Test-Path -LiteralPath (Join-Path $Dir $n))) { throw "missing release asset $n in $Dir" } }

# New file readable and writable by the current user only, before any key content goes in.
function New-OwnerOnlyFile([string]$Path) {
    [IO.File]::Open($Path, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None).Dispose()   # fails if it exists
    $script:keyFileCreated = $true
    $me = [System.Security.Principal.WindowsIdentity]::GetCurrent().Name
    & icacls.exe $Path /inheritance:r /grant:r "${me}:(R,W,D)" | Out-Null
}

$keyFileCreated = $false
try {
    if ($Throwaway) {
        if (-not $PubOut) { throw '-Throwaway needs -PubOut' }
        $keyFileCreated = $true   # minisign -G makes the file; the path did not exist (checked above)
        & $Minisign -G -W -f -p $PubOut -s $KeyFile | Out-Null
        $pubLine = Get-Content -LiteralPath $PubOut | Where-Object { $_ -match '^RW[A-Za-z0-9+/]{54}$' } | Select-Object -First 1
        $KeyId = Get-KeyId (ConvertFrom-B64Line $pubLine) 2
        if ($env:GITHUB_OUTPUT) { Add-Content -LiteralPath $env:GITHUB_OUTPUT -Value "key_id=$KeyId" -Encoding utf8 }
        Write-Host "DRY RUN: signing with a throwaway key $KeyId, not the release key"
    } elseif ($KeyFromStore) {
        $store = Get-KeyStorePath $StorePath
        if (-not (Test-Path -LiteralPath $store -PathType Leaf)) { throw "no stored signing key at ${store}: run scripts\windows\store-release-key.ps1 first" }
        Add-Type -AssemblyName System.Security
        $blob = [IO.File]::ReadAllBytes($store)
        $plain = $null
        try {
            try { $plain = [System.Security.Cryptography.ProtectedData]::Unprotect($blob, [Text.Encoding]::UTF8.GetBytes($KeyStoreEntropy), [System.Security.Cryptography.DataProtectionScope]::CurrentUser) }
            catch { throw "the stored signing key at ${store} cannot be decrypted by this user on this machine (DPAPI): store it again with store-release-key.ps1" }
            New-OwnerOnlyFile $KeyFile
            [IO.File]::WriteAllBytes($KeyFile, $plain)
        } finally {
            if ($plain) { [Array]::Clear($plain, 0, $plain.Length) }
            [Array]::Clear($blob, 0, $blob.Length)
        }
    } else {
        New-OwnerOnlyFile $KeyFile
        [IO.File]::WriteAllText($KeyFile, $secret.Trim() + "`n", [Text.UTF8Encoding]::new($false))
        $secret = $null
    }

    # Shape check (no key material is printed): two lines, right algorithm, right key id, no password or an empty one.
    try { $info = Get-SecretKeyInfo @(Get-Content -LiteralPath $KeyFile) $KeyId } catch { throw "the signing key is unusable: $($_.Exception.Message)" }
    Write-Host ("signing key present, {0}" -f $(if ($info.Encrypted) { "encrypted (an empty password is tried; its key id is checked on the signatures)" } else { "not password-protected, key id $($info.KeyId)" }))

    foreach ($n in $names) {
        $path = Join-Path $Dir $n
        Invoke-MinisignSign $Minisign $KeyFile $path "file:$n version:$Version" $info.Encrypted $TimeoutSec
        if (-not (Test-Path -LiteralPath "$path.minisig")) { throw "minisign wrote no signature for $n" }
        $sid = Get-SignatureKeyId "$path.minisig"
        if ($sid -ne $KeyId) { Remove-Item -LiteralPath "$path.minisig" -Force; throw "the signing key made a signature with key id $sid, expected $KeyId" }
        Write-Host "signed $n"
    }
} finally {
    if ($keyFileCreated) { Remove-Item -LiteralPath $KeyFile -Force -ErrorAction SilentlyContinue }
}
