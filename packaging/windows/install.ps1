<#
.SYNOPSIS
  Per-user NekoTerm install. No administrator rights needed or wanted.

.DESCRIPTION
  Copies nekoterm.exe, conpty.dll, OpenConsole.exe, uninstall.ps1 and the licence files to
  %LOCALAPPDATA%\Programs\NekoTerm, adds a Start Menu shortcut under the current user's
  Programs folder and (optionally) an uninstall entry under HKCU. Running it again upgrades in place.
  Your data (%APPDATA%\nekoterm, or NEKOTERM_DATA_DIR) is never read, written or removed.

  The files are copied to a temporary sibling folder and checked against the package (SHA-256) first;
  only then is the old install folder renamed aside and the new one renamed into place. If anything
  fails, the old install is left (or put back) as it was, so conpty.dll and OpenConsole.exe never
  end up from different versions. Files an older version installed that this one does not are gone
  after the swap. The folder gets install-manifest.txt, which lists every file written; uninstall.ps1
  removes exactly those files.

  Refuses to run elevated unless -AllowElevated: an elevated PowerShell often belongs to a different
  user (a standard user who typed an admin password, "Run as administrator" over RDP...), so
  %LOCALAPPDATA% and %APPDATA% then point at the administrator's profile and NekoTerm would be installed
  where the real user cannot see it, with shortcuts in the wrong Start Menu.

.PARAMETER InstallDir      Default: %LOCALAPPDATA%\Programs\NekoTerm. A relative path is taken from the current PowerShell location.
.PARAMETER StartMenuDir    Folder for the shortcut. Default: <APPDATA>\Microsoft\Windows\Start Menu\Programs
.PARAMETER NoShortcut      Do not create the Start Menu shortcut.
.PARAMETER NoRegistry      Do not write the HKCU uninstall entry or OS integration registry keys.
.PARAMETER NoOsIntegration Do not register URL protocol handlers or the Explorer context menu.
.PARAMETER AllowElevated   Run even when elevated.
.PARAMETER DryRun          Print what would be done; change nothing.
#>
[CmdletBinding()]
param(
    [string]$InstallDir,
    [string]$StartMenuDir,
    [switch]$NoShortcut,
    [switch]$NoRegistry,
    [switch]$NoOsIntegration,
    [switch]$AllowElevated,
    [switch]$DryRun
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2.0

function Fail([string]$m) { Write-Host "NekoTerm install: $m" -ForegroundColor Red; exit 1 }
function Say([string]$m) { if ($DryRun) { Write-Host "[dry-run] $m" } else { Write-Host $m } }

$ManifestName = 'install-manifest.txt'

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

function Test-CommandIsNekoTerm([string]$Cmd) {
    $exe = Get-CommandExePath $Cmd
    if (-not $exe) { return $false }
    return ([System.IO.Path]::GetFileName($exe) -ieq 'nekoterm.exe')
}

function Test-HkcuKey([string]$Subkey) {
    $k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($Subkey, $false)
    if ($null -ne $k) { $k.Close(); return $true }
    return $false
}

function Get-HkcuDefault([string]$Subkey) {
    $k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($Subkey, $false)
    if ($null -eq $k) { return $null }
    try { return $k.GetValue('') } finally { $k.Close() }
}

function Set-HkcuStrings([string]$Subkey, [hashtable]$Values) {
    $k = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey($Subkey)
    try {
        foreach ($name in $Values.Keys) {
            $k.SetValue($name, [string]$Values[$name], [Microsoft.Win32.RegistryValueKind]::String)
        }
    } finally {
        $k.Close()
    }
}

function Get-NativeArch {
    $a = $null
    try { $a = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString() } catch { }
    if (-not $a) {
        $a = $env:PROCESSOR_ARCHITEW6432
        if (-not $a) { $a = $env:PROCESSOR_ARCHITECTURE }
    }
    $a = "$a".ToUpperInvariant()
    if ($a -eq 'AMD64') { 'X64' } else { $a }
}

# Junctions and symbolic links only: OneDrive placeholders also carry the ReparsePoint attribute and are plain files and folders.
function Test-Reparse($Item) {
    if (([int]$Item.Attributes -band [int][System.IO.FileAttributes]::ReparsePoint) -eq 0) { return $false }
    $lt = $null
    try { $lt = $Item.LinkType } catch { }
    return ($lt -eq 'Junction' -or $lt -eq 'SymbolicLink')
}

# Processes that hold files in $Dir. A nekoterm process whose path cannot be read counts as running.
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

$isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()
    ).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if ($isAdmin -and -not $AllowElevated) {
    Fail ("this PowerShell is elevated. NekoTerm installs per user and needs no administrator rights; an elevated " +
        "session may use another user's profile, so the files would land in the wrong place. Open a normal " +
        "(non-elevated) PowerShell and run this again, or pass -AllowElevated if you really mean it.")
}

$src = $PSScriptRoot
$payload = 'nekoterm.exe', 'conpty.dll', 'OpenConsole.exe'
foreach ($f in $payload) {
    if (-not (Test-Path -LiteralPath (Join-Path $src $f))) { Fail "$f is missing next to install.ps1; extract the whole zip first." }
}
function Read-FirstLine([string]$Name) {
    $f = Join-Path $src $Name
    if (-not (Test-Path -LiteralPath $f -PathType Leaf)) { Fail "$Name is missing next to install.ps1; extract the whole zip first." }
    $l = @(Get-Content -LiteralPath $f -TotalCount 1)
    if ($l.Count -eq 0 -or -not "$($l[0])".Trim()) { Fail "$Name is empty; the package is damaged. Extract the whole zip again." }
    "$($l[0])".Trim()
}
$version = Read-FirstLine 'version.txt'
if ($version -notmatch '^[0-9A-Za-z][0-9A-Za-z.+_-]*$') { Fail "version.txt holds '$version', which is not a version; the package is damaged." }

# Refuse a package for the wrong CPU rather than install something that will not start.
$pkgArch = Read-FirstLine 'arch.txt'
if ($pkgArch -ne 'arm64' -and $pkgArch -ne 'x64') { Fail "arch.txt holds '$pkgArch' (expected arm64 or x64); the package is damaged." }
$native = Get-NativeArch
$ok = ($pkgArch -eq 'arm64' -and $native -eq 'ARM64') -or ($pkgArch -eq 'x64' -and ($native -eq 'X64' -or $native -eq 'ARM64'))
if (-not $ok) { Fail "this is the $pkgArch package but the machine is $native." }

if (-not $InstallDir) {
    if (-not $env:LOCALAPPDATA) { Fail 'LOCALAPPDATA is not set; pass -InstallDir.' }
    $InstallDir = Join-Path $env:LOCALAPPDATA 'Programs\NekoTerm'
}
if (-not $StartMenuDir) {
    if (-not $env:APPDATA) { Fail 'APPDATA is not set; pass -StartMenuDir or -NoShortcut.' }
    $StartMenuDir = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs'
}
# Relative paths mean relative to the PowerShell location, not the process working directory.
$InstallDir = [System.IO.Path]::GetFullPath($ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($InstallDir)).TrimEnd('\')
$StartMenuDir = [System.IO.Path]::GetFullPath($ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($StartMenuDir)).TrimEnd('\')
$exePath = Join-Path $InstallDir 'nekoterm.exe'

$profileDir = [Environment]::GetFolderPath('UserProfile').TrimEnd('\')
if ($InstallDir.Length -lt 4 -or [System.IO.Path]::GetPathRoot($InstallDir).TrimEnd('\') -ieq $InstallDir -or $InstallDir -ieq $profileDir) {
    Fail "refusing to install into $InstallDir (a drive root or your profile folder); pass a dedicated folder."
}
if ($src.TrimEnd('\') -ieq $InstallDir) { Fail 'the install folder is the folder this package was extracted to; pick another -InstallDir.' }

$running = @(Get-BlockingProcess $InstallDir)
if ($running.Count -gt 0) {
    Fail ("NekoTerm is running from $InstallDir or its path cannot be read (PID " + (($running | ForEach-Object Id) -join ', ') + "). Close it and run the installer again.")
}

# What to copy: relative paths, in a fixed order.
$rels = @()
foreach ($f in ($payload + 'uninstall.ps1', 'version.txt', 'arch.txt', 'README.txt')) {
    if (Test-Path -LiteralPath (Join-Path $src $f) -PathType Leaf) { $rels += $f }
}
$licDir = Join-Path $src 'licenses'
if (Test-Path -LiteralPath $licDir -PathType Container) {
    Get-ChildItem -LiteralPath $licDir -File | Sort-Object Name | ForEach-Object { $rels += "licenses\$($_.Name)" }
}

# Leftovers of an interrupted install: <InstallDir>.old-<id> (the real install, moved aside) and
# <InstallDir>.new-<id> (staging). Restore the old one if the install folder is gone, then sweep.
$known = @{}
foreach ($l in ($rels + 'install-manifest.txt' + 'licenses\NekoTerm-LICENSE.txt' + 'licenses\ConPTY-MIT-LICENSE.txt')) { $known[$l.ToLowerInvariant()] = $true }
function Test-OursDir([string]$Dir) {
    $it = Get-Item -LiteralPath $Dir -Force
    if (-not $it.PSIsContainer -or (Test-Reparse $it)) { return $false }
    $allowed = $known
    $m = Join-Path $Dir $ManifestName
    if (Test-Path -LiteralPath $m -PathType Leaf) {
        $allowed = @{ $ManifestName = $true }
        foreach ($l in (Get-Content -LiteralPath $m)) { if ($l -like 'file=*') { $allowed[$l.Substring(5).ToLowerInvariant()] = $true } }
    }
    foreach ($e in @(Get-ChildItem -LiteralPath $Dir -Recurse -Force)) {
        if (Test-Reparse $e) { return $false }
        if (-not $e.PSIsContainer -and -not $allowed.ContainsKey($e.FullName.Substring($Dir.Length + 1).ToLowerInvariant())) { return $false }
    }
    return $true
}
$leaf = [System.IO.Path]::GetFileName($InstallDir)
$par = [System.IO.Path]::GetDirectoryName($InstallDir)
$olds = @(); $news = @()
if (Test-Path -LiteralPath $par -PathType Container) {
    foreach ($d in @(Get-ChildItem -LiteralPath $par -Directory -Force)) {
        if ($d.Name -imatch ('^' + [regex]::Escape($leaf) + '\.old-[0-9a-f]{8}$')) { $olds += $d.FullName }
        elseif ($d.Name -imatch ('^' + [regex]::Escape($leaf) + '\.new-[0-9a-f]{8}$')) { $news += $d.FullName }
    }
}
if (-not (Test-Path -LiteralPath $InstallDir) -and $olds.Count -gt 0) {
    if ($olds.Count -gt 1) { Fail ("$InstallDir is missing and several interrupted-install folders exist:`n  " + ($olds -join "`n  ") + "`nRename the right one to $InstallDir (or delete them) and run this again.") }
    if (-not (Test-OursDir $olds[0])) { Fail "$InstallDir is missing and $($olds[0]) does not look like a NekoTerm install; leaving it alone." }
    Say "A previous install was interrupted: restoring $($olds[0]) to $InstallDir"
    if (-not $DryRun) { [System.IO.Directory]::Move($olds[0], $InstallDir) }
    $olds = @()
}
foreach ($d in ($olds + $news)) {
    if (Test-OursDir $d) {
        Say "  removing leftover $d"
        if (-not $DryRun) { try { Remove-Item -LiteralPath $d -Recurse -Force } catch { Write-Warning "could not remove leftover ${d}: $($_.Exception.Message)" } }
    } else { Write-Warning "leaving $d alone (it holds files that are not NekoTerm's)" }
}

# An existing folder must be a previous NekoTerm install and hold nothing else; otherwise the
# swap would delete somebody's files.
$upgrade = $false
$oldRels = @{}
$oldOsIntegration = $false
$oldOwnedSchemes = @()
$validOsSchemes = @('ssh', 'sftp', 'telnet', 'rdp', 'vnc')
if (Test-Path -LiteralPath $InstallDir) {
    $dirItem = Get-Item -LiteralPath $InstallDir -Force
    if (-not $dirItem.PSIsContainer) { Fail "$InstallDir is a file." }
    if (Test-Reparse $dirItem) { Fail "$InstallDir is a junction or symbolic link; refusing to replace it." }
    $mf = Join-Path $InstallDir $ManifestName
    if (Test-Path -LiteralPath $mf -PathType Leaf) {
        foreach ($l in (Get-Content -LiteralPath $mf)) {
            if ($l -like 'file=*') { $oldRels[$l.Substring(5).ToLowerInvariant()] = $true }
            elseif ($l -eq 'os_integration=1') { $oldOsIntegration = $true }
            elseif ($l -like 'scheme=*') {
                $sc = $l.Substring(7).Trim()
                if (($validOsSchemes -contains $sc) -and ($oldOwnedSchemes -notcontains $sc)) {
                    $oldOwnedSchemes += $sc
                }
            }
        }
        $oldRels[$ManifestName] = $true
    } else {
        foreach ($l in ($payload + 'uninstall.ps1', 'version.txt', 'arch.txt', 'README.txt', 'licenses\NekoTerm-LICENSE.txt', 'licenses\ConPTY-MIT-LICENSE.txt')) { $oldRels[$l.ToLowerInvariant()] = $true }
    }
    $extra = @()
    $entries = @(Get-ChildItem -LiteralPath $InstallDir -Recurse -Force)
    foreach ($e in $entries) {
        $rel = $e.FullName.Substring($InstallDir.Length + 1)
        if (Test-Reparse $e) { $extra += "$rel (junction or link)"; continue }
        if (-not $e.PSIsContainer -and -not $oldRels.ContainsKey($rel.ToLowerInvariant())) { $extra += $rel }
    }
    if ($extra.Count -gt 0) {
        Fail ("$InstallDir holds files this installer did not put there:`n  " + ($extra -join "`n  ") +
            "`nMove them away or pick another -InstallDir; nothing was changed.")
    }
    $upgrade = $entries.Count -gt 0
}

Say ("{0} NekoTerm {1} ({2}) -> {3}" -f $(if ($upgrade) { 'Upgrading' } else { 'Installing' }), $version, $pkgArch, $InstallDir)
foreach ($r in $rels) { Say "  copy $r" }
Say "  write $ManifestName"
if ($upgrade) {
    $newSet = @($rels | ForEach-Object { $_.ToLowerInvariant() })
    foreach ($g in @($oldRels.Keys | Where-Object { $_ -ne $ManifestName -and $newSet -notcontains $_ })) {
        Say "  old file not in this version, dropped by the swap: $g"
    }
}

$osSchemes = @(
    @{ Name = 'ssh';    ProgId = 'NekoTerm.URL.ssh';    Desc = 'URL:SSH Protocol' },
    @{ Name = 'sftp';   ProgId = 'NekoTerm.URL.sftp';   Desc = 'URL:SFTP Protocol' },
    @{ Name = 'telnet'; ProgId = 'NekoTerm.URL.telnet'; Desc = 'URL:Telnet Protocol' },
    @{ Name = 'rdp';    ProgId = 'NekoTerm.URL.rdp';    Desc = 'URL:RDP Protocol' },
    @{ Name = 'vnc';    ProgId = 'NekoTerm.URL.vnc';    Desc = 'URL:VNC Protocol' }
)
$manageOs = (-not $NoRegistry) -and (-not $NoOsIntegration)
$ownedSchemes = @()
if ($manageOs) {
    foreach ($sc in $osSchemes) {
        $exists = Test-HkcuKey "Software\Classes\$($sc.Name)"
        $existingCmd = [string](Get-HkcuDefault "Software\Classes\$($sc.Name)\shell\open\command")
        if (-not $exists -or (Test-CommandIsNekoTerm $existingCmd)) {
            $ownedSchemes += $sc.Name
        }
    }
}
$manifestOsIntegration = if ($manageOs) { $true } else { $oldOsIntegration }
$manifestSchemes = if ($manageOs) { $ownedSchemes } else { $oldOwnedSchemes }

function Format-ManifestLines([string[]]$Schemes, [bool]$IncludeOs) {
    $out = @('NekoTerm-install-manifest 1', "version=$version", "arch=$pkgArch")
    foreach ($r in $rels) { $out += "file=$r" }
    $out += "file=$ManifestName"
    if ($IncludeOs) {
        $out += 'os_integration=1'
        foreach ($sc in $Schemes) { $out += "scheme=$sc" }
    }
    return $out
}

$sizeKb = 0
if (-not $DryRun) {
    $id = [guid]::NewGuid().ToString('N').Substring(0, 8)
    $stage = "$InstallDir.new-$id"
    $aside = "$InstallDir.old-$id"
    $parent = [System.IO.Path]::GetDirectoryName($InstallDir)
    $swapped = $false
    $rollbackFailed = $false
    try {
        New-Item -ItemType Directory -Force -Path $parent | Out-Null
        New-Item -ItemType Directory -Path (Join-Path $stage 'licenses') | Out-Null
        # 1. Stage and verify. Nothing in the real install folder has changed yet.
        $bytes = 0
        foreach ($r in $rels) {
            $from = Join-Path $src $r
            $to = Join-Path $stage $r
            Copy-Item -LiteralPath $from -Destination $to
            $h1 = (Get-FileHash -LiteralPath $from -Algorithm SHA256).Hash
            $h2 = (Get-FileHash -LiteralPath $to -Algorithm SHA256).Hash
            if ($h1 -ne $h2) { throw "copy of $r does not match the package (SHA-256 differs)" }
            $bytes += (Get-Item -LiteralPath $to).Length
        }
        $lines = Format-ManifestLines $manifestSchemes $manifestOsIntegration
        [System.IO.File]::WriteAllLines((Join-Path $stage $ManifestName), [string[]]$lines, (New-Object System.Text.UTF8Encoding($false)))
        $sizeKb = [int][math]::Ceiling(($bytes + 1024) / 1024)

        # 2. Swap: old aside, new into place; put the old one back if the second step fails.
        if (Test-Path -LiteralPath $InstallDir) { [System.IO.Directory]::Move($InstallDir, $aside) }
        try {
            [System.IO.Directory]::Move($stage, $InstallDir)
        } catch {
            if (Test-Path -LiteralPath $aside) {
                try { [System.IO.Directory]::Move($aside, $InstallDir) }
                catch { $rollbackFailed = $true; Write-Warning "could not put the old install back" }
            }
            throw
        }
        $swapped = $true
    } catch {
        if ($rollbackFailed) {
            Write-Host "NekoTerm install: failed ($($_.Exception.Message)) and the previous install could NOT be put back. It is in $aside; the next run of install.ps1 restores it, or rename it to $InstallDir." -ForegroundColor Red
        } elseif ((Test-Path -LiteralPath $aside) -and -not (Test-Path -LiteralPath $InstallDir)) {
            Write-Host "NekoTerm install: failed ($($_.Exception.Message)); $InstallDir is missing and the previous install is in $aside. The next run of install.ps1 restores it." -ForegroundColor Red
        } else {
            Write-Host "NekoTerm install: failed, the previous install (if any) is unchanged: $($_.Exception.Message)" -ForegroundColor Red
        }
        exit 1
    } finally {
        if (-not $swapped -and (Test-Path -LiteralPath $stage)) { Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue }
    }
    if (Test-Path -LiteralPath $aside) {
        try { Remove-Item -LiteralPath $aside -Recurse -Force }
        catch { Write-Warning "the new version is installed, but the old one could not be fully deleted: $aside (the next run removes it)" }
    }
}

if (-not $NoShortcut) {
    $lnk = Join-Path $StartMenuDir 'NekoTerm.lnk'
    Say "  shortcut $lnk"
    if (-not $DryRun) {
        New-Item -ItemType Directory -Force -Path $StartMenuDir | Out-Null
        $sh = New-Object -ComObject WScript.Shell
        $s = $sh.CreateShortcut($lnk)
        $s.TargetPath = $exePath
        $s.WorkingDirectory = [Environment]::GetFolderPath('UserProfile')
        $s.Description = 'NekoTerm terminal and SSH client'
        $s.IconLocation = "$exePath,0"
        $s.Save()
        [void][System.Runtime.InteropServices.Marshal]::ReleaseComObject($s)
        [void][System.Runtime.InteropServices.Marshal]::ReleaseComObject($sh)
    }
}

if (-not $NoRegistry) {
    $key = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\NekoTerm'
    Say "  registry $key"
    if (-not $DryRun) {
        New-Item -Path $key -Force | Out-Null
        $uninstPath = Join-Path $InstallDir 'uninstall.ps1'
        $base = 'powershell.exe -NoProfile -ExecutionPolicy Bypass -File "' + $uninstPath + '"'
        $vals = @{
            DisplayName = 'NekoTerm'; DisplayVersion = $version; Publisher = 'NekoTerm'
            InstallLocation = $InstallDir; DisplayIcon = $exePath
            UninstallString = $base + ' -FromUninstallEntry'
            QuietUninstallString = $base + ' -Quiet'
            InstallDate = (Get-Date -Format 'yyyyMMdd')
        }
        foreach ($k in $vals.Keys) { New-ItemProperty -Path $key -Name $k -Value $vals[$k] -PropertyType String -Force | Out-Null }
        New-ItemProperty -Path $key -Name NoModify -Value 1 -PropertyType DWord -Force | Out-Null
        New-ItemProperty -Path $key -Name NoRepair -Value 1 -PropertyType DWord -Force | Out-Null
        New-ItemProperty -Path $key -Name EstimatedSize -Value $sizeKb -PropertyType DWord -Force | Out-Null
    }
    if (-not $NoOsIntegration) {
        $iconVal = "`"$exePath`",0"
        $urlCmd = "`"$exePath`" -- `"%1`""
        Say '  registry HKCU:\Software\Classes\NekoTerm.URL.* + Capabilities + Explorer context menu'
        if (-not $DryRun) {
            $succeededSchemes = @()
            foreach ($sc in $osSchemes) {
                $pBase = "Software\Classes\$($sc.ProgId)"
                try {
                    Set-HkcuStrings $pBase @{ '' = $sc.Desc; 'URL Protocol' = '' }
                    Set-HkcuStrings "$pBase\DefaultIcon" @{ '' = $iconVal }
                    Set-HkcuStrings "$pBase\shell\open\command" @{ '' = $urlCmd }
                } catch {
                    Write-Warning "OS integration ($($sc.ProgId)): $($_.Exception.Message)"
                }
                if ($ownedSchemes -contains $sc.Name) {
                    $sBase = "Software\Classes\$($sc.Name)"
                    try {
                        Set-HkcuStrings $sBase @{ '' = $sc.Desc; 'URL Protocol' = '' }
                        Set-HkcuStrings "$sBase\DefaultIcon" @{ '' = $iconVal }
                        Set-HkcuStrings "$sBase\shell\open\command" @{ '' = $urlCmd }
                        $succeededSchemes += $sc.Name
                    } catch {
                        Write-Warning "OS integration ($($sc.Name)): $($_.Exception.Message)"
                    }
                }
            }
            try {
                Set-HkcuStrings 'Software\NekoTerm\Capabilities' @{
                    ApplicationName        = 'NekoTerm'
                    ApplicationDescription = 'Native terminal and remote-access client'
                }
                $assocs = @{}
                foreach ($sc in $osSchemes) { $assocs[$sc.Name] = $sc.ProgId }
                Set-HkcuStrings 'Software\NekoTerm\Capabilities\URLAssociations' $assocs
                Set-HkcuStrings 'Software\RegisteredApplications' @{ NekoTerm = 'Software\NekoTerm\Capabilities' }

                Set-HkcuStrings 'Software\Classes\Directory\Background\shell\NekoTerm' @{
                    ''   = 'Open in NekoTerm here'
                    Icon = $iconVal
                }
                Set-HkcuStrings 'Software\Classes\Directory\Background\shell\NekoTerm\command' @{
                    '' = "`"$exePath`" --dir `"%V\.`""
                }
                Set-HkcuStrings 'Software\Classes\Directory\shell\NekoTerm' @{
                    ''   = 'Open in NekoTerm here'
                    Icon = $iconVal
                }
                Set-HkcuStrings 'Software\Classes\Directory\shell\NekoTerm\command' @{
                    '' = "`"$exePath`" --dir `"%1\.`""
                }
            } catch {
                Write-Warning "OS integration: $($_.Exception.Message)"
            }
            if (($succeededSchemes -join ',') -ne ($ownedSchemes -join ',')) {
                try {
                    $reconciledLines = Format-ManifestLines $succeededSchemes $true
                    [System.IO.File]::WriteAllLines((Join-Path $InstallDir $ManifestName), [string[]]$reconciledLines, (New-Object System.Text.UTF8Encoding($false)))
                } catch {
                    Write-Warning "could not update $ManifestName after partial OS integration failure: $($_.Exception.Message)"
                }
            }
        }
    }
}

Say "Done. Start NekoTerm from the Start Menu or run $exePath"
Say 'Your NekoTerm data folder was not touched.'
