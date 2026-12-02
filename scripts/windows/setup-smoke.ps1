<#
.SYNOPSIS
  End-to-end test of NekoTerm-Setup-<version>-<arch>.exe: silent install, uninstall entry, launch, upgrade,
  refusal while running, the in-app update flow (/waitpid, /relaunch), silent uninstall.

.DESCRIPTION
  Install goes to a throwaway folder (/dir) with a throwaway NEKOTERM_DATA_DIR. Checks:
   1. a setup exe with one payload byte changed is refused and writes nothing;
      /dir=<drive root> and a relative /dir are refused;
   2. /S /desktop install: exit 0, files and install-manifest.txt, every uninstall registry value, Start menu and
      desktop shortcuts that target the installed exe, uninstall.exe is the bare stub (no payload);
   3. smoke.ps1 (startup stage, 1 run, no SSH) against the INSTALLED nekoterm.exe (skip with -SkipSmoke);
   4. upgrade over the install with a setup B (other version, one file added, one removed): exit 0, new
      DisplayVersion, manifest, no .nt-new/.nt-old leftovers, data folder unchanged;
   5. with the installed app running: install B and uninstall are refused (exit 3, message in the log) and the
      install tree is unchanged;
   5b. update flow: with the app running, setup C /S /waitpid=<app pid> /relaunch waits; the script closes the app
      with WM_CLOSE about 2 s later; setup upgrades B 0.1.1-smoke to C 0.1.2-smoke (exit 0) and starts a new
      nekoterm.exe from the install folder (new by id or start time), which is then closed. Failure after the wait
      (a locked file): exit 1, rolled back, the old app is relaunched. /waitpid timeout (hidden /waittimeout=1500):
      exit 4, nothing changed, no relaunch. A pid that is not running, or belongs to another program: no wait.
      Malformed /waitpid values: exit 2.
   6. silent uninstall (uninstall.exe /uninstall /S): exit 0, install folder (including uninstall.exe itself),
      registry entry and shortcuts gone, data folder unchanged; and a second install + uninstall /purge removes
      only nekoterm.db (+ sidecars, exports) from its data folder.
  The real HKCU entry and the real Start menu are used (that is the default code path) only when no NekoTerm
  install exists on this PC; otherwise /regkey and /startmenu redirect them. Either way everything this script
  created is removed at the end and the real state is compared with the state before.
  The app opens a few short windows (smoke.ps1 and one launch). No NekoTerm process is left running.
  Exit code: 0 all checks passed, 1 a check failed, 2 setup problem.

.PARAMETER Setup        NekoTerm-Setup-<version>-<arch>.exe (required).
.PARAMETER ScratchDir   Default: %TEMP%\nekoterm-setup-smoke. Results (JSON) go to <ScratchDir>\results.
.PARAMETER BuildScript  build-setup.ps1 (default: next to this script); used to make setup B.
.PARAMETER SmokeScript  smoke.ps1 (default: next to this script).
.PARAMETER SkipSmoke    Leave out step 3.
.PARAMETER KeepWork     Keep the throwaway folders.
#>
#requires -Version 7
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Setup,
    [string]$ScratchDir = (Join-Path ([IO.Path]::GetTempPath()) 'nekoterm-setup-smoke'),
    [string]$BuildScript = (Join-Path $PSScriptRoot 'build-setup.ps1'),
    [string]$SmokeScript = (Join-Path $PSScriptRoot 'smoke.ps1'),
    [switch]$SkipSmoke,
    [switch]$KeepWork
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 3

if (-not $IsWindows) { Write-Host 'setup-smoke.ps1 runs on Windows only.'; exit 2 }
foreach ($f in $Setup, $BuildScript, $SmokeScript) { if (-not (Test-Path -LiteralPath $f)) { Write-Host "not found: $f"; exit 2 } }
$Setup = (Resolve-Path -LiteralPath $Setup).Path
$BuildScript = (Resolve-Path -LiteralPath $BuildScript).Path
$SmokeScript = (Resolve-Path -LiteralPath $SmokeScript).Path
New-Item -ItemType Directory -Force $ScratchDir | Out-Null
$ScratchDir = (Resolve-Path -LiteralPath $ScratchDir).Path
$ResultsDir = Join-Path $ScratchDir 'results'
New-Item -ItemType Directory -Force $ResultsDir | Out-Null

$checks = [System.Collections.Generic.List[object]]::new()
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
    ($h.GetEnumerator() | ForEach-Object { "$($_.Key)=$($_.Value)" }) -join '|'
}

$logFile = Join-Path ([IO.Path]::GetTempPath()) 'NekoTerm-Setup.log'
function Get-LogLength { if (Test-Path -LiteralPath $logFile) { (Get-Item -LiteralPath $logFile).Length } else { 0 } }
function Get-LogSince([long]$From) {
    if (-not (Test-Path -LiteralPath $logFile)) { return '' }
    $b = [IO.File]::ReadAllBytes($logFile)
    if ($From -ge $b.Length) { return '' }
    [Text.Encoding]::UTF8.GetString($b, [int]$From, $b.Length - [int]$From)
}

# Runs the exe and waits for it; returns exit code and the log text it wrote.
function Invoke-Setup([string]$Exe, [string[]]$SetupArgs, [hashtable]$EnvVars = @{}) {
    $from = Get-LogLength
    $old = @{}
    foreach ($k in $EnvVars.Keys) { $old[$k] = [Environment]::GetEnvironmentVariable($k); [Environment]::SetEnvironmentVariable($k, $EnvVars[$k]) }
    try {
        $p = Start-Process -FilePath $Exe -ArgumentList $SetupArgs -Wait -PassThru
        $code = $p.ExitCode
    } finally { foreach ($k in $old.Keys) { [Environment]::SetEnvironmentVariable($k, $old[$k]) } }
    [pscustomobject]@{ Code = $code; Log = (Get-LogSince $from) }
}

# Starts a process (not waited for) with extra environment variables, restored afterwards.
function Start-ProcessWithEnv([string]$Exe, [string[]]$ArgList, [hashtable]$EnvVars = @{}) {
    $old = @{}
    foreach ($k in $EnvVars.Keys) { $old[$k] = [Environment]::GetEnvironmentVariable($k); [Environment]::SetEnvironmentVariable($k, $EnvVars[$k]) }
    try {
        if ($ArgList.Count) { $p = Start-Process -FilePath $Exe -ArgumentList $ArgList -PassThru } else { $p = Start-Process -FilePath $Exe -PassThru }
    } finally { foreach ($k in $old.Keys) { [Environment]::SetEnvironmentVariable($k, $old[$k]) } }
    $p
}
function Start-App { $p = Start-ProcessWithEnv $exe @() @{ NEKOTERM_DATA_DIR = $data }; $procs.Add($p); $p }

if (-not ('SmokeWin' -as [type])) {
    Add-Type -TypeDefinition @'
using System; using System.Runtime.InteropServices;
public static class SmokeWin {
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
    [DllImport("winsqlite3.dll", CallingConvention = CallingConvention.Cdecl)] static extern int sqlite3_open(byte[] file, out IntPtr db);
    [DllImport("winsqlite3.dll", CallingConvention = CallingConvention.Cdecl)] static extern int sqlite3_busy_timeout(IntPtr db, int ms);
    [DllImport("winsqlite3.dll", CallingConvention = CallingConvention.Cdecl)] static extern int sqlite3_exec(IntPtr db, byte[] sql, IntPtr cb, IntPtr arg, out IntPtr err);
    [DllImport("winsqlite3.dll", CallingConvention = CallingConvention.Cdecl)] static extern int sqlite3_close(IntPtr db);
    static byte[] Z(string s) { var b = System.Text.Encoding.UTF8.GetBytes(s); var r = new byte[b.Length + 1]; Array.Copy(b, r, b.Length); return r; }
    // Runs one SQL text against a database file; throws on any error (for example no such table yet).
    public static void Exec(string file, string sql) {
        IntPtr db; int rc = sqlite3_open(Z(file), out db);
        if (rc != 0) { if (db != IntPtr.Zero) sqlite3_close(db); throw new Exception("sqlite3_open rc=" + rc); }
        sqlite3_busy_timeout(db, 5000);
        try { IntPtr err; rc = sqlite3_exec(db, Z(sql), IntPtr.Zero, IntPtr.Zero, out err); if (rc != 0) throw new Exception("sqlite3_exec rc=" + rc); }
        finally { sqlite3_close(db); }
    }
}
'@
}

function Wait-Until([scriptblock]$Cond, [int]$Seconds = 20) {
    $end = [DateTime]::UtcNow.AddSeconds($Seconds)
    while ([DateTime]::UtcNow -lt $end) { if (& $Cond) { return $true }; Start-Sleep -Milliseconds 200 }
    [bool](& $Cond)
}

function Get-Procs([string]$Dir) {
    $prefix = $Dir.TrimEnd('\') + '\'
    @(Get-Process -ErrorAction SilentlyContinue | Where-Object {
        $p = $null; try { $p = $_.Path } catch { }
        $p -and $p.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase) })
}
function Stop-Procs([string]$Dir) {
    foreach ($p in Get-Procs $Dir) { try { $p.Kill($true) } catch { }; $p.WaitForExit(3000) | Out-Null }
}

# ---- state before ----
$realKeyName = 'NekoTerm'
$realKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\$realKeyName"
$realLnk = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\NekoTerm.lnk'
$realInstall = if ($env:LOCALAPPDATA) { Join-Path $env:LOCALAPPDATA 'Programs\NekoTerm' } else { $null }
function Get-RealState {
    $ra = $null
    try { $ra = (Get-ItemProperty -LiteralPath 'HKCU:\Software\RegisteredApplications' -Name NekoTerm -ErrorAction Stop).NekoTerm } catch { }
    [ordered]@{
        key = (Test-Path -LiteralPath $realKey)
        keyValues = $(if (Test-Path -LiteralPath $realKey) { (Get-ItemProperty -LiteralPath $realKey | ConvertTo-Json -Compress) } else { '' })
        lnk = (Test-Path -LiteralPath $realLnk)
        lnkTime = $(if (Test-Path -LiteralPath $realLnk) { (Get-Item -LiteralPath $realLnk).LastWriteTimeUtc.Ticks } else { 0 })
        install = $(if ($realInstall) { Get-TreeHashes $realInstall } else { '' })
        osProgId = (Test-Path -LiteralPath 'HKCU:\Software\Classes\NekoTerm.URL.ssh')
        osCaps = (Test-Path -LiteralPath 'HKCU:\Software\NekoTerm\Capabilities')
        osRegApp = "$ra"
        osDirBg = (Test-Path -LiteralPath 'HKCU:\Software\Classes\Directory\Background\shell\NekoTerm')
        osDir = (Test-Path -LiteralPath 'HKCU:\Software\Classes\Directory\shell\NekoTerm')
    } | ConvertTo-Json -Compress
}
$realBefore = Get-RealState
$useReal = -not ((Test-Path -LiteralPath $realKey) -or (Test-Path -LiteralPath $realLnk) -or ($realInstall -and (Test-Path -LiteralPath $realInstall)))

$work = Join-Path $ScratchDir 'work'
if (Test-Path -LiteralPath $work) { Remove-Item -LiteralPath $work -Recurse -Force }
New-Item -ItemType Directory -Force $work | Out-Null
$inst = Join-Path $work 'Programs\NekoTerm'
$data = Join-Path $work 'data'
$deskDir = Join-Path $work 'Desktop'
$purgeData = Join-Path $work 'purge-data'
$purgeInst = Join-Path $work 'purge-inst'
if ($useReal) {
    $regName = $realKeyName; $smDir = Split-Path -Parent $realLnk
    $hooks = @()
} else {
    $regName = 'NekoTermSetupSmoke'; $smDir = Join-Path $work 'StartMenu'
    $hooks = @("/regkey=$regName", "/startmenu=$smDir")
}
$xKeyName = 'NekoTermSetupSmokeX'
$xKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\$xKeyName"
$regPath = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\$regName"
$lnk = Join-Path $smDir 'NekoTerm.lnk'
$deskLnk = Join-Path $deskDir 'NekoTerm.lnk'
New-Item -ItemType Directory -Force $data, $deskDir | Out-Null
Write-Host ("== setup smoke: {0} ({1}) ==" -f (Split-Path -Leaf $Setup), $(if ($useReal) { 'real HKCU entry and Start menu, removed afterwards' } else { 'redirected registry key and Start menu: a NekoTerm install already exists here' }))

$procs = [System.Collections.Generic.List[Diagnostics.Process]]::new()
$setupError = $null
try {
    $setupBytes = [IO.File]::ReadAllBytes($Setup)
    $trailer = $setupBytes[($setupBytes.Length - 56)..($setupBytes.Length - 1)]
    $zipLen = [int][BitConverter]::ToUInt64($trailer, 16)
    $stubLen = $setupBytes.Length - 56 - $zipLen
    if ([Text.Encoding]::ASCII.GetString($trailer, 0, 15) -ne 'NEKOTERMSETUPv1') { throw 'the setup exe has no payload trailer' }

    # 1. refusals that must write nothing
    $bad = Join-Path $work 'tampered-setup.exe'
    $bytes = $setupBytes.Clone(); $bytes[$stubLen + 100] = $bytes[$stubLen + 100] -bxor 0xFF
    [IO.File]::WriteAllBytes($bad, $bytes)
    $badDir = Join-Path $work 'tampered-target'
    Check 'damaged payload: refused (exit 1), checksum message in the log, nothing written' {
        $r = Invoke-Setup $bad (@('/S', "/dir=$badDir") + $hooks)
        $nothing = -not (Test-Path -LiteralPath $badDir) -and -not (Test-Path -LiteralPath $regPath) -and -not (Test-Path -LiteralPath $lnk)
        if ($r.Code -eq 1 -and $r.Log -match 'checksum' -and $nothing) { "exit 1" } else { throw "exit $($r.Code), nothing written=$nothing, log: $($r.Log)" }
    } | Out-Null
    Check 'drive root and relative /dir are refused (exit 1)' {
        $a = Invoke-Setup $Setup (@('/S', '/dir=C:\') + $hooks)
        $b = Invoke-Setup $Setup (@('/S', '/dir=relative\folder') + $hooks)
        if ($a.Code -eq 1 -and $b.Code -eq 1 -and -not (Test-Path -LiteralPath $regPath)) { 'exit 1, exit 1' } else { $false }
    } | Out-Null
    Check 'unknown flag is a usage error (exit 2)' { (Invoke-Setup $Setup @('/S', '/bogus')).Code -eq 2 } | Out-Null

    # 2. silent install
    $envData = @{ NEKOTERM_DATA_DIR = $data }
    $r = Invoke-Setup $Setup (@('/S', "/dir=$inst", '/desktop', "/desktopdir=$deskDir") + $hooks) $envData
    Check 'silent install: exit 0' { if ($r.Code -eq 0) { "log: $(($r.Log -split "`n" | Select-Object -Last 2) -join ' / ')" } else { throw "exit $($r.Code): $($r.Log)" } } | Out-Null
    $exe = Join-Path $inst 'nekoterm.exe'
    $manifestPath = Join-Path $inst 'install-manifest.txt'
    $manifest = if (Test-Path -LiteralPath $manifestPath) { Get-Content -LiteralPath $manifestPath } else { @() }
    $version = ($manifest | Where-Object { $_ -like 'version=*' } | Select-Object -First 1) -replace '^version=', ''
    Check 'installed files match the manifest, and every file is listed' {
        $listed = @($manifest | Where-Object { $_ -like 'file=*' } | ForEach-Object { $_.Substring(5) -replace '/', '\' })
        $onDisk = @(Get-ChildItem -LiteralPath $inst -Recurse -File | ForEach-Object { $_.FullName.Substring($inst.Length + 1) })
        $missing = @($listed | Where-Object { $_ -notin $onDisk }); $extra = @($onDisk | Where-Object { $_ -notin $listed })
        foreach ($need in 'nekoterm.exe', 'conpty.dll', 'OpenConsole.exe', 'uninstall.exe') { if ($need -notin $listed) { throw "manifest lacks $need" } }
        if ($missing.Count -eq 0 -and $extra.Count -eq 0 -and $listed.Count -ge 8) { "$($listed.Count) files, version $version" } else { throw "missing: $missing extra: $extra" }
    } | Out-Null
    Check 'uninstall.exe is the bare stub (no payload), much smaller than the setup' {
        $u = [IO.File]::ReadAllBytes((Join-Path $inst 'uninstall.exe'))
        $tailText = [Text.Encoding]::ASCII.GetString($u, [Math]::Max(0, $u.Length - 56), 15)
        if ($tailText -ne 'NEKOTERMSETUPv1' -and $u.Length -eq $stubLen) { "$([math]::Round($u.Length/1KB)) KB vs $([math]::Round($setupBytes.Length/1KB)) KB" } else { $false }
    } | Out-Null
    Check 'uninstall registry entry: every required value' {
        if (-not (Test-Path -LiteralPath $regPath)) { return $false }
        $k = Get-ItemProperty -LiteralPath $regPath
        $unin = Join-Path $inst 'uninstall.exe'
        $want = [ordered]@{ DisplayName = 'NekoTerm'; DisplayVersion = $version; Publisher = 'NekoTerm'; DisplayIcon = $exe; InstallLocation = $inst
            UninstallString = "`"$unin`" /uninstall"; QuietUninstallString = "`"$unin`" /uninstall /S" }
        foreach ($n in $want.Keys) { if ($k.$n -ne $want[$n]) { throw "$n is '$($k.$n)', expected '$($want[$n])'" } }
        if ($k.NoModify -ne 1 -or $k.NoRepair -ne 1) { return 'NoModify/NoRepair not 1' -and $false }
        if ($k.EstimatedSize -lt 1000) { throw "EstimatedSize $($k.EstimatedSize)" }
        "EstimatedSize $($k.EstimatedSize) KB"
    } | Out-Null
    Check 'Start menu and desktop shortcuts target the installed exe' {
        $sh = New-Object -ComObject WScript.Shell
        try {
            foreach ($l in $lnk, $deskLnk) {
                if (-not (Test-Path -LiteralPath $l)) { throw "missing $l" }
                $s = $sh.CreateShortcut($l)
                if ($s.TargetPath -ne $exe) { throw "$l -> $($s.TargetPath)" }
            }
        } finally { [void][Runtime.InteropServices.Marshal]::ReleaseComObject($sh) }
        $true
    } | Out-Null

    # 3. app start from the installed exe
    if (-not $SkipSmoke) {
        Check 'smoke.ps1 against the installed exe (startup)' {
            $out = & (Get-Process -Id $PID).Path -NoProfile -File $SmokeScript -Exe $exe -ScratchDir (Join-Path $work 'smoke') -DataDir $data -Runs 1 -SkipSsh 2>&1 | ForEach-Object { "$_" }
            $out | Set-Content -LiteralPath (Join-Path $ResultsDir 'smoke.log') -Encoding utf8
            if ($LASTEXITCODE -eq 0) { 'passed' } else { throw "exit $LASTEXITCODE (see results\smoke.log)" }
        } | Out-Null
        Stop-Procs $inst
    }
    $dataBefore = Get-TreeHashes $data

    # 4. upgrade: setup B = zip A with another version, one file added, one removed
    $zipA = Join-Path $work 'a.zip'
    [IO.File]::WriteAllBytes($zipA, $setupBytes[$stubLen..($stubLen + $zipLen - 1)])
    Add-Type -AssemblyName System.IO.Compression, System.IO.Compression.FileSystem
    $zb = [System.IO.Compression.ZipFile]::Open($zipA, 'Update')
    try {
        $ve = $zb.Entries | Where-Object { $_.FullName -match '/version\.txt$' } | Select-Object -First 1
        $root = $ve.FullName -replace 'version\.txt$', ''
        $ve.Delete()
        $w = New-Object IO.StreamWriter($zb.CreateEntry($root + 'version.txt').Open()); $w.WriteLine('0.1.1-smoke'); $w.Dispose()
        $w = New-Object IO.StreamWriter($zb.CreateEntry($root + 'licenses/upgrade-extra.txt').Open()); $w.WriteLine('added by the upgrade'); $w.Dispose()
        $gone = $zb.Entries | Where-Object { $_.FullName -eq ($root + 'licenses/ConPTY-MIT-LICENSE.txt') } | Select-Object -First 1
        if ($gone) { $gone.Delete() }
    } finally { $zb.Dispose() }
    $stubFile = Join-Path $work 'stub.exe'
    [IO.File]::WriteAllBytes($stubFile, $setupBytes[0..($stubLen - 1)])
    $archName = ($Setup -replace '^.*-(arm64|x64)\.exe$', '$1')
    $bOut = Join-Path $work 'b'
    & $BuildScript -Arch $archName -Zip $zipA -OutDir $bOut -Stub $stubFile -TestPayloadVersionMismatch | Out-Null
    $setupB = Join-Path $bOut "NekoTerm-Setup-0.1.1-smoke-$archName.exe"
    if (-not (Test-Path -LiteralPath $setupB)) { throw "setup B was not built: $setupB" }
    # Setups C and D: the same package as B with newer versions, so the update scenarios are real upgrades
    # (installed B 0.1.1-smoke -> C 0.1.2-smoke -> D 0.1.3-smoke).
    function New-VersionSetup([string]$Ver) {
        $z = Join-Path $work "v-$Ver.zip"
        Copy-Item -LiteralPath $zipA -Destination $z -Force
        $zv = [System.IO.Compression.ZipFile]::Open($z, 'Update')
        try {
            $e = $zv.Entries | Where-Object { $_.FullName -match '/version\.txt$' } | Select-Object -First 1
            $rt = $e.FullName -replace 'version\.txt$', ''
            $e.Delete()
            $sw = New-Object IO.StreamWriter($zv.CreateEntry($rt + 'version.txt').Open()); $sw.WriteLine($Ver); $sw.Dispose()
        } finally { $zv.Dispose() }
        $od = Join-Path $work "v-$Ver"
        & $BuildScript -Arch $archName -Zip $z -OutDir $od -Stub $stubFile -TestPayloadVersionMismatch | Out-Null
        $p = Join-Path $od "NekoTerm-Setup-$Ver-$archName.exe"
        if (-not (Test-Path -LiteralPath $p)) { throw "setup $Ver was not built: $p" }
        $p
    }
    $setupC = New-VersionSetup '0.1.2-smoke'
    $setupD = New-VersionSetup '0.1.3-smoke'

    $r = Invoke-Setup $setupB (@('/S', "/dir=$inst") + $hooks) $envData
    Check 'upgrade in place: exit 0, new version in registry and manifest' {
        $k = Get-ItemProperty -LiteralPath $regPath
        $mf = Get-Content -LiteralPath $manifestPath
        if ($r.Code -eq 0 -and $k.DisplayVersion -eq '0.1.1-smoke' -and ($mf -contains 'version=0.1.1-smoke')) { 'DisplayVersion 0.1.1-smoke' } else { throw "exit $($r.Code) $($r.Log)" }
    } | Out-Null
    Check 'upgrade: added file present, removed file gone, no .nt-new/.nt-old leftovers, desktop shortcut kept in manifest' {
        $leftovers = @(Get-ChildItem -LiteralPath $inst -Recurse -Force | Where-Object { $_.Name -match '\.nt-(new|old)$' })
        $mf = Get-Content -LiteralPath $manifestPath
        if ((Test-Path (Join-Path $inst 'licenses\upgrade-extra.txt')) -and -not (Test-Path (Join-Path $inst 'licenses\ConPTY-MIT-LICENSE.txt')) -and $leftovers.Count -eq 0 -and ($mf -contains "shortcut=$deskLnk")) { 'ok' } else { $false }
    } | Out-Null
    Check 'upgrade: data folder unchanged' { (Get-TreeHashes $data) -eq $dataBefore } | Out-Null

    # 5. refusal while the app runs from the install folder
    $oldData = $env:NEKOTERM_DATA_DIR
    $env:NEKOTERM_DATA_DIR = $data
    try { $app = Start-Process -FilePath $exe -PassThru } finally { if ($null -eq $oldData) { Remove-Item Env:NEKOTERM_DATA_DIR -ErrorAction SilentlyContinue } else { $env:NEKOTERM_DATA_DIR = $oldData } }
    $procs.Add($app)
    $alive = Wait-Until { $app.Refresh(); -not $app.HasExited -and $app.MainWindowHandle -ne 0 } 20
    Check 'the installed app started and shows a window' { if ($alive) { "pid $($app.Id)" } else { $false } } | Out-Null
    $treeBefore = Get-TreeHashes $inst
    $r = Invoke-Setup $setupB (@('/S', "/dir=$inst") + $hooks) $envData
    Check 'install while running: refused (exit 3), message names the folder and the pid, tree unchanged' {
        if ($r.Code -eq 3 -and $r.Log -match 'is running from' -and $r.Log -match "process id $($app.Id)\b" -and (Get-TreeHashes $inst) -eq $treeBefore) { 'exit 3' } else { throw "exit $($r.Code): $($r.Log)" }
    } | Out-Null
    $r = Invoke-Setup (Join-Path $inst 'uninstall.exe') @('/uninstall', '/S') $envData
    Check 'uninstall while running: refused (exit 3), nothing removed' {
        if ($r.Code -eq 3 -and $r.Log -match 'is running from' -and (Get-TreeHashes $inst) -eq $treeBefore -and (Test-Path -LiteralPath $regPath)) { 'exit 3' } else { throw "exit $($r.Code): $($r.Log)" }
    } | Out-Null
    # end the app (close, then kill) and anything it started from the install folder
    try { [void]$app.CloseMainWindow() } catch { }
    if (-not $app.WaitForExit(6000)) { try { $app.Kill($true) } catch { } }
    Stop-Procs $inst
    Check 'no process left in the install folder' { @(Get-Procs $inst).Count -eq 0 } | Out-Null

    # 5b. the in-app update: the app runs "Setup /S /waitpid=<pid> /relaunch" and exits about 2 s later.
    #     Installed now: B (0.1.1-smoke). C (0.1.2-smoke) is the real upgrade; D (0.1.3-smoke) comes later.
    foreach ($badArg in '/waitpid=abc', '/waitpid=0', '/waitpid=-4', '/waitpid=', '/waittimeout=500') {
        Check "bad argument $badArg is a usage error (exit 2)" { $c = (Invoke-Setup $setupC (@('/S', "/dir=$inst", $badArg) + $hooks) $envData).Code; if ($c -eq 2) { 'exit 2' } else { throw "exit $c" } } | Out-Null
    }
    # The close button asks "Quit NekoTerm?" while a shell runs; switch that question off in the throwaway profile
    # (run the app once so the schema exists, write the setting, end it).
    $app = Start-App
    $dbFile = Join-Path $data 'nekoterm.db'
    Check 'update: profile prepared (confirm_on_close off in the throwaway data folder)' {
        $ok = Wait-Until { try { [SmokeWin]::Exec($dbFile, "INSERT OR REPLACE INTO settings(key,value,updated_at) VALUES('confirm_on_close','false',0);"); $true } catch { $false } } 20
        if ($ok) { 'ok' } else { $false }
    } | Out-Null
    Start-Sleep -Milliseconds 1000
    try { $app.Kill($true) } catch { }
    $app.WaitForExit(5000) | Out-Null
    Stop-Procs $inst

    # A process counts as "new" when its id or its start time differs from the old one (ids get reused).
    function Get-NewApp($Old) {
        @(Get-Procs $inst | Where-Object { $_.ProcessName -eq 'nekoterm' -and ($_.Id -ne $Old.Id -or $_.StartTime -ne $Old.StartTime) })[0]
    }

    $app = Start-App
    $alive = Wait-Until { $app.Refresh(); -not $app.HasExited -and $app.MainWindowHandle -ne 0 } 20
    Check 'update: the installed app (0.1.1-smoke) started and shows a window' { if ($alive) { "pid $($app.Id)" } else { $false } } | Out-Null
    $old = [pscustomobject]@{ Id = $app.Id; StartTime = $app.StartTime }
    $treeBefore = Get-TreeHashes $inst
    $from = Get-LogLength
    $su = Start-ProcessWithEnv $setupC (@('/S', "/dir=$inst", "/waitpid=$($old.Id)", '/relaunch') + $hooks) $envData
    Start-Sleep -Milliseconds 2000
    $waiting = -not $su.HasExited
    $treeWhileWaiting = Get-TreeHashes $inst
    [void][SmokeWin]::PostMessage($app.MainWindowHandle, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)   # WM_CLOSE
    $exited = $su.WaitForExit(40000)
    if (-not $exited) { try { $su.Kill() } catch { } }
    $ulog = Get-LogSince $from
    Check 'update: setup waited while the app ran, then finished (exit 0)' {
        if ($waiting -and $exited -and $su.ExitCode -eq 0 -and $ulog -match 'waiting up to' -and $ulog -notmatch 'FAILED') { 'waited, exit 0' } else { throw "waiting=$waiting exited=$exited exit=$(if ($exited) { $su.ExitCode }): $ulog" }
    } | Out-Null
    Check 'update: the app had exited from WM_CLOSE (not killed by the script) and nothing was replaced while it ran' {
        if ($app.HasExited -and $treeWhileWaiting -eq $treeBefore) { 'ok' } else { throw "app exited=$($app.HasExited), tree unchanged while waiting=$($treeWhileWaiting -eq $treeBefore)" }
    } | Out-Null
    Check 'update: upgraded 0.1.1-smoke -> 0.1.2-smoke (registry and manifest)' {
        $k = Get-ItemProperty -LiteralPath $regPath
        $mf = Get-Content -LiteralPath $manifestPath
        if ($k.DisplayVersion -eq '0.1.2-smoke' -and ($mf -contains 'version=0.1.2-smoke') -and $ulog -notmatch 'downgrade') { 'DisplayVersion 0.1.2-smoke' } else { throw "DisplayVersion $($k.DisplayVersion), expected 0.1.2-smoke; log: $ulog" }
    } | Out-Null
    $fresh = $null
    Check 'update: /relaunch started a new nekoterm.exe from the install folder' {
        $ok = Wait-Until { $script:fresh = Get-NewApp $old; [bool]$script:fresh } 20
        if ($ok -and (Get-LogSince $from) -match 'relaunched NekoTerm') { "pid $($script:fresh.Id)" } else { throw "no new nekoterm.exe: $(Get-LogSince $from)" }
    } | Out-Null
    if ($fresh) {
        $procs.Add($fresh)
        Wait-Until { $fresh.Refresh(); $fresh.MainWindowHandle -ne 0 } 15 | Out-Null
        [void][SmokeWin]::PostMessage($fresh.MainWindowHandle, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)
        if (-not $fresh.WaitForExit(8000)) { try { $fresh.Kill($true) } catch { } }
    }
    Stop-Procs $inst
    Check 'update: no process left in the install folder' { @(Get-Procs $inst).Count -eq 0 } | Out-Null

    # 5b2. the install fails after the app has gone (a locked file makes the swap roll back): setup exits 1 and the
    #      old, intact app is started again.
    $lockFile = Join-Path $inst 'licenses\upgrade-extra.txt'
    $app = Start-App
    $alive = Wait-Until { $app.Refresh(); -not $app.HasExited -and $app.MainWindowHandle -ne 0 } 20
    $old = [pscustomobject]@{ Id = $app.Id; StartTime = $app.StartTime }
    $treeBefore = Get-TreeHashes $inst
    $from = Get-LogLength
    $lock = [IO.File]::Open($lockFile, 'Open', 'Read', 'None')
    try {
        $su = Start-ProcessWithEnv $setupD (@('/S', "/dir=$inst", "/waitpid=$($old.Id)", '/relaunch') + $hooks) $envData
        Start-Sleep -Milliseconds 1500
        [void][SmokeWin]::PostMessage($app.MainWindowHandle, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)
        $exited = $su.WaitForExit(40000)
        if (-not $exited) { try { $su.Kill() } catch { } }
        $fresh = $null
        Wait-Until { $script:fresh = Get-NewApp $old; [bool]$script:fresh } 20 | Out-Null
    } finally { $lock.Dispose() }
    $ulog = Get-LogSince $from
    Check 'failed update (locked file): exit 1, rolled back to 0.1.2-smoke, tree unchanged' {
        $k = Get-ItemProperty -LiteralPath $regPath
        if ($alive -and $app.HasExited -and $exited -and $su.ExitCode -eq 1 -and $ulog -match 'FAILED \(1\)' -and $k.DisplayVersion -eq '0.1.2-smoke' -and (Get-TreeHashes $inst) -eq $treeBefore) { 'exit 1' } else { throw "alive=$alive app exited=$($app.HasExited) exited=$exited exit=$(if ($exited) { $su.ExitCode }) version $($k.DisplayVersion): $ulog" }
    } | Out-Null
    Check 'failed update: the existing (old) nekoterm.exe was relaunched and the log says so' {
        if ($fresh -and $ulog -match 'relaunched the existing NekoTerm') { "pid $($fresh.Id)" } else { throw "no relaunched app: $ulog" }
    } | Out-Null
    if ($fresh) {
        $procs.Add($fresh)
        Wait-Until { $fresh.Refresh(); $fresh.MainWindowHandle -ne 0 } 15 | Out-Null
        [void][SmokeWin]::PostMessage($fresh.MainWindowHandle, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)
        if (-not $fresh.WaitForExit(8000)) { try { $fresh.Kill($true) } catch { } }
    }
    Stop-Procs $inst
    Check 'failed update: no process left in the install folder' { @(Get-Procs $inst).Count -eq 0 } | Out-Null

    # 5c. timeout: the app keeps running, setup gives up after the (test-shortened) wait with exit 4 and does not
    #     relaunch (the app was never stopped)
    $app = Start-App
    $alive = Wait-Until { $app.Refresh(); -not $app.HasExited -and $app.MainWindowHandle -ne 0 } 20
    $treeBefore = Get-TreeHashes $inst
    $t0 = [DateTime]::UtcNow
    $r = Invoke-Setup $setupD (@('/S', "/dir=$inst", "/waitpid=$($app.Id)", '/relaunch', '/waittimeout=1500') + $hooks) $envData
    $dt = ([DateTime]::UtcNow - $t0).TotalMilliseconds
    Check 'waitpid timeout: exit 4 after about the short wait, message with seconds in the log, app still running, no second app, tree unchanged' {
        $still = -not $app.HasExited
        $napps = @(Get-Procs $inst | Where-Object { $_.ProcessName -eq 'nekoterm' }).Count
        if ($alive -and $r.Code -eq 4 -and $r.Log -match 'Timed out after 1\.5 s' -and $r.Log -notmatch 'relaunched' -and $dt -ge 1400 -and $dt -lt 15000 -and $still -and $napps -eq 1 -and (Get-TreeHashes $inst) -eq $treeBefore) { "exit 4 after $([math]::Round($dt)) ms" } else { throw "alive=$alive exit $($r.Code) after $([math]::Round($dt)) ms, still running=${still}, apps=${napps}: $($r.Log)" }
    } | Out-Null
    try { [void]$app.CloseMainWindow() } catch { }
    if (-not $app.WaitForExit(6000)) { try { $app.Kill($true) } catch { } }
    Stop-Procs $inst

    # 5d. a pid that is not running: carry on at once (no wait) and install the real upgrade 0.1.2 -> 0.1.3
    $gp = Start-Process -FilePath (Get-Process -Id $PID).Path -ArgumentList '-NoProfile', '-Command', 'exit 0' -PassThru -Wait
    $gonePid = $gp.Id; $gp.Dispose(); [GC]::Collect(); [GC]::WaitForPendingFinalizers()
    $t0 = [DateTime]::UtcNow
    $r = Invoke-Setup $setupD (@('/S', "/dir=$inst", "/waitpid=$gonePid") + $hooks) $envData
    $dt = ([DateTime]::UtcNow - $t0).TotalMilliseconds
    Check 'waitpid with a pid that is not running: no wait, upgrades 0.1.2 -> 0.1.3 (exit 0), nothing started' {
        $k = Get-ItemProperty -LiteralPath $regPath
        if ($r.Code -eq 0 -and $r.Log -match 'is not running|has exited' -and $dt -lt 10000 -and $k.DisplayVersion -eq '0.1.3-smoke' -and @(Get-Procs $inst).Count -eq 0) { "exit 0 in $([math]::Round($dt)) ms" } else { throw "exit $($r.Code) in $([math]::Round($dt)) ms, version $($k.DisplayVersion): $($r.Log)" }
    } | Out-Null
    # a pid that belongs to another program (pid reuse): not waited for
    $other = Start-Process -FilePath (Get-Process -Id $PID).Path -ArgumentList '-NoProfile', '-Command', 'Start-Sleep 60' -PassThru
    try {
        $t0 = [DateTime]::UtcNow
        $r = Invoke-Setup $setupC (@('/S', "/dir=$inst", "/waitpid=$($other.Id)") + $hooks) $envData
        $dt = ([DateTime]::UtcNow - $t0).TotalMilliseconds
        Check 'waitpid with a pid that is not a nekoterm.exe: treated as not running (no 60 s wait)' {
            if ($r.Code -eq 0 -and $r.Log -match 'is not running' -and $dt -lt 10000) { "exit 0 in $([math]::Round($dt)) ms" } else { throw "exit $($r.Code) in $([math]::Round($dt)) ms: $($r.Log)" }
        } | Out-Null
    } finally { try { $other.Kill() } catch { } }

    # 6. silent uninstall
    $dataBefore = Get-TreeHashes $data
    $r = Invoke-Setup (Join-Path $inst 'uninstall.exe') @('/uninstall', '/S') $envData
    Check 'silent uninstall: exit 0' { if ($r.Code -eq 0) { 'exit 0' } else { throw "exit $($r.Code): $($r.Log)" } } | Out-Null
    # uninstall.exe cannot delete itself while it runs: a helper removes it and the folder about 2 s later
    Check 'install folder removed (including uninstall.exe), within 20 s' { Wait-Until { -not (Test-Path -LiteralPath $inst) } 20 } | Out-Null
    Check 'registry entry and both shortcuts removed' {
        if (-not (Test-Path -LiteralPath $regPath) -and -not (Test-Path -LiteralPath $lnk) -and -not (Test-Path -LiteralPath $deskLnk)) { 'ok' } else { $false }
    } | Out-Null
    Check 'data folder unchanged by the uninstall' { (Get-TreeHashes $data) -eq $dataBefore } | Out-Null
    Check 'the temporary uninstaller copy is removed' { Wait-Until { -not (Get-ChildItem ([IO.Path]::GetTempPath()) -Filter 'NekoTerm-Uninstall-*.exe' -ErrorAction SilentlyContinue) } 10 } | Out-Null

    # 6b. /purge removes only NekoTerm's own data files
    New-Item -ItemType Directory -Force $purgeData | Out-Null
    foreach ($n in 'nekoterm.db', 'nekoterm.db-wal', 'nekoterm-export-20260101.json', 'other.txt') { Set-Content -LiteralPath (Join-Path $purgeData $n) -Value 'x' }
    $penv = @{ NEKOTERM_DATA_DIR = $purgeData }
    $r = Invoke-Setup $Setup (@('/S', "/dir=$purgeInst") + $hooks) $penv
    $r2 = Invoke-Setup (Join-Path $purgeInst 'uninstall.exe') @('/uninstall', '/S', '/purge') $penv
    Check '/purge: database and export gone, other.txt kept; plain uninstall kept the data before' {
        $left = @(Get-ChildItem -LiteralPath $purgeData -File | ForEach-Object Name)
        if ($r.Code -eq 0 -and $r2.Code -eq 0 -and ($left -join ',') -eq 'other.txt') { 'left: other.txt' } else { throw "codes $($r.Code)/$($r2.Code), left: $left" }
    } | Out-Null
    Wait-Until { -not (Test-Path -LiteralPath $purgeInst) } 20 | Out-Null

    # 7. more scenarios, always with a redirected registry key and Start menu
    $x = Join-Path $work 'extra'
    $xi = Join-Path $x 'inst'
    $outside = Join-Path $x 'outside'
    $hx = @("/regkey=$xKeyName", "/startmenu=$(Join-Path $x 'sm')")
    New-Item -ItemType Directory -Force $outside | Out-Null
    $xexe = Join-Path $xi 'nekoterm.exe'

    # 7a. crash leftovers: the remains of an interrupted first install do not block the next install
    New-Item -ItemType Directory -Force (Join-Path $xi 'licenses') | Out-Null
    Set-Content -LiteralPath (Join-Path $xi 'conpty.dll.nt-new') -Value 'half written'
    Set-Content -LiteralPath $xexe -Value 'partial'
    $r = Invoke-Setup $Setup (@('/S', "/dir=$xi") + $hx)
    Check 'install over the remains of an interrupted install: exit 0, leftovers gone, real exe in place' {
        $left = @(Get-ChildItem -LiteralPath $xi -Recurse -Force | Where-Object { $_.Name -match '\.nt-(new|old|del)$' })
        if ($r.Code -eq 0 -and $left.Count -eq 0 -and (Get-Item -LiteralPath $xexe).Length -gt 1MB) { 'ok' } else { throw "exit $($r.Code), leftovers $($left.Count): $($r.Log)" }
    } | Out-Null

    # 7b. a junction inside the install folder (mklink /J needs no admin): install and uninstall must not follow it
    $sentinel = Join-Path $outside 'ConPTY-MIT-LICENSE.txt'
    Set-Content -LiteralPath $sentinel -Value 'outside sentinel'
    $sentinelHash = (Get-FileHash -LiteralPath $sentinel).Hash
    Remove-Item -LiteralPath (Join-Path $xi 'licenses') -Recurse -Force
    cmd /c mklink /J "$(Join-Path $xi 'licenses')" "$outside" | Out-Null
    $r = Invoke-Setup $Setup (@('/S', "/dir=$xi") + $hx)
    Check 'junction in the install folder: upgrade refused, nothing written through it' {
        $outFiles = @(Get-ChildItem -LiteralPath $outside -Force | ForEach-Object Name)
        if ($r.Code -eq 1 -and $r.Log -match 'junction or symbolic link' -and (Get-FileHash -LiteralPath $sentinel).Hash -eq $sentinelHash -and ($outFiles -join ',') -eq 'ConPTY-MIT-LICENSE.txt') { 'exit 1' } else { throw "exit $($r.Code), outside: $outFiles, log: $($r.Log)" }
    } | Out-Null
    $r = Invoke-Setup (Join-Path $xi 'uninstall.exe') @('/uninstall', '/S')
    Check 'junction in the install folder: uninstall refused, outside file untouched, other files kept, registry kept' {
        if ($r.Code -eq 1 -and (Get-FileHash -LiteralPath $sentinel).Hash -eq $sentinelHash -and (Test-Path -LiteralPath $xexe) -and (Test-Path -LiteralPath $xKey) -and -not (Get-ChildItem -LiteralPath $xi -Recurse -Force -Filter '*.nt-del')) { 'exit 1' } else { throw "exit $($r.Code): $($r.Log)" }
    } | Out-Null
    cmd /c rmdir "$(Join-Path $xi 'licenses')" | Out-Null
    $r = Invoke-Setup (Join-Path $xi 'uninstall.exe') @('/uninstall', '/S')
    Check 'after the junction is removed, the uninstall can simply be run again and completes' {
        $gone = Wait-Until { -not (Test-Path -LiteralPath $xi) } 20
        if ($r.Code -eq 0 -and $gone -and -not (Test-Path -LiteralPath $xKey)) { 'ok' } else { throw "exit $($r.Code), folder gone $gone" }
    } | Out-Null
    Remove-Item -LiteralPath $sentinel -Force

    # 7c. a locked file: the uninstall stops before removing anything; closing the file and rerunning completes
    $r = Invoke-Setup $Setup (@('/S', "/dir=$xi") + $hx)
    $lockedTree = Get-TreeHashes $xi
    $lock = [IO.File]::Open((Join-Path $xi 'conpty.dll'), 'Open', 'Read', 'None')
    try { $r2 = Invoke-Setup (Join-Path $xi 'uninstall.exe') @('/uninstall', '/S') } finally { $lock.Dispose() }
    Check 'locked file: uninstall fails (exit 1) naming the file, nothing removed, registry and manifest kept' {
        if ($r.Code -eq 0 -and $r2.Code -eq 1 -and $r2.Log -match 'NOT uninstalled' -and $r2.Log -match 'conpty\.dll' -and (Get-TreeHashes $xi) -eq $lockedTree -and (Test-Path -LiteralPath $xKey)) { 'exit 1' } else { throw "install $($r.Code), uninstall $($r2.Code): $($r2.Log)" }
    } | Out-Null
    $r = Invoke-Setup (Join-Path $xi 'uninstall.exe') @('/uninstall', '/S')
    Check 'locked file released: rerun completes (folder and registry entry gone)' {
        $gone = Wait-Until { -not (Test-Path -LiteralPath $xi) } 20
        if ($r.Code -eq 0 -and $gone -and -not (Test-Path -LiteralPath $xKey)) { 'ok' } else { throw "exit $($r.Code), folder gone $gone" }
    } | Out-Null

    # 7d. downgrade: allowed with /S, and logged
    $r0 = Invoke-Setup $setupB (@('/S', "/dir=$xi") + $hx)
    $r = Invoke-Setup $Setup (@('/S', "/dir=$xi") + $hx)
    Check 'silent downgrade 0.1.1-smoke -> setup version: proceeds (exit 0) and is logged' {
        $k = Get-ItemProperty -LiteralPath $xKey
        if ($r0.Code -eq 0 -and $r.Code -eq 0 -and $r.Log -match 'downgrade' -and $k.DisplayVersion -eq $version) { "DisplayVersion $($k.DisplayVersion)" } else { throw "exit $($r0.Code)/$($r.Code), version $($k.DisplayVersion): $($r.Log)" }
    } | Out-Null
    $null = Invoke-Setup (Join-Path $xi 'uninstall.exe') @('/uninstall', '/S')
    Wait-Until { -not (Test-Path -LiteralPath $xi) } 20 | Out-Null

    # 7e. the interactive paths, with /uitest (dialogs replaced by pauses): install, then uninstall. The cleanup
    #     helper must not run while the "uninstalled" dialog is still up.
    $r = Invoke-Setup $Setup (@("/dir=$xi", '/uitest=100') + $hx)
    Check 'interactive install (dialogs replaced by pauses): exit 0, question logged, installed, no app started' {
        if ($r.Code -eq 0 -and $r.Log -match '\[ui\] Install NekoTerm' -and (Test-Path -LiteralPath $xKey) -and @(Get-Procs $xi).Count -eq 0) { 'ok' } else { throw "exit $($r.Code): $($r.Log)" }
    } | Out-Null
    $r = Invoke-Setup (Join-Path $xi 'uninstall.exe') @('/uninstall', '/uitest=3000')
    Check 'interactive uninstall with a 3 s dialog: exit 0, whole folder (incl. uninstall.exe) gone, no temp copy left' {
        $gone = Wait-Until { -not (Test-Path -LiteralPath $xi) } 25
        $tmpLeft = @(Get-ChildItem ([IO.Path]::GetTempPath()) -Filter 'NekoTerm-Uninstall-*.exe' -ErrorAction SilentlyContinue)
        if ($r.Code -eq 0 -and $r.Log -match '\[ui\] NekoTerm was uninstalled' -and $gone -and -not (Test-Path -LiteralPath $xKey) -and $tmpLeft.Count -eq 0) { 'ok' } else { throw "exit $($r.Code), gone $gone, temp left $($tmpLeft.Count): $($r.Log)" }
    } | Out-Null} catch {
    $setupError = $_
    Write-Host "SETUP ERROR: $_" -ForegroundColor Red
} finally {
    foreach ($p in $procs) { try { if (-not $p.HasExited) { $p.Kill($true) } } catch { } }
    foreach ($d in $inst, $purgeInst) { if ($d -and (Test-Path -LiteralPath $d)) { Stop-Procs $d } }
    # remove what this script created, even after a failure
    $regCleanup = @($regPath, $xKey)
    $xl = Join-Path $work 'extra\inst\licenses'
    if (Test-Path -LiteralPath $xl) { cmd /c rmdir "$xl" 2>$null | Out-Null }
    foreach ($k in $regCleanup) { if (Test-Path -LiteralPath $k) { Remove-Item -LiteralPath $k -Recurse -Force -ErrorAction SilentlyContinue } }
    foreach ($l in $lnk, $deskLnk) { if ($l -and (Test-Path -LiteralPath $l)) { Remove-Item -LiteralPath $l -Force -ErrorAction SilentlyContinue } }
    if (-not $KeepWork) { Start-Sleep -Milliseconds 500; Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue }
}

Check 'real HKCU entry, Start menu shortcut and install folder are as before the test' { (Get-RealState) -eq $realBefore } | Out-Null
$failed = @($checks | Where-Object { -not $_.passed })
$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$summary = [ordered]@{ setup = $Setup; real_registry_used = $useReal; passed = ($failed.Count -eq 0 -and -not $setupError); checks = $checks; setup_error = $(if ($setupError) { "$setupError" } else { $null }) }
$summary | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath (Join-Path $ResultsDir "setup-smoke-$stamp.json") -Encoding utf8
Write-Host ("`n{0} checks, {1} failed{2}" -f $checks.Count, $failed.Count, $(if ($setupError) { ', setup error' } else { '' }))
if ($setupError) { exit 2 }
exit $(if ($failed.Count) { 1 } else { 0 })
