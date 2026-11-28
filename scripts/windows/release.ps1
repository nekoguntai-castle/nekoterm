<#
.SYNOPSIS
  One command from a clean checkout to a checked NekoTerm Windows package.

.DESCRIPTION
  1. Checks the prerequisites and reports every one that is missing (it never downloads or installs anything):
     Visual Studio Build Tools with the MSVC tools for the target, clang-cl, Windows SDK fxc.exe
     (sets GPUI_FXC_PATH when it is not already set), the Rust target of the toolchain pinned in
     rust-toolchain.toml, and the extracted ConPTY package.
  2. Enters the Visual Studio developer environment for the target in this process and runs
     cargo build --release -p nekoterm --target <triple> (CARGO_TARGET_DIR is honoured).
  3. Runs package.ps1 for that architecture into -OutDir.
  3b. Runs build-setup.ps1: builds crates/nekoterm-setup (static CRT) and appends the zip to it, giving
     NekoTerm-Setup-<version>-<arch>.exe and its .sha256 next to the zip.
  4. With -Smoke: extracts the zip to a temporary folder and runs smoke.ps1 against the extracted
     nekoterm.exe. The smoke test opens a few short windows that close themselves.
  5. Prints a summary (exe size, zip, SHA-256, build time, smoke result). Exit code 0 only if every
     requested step passed; 2 for missing prerequisites, 1 for any other failure.

.PARAMETER Arch       arm64, x64, or all. Default: the architecture of this machine.
.PARAMETER ConptyDir  Extracted Microsoft.Windows.Console.ConPTY nupkg (required). See docs/windows-arm64.md,
                      "conpty.dll and OpenConsole.exe". The script does not download it.
.PARAMETER OutDir     Where the zip and .sha256 are written. Default: <repo>\dist.
.PARAMETER Smoke      Run scripts\windows\smoke.ps1 against the packaged exe. The target must run on this
                      machine (arm64 packages cannot be smoke-tested on an x64 host).
.PARAMETER InstallSmoke  Run scripts\windows\install-smoke.ps1 on the zip: install.ps1 into a throwaway folder (redirected
                      Start Menu, no registry), manifest and shortcut checks, smoke.ps1 and a ConPTY module check against the
                      INSTALLED exe, uninstall.ps1, and a check that user data is untouched. Installer side runs under Windows
                      PowerShell 5.1 (full) and under pwsh (install/uninstall and the ConPTY check only). Opens 4 short windows.
.PARAMETER SetupSmoke  Run scripts\windows\setup-smoke.ps1 on the setup exe (needs the package for this machine's architecture, like
                      -Smoke): silent install into a throwaway folder, uninstall registry entry, app start, upgrade, refusal while
                      the app runs, silent uninstall, /purge. Uses and then removes the real HKCU uninstall entry and Start menu
                      shortcut when no NekoTerm is installed on this PC (otherwise redirects them). Opens a few short windows.
.PARAMETER PortableSmoke  Run scripts\windows\portable-smoke.ps1 on the portable exe (NekoTerm-portable-<ver>-<arch>.exe,
                      written for every architecture): runs it alone from a temp folder with a throwaway data folder and
                      checks that nothing lands beside it. Opens a few short windows.
.PARAMETER SshTarget  user@host for the smoke SSH stage (default: $env:NEKOTERM_SMOKE_SSH_TARGET; without
                      one the stage is skipped).
.PARAMETER SshKey     Private key for the smoke SSH stage (smoke.ps1's default when omitted).
.PARAMETER SkipBuild  Package the exe already in the target directory instead of building.
.PARAMETER AllowUnchecked  Accept an exe that cannot be run on this host (an arm64 exe on an x64 host). Without it such a build FAILS (only the test-hooks scan of its bytes could be done). With it the build goes on and the summary says "version not checked".
.PARAMETER Sign       After every requested architecture has built, passed its checks and the requested smokes, copy the six assets per
                      architecture (no .sha256 files) into -UploadDir (default <OutDir>\upload-<version>, must be empty or new), sign them
                      with the key from the local DPAPI store (scripts\ci\sign-release-assets.ps1 -KeyFromStore) and verify them against
                      packaging\minisign.pub (scripts\ci\verify-release-assets.ps1). If any architecture failed, nothing is signed and the
                      run fails. Store the key first with scripts\windows\store-release-key.ps1. Needs a minisign.exe (-Minisign,
                      NEKOTERM_MINISIGN or PATH). Before the build it requires a clean working tree (untracked files under -OutDir
                      excepted) with HEAD at the commit of the tag v<version>, checks that again before signing, and writes that commit
                      to <UploadDir>.commit.txt (next to the folder, not inside it) for publish-github-release.ps1 to compare.
.PARAMETER AllowFinal  -Sign refuses a final X.Y.Z version (only X.Y.Z-rc.N) unless this is given. A final release needs the owner's go.
.PARAMETER UploadDir  Where -Sign collects and signs the assets.
.PARAMETER Minisign   minisign.exe for -Sign.
.PARAMETER KeyStorePath  Override the key store location for -Sign (tests).
#>
#requires -Version 7
[CmdletBinding()]
param(
    [ValidateSet('arm64', 'x64', 'all')][string]$Arch = '',
    [Parameter(Mandatory)][string]$ConptyDir,
    [string]$OutDir = '',
    [switch]$Smoke,
    [switch]$InstallSmoke,
    [switch]$SetupSmoke,
    [switch]$PortableSmoke,
    [string]$SshTarget = $env:NEKOTERM_SMOKE_SSH_TARGET,
    [string]$SshKey = '',
    [switch]$SkipBuild,
    [switch]$AllowUnchecked,
    [switch]$Sign,
    [switch]$AllowFinal,
    [string]$UploadDir = '',
    [string]$Minisign = '',
    [string]$KeyStorePath = ''
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2.0

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$resolve = { param($p) [System.IO.Path]::GetFullPath($ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($p)) }
$ConptyDir = & $resolve $ConptyDir
if (-not $OutDir) { $OutDir = Join-Path $RepoRoot 'dist' }
$OutDir = & $resolve $OutDir

if (-not $IsWindows) { Write-Host 'release.ps1 runs on Windows only.' -ForegroundColor Red; exit 2 }
$HostArch = switch ([System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()) {
    'Arm64' { 'arm64' } 'X64' { 'x64' } default { 'unsupported' }
}
if ($HostArch -eq 'unsupported') { Write-Host 'Unsupported host architecture (need arm64 or x64).' -ForegroundColor Red; exit 2 }
if (-not $Arch) { $Arch = $HostArch }
$Arches = if ($Arch -eq 'all') { @('arm64', 'x64') } else { @($Arch) }

# ---- -Sign pre-flight: everything that can be known before a long build is checked first.
$SignVersion = $null
if ($Sign) {
    . (Join-Path $RepoRoot 'scripts\ci\release-assets.ps1')
    try { $SignVersion = [string](& (Join-Path $PSScriptRoot 'get-nekoterm-version.ps1') -RepoRoot $RepoRoot) } catch { Write-Host "-Sign: $($_.Exception.Message)" -ForegroundColor Red; exit 2 }
    if ($SignVersion -notmatch '^[0-9]+\.[0-9]+\.[0-9]+-rc\.[1-9][0-9]*$' -and -not $AllowFinal) {
        Write-Host "-Sign refused: $SignVersion is a final version. A final release needs the owner's go; add -AllowFinal once he has given it." -ForegroundColor Red; exit 2
    }
    try { $SignMinisign = Resolve-Minisign $Minisign } catch { Write-Host "-Sign: $($_.Exception.Message)" -ForegroundColor Red; exit 2 }
    $SignStore = Get-KeyStorePath $KeyStorePath
    if (-not (Test-Path -LiteralPath $SignStore -PathType Leaf)) { Write-Host "-Sign: no stored signing key at $SignStore. Run scripts\windows\store-release-key.ps1 first." -ForegroundColor Red; exit 2 }
    if (-not $UploadDir) { $UploadDir = Join-Path $OutDir "upload-$SignVersion" }
    $UploadDir = & $resolve $UploadDir
    if ((Test-Path -LiteralPath $UploadDir) -and (Get-ChildItem -LiteralPath $UploadDir -Force | Select-Object -First 1)) { Write-Host "-Sign: $UploadDir is not empty; use a new -UploadDir." -ForegroundColor Red; exit 2 }
    # The binaries must come from the tagged commit: clean tree, HEAD == v<version>. Untracked files under the output folders
    # (dist\ is not ignored) do not count. Checked again before signing; the commit is recorded next to the upload folder.
    . (Join-Path $PSScriptRoot 'publish-lib.ps1')
    $SignCommitFile = Get-CommitRecordPath $UploadDir
    $SignExclude = @(foreach ($x in $OutDir, $UploadDir, $SignCommitFile) { if ($x.StartsWith($RepoRoot + '\', [StringComparison]::OrdinalIgnoreCase)) { $x.Substring($RepoRoot.Length + 1) } })
    try { $SignCommit = Assert-BuildMatchesTag $RepoRoot $SignVersion $SignExclude } catch { Write-Host "-Sign: $($_.Exception.Message)" -ForegroundColor Red; exit 2 }
    Write-Host "-Sign: building commit $SignCommit (tag v$SignVersion), clean tree"
}
$Triples = @{ arm64 = 'aarch64-pc-windows-msvc'; x64 = 'x86_64-pc-windows-msvc' }
# vcvarsall.bat argument: <host>_<target>, or just <target> when host and target match.
$VcArgs = @{
    arm64 = @{ arm64 = 'arm64'; x64 = 'arm64_amd64' }
    x64   = @{ arm64 = 'amd64_arm64'; x64 = 'amd64' }
}
# A child rustup must never install a toolchain or target behind the user's back.
$env:RUSTUP_AUTO_INSTALL = '0'
$VsComponent = @{ arm64 = 'Microsoft.VisualStudio.Component.VC.Tools.ARM64'; x64 = 'Microsoft.VisualStudio.Component.VC.Tools.x86.x64' }

function Step([string]$m) { Write-Host "`n== $m ==" -ForegroundColor Cyan }

# ---------------------------------------------------------------- prerequisites
# True when the compiler for this host/target pair exists in the install.
function Test-VsCompiler([string]$Vs, [string]$Target) {
    $msvc = Join-Path $Vs 'VC\Tools\MSVC'
    if (-not (Test-Path -LiteralPath $msvc)) { return $false }
    foreach ($v in Get-ChildItem -LiteralPath $msvc -Directory) {
        if (Test-Path -LiteralPath (Join-Path $v.FullName "bin\Host$HostArch\$Target\cl.exe")) { return $true }
    }
    return $false
}

function Find-VsInstall([string]$Component) {
    $pf86 = ${env:ProgramFiles(x86)}
    $vswhere = if ($pf86) { Join-Path $pf86 'Microsoft Visual Studio\Installer\vswhere.exe' }
    if ($vswhere -and (Test-Path -LiteralPath $vswhere)) {
        $p = & $vswhere -latest -products '*' -requires $Component -property installationPath 2>$null | Select-Object -First 1
        if ($p -and (Test-Path -LiteralPath $p)) { return $p }
        return $null
    }
    # No vswhere: the standard Build Tools folder.
    foreach ($root in @($env:ProgramFiles, $pf86) | Where-Object { $_ }) {
        foreach ($y in '2022', '2019') {
            $p = Join-Path $root "Microsoft Visual Studio\$y\BuildTools"
            if (Test-Path -LiteralPath (Join-Path $p 'VC\Auxiliary\Build\vcvarsall.bat')) { return $p }
        }
    }
    return $null
}

function Find-Fxc {
    if (-not ${env:ProgramFiles(x86)}) { return $null }
    $kits = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin'
    if (-not (Test-Path -LiteralPath $kits)) { return $null }
    $dirs = Get-ChildItem -LiteralPath $kits -Directory | Where-Object { $_.Name -match '^\d+(\.\d+){3}$' } |
        Sort-Object { [version]$_.Name } -Descending
    foreach ($d in $dirs) {
        # The host's own fxc first; the x64 one also runs on an arm64 host (emulation).
        foreach ($a in $HostArch, 'x64') {
            $f = Join-Path $d.FullName "$a\fxc.exe"
            if (Test-Path -LiteralPath $f) { return $f }
        }
    }
    return $null
}

$missing = [System.Collections.Generic.List[string]]::new()
$VsPath = @{}
Step 'Prerequisites'
foreach ($a in $Arches) {
    $vs = Find-VsInstall $VsComponent[$a]
    if ($vs -and -not ((Test-Path -LiteralPath (Join-Path $vs 'VC\Auxiliary\Build\vcvarsall.bat')) -and (Test-VsCompiler $vs $a))) { $vs = $null }
    if ($vs) { $VsPath[$a] = $vs; Write-Host "  ok  MSVC tools for $a ($vs)" }
    else {
        $missing.Add("Visual Studio 2022 Build Tools with the component '$($VsComponent[$a])' (workload `"Desktop development with C++`", MSVC v143 build tools for $a). Install it with the Visual Studio Installer (docs/windows-arm64.md, `"Build prerequisites`").")
    }
}

$clang = Get-Command clang-cl.exe -ErrorAction SilentlyContinue
if (-not $clang) {
    foreach ($vs in $VsPath.Values) {
        foreach ($sub in 'ARM64', 'x64') {
            $d = Join-Path $vs "VC\Tools\Llvm\$sub\bin"
            if (Test-Path -LiteralPath (Join-Path $d 'clang-cl.exe')) { $clang = $d; break }
        }
        if ($clang) { break }
    }
}
if ($clang) { Write-Host '  ok  clang-cl' }
else { $missing.Add("clang-cl (Visual Studio component 'C++ Clang tools for Windows'); ring and SQLite are compiled with it.") }

if ($env:GPUI_FXC_PATH -and (Test-Path -LiteralPath $env:GPUI_FXC_PATH)) { Write-Host "  ok  fxc.exe (GPUI_FXC_PATH already set: $env:GPUI_FXC_PATH)" }
else {
    $fxc = Find-Fxc
    if ($fxc) { $env:GPUI_FXC_PATH = $fxc; Write-Host "  ok  fxc.exe ($fxc)" }
    else { $missing.Add('fxc.exe from the Windows SDK (Windows Kits\10\bin\<version>\<arch>\fxc.exe). Install the Windows 11 SDK, or set GPUI_FXC_PATH to an fxc.exe (docs/windows-arm64.md, "Release shaders").') }
}

$toolchain = $null
if (Test-Path -LiteralPath (Join-Path $RepoRoot 'rust-toolchain.toml')) {
    $m = Select-String -LiteralPath (Join-Path $RepoRoot 'rust-toolchain.toml') -Pattern '^\s*channel\s*=\s*"([^"]+)"'
    if ($m) { $toolchain = $m.Matches[0].Groups[1].Value }
}
if (-not (Get-Command rustup.exe -ErrorAction SilentlyContinue) -or -not (Get-Command cargo.exe -ErrorAction SilentlyContinue)) {
    $missing.Add('Rust (rustup and cargo on PATH). Install rustup from https://rustup.rs.')
} else {
    if ($env:RUSTUP_TOOLCHAIN) {
        Write-Host "  note RUSTUP_TOOLCHAIN=$($env:RUSTUP_TOOLCHAIN) overrides rust-toolchain.toml"
        $toolchain = $env:RUSTUP_TOOLCHAIN
    }
    $tcList = @(& rustup toolchain list 2>$null)
    if ($toolchain -and -not ($tcList | Where-Object { $_ -match ('^' + [regex]::Escape($toolchain) + '(-|\s|$)') })) {
        $missing.Add("Rust toolchain $toolchain is not installed (rustup never installs it from this script). Run in the repo: rustup toolchain install $toolchain --profile minimal")
        $installed = $null
    } else {
        Push-Location $RepoRoot   # rustup resolves rust-toolchain.toml from here
        try { $installed = @(& rustup target list --installed 2>$null) } finally { Pop-Location }
    }
    foreach ($a in $Arches) {
        if ($null -eq $installed) { continue }
        if ($installed -contains $Triples[$a]) { Write-Host "  ok  rust target $($Triples[$a]) (toolchain $toolchain)" }
        else { $missing.Add("Rust target $($Triples[$a]) for toolchain $toolchain. Run in the repo: rustup target add $($Triples[$a])") }
    }
}

foreach ($a in $Arches) {
    $cp = Join-Path $ConptyDir "runtimes\win-$a\native\conpty.dll"
    $oc = Join-Path $ConptyDir "build\native\runtimes\$a\OpenConsole.exe"
    if ((Test-Path -LiteralPath $cp) -and (Test-Path -LiteralPath $oc)) { Write-Host "  ok  ConPTY package for $a ($ConptyDir)" }
    else {
        $missing.Add("ConPTY package for $a at -ConptyDir '$ConptyDir' (expected runtimes\win-$a\native\conpty.dll and build\native\runtimes\$a\OpenConsole.exe). Download Microsoft.Windows.Console.ConPTY from https://www.nuget.org/api/v2/package/Microsoft.Windows.Console.ConPTY/<version>, unzip the .nupkg and pass that folder (docs/windows-arm64.md, `"conpty.dll and OpenConsole.exe`").")
    }
}
foreach ($f in 'package.ps1', 'build-setup.ps1', 'setup-smoke.ps1', 'build-portable.ps1', 'portable-smoke.ps1', 'smoke.ps1') {
    if (-not (Test-Path -LiteralPath (Join-Path $PSScriptRoot $f))) { $missing.Add("scripts\windows\$f is missing from the checkout.") }
}

if ($missing.Count -gt 0) {
    Write-Host "`nMissing prerequisites:" -ForegroundColor Red
    foreach ($m in $missing) { Write-Host "  - $m" -ForegroundColor Red }
    Write-Host 'Nothing was downloaded or installed. Fix the items above and run again.'
    exit 2
}

# ---------------------------------------------------------------- build, package, smoke
function Enter-VsEnvironment([string]$VsRoot, [string]$VcArg) {
    $bat = Join-Path $VsRoot 'VC\Auxiliary\Build\vcvarsall.bat'
    # A temporary .cmd file avoids cmd.exe quoting rules for install paths with spaces and parentheses
    # (an inline `cmd /c "<quoted path>" ...` also worked on the test machine, with such a path).
    $cmdFile = Join-Path ([IO.Path]::GetTempPath()) ('nekoterm-vcvars-' + [guid]::NewGuid().ToString('N') + '.cmd')
    try {
        [IO.File]::WriteAllText($cmdFile, "@echo off`r`ncall `"$bat`" $VcArg >nul`r`nif errorlevel 1 exit /b 1`r`nset`r`n")
        $lines = & cmd.exe /d /c $cmdFile 2>&1
        $code = $LASTEXITCODE
    } finally { Remove-Item -LiteralPath $cmdFile -Force -ErrorAction SilentlyContinue }
    if ($code -ne 0) { throw "vcvarsall.bat $VcArg failed (exit $code)" }
    foreach ($l in $lines) {
        if ($l -match '^([^=]+)=(.*)$') { Set-Item -LiteralPath "Env:$($Matches[1])" -Value $Matches[2] }
    }
}
function Get-Sha256([string]$p) { (Get-FileHash -LiteralPath $p -Algorithm SHA256).Hash.ToLowerInvariant() }

$pwshExe = (Get-Process -Id $PID).Path
# The target directory as cargo resolves it (CARGO_TARGET_DIR, relative values, .cargo/config.toml build.target-dir).
Push-Location $RepoRoot
try {
    $meta = (& cargo metadata --format-version 1 --no-deps 2>$null) -join ''
    $targetRoot = ($meta | ConvertFrom-Json).target_directory
} catch { $targetRoot = $null } finally { Pop-Location }
if (-not $targetRoot) { Write-Host 'Could not read the target directory from cargo metadata.' -ForegroundColor Red; exit 1 }
$results = [System.Collections.Generic.List[object]]::new()
$envBackup = @{}
foreach ($e in Get-ChildItem Env:) { $envBackup[$e.Name] = $e.Value }

foreach ($a in $Arches) {
    $r = [ordered]@{ Arch = $a; VersionChecked = $null; Exe = $null; ExeMB = $null; Zip = $null; Sha256 = $null; BuildSec = $null; Smoke = 'not requested'; InstallSmoke = 'not requested'; Setup = $null; SetupSha256 = $null; SetupSmoke = 'not requested'; Portable = $null; PortableSha256 = $null; PortableSmoke = 'not requested'; Failed = $null }
    $results.Add($r)
    try {
        $exe = Join-Path $targetRoot "$($Triples[$a])\release\nekoterm.exe"
        Enter-VsEnvironment $VsPath[$a] $VcArgs[$HostArch][$a]
        if ($clang -is [string] -and -not (Get-Command clang-cl.exe -ErrorAction SilentlyContinue)) { $env:PATH = "$clang;$env:PATH" }
        if ($SkipBuild) { Step "Build $a skipped (-SkipBuild)" }
        else {
            Step "Build $a ($($Triples[$a]))"
            $sw = [System.Diagnostics.Stopwatch]::StartNew()
            Push-Location $RepoRoot
            try { & cargo build --release -p nekoterm --target $Triples[$a]; $code = $LASTEXITCODE } finally { Pop-Location }
            $sw.Stop()
            $r.BuildSec = [math]::Round($sw.Elapsed.TotalSeconds)
            if ($code -ne 0) { throw "cargo build failed (exit $code)" }
        }
        if (-not (Test-Path -LiteralPath $exe)) { throw "built exe not found: $exe" }
        Step "Check the exe $a (no test hooks, right version)"
        $chk = @(& (Join-Path $PSScriptRoot check-exe-version.ps1) -Exe $exe -AllowUnchecked:$AllowUnchecked)[-1]
        $r.VersionChecked = [bool]$chk.VersionChecked
        $r.Exe = $exe
        $r.ExeMB = [math]::Round((Get-Item -LiteralPath $exe).Length / 1MB, 2)

        Step "Package $a"
        $lines = @(& (Join-Path $PSScriptRoot 'package.ps1') -Arch $a -Exe $exe -ConptyDir $ConptyDir -OutDir $OutDir -AllowUnchecked:$AllowUnchecked 6>&1 |
            ForEach-Object { $t = "$_"; Write-Host $t; $t })
        $wrote = @($lines | Where-Object { $_ -match '^Wrote (.+) \(\d+(\.\d+)? MB\)$' })
        if ($wrote.Count -ne 1) { throw 'could not find the zip path in package.ps1 output' }
        $zip = Get-Item -LiteralPath ([regex]::Match($wrote[0], '^Wrote (.+) \(\d').Groups[1].Value)
        $r.Zip = $zip.FullName
        $r.Sha256 = Get-Sha256 $zip.FullName

        # ---- Setup installer: stub + zip. build-setup.ps1 builds the stub in this developer environment.
        Step "Setup installer $a"
        $slines = @(& (Join-Path $PSScriptRoot 'build-setup.ps1') -Arch $a -Zip $zip.FullName -OutDir $OutDir -AllowUnchecked:$AllowUnchecked 6>&1 |
            ForEach-Object { $t = "$_"; Write-Host $t; $t })
        $swrote = @($slines | Where-Object { $_ -match '^Wrote (.+\.exe) \(' })
        if ($swrote.Count -ne 1) { throw 'could not find the setup exe path in build-setup.ps1 output' }
        $r.Setup = [regex]::Match($swrote[0], '^Wrote (.+\.exe) \(').Groups[1].Value
        $r.SetupSha256 = Get-Sha256 $r.Setup

        # ---- Portable exe: the same release exe, shipped alone (inbox ConPTY, data in the normal per-user folder).
        Step "Portable exe $a"
        $plines = @(& (Join-Path $PSScriptRoot 'build-portable.ps1') -Arch $a -OutDir $OutDir -SkipBuild -AllowUnchecked:$AllowUnchecked 6>&1 |
            ForEach-Object { $t = "$_"; Write-Host $t; $t })
        $pwrote = @($plines | Where-Object { $_ -match '^Wrote (.+\.exe) \(' })
        if ($pwrote.Count -ne 1) { throw 'could not find the portable exe path in build-portable.ps1 output' }
        $r.Portable = [regex]::Match($pwrote[0], '^Wrote (.+\.exe) \(').Groups[1].Value
        $r.PortableSha256 = Get-Sha256 $r.Portable
        if ($PortableSmoke) {
            if ($a -ne $HostArch -and $HostArch -ne 'arm64') {
                $r.PortableSmoke = "SKIPPED: an $a exe cannot run on this $HostArch host"
                Write-Warning $r.PortableSmoke
            } else {
                Step "Portable smoke $a"
                & pwsh -NoProfile -File (Join-Path $PSScriptRoot 'portable-smoke.ps1') -Exe $r.Portable
                if ($LASTEXITCODE -ne 0) { $r.PortableSmoke = "FAILED (exit $LASTEXITCODE)"; throw "portable-smoke.ps1 exited $LASTEXITCODE" }
                $r.PortableSmoke = 'passed (runs alone, nothing beside the exe, data only in the data folder)'
            }
        }

        # A failed smoke does not stop the install smoke (they test different things); it is rethrown after it.
        $smokeErr = $null
        try {
        if ($Smoke) {
            Step "Smoke $a"
            if ($a -eq 'arm64' -and $HostArch -eq 'x64') {
                $r.Smoke = 'SKIPPED: an arm64 package cannot run on this x64 host'
                Write-Warning $r.Smoke
            } else {
                $tmp = Join-Path ([IO.Path]::GetTempPath()) ('nekoterm-release-' + [guid]::NewGuid().ToString('N'))
                try {
                    Expand-Archive -LiteralPath $zip.FullName -DestinationPath $tmp
                    $packed = Get-ChildItem -LiteralPath $tmp -Recurse -Filter nekoterm.exe | Select-Object -First 1
                    if (-not $packed) { throw 'nekoterm.exe not found in the extracted zip' }
                    $sargs = @('-NoProfile', '-File', (Join-Path $PSScriptRoot 'smoke.ps1'), '-Exe', $packed.FullName)
                    if ($SshTarget) { $sargs += @('-SshTarget', $SshTarget) } else { $sargs += '-SkipSsh' }
                    if ($SshTarget -and $SshKey) { $sargs += @('-SshKey', $SshKey) }
                    & $pwshExe @sargs
                    if ($LASTEXITCODE -ne 0) { $r.Smoke = "FAILED (exit $LASTEXITCODE)"; throw "smoke.ps1 exited $LASTEXITCODE" }
                    $r.Smoke = if ($SshTarget) { 'passed (startup + ssh)' } else { 'passed (startup; ssh skipped, no target)' }
                } finally { Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue }
            }
        }
        } catch { $smokeErr = $_ }

        if ($InstallSmoke) {
            Step "Install smoke $a"
            if ($a -eq 'arm64' -and $HostArch -eq 'x64') {
                $r.InstallSmoke = 'SKIPPED: an arm64 package cannot run on this x64 host'
                Write-Warning $r.InstallSmoke
            } else {
                $isDir = Join-Path ([IO.Path]::GetTempPath()) ('nekoterm-install-smoke-' + [guid]::NewGuid().ToString('N'))
                try {
                    $isScript = Join-Path $PSScriptRoot 'install-smoke.ps1'
                    & $pwshExe -NoProfile -File $isScript -Zip $zip.FullName -ScratchDir (Join-Path $isDir 'ps51') -InstallerShell powershell -Upgrade
                    $c1 = $LASTEXITCODE
                    & $pwshExe -NoProfile -File $isScript -Zip $zip.FullName -ScratchDir (Join-Path $isDir 'pwsh') -InstallerShell pwsh -SkipSmoke
                    $c2 = $LASTEXITCODE
                    if ($c1 -ne 0 -or $c2 -ne 0) { $r.InstallSmoke = "FAILED (5.1 exit $c1, pwsh exit $c2)"; throw "install-smoke.ps1 failed" }
                    $r.InstallSmoke = 'passed (installer under Windows PowerShell 5.1 and pwsh)'
                } finally { Remove-Item -LiteralPath $isDir -Recurse -Force -ErrorAction SilentlyContinue }
            }
        }
        $setupSmokeErr = $null
        if ($SetupSmoke) {
            Step "Setup smoke $a"
            if (($a -eq 'arm64' -and $HostArch -eq 'x64')) {
                $r.SetupSmoke = 'SKIPPED: an arm64 package cannot run on this x64 host'
                Write-Warning $r.SetupSmoke
            } else {
                $ssDir = Join-Path ([IO.Path]::GetTempPath()) ('nekoterm-setup-smoke-' + [guid]::NewGuid().ToString('N'))
                try {
                    & $pwshExe -NoProfile -File (Join-Path $PSScriptRoot 'setup-smoke.ps1') -Setup $r.Setup -ScratchDir $ssDir
                    if ($LASTEXITCODE -ne 0) { $r.SetupSmoke = "FAILED (exit $LASTEXITCODE)"; $setupSmokeErr = "setup-smoke.ps1 exited $LASTEXITCODE" }
                    else { $r.SetupSmoke = 'passed (install, registry, start, upgrade, refusal while running, in-app update with /waitpid and /relaunch, uninstall, purge)' }
                } finally { Remove-Item -LiteralPath $ssDir -Recurse -Force -ErrorAction SilentlyContinue }
            }
        }
        if ($smokeErr) { throw $smokeErr }
        if ($setupSmokeErr) { throw $setupSmokeErr }
    } catch {
        $r.Failed = $_.Exception.Message
        Write-Host "FAILED ($a): $($r.Failed)" -ForegroundColor Red
    } finally {
        # Undo the developer environment so the next architecture starts clean.
        foreach ($e in Get-ChildItem Env:) { if (-not $envBackup.ContainsKey($e.Name)) { Remove-Item -LiteralPath "Env:$($e.Name)" -ErrorAction SilentlyContinue } }
        foreach ($k in $envBackup.Keys) { Set-Item -LiteralPath "Env:$k" -Value $envBackup[$k] }
    }
}

Step 'Summary'
$bad = 0
foreach ($r in $results) {
    Write-Host ("[{0}] {1}" -f $r.Arch, $(if ($r.Failed) { 'FAILED: ' + $r.Failed } else { 'ok' }))
    if ($r.Exe) { Write-Host ("    exe     {0} ({1} MB)" -f $r.Exe, $r.ExeMB) }
    if ($r.Exe) { Write-Host ("    version {0}" -f $(if ($r.VersionChecked) { "checked (no test hooks, reports the expected version)" } else { "version not checked (the exe cannot run on this host; only the test-hooks scan of its bytes was done; -AllowUnchecked)" })) }
    if ($r.Zip) { Write-Host ("    zip     {0}`n    sha256  {1}" -f $r.Zip, $r.Sha256) }
    if ($r.Setup) { Write-Host ("    setup   {0}`n    sha256  {1}" -f $r.Setup, $r.SetupSha256) }
    if ($r.Portable) { Write-Host ("    portable {0}`n    sha256  {1}" -f $r.Portable, $r.PortableSha256) }
    Write-Host ("    build   {0}" -f $(if ($null -ne $r.BuildSec) { "$($r.BuildSec) s" } else { 'not run' }))
    Write-Host ("    smoke   {0}" -f $r.Smoke)
    Write-Host ("    install {0}" -f $r.InstallSmoke)
    Write-Host ("    setup   {0}" -f $r.SetupSmoke)
    Write-Host ("    portable smoke {0}" -f $r.PortableSmoke)
    if ($r.Failed) { $bad++ }
}

# ---- -Sign: only when every requested architecture is fully ok.
if ($Sign) {
    Step 'Sign'
    if ($bad) { Write-Host "Not signing: $bad architecture(s) failed." -ForegroundColor Red; exit 1 }
    try {
        # The build must not have changed the tree or the checkout.
        $again = Assert-BuildMatchesTag $RepoRoot $SignVersion $SignExclude
        if ($again -cne $SignCommit) { throw "HEAD moved during the build ($SignCommit -> $again)" }
        $want = @(Get-ReleaseAssetNames $SignVersion $Arches)
        New-Item -ItemType Directory -Force -Path $UploadDir | Out-Null
        $given = @()
        foreach ($r in $results) {
            if ($r.VersionChecked -ne $true -and -not $AllowUnchecked) { throw "the $($r.Arch) exe was not version-checked; not signing" }
            foreach ($p in $r.Zip, $r.Setup, $r.Portable) {
                if (-not $p -or -not (Test-Path -LiteralPath $p)) { throw "a built file of $($r.Arch) is missing" }
                Copy-Item -LiteralPath $p -Destination $UploadDir
                $given += (Split-Path -Leaf $p)
            }
        }
        $diff = @(Compare-Object $want $given -CaseSensitive)
        if ($diff.Count) { throw "the built files do not match the expected release assets for $SignVersion ($($diff.InputObject -join ', '))" }
        & (Join-Path $RepoRoot 'scripts\ci\sign-release-assets.ps1') -Dir $UploadDir -Version $SignVersion -Minisign $SignMinisign -Arches $Arches -KeyFromStore -StorePath $SignStore
        & (Join-Path $RepoRoot 'scripts\ci\verify-release-assets.ps1') -Dir $UploadDir -Version $SignVersion -Minisign $SignMinisign -Arches $Arches -PubKeyFile (Join-Path $RepoRoot 'packaging\minisign.pub')
        [IO.File]::WriteAllText($SignCommitFile, $SignCommit + "`n")
        Write-Host "`nSigned and verified: $UploadDir (built at commit $SignCommit, recorded in $SignCommitFile)" -ForegroundColor Green
    } catch {
        Write-Host "Signing FAILED: $($_.Exception.Message)" -ForegroundColor Red
        # No half-signed folder is left behind.
        Remove-Item -LiteralPath $UploadDir -Recurse -Force -ErrorAction SilentlyContinue
        Remove-Item -LiteralPath $SignCommitFile -Force -ErrorAction SilentlyContinue
        exit 1
    }
}
exit $(if ($bad) { 1 } else { 0 })
