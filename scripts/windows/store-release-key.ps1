<#
.SYNOPSIS
  One-time setup on the owner's Windows machine: keep the release signing key (a minisign secret key file) encrypted with
  Windows DPAPI for the current user, so release.ps1 -Sign and sign-release-assets.ps1 -KeyFromStore can sign without a prompt.
.DESCRIPTION
  1. Reads the key file (read only; this script never changes, moves or deletes it) and checks its shape without printing
     anything from it: 2 lines, the first starting "untrusted comment:", a 158-byte base64 key line, algorithm "Ed", the
     expected key id, and either unencrypted or encrypted (KDF "Sc").
  2. Proves that an EMPTY password unlocks it: test-signs a temporary file with minisign (empty password on stdin, 20 s limit)
     and verifies the signature with packaging\minisign.pub. The temporary files are deleted.
  3. Encrypts the file's bytes with DPAPI (System.Security.Cryptography.ProtectedData, scope CurrentUser, entropy
     "nekoterm-release-signing-v1"): only this Windows user on this machine can decrypt it.
  4. Writes the blob to %LOCALAPPDATA%\NekoTerm-release\signing-key.dpapi in a folder whose inheritance is removed and
     whose ACL grants only the current user.
  Prints the key id and the store path. Never the key.
.PARAMETER KeyFile   The minisign secret key file.
.PARAMETER KeyId     Expected key id (default EA8BA53E8E3CAB99).
.PARAMETER Minisign  minisign.exe (default: NEKOTERM_MINISIGN, then PATH).
.PARAMETER StorePath Override the blob location (tests).
.PARAMETER PubKeyFile  Public key used for the check (default packaging\minisign.pub).
.PARAMETER Force     Replace an existing stored key.
#>
#requires -Version 7
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$KeyFile,
    [string]$KeyId = 'EA8BA53E8E3CAB99',
    [string]$Minisign = '',
    [string]$StorePath = '',
    [string]$PubKeyFile = '',
    [switch]$Force
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2.0
$ci = Join-Path $PSScriptRoot '..\ci'
. (Join-Path $ci 'release-assets.ps1')
if (-not $PubKeyFile) { $PubKeyFile = Join-Path $PSScriptRoot '..\..\packaging\minisign.pub' }
if (-not $IsWindows) { throw 'store-release-key.ps1 runs on Windows only (DPAPI).' }

if (-not (Test-Path -LiteralPath $KeyFile -PathType Leaf)) { throw "key file not found: $KeyFile" }
$KeyFile = (Resolve-Path -LiteralPath $KeyFile).Path
$Minisign = Resolve-Minisign $Minisign
$store = Get-KeyStorePath $StorePath
if ((Test-Path -LiteralPath $store) -and -not $Force) { throw "a key is already stored at $store; add -Force to replace it" }

# 1. Shape.
$bytes = [IO.File]::ReadAllBytes($KeyFile)
$tmp = $null; $blob = $null
try {
    $text = [Text.Encoding]::UTF8.GetString($bytes)
    $lines = @($text -split "`r?`n" | Where-Object { $_ -ne '' })
    try { $info = Get-SecretKeyInfo $lines $KeyId } catch { throw "$KeyFile is not usable as the release key: $($_.Exception.Message)" }
    $text = $null; $lines = $null

    # 2. An empty password unlocks it: sign a temporary file and verify with the public key.
    $tmp = Join-Path ([IO.Path]::GetTempPath()) ('nekoterm-keycheck-' + [guid]::NewGuid().ToString('N'))
    [IO.File]::WriteAllText($tmp, "nekoterm key check`n")
    Invoke-MinisignSign $Minisign $KeyFile $tmp 'file:keycheck version:0.0.0' $info.Encrypted 20
    $sid = Get-SignatureKeyId "$tmp.minisig"
    if ($sid -ne $KeyId) { throw "the key signs with key id $sid, expected $KeyId" }
    $v = Invoke-Minisign $Minisign @('-V', '-p', $PubKeyFile, '-m', $tmp, '-Q') 20
    if ($v.TimedOut -or $v.Exit -ne 0) { throw "the test signature does not verify with $PubKeyFile (is that the public key of this secret key?)" }

    # 3. DPAPI, current user.
    Add-Type -AssemblyName System.Security
    $blob = [System.Security.Cryptography.ProtectedData]::Protect($bytes, [Text.Encoding]::UTF8.GetBytes($KeyStoreEntropy), [System.Security.Cryptography.DataProtectionScope]::CurrentUser)

    # 4. Owner-only folder, then the blob.
    $dir = Split-Path -Parent $store
    New-Item -ItemType Directory -Force -Path $dir | Out-Null
    $sid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value
    & icacls.exe $dir /inheritance:r /grant:r "*${sid}:(OI)(CI)F" | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "icacls failed on $dir" }
    $part = "$store.new"
    [IO.File]::WriteAllBytes($part, $blob)
    Move-Item -LiteralPath $part -Destination $store -Force
    # Read it back as a last check.
    $back = [System.Security.Cryptography.ProtectedData]::Unprotect([IO.File]::ReadAllBytes($store), [Text.Encoding]::UTF8.GetBytes($KeyStoreEntropy), [System.Security.Cryptography.DataProtectionScope]::CurrentUser)
    $same = ($back.Length -eq $bytes.Length) -and [System.Linq.Enumerable]::SequenceEqual([byte[]]$back, [byte[]]$bytes)
    [Array]::Clear($back, 0, $back.Length)
    if (-not $same) { Remove-Item -LiteralPath $store -Force; throw 'the stored blob does not decrypt to the key; removed it' }
} finally {
    [Array]::Clear($bytes, 0, $bytes.Length)
    if ($blob) { [Array]::Clear($blob, 0, $blob.Length) }
    if ($tmp) { Remove-Item -LiteralPath $tmp, "$tmp.minisig" -Force -ErrorAction SilentlyContinue }
}
Write-Host "stored the release signing key, key id $KeyId"
Write-Host "store: $store"
Write-Host 'The key file you gave was only read; it is untouched.'
