<#
.SYNOPSIS
  Generates packaging/windows/licenses/THIRD-PARTY-RUST.txt: the licence texts and notices of every Rust
  crate compiled into the Windows nekoterm.exe and nekoterm-setup.exe.

.DESCRIPTION
  Which crates: the union, for both Windows targets (aarch64-pc-windows-msvc and x86_64-pc-windows-msvc), of
  `cargo tree -p <package> --target <triple> -e normal --prefix none` for the packages nekoterm and
  nekoterm-setup (default features, so what `cargo build --release -p <package> --target <triple>` links).
  Crates that exist only for other operating systems, build scripts and dev dependencies are not listed.
  NekoTerm's own crates (crates/*) are left out: their licence is the repository LICENSE.

  Licence texts: the LICENSE*, COPYING*, UNLICENSE* and NOTICE* files in each crate's own source folder (the
  cargo registry, or third_party/ for the patched crates). Files whose name says (L/A)GPL are skipped: for a
  dual-licensed crate the permissive option is used (docs/licences.md, "How dual-licensed crates are used").
  A crate that ships no licence file gets the standard SPDX text of the licence it is used under, from
  packaging/windows/licenses/spdx/; the file lists those crates.

  Identical texts are written once (Part 2) and each crate points to them (Part 1).

  Output is sorted and has no dates or paths, so a rerun gives the same bytes. No network: it runs
  `cargo metadata --offline --locked`. If a crate source is missing, run `cargo fetch --locked` first.

.PARAMETER Check   Regenerate into a temporary file and fail (exit 1) if the committed file differs.
.PARAMETER Output  Where to write. Default: packaging/windows/licenses/THIRD-PARTY-RUST.txt.
#>
#requires -Version 7
[CmdletBinding()]
param(
    [switch]$Check,
    [string]$Output = ''
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2.0

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$LicDir = Join-Path $RepoRoot 'packaging\windows\licenses'
$SpdxDir = Join-Path $LicDir 'spdx'
$Committed = Join-Path $LicDir 'THIRD-PARTY-RUST.txt'
if (-not $Output) { $Output = $Committed }
function Fail([string]$m) { throw "gen-third-party.ps1: $m" }

$Targets = [ordered]@{ arm64 = 'aarch64-pc-windows-msvc'; x64 = 'x86_64-pc-windows-msvc' }
$Packages = 'nekoterm', 'nekoterm-setup'
$env:RUSTUP_AUTO_INSTALL = '0'
# cargo prints UTF-8 (author names in cargo metadata). Decode it as UTF-8 whatever the console code page is, or a run
# from another host (git bash, a CI shell) gives mojibake and the check reports the file as stale.
$prevOut = [Console]::OutputEncoding
[Console]::OutputEncoding = New-Object System.Text.UTF8Encoding($false)

# ---- 1. Cargo: metadata (licence, files) and the real set per package and target.
Push-Location $RepoRoot
try {
    $json = (& cargo metadata --format-version 1 --offline --locked) -join ''
    if ($LASTEXITCODE -ne 0) { Fail 'cargo metadata failed. If a crate source is missing, run `cargo fetch --locked` once (it is the only step that uses the network).' }
    $meta = $json | ConvertFrom-Json
    $sets = @{}   # "<package>|<arch>" -> hashtable of "name version"
    foreach ($pkg in $Packages) {
        foreach ($arch in $Targets.Keys) {
            $lines = @(& cargo tree --offline --locked -p $pkg --target $Targets[$arch] -e normal --prefix none)
            if ($LASTEXITCODE -ne 0) { Fail "cargo tree failed for $pkg on $($Targets[$arch])" }
            $set = @{}
            foreach ($l in $lines) { if ($l -match '^(\S+) v(\S+)') { $set["$($Matches[1]) $($Matches[2])"] = $true } }
            if ($set.Count -eq 0) { Fail "cargo tree listed no crates for $pkg on $($Targets[$arch])" }
            $sets["$pkg|$arch"] = $set
        }
    }
} finally { Pop-Location; [Console]::OutputEncoding = $prevOut }

$byKey = @{}
foreach ($p in $meta.packages) { $byKey["$($p.name) $($p.version)"] = $p }

$crates = @{}  # key -> metadata package, third-party only
$ownRoot = (Join-Path $RepoRoot 'crates') + '\'
foreach ($set in $sets.Values) {
    foreach ($k in $set.Keys) {
        $p = $byKey[$k]
        if (-not $p) { Fail "$k is in the dependency tree but not in cargo metadata" }
        if ($p.manifest_path.StartsWith($ownRoot, [StringComparison]::OrdinalIgnoreCase)) { continue }
        $crates[$k] = $p
    }
}
$ownCount = @{}
foreach ($pkg in $Packages) { $ownCount[$pkg] = 0 }

# ---- 2. Licence expressions: pick the permissive option of every OR.
$Rank = @{
    'MIT' = 0; 'MIT-0' = 1; '0BSD' = 1; 'Apache-2.0' = 2; 'BSD-2-Clause' = 3; 'BSD-3-Clause' = 4; 'ISC' = 5; 'Zlib' = 6
    'Unicode-3.0' = 8; 'BSL-1.0' = 9; 'Unlicense' = 10; 'CC0-1.0' = 11; 'MPL-2.0' = 20
}
function Get-Rank([string]$id) {
    if ($id -match 'GPL') { return 1000 }
    if ($Rank.ContainsKey($id)) { return $Rank[$id] }
    return 500
}

function Resolve-Expression([string]$Expr) {
    $text = $Expr -replace '/', ' OR '
    $tokens = [regex]::Matches($text, '\(|\)|[^\s()]+') | ForEach-Object { $_.Value }
    $script:tok = @($tokens); $script:pos = 0
    function Peek { if ($script:pos -lt $script:tok.Count) { $script:tok[$script:pos] } else { $null } }
    function Take { $t = Peek; $script:pos++; $t }
    function ParseOr {
        $best = ParseAnd
        while ((Peek) -eq 'OR') {
            [void](Take)
            $alt = ParseAnd
            if ($alt.Score -lt $best.Score) { $best = $alt }   # first of equals wins
        }
        $best
    }
    function ParseAnd {
        $ids = New-Object System.Collections.Generic.List[string]
        $score = 0
        $first = ParseAtom
        $ids.AddRange([string[]]$first.Ids); $score = $first.Score
        while ((Peek) -eq 'AND') {
            [void](Take)
            $n = ParseAtom
            foreach ($i in $n.Ids) { if (-not $ids.Contains($i)) { $ids.Add($i) } }
            if ($n.Score -gt $score) { $score = $n.Score }
        }
        [pscustomobject]@{ Ids = $ids.ToArray(); Score = $score }
    }
    function ParseAtom {
        $t = Take
        if ($null -eq $t) { Fail "bad licence expression '$Expr'" }
        if ($t -eq '(') {
            $r = ParseOr
            if ((Take) -ne ')') { Fail "bad licence expression '$Expr' (missing parenthesis)" }
            return $r
        }
        if ($t -in 'AND', 'OR', 'WITH', ')') { Fail "bad licence expression '$Expr'" }
        $id = $t.TrimEnd('+')
        if ((Peek) -eq 'WITH') { [void](Take); [void](Take) }   # an exception (LLVM-exception) never changes which text applies
        [pscustomobject]@{ Ids = @($id); Score = (Get-Rank $id) }
    }
    $r = ParseOr
    if ($script:pos -ne $script:tok.Count) { Fail "bad licence expression '$Expr'" }
    $r.Ids
}

# ---- 3. Text helpers.
$utf8 = New-Object System.Text.UTF8Encoding($false)
function Read-Normalised([string]$Path) {
    $t = $utf8.GetString([System.IO.File]::ReadAllBytes($Path)).TrimStart([char]0xFEFF)
    $lines = ($t -replace "`r`n", "`n" -replace "`r", "`n") -split "`n" | ForEach-Object { $_.TrimEnd() }
    ($lines -join "`n").Trim("`n") + "`n"
}
$sha = [System.Security.Cryptography.SHA256]::Create()
function Get-TextHash([string]$t) { [BitConverter]::ToString($sha.ComputeHash($utf8.GetBytes($t))) }

function Get-LicenceFiles([string]$Dir, $Pkg) {
    $names = New-Object System.Collections.Generic.List[string]
    foreach ($f in [System.IO.Directory]::GetFiles($Dir)) {
        $n = [System.IO.Path]::GetFileName($f)
        if ($n -notmatch '^(?i)(LICEN[CS]E|COPYING|UNLICEN[CS]E|NOTICE)') { continue }
        if ($n -match '(?i)\.(rs|toml|py|json|yml|yaml|sh|c|h)$') { continue }
        if ($n -match '(?i)GPL|LESSER') { continue }
        $names.Add($n)
    }
    $lf = $Pkg.license_file
    if ($lf) {
        $p = Join-Path (Split-Path $Pkg.manifest_path) $lf
        $n = [System.IO.Path]::GetFileName($lf)
        if ((Test-Path -LiteralPath $p -PathType Leaf) -and $lf -notmatch '[\\/]' -and -not $names.Contains($n)) { $names.Add($n) }
    }
    $arr = $names.ToArray(); [Array]::Sort($arr, [StringComparer]::Ordinal); $arr
}

# ---- 4. Per crate: files, or the SPDX fallback.
$keys = [string[]]@($crates.Keys); [Array]::Sort($keys, [StringComparer]::Ordinal)
$textId = @{}      # hash -> id
$texts = @{}       # id -> @{ Text; Labels(set); Crates(list); Fallback }
$nextId = 1
$infos = @()
$fallbacks = New-Object System.Collections.Generic.List[string]
$spdxCache = @{}
foreach ($k in $keys) {
    $p = $crates[$k]
    $dir = Split-Path $p.manifest_path
    $declared = [string]$p.license
    $used = @()
    if ($declared) { $used = @(Resolve-Expression $declared) }
    $files = @(Get-LicenceFiles $dir $p)
    $refs = New-Object System.Collections.Generic.List[string]
    $isFallback = $false
    $add = {
        param($text, $label, $fb)
        $h = Get-TextHash $text
        if (-not $textId.ContainsKey($h)) {
            $id = 'T{0:D3}' -f $script:nextId; $script:nextId++
            $textId[$h] = $id
            $texts[$id] = @{ Text = $text; Labels = (New-Object System.Collections.Generic.SortedSet[string]([StringComparer]::Ordinal)); Crates = (New-Object System.Collections.Generic.List[string]); Fallback = $fb }
        }
        $id = $textId[$h]
        [void]$texts[$id].Labels.Add($label)
        if (-not $texts[$id].Crates.Contains($k)) { $texts[$id].Crates.Add($k) }
        $id
    }
    if ($files.Count -gt 0) {
        foreach ($f in $files) {
            $t = Read-Normalised (Join-Path $dir $f)
            if ($t.Trim().Length -eq 0) { continue }
            $id = & $add $t $f $false
            $refs.Add("$id ($f)")
        }
    }
    if ($refs.Count -eq 0) {
        if ($used.Count -eq 0) { Fail "$k declares no licence and ships no licence file" }
        $isFallback = $true
        foreach ($u in $used) {
            if (-not $spdxCache.ContainsKey($u)) {
                $sp = Join-Path $SpdxDir "$u.txt"
                if (-not (Test-Path -LiteralPath $sp)) { Fail "$k needs the standard text of '$u' but $sp does not exist" }
                $spdxCache[$u] = Read-Normalised $sp
            }
            $id = & $add $spdxCache[$u] "SPDX standard text: $u" $true
            $refs.Add("$id (standard $u text)")
        }
        $fallbacks.Add($k)
    }
    $src = if ($p.source -and $p.source -match '^registry\+') { 'crates.io' }
           elseif ($p.source) { [string]$p.source }
           else { 'path ' + ((Split-Path $dir).Substring($RepoRoot.Length + 1) -replace '\\', '/') + '/' + (Split-Path $dir -Leaf) }
    if (-not $p.source) { $src = 'path ' + ($dir.Substring($RepoRoot.Length + 1) -replace '\\', '/') + ' (patched copy kept in this repository)' }
    $infos += [pscustomobject]@{
        Key = $k; Name = $p.name; Version = $p.version; Declared = $(if ($declared) { $declared } else { '(none declared; see the licence file)' })
        Used = ($used -join ' AND '); Source = $src; Repo = [string]$p.repository; Authors = @($p.authors); Refs = $refs.ToArray(); Fallback = $isFallback
    }
}

# ---- 5. Counts per package and target (third-party crates only).
function Count-Set($set) { @($set.Keys | Where-Object { $crates.ContainsKey($_) }).Count }
$counts = @()
$allUnion = @{}
foreach ($arch in $Targets.Keys) {
    $u = @{}
    foreach ($pkg in $Packages) {
        $s = $sets["$pkg|$arch"]
        foreach ($kk in $s.Keys) { if ($crates.ContainsKey($kk)) { $u[$kk] = $true; $allUnion[$kk] = $true } }
        $counts += ('  {0,-8} {1,-26} {2,-14} {3,4} crates' -f $arch, $Targets[$arch], $pkg, (Count-Set $s))
    }
    $counts += ('  {0,-8} {1,-26} {2,-14} {3,4} crates' -f $arch, $Targets[$arch], 'both', $u.Count)
}

# ---- 6. Write the text.
function Wrap([string]$Prefix, [string[]]$Items, [string]$Sep, [int]$Width) {
    $out = New-Object System.Text.StringBuilder
    $indent = ' ' * $Prefix.Length
    $line = $Prefix
    $first = $true
    for ($i = 0; $i -lt $Items.Count; $i++) {
        $piece = $Items[$i] + $(if ($i -lt $Items.Count - 1) { $Sep.TrimEnd() } else { '' })
        if (-not $first -and ($line.Length + 1 + $piece.Length) -gt $Width) {
            [void]$out.Append($line).Append("`n"); $line = $indent + $piece
        } else {
            $line = if ($first) { $line + $piece } else { $line + ' ' + $piece }
        }
        $first = $false
    }
    [void]$out.Append($line).Append("`n")
    $out.ToString()
}

$sb = New-Object System.Text.StringBuilder
$rule = ('=' * 78)
$thin = ('-' * 78)
$mpl = @($infos | Where-Object { $_.Used -match 'MPL' } | ForEach-Object { "$($_.Name) $($_.Version)" })
[void]$sb.Append(@"
NekoTerm: third-party Rust crates in the Windows builds
$rule

This file lists every Rust crate compiled into the Windows NekoTerm programs
(nekoterm.exe, and the nekoterm-setup.exe installer), with the licence each
crate declares and the licence texts and notices that come with it. It is
generated by scripts/windows/gen-third-party.ps1; do not edit it by hand.

NekoTerm itself is under the PolyForm Noncommercial License 1.0.0 (NekoTerm-LICENSE.txt).
The Microsoft ConPTY components that ship beside nekoterm.exe in the installer
package (conpty.dll, OpenConsole.exe) are covered by ConPTY-NOTICE.txt and
ConPTY-MIT-LICENSE.txt, not by this file.

Scope. The set of crates is the union, for the targets below and for release builds
with default features, of what `cargo tree -e normal` reports for the two programs.
Crates that only other operating systems use, build-time tools and test-only
crates are not in the programs and are not listed.

$($counts -join "`n")

Total: $($allUnion.Count) distinct crate versions (third-party only).

How a licence is chosen. A crate declared "A OR B" may be used under either; NekoTerm
uses the most permissive option (MIT, then Apache-2.0, BSD, ISC, Zlib and so on) and
never a GPL or LGPL option. "A AND B" means both apply. The "Used under" line says
which. Every licence file a crate ships (LICENSE*, COPYING*, UNLICENSE*, NOTICE*) is
reproduced, except files for a GPL/LGPL option that is not used.

How to read this file.
  Part 1 lists the crates in alphabetical order, with the licence each declares,
         what it is used under, and the text numbers (T001, T002, ...) that apply.
  Part 2 holds the licence texts, each written once, followed by the list of crates
         it applies to. A copyright line in a text is the crate authors' own.

"@.Replace("`r`n", "`n"))
[void]$sb.Append("`n")
if ($mpl.Count -gt 0) {
    [void]$sb.Append("Source code of the MPL-2.0 crates (used unmodified): ")
    [void]$sb.Append((Wrap '' @($mpl) ', ' 78).TrimStart())
    [void]$sb.Append("Their source is the crate of that name and version published on https://crates.io/crates/<name>/<version>, and is available on request from the NekoTerm owner.`n`n")
}
$fb = @($infos | Where-Object { $_.Fallback })
[void]$sb.Append("Crates whose source ships no licence file ($($fb.Count)). For these, the standard SPDX text of the licence they are used under is given (Part 2, marked 'SPDX standard text'); the copyright holders are the crate authors listed in Part 1.`n")
foreach ($f in $fb) { [void]$sb.Append("  - $($f.Name) $($f.Version) ($($f.Used))`n") }
[void]$sb.Append("`n$rule`nPART 1: CRATES`n$rule`n")
foreach ($i in $infos) {
    [void]$sb.Append("`n$($i.Name) $($i.Version)`n")
    [void]$sb.Append("  Declared licence: $($i.Declared)`n")
    if ($i.Used) { [void]$sb.Append("  Used under:       $($i.Used)`n") }
    [void]$sb.Append("  Source:           $($i.Source)`n")
    if ($i.Repo) { [void]$sb.Append("  Repository:       $($i.Repo)`n") }
    if ($i.Fallback -and $i.Authors.Count -gt 0) { [void]$sb.Append((Wrap '  Authors:          ' @($i.Authors | ForEach-Object { [string]$_ }) ', ' 100)) }
    [void]$sb.Append((Wrap '  Texts:            ' $i.Refs ', ' 100))
}
[void]$sb.Append("`n$rule`nPART 2: LICENCE TEXTS`n$rule`n")
$ids = [string[]]@($texts.Keys); [Array]::Sort($ids, [StringComparer]::Ordinal)
foreach ($id in $ids) {
    $t = $texts[$id]
    $labels = ($t.Labels | ForEach-Object { $_ }) -join ' | '
    [void]$sb.Append("`n[$id] $labels`n")
    $names = @($t.Crates | ForEach-Object { $_ })
    [void]$sb.Append((Wrap "Applies to $($names.Count) crate$(if ($names.Count -ne 1) { 's' }): " $names ', ' 100))
    if ($t.Fallback) { [void]$sb.Append("(Standard text. The crates above ship no licence file; the copyright holders are in Part 1.)`n") }
    [void]$sb.Append("$thin`n$($t.Text)")
}
$result = $sb.ToString()

# ---- 7. Write or check.
if ($Check) {
    $tmp = Join-Path ([System.IO.Path]::GetTempPath()) ('THIRD-PARTY-RUST-' + [guid]::NewGuid().ToString('N') + '.txt')
    try {
        [System.IO.File]::WriteAllText($tmp, $result, $utf8)
        if (-not (Test-Path -LiteralPath $Committed)) {
            Write-Host "gen-third-party.ps1: $Committed does not exist. Run scripts\windows\gen-third-party.ps1 and commit it." -ForegroundColor Red
            exit 1
        }
        # A checkout with autocrlf has CRLF line ends in the committed file; compare on LF.
        $have = $utf8.GetString([System.IO.File]::ReadAllBytes($Committed)) -replace "`r`n", "`n"
        $want = $utf8.GetString([System.IO.File]::ReadAllBytes($tmp))
        if ($have -ne $want) {
            Write-Host 'gen-third-party.ps1: packaging\windows\licenses\THIRD-PARTY-RUST.txt is out of date (Cargo.lock or the generator changed).' -ForegroundColor Red
            Write-Host '  Run scripts\windows\gen-third-party.ps1 and commit the result.' -ForegroundColor Red
            exit 1
        }
        Write-Host "THIRD-PARTY-RUST.txt is up to date ($($allUnion.Count) crates)."
    } finally { Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue }
} else {
    $dir = Split-Path -Parent $Output
    if ($dir -and -not (Test-Path -LiteralPath $dir)) { New-Item -ItemType Directory -Force -Path $dir | Out-Null }
    [System.IO.File]::WriteAllText($Output, $result, $utf8)
    Write-Host ("Wrote {0} ({1} crates, {2} KB, {3} fallback texts)" -f $Output, $allUnion.Count, [math]::Round($result.Length / 1KB), $fb.Count)
    Write-Host ($counts -join "`n")
}
