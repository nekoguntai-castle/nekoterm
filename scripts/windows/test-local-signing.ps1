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
    $r = Run 'publish-github-release.ps1' (@('-Dir', $dir3, '-Version', '1.2.3', '-Minisign', $Minisign, '-Arches', 'arm64', '-DryRun'))
    Check 'publish refuses a final version without -AllowFinal' ($r.Exit -ne 0 -and $r.Out -match 'owner')
    # dry run with a correctly signed folder: needs the throwaway public key, so verify through -PubKeyFile
    Set-Content ($dir3 + '.commit.txt') $c1
    $r = Run 'publish-github-release.ps1' @('-Dir', $dir3, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-DryRun', '-ExpectedCommit', $c1, '-PubKeyFile', $u.Pub, '-KeyId', $u.Id)
    Check "publish -DryRun runs the local checks and plans the upload (exit $($r.Exit))" ($r.Exit -eq 0 -and $r.Out -match 'DRY RUN' -and $r.Out -match 'would upload' -and $r.Out -match 'prerelease=true' -and $r.Out -match 'make_latest=false')
    $r = Run 'publish-github-release.ps1' @('-Dir', $dir3, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-DryRun', '-ExpectedCommit', $c1, '-PubKeyFile', $a.Pub, '-KeyId', $u.Id)
    Check 'publish -DryRun refuses signatures that do not match the public key' ($r.Exit -ne 0)
    $r = Run 'publish-github-release.ps1' @('-Dir', $dir3, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-DryRun', '-PubKeyFile', $u.Pub, '-KeyId', $u.Id)
    Check 'publish refuses when the tag does not exist locally' ($r.Exit -ne 0 -and $r.Out -match 'does not exist in this repository')
    $r = Run 'release.ps1' @('-ConptyDir', $work, '-Sign', '-Arch', 'arm64', '-Minisign', $Minisign, '-KeyStorePath', (Join-Path $work 'nostorek.dpapi'))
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
    $r = Run 'publish-github-release.ps1' @('-Dir', $dir3, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-DryRun', '-ExpectedCommit', $c1, '-PubKeyFile', $u.Pub, '-KeyId', $u.Id)
    Check 'publish refuses a folder with no commit record' ($r.Exit -ne 0 -and $r.Out -match 'commit record')
    Set-Content $rec $c2
    $r = Run 'publish-github-release.ps1' @('-Dir', $dir3, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-DryRun', '-ExpectedCommit', $c1, '-PubKeyFile', $u.Pub, '-KeyId', $u.Id)
    Check 'publish refuses a folder built at another commit than the tag' ($r.Exit -ne 0 -and $r.Out -match 'were\s+built\s+at')
    Set-Content $rec $c1
    $r = Run 'publish-github-release.ps1' @('-Dir', $dir3, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-DryRun', '-ExpectedCommit', $c1, '-PubKeyFile', $u.Pub, '-KeyId', $u.Id)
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
    $r = Run 'publish-github-release.ps1' @('-Dir', $dirF, '-Version', '1.2.3', '-AllowFinal', '-Minisign', $Minisign, '-Arches', 'arm64', '-DryRun', '-ExpectedCommit', $c1, '-PubKeyFile', $u.Pub, '-KeyId', $u.Id)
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
    $fjP = { @{ UploadDir = $dir3; Version = $ver; Minisign = $Minisign; Arches = @('arm64'); ExpectedCommit = $c1; PubKeyFile = $u.Pub; KeyId = $u.Id; RemoteUrl = $remoteCreds } }
    function New-FakeState([string]$TagSha) { @{ TagSha = $TagSha; Releases = [System.Collections.ArrayList]::new(); Blobs = @{}; Calls = [System.Collections.ArrayList]::new(); Uploaded = [System.Collections.ArrayList]::new(); Created = $null; Patch = $null; Corrupt = ''; Next = 1; GitHub = $null } }
    function Add-FakeRelease($S, [bool]$Draft, [string[]]$AssetNames, [string]$Differ = '') {
        $rel = [pscustomobject]@{ id = $S.Next++; tag_name = "v$ver"; draft = $Draft; prerelease = $true; name = 'x'; body = 'y'; html_url = "$fjBase/own/repo/releases/tag/v$ver"; assets = [System.Collections.ArrayList]::new() }
        foreach ($n in $AssetNames) {
            $bytes = [IO.File]::ReadAllBytes((Join-Path $dir3 $n)); if ($n -eq $Differ) { $bytes = $bytes + [byte]7 }
            $url = "$fjBase/attachments/pre-$n"; $S.Blobs[$url] = $bytes
            [void]$rel.assets.Add([pscustomobject]@{ id = $S.Next++; name = $n; browser_download_url = $url })
        }
        [void]$S.Releases.Add($rel); $rel
    }
    function New-FakeForgejo($S, [string]$Boom = '') {
        {
            param($Method, $Url, $Body = $null, $InFile = '', $OutFile = '', $Accept = '')
            [void]$S.Calls.Add("$Method $Url")
            $api = 'https://forge.example.test/api/v1/repos/own/repo'
            $nf = { throw [System.Net.Http.HttpRequestException]::new('Not Found', $null, [System.Net.HttpStatusCode]::NotFound) }
            if ($Boom -and $Method -eq 'PATCH') { throw "server said no (token $Boom)" }
            if ($Url.StartsWith('https://api.github.com/')) {
                if ($Url -match '/releases/tags/') { if ($S.GitHub) { return $S.GitHub.Release } else { & $nf } }
                if ($Url -match '/releases/assets/(\d+)$') { [IO.File]::WriteAllBytes($OutFile, $S.GitHub.Bytes[[int]$Matches[1]]); return }
            }
            if ($Url -like "$api/tags/*") { if ($S.TagSha) { return [pscustomobject]@{ commit = [pscustomobject]@{ sha = $S.TagSha } } } else { & $nf } }
            if ($Url -eq "$api/releases?per_page=100") { return @($S.Releases) }
            if ($Url -like "$api/releases/tags/*") { $m = @($S.Releases | Where-Object { -not $_.draft }); if ($m.Count) { return $m[0] } else { & $nf } }
            if ($Method -eq 'POST' -and $Url -eq "$api/releases") {
                $S.Created = $Body
                $rel = [pscustomobject]@{ id = $S.Next++; tag_name = $Body.tag_name; draft = $Body.draft; prerelease = $Body.prerelease; name = $Body.name; body = $Body.body; html_url = "https://forge.example.test/own/repo/releases/tag/$($Body.tag_name)"; assets = [System.Collections.ArrayList]::new() }
                [void]$S.Releases.Add($rel); return $rel
            }
            if ($Method -eq 'POST' -and $Url -match '/releases/(\d+)/assets\?name=(.+)$') {
                $rel = $S.Releases | Where-Object { $_.id -eq [int]$Matches[1] }; $n = [uri]::UnescapeDataString($Matches[2])
                $bytes = [IO.File]::ReadAllBytes($InFile); if ($n -eq $S.Corrupt) { $bytes = $bytes + [byte]1 }
                $u2 = "https://forge.example.test/attachments/$n"; $S.Blobs[$u2] = $bytes; [void]$S.Uploaded.Add($n)
                [void]$rel.assets.Add([pscustomobject]@{ id = $S.Next++; name = $n; browser_download_url = $u2 }); return
            }
            if ($Method -eq 'PATCH' -and $Url -match '/releases/(\d+)$') {
                $rel = $S.Releases | Where-Object { $_.id -eq [int]$Matches[1] }; $S.Patch = $Body
                $rel.draft = $Body.draft; $rel.prerelease = $Body.prerelease; return $rel
            }
            if ($Method -eq 'GET' -and $Url -match '/releases/(\d+)$') { return ($S.Releases | Where-Object { $_.id -eq [int]$Matches[1] }) }
            if ($Method -eq 'GET' -and $S.Blobs.ContainsKey($Url)) { [IO.File]::WriteAllBytes($OutFile, $S.Blobs[$Url]); return }
            throw "unexpected request $Method $Url"
        }.GetNewClosure()
    }
    # Runs the script in this process with the mock. Exit code, and everything it printed.
    function RunFj([hashtable]$P, $S, [scriptblock]$Http = $null) {
        if (-not $Http) { $Http = New-FakeForgejo $S }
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
        Check 'the publish (PATCH) is the last call, after every download-back' ($S.Calls[$S.Calls.Count - 1] -like 'PATCH *' -and ($S.Calls | Where-Object { $_ -like 'GET https://forge.example.test/attachments/*' }).Count -eq $d3files.Count)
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
        Check 'a tag on another commit is refused' ($r.Exit -ne 0 -and $r.Out -match 'points\s+at' -and -not ($S.Calls | Where-Object { $_ -like 'POST *' }))

        # existing releases
        $S = New-FakeState $c1; [void](Add-FakeRelease $S $false @($d3files.Name))
        $r = RunFj (& $fjP) $S
        Check 'an existing published release is refused and nothing is posted' ($r.Exit -ne 0 -and $r.Out -match 'already\s+published' -and -not ($S.Calls | Where-Object { $_ -like 'POST *' -or $_ -like 'PATCH *' }))
        $S = New-FakeState $c1; [void](Add-FakeRelease $S $true @())
        $r = RunFj (& $fjP) $S
        Check 'an existing draft is refused without -ReplaceMissingAssets' ($r.Exit -ne 0 -and $r.Out -match 'draft\s+release' -and $S.Uploaded.Count -eq 0)

        $S = New-FakeState $c1; $have = @($d3files.Name)[0..1]; $rel = Add-FakeRelease $S $true $have
        $p = & $fjP; $p.ReplaceMissingAssets = $true
        $r = RunFj $p $S
        Check "-ReplaceMissingAssets uploads only the missing assets and publishes the draft (exit $($r.Exit))" ($r.Exit -eq 0 -and $S.Uploaded.Count -eq ($d3files.Count - 2) -and -not ($S.Uploaded | Where-Object { $_ -in $have }) -and $rel.draft -eq $false -and $S.Created -eq $null)
        $S = New-FakeState $c1; $rel = Add-FakeRelease $S $true @($d3files.Name)[0..1] @($d3files.Name)[1]
        $r = RunFj $p $S
        Check 'a differing existing asset is refused, never overwritten, and nothing is uploaded' ($r.Exit -ne 0 -and $r.Out -match 'differs' -and $S.Uploaded.Count -eq 0 -and $rel.draft -eq $true -and -not ($S.Calls | Where-Object { $_ -like 'PATCH *' }))
        $S = New-FakeState $c1; $rel = Add-FakeRelease $S $false @($d3files.Name)[0..1]
        $r = RunFj $p $S
        Check 'a published release gets its missing assets and stays published (no PATCH)' ($r.Exit -eq 0 -and $S.Uploaded.Count -eq ($d3files.Count - 2) -and -not ($S.Calls | Where-Object { $_ -like 'PATCH *' }))

        # checksum mismatch after the upload
        $S = New-FakeState $c1; $S.Corrupt = @($d3files.Name)[2]
        $r = RunFj (& $fjP) $S
        Check 'a checksum mismatch after the upload fails, leaves the draft, never publishes' ($r.Exit -ne 0 -and $r.Out -match 'mismatch' -and $r.Out -match 'still a DRAFT' -and @($S.Releases)[0].draft -eq $true -and -not ($S.Calls | Where-Object { $_ -like 'PATCH *' }))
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
        $S.GitHub = @{ Bytes = $gbytes; Release = [pscustomobject]@{ tag_name = "v$ver"; draft = $false; name = 'GH name'; body = 'GH notes'; assets = $gassets } }
        $r = RunFj @{ Version = $ver; FromGitHub = $true; RemoteUrl = $remoteCreds } $S
        Check "-FromGitHub mirrors the GitHub assets with its name and notes (exit $($r.Exit))" ($r.Exit -eq 0 -and $S.Uploaded.Count -eq $d3files.Count -and $S.Created.name -ceq 'GH name' -and $S.Created.body -ceq 'GH notes' -and $S.Created.prerelease -eq $true -and @($S.Releases)[0].draft -eq $false)
        $S = New-FakeState $c2
        $badAssets = @($gassets | ForEach-Object { $_.PSObject.Copy() }); $badAssets[0].digest = 'sha256:' + ('0' * 64)
        $S.GitHub = @{ Bytes = $gbytes; Release = [pscustomobject]@{ tag_name = "v$ver"; draft = $false; name = 'GH name'; body = 'GH notes'; assets = $badAssets } }
        $r = RunFj @{ Version = $ver; FromGitHub = $true; RemoteUrl = $remoteCreds } $S
        Check '-FromGitHub refuses a download that does not match the GitHub digest, before creating anything' ($r.Exit -ne 0 -and $r.Out -match 'digest' -and -not ($S.Calls | Where-Object { $_ -like 'POST *' }))
        $noDigest = @($gassets | ForEach-Object { [pscustomobject]@{ id = $_.id; name = $_.name } })
        $S = New-FakeState $c2
        $S.GitHub = @{ Bytes = $gbytes; Release = [pscustomobject]@{ tag_name = "v$ver"; draft = $false; name = 'GH name'; body = 'GH notes'; assets = $noDigest } }
        $r = RunFj @{ Version = $ver; FromGitHub = $true; RemoteUrl = $remoteCreds } $S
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
    $gp = @('-Dir', $dir3, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-DryRun', '-ExpectedCommit', $c1, '-PubKeyFile', $u.Pub, '-KeyId', $u.Id)
    $r = Run 'publish-github-release.ps1' $gp
    Check 'publish-github-release.ps1 without -Forgejo does not mention the mirror' ($r.Exit -eq 0 -and $r.Out -notmatch 'Forgejo')
    $r = Run 'publish-github-release.ps1' ($gp + '-Forgejo')
    Check "publish-github-release.ps1 -Forgejo -DryRun also plans the mirror (exit $($r.Exit))" ($r.Exit -eq 0 -and $r.Out -match 'Forgejo mirror \(dry run\)' -and ([regex]::Matches($r.Out, 'would upload')).Count -eq (2 * $d3files.Count))

} finally {
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}
if ($script:fail) { Write-Host "`n$script:fail check(s) FAILED" -ForegroundColor Red; exit 1 }
Write-Host "`nAll local-signing checks passed."
