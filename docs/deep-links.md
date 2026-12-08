# Deep links: registering NekoTerm as the `ssh://`, `sftp://`, `telnet://`, `rdp://`, and `vnc://` handler

What the application does with a link is described in [features/links-and-command-line.md](features/links-and-command-line.md). Registering the
application with the operating system is packaging work and is not done in code. This page records what is needed.

## Linux

`assets/nekoterm-url-handler.desktop` declares `MimeType=x-scheme-handler/ssh;x-scheme-handler/sftp;x-scheme-handler/telnet;` and
`Exec=nekoterm %u` (one URL per launch). A package installs it under `/usr/share/applications/`. For one user:
copy it to `~/.local/share/applications/`, refresh that folder's desktop database, then run
`xdg-mime default nekoterm-url-handler.desktop x-scheme-handler/ssh x-scheme-handler/sftp x-scheme-handler/telnet`. No script or test in this
repository does this: it changes the user's desktop settings.

## Windows

Per user, no administrator rights needed. Both `crates/nekoterm-setup` (`src/os_reg.rs`) and
`packaging/windows/install.ps1` / `uninstall.ps1` register NekoTerm under `HKEY_CURRENT_USER`:

- **ProgIds** for `ssh`, `sftp`, `telnet`, `rdp`, and `vnc`:
  - `HKCU\Software\Classes\NekoTerm.URL.<scheme>` (`(Default)` = `"URL:SSH Protocol"`, etc.; `URL Protocol` = `""`)
  - `HKCU\Software\Classes\NekoTerm.URL.<scheme>\DefaultIcon` (`(Default)` = `"\"<exe>\",0"`)
  - `HKCU\Software\Classes\NekoTerm.URL.<scheme>\shell\open\command` (`(Default)` = `"\"<exe>\" -- \"%1\""`)
- **Capabilities & Default Apps registration**:
  - `HKCU\Software\NekoTerm\Capabilities` (`ApplicationName`, `ApplicationDescription`)
  - `HKCU\Software\NekoTerm\Capabilities\URLAssociations` (`ssh`, `sftp`, `telnet`, `rdp`, `vnc` -> `NekoTerm.URL.<scheme>`)
  - `HKCU\Software\RegisteredApplications` value `NekoTerm` = `"Software\NekoTerm\Capabilities"`
- **Direct scheme keys** (`HKCU\Software\Classes\<scheme>`): written ONLY when `<scheme>` does not already exist or its `shell\open\command` already points to `nekoterm.exe` (never clobbering another user-configured handler such as PuTTY, Windows Terminal, or `mstsc.exe`). Claimed schemes are recorded as `scheme=<scheme>` lines in `install-manifest.txt` (`os_integration=1`); uninstall deletes only direct scheme keys owned by NekoTerm that still point to this install's executable, while always removing `NekoTerm.URL.*`, `Software\NekoTerm\Capabilities`, `RegisteredApplications\NekoTerm`, and the Explorer entries.
- **Windows Explorer "Open in NekoTerm here"**:
  - `HKCU\Software\Classes\Directory\Background\shell\NekoTerm` (`(Default)` = `"Open in NekoTerm here"`, `Icon` = `"\"<exe>\",0"`) with `command` = `"\"<exe>\" --dir \"%V\\.\""`
  - `HKCU\Software\Classes\Directory\shell\NekoTerm` (`(Default)` = `"Open in NekoTerm here"`, `Icon` = `"\"<exe>\",0"`) with `command` = `"\"<exe>\" --dir \"%1\\.\""`
  - Passing `"%V\\."` / `"%1\\."` avoids the Windows Explorer trailing-backslash quote escape bug on drive roots (`C:\\.`) while keeping normal folder paths clean (`C:\My Folder\.`); `nekoterm` normalizes trailing `/.` and `\.` components in `deep_link::check_dir_path`.
- **Isolation**: `nekoterm-setup` skips global HKCU OS integration when `/regkey=<name>` is non-default or `/no-os-integration` is passed; `install.ps1` skips it under `-NoRegistry` or `-NoOsIntegration`.

The release executable is a GUI-subsystem program: `--help` and `--version` print nothing to a console unless the
installer or the user starts it with a console attached; the link and `--dir` forms need no output. The command line is passed as
one argument (`%1`); a link that contains `"` is a refused link, as on every platform. The hand-over to a running window
is the single-instance channel (`single_instance/windows.rs`, unchanged).

## macOS

`packaging/macos/Info.plist.in` declares the `ssh`, `sftp`, `telnet`, `rdp` and `vnc` URL schemes in the bundle's `Info.plist`:

```xml
<key>CFBundleURLTypes</key>
<array>
  <dict>
    <key>CFBundleURLName</key><string>SSH, SFTP, telnet, RDP and VNC links</string>
    <key>CFBundleURLSchemes</key>
    <array><string>ssh</string><string>sftp</string><string>telnet</string><string>rdp</string><string>vnc</string></array>
  </dict>
</array>
```

macOS does not pass a link as an argument: it sends an Apple Event (`kAEGetURL`) to the running application, or starts it
and then sends it. `main.rs` wires `Application::on_open_urls` through a bounded `OpenUrlBatch` channel into
`Root::on_open_urls` (`root/external.rs`), which parses each URL with `deep_link::parse_url`, routes valid links
through the same `ExternalQueue` and confirmation dialog (Cancel default, quiet-period gate, matching bookmark choice)
as the command line, and surfaces warning toasts for refused or burst-dropped URLs without echoing untrusted text.
The user chooses the default handler per scheme (there is no `xdg-mime`; the bundle only declares that it can).

## Not covered yet

Running a command from the command line.
