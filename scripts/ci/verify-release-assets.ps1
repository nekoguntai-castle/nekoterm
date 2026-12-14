<#
.SYNOPSIS
  Check that -Dir holds exactly the release assets and their signatures, and that every signature verifies
  with the public key in packaging/minisign.pub, has key id EA8BA53E8E3CAB99, and carries the trusted comment
  "file:<asset name> version:<X.Y.Z or X.Y.Z-rc.N>".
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
    # The folder also holds the four background pictures (NekoTerm-<version>-background-<id>.jpg), each with a signature.
    [switch]$Backgrounds,
    [string]$KeyId = 'EA8BA53E8E3CAB99',
    [string]$PubKeyFile = ''
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2.0
. (Join-Path $PSScriptRoot 'release-assets.ps1')
if (-not $PubKeyFile) { $PubKeyFile = Join-Path $PSScriptRoot '..\..\packaging\minisign.pub' }
if ($Version -notmatch $ReleaseVersionPattern) { throw "version '$Version' is not X.Y.Z or X.Y.Z-rc.N" }
$Dir = (Resolve-Path -LiteralPath $Dir).Path

# Public key: a "RW" line of 56 base64 characters. A placeholder file has none.
$keyLine = $null
if (Test-Path -LiteralPath $PubKeyFile) { $keyLine = Get-Content -LiteralPath $PubKeyFile | Where-Object { $_.Trim() -match '^RW[A-Za-z0-9+/]{54}$' } | Select-Object -First 1 }
if (-not $keyLine) { throw 'no public key in packaging/minisign.pub: add the public key line to packaging/minisign.pub (the .pub file from "minisign -G -W", key id EA8BA53E8E3CAB99).' }
$pub = ConvertFrom-B64Line $keyLine
if ($pub.Length -ne 42 -or [Text.Encoding]::ASCII.GetString($pub, 0, 2) -ne 'Ed') { throw 'packaging/minisign.pub: not a minisign public key' }
$pubId = Get-KeyId $pub 2
if ($pubId -ne $KeyId) { throw "packaging/minisign.pub has key id $pubId, expected $KeyId" }

$assets = @(Get-ReleaseAssetNames $Version $Arches $MacOsArches $LinuxArches)
if ($Backgrounds) { $assets += @(Get-BackgroundAssetNames $Version) }
$want = @($assets) + @($assets | ForEach-Object { "$_.minisig" })
$have = @(Get-ChildItem -LiteralPath $Dir -File | ForEach-Object Name)
$extra = @($have | Where-Object { $want -cnotcontains $_ })
$lack = @($want | Where-Object { $have -cnotcontains $_ })
if ($extra.Count -or $lack.Count) { throw "release files differ from the expected set.`n  missing: $($lack -join ', ')`n  unexpected: $($extra -join ', ')" }

foreach ($n in $assets) {
    $path = Join-Path $Dir $n
    $sig = @(Get-Content -LiteralPath "$path.minisig")
    if ($sig.Count -ne 4 -or -not $sig[0].StartsWith('untrusted comment:') -or -not $sig[2].StartsWith('trusted comment: ')) { throw "$n.minisig is not a minisign signature file" }
    $sb = ConvertFrom-B64Line $sig[1]
    if ($sb.Length -ne 74) { throw "$n.minisig: wrong signature length" }
    $sid = Get-KeyId $sb 2
    if ($sid -ne $KeyId) { throw "$n.minisig was made by key $sid, expected $KeyId" }
    $expect = "file:$n version:$Version"
    if ($sig[2] -cne "trusted comment: $expect") { throw "$n.minisig trusted comment is '$($sig[2])', expected 'trusted comment: $expect'" }
    $out = & $Minisign -V -p $PubKeyFile -m $path -Q
    if ($LASTEXITCODE -ne 0) { throw "minisign -V failed for $n (exit $LASTEXITCODE)" }
    if (($out | Select-Object -First 1) -cne $expect) { throw "minisign printed '$out' for $n, expected '$expect'" }
    Write-Host "verified $n  [$expect]"
}
Write-Host "All $($assets.Count) signatures verify with $(Split-Path -Leaf $PubKeyFile) (key id $KeyId)."
