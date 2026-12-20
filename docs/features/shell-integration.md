# Shell integration

Back to the [README](../../README.md).

What a shell tells the terminal about itself, through escape sequences programs already send. **Nothing is injected into your
shell**: it is off until you add a few lines to your shell's start-up file, and NekoTerm never edits that file.
A local shell that sends no prompt marks gets a one-time hint (a one-line toast, "Jump between commands: set up shell integration.", with **Set up**, which opens "Set up shell integration...") within about 30 seconds of becoming the active pane (two checks 10 seconds apart must find it without marks); The checks count only while the window is the active one, no dialog is open and the settings are loaded. The toast stays 30 seconds unless dismissed; it goes away at once when a dialog opens, so it never covers one. It is shown once, never again (`ui.shell_integration_hint_shown`), and never in a temporary profile. A window stops checking after 10 minutes, as soon as any local shell in it has sent a prompt mark, or when the default shell is not one the setup covers (bash, zsh, fish, PowerShell). The end-to-end scripts turn it off with `NEKOTERM_NO_SHELL_HINT=1`.

* **Working directory per pane.** **Terminal output never chooses a directory NekoTerm acts on.** What a program prints (OSC 7
  `file://host/path`, OSC 9;9 a plain path) is only ever *shown*; where a new tab or split starts comes only from the operating system.
  * *Where a new tab or split starts* (Settings, Shell, "New tab and split open in the pane's working directory"; on by default;
    the stored key is `ui.shell_new_in_cwd`): the directory of the pane's foreground program (the shell at its prompt, or the
    program it started), read from the OS: the terminal's foreground process group (`/proc`) on Linux; on Windows the newest live
    program the shell started on the same console, with its current directory read from its PEB (details and limits in
    [windows-arm64.md](../windows-arm64.md), "Working directory and foreground program": a PowerShell pane (`powershell.exe`, `pwsh.exe`) gets no OS directory, because `Set-Location` does not change
    the process directory (its shell reports are shown instead; new tabs use the default directory); cmd and Git Bash are followed). **On macOS
    new tabs and splits start in the default directory** (listed in the tracker as remaining). Nothing
    that a program printed is used: `cat` of a file, an `ssh` session or a container shell cannot decide it. The directory is not
    looked up on disk by the interface (a dead network mount cannot freeze it): the spawn checks it with a time limit and falls
    back to the default directory when it is not a directory, when it does not answer, or when the shell cannot enter it.
  * *What the window title and the tab show* (`NekoTerm — <directory of the active pane>`; a local home is written `~`, a remote
    path as `host:path`; a tab is called by what it was opened as (the shell's short name, the bookmark or the address), not by the
    title a program sets, nor by the directory a shell reports (since the rc.4 on-screen pass), and
    the running program's own title follows it in dimmer text, for example "PowerShell · vim notes", see application-shell.md). For a local pane on Linux: while the shell is the foreground (it is at its prompt) the OS directory,
    whatever was reported, so `cd` shows even in a shell without the snippet; while another program is in the foreground (`ssh`,
    `tmux`, a container shell) the last report received since that program became the foreground, else that program's OS
    directory. A report cannot outlive the program that printed it. An SSH, telnet or serial pane, and a local pane on a platform
    without the OS source, show the last report as text only.
  * *Untrusted text.* Bounded (4 KiB path, 255-byte host), UTF-8 only, control and direction-changing characters removed, never run
    or expanded. Network-style paths (`\\host\share`, `//host/share`, `\\?\`, `\\.\`) are refused outright: on Windows even
    naming one to the OS opens a connection to that host. The type that holds a reported directory has no method that gives a
    filesystem path (a test enforces it).
* **Command marks.** From OSC 133 A (prompt starts), B (command line starts), C (output starts) and D (command ended, with its exit
  status). At most 2,000 marks per pane, tied to scrollback lines: they survive scrolling, go when the line leaves the scrollback,
  survive a resize (found again by logical line), and are forgotten on a reset (`ESC c`). The alternate screen (`vim`, `less`)
  neither creates nor moves marks, and shows none; a resize while one is shown forgets the marks. Marks out of order are ignored
  rather than guessed (rules in `nekoterm_core::shell_integration::marks`).
  * a thin mark in the left edge at each prompt line, red when that command's exit status was not 0;
  * **Scroll to the previous / next prompt** (default `Alt+Shift+PageUp` / `Alt+Shift+PageDown`; the view's top line is the
    reference, and after the last prompt "next" goes to the bottom). Why these chords: no other default uses them, the keybinding check
    that flags terminal-program chords does not flag them, and desktop environments leave them alone; `Ctrl+Shift+Up/Down` would
    be flagged (Ctrl with arrows moves by words in shells);
  * **Copy the output of the last command** (command palette, no default chord): between the last C and D, at most 1 MiB.
* **Setting it up.** Palette or Settings, "Set up shell integration...": the snippet for bash, zsh, fish and PowerShell with a Copy button. The
  files are `assets/shell-integration/nekoterm.bash`, `.zsh`, `.fish` and `.ps1`; source one at the end of your rc file (`source
  /path/to/nekoterm.bash`) on the machine whose shell it is. **On a server** the file is not there: open Settings, Shell, "Set up shell integration...", use Copy on the snippet, save it on the server (for example as `~/.nekoterm.bash`), add `source ~/.nekoterm.bash` to the server's `~/.bashrc` (or the zsh, fish equivalent), then reconnect. NekoTerm never edits files on a server. They send OSC 7 and OSC 133 only, once per shell, and only in an interactive shell. Over SSH the remote
  shell needs them too (the remote host name in OSC 7 is what makes the path remote). The bash file adds one entry first and one last in `PROMPT_COMMAND` (string or array), so prompt tools that rebuild `PS1` keep their marks; it works under `set -u` and is tested under a real interactive bash by `scripts/test-shell-snippets.sh`. fish 4.0 and newer send both themselves, so
  the fish file does nothing there. The zsh and fish files were written without a zsh or fish to run them: **unverified**.
* **Limits.** A program can send its directory as often as it likes: the window title is rebuilt at most four times a second per
  pane, and the last report is always delivered. The window title follows the active pane only; panes in other tabs keep their state and
  are read when their tab is shown. A mark sent inside a synchronized update (mode 2026) ends the update early, is placed, and the
  update begins again, so it lands on its own row. Rows moved down inside the screen (insert line `CSI L`, reverse index at the
  top of the screen) keep the line numbers they had, so a mark can then name the row the text left (a known limit; scrolling and
  resizing are followed). Over a pane started without the snippet there are no marks at all, only the directory. Not in this version: selecting a command's output with a click, a sticky prompt line, command
  duration badges, and any automatic injection.
* Code: `nekoterm_core::shell_integration` (parsing, the byte scanner, the mark state machine), `crates/nekoterm/src/shell_state.rs`
  (marks on the grid), `shell_ui.rs` (titles, setting, dialog), `scripts/e2e-shell-integration.sh`.
* **PowerShell** (`assets/shell-integration/nekoterm.ps1`, Windows PowerShell 5.1 and PowerShell 7). Add `. 'C:\path\to\nekoterm.ps1'` as the last line of `$PROFILE`. It wraps the `prompt` function that exists when it runs, so your own prompt (or oh-my-posh / starship loaded before it) still works and still sees the right `$?` and `$LASTEXITCODE`; a tool that replaces `prompt` afterwards removes the wrapper. It sends OSC 7 (`file://HOST/C:/dir`, bytes percent-encoded like the bash snippet, the drive colon kept) and OSC 133 A, B, C and D (D from `$?` first; a failure reports `$LASTEXITCODE` only when it changed since the previous prompt, else 1). C is sent from PSReadLine's `PSConsoleHostReadLine`, and only for a line the snippet's prompt drew; without PSReadLine, or after a tool replaced `prompt`, there is no C and D still follows every prompt. The host in OSC 7 is `[Environment]::MachineName`, the NetBIOS name the app compares with (`COMPUTERNAME`, case-insensitive). The file is one `if`, with no top-level `return`. Windows PowerShell 5.1 may need `Set-ExecutionPolicy -Scope CurrentUser RemoteSigned` and `New-Item -Force $PROFILE` first (the setup dialog says so). It does nothing unless `TERM_PROGRAM=NekoTerm` (NekoTerm sets it) or `NEKOTERM_SHELL_INTEGRATION` is set, and only once. A UNC location (`\host\share`) and non-FileSystem providers (Registry, Env) send no OSC 7, because the app refuses network paths. `[Environment]::CurrentDirectory` is deliberately not synced: it would change how .NET resolves relative paths in the user's own scripts. **What it gives:** the window title and tab name follow `Set-Location`. **What it does not give:** new tabs and splits still start in the default directory, because a reported directory is display only (see the rule above) and the OS source ignores PowerShell. Tested by `crates/nekoterm-core/tests/pwsh_snippet.rs` (real `powershell.exe` and `pwsh`, output fed to the app's scanner) and `scripts/test-shell-snippets.sh`.
