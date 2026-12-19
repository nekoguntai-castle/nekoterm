<#
.SYNOPSIS
  Tests of the local signing path with THROWAWAY keys only (never the release key): store -> sign -> verify round trip,
  an encrypted key with an empty password, an unencrypted key, the CI environment-variable path, a key with a real password
  failing fast, a wrong key id refused, and the guards of the publish script (dry run, no network).
  Everything happens in a temporary folder, including the key store (-StorePath).
.PARAMETER Minisign  minisign.exe (default: NEKOTERM_MINISIGN, then PATH).
#>
#requires -Version 7
[CmdletBinding()]
param([string]$Minisign = '')
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2.0
$here = $PSScriptRoot
. (Join-Path $here 'publish-lib.ps1')
. (Join-Path $here 'key-store-lib.ps1')
$Minisign = Resolve-Minisign $Minisign
$pwsh = (Get-Process -Id $PID).Path
$work = Join-Path ([IO.Path]::GetTempPath()) ('nekoterm-localsign-test-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $work | Out-Null
$script:fail = 0
$script:last = $null
# Child scripts get a per-run temp folder (TMP/TEMP), so temp-file checks never depend on what else is in the real one.
$runTmp = Join-Path $work 'tmp'
New-Item -ItemType Directory -Path $runTmp | Out-Null
function Pass([string]$m) { Write-Host "ok: $m" }
function Fail([string]$m) { if ($script:last) { Write-Host $script:last }; Write-Host "FAIL: $m" -ForegroundColor Red; $script:fail++ }
function Check([string]$m, [bool]$c) { if ($c) { Pass $m } else { Fail $m } }
# Run a script in a child pwsh; returns exit code and all output.
function Run([string]$Script, [string[]]$A) {
    $oldTmp = $env:TMP; $oldTemp = $env:TEMP
    $env:TMP = $runTmp; $env:TEMP = $runTmp
    try {
        $o = & $pwsh -NoProfile -File (Join-Path $here $Script) @A 2>&1 | Out-String
        $code = $LASTEXITCODE
    } finally { $env:TMP = $oldTmp; $env:TEMP = $oldTemp }
    # PowerShell wraps long error text across lines with a "|" gutter; join it so that messages can be matched.
    $o = $o -replace '\s*\r?\n\s*(\|\s*)?', ' '
    $script:last = $o
    [pscustomobject]@{ Exit = $code; Out = $o }
}
# True when the block returns true; an exception counts as false (and is shown if the check fails).
function Ok([scriptblock]$Block) { try { [bool](& $Block) } catch { $script:last = $_.Exception.Message; $false } }
# True only when the block throws and the message matches (a missing function does not count).
function ThrewMatch([scriptblock]$Block, [string]$Pattern) { try { & $Block | Out-Null; $script:last = 'it did not throw'; $false } catch { $script:last = $_.Exception.Message; $_.Exception.Message -match $Pattern } }
function Invoke-TestGit([string]$Repo, [string[]]$A) { & git -C $Repo -c user.name=t -c user.email=t@example.invalid -c commit.gpgsign=false -c tag.gpgsign=false @A 2>&1 | Out-Null; if ($LASTEXITCODE -ne 0) { throw "git $($A -join ' ') failed" } }
function Get-Sddl([string]$Path) { (Get-Acl -LiteralPath $Path).Sddl }
function New-Key([string]$Name, [string]$Mode) {   # Mode: empty | none | password
    $k = Join-Path $work "$Name.key"; $p = Join-Path $work "$Name.pub"
    switch ($Mode) {
        'none'     { & $Minisign -G -W -f -p $p -s $k | Out-Null }
        'empty'    { "`n`n" | & $Minisign -G -f -p $p -s $k | Out-Null }
        'password' { "secret-pw`nsecret-pw`n" | & $Minisign -G -f -p $p -s $k | Out-Null }
    }
    $line = Get-Content $p | Where-Object { $_ -match '^RW[A-Za-z0-9+/]{54}$' } | Select-Object -First 1
    [pscustomobject]@{ Key = $k; Pub = $p; Id = (Get-KeyId (ConvertFrom-B64Line $line) 2) }
}
function New-Assets([string]$Name, [string]$Version) {
    $d = Join-Path $work $Name; New-Item -ItemType Directory -Path $d | Out-Null
    foreach ($n in Get-ReleaseAssetNames $Version @('arm64')) { [IO.File]::WriteAllBytes((Join-Path $d $n), [byte[]](1..200 | ForEach-Object { Get-Random -Max 256 })) }
    $d
}
$tempKeys = { @(Get-ChildItem $runTmp -Filter 'nekoterm-signing-*.key' -ErrorAction SilentlyContinue).Count }
$ver = '0.0.1-rc.1'
try {
    # ---- 1. empty-password encrypted key (the release key's shape): store -> sign -> verify
    $a = New-Key 'a' 'empty'
    $kind = (Get-SecretKeyInfo @(Get-Content $a.Key) $a.Id)
    Check 'throwaway key A is encrypted ("Sc") with an empty password' ($kind.Encrypted -eq $true)
    $hashBefore = (Get-FileHash $a.Key).Hash
    $store = Join-Path $work 'store\signing-key.dpapi'
    $r = Run 'store-release-key.ps1' @('-KeyFile', $a.Key, '-KeyId', $a.Id, '-Minisign', $Minisign, '-StorePath', $store, '-PubKeyFile', $a.Pub)
    Check "store-release-key.ps1 stores key A (exit $($r.Exit))" ($r.Exit -eq 0 -and (Test-Path $store))
    Check 'its output shows the key id and the store path' ($r.Out -match $a.Id -and $r.Out.Contains($store))
    $keyLine = (Get-Content $a.Key)[1]
    Check 'its output does not contain the key line' (-not $r.Out.Contains($keyLine))
    Check 'the key file you give is left untouched (same hash)' ((Get-FileHash $a.Key).Hash -eq $hashBefore)
    Check 'the blob is not the plain key (DPAPI)' (-not ([Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($store))).Contains($keyLine))
    $acl = Get-Acl (Split-Path $store)
    $me = [Security.Principal.WindowsIdentity]::GetCurrent().User
    $others = @($acl.Access | Where-Object { $_.IdentityReference.Translate([Security.Principal.SecurityIdentifier]).Value -ne $me.Value })
    Check "the store folder grants only the current user (inheritance removed: $($acl.AreAccessRulesProtected), other entries: $($others.Count))" ($acl.AreAccessRulesProtected -and $others.Count -eq 0)
    $r2 = Run 'store-release-key.ps1' @('-KeyFile', $a.Key, '-KeyId', $a.Id, '-Minisign', $Minisign, '-StorePath', $store, '-PubKeyFile', $a.Pub)
    Check 'storing again without -Force is refused' ($r2.Exit -ne 0 -and $r2.Out -match 'already stored')
    $r3 = Run 'store-release-key.ps1' @('-KeyFile', $a.Key, '-RemovePlainKey', '-Minisign', $Minisign)
    Check 'there is no -RemovePlainKey switch' ($r3.Exit -ne 0 -and (Test-Path $a.Key))

    $before = & $tempKeys
    $dir = New-Assets 'rel-a' $ver
    $r = Run '..\ci\sign-release-assets.ps1' @('-Dir', $dir, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-KeyId', $a.Id, '-KeyFromStore', '-StorePath', $store)
    Check "sign-release-assets.ps1 -KeyFromStore signs (exit $($r.Exit))" ($r.Exit -eq 0 -and @(Get-ChildItem $dir -Filter *.minisig).Count -eq 3)
    Check 'the temporary key file is gone afterwards' ((& $tempKeys) -eq 0 -and $before -eq 0)
    Check 'no key material in the sign output' (-not $r.Out.Contains($keyLine))
    $r = Run '..\ci\verify-release-assets.ps1' @('-Dir', $dir, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-KeyId', $a.Id, '-PubKeyFile', $a.Pub)
    Check "verify-release-assets.ps1 accepts the signatures (exit $($r.Exit))" ($r.Exit -eq 0)
    [IO.File]::AppendAllText((Join-Path $dir (Get-ReleaseAssetNames $ver @('arm64'))[0]), 'x')
    $r = Run '..\ci\verify-release-assets.ps1' @('-Dir', $dir, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-KeyId', $a.Id, '-PubKeyFile', $a.Pub)
    Check 'a changed asset no longer verifies' ($r.Exit -ne 0)

    # ---- 2. CI path with the same encrypted key (environment variable)
    $dir2 = New-Assets 'rel-ci' $ver
    $env:NEKOTERM_RELEASE_SIGNING_KEY = (Get-Content $a.Key -Raw); $env:RUNNER_TEMP = $work
    try { $r = Run '..\ci\sign-release-assets.ps1' @('-Dir', $dir2, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-KeyId', $a.Id) }
    finally { Remove-Item Env:NEKOTERM_RELEASE_SIGNING_KEY, Env:RUNNER_TEMP }
    Check "CI path (NEKOTERM_RELEASE_SIGNING_KEY) signs with an empty-password key (exit $($r.Exit))" ($r.Exit -eq 0 -and @(Get-ChildItem $dir2 -Filter *.minisig).Count -eq 3)
    Check 'CI path leaves no key file' (-not (Test-Path (Join-Path $work 'release-signing.key')))

    # ---- 3. unencrypted key
    $u = New-Key 'u' 'none'
    $storeU = Join-Path $work 'storeU\signing-key.dpapi'
    $r = Run 'store-release-key.ps1' @('-KeyFile', $u.Key, '-KeyId', $u.Id, '-Minisign', $Minisign, '-StorePath', $storeU, '-PubKeyFile', $u.Pub)
    $dir3 = New-Assets 'rel-u' $ver
    $r2 = Run '..\ci\sign-release-assets.ps1' @('-Dir', $dir3, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-KeyId', $u.Id, '-KeyFromStore', '-StorePath', $storeU)
    Check 'an unencrypted key is stored and signs' ($r.Exit -eq 0 -and $r2.Exit -eq 0)

    # ---- 4. key with a real password: fails fast with a clear message
    $p = New-Key 'p' 'password'
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $r = Run 'store-release-key.ps1' @('-KeyFile', $p.Key, '-KeyId', $p.Id, '-Minisign', $Minisign, '-StorePath', (Join-Path $work 'storeP\k.dpapi'), '-PubKeyFile', $p.Pub)
    $sw.Stop()
    Check ("store refuses a key with a password, in {0:N1} s, with a clear message" -f $sw.Elapsed.TotalSeconds) ($r.Exit -ne 0 -and $r.Out -match 'not empty' -and $sw.Elapsed.TotalSeconds -lt 20 -and -not (Test-Path (Join-Path $work 'storeP')))
    $dir4 = New-Assets 'rel-p' $ver
    $env:NEKOTERM_RELEASE_SIGNING_KEY = (Get-Content $p.Key -Raw); $env:RUNNER_TEMP = $work
    $sw = [Diagnostics.Stopwatch]::StartNew()
    try { $r = Run '..\ci\sign-release-assets.ps1' @('-Dir', $dir4, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-KeyId', $p.Id) }
    finally { Remove-Item Env:NEKOTERM_RELEASE_SIGNING_KEY, Env:RUNNER_TEMP }
    Check ("signing with a password key fails fast ({0:N1} s) and signs nothing" -f $sw.Elapsed.TotalSeconds) ($r.Exit -ne 0 -and $r.Out -match 'not empty' -and @(Get-ChildItem $dir4 -Filter *.minisig).Count -eq 0)
    # timeout: a fake "minisign" that never exits is killed
    $hang = Join-Path $work 'hang.cmd'
    Set-Content $hang "@echo off`r`nping -n 60 127.0.0.1 >nul"
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $t = Invoke-Minisign $hang @('-S') 2
    $sw.Stop()
    Check ("a minisign that hangs is killed after the timeout ({0:N1} s)" -f $sw.Elapsed.TotalSeconds) ($t.TimedOut -and $sw.Elapsed.TotalSeconds -lt 10)

    # ---- 5. wrong key id refused
    $r = Run 'store-release-key.ps1' @('-KeyFile', $a.Key, '-Minisign', $Minisign, '-StorePath', (Join-Path $work 'storeW\k.dpapi'), '-PubKeyFile', $a.Pub)
    Check 'a key with another key id than EA8BA53E8E3CAB99 is refused by the store script' ($r.Exit -ne 0 -and $r.Out -match 'expected EA8BA53E8E3CAB99' -and -not (Test-Path (Join-Path $work 'storeW')))
    $r = Run '..\ci\sign-release-assets.ps1' @('-Dir', $dir3, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-KeyFromStore', '-StorePath', $storeU)
    Check 'sign refuses a stored key with another key id than the expected one' ($r.Exit -ne 0 -and $r.Out -match 'expected EA8BA53E8E3CAB99')
    $bad = Join-Path $work 'bad.key'; Set-Content $bad "untrusted comment: x`nAAAA"
    $r = Run 'store-release-key.ps1' @('-KeyFile', $bad, '-Minisign', $Minisign, '-StorePath', (Join-Path $work 'storeB\k.dpapi'))
    Check 'a file that is not a minisign key is refused' ($r.Exit -ne 0)
    $r = Run '..\ci\sign-release-assets.ps1' @('-Dir', $dir3, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-KeyId', $a.Id, '-KeyFromStore', '-StorePath', (Join-Path $work 'nostore\k.dpapi'))
    Check 'a missing store gives a clear message' ($r.Exit -ne 0 -and $r.Out -match 'store-release-key.ps1')

    # ---- 6. publish script: guards and dry run (no network)
    $threw = { param($sb) try { & $sb; $false } catch { $true } }
    Check 'final version refused without -AllowFinal' (& $threw { Assert-VersionAllowed '1.2.3' $false })
    Check 'final version allowed with -AllowFinal' (-not (& $threw { Assert-VersionAllowed '1.2.3' $true }))
    Check 'rc version allowed' (-not (& $threw { Assert-VersionAllowed '1.2.3-rc.1' $false }))
    Check 'a bad version form is refused' (& $threw { Assert-VersionAllowed '1.2.3-beta.1' $true })
    Check 'a published release for the tag is refused' (& $threw { Assert-NoExistingRelease @([pscustomobject]@{ tag_name = 'v1.2.3-rc.1'; draft = $false }) 'v1.2.3-rc.1' })
    Check 'a draft for the tag is refused' (& $threw { Assert-NoExistingRelease @([pscustomobject]@{ tag_name = 'v1.2.3-rc.1'; draft = $true }) 'v1.2.3-rc.1' })
    Check 'releases of other tags do not stop it' (-not (& $threw { Assert-NoExistingRelease @([pscustomobject]@{ tag_name = 'v1.2.3-rc.1'; draft = $false }) 'v1.2.3-rc.2' }))
    $c1 = 'a' * 40; $c2 = 'b' * 40
    Check 'a tag missing on GitHub is refused' (& $threw { Assert-TagMatches 'v1' $c1 $null })
    Check 'a tag on another commit is refused' (& $threw { Assert-TagMatches 'v1' $c1 $c2 })
    Check 'a tag on the same commit passes' (-not (& $threw { Assert-TagMatches 'v1' $c1 $c1 }))
    $notes = Get-ReleaseNotesText $ver 'RWTESTKEY'
    Check 'release notes name the version, the key id and the verify command' ($notes -match [regex]::Escape("NekoTerm $ver") -and $notes -match 'EA8BA53E8E3CAB99' -and $notes -match 'minisign -Vm')
    Check 'release notes show the screenshot from this release''s tag' ($notes -match [regex]::Escape("nekoterm/v$ver/docs/img/screenshot-hero.png") -and $notes -match '#screenshots')
    $r = Run 'publish-github-release.ps1' (@('-Dir', $dir3, '-Version', '1.2.3', '-Minisign', $Minisign, '-Arches', 'arm64', '-WindowsOnly', '-NoBackgrounds', '-DryRun'))
    Check 'publish refuses a final version without -AllowFinal' ($r.Exit -ne 0 -and $r.Out -match 'owner')
    # dry run with a correctly signed folder: needs the throwaway public key, so verify through -PubKeyFile
    Set-Content ($dir3 + '.commit.txt') $c1
    $r = Run 'publish-github-release.ps1' @('-Dir', $dir3, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-WindowsOnly', '-NoBackgrounds', '-DryRun', '-ExpectedCommit', $c1, '-PubKeyFile', $u.Pub, '-KeyId', $u.Id)
    Check "publish -DryRun runs the local checks and plans the upload (exit $($r.Exit))" ($r.Exit -eq 0 -and $r.Out -match 'DRY RUN' -and $r.Out -match 'would upload' -and $r.Out -match 'prerelease=true' -and $r.Out -match 'make_latest=false')
    $r = Run 'publish-github-release.ps1' @('-Dir', $dir3, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-WindowsOnly', '-NoBackgrounds', '-DryRun', '-ExpectedCommit', $c1, '-PubKeyFile', $a.Pub, '-KeyId', $u.Id)
    Check 'publish -DryRun refuses signatures that do not match the public key' ($r.Exit -ne 0)
    $r = Run 'publish-github-release.ps1' @('-Dir', $dir3, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-WindowsOnly', '-NoBackgrounds', '-DryRun', '-PubKeyFile', $u.Pub, '-KeyId', $u.Id)
    Check 'publish refuses when the tag does not exist locally' ($r.Exit -ne 0 -and $r.Out -match 'does not exist in this repository')
    $r = Run 'release.ps1' @('-ConptyDir', $work, '-Sign', '-AllowFinal', '-Arch', 'arm64', '-Minisign', $Minisign, '-KeyStorePath', (Join-Path $work 'nostorek.dpapi'))
    Check 'release.ps1 -Sign stops before any build when there is no stored key' ($r.Exit -eq 2 -and $r.Out -match 'no stored signing key')

    # ---- 7. a caller-supplied -KeyFile is never overwritten or deleted
    $precious = Join-Path $work 'precious.key'; Set-Content $precious 'not a real key, must survive'
    $preciousHash = (Get-FileHash $precious).Hash
    $dirK = New-Assets 'rel-k' $ver
    $r = Run '..\ci\sign-release-assets.ps1' @('-Dir', $dirK, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-KeyId', $u.Id, '-KeyFromStore', '-StorePath', $storeU, '-KeyFile', $precious)
    Check 'sign refuses an existing -KeyFile (store path); the file is still there, unchanged' ($r.Exit -ne 0 -and $r.Out -match 'already exists' -and (Test-Path $precious) -and (Get-FileHash $precious).Hash -eq $preciousHash -and @(Get-ChildItem $dirK -Filter *.minisig).Count -eq 0)
    $env:NEKOTERM_RELEASE_SIGNING_KEY = (Get-Content $u.Key -Raw)
    try { $r = Run '..\ci\sign-release-assets.ps1' @('-Dir', $dirK, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-KeyId', $u.Id, '-KeyFile', $precious) }
    finally { Remove-Item Env:NEKOTERM_RELEASE_SIGNING_KEY }
    Check 'sign refuses an existing -KeyFile (environment path); the file is still there, unchanged' ($r.Exit -ne 0 -and $r.Out -match 'already exists' -and (Test-Path $precious) -and (Get-FileHash $precious).Hash -eq $preciousHash)
    $freshKey = Join-Path $work 'fresh-signing.key'
    $r = Run '..\ci\sign-release-assets.ps1' @('-Dir', $dirK, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-KeyId', $u.Id, '-KeyFromStore', '-StorePath', $storeU, '-KeyFile', $freshKey)
    Check 'a new -KeyFile path works and the file this run made is removed' ($r.Exit -eq 0 -and -not (Test-Path $freshKey) -and @(Get-ChildItem $dirK -Filter *.minisig).Count -eq 3)

    # ---- 8. release.ps1 help text has plain backslashes
    $relText = [IO.File]::ReadAllText((Join-Path $here 'release.ps1'))
    Check 'release.ps1 holds no tab or other control character (mangled backslash escapes)' (-not ($relText -match '[\x00-\x08\x0B\x0C\x0E-\x1F]'))
    Check 'the -Sign help text names its files with plain backslashes' ($relText.Contains('<OutDir>\upload-<version>') -and $relText.Contains('scripts\ci\sign-release-assets.ps1') -and $relText.Contains('scripts\ci\verify-release-assets.ps1') -and $relText.Contains('packaging\minisign.pub') -and $relText.Contains('scripts\windows\store-release-key.ps1'))

    # ---- 9. built files are tied to the tagged commit
    $gr = Join-Path $work 'gitrepo'; New-Item -ItemType Directory -Path $gr | Out-Null
    Invoke-TestGit $gr @('init', '-q'); Set-Content (Join-Path $gr 'a.txt') 'one'; Invoke-TestGit $gr @('add', '-A'); Invoke-TestGit $gr @('commit', '-q', '-m', 'one')
    Check 'a missing tag is refused' (ThrewMatch { Assert-BuildMatchesTag $gr '9.9.9-rc.1' @() } 'does not exist')
    Invoke-TestGit $gr @('tag', '-a', 'v9.9.9-rc.1', '-m', 'annotated')
    $head = (& git -C $gr rev-parse HEAD).Trim()
    Check 'a clean tree at the tagged commit passes and returns the commit (annotated tag)' (Ok { (Assert-BuildMatchesTag $gr '9.9.9-rc.1' @()) -ceq $head })
    Set-Content (Join-Path $gr 'a.txt') 'changed'
    Check 'a modified tracked file is refused' (ThrewMatch { Assert-BuildMatchesTag $gr '9.9.9-rc.1' @() } 'uncommitted')
    Invoke-TestGit $gr @('checkout', '-q', '--', 'a.txt')
    Set-Content (Join-Path $gr 'new.txt') 'untracked'
    Check 'an untracked file is refused' (ThrewMatch { Assert-BuildMatchesTag $gr '9.9.9-rc.1' @() } 'uncommitted')
    Remove-Item (Join-Path $gr 'new.txt')
    New-Item -ItemType Directory -Path (Join-Path $gr 'dist') | Out-Null; Set-Content (Join-Path $gr 'dist\out.zip') 'x'
    Check 'untracked files under an excluded output folder do not count' (Ok { (Assert-BuildMatchesTag $gr '9.9.9-rc.1' @('dist')) -ceq $head })
    Check 'the same files without the exclusion are refused' (ThrewMatch { Assert-BuildMatchesTag $gr '9.9.9-rc.1' @() } 'uncommitted')
    Remove-Item (Join-Path $gr 'dist') -Recurse
    Set-Content (Join-Path $gr 'a.txt') 'two'; Invoke-TestGit $gr @('commit', '-q', '-a', '-m', 'two')
    Check 'HEAD on another commit than the tag is refused' (ThrewMatch { Assert-BuildMatchesTag $gr '9.9.9-rc.1' @() } 'not the commit')

    # release.ps1 -Sign in a copy of the scripts with a fake version (no build can start: the ConPTY folder is empty)
    $fake = Join-Path $work 'fakerepo'
    foreach ($d in 'scripts\windows', 'scripts\ci', 'crates\nekoterm', 'packaging') { New-Item -ItemType Directory -Path (Join-Path $fake $d) -Force | Out-Null }
    Copy-Item (Join-Path $here '*.ps1') (Join-Path $fake 'scripts\windows'); Copy-Item (Join-Path $here '..\ci\*.ps1') (Join-Path $fake 'scripts\ci')
    Copy-Item (Join-Path $here '..\..\packaging\minisign.pub') (Join-Path $fake 'packaging')
    $setVersion = { param($v) Set-Content (Join-Path $fake 'crates\nekoterm\Cargo.toml') "[package]`nname = `"nekoterm`"`nversion = `"$v`"" }
    & $setVersion '1.2.3'
    Invoke-TestGit $fake @('init', '-q'); Invoke-TestGit $fake @('add', '-A'); Invoke-TestGit $fake @('commit', '-q', '-m', 'v1')
    $fakeRel = Join-Path $fake 'scripts\windows\release.ps1'
    $runFake = { param([string[]]$More) $o = & $pwsh -NoProfile -File $fakeRel -ConptyDir $work -Sign -Arch arm64 -Minisign $Minisign -KeyStorePath $store @More 2>&1 | Out-String; $script:last = $o; [pscustomobject]@{ Exit = $LASTEXITCODE; Out = $o } }
    $r = & $runFake @()
    Check 'release.ps1 -Sign refuses a final version without -AllowFinal, whatever the repository version is (exit 2)' ($r.Exit -eq 2 -and $r.Out -match 'is a final version' -and $r.Out -notmatch 'Missing prerequisites')
    $r = & $runFake @('-AllowFinal')
    Check 'with -AllowFinal the final guard is passed (the run goes on to the commit check)' ($r.Exit -eq 2 -and $r.Out -notmatch 'is a final version')
    & $setVersion '1.2.3-rc.1'; Invoke-TestGit $fake @('commit', '-q', '-a', '-m', 'rc')
    $r = & $runFake @()
    Check 'release.ps1 -Sign refuses when the tag of the version does not exist (before any build)' ($r.Exit -eq 2 -and $r.Out -match 'does not exist' -and $r.Out -notmatch 'Missing prerequisites')
    Invoke-TestGit $fake @('tag', 'v1.2.3-rc.1')
    Set-Content (Join-Path $fake 'scripts\stray.txt') 'x'
    $r = & $runFake @()
    Check 'release.ps1 -Sign refuses a dirty working tree (before any build)' ($r.Exit -eq 2 -and $r.Out -match 'uncommitted' -and $r.Out -notmatch 'Missing prerequisites')
    Remove-Item (Join-Path $fake 'scripts\stray.txt')
    Invoke-TestGit $fake @('commit', '-q', '--allow-empty', '-m', 'after the tag')
    $r = & $runFake @()
    Check 'release.ps1 -Sign refuses HEAD that is not the tagged commit (before any build)' ($r.Exit -eq 2 -and $r.Out -match 'not the commit' -and $r.Out -notmatch 'Missing prerequisites')
    Invoke-TestGit $fake @('tag', '-f', 'v1.2.3-rc.1')
    $r = & $runFake @()
    Check 'with a clean tree at the tag the commit check passes (the run goes on to the prerequisites)' ($r.Out -match 'Missing prerequisites' -and $r.Exit -eq 2)

    # publish compares the commit recorded next to the folder with the tag's commit
    $rec = $dir3 + '.commit.txt'
    Check 'the commit record sits next to the folder, not inside it' (Ok { (Get-CommitRecordPath $dir3) -ceq $rec })
    Remove-Item -LiteralPath $rec -Force
    $r = Run 'publish-github-release.ps1' @('-Dir', $dir3, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-WindowsOnly', '-NoBackgrounds', '-DryRun', '-ExpectedCommit', $c1, '-PubKeyFile', $u.Pub, '-KeyId', $u.Id)
    Check 'publish refuses a folder with no commit record' ($r.Exit -ne 0 -and $r.Out -match 'commit record')
    Set-Content $rec $c2
    $r = Run 'publish-github-release.ps1' @('-Dir', $dir3, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-WindowsOnly', '-NoBackgrounds', '-DryRun', '-ExpectedCommit', $c1, '-PubKeyFile', $u.Pub, '-KeyId', $u.Id)
    Check 'publish refuses a folder built at another commit than the tag' ($r.Exit -ne 0 -and $r.Out -match 'were\s+built\s+at')
    Set-Content $rec $c1
    $r = Run 'publish-github-release.ps1' @('-Dir', $dir3, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-WindowsOnly', '-NoBackgrounds', '-DryRun', '-ExpectedCommit', $c1, '-PubKeyFile', $u.Pub, '-KeyId', $u.Id)
    Check "publish -DryRun passes with a matching commit record (exit $($r.Exit))" ($r.Exit -eq 0 -and $r.Out -match 'DRY RUN')

    # ---- 10. existing releases: the list (first 100) and the tag lookup
    $others = @(1..100 | ForEach-Object { [pscustomobject]@{ tag_name = "v0.0.$_"; draft = $false } })
    $nf = [System.Net.HttpStatusCode]::NotFound
    $hit = [pscustomobject]@{ tag_name = 'v1.2.3-rc.1'; draft = $false }
    $getHit = { param($url) if ($url -like '*/releases/tags/*') { return $hit }; $others }
    $getNone = { param($url) if ($url -like '*/releases/tags/*') { throw [System.Net.Http.HttpRequestException]::new('Not Found', $null, $nf) }; $others }
    $getDraft = { param($url) if ($url -like '*/releases/tags/*') { throw [System.Net.Http.HttpRequestException]::new('Not Found', $null, $nf) }; @([pscustomobject]@{ tag_name = 'v1.2.3-rc.1'; draft = $true }) }
    $getBoom = { param($url) if ($url -like '*/releases/tags/*') { throw [System.Net.Http.HttpRequestException]::new('Server Error', $null, [System.Net.HttpStatusCode]::InternalServerError) }; $others }
    Check 'a release beyond the first 100 is found through the tag lookup' (ThrewMatch { Assert-NoReleaseForTag $getHit 'https://x/repos/o/r' 'v1.2.3-rc.1' } 'already published')
    Check 'a 404 from the tag lookup means there is none' (Ok { Assert-NoReleaseForTag $getNone 'https://x/repos/o/r' 'v1.2.3-rc.1'; $true })
    Check 'a draft in the list is still refused when the tag lookup finds nothing' (ThrewMatch { Assert-NoReleaseForTag $getDraft 'https://x/repos/o/r' 'v1.2.3-rc.1' } 'draft')
    Check 'another error from the tag lookup is not taken for "none"' (ThrewMatch { Assert-NoReleaseForTag $getBoom 'https://x/repos/o/r' 'v1.2.3-rc.1' } 'Server Error')

    # ---- 11. a final release is made "latest" the legacy way
    $dirF = New-Assets 'rel-f' '1.2.3'
    $r = Run '..\ci\sign-release-assets.ps1' @('-Dir', $dirF, '-Version', '1.2.3', '-Minisign', $Minisign, '-Arches', 'arm64', '-KeyId', $u.Id, '-KeyFromStore', '-StorePath', $storeU)
    Check 'sign-release-assets.ps1 itself has no final-version guard (the guards are in release.ps1 and publish)' ($r.Exit -eq 0)
    Set-Content ($dirF + '.commit.txt') $c1
    $r = Run 'publish-github-release.ps1' @('-Dir', $dirF, '-Version', '1.2.3', '-AllowFinal', '-Minisign', $Minisign, '-Arches', 'arm64', '-WindowsOnly', '-NoBackgrounds', '-DryRun', '-ExpectedCommit', $c1, '-PubKeyFile', $u.Pub, '-KeyId', $u.Id)
    Check 'a final release plans make_latest=legacy and prerelease=false' ($r.Exit -eq 0 -and $r.Out -match 'make_latest=legacy' -and $r.Out -match 'prerelease=false')

    # ---- 12. the key store: only a folder this run made is locked down; replacing keeps a backup until the read-back passes
    $foreign = Join-Path $work 'foreign'; New-Item -ItemType Directory -Path $foreign | Out-Null
    Set-Content (Join-Path $foreign 'notes.txt') 'not mine'
    $sddlBefore = Get-Sddl $foreign
    $r = Run 'store-release-key.ps1' @('-KeyFile', $a.Key, '-KeyId', $a.Id, '-Minisign', $Minisign, '-StorePath', (Join-Path $foreign 'signing-key.dpapi'), '-PubKeyFile', $a.Pub)
    Check 'store-release-key.ps1 refuses a non-empty folder that is not a key store, and leaves its ACL and files alone' ($r.Exit -ne 0 -and $r.Out -match 'not a key store' -and (Get-Sddl $foreign) -ceq $sddlBefore -and (Test-Path (Join-Path $foreign 'notes.txt')) -and -not (Test-Path (Join-Path $foreign 'signing-key.dpapi')))
    $emptyDir = Join-Path $work 'emptydir'; New-Item -ItemType Directory -Path $emptyDir | Out-Null
    $sddlEmpty = Get-Sddl $emptyDir
    $r = Run 'store-release-key.ps1' @('-KeyFile', $a.Key, '-KeyId', $a.Id, '-Minisign', $Minisign, '-StorePath', (Join-Path $emptyDir 'signing-key.dpapi'), '-PubKeyFile', $a.Pub)
    Check 'an existing empty folder is used but its ACL is not reset' ($r.Exit -eq 0 -and (Test-Path (Join-Path $emptyDir 'signing-key.dpapi')) -and (Get-Sddl $emptyDir) -ceq $sddlEmpty)
    $r = Run 'store-release-key.ps1' @('-KeyFile', $a.Key, '-KeyId', $a.Id, '-Minisign', $Minisign, '-StorePath', $store, '-PubKeyFile', $a.Pub, '-Force')
    Check 'store-release-key.ps1 -Force replaces the key and leaves no .bak or .new' ($r.Exit -eq 0 -and -not (Test-Path "$store.bak") -and -not (Test-Path "$store.new") -and (Test-Path $store))
    $ks = Join-Path $work 'ks\signing-key.dpapi'
    $old = [byte[]](1..40); $new = [byte[]](101..160)
    [void](Ok { Install-KeyStoreBlob $ks $old { param($p) $true } $false; $true })
    Check 'Install-KeyStoreBlob writes the first blob' (Ok { [IO.File]::ReadAllBytes($ks).Length -eq 40 })
    Check 'it refuses to replace without -Force' (ThrewMatch { Install-KeyStoreBlob $ks $new { param($p) $true } $false } 'already stored')
    $seen = @{ Bak = $false }
    [void](Ok { Install-KeyStoreBlob $ks $new { param($p) $seen.Bak = (Test-Path "$ks.bak") -and ([IO.File]::ReadAllBytes("$ks.bak").Length -eq 40); $true } $true; $true })
    Check 'with -Force the old blob is kept as .bak while the read-back runs, and removed after it passed' ($seen.Bak -and -not (Test-Path "$ks.bak") -and [IO.File]::ReadAllBytes($ks).Length -eq 60)
    Check 'a failed read-back restores the old blob' (ThrewMatch { Install-KeyStoreBlob $ks $old { param($p) $false } $true } 'restored')
    Check 'the newer blob is back after the failed replacement, with no .bak or .new' (Ok { [IO.File]::ReadAllBytes($ks).Length -eq 60 -and -not (Test-Path "$ks.bak") -and -not (Test-Path "$ks.new") })
    Set-Content "$ks.new" 'leftover'
    [void](Ok { Install-KeyStoreBlob $ks $old { param($p) $true } $true; $true })
    Check 'a leftover .new does not stop a replacement and is gone afterwards' (Ok { [IO.File]::ReadAllBytes($ks).Length -eq 40 -and -not (Test-Path "$ks.new") })
    Set-Content "$ks.bak" 'stale backup'
    Check 'a stale .bak is not overwritten' (ThrewMatch { Install-KeyStoreBlob $ks $new { param($p) $true } $true } '\.bak')
    Check 'the stale .bak and the stored blob are untouched' (Ok { (Get-Content "$ks.bak") -ceq 'stale backup' -and [IO.File]::ReadAllBytes($ks).Length -eq 40 })
    $ks2 = Join-Path $work 'ks2\signing-key.dpapi'
    Check 'a failed first write is reported' (ThrewMatch { Install-KeyStoreBlob $ks2 $old { param($p) $false } $false } 'does not decrypt')
    Check 'and leaves no blob and no .new' (-not (Test-Path $ks2) -and -not (Test-Path "$ks2.new"))

    # ---- 13. temp key files are removed after each kind of failure; bad blobs give a clear error
    Add-Type -AssemblyName System.Security
    $rawStore = { param($path, [byte[]]$plain) New-Item -ItemType Directory -Path (Split-Path $path) -Force | Out-Null; [IO.File]::WriteAllBytes($path, [System.Security.Cryptography.ProtectedData]::Protect($plain, [Text.Encoding]::UTF8.GetBytes($KeyStoreEntropy), [System.Security.Cryptography.DataProtectionScope]::CurrentUser)) }
    $dirT = New-Assets 'rel-t' $ver
    $sw = Join-Path $work 'storeWP\k.dpapi'; & $rawStore $sw ([IO.File]::ReadAllBytes($p.Key))
    $r = Run '..\ci\sign-release-assets.ps1' @('-Dir', $dirT, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-KeyId', $p.Id, '-KeyFromStore', '-StorePath', $sw)
    Check 'wrong password: fails with the clear message and leaves no temp key file' ($r.Exit -ne 0 -and $r.Out -match 'not empty' -and (& $tempKeys) -eq 0)
    $r = Run '..\ci\sign-release-assets.ps1' @('-Dir', $dirT, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-KeyFromStore', '-StorePath', $storeU)
    Check 'wrong key id: refused and no temp key file is left' ($r.Exit -ne 0 -and $r.Out -match 'expected EA8BA53E8E3CAB99' -and (& $tempKeys) -eq 0)
    $r = Run '..\ci\sign-release-assets.ps1' @('-Dir', $dirT, '-Version', $ver, '-Minisign', $hang, '-Arches', 'arm64', '-KeyId', $a.Id, '-KeyFromStore', '-StorePath', $store, '-TimeoutSec', '2')
    Check 'timeout: a minisign that hangs is killed, the run fails and no temp key file is left' ($r.Exit -ne 0 -and $r.Out -match 'did not finish' -and (& $tempKeys) -eq 0 -and @(Get-ChildItem $dirT -Filter *.minisig).Count -eq 0)
    $sc = Join-Path $work 'storeC\k.dpapi'; New-Item -ItemType Directory -Path (Split-Path $sc) | Out-Null
    [IO.File]::WriteAllBytes($sc, [byte[]](1..120))
    $r = Run '..\ci\sign-release-assets.ps1' @('-Dir', $dirT, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-KeyId', $a.Id, '-KeyFromStore', '-StorePath', $sc)
    Check 'a corrupt DPAPI blob gives the clear error and leaves no temp key file' ($r.Exit -ne 0 -and $r.Out -match 'cannot\s+be\s+decrypted' -and (& $tempKeys) -eq 0)
    $sz = Join-Path $work 'storeZ\k.dpapi'; New-Item -ItemType Directory -Path (Split-Path $sz) | Out-Null
    [IO.File]::WriteAllBytes($sz, [byte[]]@())
    $r = Run '..\ci\sign-release-assets.ps1' @('-Dir', $dirT, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-KeyId', $a.Id, '-KeyFromStore', '-StorePath', $sz)
    Check 'a zero-length DPAPI blob gives the clear error and leaves no temp key file' ($r.Exit -ne 0 -and $r.Out -match 'cannot\s+be\s+decrypted' -and (& $tempKeys) -eq 0)
    # ---- 14. Forgejo mirror (publish-forgejo-release.ps1): mocked HTTP only, no network
    $fjBase = 'https://forge.example.test'
    $fjApi = "$fjBase/api/v1/repos/own/repo"
    $fjTok = 'tok-SENTINEL-98765'
    $remoteCreds = 'https://alice:pw-SENTINEL-555@forge.example.test/own/repo.git'
    Set-Content ($dir3 + '.commit.txt') $c1
    Set-Content ($dirF + '.commit.txt') $c1
    $d3files = @(Get-ChildItem -LiteralPath $dir3 -File | Sort-Object Name)
    $fjScript = Join-Path $here 'publish-forgejo-release.ps1'
    $fjP = { @{ UploadDir = $dir3; Version = $ver; Minisign = $Minisign; Arches = @('arm64'); ExpectedCommit = $c1; PubKeyFile = $u.Pub; KeyId = $u.Id; RemoteUrl = $remoteCreds; ForgejoHost = 'forge.example.test' } }
    function New-FakeState([string]$TagSha) { @{ TagSha = $TagSha; Root = 'https://forge.example.test'; Hide404 = $false; Releases = [System.Collections.ArrayList]::new(); Blobs = @{}; BlobById = @{}; Calls = [System.Collections.ArrayList]::new(); Uploaded = [System.Collections.ArrayList]::new(); Created = $null; Patch = $null; Corrupt = ''; Next = 1; GitHub = $null } }
    function Add-FakeRelease($S, [bool]$Draft, [string[]]$AssetNames, [string]$Differ = '', [string]$Tag = "v$ver") {
        $rel = [pscustomobject]@{ id = $S.Next++; tag_name = $Tag; draft = $Draft; prerelease = $true; name = 'x'; body = 'y'; html_url = "$fjBase/own/repo/releases/tag/$Tag"; assets = [System.Collections.ArrayList]::new() }
        foreach ($n in $AssetNames) {
            $bytes = [IO.File]::ReadAllBytes((Join-Path $dir3 $n)); if ($n -eq $Differ) { $bytes = $bytes + [byte]7 }
            $aid = $S.Next++; $S.Blobs["$fjBase/attachments/pre-$n"] = $bytes; $S.BlobById[$aid] = $bytes
            [void]$rel.assets.Add([pscustomobject]@{ id = $aid; name = $n; browser_download_url = "$($S.Root)/attachments/pre-$n" })
        }
        [void]$S.Releases.Add($rel); $rel
    }
    function New-FakeForgejo($S, [string]$Boom = '') {
        {
            param($Method, $Url, $Body = $null, $InFile = '', $OutFile = '', $Accept = '')
            [void]$S.Calls.Add("$Method $Url")
            $fjBase = 'https://forge.example.test'
            $api = "$fjBase/api/v1/repos/own/repo"
            $nf = { throw [System.Net.Http.HttpRequestException]::new('Not Found', $null, [System.Net.HttpStatusCode]::NotFound) }
            if ($Boom -and $Method -eq 'PATCH') { throw "server said no (token $Boom)" }
            if ($Url.StartsWith('https://api.github.com/')) {
                if ($Url -match '/git/ref/tags/') { return [pscustomobject]@{ object = [pscustomobject]@{ sha = $S.GitHub.TagSha; type = $S.GitHub.TagType } } }
                if ($Url -match '/git/tags/') { return [pscustomobject]@{ object = [pscustomobject]@{ sha = $S.GitHub.TagCommit; type = 'commit' } } }
                if ($Url -match '/releases/tags/') { if ($S.GitHub) { return $S.GitHub.Release } else { & $nf } }
                if ($Url -match '/releases/assets/(\d+)$') { [IO.File]::WriteAllBytes($OutFile, $S.GitHub.Bytes[[int]$Matches[1]]); return }
            }
            if ($Url -like "$api/tags/*") { if ($S.TagSha) { return [pscustomobject]@{ commit = [pscustomobject]@{ sha = $S.TagSha } } } else { & $nf } }
            if ($Url -match '/releases\?per_page=50&page=(\d+)$') { return @(@($S.Releases) | Select-Object -Skip (([int]$Matches[1] - 1) * 50) -First 50) }
            if ($Url -like "$api/releases/tags/*") { $t = [uri]::UnescapeDataString($Url.Substring("$api/releases/tags/".Length)); $m = @($S.Releases | Where-Object { -not $_.draft -and $_.tag_name -ceq $t }); if ($m.Count) { return $m[0] } else { & $nf } }
            if ($Method -eq 'POST' -and $Url -eq "$api/releases") {
                $S.Created = $Body
                $rel = [pscustomobject]@{ id = $S.Next++; tag_name = $Body.tag_name; draft = $Body.draft; prerelease = $Body.prerelease; name = $Body.name; body = $Body.body; html_url = "$($S.Root)/own/repo/releases/tag/$($Body.tag_name)"; assets = [System.Collections.ArrayList]::new() }
                [void]$S.Releases.Add($rel); return $rel
            }
            if ($Method -eq 'POST' -and $Url -match '/releases/(\d+)/assets\?name=(.+)$') {
                $rel = $S.Releases | Where-Object { $_.id -eq [int]$Matches[1] }; $n = [uri]::UnescapeDataString($Matches[2])
                $bytes = [IO.File]::ReadAllBytes($InFile); if ($n -eq $S.Corrupt) { $bytes = $bytes + [byte]1 }
                $aid = $S.Next++; $S.Blobs["$fjBase/attachments/$n"] = $bytes; $S.BlobById[$aid] = $bytes; [void]$S.Uploaded.Add($n)
                [void]$rel.assets.Add([pscustomobject]@{ id = $aid; name = $n; browser_download_url = "$($S.Root)/attachments/$n" }); return
            }
            if ($Method -eq 'PATCH' -and $Url -match '/releases/(\d+)$') {
                $rel = $S.Releases | Where-Object { $_.id -eq [int]$Matches[1] }; $S.Patch = $Body
                $rel.draft = $Body.draft; $rel.prerelease = $Body.prerelease; return $rel
            }
            if ($Method -eq 'GET' -and $Url -match '/releases/\d+/assets/(\d+)$') { [IO.File]::WriteAllBytes($OutFile, $S.BlobById[[int]$Matches[1]]); return }
            if ($Method -eq 'GET' -and $Url -match '/releases/(\d+)$') { return ($S.Releases | Where-Object { $_.id -eq [int]$Matches[1] }) }
            if ($Method -eq 'GET' -and $S.Blobs.ContainsKey($Url)) { if ($S.Hide404) { & $nf }; [IO.File]::WriteAllBytes($OutFile, $S.Blobs[$Url]); return }
            throw "unexpected request $Method $Url"
        }.GetNewClosure()
    }
    # Runs the script in this process with the mock. Exit code, and everything it printed.
    function RunFj([hashtable]$P, $S, [scriptblock]$Http = $null) {
        if (-not $Http) { $Http = New-FakeForgejo $S }
        if (-not $P.ContainsKey('NoBackgrounds')) { $P.NoBackgrounds = $true }
        $global:LASTEXITCODE = 0
        try { $o = & $fjScript @P -HttpInvoker $Http *>&1 | Out-String; $code = $LASTEXITCODE } catch { $o = $_.Exception.Message; $code = 1 }
        $o = $o -replace '\s*\r?\n\s*', ' '; $script:last = $o
        [pscustomobject]@{ Exit = $code; Out = $o }
    }
    $oldTok = $env:FORGEJO_TOKEN; $env:FORGEJO_TOKEN = $fjTok
    try {
        # base URL from a remote with credentials
        $g = Get-ForgejoRemote $remoteCreds
        Check 'the Forgejo base, owner and repo come from the remote' ($g.Base -ceq $fjBase -and $g.Owner -ceq 'own' -and $g.Repo -ceq 'repo' -and $g.Api -ceq $fjApi)
        Check 'credentials in the remote URL are stripped' (-not ($g | Out-String).Contains('alice') -and -not ($g | Out-String).Contains('SENTINEL'))
        Check 'an scp-style ssh remote gives the https base' ((Get-ForgejoRemote 'git@forge.example.test:own/repo.git').Api -ceq $fjApi)
        Check 'an ssh:// remote with a port drops the port' ((Get-ForgejoRemote 'ssh://git@forge.example.test:2222/own/repo').Api -ceq $fjApi)
        Check 'a sub-path install keeps its prefix' ((Get-ForgejoRemote 'https://forge.example.test:3000/git/own/repo.git').Api -ceq 'https://forge.example.test:3000/git/api/v1/repos/own/repo')
        Check 'an http remote is refused (the token would travel in clear)' (ThrewMatch { Get-ForgejoRemote 'http://forge.example.test/own/repo.git' } 'https')
        Check 'a remote with no owner and repo is refused' (ThrewMatch { Get-ForgejoRemote 'https://forge.example.test/repo.git' } 'owner')
        Check 'no host name is hard-coded in the script or the library' (-not (Select-String -Path $fjScript, (Join-Path $here 'publish-lib.ps1') -Pattern 'forgejo\.[a-z]|\.ts\.net|\.internal' -Quiet))

        # guards
        $S = New-FakeState $c1
        $p = & $fjP; $p.Version = '1.2.3'
        $r = RunFj $p $S
        Check 'a final version is refused without -AllowFinal and nothing is called' ($r.Exit -ne 0 -and $r.Out -match 'owner' -and $S.Calls.Count -eq 0)
        $p = & $fjP; $p.DryRun = $true
        $r = RunFj $p $S { throw 'no network in a dry run' }
        Check 'dry run: no network call, plan printed, exit 0' ($r.Exit -eq 0 -and $r.Out -match 'DRY RUN' -and $r.Out -match 'would upload' -and $r.Out -match 'prerelease=true' -and -not $r.Out.Contains('SENTINEL'))

        # happy path (rc)
        $S = New-FakeState $c1
        $r = RunFj (& $fjP) $S
        $pubd = @($S.Releases)[0]
        Check "an rc release is mirrored: draft, all $($d3files.Count) files uploaded, then published (exit $($r.Exit))" ($r.Exit -eq 0 -and $S.Uploaded.Count -eq $d3files.Count -and $S.Created.draft -eq $true -and $pubd.draft -eq $false)
        Check 'rc: prerelease=true on create and on publish; same name and the template notes; target is the tag commit' ($S.Created.prerelease -eq $true -and $S.Patch.prerelease -eq $true -and $S.Created.name -ceq "NekoTerm $ver" -and $S.Created.body -match 'minisign -Vm' -and $S.Created.target_commitish -ceq $c1)
        Check 'the publish (PATCH) is the last call, after every download-back' ($S.Calls[$S.Calls.Count - 1] -like 'PATCH *' -and @($S.Calls | Where-Object { $_ -like 'GET https://forge.example.test/attachments/*' }).Count -eq $d3files.Count)
        Check 'the token and the remote credentials are not in the output, any URL or any call' (-not $r.Out.Contains($fjTok) -and -not $r.Out.Contains('SENTINEL') -and -not ($S.Calls -join ' ').Contains('SENTINEL'))

        # final: prerelease=false
        $S = New-FakeState $c1
        $p = & $fjP; $p.UploadDir = $dirF; $p.Version = '1.2.3'; $p.AllowFinal = $true
        $r = RunFj $p $S
        Check "a final version with -AllowFinal is mirrored with prerelease=false (exit $($r.Exit))" ($r.Exit -eq 0 -and $S.Created.prerelease -eq $false -and $S.Patch.prerelease -eq $false)

        # tag checks
        $r = RunFj (& $fjP) (New-FakeState $null)
        Check 'a tag missing on Forgejo is refused before anything is created' ($r.Exit -ne 0 -and $r.Out -match 'does\s+not\s+exist\s+on\s+Forgejo')
        $S = New-FakeState $c2; $r = RunFj (& $fjP) $S
        Check 'a tag on another commit is refused' ($r.Exit -ne 0 -and $r.Out -match 'points\s+at' -and -not @($S.Calls | Where-Object { $_ -like 'POST *' }))

        # existing releases
        $S = New-FakeState $c1; [void](Add-FakeRelease $S $false @($d3files.Name))
        $r = RunFj (& $fjP) $S
        Check 'an existing published release is refused and nothing is posted' ($r.Exit -ne 0 -and $r.Out -match 'already\s+published' -and -not @($S.Calls | Where-Object { $_ -like 'POST *' -or $_ -like 'PATCH *' }))
        $S = New-FakeState $c1; [void](Add-FakeRelease $S $true @())
        $r = RunFj (& $fjP) $S
        Check 'an existing draft is refused without -ReplaceMissingAssets' ($r.Exit -ne 0 -and $r.Out -match 'draft\s+release' -and $S.Uploaded.Count -eq 0)

        $S = New-FakeState $c1; $have = @($d3files.Name)[0..1]; $rel = Add-FakeRelease $S $true $have
        $p = & $fjP; $p.ReplaceMissingAssets = $true
        $r = RunFj $p $S
        Check "-ReplaceMissingAssets uploads only the missing assets and publishes the draft (exit $($r.Exit))" ($r.Exit -eq 0 -and $S.Uploaded.Count -eq ($d3files.Count - 2) -and -not ($S.Uploaded | Where-Object { $_ -in $have }) -and $rel.draft -eq $false -and $S.Created -eq $null)
        $S = New-FakeState $c1; $rel = Add-FakeRelease $S $true @($d3files.Name)[0..1] @($d3files.Name)[1]
        $r = RunFj $p $S
        Check 'a differing existing asset is refused, never overwritten, and nothing is uploaded' ($r.Exit -ne 0 -and $r.Out -match 'differs' -and $S.Uploaded.Count -eq 0 -and $rel.draft -eq $true -and -not @($S.Calls | Where-Object { $_ -like 'PATCH *' }))
        $S = New-FakeState $c1; $rel = Add-FakeRelease $S $false @($d3files.Name)[0..1]
        $r = RunFj $p $S
        Check 'a published release gets its missing assets and stays published (no PATCH)' ($r.Exit -eq 0 -and $S.Uploaded.Count -eq ($d3files.Count - 2) -and -not @($S.Calls | Where-Object { $_ -like 'PATCH *' }))

        # checksum mismatch after the upload
        $S = New-FakeState $c1; $S.Corrupt = @($d3files.Name)[2]
        $r = RunFj (& $fjP) $S
        Check 'a checksum mismatch after the upload fails, leaves the draft, never publishes' ($r.Exit -ne 0 -and $r.Out -match 'mismatch' -and $r.Out -match 'still a DRAFT' -and @($S.Releases)[0].draft -eq $true -and -not @($S.Calls | Where-Object { $_ -like 'PATCH *' }))
        Check 'the failure output has no token' (-not $r.Out.Contains($fjTok) -and -not $r.Out.Contains('SENTINEL'))

        # a server error that echoes the token is scrubbed
        $S = New-FakeState $c1
        $r = RunFj (& $fjP) $S (New-FakeForgejo $S $fjTok)
        Check 'an error text that contains the token is scrubbed, and the draft is reported' ($r.Exit -ne 0 -and -not $r.Out.Contains($fjTok) -and $r.Out -match '\*\*\*' -and $r.Out -match 'still a DRAFT')

        # -FromGitHub
        $gbytes = @{}; $gassets = @(); $i = 100
        foreach ($f in $d3files) {
            $i++; $gbytes[$i] = [IO.File]::ReadAllBytes($f.FullName)
            $dg = 'sha256:' + (Get-FileHash -LiteralPath $f.FullName -Algorithm SHA256).Hash.ToLower()
            $gassets += [pscustomobject]@{ id = $i; name = $f.Name; digest = $dg }
        }
        $S = New-FakeState $c2   # the Forgejo tag need not match a local commit record in this mode
        $S.GitHub = @{ TagSha = $c2; TagType = 'commit'; TagCommit = $c2; Bytes = $gbytes; Release = [pscustomobject]@{ tag_name = "v$ver"; draft = $false; name = 'GH name'; body = 'GH notes'; assets = $gassets } }
        $r = RunFj @{ Version = $ver; FromGitHub = $true; RemoteUrl = $remoteCreds; ForgejoHost = 'forge.example.test'; Minisign = $Minisign; Arches = @('arm64'); PubKeyFile = $u.Pub; KeyId = $u.Id } $S
        Check "-FromGitHub mirrors the GitHub assets with its name and notes (exit $($r.Exit))" ($r.Exit -eq 0 -and $S.Uploaded.Count -eq $d3files.Count -and $S.Created.name -ceq 'GH name' -and $S.Created.body -ceq 'GH notes' -and $S.Created.prerelease -eq $true -and @($S.Releases)[0].draft -eq $false)
        $S = New-FakeState $c2
        $badAssets = @($gassets | ForEach-Object { $_.PSObject.Copy() }); $badAssets[0].digest = 'sha256:' + ('0' * 64)
        $S.GitHub = @{ TagSha = $c2; TagType = 'commit'; TagCommit = $c2; Bytes = $gbytes; Release = [pscustomobject]@{ tag_name = "v$ver"; draft = $false; name = 'GH name'; body = 'GH notes'; assets = $badAssets } }
        $r = RunFj @{ Version = $ver; FromGitHub = $true; RemoteUrl = $remoteCreds; ForgejoHost = 'forge.example.test'; Minisign = $Minisign; Arches = @('arm64'); PubKeyFile = $u.Pub; KeyId = $u.Id } $S
        Check '-FromGitHub refuses a download that does not match the GitHub digest, before creating anything' ($r.Exit -ne 0 -and $r.Out -match 'digest' -and -not @($S.Calls | Where-Object { $_ -like 'POST *' }))
        $noDigest = @($gassets | ForEach-Object { [pscustomobject]@{ id = $_.id; name = $_.name } })
        $S = New-FakeState $c2
        $S.GitHub = @{ TagSha = $c2; TagType = 'commit'; TagCommit = $c2; Bytes = $gbytes; Release = [pscustomobject]@{ tag_name = "v$ver"; draft = $false; name = 'GH name'; body = 'GH notes'; assets = $noDigest } }
        $r = RunFj @{ Version = $ver; FromGitHub = $true; RemoteUrl = $remoteCreds; ForgejoHost = 'forge.example.test'; Minisign = $Minisign; Arches = @('arm64'); PubKeyFile = $u.Pub; KeyId = $u.Id } $S
        Check '-FromGitHub without digests just mirrors the files' ($r.Exit -eq 0 -and $r.Out -match 'no SHA-256 digest' -and $S.Uploaded.Count -eq $d3files.Count)
    } finally { $env:FORGEJO_TOKEN = $oldTok }

    # the real HTTP function: the token goes in a header, to the Forgejo host only
    $script:seenRest = @()
    function global:Invoke-RestMethod { param([string]$Method, [string]$Uri, $Headers, $Body, $ContentType, $Form, $OutFile, $TimeoutSec) $script:seenRest += [pscustomobject]@{ Uri = $Uri; Headers = $Headers; Form = $Form }; $null }
    try {
        $inv = New-HttpInvoker $fjBase $fjTok ''
        [void](& $inv -Method GET -Url "$fjApi/releases?per_page=100")
        [void](& $inv -Method POST -Url "$fjApi/releases/1/assets?name=a" -InFile (Join-Path $dir3 $d3files[0].Name))
        [void](& $inv -Method GET -Url 'https://api.github.com/repos/o/r/releases/tags/v1')
        Check 'the Forgejo token is sent as an Authorization header only' ($script:seenRest[0].Headers.Authorization -ceq "token $fjTok" -and -not $script:seenRest[0].Uri.Contains($fjTok) -and -not $script:seenRest[1].Uri.Contains($fjTok))
        Check 'an upload is a multipart form with the file' ($script:seenRest[1].Form.attachment.Name -ceq $d3files[0].Name)
        Check 'the Forgejo token is not sent to GitHub' (-not $script:seenRest[2].Headers.ContainsKey('Authorization'))
        Check 'a request to any other host is refused' (ThrewMatch { & $inv -Method GET -Url 'https://elsewhere.example.test/x' } 'unexpected host')
    } finally { Remove-Item Function:\Invoke-RestMethod -ErrorAction SilentlyContinue }

    # the GitHub script: -Forgejo is optional and only chains the mirror
    $gp = @('-Dir', $dir3, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-WindowsOnly', '-NoBackgrounds', '-DryRun', '-ExpectedCommit', $c1, '-PubKeyFile', $u.Pub, '-KeyId', $u.Id)
    $r = Run 'publish-github-release.ps1' $gp
    Check 'publish-github-release.ps1 without -Forgejo does not mention the mirror' ($r.Exit -eq 0 -and $r.Out -notmatch 'Forgejo')
    $r = Run 'publish-github-release.ps1' @('-Dir', $dir3, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-NoBackgrounds', '-DryRun', '-ExpectedCommit', $c1, '-PubKeyFile', $u.Pub, '-KeyId', $u.Id)
    Check 'publish-github-release.ps1 refuses a release without macOS or Linux files unless -WindowsOnly is given' ($r.Exit -ne 0 -and $r.Out -match 'WindowsOnly' -and $r.Out -notmatch 'DRY RUN')
    $r = Run 'publish-github-release.ps1' @('-Dir', $dir3, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-WindowsOnly', '-MacOsArches', 'arm64', '-NoBackgrounds', '-DryRun')
    Check '-WindowsOnly together with -MacOsArches is refused' ($r.Exit -ne 0 -and $r.Out -match 'together')

    # ---- 15. review fixes: host rules, redirects, rebased downloads, paging, FromGitHub checks, preflight, mirror wrapper
    $env:FORGEJO_TOKEN = $fjTok
    try {
        # B1: host rules
        foreach ($bad in 'https://github.com/o/r.git', 'https://api.github.com/o/r', 'https://objects.githubusercontent.com/o/r', 'https://sub.github.com/o/r', 'git@github.com:o/r.git', 'ssh://git@github.com/o/r.git', 'https://GitHub.com:443/o/r') {
            Check "a GitHub host is refused as the Forgejo base: $($bad -replace '^[a-z]+://|git@', '')" (ThrewMatch { Get-ForgejoRemote $bad } 'GitHub')
        }
        Check 'a look-alike host that is not a sub-domain is not refused' (Ok { (Get-ForgejoRemote 'https://notgithub.com.example.test/o/r').Owner -ceq 'o' })
        Check 'a host with a space or an underscore is refused' ((ThrewMatch { Get-ForgejoRemote 'https://for ge.example.test/o/r' } 'host') -and (ThrewMatch { Get-ForgejoRemote 'https://forge_x.example.test/o/r' } 'host'))
        Check 'the host is lower-cased' (Ok { (Get-ForgejoRemote 'https://FORGE.Example.Test/own/repo').Base -ceq $fjBase })
        Check 'an IPv6 literal host is accepted' (Ok { (Get-ForgejoRemote 'https://[::1]:3000/own/repo').Base -ceq 'https://[::1]:3000' })
        Check 'a pin that matches (any case, as host or URL) is accepted' ((Ok { (Get-ForgejoRemote $remoteCreds 'forge.example.test').Owner -ceq 'own' }) -and (Ok { (Get-ForgejoRemote $remoteCreds 'https://FORGE.example.test').Owner -ceq 'own' }))
        Check 'a pin that does not match the remote host is refused' (ThrewMatch { Get-ForgejoRemote $remoteCreds 'other.example.test' } 'pin')
        $pp = & $fjP; $pp.ForgejoHost = 'other.example.test'; $r = RunFj $pp (New-FakeState $c1)
        Check 'the script refuses a remote that does not match -ForgejoHost, before any call' ($r.Exit -ne 0 -and $r.Out -match 'pin')

        # redirects, with the real HTTP function and a mocked Invoke-RestMethod
        $global:rmCalls = @(); $global:rmPlan = @()
        function global:Invoke-RestMethod {
            param([string]$Method, [string]$Uri, $Headers, $Body, $ContentType, $Form, $OutFile, $TimeoutSec, $MaximumRedirection, [switch]$SkipHttpErrorCheck, $StatusCodeVariable, $ResponseHeadersVariable)
            $global:rmCalls += [pscustomobject]@{ Uri = $Uri; Headers = $Headers; MaxRedir = $MaximumRedirection; Skip = [bool]$SkipHttpErrorCheck }
            $i = $global:rmCalls.Count - 1
            $resp = if ($i -lt $global:rmPlan.Count) { $global:rmPlan[$i] } else { $global:rmPlan[-1] }
            # The invoker lives in a closure (its own module): set the variables the real cmdlet would set, in that module.
            if ($StatusCodeVariable) { & $global:rmMod { param($n, $v) Set-Variable -Name $n -Value $v -Scope 1 } $StatusCodeVariable ([int]$resp.Code) }
            if ($ResponseHeadersVariable) { & $global:rmMod { param($n, $v) Set-Variable -Name $n -Value $v -Scope 1 } $ResponseHeadersVariable @{ Location = @($resp["Location"]) } }
            if ($OutFile -and $resp.Code -lt 300) { [IO.File]::WriteAllBytes($OutFile, [byte[]](1, 2, 3)) }
            $null
        }
        try {
            $inv = New-HttpInvoker $fjBase 'fjtoken-SENT' 'ghtoken-SENT'; $global:rmMod = $inv.Module
            $global:rmCalls = @(); $global:rmPlan = @(@{ Code = 200 })
            [void](& $inv -Method GET -Url 'https://api.github.com/repos/o/r/releases/tags/v1')
            Check 'the GitHub token goes to api.github.com only (downloads are tested against real sockets below)' ($global:rmCalls[0].Headers.Authorization -ceq 'Bearer ghtoken-SENT')
            $global:rmCalls = @(); $global:rmPlan = @(@{ Code = 200 })
            [void](& $inv -Method GET -Url "$fjApi/releases/1")
            Check 'the GitHub token is never sent to the Forgejo host' ($global:rmCalls[0].Headers.Authorization -ceq 'token fjtoken-SENT' -and -not (($global:rmCalls[0].Headers | Out-String).Contains('ghtoken')))
            $global:rmCalls = @(); $global:rmPlan = @(@{ Code = 302; Location = 'https://objects.example.test/x' })
            Check 'an API call (no file) that is redirected is refused' (ThrewMatch { & $inv -Method GET -Url "$fjApi/releases/1" } 'redirect')
        } finally { Remove-Item Function:\Invoke-RestMethod -ErrorAction SilentlyContinue }

        # the real HTTP function against real sockets: two local listeners (the second one stands for the signed storage host that
        # GitHub and Forgejo redirect to). The cmdlet mocks above cannot show how the real cmdlets treat a 302 with a file download.
        $srvScript = {
            param([int]$Port, [int]$Other, [byte[]]$Blob, $Log)
            $l = [System.Net.HttpListener]::new(); $l.Prefixes.Add("http://127.0.0.1:$Port/"); $l.Start()
            try {
                while ($true) {
                    $c = $l.GetContext(); $rq = $c.Request; $rs = $c.Response
                    $path = $rq.Url.AbsolutePath
                    [void]$Log.Add([pscustomobject]@{ Port = $Port; Path = $path; Auth = [string]$rq.Headers['Authorization'] })
                    if ($path -eq '/stop') { $rs.StatusCode = 200; $rs.Close(); break }
                    switch ($path) {
                        '/dl'      { $rs.StatusCode = 302; $rs.RedirectLocation = "http://127.0.0.1:$Other/blob?sig=1" }
                        '/rel'     { $rs.StatusCode = 302; $rs.RedirectLocation = '/blob' }
                        '/plain'   { $rs.StatusCode = 302; $rs.RedirectLocation = 'http://objects.example.test/blob' }
                        '/loop'    { $rs.StatusCode = 302; $rs.RedirectLocation = "http://127.0.0.1:$Port/loop" }
                        '/blob'    { $rs.StatusCode = 200; $rs.ContentLength64 = $Blob.Length; $rs.OutputStream.Write($Blob, 0, $Blob.Length) }
                        default    { $rs.StatusCode = 404 }
                    }
                    $rs.Close()
                }
            } finally { $l.Stop(); $l.Close() }
        }
        $freePort = { $t = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 0); $t.Start(); $p = $t.LocalEndpoint.Port; $t.Stop(); $p }
        $pA = & $freePort; $pB = & $freePort
        $lbBlob = [byte[]]::new(300000); [System.Random]::new(7).NextBytes($lbBlob)
        $lbLog = [System.Collections.ArrayList]::Synchronized([System.Collections.ArrayList]::new())
        $srvs = foreach ($pp in @(@($pA, $pB), @($pB, $pA))) {
            $ps = [powershell]::Create(); [void]$ps.AddScript($srvScript).AddArgument($pp[0]).AddArgument($pp[1]).AddArgument($lbBlob).AddArgument($lbLog)
            [pscustomobject]@{ Ps = $ps; Handle = $ps.BeginInvoke(); Port = $pp[0] }
        }
        try {
            Start-Sleep -Milliseconds 500
            $lbBase = "http://127.0.0.1:$pA"
            $inv = New-HttpInvoker $lbBase 'fjtoken-LOOP' 'ghtoken-LOOP' -AllowLoopbackHttp
            $lbOut = Join-Path $work 'loop-dl.bin'
            $lbLog.Clear()
            $e = $null; try { [void](& $inv -Method GET -Url "$lbBase/dl" -OutFile $lbOut -Accept 'application/octet-stream') } catch { $e = $_.Exception.Message }
            $script:last = "error: $e"
            Check 'a real download that is answered with a 302 reaches the second host and writes the bytes' ($null -eq $e -and (Test-Path -LiteralPath $lbOut) -and (Get-FileSha256 $lbOut) -ceq ([BitConverter]::ToString([Security.Cryptography.SHA256]::HashData($lbBlob)).Replace('-', '').ToLowerInvariant()))
            $hopA = @($lbLog | Where-Object { $_.Port -eq $pA -and $_.Path -eq '/dl' }); $hopB = @($lbLog | Where-Object { $_.Port -eq $pB -and $_.Path -eq '/blob' })
            Check 'the Forgejo token went to the first hop only, and no Authorization header reached the second host' ($hopA.Count -eq 1 -and $hopA[0].Auth -ceq 'token fjtoken-LOOP' -and $hopB.Count -eq 1 -and -not $hopB[0].Auth)
            $lbLog.Clear(); Remove-Item -LiteralPath $lbOut -ErrorAction SilentlyContinue
            $e = $null; try { [void](& $inv -Method GET -Url "$lbBase/rel" -OutFile $lbOut) } catch { $e = $_.Exception.Message }
            $script:last = "error: $e"
            Check 'a relative Location on the same host is followed with the token' ($null -eq $e -and (Get-Item -LiteralPath $lbOut).Length -eq $lbBlob.Length -and @($lbLog | Where-Object { $_.Path -eq '/blob' })[0].Auth -ceq 'token fjtoken-LOOP')
            Check 'a redirect to a plain http address that is not loopback is refused' (ThrewMatch { & $inv -Method GET -Url "$lbBase/plain" -OutFile $lbOut } 'non-https')
            $lbLog.Clear()
            Check 'a redirect loop is refused after 6 requests' ((ThrewMatch { & $inv -Method GET -Url "$lbBase/loop" -OutFile $lbOut } 'too many redirects') -and $lbLog.Count -eq 6)
            Check 'a 404 on a real download is an HTTP 404 exception' (Ok { try { & $inv -Method GET -Url "$lbBase/nothing" -OutFile $lbOut; $false } catch { Test-HttpNotFound $_.Exception } })
            $inv2 = New-HttpInvoker $lbBase 'fjtoken-LOOP' ''
            Check 'plain http to loopback is refused unless the test switch is given' (ThrewMatch { & $inv2 -Method GET -Url "$lbBase/dl" -OutFile $lbOut } 'unexpected host')
        } finally {
            foreach ($s in $srvs) { try { [void][System.Net.Http.HttpClient]::new().GetAsync("http://127.0.0.1:$($s.Port)/stop").GetAwaiter().GetResult() } catch { } }
            foreach ($s in $srvs) { [void]$s.Handle.AsyncWaitHandle.WaitOne(5000); try { $s.Ps.Stop() } catch { }; $s.Ps.Dispose() }
        }
        # rebased download URL, and the fallback to the asset endpoint
        $S = New-FakeState $c1; $S.Root = 'https://FORGE.example.test:3000'
        $r = RunFj (& $fjP) $S
        Check "a ROOT_URL that differs in case and port: downloads are rebased on the remote's base (exit $($r.Exit))" ($r.Exit -eq 0 -and -not @($S.Calls | Where-Object { $_ -like "*:3000*" -or $_ -clike "*FORGE*" }))
        $S = New-FakeState $c1; $S.Hide404 = $true
        $r = RunFj (& $fjP) $S
        Check "a 404 on the download URL falls back to the asset endpoint (exit $($r.Exit))" ($r.Exit -eq 0 -and @($S.Calls | Where-Object { $_ -match '^GET .*/releases/\d+/assets/\d+$' }).Count -eq $d3files.Count)

        # release lookup: paging and escaping
        $S = New-FakeState $c1
        foreach ($i in 1..110) { [void](Add-FakeRelease $S $false @() '' "v0.0.$i") }
        [void](Add-FakeRelease $S $true @())
        $r = RunFj (& $fjP) $S
        Check 'a draft on the third page of the release list is found and refused' ($r.Exit -ne 0 -and $r.Out -match 'draft\s+release' -and @($S.Calls | Where-Object { $_ -like '*page=3' }).Count -eq 1 -and $S.Uploaded.Count -eq 0)
        $seenUrls = [System.Collections.ArrayList]::new()
        $getRec = { param($url) [void]$seenUrls.Add($url); if ($url -like '*/releases/tags/*') { throw [System.Net.Http.HttpRequestException]::new('Not Found', $null, [System.Net.HttpStatusCode]::NotFound) }; @() }.GetNewClosure()
        [void](Find-ReleaseForTag $getRec 'https://x/api' 'v1+rc.1')
        Check 'the tag is escaped in the lookup URL' ($seenUrls -contains 'https://x/api/releases/tags/v1%2Brc.1')
        # Invoke-RestMethod hands a JSON array back as ONE object (an Object[]), so @(& $Get ...) is a list holding a list.
        # With two or more releases that inner list reached $r.tag_name and StrictMode stopped the publish.
        $nested = { param($url) if ($url -like '*page=1') { , @([pscustomobject]@{ tag_name = 'v0.0.1'; draft = $false }, [pscustomobject]@{ tag_name = 'v0.0.2'; draft = $false }) } elseif ($url -like '*page=*') { , @() } else { throw [System.Net.Http.HttpRequestException]::new('Not Found', $null, [System.Net.HttpStatusCode]::NotFound) } }
        $err = $null; $hit = $null; try { $hit = Find-ReleaseForTag $nested 'https://x/api' 'v0.0.2' } catch { $err = $_ }
        Check "a release list handed back as one array object is searched, not refused (error: $err)" ($null -eq $err -and $hit -and $hit.tag_name -eq 'v0.0.2')
        $err = $null; $hit = 'x'; try { $hit = Find-ReleaseForTag $nested 'https://x/api' 'v9.9.9' } catch { $err = $_ }
        Check "a tag missing from a list handed back as one array object is reported as no release (error: $err)" ($null -eq $err -and $null -eq $hit)

        # -FromGitHub: signatures, GitHub tag commit, notes, odd names
        $fgP = { @{ Version = $ver; FromGitHub = $true; RemoteUrl = $remoteCreds; ForgejoHost = 'forge.example.test'; Minisign = $Minisign; Arches = @('arm64'); PubKeyFile = $u.Pub; KeyId = $u.Id } }
        $mkGh = {
            param($S, $Bytes, $Assets, $TagSha, $TagType, $TagCommit)
            $S.GitHub = @{ TagSha = $TagSha; TagType = $TagType; TagCommit = $TagCommit; Bytes = $Bytes; Release = [pscustomobject]@{ tag_name = "v$ver"; draft = $false; name = 'GH name'; body = 'GH notes'; assets = $Assets } }
        }
        $gb = @{}; $ga = @(); $k = 200
        foreach ($f in $d3files) { $k++; $gb[$k] = [IO.File]::ReadAllBytes($f.FullName); $ga += [pscustomobject]@{ id = $k; name = $f.Name; digest = 'sha256:' + (Get-FileHash -LiteralPath $f.FullName -Algorithm SHA256).Hash.ToLower() } }
        $r = RunFj ((& $fgP) + @{ Notes = 'mine' }) (New-FakeState $c2)
        Check '-Notes together with -FromGitHub is refused' ($r.Exit -ne 0 -and $r.Out -match 'Notes')
        $S = New-FakeState $c2; & $mkGh $S $gb $ga $c2 'commit' $c2
        $r = RunFj (& $fgP) $S
        Check "-FromGitHub verifies the signatures of the downloaded set and mirrors it (exit $($r.Exit))" ($r.Exit -eq 0 -and $r.Out -match 'All 3 signatures verify' -and $S.Uploaded.Count -eq $d3files.Count)
        $S = New-FakeState $c2; & $mkGh $S $gb $ga $c2 'tag' $c2
        $r = RunFj (& $fgP) $S
        Check 'an annotated GitHub tag is followed to its commit' ($r.Exit -eq 0 -and @($S.Calls | Where-Object { $_ -like '*/git/tags/*' }).Count -eq 1)
        $S = New-FakeState $c2; & $mkGh $S $gb $ga $c1 'commit' $c1
        $r = RunFj (& $fgP) $S
        Check '-FromGitHub refuses when the GitHub tag commit differs from the Forgejo tag commit, before creating anything' ($r.Exit -ne 0 -and $r.Out -match 'differ' -and -not @($S.Calls | Where-Object { $_ -like 'POST *' }))
        $tam = @{}; foreach ($kk in $gb.Keys) { $tam[$kk] = $gb[$kk] }
        $tam[201] = $gb[201] + [byte]9
        $ga2 = @($ga | ForEach-Object { $_.PSObject.Copy() }); $ga2[0].digest = 'sha256:' + ([BitConverter]::ToString([Security.Cryptography.SHA256]::HashData($tam[201])) -replace '-', '').ToLower()
        $S = New-FakeState $c2; & $mkGh $S $tam $ga2 $c2 'commit' $c2
        $r = RunFj (& $fgP) $S
        Check '-FromGitHub refuses a tampered file (digest fine, signature not), before creating anything' ($r.Exit -ne 0 -and $r.Out -match 'FAILED' -and -not @($S.Calls | Where-Object { $_ -like 'POST *' }))
        $gb3 = @{}; foreach ($kk in $gb.Keys) { $gb3[$kk] = $gb[$kk] }; $gb3[999] = [byte[]](1, 2, 3)
        $ga3 = @($ga) + [pscustomobject]@{ id = 999; name = 'SHA256SUMS.txt'; digest = 'sha256:' + ([BitConverter]::ToString([Security.Cryptography.SHA256]::HashData($gb3[999])) -replace '-', '').ToLower() }
        $S = New-FakeState $c2; & $mkGh $S $gb3 $ga3 $c2 'commit' $c2
        $r = RunFj (& $fgP) $S
        Check 'an extra asset on the GitHub release is mirrored too and does not break the signature check' ($r.Exit -eq 0 -and $S.Uploaded.Count -eq ($d3files.Count + 1) -and $S.Uploaded -contains 'SHA256SUMS.txt')
        $ga4 = @($ga) + [pscustomobject]@{ id = 998; name = "bad`e[31mname.txt"; digest = '' }
        $S = New-FakeState $c2; & $mkGh $S $gb $ga4 $c2 'commit' $c2
        $r = RunFj (& $fgP) $S
        Check 'an asset name with a control character is refused' ($r.Exit -ne 0 -and $r.Out -match 'unsafe' -and -not $r.Out.Contains([string][char]27))

        # printing: control and ANSI characters from the server are removed
        Check 'Hide-Secret strips ANSI sequences and control characters' ((Hide-Secret "a`e[31mred`e[0m`u{7}b`u{85}c" @()) -ceq 'aredbc')
        $S = New-FakeState $c1
        $rr = RunFj (& $fjP) $S
        $S2 = New-FakeState $c1
        $inner = New-FakeForgejo $S2
        $evil = { param($Method, $Url, $Body = $null, $InFile = '', $OutFile = '', $Accept = '') $x = & $inner -Method $Method -Url $Url -Body $Body -InFile $InFile -OutFile $OutFile -Accept $Accept; if ($Method -eq 'PATCH') { $x.html_url = "https://forge.example.test/own/repo/releases/tag/`e[31mevil`e[0m" }; $x }.GetNewClosure()
        $r = RunFj (& $fjP) $S2 $evil
        Check 'a published URL with escape characters is printed without them' ($r.Exit -eq 0 -and -not $r.Out.Contains([string][char]27) -and $r.Out -match 'tag/\[31mevil' -eq $false)

        # B2: preflight and the mirror wrapper used by publish-github-release.ps1
        $fjInfo = Get-ForgejoRemote $remoteCreds
        $S = New-FakeState $c1
        Check 'the preflight passes when the tag is on Forgejo at the expected commit' (Ok { Assert-ForgejoPreflight $fjInfo (New-FakeForgejo $S) "v$ver" $c1; $true })
        Check 'the preflight refuses a tag missing on Forgejo' (ThrewMatch { Assert-ForgejoPreflight $fjInfo (New-FakeForgejo (New-FakeState $null)) "v$ver" $c1 } 'does\s+not\s+exist\s+on\s+Forgejo')
        Check 'the preflight refuses a tag at another commit' (ThrewMatch { Assert-ForgejoPreflight $fjInfo (New-FakeForgejo (New-FakeState $c2)) "v$ver" $c1 } 'points\s+at')
        $bad1 = Join-Path $work 'mirror-exit1.ps1'; Set-Content $bad1 'param($Version) Write-Host "mirror says no"; exit 1'
        $bad2 = Join-Path $work 'mirror-throw.ps1'; Set-Content $bad2 'param($Version) throw "boom fjtoken-SENT"'
        $good = Join-Path $work 'mirror-ok.ps1'; Set-Content $good 'param($Version) Write-Host "mirrored"; exit 0'
        $o = & { $script:ok1 = Invoke-ForgejoMirror $bad1 @{ Version = $ver } @('fjtoken-SENT') } *>&1 | Out-String
        Check 'a failing mirror (exit 1) is reported: GitHub stays published, result is false' ((-not $script:ok1) -and $o -match 'GitHub release is published' -and $o -match 'only the Forgejo mirror failed')
        $o = & { $script:ok2 = Invoke-ForgejoMirror $bad2 @{ Version = $ver } @('fjtoken-SENT') } *>&1 | Out-String
        Check 'a throwing mirror is caught, the token is scrubbed, and the same message is shown' ((-not $script:ok2) -and $o -match 'GitHub release is published' -and -not $o.Contains('fjtoken-SENT'))
        $o = & { $script:ok3 = Invoke-ForgejoMirror $good @{ Version = $ver } @() } *>&1 | Out-String
        Check 'a successful mirror returns true' ($script:ok3 -eq $true -and $o -match 'mirrored')

        $gp2 = @{ Dir = $dir3; Version = $ver; Minisign = $Minisign; Arches = @('arm64'); WindowsOnly = $true; NoBackgrounds = $true; DryRun = $true; ExpectedCommit = $c1; PubKeyFile = $u.Pub; KeyId = $u.Id; Forgejo = $true; RemoteUrl = $remoteCreds; ForgejoHost = 'forge.example.test' }
        $ghs = Join-Path $here 'publish-github-release.ps1'
        $runGh = { param($P, $Http) $global:LASTEXITCODE = 0; try { $o = & $ghs @P -HttpInvoker $Http *>&1 | Out-String; $c = $LASTEXITCODE } catch { $o = $_.Exception.Message; $c = 1 }; $script:last = $o; [pscustomobject]@{ Exit = $c; Out = ($o -replace '\s*\r?\n\s*', ' ') } }
        $S = New-FakeState $c1
        $r = & $runGh $gp2 (New-FakeForgejo $S)
        Check "publish-github-release.ps1 -Forgejo -DryRun: preflight reads the tag on Forgejo, then plans the mirror (exit $($r.Exit))" ($r.Exit -eq 0 -and $r.Out -match 'Forgejo mirror \(dry run\)' -and ([regex]::Matches($r.Out, 'would upload')).Count -eq (2 * $d3files.Count) -and @($S.Calls | Where-Object { $_ -like "GET $fjApi/tags/*" }).Count -ge 1 -and -not @($S.Calls | Where-Object { $_ -like 'POST *' -or $_ -like 'PATCH *' }))
        $r = & $runGh $gp2 (New-FakeForgejo (New-FakeState $null))
        Check 'publish-github-release.ps1 -Forgejo refuses (even in a dry run) when the tag is not on Forgejo' ($r.Exit -ne 0 -and $r.Out -match 'does\s+not\s+exist\s+on\s+Forgejo' -and $r.Out -notmatch 'DRY RUN')
        $gp3 = $gp2.Clone(); $gp3.Remote = 'no-such-remote'; $gp3.RemoteUrl = ''; $r = & $runGh $gp3 (New-FakeForgejo $S)
        Check 'publish-github-release.ps1 passes -Remote on (an unknown remote name is reported)' ($r.Exit -ne 0 -and $r.Out -match 'no-such-remote')

        # Child-scope isolation: running publish-forgejo-release.ps1 from a fresh pwsh where publish-lib.ps1 is NOT
        # in the global scope (the way publish-github-release.ps1 -Forgejo invokes it via Invoke-ForgejoMirror).
        # Must exercise Get-RebasedUrl, Test-HttpNotFound (404 fallback), and Get-FileSha256 inside read-back.
        $childHarness = Join-Path $work 'child-scope-forgejo.ps1'
        Set-Content -LiteralPath $childHarness -Encoding UTF8 -Value @'
param([string]$Script, [string]$UploadDir, [string]$Version, [string]$Minisign, [string]$ExpectedCommit, [string]$PubKeyFile, [string]$KeyId)
$ErrorActionPreference = 'Stop'
$state = @{ Blobs = @{}; BlobById = @{}; Releases = [System.Collections.ArrayList]::new(); Next = 10; FallbackHits = 0 }
$mock = {
    param($Method, $Url, $Body = $null, $InFile = '', $OutFile = '', $Accept = '')
    $base = 'https://forge.example.test'
    $api = "$base/api/v1/repos/own/repo"
    if ($Url -like "$api/tags/*") { return [pscustomobject]@{ commit = [pscustomobject]@{ sha = $ExpectedCommit } } }
    if ($Url -like "$api/releases/tags/*" -or $Url -match '/releases\?per_page=') {
        if ($Url -like "$api/releases/tags/*") { throw [System.Net.Http.HttpRequestException]::new('Not Found', $null, [System.Net.HttpStatusCode]::NotFound) }
        return @()
    }
    if ($Method -eq 'POST' -and $Url -eq "$api/releases") {
        $rel = [pscustomobject]@{ id = $state.Next++; tag_name = $Body.tag_name; draft = $Body.draft; prerelease = $Body.prerelease; html_url = "$base/own/repo/releases/tag/$($Body.tag_name)"; assets = [System.Collections.ArrayList]::new() }
        [void]$state.Releases.Add($rel); return $rel
    }
    if ($Method -eq 'POST' -and $Url -match '/releases/(\d+)/assets\?name=(.+)$') {
        $rel = $state.Releases | Where-Object { $_.id -eq [int]$Matches[1] }; $n = [uri]::UnescapeDataString($Matches[2])
        $aid = $state.Next++; $bytes = [IO.File]::ReadAllBytes($InFile)
        $state.Blobs["$base/attachments/$n"] = $bytes; $state.BlobById[$aid] = $bytes
        [void]$rel.assets.Add([pscustomobject]@{ id = $aid; name = $n; browser_download_url = "https://FORGE.example.test:3000/attachments/$n" }); return
    }
    if ($Method -eq 'GET' -and $Url -match '/releases/\d+/assets/(\d+)$') { $state.FallbackHits++; [IO.File]::WriteAllBytes($OutFile, $state.BlobById[[int]$Matches[1]]); return }
    if ($Method -eq 'GET' -and $Url -match '/releases/(\d+)$') { return ($state.Releases | Where-Object { $_.id -eq [int]$Matches[1] }) }
    if ($Method -eq 'GET' -and $state.Blobs.ContainsKey($Url)) {
        if ($state.FallbackHits -eq 0) { throw [System.Net.Http.HttpRequestException]::new('Not Found', $null, [System.Net.HttpStatusCode]::NotFound) }
        [IO.File]::WriteAllBytes($OutFile, $state.Blobs[$Url]); return
    }
    if ($Method -eq 'PATCH' -and $Url -match '/releases/(\d+)$') { $rel = $state.Releases | Where-Object { $_.id -eq [int]$Matches[1] }; $rel.draft = $Body.draft; return $rel }
    throw "unexpected $Method $Url"
}.GetNewClosure()
& {
    & $Script -NoBackgrounds -UploadDir $UploadDir -Version $Version -Minisign $Minisign -Arches @('arm64') `
        -ExpectedCommit $ExpectedCommit -PubKeyFile $PubKeyFile -KeyId $KeyId `
        -RemoteUrl 'https://forge.example.test/own/repo.git' -ForgejoHost 'forge.example.test' `
        -HttpInvoker $mock
}
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
if ($state.FallbackHits -lt 1) { Write-Host 'expected at least one 404 fallback hit'; exit 2 }
'@
        $childOut = & $pwsh -NoProfile -File $childHarness -Script $fjScript -UploadDir $dir3 -Version $ver -Minisign $Minisign -ExpectedCommit $c1 -PubKeyFile $u.Pub -KeyId $u.Id 2>&1 | Out-String
        $childExit = $LASTEXITCODE
        $script:last = $childOut
        Check "publish-forgejo-release.ps1 works in a clean child pwsh scope without global publish-lib functions (exit $childExit)" ($childExit -eq 0 -and $childOut -match 'published on Forgejo:')

        # Sibling closure-scope check: New-HttpInvoker must enforce ErrorActionPreference='Stop' even when
        # called from a child scope while global ErrorActionPreference is the PowerShell default ('Continue').
        $invHarness = Join-Path $work 'child-scope-invoker.ps1'
        Set-Content -LiteralPath $invHarness -Encoding UTF8 -Value @'
param([string]$LibPath, [string]$MissingFile)
$global:ErrorActionPreference = 'Continue'
$script:reachedRest = $false
function global:Invoke-RestMethod { $script:reachedRest = $true; $null }
$threw = $false
& {
    $ErrorActionPreference = 'Stop'
    Set-StrictMode -Version 2.0
    . $LibPath
    $inv = New-HttpInvoker 'https://forge.example.test' 'fjtoken-TEST' ''
    try { [void](& $inv -Method POST -Url 'https://forge.example.test/api/v1/repos/own/repo/releases/1/assets?name=a' -InFile $MissingFile) }
    catch { $script:threw = $true }
}
if (-not $script:threw -or $script:reachedRest) {
    Write-Host "threw=$($script:threw) reachedRest=$($script:reachedRest)"
    exit 1
}
Write-Host 'ok: New-HttpInvoker stopped on missing InFile'
'@
        $invOut = & $pwsh -NoProfile -File $invHarness -LibPath (Join-Path $here 'publish-lib.ps1') -MissingFile (Join-Path $work 'does-not-exist.bin') 2>&1 | Out-String
        $invExit = $LASTEXITCODE
        $script:last = $invOut
        Check "New-HttpInvoker enforces ErrorActionPreference='Stop' in a child scope when global is 'Continue' (exit $invExit)" ($invExit -eq 0 -and $invOut -match 'stopped on missing InFile')

        # no URL literal in the scripts except GitHub's and the fixtures of this test file
        $lits = @(Select-String -Path $fjScript, (Join-Path $here 'publish-lib.ps1'), $ghs -Pattern 'https?://(?!api\.github\.com|github\.com|raw\.githubusercontent\.com/nekoguntai-castle/|jedisct1\.github\.io|\$)[A-Za-z0-9]' | ForEach-Object { $_.Line.Trim() })
        $script:last = $lits -join ' | '
        Check 'no http(s) address is written in the scripts except GitHub (with the README screenshot) and the minisign link' ($lits.Count -eq 0)
    } finally { $env:FORGEJO_TOKEN = $oldTok }

    # ---- 15. Linux files (add-linux-release-assets.ps1): x64 from a fake Forgejo run, arm64 from a fake local build; no network
    $lxBase = 'https://forge.example.test'
    $lxApi = "$lxBase/api/v1/repos/own/repo"
    $lxScript = Join-Path $here 'add-linux-release-assets.ps1'
    Add-Type -AssemblyName System.IO.Compression, System.IO.Compression.FileSystem
    function New-TestZip([string]$Path, [hashtable]$Entries) {
        $z = [IO.Compression.ZipFile]::Open($Path, [IO.Compression.ZipArchiveMode]::Create)
        try { foreach ($k in $Entries.Keys) { $s = $z.CreateEntry($k).Open(); try { $s.Write($Entries[$k], 0, $Entries[$k].Length) } finally { $s.Dispose() } } } finally { $z.Dispose() }
    }
    # A small tarball shaped like scripts/linux/package.sh's. Knobs: Hooks (binary holds the test-hook marker), Machine (ELF
    # e_machine), Outside (an extra entry outside the top folder), Random (not a tarball at all).
    function New-TestTarball([string]$Arch, [hashtable]$K = @{}) {
        if ($K['Random']) { return [byte[]](1..300 | ForEach-Object { Get-Random -Max 256 }) }
        $top = "nekoterm-$ver-linux-$Arch"
        $m = if ($K.ContainsKey('Machine')) { $K['Machine'] } else { @{ x64 = 0x3E; arm64 = 0xB7 }[$Arch] }
        $bin = [byte[]]::new(256);
        $hdr = [byte[]](0x7F, 0x45, 0x4C, 0x46, 2, 1, 1); [Array]::Copy($hdr, $bin, $hdr.Length); $bin[18] = $m; $bin[19] = 0
        $bin[100] = [byte](Get-Random -Max 256)   # files of two cases differ
        if ($K['Hooks']) { $mk = [Text.Encoding]::ASCII.GetBytes('NEKOTERM_UPDATE_TEST_DIR'); [Array]::Copy($mk, 0, $bin, 120, $mk.Length) }
        $ms = [IO.MemoryStream]::new()
        $gz = [IO.Compression.GZipStream]::new($ms, [IO.Compression.CompressionLevel]::Fastest, $true)
        $tw = [Formats.Tar.TarWriter]::new($gz, [Formats.Tar.TarEntryFormat]::Ustar, $true)
        $add = { param($n, [byte[]]$data) $e = [Formats.Tar.UstarTarEntry]::new([Formats.Tar.TarEntryType]::RegularFile, $n); $e.DataStream = [IO.MemoryStream]::new($data); $tw.WriteEntry($e) }
        $tw.WriteEntry([Formats.Tar.UstarTarEntry]::new([Formats.Tar.TarEntryType]::Directory, "$top/"))
        & $add "$top/nekoterm" $bin
        & $add "$top/install-manifest.txt" ([Text.Encoding]::ASCII.GetBytes("NekoTerm-linux-install-manifest 1`nversion=$ver`narch=$Arch`nnekoterm`n"))
        if ($K['Outside']) { & $add 'evil.txt' ([byte[]](1, 2)) }
        $tw.Dispose(); $gz.Dispose()
        $ms.ToArray()
    }
    # Knobs: WrongHash (x64 manifest), FailJob, ExtraEntry (x64 dist zip), OtherSha (run of another commit), Expired,
    # LocalWrongHash, LocalExtraFile, LocalFail.
    function New-LxCase([string]$Name, [hashtable]$K = @{}) {
        $d = New-Assets $Name $ver
        $r = Run '..\ci\sign-release-assets.ps1' @('-Dir', $d, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-KeyId', $u.Id, '-KeyFromStore', '-StorePath', $storeU)
        if ($r.Exit -ne 0) { throw "test setup: signing $Name failed" }
        Set-Content ($d + '.commit.txt') $c1
        $zips = Join-Path $work "$Name-zips"; New-Item -ItemType Directory -Path $zips | Out-Null
        $xName = "NekoTerm-$ver-linux-x64.tar.gz"
        $bytes = New-TestTarball 'x64' $(if ($K['Tar']) { $K['Tar'] } else { @{} })
        $hash = (Get-FileHash -InputStream ([IO.MemoryStream]::new($bytes)) -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($K["WrongHash"]) { $hash = '0' * 64 }
        $e = @{ $xName = $bytes }; if ($K["ExtraEntry"]) { $e['../evil.txt'] = [byte[]](1, 2) }
        New-TestZip (Join-Path $zips 'dist-linux-x64.zip') $e
        New-TestZip (Join-Path $zips 'manifest-linux-x64.zip') @{ 'SHA256SUMS-linux-x64.txt' = [Text.Encoding]::ASCII.GetBytes("$hash  $xName`n") }
        $arts = @(
            [pscustomobject]@{ id = 100; name = 'dist-linux-x64'; expired = [bool]$K["Expired"]; run_id = 7; archive_download_url = "$lxApi/actions/artifacts/100/zip"; file = (Join-Path $zips 'dist-linux-x64.zip') }
            [pscustomobject]@{ id = 101; name = 'manifest-linux-x64'; expired = $false; run_id = 7; archive_download_url = "$lxApi/actions/artifacts/101/zip"; file = (Join-Path $zips 'manifest-linux-x64.zip') }
        )
        $jobs = @([pscustomobject]@{ name = 'build linux x64'; status = $(if ($K["FailJob"]) { 'failure' } else { 'success' }) })
        $run = [pscustomobject]@{ id = 7; index_in_repo = 3; workflow_id = 'release.yml'; event = 'push'; commit_sha = $(if ($K["OtherSha"]) { $c2 } else { $c1 }); status = 'success'; html_url = "$lxBase/own/repo/actions/runs/3" }
        $S = @{ Calls = [System.Collections.ArrayList]::new(); Built = [System.Collections.ArrayList]::new() }; $fapi = $lxApi
        $http = {
            param($Method, $Url, $Body = $null, $InFile = '', $OutFile = '', $Accept = '')
            [void]$S.Calls.Add("$Method $Url")
            if ($Method -ne 'GET') { throw "unexpected $Method" }
            if ($Url -like "$fapi/actions/runs?event=push&workflow_id=release.yml&head_sha=*") { return [pscustomobject]@{ workflow_runs = @($run) } }
            if ($Url -eq "$fapi/actions/runs/7/jobs") { return @($jobs) }   # Forgejo answers with a plain array; unrolled like the real invoker's result
            if ($Url -eq "$fapi/actions/runs/7/artifacts") { return $arts }
            $a = @($arts | Where-Object { $_.archive_download_url -eq $Url })
            if ($a.Count -eq 1 -and $OutFile) { Copy-Item -LiteralPath $a[0].file -Destination $OutFile; return }
            throw "unexpected request $Method $Url"
        }.GetNewClosure()
        $local = {
            param([string]$Arch, [string]$Commit, [string]$WorkDir, [string]$OutDir)
            [void]$S.Built.Add("$Arch $Commit $(Test-Path -LiteralPath $OutDir -PathType Container)")
            if ($K["LocalFail"]) { throw 'the local linux-arm64 build failed (docker exit 1)' }
            $n = "NekoTerm-$ver-linux-$Arch.tar.gz"
            $b = New-TestTarball $Arch $(if ($K['LocalTar']) { $K['LocalTar'] } else { @{} })
            [IO.File]::WriteAllBytes((Join-Path $OutDir $n), $b)
            $h = (Get-FileHash -LiteralPath (Join-Path $OutDir $n) -Algorithm SHA256).Hash.ToLowerInvariant()
            if ($K["LocalWrongHash"]) { $h = 'f' * 64 }
            Set-Content -LiteralPath (Join-Path $OutDir "SHA256SUMS-linux-$Arch.txt") "$h  $n"
            if ($K["LocalExtraFile"]) { Set-Content -LiteralPath (Join-Path $OutDir 'other.txt') 'x' }
        }.GetNewClosure()
        [pscustomobject]@{ Dir = $d; Http = $http; Local = $local; S = $S }
    }
    function RunLx($Case, [string]$Store = $storeU) {
        $P = @{ Dir = $Case.Dir; Version = $ver; Arches = @('arm64'); Minisign = $Minisign; ExpectedCommit = $c1; PubKeyFile = $u.Pub; KeyId = $u.Id; KeyStorePath = $Store; WaitMinutes = 0; NoBackgrounds = $true; RemoteUrl = 'https://forge.example.test/own/repo.git'; ForgejoHost = 'forge.example.test' }
        $global:LASTEXITCODE = 0
        $oldTmp = $env:TMP; $oldTemp = $env:TEMP; $env:TMP = $runTmp; $env:TEMP = $runTmp
        try { $o = & $lxScript @P -HttpInvoker $Case.Http -LocalBuilder $Case.Local *>&1 | Out-String; $code = $LASTEXITCODE } catch { $o = $_.Exception.Message; $code = 1 }
        finally { $env:TMP = $oldTmp; $env:TEMP = $oldTemp }
        $o = $o -replace '\s*\r?\n\s*', ' '; $script:last = $o
        [pscustomobject]@{ Exit = $code; Out = $o; Files = @(Get-ChildItem -LiteralPath $Case.Dir -File | ForEach-Object Name) }
    }
    $stages = { @(Get-ChildItem $runTmp -Filter 'nekoterm-linux-assets-*' -ErrorAction SilentlyContinue).Count }
    $lx = New-LxCase 'lx-ok'
    $r = RunLx $lx
    Check "add-linux-release-assets.ps1 fetches x64, builds arm64, checks and signs both (exit $($r.Exit))" ($r.Exit -eq 0 -and $r.Files.Count -eq 10 -and $r.Files -ccontains "NekoTerm-$ver-linux-x64.tar.gz.minisig" -and $r.Files -ccontains "NekoTerm-$ver-linux-arm64.tar.gz.minisig")
    Check 'the local build ran once, for arm64, at the tag''s commit, into its output folder' (($lx.S.Built -join '|') -ceq "arm64 $c1 True")
    $vOk = try { & (Join-Path $here '..\ci\verify-release-assets.ps1') -Dir $lx.Dir -Version $ver -Minisign $Minisign -Arches @('arm64') -LinuxArches @('x64', 'arm64') -KeyId $u.Id -PubKeyFile $u.Pub *>&1 | Out-Null; $true } catch { $script:last = $_.Exception.Message; $false }
    Check 'the folder then verifies as one Windows and Linux release' $vOk
    Check 'it made only GET requests to the Forgejo API and left no staging folder' (-not @($lx.S.Calls | Where-Object { $_ -notlike "GET $lxApi/*" }) -and (& $stages) -eq 0)
    $r = RunLx $lx
    Check 'running it again on the same folder is refused (the files are already there)' ($r.Exit -ne 0 -and $r.Files.Count -eq 10)
    $r = RunLx (New-LxCase 'lx-hash' @{ WrongHash = $true })
    Check 'a file that does not match the run manifest is refused and nothing is added' ($r.Exit -ne 0 -and $r.Out -match "run's\s+manifest\s+says" -and $r.Files.Count -eq 6)
    $c = New-LxCase 'lx-job' @{ FailJob = $true }
    $r = RunLx $c
    Check 'a failed build job is refused before any download or local build' ($r.Exit -ne 0 -and $r.Out -match "job\s+'build linux x64'" -and $r.Files.Count -eq 6 -and $c.S.Built.Count -eq 0)
    $r = RunLx (New-LxCase 'lx-zip' @{ ExtraEntry = $true })
    Check 'an artifact zip with another entry is refused (only the one expected name is taken)' ($r.Exit -ne 0 -and $r.Out -match 'expected\s+only' -and $r.Files.Count -eq 6 -and -not (Test-Path (Join-Path $work 'evil.txt')))
    $r = RunLx (New-LxCase 'lx-sha' @{ OtherSha = $true })
    Check 'a run for another commit is not used' ($r.Exit -ne 0 -and $r.Out -match 'no\s+Forgejo\s+release\s+run')
    $r = RunLx (New-LxCase 'lx-exp' @{ Expired = $true })
    Check 'an expired artifact is refused with what to do' ($r.Exit -ne 0 -and $r.Out -match 'has\s+expired' -and $r.Files.Count -eq 6)
    $r = RunLx (New-LxCase 'lx-lhash' @{ LocalWrongHash = $true })
    Check 'a local build that does not match its own manifest is refused' ($r.Exit -ne 0 -and $r.Out -match 'local\s+build\s+manifest' -and $r.Files.Count -eq 6)
    $r = RunLx (New-LxCase 'lx-lextra' @{ LocalExtraFile = $true })
    Check 'a local build that writes other files is refused' ($r.Exit -ne 0 -and $r.Out -match 'more\s+than\s+expected' -and $r.Files.Count -eq 6)
    $r = RunLx (New-LxCase 'lx-lfail' @{ LocalFail = $true })
    Check 'a failed local build stops it and nothing is added' ($r.Exit -ne 0 -and $r.Out -match 'local\s+linux-arm64\s+build\s+failed' -and $r.Files.Count -eq 6 -and (& $stages) -eq 0)
    $r = RunLx (New-LxCase 'lx-hooks' @{ Tar = @{ Hooks = $true } })
    Check 'a downloaded tarball whose binary has the update test hooks is refused and nothing is added' ($r.Exit -ne 0 -and $r.Out -match 'update\s+test\s+hooks' -and $r.Files.Count -eq 6)
    $r = RunLx (New-LxCase 'lx-arch' @{ Tar = @{ Machine = 0xB7 } })
    Check 'a downloaded x64 tarball holding an arm64 binary is refused' ($r.Exit -ne 0 -and $r.Out -match 'not\s+a\s+64-bit\s+little-endian\s+ELF\s+for\s+x64' -and $r.Files.Count -eq 6)
    $r = RunLx (New-LxCase 'lx-out' @{ LocalTar = @{ Outside = $true } })
    Check 'a tarball with an entry outside its top folder is refused' ($r.Exit -ne 0 -and $r.Out -match 'entry\s+outside' -and $r.Files.Count -eq 6)
    $r = RunLx (New-LxCase 'lx-notar' @{ Tar = @{ Random = $true } })
    Check 'a downloaded file that is not a tarball is refused' ($r.Exit -ne 0 -and $r.Files.Count -eq 6)
    $r = RunLx (New-LxCase 'lx-key') (Join-Path $work 'no-such-store\k.dpapi')
    Check 'when signing fails the added files are removed again (the folder is the Windows set)' ($r.Exit -ne 0 -and $r.Files.Count -eq 6 -and (& $stages) -eq 0)
    Check 'Split-ArchList splits "arm64,x64" and refuses unknown and repeated names' ((& { [string[]]$s = Split-ArchList @("arm64,x64") "x"; $s -join "|" }) -eq "arm64|x64" -and (& { [string[]]$s = Split-ArchList @() "x"; $s.Count }) -eq 0 -and (ThrewMatch { Split-ArchList @('arm64,riscv') 'x' } 'unknown') -and (ThrewMatch { Split-ArchList @('x64', 'x64') 'x' } 'twice'))
    $n2 = Get-ReleaseNotesText $ver 'RWTESTKEY' @('arm64', 'x64') @('arm64', 'x64') @('x64', 'arm64')
    Check 'release notes with macOS and Linux list their files and say the DMG is not notarized' ($n2 -match 'for Windows, macOS and Linux' -and $n2 -match [regex]::Escape("NekoTerm-$ver-macos-x64.dmg") -and $n2 -match [regex]::Escape("NekoTerm-$ver-linux-arm64.tar.gz") -and $n2 -match 'not notarized')
    $n3 = Get-ReleaseNotesText $ver 'RWTESTKEY' @('arm64', 'x64') @() @('x64', 'arm64')
    Check 'release notes with Linux only say Windows and Linux, list both tarballs and name only Linux as untested' ($n3 -match 'for Windows and Linux\.' -and $n3 -match [regex]::Escape("NekoTerm-$ver-linux-arm64.tar.gz") -and $n3 -match 'The Linux builds have not been tested' -and $n3 -notmatch 'macOS|notarized|GitHub Actions')
    Check 'release notes without them stay Windows-only' ((Get-ReleaseNotesText $ver 'RWTESTKEY') -notmatch 'macOS|Linux')

} finally {
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}
if ($script:fail) { Write-Host "`n$script:fail check(s) FAILED" -ForegroundColor Red; exit 1 }
Write-Host "`nAll local-signing checks passed."
