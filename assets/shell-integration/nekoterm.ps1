# NekoTerm shell integration for PowerShell (opt-in: nothing is added to your shell unless you source this).
#
#   . 'C:\path\to\nekoterm.ps1'          # put this at the END of your $PROFILE
#
# Works in Windows PowerShell 5.1 and PowerShell 7 (pwsh). It sends two things the terminal already
# understands, and nothing else:
#   OSC 7    the current directory, as file://host/path (shown in the window title)
#   OSC 133  prompt marks: A prompt starts, B command line starts, C output starts, D command ended
#            with its exit status (so the terminal can jump between prompts and copy an output)
#
# PowerShell keeps its location apart from the process directory (Set-Location does not change it),
# so the operating system cannot say where a PowerShell pane is; this is how the title learns it.
#
# How it hooks in: it wraps the `prompt` function that exists when this file runs, so your own prompt
# (and prompt tools such as oh-my-posh or starship, if they are loaded BEFORE this line) keep working
# and still see the $? and $LASTEXITCODE of the last command. A tool that replaces `prompt` after this
# line removes the wrapper: keep this line last. Only a FileSystem location on a drive is reported;
# a UNC path (\host\share) is not sent (the terminal refuses network paths), and neither is any other
# provider (Registry, Env, ...). $LASTEXITCODE and [Environment]::CurrentDirectory are left alone.
#
# It does nothing unless TERM_PROGRAM is NekoTerm (NekoTerm sets it) or NEKOTERM_SHELL_INTEGRATION is
# set, and only once per session.

if ($env:TERM_PROGRAM -ne 'NekoTerm' -and -not $env:NEKOTERM_SHELL_INTEGRATION) { return }
if (Get-Variable -Name __nekoterm_integrated -Scope Global -ErrorAction SilentlyContinue) { return }
$global:__nekoterm_integrated = $true
$global:__nekoterm_started = $false   # a prompt has been drawn: the next one reports a finished command
$global:__nekoterm_ran = $false       # a command line was accepted since that prompt
$global:__nekoterm_haveC = $false     # the C mark is sent by the line reader, so D waits for it

# Percent-encode a path byte by byte (everything but letters, digits and / . _ ~ -), the same as the
# bash snippet. A drive letter keeps its colon: C:\a b -> /C:/a%20b
function global:__nekoterm_urlencode([string]$Path) {
    $sb = New-Object System.Text.StringBuilder
    foreach ($b in [System.Text.Encoding]::UTF8.GetBytes($Path)) {
        if (($b -ge 48 -and $b -le 57) -or ($b -ge 65 -and $b -le 90) -or ($b -ge 97 -and $b -le 122) -or
            $b -eq 47 -or $b -eq 46 -or $b -eq 95 -or $b -eq 126 -or $b -eq 45) {
            [void]$sb.Append([char]$b)
        } else {
            [void]$sb.Append('%').Append($b.ToString('X2'))
        }
    }
    $sb.ToString() -replace '^/([A-Za-z])%3A', '/$1:'
}

# The OSC 7 sequence for the current location, or '' when it is not a plain local directory.
function global:__nekoterm_osc7 {
    $loc = Get-Location
    if ($loc.Provider.Name -ne 'FileSystem') { return '' }
    $p = $loc.ProviderPath
    if ([string]::IsNullOrEmpty($p) -or $p.StartsWith('\') -or $p.StartsWith('//')) { return '' }
    $p = $p.Replace('\', '/')
    if ($p -match '^[A-Za-z]:') { $p = '/' + $p }
    $e = [char]27
    "$e]7;file://$([Environment]::MachineName)$(__nekoterm_urlencode $p)$([char]7)"
}

# The prompt that was there before (a script block), or PowerShell's own default.
$global:__nekoterm_orig_prompt = $null
if (Test-Path Function:\prompt) { $global:__nekoterm_orig_prompt = ${function:prompt} }

function global:prompt {
    # $? and $LASTEXITCODE first: every other statement overwrites them.
    $ntOk = $?
    $ntLast = Get-Variable -Name LASTEXITCODE -Scope Global -ValueOnly -ErrorAction SilentlyContinue
    $e = [char]27; $bel = [char]7
    $ntOut = ''
    if ($global:__nekoterm_started -and ($global:__nekoterm_ran -or -not $global:__nekoterm_haveC)) {
        $code = 0
        if (-not $ntOk) { $code = 1; if ($ntLast -is [int] -and $ntLast -ne 0) { $code = $ntLast } }
        $ntOut = "$e]133;D;$code$bel"
    }
    $global:__nekoterm_ran = $false
    $global:__nekoterm_started = $true
    [Console]::Out.Write($ntOut + (__nekoterm_osc7) + "$e]133;A$bel")
    # Give the user's prompt the status it would have seen without us.
    if ($null -ne $ntLast) { $global:LASTEXITCODE = $ntLast }
    if (-not $ntOk) { Write-Error 'failure' -ErrorAction Ignore }
    if ($null -ne $global:__nekoterm_orig_prompt) {
        $text = & $global:__nekoterm_orig_prompt
    } else {
        $text = "PS $($ExecutionContext.SessionState.Path.CurrentLocation)$('>' * ($NestedPromptLevel + 1)) "
    }
    if ($null -ne $ntLast) { $global:LASTEXITCODE = $ntLast }
    "$text$e]133;B$bel"
}

# C: sent when a command line is accepted (before the command runs). The line reader is PSReadLine's
# PSConsoleHostReadLine; without it (a host with no PSReadLine) D is sent for every prompt instead.
if (Test-Path Function:\PSConsoleHostReadLine) {
    $global:__nekoterm_orig_readline = ${function:PSConsoleHostReadLine}
    $global:__nekoterm_haveC = $true
    function global:PSConsoleHostReadLine {
        $line = & $global:__nekoterm_orig_readline
        if (-not [string]::IsNullOrWhiteSpace($line)) {
            $global:__nekoterm_ran = $true
            [Console]::Out.Write("$([char]27)]133;C$([char]7)")
        }
        $line
    }
}
