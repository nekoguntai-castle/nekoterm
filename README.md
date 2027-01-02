<p align="center"><img src="docs/img/nekoterm-logo.svg" alt="NekoTerm logo" width="120"></p>

<h1 align="center">NekoTerm</h1>

<p align="center">
  <strong>A native, GPU-rendered terminal and remote-access client written in Rust.</strong><br>
  No Electron. No webview. Built on <a href="https://crates.io/crates/gpui">gpui</a> and
  <a href="https://crates.io/crates/alacritty_terminal">alacritty_terminal</a>.
</p>

<p align="center">
  <a href="https://github.com/nekoguntai-castle/nekoterm/releases">Releases</a> &middot;
  <a href="docs/usage.md#getting-started">Getting started</a> &middot;
  <a href="#screenshots">Screenshots</a> &middot;
  <a href="#highlights">Highlights</a> &middot;
  <a href="#install">Install</a> &middot;
  <a href="docs/ROADMAP.md">Roadmap</a> &middot;
  <a href="#license">License</a>
</p>

---

## Screenshots

<p align="center">
  <img src="docs/img/screenshot-hero.png" alt="NekoTerm with the Translucent look over a generated backdrop: bookmarks sidebar, a git log, a system monitor over SSH and a live access log in split panes" width="900"><br>
  <em>The Translucent look: split panes, colour-labelled bookmark groups and the desktop showing through.</em>
</p>

| Window tint | Command palette |
| :---: | :---: |
| <img src="docs/img/screenshot-tint.png" alt="NekoTerm with a teal window tint over a generated backdrop" width="440"> | <img src="docs/img/screenshot-palette.png" alt="NekoTerm command palette filtering pane commands" width="440"> |
| *A tint colour of your choice behind the glass.* | *Every command one search away (Ctrl+Shift+P).* |

<p align="center">
  <img src="docs/img/screenshot-look-settings.png" alt="NekoTerm Settings, Background page: the Solid, Translucent and Image looks with opacity sliders and a live preview" width="660"><br>
  <em>Settings &gt; Background: pick Solid, Translucent or Image, with a live preview.</em>
</p>

---

## Highlights

### Terminal
- **Native PTY & ConPTY**: local Unix PTY and Windows ConPTY (bundled Microsoft ConPTY with kernel32 fallback).
- **Modern emulation**: truecolor, CJK/combining characters, font ligatures, Kitty keyboard (`CSI u`), and inline graphics (Kitty, Sixel, iTerm2).
- **Semantic shell integration**: OSC 133 command marks, clickable output blocks, sticky prompt line, duration badges, and prompt jumping.
- **Everyday tools**: regex scrollback search, per-pane zoom, clickable URLs, asciinema `.cast` export, keyword highlights, and trigger rules.

### SSH & Remote Access
- **Modern SSH**: post-quantum key exchange (`mlkem768x25519`, `sntrup761`), password/key/agent/keyboard-interactive auth, and shared multiplexed connections.
- **Tunnels & forwarding**: live local/remote/dynamic Tunnels manager, jump hosts, SOCKS5/HTTP/ProxyCommand, and host-key-bound agent & [X11 forwarding](docs/features/x11-forwarding.md).
- **Discovery & helpers**: `~/.ssh/config` import, `known_hosts` manager, built-in SSH keygen & `ssh-copy-id`, remote resource bar, and Docker/Kubernetes shells.
- **Beyond SSH**: Telnet (with login automation), Serial tabs, [session logging](docs/features/telnet-serial-logging.md), plus native pure-Rust RDP (NLA or TLS) and VNC panes.

### Files & Transfers
- **Dockable Files / SFTP**: [Files browser](docs/features/sftp-files.md) with separate `This computer`, `Server` and `Transfer history` views, with per-terminal folder memory and optional *Follow terminal folder*.
- **Compare, sync & edit**: directory compare with 5 sync presets, edit-in-local-editor with auto-upload on save, `chmod`, pinned folders, and drag-and-drop.
- **Reliable transfers**: cross-restart SFTP resume ledger, safe atomic publishing, and in-band ZMODEM / XMODEM / YMODEM / trzsz transfers.

### Workspace & Appearance
- **Flexible docking**: move the icon rail to any edge (or float it), dock views left/right/bottom or pop them into separate windows, and save workspace layouts.
- **Splits & multi-window**: tiled or floating/cascaded panes, drag-to-rearrange drop zones, snap zones, tab tear-off, and cross-window broadcast typing.
- **Custom chrome & themes**: Windows 11 Snap Layouts title bar, customizable drag-and-drop toolbar, Acrylic/Mica backdrop effects, background images, live theme editor, and English/Japanese UI.

### Security, Sync & Automation
- **Secrets by construction**: destination-bound credentials in the OS keychain or an auto-locking Argon2id + XChaCha20-Poly1305 vault.
- **Mosh and Eternal Terminal**: sessions that survive sleep and a changed network, [with built-in clients](docs/features/mosh-and-et.md), started over SSH.
- **Password managers**: bookmarks can take passwords from [1Password, Bitwarden, KeePassXC, HashiCorp Vault or `pass`](docs/features/external-passwords.md), each off until switched on.
- **Safe defaults & Prod Shield**: Pre-Enter command firewall on `PROD` panes, **Watch only** (typing is not sent to the pane) (`Ctrl+Shift+F9`), cross-environment broadcast guard + per-pane opt-out, SFTP Prod-Lock, Private tabs, untrusted text sanitization, confirmed deep links (`ssh://`, `sftp://`, `telnet://`, `rdp://`, `vnc://`), and [minisign-verified updates](docs/features/updates.md).
- **Easy migration**: previewed, non-destructive bookmark & theme importers for PuTTY (`.reg` & Windows Registry), MobaXterm, Tabby, Electerm, and Windows Terminal, plus a first-run Welcome tab.
- **Local-first sync & tools**: encrypted file sync (`nekoterm-sync-v1`, 3-way conflict preview), Quick Commands with `{{placeholder}}` variables, opt-in AI drawer, and a built-in [`nekoterm --mcp` server & opt-in Live MCP Bridge](docs/features/mcp.md).

---

## Platform Support (`v0.2.2`)

| Platform | Packages | Status |
| --- | --- | --- |
| **Windows ARM64** | `Setup.exe`, `portable.exe`, `.zip` | Primary target — verified on the Windows ARM64 test machine (including Credential Manager) |
| **Windows x64** | `Setup.exe`, `portable.exe`, `.zip` | Built, not Authenticode-signed; smoke-tested under emulation |
| **Linux x86_64** | `.tar.gz` | Main development platform — full unit, selftest, and E2E suites run in CI |
| **Linux arm64** | `.tar.gz` | Packaging verified in release scripts; no automated E2E runner yet |
| **macOS arm64 / x64** | Source build (the release script makes a `.dmg`; not published yet) | Metal build, `Cmd` bindings, `libproc` CWD, and `.dmg` updater implemented; unverified on Apple hardware |

**Known limits in `v0.2.2`:**
- **Unsigned binaries**: Windows and macOS executables are not Authenticode-signed or Apple-notarized, so SmartScreen and Gatekeeper warn on first run. The downloads themselves are signed with minisign: verify a file with its `.minisig` against [`packaging/minisign.pub`](packaging/minisign.pub) (key id `EA8BA53E8E3CAB99`).
- **RDP**: Network Level Authentication (CredSSP with NTLMv2) and TLS-only both work. NLA was tried against xrdp only, not yet against a Windows RDP server.
- **Hardware coverage**: macOS Apple hardware, live Linux Secret Service / macOS Keychain, CJK IME composition, and physical serial adapters need wider real-world testing.

See [docs/ROADMAP.md](docs/ROADMAP.md) for what is planned next (code signing and package managers among it), and [CHANGES.md](CHANGES.md) for what each version changed.

---

## Install

Download packages (signed with minisign, see below) from [GitHub Releases](https://github.com/nekoguntai-castle/nekoterm/releases):

- **Windows (`arm64`, `x64`)** — no administrator rights required:
  - `NekoTerm-Setup-<version>-<arch>.exe` — per-user installer with Apps & Features uninstall
  - `NekoTerm-portable-<version>-<arch>.exe` — single-file portable executable
  - `NekoTerm-<version>-windows-<arch>.zip` — archive with `install.ps1` / `uninstall.ps1`
- **Linux (`x64`, `arm64`)**: `NekoTerm-<version>-linux-<arch>.tar.gz` — portable archive
- **macOS**: build from source below. There is no macOS package for 0.2.2.

Verify any downloaded file with [minisign](https://jedisct1.github.io/minisign/) (key id `EA8BA53E8E3CAB99`):

```bash
minisign -Vm <file> -P RWSZqzyOPqWL6jIWkeehARYgs9tILzDRBo41KKANQ7gKVuxwb78s3LxY
```

---

## Build from Source

Requires Rust 1.89+ (toolchain pinned in `rust-toolchain.toml`). See [docs/building.md](docs/building.md) for crate layout and patches.

**Linux (Debian / Ubuntu; Vulkan runtime required):**

```bash
sudo apt install build-essential pkg-config libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev \
    libwayland-dev libfontconfig-dev libvulkan1 mesa-vulkan-drivers
cargo build --release --workspace
cargo run --release -p nekoterm
```

**Windows (PowerShell 7; VS Build Tools MSVC + `clang-cl`, Windows SDK, ConPTY nupkg — see [docs/windows-arm64.md](docs/windows-arm64.md)):**

```powershell
scripts/windows/release.ps1 -ConptyDir <extracted ConPTY package> -Arch arm64 -OutDir dist
```

**macOS (Xcode + Metal toolchain — see [docs/macos.md](docs/macos.md)):**

```bash
cargo build --release -p nekoterm
scripts/macos/release.sh --arch arm64 --out-dir dist --verify-dmg
```

---

## Shortcuts & CLI

Every shortcut can be rebound in Settings. Full reference: [docs/usage.md](docs/usage.md).

| Shortcut | Action |
| --- | --- |
| `Ctrl+Shift+T` / `Ctrl+Shift+W` | New local tab / close pane (or tab) |
| `Ctrl+Shift+D` / `Ctrl+Shift+S` | Split pane right / down |
| `Ctrl+Shift+G` | Quick connect (`user@host`, SSH alias, `telnet://`, `serial:`, `rdp://`, `vnc://`) |
| `Ctrl+Shift+P` | Command palette |
| `Ctrl+Shift+Y` | Show the active SSH host's files in the side panel (Server view) |
| `Ctrl+Shift+B` / `Ctrl+Shift+L` | Toggle sidebar / search bookmarks |
| `Ctrl+Shift+F` | Find in terminal |
| `Ctrl+Shift+N` | New window |
| `Ctrl+,` / `Ctrl+Shift+/` | Settings / keyboard shortcuts sheet |

```bash
nekoterm ssh [-p port] [-l user] [-i identity-file] [user@]host[:port]
nekoterm ssh://user@host:2222      # confirms before connecting
nekoterm --bookmark <name-or-id>
nekoterm --dir <path>
nekoterm --mcp                     # stdio MCP server: offline read-only metadata by default (zero secrets), plus opt-in live bridge when enabled in Settings
```

---

## Documentation

| Topic | Pages |
| --- | --- |
| **Planning & status** | [CHANGES.md](CHANGES.md) · [ROADMAP.md](docs/ROADMAP.md) · [TRACKER.md](docs/TRACKER.md) · [status.md](docs/status.md) |
| **Setup & platforms** | [usage.md](docs/usage.md) · [building.md](docs/building.md) · [windows-arm64.md](docs/windows-arm64.md) · [macos.md](docs/macos.md) · [testing.md](docs/testing.md) |
| **Feature guides** | [application-shell](docs/features/application-shell.md) · [SSH & security keys](docs/features/ssh.md) · [sftp-files](docs/features/sftp-files.md) · [shell-integration](docs/features/shell-integration.md) · [quick-commands](docs/features/quick-commands.md) · [Mosh & Eternal Terminal](docs/features/mosh-and-et.md) · [x11-forwarding](docs/features/x11-forwarding.md) · [telnet-serial-logging](docs/features/telnet-serial-logging.md) · [disconnect-banner](docs/features/disconnect-banner.md) · [links & CLI](docs/features/links-and-command-line.md) · [deep-links](docs/deep-links.md) · [MCP live bridge](docs/features/mcp.md) · [updates](docs/features/updates.md) · [multi-host runner](docs/features/multi-host-runner.md) · [flight recorder](docs/features/flight-recorder.md) · [password managers](docs/features/external-passwords.md) |
| **Architecture & crates** | [ui-design.md](docs/ui-design.md) · [profiles-proposal.md](docs/profiles-proposal.md) · [inband-transfer.md](docs/inband-transfer.md) · [core](crates/nekoterm-core/README.md) · [store](crates/nekoterm-store/README.md) · [setup](crates/nekoterm-setup/README.md) |

---

## Contributing

One branch and one pull request per feature; `main` is protected and CI must be green. See [CLAUDE.md](CLAUDE.md) for working rules and pre-PR checks, and [docs/TRACKER.md](docs/TRACKER.md) and the item files in [docs/tracker/](docs/tracker/README.md) for active work.

## License

NekoTerm is source-available under the [PolyForm Noncommercial License 1.0.0](LICENSE): free to use, change, and share for personal and other non-commercial purposes. Commercial use (including for-profit workplaces) requires a commercial license (planned at a nominal fee — contact the owner for details). This is not an OSI-approved open-source license.

`third_party/` keeps its upstream licenses, and [docs/licences.md](docs/licences.md) lists all dependency licenses.
