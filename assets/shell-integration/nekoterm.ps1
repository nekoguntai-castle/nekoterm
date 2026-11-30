# NekoTerm shell integration for PowerShell (opt-in: nothing is added to your shell unless you source this).
#
#   . 'C:\path\to\nekoterm.ps1'          # put this at the END of your $PROFILE
#
# If $PROFILE does not exist yet, create it first:  New-Item -Force $PROFILE
# Windows PowerShell 5.1 blocks profile scripts by default (execution policy); to allow your own
# scripts:  Set-ExecutionPolicy -Scope CurrentUser RemoteSigned
#
# Works in Windows PowerShell 5.1 and PowerShell 7 (pwsh). It sends two things the terminal already
# understands, and nothing else:
#   OSC 7    the current directory, as file://host/path (shown in the window title)
#   OSC 133  prompt marks: A prompt starts, B command line starts, C output starts, D command ended
#            with its exit status (so the terminal can jump between prompts and copy an output)
#            A nested prompt (a breakpoint, Wait-Debugger) sends no marks: the outer command still runs.
#
# PowerShell keeps its location apart from the process directory (Set-Location does not change it),
# so the operating system cannot say where a PowerShell pane is; this is how the title learns it.
#
# How it hooks in: it wraps the `prompt` function that exists when this file runs, so your own prompt
# (and prompt tools such as oh-my-posh or starship, if they are loaded BEFORE this line) keep working
# and still see the $? and $LASTEXITCODE of the last command. A tool that replaces `prompt` after this
# line removes the wrapper (no marks are sent then, and C is not sent either): keep this line last.
# Only a FileSystem location on a drive is reported; a UNC path (\host\share) is not sent (the
# terminal refuses network paths), and neither is any other provider (Registry, Env, ...).
# $LASTEXITCODE and [Environment]::CurrentDirectory are left alone.
#
# It does nothing unless TERM_PROGRAM is NekoTerm (NekoTerm sets it) or NEKOTERM_SHELL_INTEGRATION is
# set, and only once per session. The whole file is one `if`, so pasting it into the middle of a
# profile never ends the profile early.

if (($env:TERM_PROGRAM -eq 'NekoTerm' -or $env:NEKOTERM_SHELL_INTEGRATION) -and
    -not (Get-Variable -Name __nekoterm_integrated -Scope Global -ErrorAction SilentlyContinue)) {

$global:__nekoterm_integrated = $true
$global:__nekoterm_started = $false   # a prompt has been drawn: the next one reports a finished command
$global:__nekoterm_prompted = $false  # our prompt ran and no command line was read since (C may follow)
$global:__nekoterm_lastcode = Get-Variable -Name LASTEXITCODE -Scope Global -ValueOnly -ErrorAction SilentlyContinue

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
# The host is [Environment]::MachineName: on Windows the NetBIOS name, which is what the terminal
# compares with (COMPUTERNAME, case-insensitively) to tell this machine from a remote one.
function global:__nekoterm_osc7 {
    $loc = Get-Location
    if ($loc.Provider.Name -ne 'FileSystem') { return '' }
    $p = $loc.ProviderPath
    $ord = [System.StringComparison]::Ordinal
    if ([string]::IsNullOrEmpty($p) -or $p.StartsWith('\', $ord) -or $p.StartsWith('//', $ord)) { return '' }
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
    if ($NestedPromptLevel -gt 0) {
        # A nested prompt (a breakpoint, Wait-Debugger, $Host.EnterNestedPrompt()): the outer
        # command is still running. No marks, so the terminal does not take this for the shell
        # waiting at its prompt (closing the pane then asks), and no C for what is typed here.
        $global:__nekoterm_prompted = $false
        if ($null -ne $ntLast) { $global:LASTEXITCODE = $ntLast }
        $text = $null
        if ($null -ne $global:__nekoterm_orig_prompt) { $text = "$(& $global:__nekoterm_orig_prompt)" }
        if ([string]::IsNullOrEmpty($text)) {
            $text = "PS $($ExecutionContext.SessionState.Path.CurrentLocation)$('>' * ($NestedPromptLevel + 1)) "
        }
        return $text
    }
    $ntOut = ''
    if ($global:__nekoterm_started) {
        # Success is $?. A failure is the native exit code only when $LASTEXITCODE changed since the
        # previous prompt (a native program ran); a failed cmdlet is 1.
        $code = 0
        if (-not $ntOk) {
            $code = 1
            if ($ntLast -is [int] -and $ntLast -ne 0 -and $ntLast -ne $global:__nekoterm_lastcode) { $code = $ntLast }
        }
        $ntOut = "$e]133;D;$code$bel"
    }
    $global:__nekoterm_lastcode = $ntLast
    $global:__nekoterm_started = $true
    $global:__nekoterm_prompted = $true
    [Console]::Out.Write($ntOut + (__nekoterm_osc7) + "$e]133;A$bel")
    $text = $null
    # Give the user's prompt the status it would have seen without us.
    if ($null -ne $ntLast) { $global:LASTEXITCODE = $ntLast }
    if (-not $ntOk) { Write-Error 'failure' -ErrorAction Ignore }
    if ($null -ne $global:__nekoterm_orig_prompt) { $text = & $global:__nekoterm_orig_prompt }
    if ($null -ne $ntLast) { $global:LASTEXITCODE = $ntLast }
    $text = "$text"
    if ([string]::IsNullOrEmpty($text)) {
        $text = "PS $($ExecutionContext.SessionState.Path.CurrentLocation)$('>' * ($NestedPromptLevel + 1)) "
    }
    "$text$e]133;B$bel"
}

# C: sent when a command line is accepted (before the command runs), by wrapping PSReadLine's
# PSConsoleHostReadLine, and only when our prompt drew the line (so a prompt that replaced ours, or a
# second read without a prompt, gets no C). Without PSReadLine or after it is re-imported there is
# no C, and the marks stay consistent: D is sent for every prompt after the first.
if (Test-Path Function:\PSConsoleHostReadLine) {
    $global:__nekoterm_orig_readline = ${function:PSConsoleHostReadLine}
    function global:PSConsoleHostReadLine {
        $line = & $global:__nekoterm_orig_readline
        if ($global:__nekoterm_prompted) {
            $global:__nekoterm_prompted = $false
            if (-not [string]::IsNullOrWhiteSpace($line)) {
                [Console]::Out.Write("$([char]27)]133;C$([char]7)")
            }
        }
        $line
    }
}

}
