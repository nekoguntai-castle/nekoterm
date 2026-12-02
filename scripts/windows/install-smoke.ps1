<#
.SYNOPSIS
  End-to-end test of the INSTALLED NekoTerm package: install.ps1 -> run from the install folder -> uninstall.ps1.

.DESCRIPTION
  Everything happens in a throwaway folder under -ScratchDir; nothing touches the real
  %LOCALAPPDATA%\Programs, the real Start Menu or HKCU (install and uninstall run with -NoRegistry and a
  redirected -InstallDir / -StartMenuDir; the script also checks that the real shortcut and the real HKCU
  uninstall entry are in the same state afterwards as before).

  1. Extracts the zip.
  2. Runs install.ps1 (with Windows PowerShell 5.1 by default, -InstallerShell pwsh for PowerShell 7).
  3. Checks install-manifest.txt (header, version, arch, every listed file present and identical to the zip,
     no unlisted file on disk) and the Start Menu shortcut (target is the installed exe, IconLocation is it).
  4. Runs smoke.ps1 (startup stage, 1 run, no SSH) against the INSTALLED nekoterm.exe.
  5. Starts the installed exe once more and checks that it loaded conpty.dll from the install folder (and from
     nowhere else) and started OpenConsole.exe from the install folder.
  5b. With -Upgrade: builds package B from A (same binaries, another version, one file added, one removed), installs B over
      the installed A and checks the result, then starts the app and requires that installing B again is refused.
  6. Runs uninstall.ps1 from the install folder and checks that the install folder and the shortcut are gone
     and that the data folder used by the run is unchanged (file names, sizes and hashes).

  The app opens 3 short windows that close themselves (smoke.ps1: one profile-creating run and one measured
  run; step 5: one run). Exit code: 0 all checks passed, 1 a check failed, 2 setup problem.

.PARAMETER Zip             NekoTerm-<version>-windows-<arch>.zip made by package.ps1 (required).
.PARAMETER ScratchDir      Everything is written here (default: %TEMP%\nekoterm-install-smoke).
.PARAMETER InstallerShell  powershell (Windows PowerShell 5.1, default) or pwsh, for install.ps1 and uninstall.ps1.
.PARAMETER SmokeScript     Default: smoke.ps1 next to this script.
.PARAMETER UninstallScript  uninstall.ps1 to run in step 6 instead of the copy the zip installed (to test a newer script against an older zip).
.PARAMETER Upgrade       Add the upgrade-in-place scenario before the uninstall (step 5b).
.PARAMETER KeepWork        Keep the throwaway install, package and data folders (default: removed; results and logs stay).
.PARAMETER SkipSmoke       Skip step 4 (one app launch instead of three); for a second pass with the other installer shell.
#>
#requires -Version 7
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Zip,
    [string]$ScratchDir = (Join-Path ([IO.Path]::GetTempPath()) 'nekoterm-install-smoke'),
    [ValidateSet('powershell', 'pwsh')][string]$InstallerShell = 'powershell',
    [string]$SmokeScript = (Join-Path $PSScriptRoot 'smoke.ps1'),
    [string]$UninstallScript = '',
    [switch]$SkipSmoke,
    [switch]$Upgrade,
    [switch]$KeepWork
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 3

if (-not $IsWindows) { Write-Host 'install-smoke.ps1 runs on Windows only.'; exit 2 }
if (-not (Test-Path -LiteralPath $Zip)) { Write-Host "zip not found: $Zip"; exit 2 }
if (-not (Test-Path -LiteralPath $SmokeScript)) { Write-Host "smoke script not found: $SmokeScript"; exit 2 }
$Zip = (Resolve-Path -LiteralPath $Zip).Path
$SmokeScript = (Resolve-Path -LiteralPath $SmokeScript).Path
if ($UninstallScript) {
    if (-not (Test-Path -LiteralPath $UninstallScript)) { Write-Host "uninstall script not found: $UninstallScript"; exit 2 }
    $UninstallScript = (Resolve-Path -LiteralPath $UninstallScript).Path
}
New-Item -ItemType Directory -Force $ScratchDir | Out-Null
$ScratchDir = (Resolve-Path -LiteralPath $ScratchDir).Path
$ResultsDir = Join-Path $ScratchDir 'results'
New-Item -ItemType Directory -Force $ResultsDir | Out-Null

$shellExe = if ($InstallerShell -eq 'pwsh') { (Get-Process -Id $PID).Path }
            else { Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe' }
if (-not (Test-Path -LiteralPath $shellExe)) { Write-Host "installer shell not found: $shellExe"; exit 2 }

$checks = [System.Collections.Generic.List[object]]::new()
$totalSw = [Diagnostics.Stopwatch]::StartNew()
function Check([string]$Name, [scriptblock]$Body) {
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $ok = $false; $detail = ''
    try { $r = & $Body; if ($r -is [string]) { $detail = $r; $ok = $true } else { $ok = [bool]$r } }
    catch { $detail = "$_" }
    $sw.Stop()
    $checks.Add([pscustomobject]@{ check = $Name; passed = $ok; ms = [math]::Round($sw.Elapsed.TotalMilliseconds); detail = $detail })
    Write-Host ("  [{0}] {1} ({2} ms){3}" -f $(if ($ok) { 'pass' } else { 'FAIL' }), $Name, [math]::Round($sw.Elapsed.TotalMilliseconds), $(if ($detail) { " - $detail" } else { '' }))
    $ok
}

function Get-TreeHashes([string]$Dir) {
    $h = [ordered]@{}
    if (Test-Path -LiteralPath $Dir) {
        foreach ($f in Get-ChildItem -LiteralPath $Dir -Recurse -File -Force | Sort-Object FullName) {
            $h[$f.FullName.Substring($Dir.Length)] = "$($f.Length):$((Get-FileHash -LiteralPath $f.FullName -Algorithm SHA256).Hash)"
        }
    }
    $h
}

# Windows' real per-user state that the test must not change.
$realLnk = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\NekoTerm.lnk'
$realKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\NekoTerm'
$realInstall = if ($env:LOCALAPPDATA) { Join-Path $env:LOCALAPPDATA 'Programs\NekoTerm' } else { $null }
function Get-RealState {
    $ra = $null
    try { $ra = (Get-ItemProperty -LiteralPath 'HKCU:\Software\RegisteredApplications' -Name NekoTerm -ErrorAction Stop).NekoTerm } catch { }
    $s = [ordered]@{ lnk = (Test-Path -LiteralPath $realLnk); lnkTime = $null; key = (Test-Path -LiteralPath $realKey)
        keyInstallLocation = $null; keyDisplayVersion = $null; installDir = $false; installTree = ''
        osProgId = (Test-Path -LiteralPath 'HKCU:\Software\Classes\NekoTerm.URL.ssh')
        osCaps = (Test-Path -LiteralPath 'HKCU:\Software\NekoTerm\Capabilities')
        osRegApp = "$ra"
        osDirBg = (Test-Path -LiteralPath 'HKCU:\Software\Classes\Directory\Background\shell\NekoTerm') }
    if ($s.lnk) { $s.lnkTime = (Get-Item -LiteralPath $realLnk).LastWriteTimeUtc.Ticks }
    if ($s.key) {
        $k = Get-ItemProperty -LiteralPath $realKey
        foreach ($n in 'InstallLocation', 'DisplayVersion') { $v = $k.PSObject.Properties[$n]; if ($v) { $s["key$n"] = "$($v.Value)" } }
    }
    if ($realInstall -and (Test-Path -LiteralPath $realInstall)) {
        $s.installDir = $true
        $s.installTree = ((Get-TreeHashes $realInstall).GetEnumerator() | ForEach-Object { "$($_.Key)=$($_.Value)" }) -join '|'
    }
    $s
}
$realBefore = $null
$setupError = $null

$work = Join-Path $ScratchDir 'work'
if (Test-Path -LiteralPath $work) { Remove-Item -LiteralPath $work -Recurse -Force }
$pkg = Join-Path $work 'package'
$installDir = Join-Path $work 'Programs\NekoTerm'
$startMenu = Join-Path $work 'StartMenu'
$lnk = Join-Path $startMenu 'NekoTerm.lnk'
$smokeScratch = Join-Path $work 'smoke'
$dataDir = Join-Path $work 'data'   # throwaway NekoTerm profile, passed to smoke.ps1 and to every launch

function Invoke-Shell([string]$Script, [string[]]$ScriptArgs, [string]$LogName) {
    $a = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', $Script) + $ScriptArgs
    $oldData = $env:NEKOTERM_DATA_DIR
    $env:NEKOTERM_DATA_DIR = $dataDir   # an uninstall that wrongly touched user data would hit the throwaway profile, not the real one
    try { $out = & $shellExe @a 2>&1 | ForEach-Object { "$_" }; $code = $LASTEXITCODE }
    finally { if ($null -eq $oldData) { Remove-Item Env:NEKOTERM_DATA_DIR -ErrorAction SilentlyContinue } else { $env:NEKOTERM_DATA_DIR = $oldData } }
    $out | Set-Content -LiteralPath (Join-Path $ResultsDir $LogName) -Encoding utf8
    [pscustomobject]@{ Code = $code; Out = ($out -join "`n") }
}

# Ends an app we started: close, then kill; also kills a leftover OpenConsole.exe child and waits for all of them.
function Stop-App($Proc, [int[]]$ChildPids) {
    if (-not $Proc.HasExited) {
        try { [void]$Proc.CloseMainWindow() } catch { }
        if (-not $Proc.WaitForExit(6000)) { try { $Proc.Kill($true) } catch { }; $Proc.WaitForExit(3000) | Out-Null }
    }
    foreach ($c in $ChildPids) {
        $cp = Get-Process -Id $c -ErrorAction SilentlyContinue
        if ($cp) { try { $cp.Kill() } catch { }; $cp.WaitForExit(3000) | Out-Null }
    }
}

Write-Host "== install smoke ($InstallerShell for install.ps1 / uninstall.ps1) =="
$started = [System.Collections.Generic.List[Diagnostics.Process]]::new()
try {
    $realBefore = Get-RealState
    New-Item -ItemType Directory -Force $pkg, $dataDir | Out-Null
    $null = Check 'extract zip' {
        Expand-Archive -LiteralPath $Zip -DestinationPath $pkg
        # The zip holds one top-level folder; the package root is where install.ps1 is.
        $inst = Get-ChildItem -LiteralPath $pkg -Recurse -Filter install.ps1 | Select-Object -First 1
        if ($inst) { $script:pkg = $inst.DirectoryName }
        foreach ($f in 'install.ps1', 'uninstall.ps1', 'nekoterm.exe', 'conpty.dll', 'OpenConsole.exe', 'version.txt', 'arch.txt') {
            if (-not (Test-Path -LiteralPath (Join-Path $pkg $f))) { throw "$f missing from the zip" }
        }
        "$((Get-ChildItem -LiteralPath $pkg -Recurse -File).Count) files"
    }

    $installed = Check 'install.ps1 exits 0' {
        $r = Invoke-Shell (Join-Path $pkg 'install.ps1') @('-InstallDir', $installDir, '-StartMenuDir', $startMenu, '-NoRegistry') 'install.log'
        if ($r.Code -ne 0) { throw "exit $($r.Code): $($r.Out)" }
        "exit 0"
    }
    $exe = Join-Path $installDir 'nekoterm.exe'

    if ($installed) {
        $null = Check 'manifest matches the installed files and the zip' {
            $m = @(Get-Content -LiteralPath (Join-Path $installDir 'install-manifest.txt'))
            if ($m[0] -ne 'NekoTerm-install-manifest 1') { throw "bad header '$($m[0])'" }
            $ver = (Get-Content -LiteralPath (Join-Path $pkg 'version.txt') -TotalCount 1).Trim()
            $arch = (Get-Content -LiteralPath (Join-Path $pkg 'arch.txt') -TotalCount 1).Trim()
            if ($m -notcontains "version=$ver") { throw "manifest lacks version=$ver" }
            if ($m -notcontains "arch=$arch") { throw "manifest lacks arch=$arch" }
            $listed = @($m | Where-Object { $_ -like 'file=*' } | ForEach-Object { $_.Substring(5) })
            foreach ($rel in $listed) {
                $p = Join-Path $installDir $rel
                if (-not (Test-Path -LiteralPath $p -PathType Leaf)) { throw "listed file missing: $rel" }
                if ($rel -ne 'install-manifest.txt') {
                    $z = Join-Path $pkg $rel
                    if ((Get-FileHash -LiteralPath $p).Hash -ne (Get-FileHash -LiteralPath $z).Hash) { throw "$rel differs from the zip" }
                }
            }
            foreach ($need in 'nekoterm.exe', 'conpty.dll', 'OpenConsole.exe', 'uninstall.ps1', 'install-manifest.txt') {
                if ($listed -notcontains $need) { throw "manifest does not list $need" }
            }
            $onDisk = @(Get-ChildItem -LiteralPath $installDir -Recurse -File -Force | ForEach-Object { $_.FullName.Substring($installDir.Length + 1) })
            foreach ($f in $onDisk) { if ($listed -inotcontains $f) { throw "file on disk not in the manifest: $f" } }
            "version $ver, $arch, $($listed.Count) files"
        }

        $null = Check 'shortcut targets the installed exe, icon is the exe' {
            if (-not (Test-Path -LiteralPath $lnk)) { throw "no shortcut at $lnk" }
            $sh = New-Object -ComObject WScript.Shell
            try {
                $s = $sh.CreateShortcut($lnk)
                $t = $s.TargetPath; $ic = $s.IconLocation
                [void][Runtime.InteropServices.Marshal]::ReleaseComObject($s)
            } finally { [void][Runtime.InteropServices.Marshal]::ReleaseComObject($sh) }
            if ($t -ine $exe) { throw "TargetPath is '$t', expected '$exe'" }
            if (-not $ic.StartsWith("$exe,", [StringComparison]::OrdinalIgnoreCase)) { throw "IconLocation is '$ic'" }
            "icon $($ic.Substring($exe.Length))"
        }

        if (-not $SkipSmoke) { $null = Check 'smoke.ps1 startup stage against the installed exe (1 run)' {
            $out = & (Get-Process -Id $PID).Path -NoProfile -File $SmokeScript -Exe $exe -Runs 1 -SkipSsh -ScratchDir $smokeScratch -ResultsDir $ResultsDir -DataDir $dataDir 2>&1 | ForEach-Object { "$_" }
            $code = $LASTEXITCODE
            $out | Set-Content -LiteralPath (Join-Path $ResultsDir 'smoke-installed.log') -Encoding utf8
            if ($code -ne 0) { throw "smoke.ps1 exit $code" }
            "exit 0"
        } }

        $null = Check 'installed exe loads the installed conpty.dll and starts the installed OpenConsole.exe' {
            if (-not (Test-Path -LiteralPath $dataDir)) { New-Item -ItemType Directory -Force $dataDir | Out-Null }
            $psi = [Diagnostics.ProcessStartInfo]::new($exe)
            $psi.UseShellExecute = $false
            $psi.CreateNoWindow = $true
            $psi.RedirectStandardError = $true
            $psi.Environment['NEKOTERM_DATA_DIR'] = $dataDir
            $p = [Diagnostics.Process]::Start($psi)
            $started.Add($p)
            $errTask = $p.StandardError.ReadToEndAsync()
            $loaded = @(); $child = @(); $kidPids = [System.Collections.Generic.List[int]]::new()
            $sw = [Diagnostics.Stopwatch]::StartNew()
            while ($sw.Elapsed.TotalSeconds -lt 15 -and -not $p.HasExited) {
                try {
                    $p.Refresh()
                    $loaded = @($p.Modules | Where-Object { $_.ModuleName -ieq 'conpty.dll' } | ForEach-Object { $_.FileName })
                } catch { }
                $kids = @(Get-CimInstance Win32_Process -Filter "ParentProcessId=$($p.Id) AND Name='OpenConsole.exe'" -ErrorAction SilentlyContinue)
                foreach ($k in $kids) { $kidPids.Add([int]$k.ProcessId) }
                $child = @($kids | ForEach-Object { $_.ExecutablePath })
                if ($loaded.Count -gt 0 -and $child.Count -gt 0) { break }
                Start-Sleep -Milliseconds 200
            }
            $exited = $p.HasExited
            $wantDll = Join-Path $installDir 'conpty.dll'
            $wantOc = Join-Path $installDir 'OpenConsole.exe'
            $note = "conpty.dll=[$($loaded -join ';')] OpenConsole=[$($child -join ';')]"
            Stop-App $p $kidPids.ToArray()
            if ($exited) { throw "the app exited early (exit $($p.ExitCode)); $note" }
            if ($loaded.Count -eq 0) { throw "conpty.dll was not loaded in 15 s; $note" }
            if ($loaded.Count -ne 1 -or $loaded[0] -ine $wantDll) { throw "wrong conpty.dll: $note" }
            if ($child.Count -eq 0) { throw "no OpenConsole.exe child in 15 s; $note" }
            foreach ($c in $child) { if ($c -ine $wantOc) { throw "OpenConsole.exe from elsewhere: $note" } }
            "$($sw.ElapsedMilliseconds) ms; $note"
        }
    }

    if ($Upgrade -and $installed) {
        # Package B = package A (same binaries) with another version string, one extra file and one file removed.
        $pkgB = Join-Path $work 'package-b'
        $verB = '9.9.9-upgrade-smoke'
        $extraRel = 'licenses\upgrade-extra.txt'
        $goneRel = 'licenses\ConPTY-MIT-LICENSE.txt'
        $verA = (Get-Content -LiteralPath (Join-Path $pkg 'version.txt') -TotalCount 1).Trim()
        $null = Check 'upgrade: build package B from A (new version, one file added, one removed)' {
            Copy-Item -LiteralPath $pkg -Destination $pkgB -Recurse
            [IO.File]::WriteAllText((Join-Path $pkgB 'version.txt'), "$verB`r`n")
            [IO.File]::WriteAllText((Join-Path $pkgB $extraRel), "extra file only in package B`r`n")
            if (-not (Test-Path -LiteralPath (Join-Path $pkgB $goneRel))) { throw "$goneRel is not in package A" }
            Remove-Item -LiteralPath (Join-Path $pkgB $goneRel)
            "A $verA, B $verB"
        }
        $pkgBInstaller = Join-Path $pkgB 'install.ps1'
        $installArgs = @('-InstallDir', $installDir, '-StartMenuDir', $startMenu, '-NoRegistry')
        $installParent = Split-Path $installDir -Parent
        $installLeaf = Split-Path $installDir -Leaf
        function Get-Siblings { @(Get-ChildItem -LiteralPath $installParent -Directory -Force | Where-Object { $_.Name -like "$installLeaf.new-*" -or $_.Name -like "$installLeaf.old-*" } | ForEach-Object Name) }
        function Start-InstalledApp {
            $psi = [Diagnostics.ProcessStartInfo]::new($exe)
            $psi.UseShellExecute = $false
            $psi.CreateNoWindow = $true
            $psi.Environment['NEKOTERM_DATA_DIR'] = $dataDir
            $p = [Diagnostics.Process]::Start($psi)
            $started.Add($p)
            $p
        }
        function Stop-InstalledApp($p) {
            $kids = @(Get-CimInstance Win32_Process -Filter "ParentProcessId=$($p.Id) AND Name='OpenConsole.exe'" -ErrorAction SilentlyContinue | ForEach-Object { [int]$_.ProcessId })
            Stop-App $p $kids
        }

        # The earlier launches normally created the profile; if not, one brief launch of installed A does (waits for files, max 10 s).
        $null = Check 'upgrade: installed A has run and left a profile in the data folder' {
            if ((Get-TreeHashes $dataDir).Count -eq 0) {
                $p = Start-InstalledApp
                $sw = [Diagnostics.Stopwatch]::StartNew()
                while ($sw.Elapsed.TotalSeconds -lt 10 -and -not $p.HasExited -and (Get-TreeHashes $dataDir).Count -eq 0) { Start-Sleep -Milliseconds 300 }
                $early = $p.HasExited
                Stop-InstalledApp $p
                if ($early) { throw "the app exited early (exit $($p.ExitCode))" }
            }
            $n = (Get-TreeHashes $dataDir).Count
            if ($n -eq 0) { throw 'no profile files appeared in the data folder' }
            "$n data files"
        }
        $dataA = Get-TreeHashes $dataDir

        $null = Check 'upgrade: install.ps1 (B) over A exits 0' {
            $r = Invoke-Shell $pkgBInstaller $installArgs 'upgrade-install.log'
            if ($r.Code -ne 0) { throw "exit $($r.Code): $($r.Out)" }
            if ($r.Out -notmatch 'Upgrading NekoTerm') { throw "installer did not report an upgrade: $($r.Out)" }
            'exit 0'
        }
        $null = Check 'upgrade: manifest shows B, extra file present, removed file gone, files match B' {
            $m = @(Get-Content -LiteralPath (Join-Path $installDir 'install-manifest.txt'))
            if ($m -notcontains "version=$verB") { throw "manifest lacks version=$verB" }
            if ($m -contains "version=$verA") { throw "manifest still has version=$verA" }
            if ($m -notcontains "file=$extraRel") { throw "manifest lacks $extraRel" }
            if ($m -contains "file=$goneRel") { throw "manifest still lists $goneRel" }
            if (-not (Test-Path -LiteralPath (Join-Path $installDir $extraRel))) { throw "$extraRel not installed" }
            if (Test-Path -LiteralPath (Join-Path $installDir $goneRel)) { throw "$goneRel was not removed" }
            if ((Get-Content -LiteralPath (Join-Path $installDir 'version.txt') -TotalCount 1).Trim() -ne $verB) { throw 'installed version.txt is not B' }
            $listed = @($m | Where-Object { $_ -like 'file=*' } | ForEach-Object { $_.Substring(5) })
            foreach ($rel in $listed) {
                if ($rel -eq 'install-manifest.txt') { continue }
                if ((Get-FileHash -LiteralPath (Join-Path $installDir $rel)).Hash -ne (Get-FileHash -LiteralPath (Join-Path $pkgB $rel)).Hash) { throw "$rel differs from package B" }
            }
            $onDisk = @(Get-ChildItem -LiteralPath $installDir -Recurse -File -Force | ForEach-Object { $_.FullName.Substring($installDir.Length + 1) })
            foreach ($f in $onDisk) { if ($listed -inotcontains $f) { throw "file on disk not in the manifest: $f" } }
            "version $verB, $($listed.Count) files"
        }
        $null = Check 'upgrade: no .new-* / .old-* sibling folders left' {
            $s = @(Get-Siblings)
            if ($s.Count -gt 0) { throw "left behind: $($s -join ', ')" }
            'none'
        }
        $null = Check 'upgrade: data folder untouched' {
            $after = Get-TreeHashes $dataDir
            if ($after.Count -ne $dataA.Count) { throw "file count $($dataA.Count) -> $($after.Count)" }
            foreach ($k in $dataA.Keys) { if ($after[$k] -ne $dataA[$k]) { throw "$k changed" } }
            "$($after.Count) files unchanged"
        }
        $null = Check 'upgrade: shortcut still targets the installed exe' {
            if (-not (Test-Path -LiteralPath $lnk)) { throw 'shortcut missing' }
            $sh = New-Object -ComObject WScript.Shell
            try { $s = $sh.CreateShortcut($lnk); $t = $s.TargetPath; $ic = $s.IconLocation; [void][Runtime.InteropServices.Marshal]::ReleaseComObject($s) }
            finally { [void][Runtime.InteropServices.Marshal]::ReleaseComObject($sh) }
            if ($t -ine $exe) { throw "TargetPath is '$t'" }
            if (-not $ic.StartsWith("$exe,", [StringComparison]::OrdinalIgnoreCase)) { throw "IconLocation is '$ic'" }
            'ok'
        }

        # Running-app case: the installer must refuse and leave the install exactly as it was.
        $treeB = Get-TreeHashes $installDir
        $null = Check 'upgrade: install over a running app is refused and the install is intact' {
            $p = Start-InstalledApp
            try {
                Start-Sleep -Seconds 3
                if ($p.HasExited) { throw "the app exited early (exit $($p.ExitCode))" }
                $r = Invoke-Shell $pkgBInstaller $installArgs 'upgrade-install-running.log'
            } finally { Stop-InstalledApp $p }
            if ($r.Code -eq 0) { throw 'installer exited 0 while the app was running' }
            if ($r.Out -notmatch 'NekoTerm is running from' -or $r.Out -notmatch 'Close it and run the installer again') { throw "refusal message not as documented: $($r.Out)" }
            # The refusal must be because of the app this check started, not some other NekoTerm.
            if ($r.Out -notmatch "\b$($p.Id)\b") { throw "the refusal does not name the test app (PID $($p.Id)): $($r.Out)" }
            if ($treeB.Count -eq 0) { throw 'the install tree before the refused upgrade was empty' }
            $s = @(Get-Siblings)
            if ($s.Count -gt 0) { throw "siblings left behind: $($s -join ', ')" }
            $now = Get-TreeHashes $installDir
            if ($now.Count -ne $treeB.Count) { throw "install file count $($treeB.Count) -> $($now.Count)" }
            foreach ($k in $treeB.Keys) { if ($now[$k] -ne $treeB[$k]) { throw "$k changed" } }
            "exit $($r.Code), message ok, $($now.Count) files unchanged"
        }
    }

    if (Test-Path -LiteralPath $installDir) {
        # Every app this script started, and the OpenConsole.exe it started, must have exited before the uninstall
        # runs. An emulated (x64 on ARM64) process image is held for a moment after the process ends; an uninstall
        # that starts too early gets "access denied" on nekoterm.exe (uninstall.ps1 also retries a locked file).
        $null = Check 'everything started from the install folder has exited' {
            $sw = [Diagnostics.Stopwatch]::StartNew()
            $prefix = $installDir.TrimEnd('\') + '\'
            do {
                $left = @(Get-Process -Name nekoterm, OpenConsole -ErrorAction SilentlyContinue | Where-Object {
                    $path = $null; try { $path = $_.Path } catch { }
                    $path -and $path.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase) })
                $alive = @($started | Where-Object { -not $_.HasExited })
                if ($left.Count -eq 0 -and $alive.Count -eq 0) { break }
                Start-Sleep -Milliseconds 250
            } while ($sw.Elapsed.TotalSeconds -lt 30)
            if ($left.Count -gt 0 -or $alive.Count -gt 0) { throw "still running after 30 s: $((@($left) + @($alive) | ForEach-Object ProcessName | Sort-Object -Unique) -join ', ')" }
            "$([math]::Round($sw.Elapsed.TotalSeconds, 1)) s"
        }
        $dataBefore = Get-TreeHashes $dataDir
        $uninstaller = if ($UninstallScript) { $UninstallScript } else { Join-Path $installDir 'uninstall.ps1' }
        $null = Check 'uninstall.ps1 exits 0' {
            $r = Invoke-Shell $uninstaller @('-InstallDir', $installDir, '-StartMenuDir', $startMenu, '-NoRegistry', '-Quiet') 'uninstall.log'
            if ($r.Code -ne 0) { throw "exit $($r.Code): $($r.Out)" }
            'exit 0'
        }
        $null = Check 'install folder and shortcut are gone' {
            if (Test-Path -LiteralPath $installDir) { throw "$installDir still exists: $((Get-ChildItem -LiteralPath $installDir -Recurse -Force | ForEach-Object Name) -join ', ')" }
            if (Test-Path -LiteralPath $lnk) { throw 'shortcut still exists' }
            'removed'
        }
        $null = Check 'user data folder untouched' {
            if ($dataBefore.Count -eq 0) { throw 'the data folder was empty before the uninstall (test did not create a profile)' }
            $after = Get-TreeHashes $dataDir
            if ($after.Count -ne $dataBefore.Count) { throw "file count $($dataBefore.Count) -> $($after.Count)" }
            foreach ($k in $dataBefore.Keys) { if ($after[$k] -ne $dataBefore[$k]) { throw "$k changed" } }
            "$($after.Count) files unchanged (no -RemoveUserData: this proves only that a plain uninstall leaves data alone)"
        }
    }

    $null = Check 'real install folder, Start Menu shortcut and HKCU uninstall entry not touched' {
        $now = Get-RealState
        foreach ($k in $realBefore.Keys) { if ("$($now[$k])" -ne "$($realBefore[$k])") { throw "real state changed: $k" } }
        'unchanged'
    }
} catch {
    $setupError = "$_"
    Write-Host "install smoke: setup error: $setupError" -ForegroundColor Red
} finally {
    foreach ($p in $started) { try { if (-not $p.HasExited) { $p.Kill($true) } } catch { } }
    if (-not $KeepWork) { Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue }
}

$failed = @($checks | Where-Object { -not $_.passed })
$totalSw.Stop()
$summary = [ordered]@{
    zip = (Split-Path $Zip -Leaf); installer_shell = $InstallerShell; total_seconds = [math]::Round($totalSw.Elapsed.TotalSeconds, 1)
    passed = ($failed.Count -eq 0 -and -not $setupError); setup_error = $setupError; checks = $checks
}
$json = Join-Path $ResultsDir ("install-smoke-$InstallerShell-" + (Get-Date -Format 'yyyyMMdd-HHmmss') + '.json')
$summary | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $json -Encoding utf8
Write-Host ("install smoke ($InstallerShell): {0} ({1} of {2} checks passed, {3} s). Results: {4}" -f $(if ($failed.Count) { 'FAILED' } else { 'passed' }),
    ($checks.Count - $failed.Count), $checks.Count, $summary.total_seconds, $json)
exit $(if ($setupError) { 2 } elseif ($failed.Count) { 1 } else { 0 })
