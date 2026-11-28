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
$Minisign = Resolve-Minisign $Minisign
$pwsh = (Get-Process -Id $PID).Path
$work = Join-Path ([IO.Path]::GetTempPath()) ('nekoterm-localsign-test-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $work | Out-Null
$script:fail = 0
function Pass([string]$m) { Write-Host "ok: $m" }
function Fail([string]$m) { if ($script:last) { Write-Host $script:last }; Write-Host "FAIL: $m" -ForegroundColor Red; $script:fail++ }
function Check([string]$m, [bool]$c) { if ($c) { Pass $m } else { Fail $m } }
# Run a script in a child pwsh; returns exit code and all output.
function Run([string]$Script, [string[]]$A) {
    $o = & $pwsh -NoProfile -File (Join-Path $here $Script) @A 2>&1 | Out-String
    $script:last = $o
    [pscustomobject]@{ Exit = $LASTEXITCODE; Out = $o }
}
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
$tempKeys = { @(Get-ChildItem ([IO.Path]::GetTempPath()) -Filter 'nekoterm-signing-*.key' -ErrorAction SilentlyContinue).Count }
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
    Check 'the temporary key file is gone afterwards' ((& $tempKeys) -eq $before)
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
    $r = Run 'publish-github-release.ps1' @('-Dir', $dir3, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-DryRun', '-ExpectedCommit', $c1, '-PubKeyFile', $u.Pub, '-KeyId', $u.Id)
    Check "publish -DryRun runs the local checks and plans the upload (exit $($r.Exit))" ($r.Exit -eq 0 -and $r.Out -match 'DRY RUN' -and $r.Out -match 'would upload' -and $r.Out -match 'prerelease=true' -and $r.Out -match 'make_latest=false')
    $r = Run 'publish-github-release.ps1' @('-Dir', $dir3, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-DryRun', '-ExpectedCommit', $c1, '-PubKeyFile', $a.Pub, '-KeyId', $u.Id)
    Check 'publish -DryRun refuses signatures that do not match the public key' ($r.Exit -ne 0)
    $r = Run 'publish-github-release.ps1' @('-Dir', $dir3, '-Version', $ver, '-Minisign', $Minisign, '-Arches', 'arm64', '-DryRun', '-PubKeyFile', $u.Pub, '-KeyId', $u.Id)
    Check 'publish refuses when the tag does not exist locally' ($r.Exit -ne 0 -and $r.Out -match 'does not exist in this repository')
    $r = Run 'release.ps1' @('-ConptyDir', $work, '-Sign', '-Arch', 'arm64', '-Minisign', $Minisign, '-KeyStorePath', (Join-Path $work 'nostorek.dpapi'))
    Check 'release.ps1 -Sign stops before any build when there is no stored key' ($r.Exit -eq 2 -and $r.Out -match 'no stored signing key')
} finally {
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}
if ($script:fail) { Write-Host "`n$script:fail check(s) FAILED" -ForegroundColor Red; exit 1 }
Write-Host "`nAll local-signing checks passed."
