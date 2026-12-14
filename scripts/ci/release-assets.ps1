# Shared by sign-release-assets.ps1 and verify-release-assets.ps1. Dot-source this file.
#   $ReleaseVersionPattern                   -> regex of a release version: X.Y.Z or X.Y.Z-rc.N
#   Get-ReleaseAssetNames <version> <arches> [macosArches] [linuxArches] -> the file names a release has:
#                                               Windows (zip, setup exe, portable exe per arch), optional macOS (.dmg per arch),
#                                               and optional Linux (.tar.gz per arch); the .sha256 files are not published
#   Get-BackgroundAssetNames <version>       -> the four background picture names (NekoTerm-<version>-background-<id>.jpg); signed like
#                                               the other files when sign/verify get -Backgrounds. Test-HasBackgrounds <dir> <version>
#                                               says whether a folder has them. Get-BackgroundIds lists the ids (the files of assets/backgrounds).
#   ConvertFrom-B64Line <line>              -> bytes of a minisign key or signature line
#   Get-KeyId <bytes> <offset>               -> 16 upper-case hex digits, the way minisign prints a key id
#   Get-SecretKeyInfo, Invoke-MinisignSign   -> shape check of a minisign secret key (empty password allowed); signing with the
#                                               empty password fed on stdin and a timeout
#   Resolve-Minisign, Get-KeyStorePath, $KeyStoreEntropy -> minisign.exe lookup; location and DPAPI entropy of the local key store

# The one version form a release has: X.Y.Z, or X.Y.Z-rc.N (N a positive integer without leading zeros). No other
# pre-release form. Matches crates/nekoterm-core/src/update/version.rs.
$ReleaseVersionPattern = '^[0-9]+\.[0-9]+\.[0-9]+(-rc\.[1-9][0-9]*)?$'

function Get-ReleaseAssetNames([string]$Version, [string[]]$Arches, [string[]]$MacOsArches = @(), [string[]]$LinuxArches = @()) {
    foreach ($a in $Arches) {
        "NekoTerm-$Version-windows-$a.zip"
        "NekoTerm-Setup-$Version-$a.exe"
        "NekoTerm-portable-$Version-$a.exe"
    }
    foreach ($m in $MacOsArches) {
        "NekoTerm-$Version-macos-$m.dmg"
    }
    foreach ($l in $LinuxArches) {
        "NekoTerm-$Version-linux-$l.tar.gz"
    }
}
# The optional background pictures a release carries (the app downloads them from the release on request): one per
# assets/backgrounds/<id>.jpg (thumbs/ holds the app's embedded previews and is not published). The ids must match
# PICTURES in crates/nekoterm/src/bg_pack.rs (a test compares them).
function Get-BackgroundIds([string]$Dir = (Join-Path $PSScriptRoot '..\..\assets\backgrounds')) {
    $ids = @(Get-ChildItem -LiteralPath $Dir -File -Filter '*.jpg' | Sort-Object Name | ForEach-Object { $_.BaseName })
    if (-not $ids.Count) { throw "no background pictures in $Dir" }
    $ids
}
function Get-BackgroundAssetNames([string]$Version) {
    foreach ($id in (Get-BackgroundIds)) { "NekoTerm-$Version-background-$id.jpg" }
}
# True when -Dir already holds the first picture: the folder was made with the background pictures, so they are part of its set.
function Test-HasBackgrounds([string]$Dir, [string]$Version) {
    Test-Path -LiteralPath (Join-Path $Dir (@(Get-BackgroundAssetNames $Version))[0]) -PathType Leaf
}
function ConvertFrom-B64Line([string]$Line) { [Convert]::FromBase64String($Line.Trim()) }
function Get-KeyId([byte[]]$Bytes, [int]$Offset) {
    $id = $Bytes[$Offset..($Offset + 7)]   # stored little-endian
    [Array]::Reverse($id)
    ($id | ForEach-Object { $_.ToString('X2') }) -join ''
}

# ---- local signing key (secret key file, empty password allowed) -------------------------------------------------
# DPAPI entropy of the local key store (store-release-key.ps1 writes it, sign-release-assets.ps1 -KeyFromStore reads it).
$KeyStoreEntropy = 'nekoterm-release-signing-v1'
function Get-KeyStorePath([string]$Override = '') {
    if ($Override) { return [IO.Path]::GetFullPath($Override) }
    if (-not $env:LOCALAPPDATA) { throw 'LOCALAPPDATA is not set; pass -StorePath' }
    Join-Path $env:LOCALAPPDATA 'NekoTerm-release\signing-key.dpapi'
}

function Resolve-Minisign([string]$Path = '') {
    if (-not $Path) { $Path = $env:NEKOTERM_MINISIGN }
    if (-not $Path) { $c = Get-Command minisign -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1; if ($c) { $Path = $c.Source } }
    if (-not $Path) { throw 'minisign.exe not found: pass -Minisign, set NEKOTERM_MINISIGN, or put it on PATH (scripts/ci/fetch-minisign.ps1 downloads the pinned one)' }
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) { throw "minisign not found at $Path" }
    (Resolve-Path -LiteralPath $Path).Path
}

# Shape of a minisign secret key file: 2 lines, comment line, 158-byte key line, algorithm "Ed", key id. Returns
# Encrypted = $true for a password-protected key (KDF "Sc"), $false for an unencrypted one (KDF NUL NUL).
# KeyId is $null for an encrypted key (see below).
# Messages never contain key material.
function Get-SecretKeyInfo([string[]]$Lines, [string]$ExpectedKeyId) {
    $Lines = @($Lines)
    if ($Lines.Count -ne 2 -or -not $Lines[0].StartsWith('untrusted comment:')) { throw 'not a minisign secret key file (expected 2 lines: a comment line and a key line)' }
    try { $b = ConvertFrom-B64Line $Lines[1] } catch { throw 'the key line is not valid base64' }
    try {
        if ($b.Length -ne 158 -or [Text.Encoding]::ASCII.GetString($b, 0, 2) -ne 'Ed') { throw 'not a minisign secret key (wrong length or algorithm)' }
        $enc = if ([Text.Encoding]::ASCII.GetString($b, 2, 2) -eq 'Sc') { $true } elseif ($b[2] -eq 0 -and $b[3] -eq 0) { $false } else { throw 'unknown key derivation algorithm in the secret key' }
        # The key id of a password-protected key is inside the encrypted part: it can only be checked from a signature.
        $id = if ($enc) { $null } else { Get-KeyId $b 54 }
    } finally { [Array]::Clear($b, 0, $b.Length) }
    if ($ExpectedKeyId -and $null -ne $id -and $id -ne $ExpectedKeyId) { throw "the key has key id $id, expected $ExpectedKeyId" }
    [pscustomobject]@{ Encrypted = $enc; KeyId = $id }
}

# Run minisign.exe with stdin redirected: a newline is written (the empty password) and stdin is closed, so minisign never
# waits on a terminal. After -TimeoutSec the process tree is killed. Returns Exit, Out, Err, TimedOut. Prints nothing.
function Invoke-Minisign([string]$Minisign, [string[]]$Arguments, [int]$TimeoutSec = 20) {
    $psi = [Diagnostics.ProcessStartInfo]::new($Minisign)
    foreach ($a in $Arguments) { $psi.ArgumentList.Add($a) }
    $psi.UseShellExecute = $false; $psi.CreateNoWindow = $true
    $psi.RedirectStandardInput = $true; $psi.RedirectStandardOutput = $true; $psi.RedirectStandardError = $true
    $p = [Diagnostics.Process]::Start($psi)
    try {
        try { $p.StandardInput.Write("`n"); $p.StandardInput.Close() } catch { }   # a process that exits early closes the pipe
        $o = $p.StandardOutput.ReadToEndAsync(); $e = $p.StandardError.ReadToEndAsync()
        if (-not $p.WaitForExit($TimeoutSec * 1000)) {
            try { $p.Kill($true) } catch { }
            [pscustomobject]@{ Exit = -1; Out = ''; Err = ''; TimedOut = $true }
        } else {
            $p.WaitForExit()
            [pscustomobject]@{ Exit = $p.ExitCode; Out = $o.Result; Err = $e.Result; TimedOut = $false }
        }
    } finally { $p.Dispose() }
}

function Invoke-MinisignSign([string]$Minisign, [string]$KeyFile, [string]$Path, [string]$Comment, [bool]$Encrypted, [int]$TimeoutSec = 20) {
    $r = Invoke-Minisign $Minisign @('-S', '-s', $KeyFile, '-m', $Path, '-t', $Comment) $TimeoutSec
    if ($r.TimedOut) { throw "minisign did not finish within $TimeoutSec s and was killed. If the key has a password, the release key must have an empty one." }
    if ($r.Exit -ne 0) {
        if ($Encrypted -and $r.Err -match 'Wrong password') { throw 'the signing key is password-protected with a password that is not empty. Only an unencrypted key or one with an empty password can be used non-interactively: make the key with an empty password (minisign -G, press Enter twice) or with "minisign -G -W".' }
        throw "minisign -S failed for $(Split-Path -Leaf $Path) (exit $($r.Exit)): $($r.Err.Trim())"
    }
}

# Key id inside a .minisig file (second line, bytes 2..9).
function Get-SignatureKeyId([string]$MinisigFile) {
    $l = @(Get-Content -LiteralPath $MinisigFile)
    if ($l.Count -lt 2) { throw "$MinisigFile is not a minisign signature file" }
    Get-KeyId (ConvertFrom-B64Line $l[1]) 2
}
