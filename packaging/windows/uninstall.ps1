<#
.SYNOPSIS
  Removes a per-user NekoTerm install made by install.ps1. No administrator rights needed.

.DESCRIPTION
  Works only on an installed copy: the folder must hold install-manifest.txt, written by install.ps1.
  Removes exactly the files the manifest lists (no recursive delete, no junctions or links), then the
  folder if it is empty. The Start Menu shortcut is removed only if it points at this install's
  nekoterm.exe, and the HKCU uninstall entry only if its InstallLocation is this folder (or has none).

  Keeps your data (%APPDATA%\nekoterm, or NEKOTERM_DATA_DIR) unless -RemoveUserData is given. That
  deletes only NekoTerm's own files in the data folder (nekoterm.db and its -wal/-shm/-journal files,
  nekoterm-export-YYYYMMDD.json) and the folder if nothing else is left in it. It refuses unless the
  folder is an absolute path that holds nekoterm.db, is not a drive root or your profile folder (or
  above it), and is not a junction or link. It prints the folder first.

.PARAMETER InstallDir      Default: the folder this script is in. A relative path is taken from the current PowerShell location.
.PARAMETER StartMenuDir    Where the shortcut was made. Default: <APPDATA>\Microsoft\Windows\Start Menu\Programs
.PARAMETER NoRegistry      Leave the HKCU uninstall entry alone.
.PARAMETER RemoveUserData  Also delete NekoTerm's files in the data folder (bookmarks, settings, vault). Cannot be undone.
.PARAMETER AllowElevated   Run even when elevated.
.PARAMETER DryRun          Print what would be done; change nothing.
.PARAMETER Interactive     Wait for Enter before the window closes.
.PARAMETER FromUninstallEntry  Set by the Apps & features entry; waits for Enter at the end so the output can be read.
.PARAMETER Quiet           Never wait for Enter (used by QuietUninstallString).
#>
[CmdletBinding()]
param(
    [string]$InstallDir,
    [string]$StartMenuDir,
    [switch]$NoRegistry,
    [switch]$RemoveUserData,
    [switch]$AllowElevated,
    [switch]$DryRun,
    [switch]$Interactive,
    [switch]$FromUninstallEntry,
    [switch]$Quiet
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2.0

$ManifestName = 'install-manifest.txt'
function Say([string]$m) { if ($DryRun) { Write-Host "[dry-run] $m" } else { Write-Host $m } }
function Fail([string]$m) { throw $m }
# Junctions and symbolic links only: OneDrive placeholders also carry the ReparsePoint attribute and are plain files and folders.
function Test-Reparse($Item) {
    if (([int]$Item.Attributes -band [int][System.IO.FileAttributes]::ReparsePoint) -eq 0) { return $false }
    $lt = $null
    try { $lt = $Item.LinkType } catch { }
    return ($lt -eq 'Junction' -or $lt -eq 'SymbolicLink')
}
function Resolve-Full([string]$p) { [System.IO.Path]::GetFullPath($ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($p)).TrimEnd('\') }
function Get-CommandExePath([string]$Cmd) {
    if (-not $Cmd) { return $null }
    $t = $Cmd.TrimStart()
    if ($t.StartsWith('"')) {
        $end = $t.IndexOf('"', 1)
        if ($end -gt 1) { return $t.Substring(1, $end - 1) }
        return $null
    }
    $parts = $t -split '\s+', 2
    if ($parts.Count -gt 0 -and $parts[0]) { return $parts[0] }
    return $null
}
function Get-HkcuDefault([string]$Subkey) {
    $k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($Subkey, $false)
    if ($null -eq $k) { return $null }
    try { return $k.GetValue('') } finally { $k.Close() }
}

# A process that has just exited (or a virus scanner) can hold a file for a moment, more so under emulation:
# a locked file is tried again for a few seconds before the uninstall gives up.
function Remove-WithRetry([string]$Path, [int]$Seconds = 10) {
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    while ($true) {
        try { Remove-Item -LiteralPath $Path -Force -ErrorAction Stop; return }
        catch {
            if (-not (Test-Path -LiteralPath $Path)) { return }
            if ($sw.Elapsed.TotalSeconds -ge $Seconds) { throw }
            Start-Sleep -Milliseconds 250
        }
    }
}

function Get-BlockingProcess([string]$Dir) {
    $prefix = $Dir.TrimEnd('\') + '\'
    $hits = @()
    foreach ($p in @(Get-Process -Name nekoterm, OpenConsole -ErrorAction SilentlyContinue)) {
        $path = $null
        try { $path = $p.Path } catch { }
        if ([string]::IsNullOrEmpty($path)) {
            if ($p.ProcessName -ieq 'nekoterm') { $hits += $p }
            continue
        }
        $full = $path
        try { $full = [System.IO.Path]::GetFullPath($path) } catch { }
        if ($full.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)) { $hits += $p }
    }
    $hits
}

# Checks for -RemoveUserData; returns the folder and the files to delete. Throws when the folder is not acceptable.
function Get-UserDataPlan {
    $raw = $env:NEKOTERM_DATA_DIR
    $from = 'NEKOTERM_DATA_DIR'
    if (-not $raw) {
        if (-not $env:APPDATA) { Fail 'APPDATA is not set and NEKOTERM_DATA_DIR is empty; cannot tell where the data folder is.' }
        $raw = Join-Path $env:APPDATA 'nekoterm'
        $from = 'default'
    }
    if ($raw -notmatch '^([A-Za-z]:[\\/]|\\\\[^\\])') { Fail "data folder '$raw' ($from) is not an absolute path; nothing removed." }
    $data = [System.IO.Path]::GetFullPath($raw).TrimEnd('\')
    Write-Host "Data folder: $data ($from)"
    $root = [System.IO.Path]::GetPathRoot($data).TrimEnd('\')
    if ($data -ieq $root -or $data.Length -lt 4) { Fail "refusing: $data is a drive root." }
    $prof = [Environment]::GetFolderPath('UserProfile').TrimEnd('\')
    if ($prof -and ($data -ieq $prof -or ($prof + '\').StartsWith($data + '\', [StringComparison]::OrdinalIgnoreCase))) {
        Fail "refusing: $data is your profile folder or contains it."
    }
    if (-not (Test-Path -LiteralPath $data -PathType Container)) {
        Write-Host '  (does not exist; nothing to remove)'
        return @{ Dir = $data; Files = @() }
    }
    if (Test-Reparse (Get-Item -LiteralPath $data -Force)) { Fail "refusing: $data is a junction or symbolic link." }
    $db = Join-Path $data 'nekoterm.db'
    if (-not (Test-Path -LiteralPath $db -PathType Leaf)) { Fail "refusing: $data has no nekoterm.db, so it does not look like a NekoTerm data folder." }
    $files = @()
    foreach ($f in @(Get-ChildItem -LiteralPath $data -File -Force)) {
        if ($f.Name -imatch '^nekoterm\.db(-wal|-shm|-journal)?$' -or $f.Name -imatch '^nekoterm-export-\d{8}\.json$') {
            if (Test-Reparse $f) { Fail "refusing: $($f.FullName) is a link." }
            $files += $f.FullName
        }
    }
    return @{ Dir = $data; Files = $files }
}

function Wait-IfWanted {
    if (($Interactive -or $FromUninstallEntry) -and -not $Quiet) {
        try { [void](Read-Host 'Press Enter to close') } catch { }
    }
}

try {
    $isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()
        ).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
    if ($isAdmin -and -not $AllowElevated) {
        Fail 'this PowerShell is elevated; it may use another user''s profile. Run it from a normal PowerShell, or pass -AllowElevated.'
    }

    if (-not $InstallDir) { $InstallDir = $PSScriptRoot }
    $InstallDir = Resolve-Full $InstallDir
    if (-not $StartMenuDir -and $env:APPDATA) { $StartMenuDir = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs' }
    if ($StartMenuDir) { $StartMenuDir = Resolve-Full $StartMenuDir }
    $exePath = Join-Path $InstallDir 'nekoterm.exe'

    # Only an installed copy: the extracted package has no manifest, so it is never touched.
    $mf = Join-Path $InstallDir $ManifestName
    if (-not (Test-Path -LiteralPath $mf -PathType Leaf)) {
        Fail ("$InstallDir has no $ManifestName, so it is not a NekoTerm install made by install.ps1 " +
            "(an extracted package, or a folder that is not ours). Nothing was removed.")
    }
    if (Test-Reparse (Get-Item -LiteralPath $InstallDir -Force)) { Fail "$InstallDir is a junction or symbolic link; nothing removed." }

    # Read and validate the manifest before deleting anything.
    $listed = @()
    $hasOsIntegration = $false
    $ownedSchemes = @()
    $validSchemes = @('ssh', 'sftp', 'telnet', 'rdp', 'vnc')
    foreach ($l in (Get-Content -LiteralPath $mf)) {
        if ($l -eq 'os_integration=1') {
            $hasOsIntegration = $true
            continue
        }
        if ($l -like 'scheme=*') {
            $sc = $l.Substring(7).Trim()
            if (($validSchemes -contains $sc) -and ($ownedSchemes -notcontains $sc)) {
                $ownedSchemes += $sc
            }
            continue
        }
        if ($l -notlike 'file=*') { continue }
        $r = $l.Substring(5).Trim()
        $parts = $r -split '[\\/]'
        if (-not $r -or $r -match '^[\\/]' -or $r -match ':' -or $parts -contains '..' -or $parts -contains '' -or $parts -contains '.') {
            Fail "the manifest lists an unsafe path '$r'; nothing removed."
        }
        $listed += $r
    }
    if ($listed.Count -eq 0) { Fail 'the manifest lists no files; nothing removed.' }
    $plan = @()
    foreach ($r in $listed) {
        $full = [System.IO.Path]::GetFullPath((Join-Path $InstallDir $r))
        if (-not $full.StartsWith($InstallDir + '\', [StringComparison]::OrdinalIgnoreCase)) { Fail "the manifest path '$r' leaves the install folder; nothing removed." }
        # Every folder between the install folder and the file must be a plain folder: a junction there
        # would send the delete somewhere else.
        $cur = $InstallDir
        $segs = @($r -split '[\\/]')
        for ($i = 0; $i -lt $segs.Count - 1; $i++) {
            $cur = Join-Path $cur $segs[$i]
            if (Test-Path -LiteralPath $cur) {
                $ci = Get-Item -LiteralPath $cur -Force
                if (-not $ci.PSIsContainer -or (Test-Reparse $ci)) { Fail "$cur is a junction, link or file where a folder is expected; nothing removed." }
            }
        }
        if (Test-Path -LiteralPath $full) {
            $it = Get-Item -LiteralPath $full -Force
            if ($it.PSIsContainer -or (Test-Reparse $it)) { Fail "$full is a folder, junction or link, not a plain file; nothing removed." }
            $plan += $full
        }
    }

    # An app that was just closed still has helper processes (OpenConsole.exe) that exit a moment later.
    $running = @(Get-BlockingProcess $InstallDir)
    $waitSw = [System.Diagnostics.Stopwatch]::StartNew()
    while ($running.Count -gt 0 -and $waitSw.Elapsed.TotalSeconds -lt 5) { Start-Sleep -Milliseconds 250; $running = @(Get-BlockingProcess $InstallDir) }
    if ($running.Count -gt 0) {
        Fail 'NekoTerm is still running. Close it and run this again.'
    }

    $userPlan = $null
    if ($RemoveUserData) { $userPlan = Get-UserDataPlan }

    # Do not hold the install folder (or a folder in it) as the working directory: it blocks the delete.
    $tmp = $env:TEMP
    if (-not $tmp) { $tmp = [System.IO.Path]::GetTempPath() }
    [Environment]::CurrentDirectory = $tmp
    Set-Location -LiteralPath $tmp

    $selfFull = [System.IO.Path]::GetFullPath((Join-Path $InstallDir 'uninstall.ps1'))
    $mfFull = [System.IO.Path]::GetFullPath($mf)
    foreach ($p in $plan) {
        if ($p -ieq $selfFull -or $p -ieq $mfFull) { continue }
        Say "  remove $p"
        if (-not $DryRun) { Remove-WithRetry $p }
    }
    # Folders that held listed files (licenses\), removed only when empty.
    $dirs = @($plan | ForEach-Object { [System.IO.Path]::GetDirectoryName($_) } | Where-Object { $_ -ine $InstallDir } | Sort-Object -Unique | Sort-Object Length -Descending)
    foreach ($d in $dirs) {
        if (-not $DryRun -and (Test-Path -LiteralPath $d -PathType Container) -and @(Get-ChildItem -LiteralPath $d -Force).Count -eq 0) {
            Remove-WithRetry $d
        }
    }

    # Shortcut: only ours (its target is this install's nekoterm.exe).
    if ($StartMenuDir) {
        $lnk = Join-Path $StartMenuDir 'NekoTerm.lnk'
        if (Test-Path -LiteralPath $lnk -PathType Leaf) {
            $target = $null
            try {
                $sh = New-Object -ComObject WScript.Shell
                $target = $sh.CreateShortcut($lnk).TargetPath
                [void][System.Runtime.InteropServices.Marshal]::ReleaseComObject($sh)
            } catch { }
            if ($target -and ($target -ieq $exePath)) {
                Say "  remove $lnk"
                if (-not $DryRun) { Remove-Item -LiteralPath $lnk -Force }
            } else {
                Say "  kept $lnk (it does not point at $exePath)"
            }
        }
    }

    if (-not $NoRegistry) {
        $key = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\NekoTerm'
        $ownsReg = $true
        if (Test-Path -LiteralPath $key) {
            $loc = $null
            try { $loc = (Get-ItemProperty -LiteralPath $key -Name InstallLocation -ErrorAction Stop).InstallLocation } catch { }
            if (-not $loc -or ([string]$loc).TrimEnd('\') -ieq $InstallDir) {
                Say "  remove registry $key"
                if (-not $DryRun) { Remove-Item -LiteralPath $key -Recurse -Force }
            } else {
                $ownsReg = $false
                Say "  kept registry $key (its InstallLocation is $loc, not $InstallDir)"
            }
        }
        if ($ownsReg -and $hasOsIntegration) {
            Say '  remove OS integration registry entries (URL protocols + Explorer context menu)'
            if (-not $DryRun) {
                $cu = [Microsoft.Win32.Registry]::CurrentUser
                foreach ($sc in $validSchemes) {
                    $cu.DeleteSubKeyTree("Software\Classes\NekoTerm.URL.$sc", $false)
                }
                $cu.DeleteSubKeyTree('Software\NekoTerm\Capabilities', $false)
                $nk = $cu.OpenSubKey('Software\NekoTerm', $false)
                if ($null -ne $nk) {
                    $empty = ($nk.SubKeyCount -eq 0 -and $nk.ValueCount -eq 0)
                    $nk.Close()
                    if ($empty) { $cu.DeleteSubKey('Software\NekoTerm', $false) }
                }
                $ra = $cu.OpenSubKey('Software\RegisteredApplications', $true)
                if ($null -ne $ra) {
                    try { $ra.DeleteValue('NekoTerm', $false) } finally { $ra.Close() }
                }
                $cu.DeleteSubKeyTree('Software\Classes\Directory\Background\shell\NekoTerm', $false)
                $cu.DeleteSubKeyTree('Software\Classes\Directory\shell\NekoTerm', $false)
                foreach ($sc in $ownedSchemes) {
                    $cmd = [string](Get-HkcuDefault "Software\Classes\$sc\shell\open\command")
                    $cmdExe = Get-CommandExePath $cmd
                    if ($cmdExe -and ($cmdExe.TrimEnd('\') -ieq $exePath)) {
                        $cu.DeleteSubKeyTree("Software\Classes\$sc", $false)
                    } else {
                        Say "  kept HKCU:\Software\Classes\$sc (now points elsewhere or has no command)"
                    }
                }
            }
        }
    }

    if ($userPlan) {
        foreach ($f in $userPlan.Files) { Say "  remove user data $f"; if (-not $DryRun) { Remove-WithRetry $f } }
        if (-not $DryRun -and (Test-Path -LiteralPath $userPlan.Dir -PathType Container)) {
            if (@(Get-ChildItem -LiteralPath $userPlan.Dir -Force).Count -eq 0) { Remove-Item -LiteralPath $userPlan.Dir -Force }
            else { Write-Host "Left $($userPlan.Dir) because it holds other files." }
        }
    } else {
        Say 'Your NekoTerm data folder was kept (use -RemoveUserData to delete it).'
    }

    # The running script file is not locked on Windows; remove it and the manifest last, then the folder if empty.
    foreach ($p in $selfFull, $mfFull) {
        if (Test-Path -LiteralPath $p) { Say "  remove $p"; if (-not $DryRun) { Remove-WithRetry $p } }
    }
    if (-not $DryRun -and (Test-Path -LiteralPath $InstallDir)) {
        if (@(Get-ChildItem -LiteralPath $InstallDir -Force).Count -eq 0) { Remove-WithRetry $InstallDir }
        else { Write-Host "Left $InstallDir because it holds other files." }
    }
    Say 'NekoTerm removed.'
} catch {
    Write-Host "NekoTerm uninstall: $($_.Exception.Message)" -ForegroundColor Red
    Wait-IfWanted
    exit 1
}
Wait-IfWanted
