<#
.SYNOPSIS
  Tests packaging\windows\uninstall.ps1 against a locked file and a running process, in a throwaway folder.

.DESCRIPTION
  Nothing here touches the real install, the real Start Menu or HKCU (-NoRegistry, a throwaway -InstallDir and
  -StartMenuDir). The NekoTerm app is never started: the "running app" is a copy of ping.exe named nekoterm.exe.

  1. A file of the install (nekoterm.exe) is held open by another process for a few seconds, like the image of
     an app that has just exited. uninstall.ps1 must retry and succeed (exit 0, folder gone).
  2. A process named nekoterm.exe runs from the install folder. uninstall.ps1 must refuse (exit 1) with a plain
     message: no process id, no "PID". Nothing is removed. Once the process has ended, the uninstall succeeds.

  Exit code: 0 all passed, 1 a check failed.

.PARAMETER Script   The uninstall.ps1 to test. Default: packaging\windows\uninstall.ps1 of this repository.
.PARAMETER HoldSeconds  How long the file is held in check 1 (default 3).
#>
#requires -Version 7
[CmdletBinding()]
param(
    [string]$Script = (Join-Path $PSScriptRoot '..\..\packaging\windows\uninstall.ps1'),
    [int]$HoldSeconds = 3
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 3
if (-not $IsWindows) { Write-Host 'Windows only.'; exit 2 }
$Script = (Resolve-Path -LiteralPath $Script).Path
$winPs = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
$root = Join-Path ([IO.Path]::GetTempPath()) ("nt-uninstall-retry-" + [guid]::NewGuid().ToString('N').Substring(0, 8))
$failed = 0
function Check([string]$Name, [scriptblock]$Body) {
    try { $d = & $Body; Write-Host "  [pass] $Name - $d" }
    catch { Write-Host "  [FAIL] $Name - $_" -ForegroundColor Red; $script:failed++ }
}

function New-Install([string]$Name) {
    $dir = Join-Path $root "$Name\NekoTerm"
    New-Item -ItemType Directory -Force $dir | Out-Null
    [IO.File]::WriteAllBytes((Join-Path $dir 'nekoterm.exe'), [byte[]](1, 2, 3))
    Copy-Item -LiteralPath $Script -Destination (Join-Path $dir 'uninstall.ps1')
    [IO.File]::WriteAllText((Join-Path $dir 'install-manifest.txt'),
        "NekoTerm-install-manifest 1`r`nversion=0.0.0-test`r`nfile=nekoterm.exe`r`nfile=uninstall.ps1`r`nfile=install-manifest.txt`r`n")
    $dir
}
function Invoke-Uninstall([string]$Dir) {
    $sm = Join-Path (Split-Path $Dir -Parent) 'StartMenu'
    $out = & $winPs -NoProfile -ExecutionPolicy Bypass -File (Join-Path $Dir 'uninstall.ps1') -InstallDir $Dir -StartMenuDir $sm -NoRegistry -Quiet 2>&1 | ForEach-Object { "$_" }
    [pscustomobject]@{ Code = $LASTEXITCODE; Out = ($out -join "`n") }
}

New-Item -ItemType Directory -Force $root | Out-Null
try {
    Check "a file held for $HoldSeconds s is retried and removed" {
        $dir = New-Install 'locked'
        $ready = Join-Path $root 'ready.txt'
        $hold = Start-Process pwsh -PassThru -WindowStyle Hidden -ArgumentList @('-NoProfile', '-Command',
            "`$f = [IO.File]::Open('$(Join-Path $dir 'nekoterm.exe')', 'Open', 'Read', 'Read'); Set-Content '$ready' 1; Start-Sleep $HoldSeconds; `$f.Close()")
        try {
            $sw = [Diagnostics.Stopwatch]::StartNew()
            while (-not (Test-Path $ready) -and $sw.Elapsed.TotalSeconds -lt 20) { Start-Sleep -Milliseconds 100 }
            if (-not (Test-Path $ready)) { throw 'the holder did not start' }
            $r = Invoke-Uninstall $dir
        } finally { if (-not $hold.HasExited) { $hold.Kill() } }
        if ($r.Code -ne 0) { throw "exit $($r.Code): $($r.Out)" }
        if (Test-Path -LiteralPath $dir) { throw "folder still exists: $((Get-ChildItem $dir -Force).Name -join ', ')" }
        'exit 0, folder gone'
    }

    Check 'a running nekoterm.exe is refused in plain words, and the uninstall works once it has ended' {
        $dir = New-Install 'running'
        Copy-Item -LiteralPath (Join-Path $env:SystemRoot 'System32\PING.EXE') -Destination (Join-Path $dir 'nekoterm.exe') -Force
        $p = Start-Process (Join-Path $dir 'nekoterm.exe') -ArgumentList '-n', '60', '127.0.0.1' -PassThru -WindowStyle Hidden
        try {
            Start-Sleep -Milliseconds 500
            $r = Invoke-Uninstall $dir
            if ($r.Code -eq 0) { throw 'exit 0 while the app was running' }
            if ($r.Out -notmatch 'NekoTerm is still running') { throw "no plain message: $($r.Out)" }
            if ($r.Out -match '(?i)\bPID\b' -or $r.Out -match "\b$($p.Id)\b") { throw "the message shows a process id: $($r.Out)" }
            if (-not (Test-Path -LiteralPath (Join-Path $dir 'install-manifest.txt'))) { throw 'files were removed' }
        } finally { if (-not $p.HasExited) { $p.Kill() }; $p.WaitForExit(5000) | Out-Null }
        $r = Invoke-Uninstall $dir
        if ($r.Code -ne 0) { throw "exit $($r.Code) after the process ended: $($r.Out)" }
        'refused (exit 1), then exit 0'
    }
} finally {
    Remove-Item -LiteralPath $root -Recurse -Force -ErrorAction SilentlyContinue
}
if ($failed) { Write-Host "$failed check(s) failed" -ForegroundColor Red; exit 1 }
Write-Host 'all passed'
exit 0
