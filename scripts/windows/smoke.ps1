<#
.SYNOPSIS
  Smoke test for the NekoTerm RELEASE build on Windows (written for Windows 11 ARM64).

.DESCRIPTION
  1. Startup: launches the exe N times (throwaway data dir), measures time from process
     creation to a visible top-level window, working set / private bytes (MiB) at 1 s and 5 s,
     and the peak working set; closes each run with WM_CLOSE (kills after a timeout).
  2. Selftest (opt-in with -RunSelftest): `nekoterm --selftest <dir>` with Git Bash seeded as the
     default shell in the throwaway profile; collects result.json.
  3. SSH: `nekoterm ssh -i <key> user@host` against a private known_hosts; passes when the
     process holds an ESTABLISHED TCP connection to host:22 and the server lists a new login
     from this machine's source address (polled for up to 10 s).

  Everything runs against a scratch profile (NEKOTERM_DATA_DIR) that is deleted per run, with
  private known_hosts / ssh_config, so the real profile and ~/.ssh/known_hosts are never touched.
  The app opens real windows on the desktop; each launch is short and closes itself. Every
  process the script starts is killed in a finally block, and the JSON is always written.

  Exit code: 0 all requested stages passed, 1 a stage failed, 2 setup problem.

.EXAMPLE
  pwsh -File scripts\windows\smoke.ps1 -Exe <cargo target dir>\release\nekoterm.exe -SshTarget user@test-host

  The SSH stage needs a test server: -SshTarget user@host (or the NEKOTERM_SMOKE_SSH_TARGET
  environment variable) and a key that logs in without a prompt (-SshKey). Without a target the
  stage is skipped with a note.
#>
#requires -Version 7
[CmdletBinding()]
param(
    [string]$Exe = (Join-Path $env:USERPROFILE '.nekoterm-target\release\nekoterm.exe'),
    [string]$ScratchDir = (Join-Path ([IO.Path]::GetTempPath()) 'nekoterm-smoke'),
    [string]$ResultsDir = '',
    [string]$DataDir = '',
    [int]$Runs = 3,
    [string]$Bash = 'C:\Program Files\Git\bin\bash.exe',
    [string]$SshTarget = $env:NEKOTERM_SMOKE_SSH_TARGET,
    [string]$SshKey = (Join-Path $env:USERPROFILE '.ssh\nekoterm_test'),
    [switch]$SkipStartup,
    [switch]$RunSelftest,
    [switch]$SkipSsh
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 3

if (-not $ResultsDir) { $ResultsDir = Join-Path $ScratchDir 'results' }
if (-not (Test-Path $Exe)) { Write-Error "exe not found: $Exe"; exit 2 }
$Exe = (Resolve-Path $Exe).Path
New-Item -ItemType Directory -Force $ResultsDir | Out-Null

Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
public static class NtWin {
    delegate bool EnumProc(IntPtr h, IntPtr l);
    [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc p, IntPtr l);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll")] static extern bool GetWindowRect(IntPtr h, out RECT r);
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint msg, IntPtr w, IntPtr l);
    [StructLayout(LayoutKind.Sequential)] struct RECT { public int L, T, R, B; }
    // A visible top-level window of the process that is at least 200x150.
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
}
public static class NtSqlite {
    [DllImport("winsqlite3.dll", CallingConvention = CallingConvention.Cdecl)] static extern int sqlite3_open(byte[] file, out IntPtr db);
    [DllImport("winsqlite3.dll", CallingConvention = CallingConvention.Cdecl)] static extern int sqlite3_busy_timeout(IntPtr db, int ms);
    [DllImport("winsqlite3.dll", CallingConvention = CallingConvention.Cdecl)] static extern int sqlite3_exec(IntPtr db, byte[] sql, IntPtr cb, IntPtr arg, out IntPtr err);
    [DllImport("winsqlite3.dll", CallingConvention = CallingConvention.Cdecl)] static extern int sqlite3_prepare_v2(IntPtr db, byte[] sql, int n, out IntPtr st, IntPtr tail);
    [DllImport("winsqlite3.dll", CallingConvention = CallingConvention.Cdecl)] static extern int sqlite3_step(IntPtr st);
    [DllImport("winsqlite3.dll", CallingConvention = CallingConvention.Cdecl)] static extern IntPtr sqlite3_column_text(IntPtr st, int col);
    [DllImport("winsqlite3.dll", CallingConvention = CallingConvention.Cdecl)] static extern int sqlite3_finalize(IntPtr st);
    [DllImport("winsqlite3.dll", CallingConvention = CallingConvention.Cdecl)] static extern int sqlite3_close(IntPtr db);
    static byte[] Z(string s) { var b = System.Text.Encoding.UTF8.GetBytes(s); var r = new byte[b.Length + 1]; Array.Copy(b, r, b.Length); return r; }
    static IntPtr Open(string file) {
        IntPtr db; int rc = sqlite3_open(Z(file), out db);
        if (rc != 0) { if (db != IntPtr.Zero) sqlite3_close(db); throw new Exception("sqlite3_open rc=" + rc); }
        sqlite3_busy_timeout(db, 5000);
        return db;
    }
    public static void Exec(string file, string sql) {
        IntPtr db = Open(file);
        try { IntPtr err; int rc = sqlite3_exec(db, Z(sql), IntPtr.Zero, IntPtr.Zero, out err); if (rc != 0) throw new Exception("sqlite3_exec rc=" + rc); }
        finally { sqlite3_close(db); }
    }
    // First column of the first row as text, or null when there is no row. Throws on error (e.g. no such table).
    public static string Scalar(string file, string sql) {
        IntPtr db = Open(file);
        try {
            IntPtr st; int rc = sqlite3_prepare_v2(db, Z(sql), -1, out st, IntPtr.Zero);
            if (rc != 0) throw new Exception("sqlite3_prepare rc=" + rc);
            try {
                rc = sqlite3_step(st);
                if (rc == 100) { IntPtr t = sqlite3_column_text(st, 0); return t == IntPtr.Zero ? null : Marshal.PtrToStringAnsi(t); }
                if (rc == 101) return null;
                throw new Exception("sqlite3_step rc=" + rc);
            } finally { sqlite3_finalize(st); }
        } finally { sqlite3_close(db); }
    }
}
'@

$WM_CLOSE = 0x0010
$summary = [ordered]@{}
$failures = New-Object System.Collections.Generic.List[string]
$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'

function Reset-Dir([string]$p) {
    if (Test-Path $p) { Remove-Item -Recurse -Force $p }
    New-Item -ItemType Directory -Force $p | Out-Null
}

# Every process this script starts, so the finally block can kill leftovers.
$script:Started = New-Object System.Collections.Generic.List[Diagnostics.Process]

# Start the exe with an extra environment; returns a hashtable with the Process and the stderr task.
function Start-Nekoterm([string[]]$ArgList, [hashtable]$Env) {
    $psi = [Diagnostics.ProcessStartInfo]::new($Exe)
    foreach ($a in $ArgList) { $psi.ArgumentList.Add($a) }
    $psi.UseShellExecute = $false
    $psi.RedirectStandardError = $true
    $psi.CreateNoWindow = $true
    foreach ($k in $Env.Keys) { $psi.Environment[$k] = [string]$Env[$k] }
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $p = [Diagnostics.Process]::Start($psi)
    $script:Started.Add($p)
    @{ Proc = $p; Watch = $sw; Err = $p.StandardError.ReadToEndAsync() }
}

function Wait-Window($run, [int]$TimeoutMs = 20000) {
    while ($run.Watch.ElapsedMilliseconds -lt $TimeoutMs) {
        if ($run.Proc.HasExited) { return $null }
        $h = [NtWin]::FindMain([uint32]$run.Proc.Id)
        if ($h -ne [IntPtr]::Zero) { return @{ Hwnd = $h; Ms = $run.Watch.Elapsed.TotalMilliseconds } }
        Start-Sleep -Milliseconds 5
    }
    $null
}

# Memory in MiB; $null when the process has exited (or cannot be read) instead of throwing.
function Get-Mem($proc) {
    try {
        $proc.Refresh()
        if ($proc.HasExited) { return $null }
        [pscustomobject]@{
            ws_mib      = [math]::Round($proc.WorkingSet64 / 1MB, 1)
            private_mib = [math]::Round($proc.PrivateMemorySize64 / 1MB, 1)
            peak_ws_mib = [math]::Round($proc.PeakWorkingSet64 / 1MB, 1)
        }
    } catch { $null }
}

# WM_CLOSE, then kill after the timeout. Returns how it ended.
function Stop-Nekoterm($run, $hwnd, [int]$GraceMs = 6000) {
    $p = $run.Proc
    if ($p.HasExited) { return [pscustomobject]@{ how = 'closed'; ms = 0; exit = $p.ExitCode } }
    if ($hwnd -and $hwnd -ne [IntPtr]::Zero) { [void][NtWin]::PostMessage($hwnd, $WM_CLOSE, [IntPtr]::Zero, [IntPtr]::Zero) }
    $t = [Diagnostics.Stopwatch]::StartNew()
    if ($p.WaitForExit($GraceMs)) {
        return [pscustomobject]@{ how = 'closed'; ms = [math]::Round($t.Elapsed.TotalMilliseconds); exit = $p.ExitCode }
    }
    try { $p.Kill($true) } catch {}
    $p.WaitForExit(3000) | Out-Null
    [pscustomobject]@{ how = 'killed'; ms = [math]::Round($t.Elapsed.TotalMilliseconds); exit = $null }
}

function Get-Stats([double[]]$v) {
    if ($null -eq $v -or @($v).Count -eq 0) { return $null }
    $s = @($v | Sort-Object)
    $mid = [math]::Floor($s.Count / 2)
    $med = if ($s.Count % 2) { $s[$mid] } else { ($s[$mid - 1] + $s[$mid]) / 2 }
    [pscustomobject]@{ n = $s.Count; min = $s[0]; median = [math]::Round($med, 1); max = $s[-1] }
}

# The app creates nekoterm.db and its schema on first start; wait (bounded) until the settings table exists.
function Wait-ProfileDb([string]$DataDir, [int]$TimeoutMs = 10000) {
    $db = Join-Path $DataDir 'nekoterm.db'
    $sw = [Diagnostics.Stopwatch]::StartNew()
    while ($sw.ElapsedMilliseconds -lt $TimeoutMs) {
        if (Test-Path $db) {
            try { if ([NtSqlite]::Scalar($db, "SELECT name FROM sqlite_master WHERE type='table' AND name='settings'")) { return $db } } catch {}
        }
        Start-Sleep -Milliseconds 100
    }
    throw "settings table not present in $db after $($TimeoutMs / 1000) s"
}

# Settings live in nekoterm.db as JSON values. Writes them, then reads each back; throws if one did not take.
function Set-Settings([string]$DataDir, [hashtable]$Map) {
    $db = Wait-ProfileDb $DataDir
    $now = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
    $want = @{}
    $sql = foreach ($k in $Map.Keys) {
        $json = ConvertTo-Json -InputObject $Map[$k] -Compress
        $want[$k] = $json
        "INSERT OR REPLACE INTO settings(key,value,updated_at) VALUES('$($k.Replace("'","''"))','$($json.Replace("'","''"))',$now);"
    }
    [NtSqlite]::Exec($db, ($sql -join "`n"))
    foreach ($k in $Map.Keys) {
        $got = [NtSqlite]::Scalar($db, "SELECT value FROM settings WHERE key='$($k.Replace("'","''"))'")
        if ($got -ne $want[$k]) { throw "setting $k did not take (wanted $($want[$k]), read '$got')" }
    }
}

# Number of logins on the server that come from $Ip (Debian's `who` prints the source in parentheses).
function Get-LoginCount([string]$Target, [string]$Ip) {
    (& $script:SshExe @script:SshOpts $Target "who | grep -cF '($Ip)'; true" 2>$null | Out-String).Trim()
}

$baseEnv = @{ NEKOTERM_PERF = '1' }

try {
# ------------------------------------------------------------------ 1. startup
if (-not $SkipStartup) {
    Write-Host "== startup ($Runs runs) =="
    if ($Runs -lt 1) { $failures.Add("startup: -Runs must be at least 1 (got $Runs)") }
    else {
        $data = if ($DataDir) { $DataDir } else { Join-Path $ScratchDir 'data-startup' }
        Reset-Dir $data
        $env1 = $baseEnv + @{ NEKOTERM_DATA_DIR = $data }
        $profileOk = $false
        $firstRunMs = $null
        try {
            # Run 0 creates the profile (schema) so confirm_on_close can be switched off; reported as first-run.
            $r0 = Start-Nekoterm @() $env1
            $w0 = Wait-Window $r0
            $firstRunMs = if ($w0) { [math]::Round($w0.Ms) } else { $null }
            Start-Sleep -Milliseconds 1500
            [void](Stop-Nekoterm $r0 $(if ($w0) { $w0.Hwnd } else { $null }))
            Set-Settings $data @{ confirm_on_close = $false }
            $profileOk = $true
        } catch { $failures.Add("startup: profile setup failed: $_") }

        $rows = @()
        for ($i = 1; $profileOk -and $i -le $Runs; $i++) {
            $run = $null
            try {
                $run = Start-Nekoterm @() $env1
                $w = Wait-Window $run
                if (-not $w) {
                    $failures.Add("startup run ${i}: no visible window (exited=$($run.Proc.HasExited))")
                    [void](Stop-Nekoterm $run $null)
                    continue
                }
                # Memory at 1 s and 5 s after the window appeared (idle: nothing is typed).
                while ($run.Watch.Elapsed.TotalMilliseconds - $w.Ms -lt 1000) { Start-Sleep -Milliseconds 20 }
                $m1 = Get-Mem $run.Proc
                while ($run.Watch.Elapsed.TotalMilliseconds - $w.Ms -lt 5000 -and -not $run.Proc.HasExited) { Start-Sleep -Milliseconds 50 }
                $m5 = Get-Mem $run.Proc
                $stop = Stop-Nekoterm $run $w.Hwnd
                if (-not $m1 -or -not $m5) {
                    $failures.Add("startup run ${i}: process exited before the memory samples (exit=$($stop.exit))")
                    continue
                }
                $perf = ''
                if ($run.Err.Wait(2000)) { $perf = $run.Err.Result }
                $ff = [regex]::Match($perf, 'PERF first-terminal-frame ([0-9.]+)')
                if (-not $ff.Success) { $failures.Add("startup run ${i}: no 'PERF first-terminal-frame' line on stderr") }
                $rows += [pscustomobject]@{
                    run = $i; window_ms = [math]::Round($w.Ms); first_frame_ms = $(if ($ff.Success) { [double]$ff.Groups[1].Value } else { $null })
                    ws1_mib = $m1.ws_mib; priv1_mib = $m1.private_mib; ws5_mib = $m5.ws_mib; priv5_mib = $m5.private_mib
                    peak_ws_mib = $m5.peak_ws_mib; close = $stop.how; close_ms = $stop.ms; exit = $stop.exit
                }
                if ($stop.how -ne 'closed') { $failures.Add("startup run ${i}: WM_CLOSE did not end the app in time (killed)") }
                elseif ($stop.exit -ne 0) { $failures.Add("startup run ${i}: exit code $($stop.exit)") }
            } catch {
                $failures.Add("startup run ${i}: $_")
                if ($run) { try { $run.Proc.Kill($true) } catch {} }
            }
        }
        if ($rows.Count) { $rows | Format-Table -AutoSize | Out-String | Write-Host }
        $agg = [ordered]@{ first_run_window_ms = $firstRunMs }
        foreach ($c in 'window_ms', 'first_frame_ms', 'ws1_mib', 'priv1_mib', 'ws5_mib', 'priv5_mib', 'peak_ws_mib', 'close_ms') {
            $vals = @($rows | Where-Object { $null -ne $_.$c } | ForEach-Object { [double]$_.$c })
            $agg[$c] = Get-Stats $vals
        }
        $summary['startup'] = [ordered]@{ runs = $rows; aggregate = $agg }
    }
}

# ------------------------------------------------------------------ 2. selftest
if ($RunSelftest) {
    Write-Host "== selftest (Git Bash as local shell) =="
    if (-not (Test-Path $Bash)) {
        $failures.Add("selftest: $Bash not found")
    } else {
        $data = Join-Path $ScratchDir 'data-selftest'
        $out = Join-Path $ScratchDir 'selftest-out'
        Reset-Dir $data; Reset-Dir $out
        $envS = $baseEnv + @{ NEKOTERM_DATA_DIR = $data }
        try {
            # Create the profile, then point the default shell at bash (the selftest types POSIX commands).
            $r0 = Start-Nekoterm @() $envS
            $w0 = Wait-Window $r0
            Start-Sleep -Milliseconds 1000
            [void](Stop-Nekoterm $r0 $(if ($w0) { $w0.Hwnd } else { $null }))
            Set-Settings $data @{ default_shell = $Bash; default_shell_args = @('-i'); confirm_on_close = $false }

            $run = Start-Nekoterm @('--selftest', $out) $envS
            $peak = 0.0
            $deadline = [Diagnostics.Stopwatch]::StartNew()
            while (-not $run.Proc.HasExited -and $deadline.Elapsed.TotalSeconds -lt 240) {
                try { $run.Proc.Refresh(); $peak = [math]::Max($peak, $run.Proc.PeakWorkingSet64 / 1MB) } catch {}
                Start-Sleep -Milliseconds 250
            }
            if (-not $run.Proc.HasExited) { try { $run.Proc.Kill($true) } catch {}; $failures.Add('selftest: timed out after 240 s (killed)') }
            $run.Proc.WaitForExit(3000) | Out-Null
            $code = if ($run.Proc.HasExited) { $run.Proc.ExitCode } else { $null }
            $resFile = Join-Path $out 'result.json'
            if (Test-Path $resFile) {
                # Hashtable: the per-thread CPU map has an unnamed thread (empty key), which a PSObject cannot hold.
                $res = Get-Content $resFile -Raw | ConvertFrom-Json -AsHashtable
                if ($res.ContainsKey('error')) { $failures.Add("selftest: $($res['error'])") }
                else {
                    $keys = 'time_to_first_frame_ms', 'flood_mb_per_s_wall', 'flood_mb_per_s_parser_only', 'flood_wall_seconds', 'frames_during_flood',
                            'last_parse_to_next_frame_ms', 'keystroke_to_parsed_ms_median', 'keystroke_to_frame_ms_median', 'keystroke_to_frame_ms_max',
                            'keystroke_samples', 'flood_cpu_seconds', 'frames_during_idle', 'idle_cpu_seconds', 'total_cpu_seconds'
                    $show = [ordered]@{}
                    foreach ($k in $keys) { if ($res.ContainsKey($k)) { $show[$k] = $res[$k] } }
                    $show['peak_working_set_mib (external)'] = [math]::Round($peak, 1)
                    $show['peak_rss_kib (app)'] = $res['peak_rss_kib']
                    $show.GetEnumerator() | ForEach-Object { '{0,-46} {1}' -f $_.Key, $_.Value } | Write-Host
                    $ks = if ($res.ContainsKey('keystroke_samples')) { $res['keystroke_samples'] } else { 0 }
                    if ($ks -lt 6) { $failures.Add("selftest: only $ks/12 keystroke samples") }
                    $summary['selftest'] = [ordered]@{ exit = $code; metrics = $show; raw = $res }
                }
            } else {
                $failures.Add("selftest: no result.json (exit=$code)")
            }
            if ($code -ne 0 -and $null -ne $code) { $failures.Add("selftest: exit code $code") }
            if ($run.Err.Wait(2000) -and $run.Err.Result.Trim()) { Write-Host "stderr: $($run.Err.Result.Trim() -replace 'PERF [^\r\n]*[\r\n]*','')" }
        } catch { $failures.Add("selftest: $_") }
    }
}

# ------------------------------------------------------------------ 3. ssh
if (-not $SkipSsh -and -not $SshTarget) {
    Write-Host '== ssh: skipped (no -SshTarget and NEKOTERM_SMOKE_SSH_TARGET not set) =='
    $summary['ssh'] = [ordered]@{ skipped = 'no target given' }
} elseif (-not $SkipSsh) {
    Write-Host "== ssh ($SshTarget) =="
    $user, $hostName = $SshTarget.Split('@', 2)
    $script:SshExe = $null
    $sshCmd = Get-Command ssh.exe -ErrorAction SilentlyContinue
    if ($sshCmd) { $script:SshExe = $sshCmd.Source }
    if (-not (Test-Path $SshKey)) { $failures.Add("ssh: key $SshKey not found") }
    elseif (-not $script:SshExe) { $failures.Add('ssh: ssh.exe (OpenSSH client) not on PATH') }
    else {
        $reach = Test-NetConnection -ComputerName $hostName -Port 22 -WarningAction SilentlyContinue
        if (-not $reach.TcpTestSucceeded) { $failures.Add("ssh: ${hostName}:22 unreachable") }
        else {
            $data = Join-Path $ScratchDir 'data-ssh'
            Reset-Dir $data
            $kh = Join-Path $data 'known_hosts'
            $cfg = Join-Path $data 'ssh_config'
            # Pin the server's host key in a private known_hosts so the app shows no "yes" prompt.
            # ssh.exe with accept-new does it (Windows' ssh-keyscan 9.x cannot negotiate with a
            # server that offers only sntrup761/mlkem kex: it prints no key at all).
            Set-Content -Path $cfg -Value "Host *`n  IdentitiesOnly yes`n  IdentityAgent none`n" -Encoding ascii
            $envH = $baseEnv + @{ NEKOTERM_DATA_DIR = $data; NEKOTERM_SSH_CONFIG = $cfg; NEKOTERM_KNOWN_HOSTS = $kh }
            # -F: the script's own ssh_config, so the user's ~/.ssh/config is never read.
            $script:SshOpts = @('-F', $cfg, '-i', $SshKey, '-o', 'BatchMode=yes', '-o', 'IdentitiesOnly=yes', '-o', "UserKnownHostsFile=$kh", '-o', 'ConnectTimeout=8')

            # The source address this machine uses to reach the host; the server's `who` lists it per login.
            $localIp = $null
            try { $u = [Net.Sockets.UdpClient]::new(); try { $u.Connect($hostName, 22); $localIp = $u.Client.LocalEndPoint.Address.ToString() } finally { $u.Dispose() } } catch {}
            $before = $null
            if ($localIp) {
                $script:SshOpts += @('-o', 'StrictHostKeyChecking=accept-new')
                $before = Get-LoginCount $SshTarget $localIp
                $script:SshOpts = $script:SshOpts[0..($script:SshOpts.Count - 3)]
            }
            if (-not $localIp -or -not (Test-Path $kh) -or $before -notmatch '^\d+$') {
                $failures.Add("ssh: could not pin the host key or count logins with ssh.exe (local ip '$localIp', count '$before'); app not launched")
            } else {
                $run = Start-Nekoterm @('ssh', '-i', $SshKey, $SshTarget) $envH
                $w = Wait-Window $run
                $established = $false; $sw = [Diagnostics.Stopwatch]::StartNew(); $connectMs = $null; $connLocal = $null
                while ($w -and $sw.Elapsed.TotalSeconds -lt 15 -and -not $run.Proc.HasExited) {
                    $c = Get-NetTCPConnection -OwningProcess $run.Proc.Id -State Established -ErrorAction SilentlyContinue |
                        Where-Object { $_.RemoteAddress -eq $hostName -and $_.RemotePort -eq 22 } | Select-Object -First 1
                    if ($c) { $established = $true; $connLocal = $c.LocalAddress; $connectMs = [math]::Round($run.Watch.Elapsed.TotalMilliseconds - $w.Ms); break }
                    Start-Sleep -Milliseconds 100
                }
                # Wait for the server to list one more login from our address (polled, 10 s).
                $serverSees = $null; $after = 'n/a'
                if ($established) {
                    $serverSees = $false
                    $poll = [Diagnostics.Stopwatch]::StartNew()
                    while ($poll.Elapsed.TotalSeconds -lt 10) {
                        $after = Get-LoginCount $SshTarget $localIp
                        if ($after -match '^\d+$' -and [int]$after -gt [int]$before) { $serverSees = $true; break }
                        Start-Sleep -Milliseconds 500
                    }
                    if ($connLocal -and $connLocal -ne $localIp) { $failures.Add("ssh: app's local address $connLocal differs from the address used for counting ($localIp)"); $serverSees = $false }
                }
                $alive = -not $run.Proc.HasExited
                $stop = Stop-Nekoterm $run $(if ($w) { $w.Hwnd } else { $null })
                # A TCP connection alone is not a login (the app could sit at a host-key or
                # password prompt), so the server must see the extra session from this machine.
                $ok = $established -and $alive -and ($serverSees -eq $true)
                '{0,-30} {1}' -f 'window visible', [bool]$w | Write-Host
                '{0,-30} {1} (<= {2} ms after window; 100 ms poll)' -f 'ESTABLISHED to host:22', $established, $connectMs | Write-Host
                '{0,-30} {1} (logins from {2}: {3} -> {4})' -f 'server shows extra login', $serverSees, $localIp, $before, $after | Write-Host
                '{0,-30} {1}' -f 'closed', $stop.how | Write-Host
                $summary['ssh'] = [ordered]@{ target = $SshTarget; local_ip = $localIp; window = [bool]$w; established = $established; connect_ms_after_window_upper_bound = $connectMs
                    server_login_visible = $serverSees; still_running_when_checked = $alive; close = $stop.how; passed = $ok }
                if (-not $ok) { $failures.Add("ssh: not connected (window=$([bool]$w) established=$established alive=$alive serverSees=$serverSees)") }
            }
        }
    }
}
} catch {
    $failures.Add("unexpected error: $_")
} finally {
    # Ctrl+C or a terminating error: never leave the app running, and always write the JSON.
    foreach ($p in $script:Started) { try { if (-not $p.HasExited) { $p.Kill($true); $p.WaitForExit(3000) | Out-Null } } catch {} }
    $summary['exe'] = $Exe
    $summary['machine'] = "$env:COMPUTERNAME $([Runtime.InteropServices.RuntimeInformation]::OSArchitecture)"
    $summary['timestamp'] = $stamp
    $summary['failures'] = @($failures)
    $jsonPath = Join-Path $ResultsDir "smoke-$stamp.json"
    try { $summary | ConvertTo-Json -Depth 8 | Set-Content -Path $jsonPath -Encoding utf8 } catch { Write-Warning "could not write ${jsonPath}: $_" }
}

# ------------------------------------------------------------------ summary
Write-Host ''
Write-Host '== summary (memory in MiB) =='
if ($summary.Contains('startup')) {
    $a = $summary['startup'].aggregate
    '{0,-22}{1,6}{2,10}{3,10}{4,10}' -f 'metric', 'n', 'min', 'median', 'max' | Write-Host
    foreach ($c in 'window_ms', 'first_frame_ms', 'ws1_mib', 'priv1_mib', 'ws5_mib', 'priv5_mib', 'peak_ws_mib') {
        $s = $a[$c]
        if ($s) { '{0,-22}{1,6}{2,10}{3,10}{4,10}' -f $c, $s.n, $s.min, $s.median, $s.max | Write-Host }
    }
}
Write-Host "results: $jsonPath"
if ($failures.Count) {
    Write-Host 'FAILED:' -ForegroundColor Red
    $failures | ForEach-Object { Write-Host "  - $_" -ForegroundColor Red }
    exit 1
}
Write-Host 'PASS' -ForegroundColor Green
exit 0
