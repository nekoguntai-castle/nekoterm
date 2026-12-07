<p align="center"><img src="docs/img/nekoterm-logo.svg" alt="NekoTerm logo" width="128"></p>

# NekoTerm

NekoTerm is a from-scratch, performance-first, fully native terminal and remote-access client written in Rust. There is
no webview and no Electron: the UI is [gpui](https://crates.io/crates/gpui) (GPU rendered), terminal emulation is
[alacritty_terminal](https://crates.io/crates/alacritty_terminal), and the PTY, SSH, SFTP, stream, and remote-desktop
engines live in UI-agnostic Rust crates (`nekoterm-core`, `nekoterm-store`).

**Status:** `v0.1.0` — first official release, covering all six roadmap waves with signed GitHub Releases packages for
Windows (`arm64`, `x64`), Linux (`x64`, `arm64`), and macOS (`arm64`, `x64` preview). See
[docs/TRACKER.md](docs/TRACKER.md) for live engineering state and [docs/ROADMAP.md](docs/ROADMAP.md) for planned
`v0.1.1`, `v0.2.0`, and `v0.3.0+` milestones.

<p align="center">
  <img src="docs/img/screenshot-workspace.png" alt="NekoTerm workspace with split panes and docked Files view" width="900">
</p>
<p align="center">
  <img src="docs/img/screenshot-settings.png" alt="NekoTerm Settings with live theme preview" width="900">
</p>

| Platform | State |
| --- | --- |
| Windows ARM64 | primary shipping target; native builds, per-user installer (`Setup`), single-file portable exe, and `.zip` verified on the Windows ARM64 test machine |
| Windows x64 | built in CI and smoke-tested under emulation; same installer, portable exe, and `.zip` packages |
| Linux x86_64 | main development platform; all features, unit tests, and end-to-end suites run here; per-user `.tar.gz` packages built in release CI |
| Linux arm64 | per-user `.tar.gz` packages built and verified in release CI (no automated test/E2E runner yet) |
| macOS arm64 / x64 | `.dmg` packages and Metal builds produced in release CI (`Cmd` keybindings, `libproc` CWD, deep links, in-app `.dmg` updater); not yet verified on Apple hardware |

## Features

- **Terminal**: local shells on a PTY (Unix) and ConPTY (Windows, bundled Microsoft ConPTY components with kernel32
  fallback), 16/256/truecolor, CJK and combining characters, configurable font ligatures, Kitty keyboard protocol
  (`CSI u`), inline graphics (Kitty graphics, Sixel, iTerm2), OSC 133 semantic command marks (clickable output blocks,
  sticky prompt line, duration badges, prompt jump), asciinema `.cast` recording and export, scrollback regex search,
  per-pane font zoom (`Ctrl+=`/`Ctrl+-`/`Ctrl+0`), clickable OSC 8 and wrapped plain URLs (`Ctrl/Cmd+Click`),
  write-only-by-default OSC 52 clipboard, OSC 9/777/99 notifications, keyword highlight and trigger rules, and
  `.itermcolors` import with a live-preview custom theme editor.
- **SSH & remote access**: post-quantum key exchange (`mlkem768x25519-sha256`, `sntrup761x25519-sha512`), password,
  public key, agent (`SSH_AUTH_SOCK`, Windows OpenSSH named pipe, Pageant) and keyboard-interactive auth; SSH
  connection sharing (multiplexing) across split panes and Files views; opt-in agent forwarding and
  [X11 forwarding](docs/features/x11-forwarding.md) with host-key-bound consent; live port-forwarding Tunnels manager
  (local, remote, dynamic); jump hosts, SOCKS5/HTTP proxies and ProxyCommand; `known_hosts` viewer/manager;
  `~/.ssh/config` host discovery and import; built-in SSH keygen and `ssh-copy-id`; opt-in remote resource monitor bar;
  Docker and Kubernetes container shell discovery; Telnet (with login automation) and Serial tabs, plus
  [session logging](docs/features/telnet-serial-logging.md); native pure-Rust RDP (TLS-only) and VNC panes.
- **Files & transfers**: dockable dual-pane [Files / SFTP browser](docs/features/sftp-files.md) (This computer, Server,
  History) with per-terminal remote place memory and optional "Follow terminal folder", directory compare and 5-preset
  sync, cross-restart SFTP resume ledger, edit-in-local-editor with auto-upload on save, `chmod`, pinned remote folders,
  drag-and-drop between local/remote/terminal panes, and in-band ZMODEM/XMODEM/YMODEM/trzsz file transfers.
- **Workspace & appearance**: dockable icon rail (left, right, top, bottom edge, or floating toolbar window),
  left/right/bottom docks and own-window views, tiled and floating/cascaded split panes with drag-to-rearrange drop
  zones, arrange presets and snap zones, custom title bar with tab strip (Windows 11 Snap Layouts support) or system
  title bar, customizable global toolbar with drag-and-drop editing and widgets, saved workspace layouts, multi-window
  with tab tear-off/re-attach, cross-tab/window broadcast typing, Quick Commands v2 (`{{placeholder}}` variables,
  folders, scoping), window transparency/backdrop effects (Acrylic/Mica), background images, unfocused pane dimming,
  and English/Japanese translations.
- **Security & sync**: destination-bound saved secrets in the OS keychain or an auto-locking encrypted vault (Argon2id +
  XChaCha20-Poly1305), Private tabs (no history, no saved secrets, session-only host-key trust), untrusted server text
  sanitization, local-first encrypted file sync (`nekoterm-sync-v1` with 3-way conflict preview and optional watch-folder
  auto-sync), and [minisign-verified updates](docs/features/updates.md).
- **Automation & extras**: opt-in provider-agnostic AI assistant panel (disabled by default, mandatory confirmation
  before running commands), read-only `nekoterm --mcp` stdio MCP server (zero secrets) and opt-in MCP client,
  `ssh://`, `telnet://`, `rdp://` and `vnc://` deep links (always confirmed first), one instance per profile, and local
  redacted diagnostic reports (`Report a problem`).

## Known limits in `v0.1.0`

- **Unsigned binaries**: Windows and macOS binaries are not yet code-signed/notarized (planned for `v0.2.0`), so
  Windows SmartScreen and macOS Gatekeeper warn on first launch. Verify downloads with their `.minisig` signature
  against [`packaging/minisign.pub`](packaging/minisign.pub) (key id `EA8BA53E8E3CAB99`).
- **RDP is TLS-only**: `CredSSP` / NLA (Network Level Authentication) is planned for `v0.2.0`, so Windows hosts that
  require NLA cannot be connected to yet.
- **Platform & hardware coverage**: Windows ARM64 (including live Windows Credential Manager round-trip and on-screen
  GUI checks) and Linux x86_64 are verified; macOS `.dmg` builds have not been verified on Apple hardware; live Linux
  Secret Service, macOS Keychain, CJK IME composition, and physical serial hardware need wider real-world testing.

## Install

Pre-built release packages are published on [GitHub Releases](https://github.com/nekoguntai-castle/nekoterm/releases)
and signed with minisign (`packaging/minisign.pub`, key id `EA8BA53E8E3CAB99`):

- **Windows** (`arm64`, `x64`):
  - `NekoTerm-Setup-<version>-<arch>.exe`: per-user installer with uninstall, no administrator rights required
  - `NekoTerm-portable-<version>-<arch>.exe`: single-file portable exe, run from any folder
  - `NekoTerm-<version>-windows-<arch>.zip`: archive with `install.ps1` and `uninstall.ps1`
  - Each published file includes a `.minisig` signature (local `release.ps1` runs also write `.sha256` files). Details are in [docs/windows-arm64.md](docs/windows-arm64.md).
- **Linux** (`x64`, `arm64`):
  - `NekoTerm-<version>-linux-<arch>.tar.gz` (per-user archive with `install-manifest.txt` for in-app updates) + `.minisig`.
- **macOS** (`arm64`, `x64`):
  - `NekoTerm-<version>-macos-<arch>.dmg` (drag `NekoTerm.app` to Applications) + `.minisig`. Details are in
    [docs/macos.md](docs/macos.md).

## Build

Rust 1.89 or newer; the toolchain is pinned in `rust-toolchain.toml`.

Linux (Debian or Ubuntu packages shown; a Vulkan driver is needed at run time):

```bash
sudo apt install build-essential pkg-config libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev \
    libwayland-dev libfontconfig-dev libvulkan1 mesa-vulkan-drivers
cargo build --release --workspace
cargo run --release -p nekoterm
```

Windows (PowerShell 7; needs Visual Studio Build Tools with MSVC and `clang-cl`, the Windows SDK, and the extracted
Microsoft ConPTY package — see [docs/windows-arm64.md](docs/windows-arm64.md)):

```powershell
# builds, then writes the zip, installer and portable exe to dist\
scripts/windows/release.ps1 -ConptyDir <extracted ConPTY package> -Arch arm64 -OutDir dist
```

macOS (requires Xcode with the Metal toolchain — see [docs/macos.md](docs/macos.md)):

```bash
cargo build --release -p nekoterm
scripts/macos/release.sh --arch arm64 --out-dir dist --verify-dmg
```

More, including workspace crate layout and the `xattr` patch: [docs/building.md](docs/building.md).

## Using

| Key | Action |
| --- | --- |
| Ctrl+Shift+T / Ctrl+Shift+W | new local tab / close the pane (or the tab when it has one pane) |
| Ctrl+Shift+N | new window |
| Ctrl+Shift+G | quick connect (`user@host[:port]`, SSH config alias, `telnet://`, `serial:`, `rdp://`, `vnc://`) |
| Ctrl+Shift+P | command palette: every action with its shortcut |
| Ctrl+Shift+F | find in the terminal |
| Ctrl+Shift+B / Ctrl+Shift+L | toggle sidebar / search bookmarks |
| Ctrl+Shift+Y | open or focus Files (SFTP) for the active SSH host |
| Ctrl+Shift+D / Ctrl+Shift+S | split pane right / down |
| Ctrl+, | settings (appearance, fonts, themes, keybindings, secrets, sync) |
| Ctrl+Shift+/ (Ctrl+?) | keyboard shortcuts sheet |

Every shortcut can be rebound in Settings. The full list is in [docs/usage.md](docs/usage.md).

```bash
nekoterm ssh [-p port] [-l user] [-i identity-file] [user@]host[:port]
nekoterm ssh://user@host:2222      # asks before connecting
nekoterm --bookmark <name-or-id>
nekoterm --dir <path>
nekoterm --mcp                     # read-only stdio MCP server (zero secrets)
nekoterm --help
```

## Documentation

| Page | Content |
| --- | --- |
| [CHANGES.md](CHANGES.md) | release notes per version (also shown in-app after updates) |
| [docs/ROADMAP.md](docs/ROADMAP.md) | `v0.1.0` summary and `v0.1.1`, `v0.2.0`, `v0.3.0+` roadmap |
| [docs/TRACKER.md](docs/TRACKER.md) | live engineering state: what is done, in flight, and next |
| [docs/status.md](docs/status.md) | current `v0.1.0` implementation status and verified scope |
| [docs/usage.md](docs/usage.md) | shortcuts, SSH, local shell, workspace behavior |
| [docs/building.md](docs/building.md) | workspace crates, building on Linux, Windows, and macOS |
| [docs/windows-arm64.md](docs/windows-arm64.md) | Windows state, verification, ConPTY, and packaging |
| [docs/macos.md](docs/macos.md) | macOS `.dmg` packaging, signing/notarization, and deep links |
| [docs/testing.md](docs/testing.md) | self-test, benchmarks, end-to-end scripts, test hooks, CI |
| [docs/features/application-shell.md](docs/features/application-shell.md) | profiles, sidebar, bookmarks, secrets, panes, broadcast typing |
| [docs/features/sftp-files.md](docs/features/sftp-files.md) | Files pane, SFTP transfers, directory compare & sync |
| [docs/features/shell-integration.md](docs/features/shell-integration.md) | working directory, OSC 133 command marks |
| [docs/features/quick-commands.md](docs/features/quick-commands.md) | quick commands |
| [docs/features/x11-forwarding.md](docs/features/x11-forwarding.md) | X11 forwarding |
| [docs/features/telnet-serial-logging.md](docs/features/telnet-serial-logging.md) | telnet, serial, session logging |
| [docs/features/disconnect-banner.md](docs/features/disconnect-banner.md) | disconnect banner and one-off edit/retry |
| [docs/features/links-and-command-line.md](docs/features/links-and-command-line.md) | links and command-line forms; [deep-links.md](docs/deep-links.md) covers OS registration |
| [docs/features/updates.md](docs/features/updates.md) | update check, notice, signed and verified download |
| [docs/ui-design.md](docs/ui-design.md) | UI design proposal and decisions |
| [docs/inband-transfer.md](docs/inband-transfer.md) | ZMODEM/XMODEM/YMODEM/trzsz decisions |
| [docs/profiles-proposal.md](docs/profiles-proposal.md) | named profiles design |
| Crate READMEs | [core](crates/nekoterm-core/README.md), [store](crates/nekoterm-store/README.md), [setup](crates/nekoterm-setup/README.md) |

## Contributing

One branch and one pull request per feature; `main` is protected and CI must be green. Read
[CLAUDE.md](CLAUDE.md) for the working rules and checks before a pull request, and
[docs/TRACKER.md](docs/TRACKER.md) for what is claimed and what comes next.

## License

NekoTerm is source-available under the [PolyForm Noncommercial License 1.0.0](LICENSE): free to use,
change, and share for personal and other non-commercial purposes. Commercial use (including for-profit
workplaces) requires a commercial license (planned at a nominal fee — contact the owner for details).
This is not an OSI-approved open-source license.

`third_party/` keeps its upstream licenses, and [docs/licences.md](docs/licences.md) lists dependency licenses.
