# Deep links: registering NekoTerm as the `ssh://`, `telnet://`, `rdp://`, and `vnc://` handler

What the application does with a link is described in [features/links-and-command-line.md](features/links-and-command-line.md). Registering the
application with the operating system is packaging work and is not done in code. This page records what is needed.

## Linux

`assets/nekoterm-url-handler.desktop` declares `MimeType=x-scheme-handler/ssh;x-scheme-handler/telnet;` and
`Exec=nekoterm %u` (one URL per launch). A package installs it under `/usr/share/applications/`. For one user:
copy it to `~/.local/share/applications/`, refresh that folder's desktop database, then run
`xdg-mime default nekoterm-url-handler.desktop x-scheme-handler/ssh x-scheme-handler/telnet`. No script or test in this
repository does this: it changes the user's desktop settings.

## Windows (not implemented)

Per user, no administrator rights needed (the per-user installer in `packaging/windows/` is the place):

```
HKCU\Software\Classes\ssh
    (Default)        = "URL:SSH Protocol"
    URL Protocol     = ""
HKCU\Software\Classes\ssh\shell\open\command
    (Default)        = "\"C:\Path\To\nekoterm.exe\" \"%1\""
```

and the same under `telnet`. Windows 10 and later also want the application listed under
`HKCU\Software\RegisteredApplications` with a `Capabilities` key (`URLAssociations`: `ssh` and `telnet` pointing at a
ProgId), because the default-apps page only offers registered applications and the user picks the default there.
The release executable is a GUI-subsystem program: `--help` and `--version` print nothing to a console unless the
installer or the user starts it with a console attached; the link form needs no output. The command line is passed as
one argument (`%1`); a link that contains `"` is a refused link, as on every platform. The hand-over to a running window
is the single-instance channel (`single_instance/windows.rs`, unchanged).

## macOS

`packaging/macos/Info.plist.in` declares the `ssh` and `telnet` URL schemes in the bundle's `Info.plist`:

```xml
<key>CFBundleURLTypes</key>
<array>
  <dict>
    <key>CFBundleURLName</key><string>SSH and telnet links</string>
    <key>CFBundleURLSchemes</key>
    <array><string>ssh</string><string>telnet</string></array>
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

`sftp://`; opening a local shell in a directory; running a command from the command line.
