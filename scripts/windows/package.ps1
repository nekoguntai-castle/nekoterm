<#
.SYNOPSIS
  Builds the per-user NekoTerm Windows zip: NekoTerm-<version>-windows-<arch>.zip (+ .sha256).

.DESCRIPTION
  Stages nekoterm.exe with the matching conpty.dll and OpenConsole.exe from an extracted
  Microsoft.Windows.Console.ConPTY NuGet package (no download happens here), checks that all
  three files are built for -Arch (PE machine field) and that the two ConPTY files carry a valid
  Microsoft Authenticode signature, adds licence files, the install/uninstall scripts and a README,
  and writes the zip and its SHA-256.

  An arm64 conpty.dll with an x64 OpenConsole.exe works under emulation without any error, so this
  check is the only place the mismatch is caught (docs/windows-arm64.md, "conpty.dll and OpenConsole.exe").

.PARAMETER Arch      arm64 or x64.
.PARAMETER Exe       Path to the release nekoterm.exe built for -Arch.
.PARAMETER ConptyDir Extracted nupkg directory (contains runtimes\ and build\native\runtimes\).
.PARAMETER OutDir    Where the zip and .sha256 are written (created if missing).
.PARAMETER SkipSignatureCheck  Only for tests with unsigned stand-in files. Never for a release.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateSet('arm64', 'x64')][string]$Arch,
    [Parameter(Mandatory)][string]$Exe,
    [Parameter(Mandatory)][string]$ConptyDir,
    [Parameter(Mandatory)][string]$OutDir,
    [switch]$SkipSignatureCheck
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2.0

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$PkgSrc = Join-Path $RepoRoot 'packaging\windows'

function Fail([string]$m) { throw "package.ps1: $m" }

# PE machine field: e_lfanew at 0x3C, "PE\0\0", then the 16-bit Machine.
function Get-PeMachine([string]$Path) {
    $fs = [System.IO.File]::OpenRead($Path)
    try {
        $br = New-Object System.IO.BinaryReader($fs)
        if ($fs.Length -lt 0x40 -or $br.ReadUInt16() -ne 0x5A4D) { Fail "$Path is not a PE file (no MZ header)" }
        $fs.Position = 0x3C
        $pe = $br.ReadUInt32()
        if ($pe + 6 -gt $fs.Length) { Fail "$Path has a bad PE header offset" }
        $fs.Position = $pe
        if ($br.ReadUInt32() -ne 0x00004550) { Fail "$Path has no PE signature" }
        $m = $br.ReadUInt16()
    } finally { $fs.Dispose() }
    switch ($m) {
        0xAA64 { 'arm64' } 0x8664 { 'x64' } 0x014C { 'x86' } 0xA641 { 'arm64ec' }
        default { 'unknown(0x{0:X4})' -f $m }
    }
}

# Relative inputs are relative to the PowerShell location (the .NET calls below use full paths).
$Exe = [System.IO.Path]::GetFullPath($ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Exe))
$ConptyDir = [System.IO.Path]::GetFullPath($ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($ConptyDir))

$files = [ordered]@{
    'nekoterm.exe'   = $Exe
    'conpty.dll'     = Join-Path $ConptyDir ("runtimes\win-$Arch\native\conpty.dll")
    'OpenConsole.exe' = Join-Path $ConptyDir ("build\native\runtimes\$Arch\OpenConsole.exe")
}
foreach ($k in $files.Keys) {
    if (-not (Test-Path -LiteralPath $files[$k] -PathType Leaf)) { Fail "missing input for ${k}: $($files[$k])" }
}

# 1. Architecture of every binary must equal -Arch.
$bad = @()
foreach ($k in $files.Keys) {
    $m = Get-PeMachine $files[$k]
    Write-Host ("  {0,-16} {1}" -f $k, $m)
    if ($m -ne $Arch) { $bad += "$k is $m, expected $Arch ($($files[$k]))" }
}
if ($bad) { Fail ("architecture mismatch, refusing to build:`n  " + ($bad -join "`n  ")) }

# Values of the O= attribute in a distinguished name (handles quoted values and "" escapes).
function Get-DnValues([string]$Dn, [string]$Attr) {
    $out = @()
    foreach ($m in [regex]::Matches($Dn, '(?:^|,\s*)' + [regex]::Escape($Attr) + '=("(?:[^"]|"")*"|[^,]*)')) {
        $v = $m.Groups[1].Value.Trim()
        if ($v.StartsWith('"') -and $v.EndsWith('"') -and $v.Length -ge 2) { $v = $v.Substring(1, $v.Length - 2).Replace('""', '"') }
        $out += $v
    }
    , $out
}

# Valid Authenticode status, signer organisation exactly "Microsoft Corporation", chain ending in a Microsoft root.
function Assert-MicrosoftSigned([string]$Label, [string]$Path) {
    $sig = Get-AuthenticodeSignature -LiteralPath $Path
    if ($sig.Status -ne 'Valid' -or -not $sig.SignerCertificate) { Fail "$Label signature is not valid (status $($sig.Status))" }
    $cert = $sig.SignerCertificate
    $orgs = @(Get-DnValues $cert.Subject 'O')
    if ($orgs.Count -ne 1 -or $orgs[0] -cne 'Microsoft Corporation') {
        Fail "$Label is not signed by O=Microsoft Corporation (signer '$($cert.Subject)')"
    }
    $chain = New-Object System.Security.Cryptography.X509Certificates.X509Chain
    try {
        $chain.ChainPolicy.RevocationMode = [System.Security.Cryptography.X509Certificates.X509RevocationMode]::NoCheck
        # Code-signing certificates expire; the file is judged by its signature, so do not fail on the clock here.
        $chain.ChainPolicy.VerificationFlags = [System.Security.Cryptography.X509Certificates.X509VerificationFlags]::IgnoreNotTimeValid
        if (-not $chain.Build($cert)) {
            $st = ($chain.ChainStatus | ForEach-Object { "$($_.Status): $($_.StatusInformation.Trim())" }) -join '; '
            Fail "$Label signer certificate chain does not build ($st)"
        }
        $rootCert = $chain.ChainElements[$chain.ChainElements.Count - 1].Certificate
        $msRoots = 'Microsoft Root Certificate Authority', 'Microsoft Root Certificate Authority 2010', 'Microsoft Root Certificate Authority 2011',
            'Microsoft RSA Root Certificate Authority 2017', 'Microsoft ECC Root Certificate Authority 2017'
        $cns = @(Get-DnValues $rootCert.Subject 'CN')
        if ($cns.Count -ne 1 -or ($msRoots -cnotcontains $cns[0]) -or $rootCert.Subject -ne $rootCert.Issuer) {
            Fail "$Label chains to '$($rootCert.Subject)', not a Microsoft root"
        }
    } finally { $chain.Reset() }
    Write-Host ("  {0,-16} signed: Microsoft Corporation, root {1}" -f $Label, ((Get-DnValues $rootCert.Subject 'CN') -join ''))
}

# 2. Microsoft's signature on the two ConPTY files.
if ($SkipSignatureCheck) {
    Write-Warning 'Signature check skipped (-SkipSignatureCheck). Do not publish this package.'
} else {
    foreach ($k in 'conpty.dll', 'OpenConsole.exe') { Assert-MicrosoftSigned $k $files[$k] }
}

# 3. Version from [package] in crates/nekoterm/Cargo.toml; "version.workspace = true" reads [workspace.package] in the root Cargo.toml.
function Get-TomlTableValue([string]$File, [string]$Table, [string]$Key) {
    $in = $false
    foreach ($line in (Get-Content -LiteralPath $File)) {
        $t = $line.Trim()
        if ($t -match '^\[\[?\s*([^\]]+?)\s*\]\]?\s*(#.*)?$') { $in = ($Matches[1] -eq $Table); continue }
        if ($in -and $t -match ('^' + [regex]::Escape($Key) + '\s*=\s*(.+?)\s*(#.*)?$')) { return $Matches[1] }
    }
    return $null
}
$crateToml = Join-Path $RepoRoot 'crates\nekoterm\Cargo.toml'
$raw = Get-TomlTableValue $crateToml 'package' 'version'
$ws = Get-TomlTableValue $crateToml 'package' 'version.workspace'
if ($ws -eq 'true' -or ($raw -and $raw -match '^\{\s*workspace\s*=\s*true\s*\}$')) {
    $raw = Get-TomlTableValue (Join-Path $RepoRoot 'Cargo.toml') 'workspace.package' 'version'
}
if (-not $raw -or $raw -notmatch '^"([^"]+)"$') { Fail 'no version found in [package] of crates/nekoterm/Cargo.toml (or [workspace.package] of Cargo.toml)' }
$Version = $Matches[1]

# 3b. Never package an exe built with the update test hooks, or one that is not this version.
& (Join-Path $PSScriptRoot check-exe-version.ps1) -Exe $Exe -Version $Version

# 4. Stage.
$name = "NekoTerm-$Version-windows-$Arch"
$stage = Join-Path ([System.IO.Path]::GetTempPath()) ("nekoterm-pkg-" + [guid]::NewGuid().ToString('N'))
$root = Join-Path $stage $name
New-Item -ItemType Directory -Force -Path (Join-Path $root 'licenses') | Out-Null
try {
    foreach ($k in $files.Keys) { Copy-Item -LiteralPath $files[$k] -Destination (Join-Path $root $k) }
    # The staged copies are what ships: check them again (hash equals the source, architecture, signature).
    foreach ($k in $files.Keys) {
        $staged = Join-Path $root $k
        if ((Get-FileHash -LiteralPath $staged -Algorithm SHA256).Hash -ne (Get-FileHash -LiteralPath $files[$k] -Algorithm SHA256).Hash) { Fail "staged $k differs from its source" }
        if ((Get-PeMachine $staged) -ne $Arch) { Fail "staged $k is not $Arch" }
        if (-not $SkipSignatureCheck -and $k -ne 'nekoterm.exe') { Assert-MicrosoftSigned "$k (staged)" $staged }
    }
    foreach ($s in 'install.ps1', 'uninstall.ps1', 'README.txt') {
        $src = Join-Path $PkgSrc $s
        if (-not (Test-Path -LiteralPath $src)) { Fail "missing $src" }
        Copy-Item -LiteralPath $src -Destination (Join-Path $root $s)
    }
    # install.ps1 reads these.
    [System.IO.File]::WriteAllText((Join-Path $root 'version.txt'), "$Version`r`n")
    [System.IO.File]::WriteAllText((Join-Path $root 'arch.txt'), "$Arch`r`n")

    # NekoTerm's own licence, if the repo has one (it has none yet: say so rather than invent one).
    $own = @(Get-ChildItem -LiteralPath $RepoRoot -File | Where-Object { $_.Name -match '^(LICEN[SC]E|COPYING)' } | Sort-Object Name)
    if ($own.Count -gt 0) {
        foreach ($o in $own) {
            $dn = 'NekoTerm-' + $o.Name
            if (-not [System.IO.Path]::GetExtension($o.Name)) { $dn += '.txt' }
            Copy-Item -LiteralPath $o.FullName -Destination (Join-Path $root "licenses\$dn")
        }
    } else {
        Write-Warning 'No LICENSE file in the repo root: the package has no NekoTerm licence text. The owner must decide the licence before a public release.'
    }
    Copy-Item -LiteralPath (Join-Path $PkgSrc 'licenses\ConPTY-MIT-LICENSE.txt') -Destination (Join-Path $root 'licenses\ConPTY-MIT-LICENSE.txt')

    # 5. Zip with forward-slash entry names, sorted order and a fixed entry timestamp (the output differs only by what the inputs differ in).
    $OutDirFull = [System.IO.Path]::GetFullPath($ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutDir))
    New-Item -ItemType Directory -Force -Path $OutDirFull | Out-Null
    $zipPath = Join-Path $OutDirFull "$name.zip"
    if (Test-Path -LiteralPath $zipPath) { Remove-Item -LiteralPath $zipPath -Force }
    Add-Type -AssemblyName System.IO.Compression, System.IO.Compression.FileSystem
    $zip = [System.IO.Compression.ZipFile]::Open($zipPath, 'Create')
    try {
        $rootLen = $root.Length + 1
        Get-ChildItem -LiteralPath $root -Recurse -File | Sort-Object FullName | ForEach-Object {
            $entry = $name + '/' + ($_.FullName.Substring($rootLen) -replace '\\', '/')
            # CreateEntryFromFile takes the entry time from the (staged) file, so fix that first.
            [System.IO.File]::SetLastWriteTimeUtc($_.FullName, [datetime]'2020-01-01T00:00:00Z')
            [void][System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile($zip, $_.FullName, $entry, 'Optimal')
        }
    } finally { $zip.Dispose() }
} finally {
    Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
}

$hash = (Get-FileHash -LiteralPath $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
[System.IO.File]::WriteAllText("$zipPath.sha256", "$hash *$name.zip`n")
Write-Host "Wrote $zipPath ($([math]::Round((Get-Item -LiteralPath $zipPath).Length/1MB,2)) MB)"
Write-Host "SHA-256 $hash"
