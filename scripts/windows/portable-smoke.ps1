<#
.SYNOPSIS
  Smoke test for the single-file portable NekoTerm exe (NekoTerm-portable-<version>-<arch>.exe).

.DESCRIPTION
  The portable exe is the normal release exe shipped alone; it keeps its data in the standard per-user
  folder (or NEKOTERM_DATA_DIR). This test uses a throwaway NEKOTERM_DATA_DIR.
  1. Copies the exe ALONE into a fresh temp folder (no conpty.dll, no OpenConsole.exe, nothing else).
  2. Launches it, waits for the window, records time to window and memory, and checks the ConPTY
     fallback: no conpty.dll loaded, and the console host child is the built-in conhost.exe, not
     OpenConsole.exe.
  3. Closes it with WM_CLOSE (killed after a timeout). The throwaway profile has confirm_on_close off,
     because with it on (the default) a live shell makes the close ask "Quit NekoTerm?" and the process
     stays; separate runs with the setting on check that an idle shell closes without asking and that
     WM_CLOSE leaves the process running for 2 s while the shell runs a program.
  4. Checks that the throwaway data folder was written (nekoterm.db), that nothing appeared next to
     the exe, and that nothing was added, changed or removed under %LOCALAPPDATA%\NekoTerm and
     %APPDATA%\NekoTerm (listing compared before and after; nothing that existed is touched).
  5. Deletes the exe and the data folder and checks nothing is left.
  6. Read-only exe location: copies the exe into a second folder, puts a deny-write entry for the
     current user on that folder (set and removed by this script, no admin needed), launches it and
     checks that it still runs and creates nothing there.

  The app opens a real window on the desktop for a few seconds; no keyboard or mouse input is sent and
  no screenshot is taken. Every process the script starts is killed in a finally block. The window
  and close helpers repeat the ones in smoke.ps1, which cannot be dot-sourced (it runs on load).

  Exit code: 0 all checks passed, 1 a check failed, 2 setup problem.

.EXAMPLE
  pwsh -File scripts\windows\portable-smoke.ps1 -Exe dist\NekoTerm-portable-0.1.0-arm64.exe
#>
#requires -Version 7
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Exe,
    [string]$ScratchDir = (Join-Path ([IO.Path]::GetTempPath()) ('nekoterm-portable-smoke-' + [guid]::NewGuid().ToString('N').Substring(0, 8))),
    [string]$ResultsFile = ''
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 3

if (-not (Test-Path -LiteralPath $Exe)) { Write-Error "exe not found: $Exe"; exit 2 }
$Exe = (Resolve-Path -LiteralPath $Exe).Path
$ScratchDir = [IO.Path]::GetFullPath($ScratchDir)

Add-Type -TypeDefinition @'
using System;
using System.Text;
using System.Runtime.InteropServices;
public static class PsWin {
    delegate bool EnumProc(IntPtr h, IntPtr l);
    [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc p, IntPtr l);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll")] static extern bool GetWindowRect(IntPtr h, out RECT r);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowTextW(IntPtr h, StringBuilder s, int n);
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint msg, IntPtr w, IntPtr l);
    [StructLayout(LayoutKind.Sequential)] struct RECT { public int L, T, R, B; }
    public static IntPtr FindMain(uint pid) {
        IntPtr found = IntPtr.Zero;
        EnumWindows((h, l) => {
            uint p; GetWindowThreadProcessId(h, out p);
            if (p == pid && IsWindowVisible(h)) {
                RECT r; GetWindowRect(h, out r);
                if (r.R - r.L >= 200 && r.B - r.T >= 150) { found = h; return false; }
            }
            return true;
        }, IntPtr.Zero);
        return found;
    }
    public static string Title(IntPtr h) { var sb = new StringBuilder(256); GetWindowTextW(h, sb, 256); return sb.ToString(); }
}
'@
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class PsSql {
    [DllImport("winsqlite3.dll", CallingConvention = CallingConvention.Cdecl)] static extern int sqlite3_open(byte[] f, out IntPtr db);
    [DllImport("winsqlite3.dll", CallingConvention = CallingConvention.Cdecl)] static extern int sqlite3_busy_timeout(IntPtr db, int ms);
    [DllImport("winsqlite3.dll", CallingConvention = CallingConvention.Cdecl)] static extern int sqlite3_exec(IntPtr db, byte[] sql, IntPtr cb, IntPtr a, out IntPtr err);
    [DllImport("winsqlite3.dll", CallingConvention = CallingConvention.Cdecl)] static extern int sqlite3_close(IntPtr db);
    static byte[] Z(string s) { var b = System.Text.Encoding.UTF8.GetBytes(s); var r = new byte[b.Length + 1]; Array.Copy(b, r, b.Length); return r; }
    // Returns the sqlite result code (0 = ok).
    public static int Exec(string file, string sql) {
        IntPtr db; int rc = sqlite3_open(Z(file), out db); if (rc != 0) return rc;
        sqlite3_busy_timeout(db, 5000); IntPtr e; rc = sqlite3_exec(db, Z(sql), IntPtr.Zero, IntPtr.Zero, out e); sqlite3_close(db); return rc;
    }
}
'@

$WM_CLOSE = 0x0010
$failures = New-Object System.Collections.Generic.List[string]
$report = [ordered]@{}
$script:Started = New-Object System.Collections.Generic.List[Diagnostics.Process]
function Check([string]$name, [bool]$ok, [string]$detail = '') {
    if ($ok) { Write-Host "  ok   $name $detail" } else { Write-Host "  FAIL $name $detail" -ForegroundColor Red; $failures.Add("$name $detail") }
}

# The listing of a profile folder: relative path, length, last write time. Absent folder: empty list.
function Get-Listing([string]$Root) {
    if (-not (Test-Path -LiteralPath $Root)) { return @() }
    @(Get-ChildItem -LiteralPath $Root -Recurse -Force -ErrorAction SilentlyContinue |
        ForEach-Object { '{0}|{1}|{2}' -f $_.FullName.Substring($Root.Length), $(if ($_.PSIsContainer) { 'dir' } else { $_.Length }), $_.LastWriteTimeUtc.Ticks } | Sort-Object)
}
$Profiles = @(
    (Join-Path $env:LOCALAPPDATA 'NekoTerm'), (Join-Path $env:APPDATA 'NekoTerm'),
    (Join-Path $env:LOCALAPPDATA 'nekoterm'), (Join-Path $env:APPDATA 'nekoterm')
) | Select-Object -Unique
function Get-ProfileState { $h = @{}; foreach ($p in $Profiles) { $h[$p] = [bool](Test-Path -LiteralPath $p); $h["$p#list"] = (Get-Listing $p) -join "`n" }; $h }
function Compare-ProfileState($before, $after) {
    $d = @(); foreach ($k in $before.Keys) { if ($before[$k] -ne $after[$k]) { $d += $k } }; ,$d
}

function Start-Portable([string]$Path, [string]$DataDir) {
    $psi = [Diagnostics.ProcessStartInfo]::new($Path)
    $psi.UseShellExecute = $false
    $psi.RedirectStandardError = $true
    $psi.CreateNoWindow = $true
    $psi.WorkingDirectory = [IO.Path]::GetTempPath()
    $psi.Environment['NEKOTERM_DATA_DIR'] = $DataDir   # throwaway profile; the real one must stay untouched
    foreach ($k in @('NEKOTERM_KNOWN_HOSTS')) { [void]$psi.Environment.Remove($k) }
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $p = [Diagnostics.Process]::Start($psi)
    $script:Started.Add($p)
    @{ Proc = $p; Watch = $sw; Err = $p.StandardError.ReadToEndAsync() }
}
function Wait-Window($run, [int]$TimeoutMs = 20000) {
    while ($run.Watch.ElapsedMilliseconds -lt $TimeoutMs) {
        if ($run.Proc.HasExited) { return $null }
        $h = [PsWin]::FindMain([uint32]$run.Proc.Id)
        if ($h -ne [IntPtr]::Zero) { return @{ Hwnd = $h; Ms = $run.Watch.Elapsed.TotalMilliseconds } }
        Start-Sleep -Milliseconds 5
    }
    $null
}
function Stop-Portable($run, $hwnd, [int]$GraceMs = 6000) {
    $p = $run.Proc
    if ($p.HasExited) { return 'closed' }
    if ($hwnd -and $hwnd -ne [IntPtr]::Zero) { [void][PsWin]::PostMessage($hwnd, $WM_CLOSE, [IntPtr]::Zero, [IntPtr]::Zero) }
    if ($p.WaitForExit($GraceMs)) { return 'closed' }
    try { $p.Kill($true) } catch {}
    $p.WaitForExit(3000) | Out-Null
    'killed'
}
# Direct children of a process (name, pid).
function Get-Children([int]$ProcId) {
    @(Get-CimInstance Win32_Process -Filter "ParentProcessId=$ProcId" | ForEach-Object { [pscustomobject]@{ Name = $_.Name; Id = $_.ProcessId } })
}
# Closing the window asks "Quit NekoTerm?" while a session is live and confirm_on_close is on (the default), and
# the process stays until someone answers. Most runs here test the close itself, so their throwaway profile gets
# confirm_on_close=false (as smoke.ps1 does): start once so the app creates the schema, stop it, write the setting.
# -Settings: other settings to write instead (key -> JSON text); confirm_on_close is then left at its default.
function Initialize-Profile([string]$Path, [string]$DataDir, [hashtable]$Settings = @{ confirm_on_close = 'false' }) {
    $r = Start-Portable $Path $DataDir
    $w = Wait-Window $r
    if (-not $w) { throw 'profile setup: the window did not appear' }
    Start-Sleep -Milliseconds 1500
    try { $r.Proc.Kill($true) } catch {}
    $r.Proc.WaitForExit(3000) | Out-Null
    $db = Join-Path $DataDir 'nekoterm.db'
    $sql = ($Settings.Keys | ForEach-Object { "INSERT OR REPLACE INTO settings(key,value,updated_at) VALUES('$_','$($Settings[$_].Replace("'", "''"))',0);" }) -join ' '
    $sw = [Diagnostics.Stopwatch]::StartNew(); $rc = 1
    while ($rc -ne 0 -and $sw.ElapsedMilliseconds -lt 10000) { $rc = [PsSql]::Exec($db, $sql); if ($rc -ne 0) { Start-Sleep -Milliseconds 100 } }
    if ($rc -ne 0) { throw "profile setup: could not write $($Settings.Keys -join ', ') (sqlite rc $rc)" }
}
function Remove-Tree([string]$Path) {
    for ($i = 0; $i -lt 10 -and (Test-Path -LiteralPath $Path); $i++) {
        try { Remove-Item -LiteralPath $Path -Recurse -Force -ErrorAction Stop } catch { Start-Sleep -Milliseconds 300 }
    }
}

try {
    New-Item -ItemType Directory -Force $ScratchDir | Out-Null
    $before = Get-ProfileState

    # ---------------------------------------------------------------- 1. normal portable run
    Write-Host "`n== Portable run (exe alone in a temp folder) =="
    $dir1 = Join-Path $ScratchDir 'run1'
    New-Item -ItemType Directory -Force $dir1 | Out-Null
    $exe1 = Join-Path $dir1 'NekoTerm-portable.exe'
    Copy-Item -LiteralPath $Exe -Destination $exe1
    $report.exe_mb = [math]::Round((Get-Item -LiteralPath $exe1).Length / 1MB, 2)
    $files = @(Get-ChildItem -LiteralPath $dir1 -Force)
    Check 'exe is the only file' ($files.Count -eq 1) "($($files.Count) file(s))"
    Check 'no conpty.dll / OpenConsole.exe beside it' (-not (Test-Path (Join-Path $dir1 'conpty.dll')) -and -not (Test-Path (Join-Path $dir1 'OpenConsole.exe')))

    $data1 = Join-Path $ScratchDir 'data1'
    Initialize-Profile $exe1 $data1
    $run = Start-Portable $exe1 $data1
    $hwnd = $null
    try {
        $w = Wait-Window $run
        Check 'window appeared' ($null -ne $w)
        if ($w) {
            $hwnd = $w.Hwnd
            $report.window_ms = [math]::Round($w.Ms)
            Write-Host "       time to window: $($report.window_ms) ms"
            Start-Sleep -Milliseconds 1500
            $run.Proc.Refresh()
            if (-not $run.Proc.HasExited) {
                $report.ws_mib = [math]::Round($run.Proc.WorkingSet64 / 1MB, 1)
                $report.private_mib = [math]::Round($run.Proc.PrivateMemorySize64 / 1MB, 1)
                Write-Host "       working set $($report.ws_mib) MiB, private $($report.private_mib) MiB (1.5 s after the window)"
                $mods = @($run.Proc.Modules | ForEach-Object { $_.ModuleName.ToLowerInvariant() })
                Check 'conpty.dll is not loaded' (-not ($mods -contains 'conpty.dll'))
                $kids = Get-Children $run.Proc.Id
                $report.children = ($kids | ForEach-Object { $_.Name }) -join ','
                Write-Host "       child processes: $($report.children)"
                Check 'console host is the built-in conhost.exe, not OpenConsole.exe' ((@($kids | Where-Object Name -eq 'conhost.exe').Count -ge 1) -and (@($kids | Where-Object Name -eq 'OpenConsole.exe').Count -eq 0))
            } else { Check 'process still running after 1.5 s' $false }
            $dataDir = $data1
            $sw = [Diagnostics.Stopwatch]::StartNew()
            while ($sw.ElapsedMilliseconds -lt 10000 -and -not (Test-Path (Join-Path $dataDir 'nekoterm.db'))) { Start-Sleep -Milliseconds 100 }
            Check 'throwaway data folder got nekoterm.db' (Test-Path (Join-Path $dataDir 'nekoterm.db'))
        }
    } finally {
        $report.close = Stop-Portable $run $hwnd
    }
    Check 'closed by WM_CLOSE' ($report.close -eq 'closed') "($($report.close))"

    $dataDir = $data1
    if (Test-Path -LiteralPath $dataDir) {
        $report.data_files = @(Get-ChildItem -LiteralPath $dataDir -Recurse -Force | ForEach-Object { $_.FullName.Substring($dataDir.Length + 1) })
        Write-Host "       data folder holds: $($report.data_files -join ', ')"
        $acl = Get-Acl -LiteralPath $dataDir
        $ids = @($acl.Access | ForEach-Object { $_.IdentityReference.Value })
        $report.acl = "$($acl.AreAccessRulesProtected) / $($ids -join '; ')"
        Check 'data folder DACL is protected (no inherited entries)' $acl.AreAccessRulesProtected
        Check 'data folder DACL names only the user, SYSTEM and Administrators' ($ids.Count -le 3 -and @($ids | Where-Object { $_ -match 'Everyone|Users$|Authenticated' }).Count -eq 0) "($($ids -join '; '))"
    }
    $after = Get-ProfileState
    $changed = Compare-ProfileState $before $after
    Check 'nothing added or changed under %LOCALAPPDATA%\NekoTerm or %APPDATA%\NekoTerm' ($changed.Count -eq 0) "($($changed -join ', '))"

    $beside = @(Get-ChildItem -LiteralPath $dir1 -Force)
    Check 'nothing was created next to the exe (no data folder, lock or logs)' ($beside.Count -eq 1) "($(($beside | ForEach-Object Name) -join ', '))"
    Remove-Tree $exe1   # retried: the loader or a scanner can hold a just-exited exe for a moment
    Remove-Tree $dataDir
    $left = @(Get-ChildItem -LiteralPath $dir1 -Force -ErrorAction SilentlyContinue)
    Check 'deleting the exe and the data folder leaves nothing' ($left.Count -eq 0) "($($left.Count) left)"
    Remove-Tree $dir1

    # ---------------------------------------------------------------- 1b. confirm_on_close left on
    Write-Host "`n== Close with the quit question on (default profile) =="
    $dir3 = Join-Path $ScratchDir 'confirm'
    New-Item -ItemType Directory -Force $dir3 | Out-Null
    $exe3 = Join-Path $dir3 'NekoTerm-portable.exe'
    Copy-Item -LiteralPath $Exe -Destination $exe3
    # An idle shell at its prompt closes without the question (the close question asks only on evidence of
    # work); a shell running a program asks. The busy run's shell is cmd.exe running ping.exe as its child.
    $run = Start-Portable $exe3 (Join-Path $ScratchDir 'data3')
    try {
        $w = Wait-Window $run
        Check 'window appeared (confirm_on_close on, idle shell)' ($null -ne $w)
        if ($w) {
            Start-Sleep -Milliseconds 1500
            [void][PsWin]::PostMessage($w.Hwnd, $WM_CLOSE, [IntPtr]::Zero, [IntPtr]::Zero)
            $exited = $run.Proc.WaitForExit(5000)
            Check 'WM_CLOSE with only an idle shell and confirm_on_close on closes without asking' $exited "(exited=$exited)"
        }
    } finally { try { $run.Proc.Kill($true) } catch {}; $run.Proc.WaitForExit(3000) | Out-Null }
    $data4 = Join-Path $ScratchDir 'data4'
    $cmd = Join-Path $env:SystemRoot 'System32\cmd.exe'
    Initialize-Profile $exe3 $data4 @{
        default_shell      = (ConvertTo-Json -InputObject $cmd -Compress)
        default_shell_args = (ConvertTo-Json -InputObject @('/d', '/k', 'ping -n 600 127.0.0.1 >nul') -Compress)
    }
    $run = Start-Portable $exe3 $data4
    try {
        $w = Wait-Window $run
        Check 'window appeared (confirm_on_close on, shell running ping)' ($null -ne $w)
        if ($w) {
            $sw = [Diagnostics.Stopwatch]::StartNew(); $ping = $null
            while (-not $ping -and $sw.ElapsedMilliseconds -lt 10000) {
                $ping = Get-CimInstance Win32_Process -Filter "Name='PING.EXE'" | Where-Object {
                    (Get-CimInstance Win32_Process -Filter "ProcessId=$($_.ParentProcessId)").ExecutablePath -eq $cmd -and
                    (Get-CimInstance Win32_Process -Filter "ProcessId=$($_.ParentProcessId)").CommandLine -match 'ping -n 600'
                }
                if (-not $ping) { Start-Sleep -Milliseconds 200 }
            }
            Check 'the shell started ping.exe' ($null -ne $ping)
            Start-Sleep -Milliseconds 1000
            [void][PsWin]::PostMessage($w.Hwnd, $WM_CLOSE, [IntPtr]::Zero, [IntPtr]::Zero)
            $exited = $run.Proc.WaitForExit(2000)
            Check 'WM_CLOSE with a program running and confirm_on_close on asks first (the process stays)' (-not $exited) "(exited=$exited)"
        }
    } finally { try { $run.Proc.Kill($true) } catch {}; $run.Proc.WaitForExit(3000) | Out-Null }
    Remove-Tree $dir3

    # ---------------------------------------------------------------- 2. read-only location
    Write-Host "`n== Read-only location (deny-write entry set by this script) =="
    $dir2 = Join-Path $ScratchDir 'readonly'
    New-Item -ItemType Directory -Force $dir2 | Out-Null
    $exe2 = Join-Path $dir2 'NekoTerm-portable.exe'
    Copy-Item -LiteralPath $Exe -Destination $exe2
    $me = [Security.Principal.WindowsIdentity]::GetCurrent().User
    $rights = [Security.AccessControl.FileSystemRights]'CreateFiles,CreateDirectories'
    $deny = [Security.AccessControl.FileSystemAccessRule]::new($me, $rights, 'None', 'None', 'Deny')
    $acl = Get-Acl -LiteralPath $dir2
    $acl.AddAccessRule($deny)
    Set-Acl -LiteralPath $dir2 -AclObject $acl
    $before2 = Get-ProfileState
    try {
        $probe = Join-Path $dir2 'probe.tmp'
        $blocked = $false
        try { [IO.File]::WriteAllText($probe, 'x') } catch { $blocked = $true }
        Check 'the folder really refuses new files for this user' $blocked
        $data2 = Join-Path $ScratchDir 'data2'
        # The folder refuses new files, so the profile is made with the exe from a writable copy.
        $setup2 = Join-Path $ScratchDir 'setup2.exe'
        Copy-Item -LiteralPath $Exe -Destination $setup2
        Initialize-Profile $setup2 $data2
        Remove-Tree $setup2
        $run = Start-Portable $exe2 $data2
        $hwnd = $null
        try {
            $w = Wait-Window $run
            Check 'process runs from the read-only folder (window appears)' ($null -ne $w)
            if ($w) { $hwnd = $w.Hwnd; Start-Sleep -Milliseconds 1500 }
            Check 'nothing created in the read-only folder' (@(Get-ChildItem -LiteralPath $dir2 -Force).Count -eq 1)
        } finally { $report.close_ro = Stop-Portable $run $hwnd }
        $changed = Compare-ProfileState $before2 (Get-ProfileState)
        Check 'no fallback: nothing added or changed under %LOCALAPPDATA%\NekoTerm or %APPDATA%\NekoTerm' ($changed.Count -eq 0) "($($changed -join ', '))"
    } finally {
        $acl = Get-Acl -LiteralPath $dir2
        [void]$acl.RemoveAccessRule($deny)
        Set-Acl -LiteralPath $dir2 -AclObject $acl
    }
    Remove-Tree $dir2
    Check 'read-only test folder removed' (-not (Test-Path -LiteralPath $dir2))
} finally {
    foreach ($p in $script:Started) { try { if (-not $p.HasExited) { $p.Kill($true) } } catch {} }
    Remove-Tree $ScratchDir
    $left = @(Get-Process -Name 'NekoTerm-portable', 'nekoterm' -ErrorAction SilentlyContinue | Where-Object { $_.Path -and $_.Path.StartsWith($ScratchDir) })
    $report.leftover_processes = $left.Count
    $report.failures = @($failures)
    if ($ResultsFile) { $report | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath $ResultsFile }
}

Write-Host ''
if ($failures.Count -gt 0) { Write-Host "$($failures.Count) check(s) failed." -ForegroundColor Red; exit 1 }
Write-Host 'portable smoke passed.' -ForegroundColor Green
exit 0
