<#
.SYNOPSIS
  Sign every release asset in -Dir with minisign. One <asset>.minisig per asset, trusted comment
  "file:<asset name> version:<X.Y.Z or X.Y.Z-rc.N>".
.DESCRIPTION
  The secret key comes only from the environment variable NEKOTERM_RELEASE_SIGNING_KEY (the contents of the
  minisign secret key file). It is written to $RUNNER_TEMP\release-signing.key (a new file whose ACL is set to the
  current user before any content goes in), checked for shape without printing it, used, and removed in the
  finally block. A later always-run workflow step removes the file again in case this process was killed.
  The key must have been created without a password (minisign -G -W): minisign has no non-interactive way to
  pass a password, so an encrypted key is refused here instead of hanging at a prompt.
.PARAMETER Throwaway  Dry run: ignore the secret, generate a one-time key (never the release key) and sign with it.
.PARAMETER Minisign  Path of minisign.exe.
#>
#requires -Version 7
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Dir,
    [Parameter(Mandatory)][string]$Version,
    [Parameter(Mandatory)][string]$Minisign,
    [string[]]$Arches = @('arm64', 'x64'),
    [string]$KeyId = 'EA8BA53E8E3CAB99',
    [string]$KeyFile = '',
    # Dry run: sign with a throwaway key made here (minisign -G -W), never the secret. The public half is written to
    # -PubOut and the key id goes to the step output key_id, for verify-release-assets.ps1.
    [switch]$Throwaway,
    [string]$PubOut = ''
)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
Set-StrictMode -Version 2.0
. (Join-Path $PSScriptRoot 'release-assets.ps1')

if ($Version -notmatch $ReleaseVersionPattern) { throw "version '$Version' is not X.Y.Z or X.Y.Z-rc.N" }
$secret = if ($Throwaway) { $null } else { $env:NEKOTERM_RELEASE_SIGNING_KEY }
if (-not $Throwaway -and (-not $secret -or -not $secret.Trim())) { throw 'NEKOTERM_RELEASE_SIGNING_KEY is empty or not set: add the release signing key as a repository secret of that name.' }
if (-not $KeyFile) {
    if (-not $env:RUNNER_TEMP) { throw 'RUNNER_TEMP is not set; pass -KeyFile' }
    $KeyFile = Join-Path $env:RUNNER_TEMP 'release-signing.key'
}
$Dir = (Resolve-Path -LiteralPath $Dir).Path
$names = @(Get-ReleaseAssetNames $Version $Arches)
foreach ($n in $names) { if (-not (Test-Path -LiteralPath (Join-Path $Dir $n))) { throw "missing release asset $n in $Dir" } }

try {
    if ($Throwaway) {
        if (-not $PubOut) { throw '-Throwaway needs -PubOut' }
        & $Minisign -G -W -f -p $PubOut -s $KeyFile | Out-Null
        $pubLine = Get-Content -LiteralPath $PubOut | Where-Object { $_ -match '^RW[A-Za-z0-9+/]{54}$' } | Select-Object -First 1
        $KeyId = Get-KeyId (ConvertFrom-B64Line $pubLine) 2
        if ($env:GITHUB_OUTPUT) { Add-Content -LiteralPath $env:GITHUB_OUTPUT -Value "key_id=$KeyId" -Encoding utf8 }
        Write-Host "DRY RUN: signing with a throwaway key $KeyId, not the release key"
    } else {
        # Owner-only file first, content second.
        New-Item -ItemType File -Path $KeyFile -Force | Out-Null
        $me = [System.Security.Principal.WindowsIdentity]::GetCurrent().Name
        & icacls.exe $KeyFile /inheritance:r /grant:r "${me}:(R,W,D)" | Out-Null
        [IO.File]::WriteAllText($KeyFile, $secret.Trim() + "`n", [Text.UTF8Encoding]::new($false))
        $secret = $null
    }

    # Shape check (no key material is printed): two lines, not password-protected, right key id.
    $lines = @(Get-Content -LiteralPath $KeyFile)
    if ($lines.Count -ne 2 -or -not $lines[0].StartsWith('untrusted comment:')) { throw 'the signing key secret is not a minisign secret key file (expected 2 lines: a comment line and a key line)' }
    try { $b = ConvertFrom-B64Line $lines[1] } catch { throw 'the signing key line is not valid base64' }
    if ($b.Length -ne 158 -or [Text.Encoding]::ASCII.GetString($b, 0, 2) -ne 'Ed') { throw 'the signing key is not a minisign secret key (wrong length or algorithm)' }
    if ([Text.Encoding]::ASCII.GetString($b, 2, 2) -eq 'Sc') { throw 'the signing key is password-protected. minisign cannot take a password non-interactively: create the key with "minisign -G -W" and store that file in the secret.' }
    $id = Get-KeyId $b 54
    if ($id -ne $KeyId) { throw "the signing key has key id $id, expected $KeyId" }
    Write-Host "signing key present, not password-protected, key id $id"

    foreach ($n in $names) {
        $path = Join-Path $Dir $n
        & $Minisign -S -s $KeyFile -m $path -t "file:$n version:$Version" | Out-Null
        if (-not (Test-Path -LiteralPath "$path.minisig")) { throw "minisign wrote no signature for $n" }
        Write-Host "signed $n"
    }
} finally {
    Remove-Item -LiteralPath $KeyFile -Force -ErrorAction SilentlyContinue
}
