<p align="center"><img src="docs/img/nekoterm-logo.svg" alt="NekoTerm logo" width="128"></p>

# NekoTerm

NekoTerm is a from-scratch, performance-first, fully native terminal and SSH client written in Rust. There is no
webview and no Electron: the UI is [gpui](https://crates.io/crates/gpui) (GPU rendered), terminal emulation is
[alacritty_terminal](https://crates.io/crates/alacritty_terminal), and the PTY and SSH layers are a UI-agnostic Rust library.

**Status:** early, under active development. No public release yet.

| Platform | State |
| --- | --- |
| Linux x86_64 | main development platform; all features are finished here first |
| Windows ARM64 | first shipping target; builds and runs, installer and portable exe are produced by script |
| Windows x64 | builds from the same scripts; less tested |
| macOS | not yet (untested) |

## Features

What works today (the live state is in [docs/TRACKER.md](docs/TRACKER.md)):

- **Terminal**: local shells on a PTY (ConPTY on Windows), 16/256/truecolor, CJK and combining characters, mouse
  reporting, scrollback, selection, clipboard and bracketed paste, themes (`.itermcolors` import).
- **SSH**: password, public key, agent and keyboard-interactive login; host keys and `known_hosts`; `~/.ssh/config`;
  jump hosts, SOCKS5/HTTP proxies and ProxyCommand; local, remote and dynamic port forwards;
  [X11 forwarding](docs/features/x11-forwarding.md) (restricted or trusted, asks before trusting a host).
- **Telnet and serial** tabs with login automation, and [session logging](docs/features/telnet-serial-logging.md).
- **Files pane**: an [SFTP browser](docs/features/sftp-files.md) with queued, resumable transfers and conflict handling.
- **Bookmarks**: groups, search, editor, import and export, with saved passwords in the OS keychain or an encrypted vault
  (Argon2id, XChaCha20-Poly1305) that locks itself.
- **Split panes**, tabs, a command palette, rebindable keyboard shortcuts and broadcast typing to several panes.
- **Shell integration**: per-pane working directory, command marks, jump to previous or next prompt
  ([details](docs/features/shell-integration.md)).
- **Quick commands**: saved text sent to the active pane from the palette or a shortcut; anything that came from an
  import or would run several lines asks first and shows the whole text ([details](docs/features/quick-commands.md)).
- **Links and command line**: `ssh://` and `telnet://` links (always asked about first), `--bookmark`, `--connect`.
- One instance per profile, so a second launch hands its request to the running window.

Not built yet: remote desktop (RDP/VNC), sync, an in-band transfer UI (the engine exists),
translations, auto-update, drag to rearrange panes. See the tracker's build order.

## Install

There is no public release yet, so build from source. Windows packages are made by `scripts/windows/release.ps1`:

- `NekoTerm-Setup-<version>-<arch>.exe`: per-user installer with uninstall, no administrator rights
- `NekoTerm-portable-<version>-<arch>.exe`: one exe, run it from any folder
- `NekoTerm-<version>-windows-<arch>.zip`: the files with `install.ps1` and `uninstall.ps1`

Each comes with a `.sha256`. The executables are unsigned, so SmartScreen warns. Details are in
[docs/windows-arm64.md](docs/windows-arm64.md).

## Build

Rust 1.89 or newer; the toolchain is pinned in `rust-toolchain.toml`.

Linux (Debian or Ubuntu packages shown; a Vulkan driver is needed at run time):

```bash
sudo apt install build-essential pkg-config libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev \
    libwayland-dev libfontconfig-dev libvulkan1 mesa-vulkan-drivers
cargo build --release --workspace
cargo run --release -p nekoterm
```

Windows (PowerShell 7; needs Visual Studio Build Tools with MSVC and clang-cl, the Windows SDK, and the extracted
Microsoft ConPTY package, see the prerequisites in [docs/windows-arm64.md](docs/windows-arm64.md)):

```powershell
# builds, then writes the zip, installer and portable exe to dist\
scripts/windows/release.ps1 -ConptyDir <extracted ConPTY package> -Arch arm64 -OutDir dist
```

More, including the workspace layout and the `xattr` patch: [docs/building.md](docs/building.md).

## Using

| Key | Action |
| --- | --- |
| Ctrl+Shift+T / Ctrl+Shift+W | new local tab / close the pane (the tab, when it has one pane) |
| Ctrl+Shift+N | new window |
| Ctrl+Shift+G | quick connect (`[user@]host[:port]`, SSH config alias, `telnet://host`, `serial:<port>`) |
| Ctrl+Shift+P | command palette: every action with its shortcut |
| Ctrl+Shift+B | show or hide the sidebar with bookmarks |
| Ctrl+Shift+D / Ctrl+Shift+S | split pane right / down |
| Ctrl+, | settings (fonts, theme, keybindings, secrets) |

Every shortcut can be rebound in Settings. The full list is in [docs/usage.md](docs/usage.md).

```bash
nekoterm ssh [-p port] [-l user] [-i identity-file] [user@]host[:port]
nekoterm ssh://user@host:2222      # asks before connecting
nekoterm --bookmark <name-or-id>
nekoterm --help
```

## Documentation

| Page | Content |
| --- | --- |
| [docs/usage.md](docs/usage.md) | shortcuts, SSH, local shell |
| [docs/building.md](docs/building.md) | workspace, building on Linux and Windows |
| [docs/features/links-and-command-line.md](docs/features/links-and-command-line.md) | links and command-line forms; [deep-links.md](docs/deep-links.md) covers OS registration |
| [docs/features/x11-forwarding.md](docs/features/x11-forwarding.md) | X11 forwarding |
| [docs/features/telnet-serial-logging.md](docs/features/telnet-serial-logging.md) | telnet, serial, session logging |
| [docs/features/sftp-files.md](docs/features/sftp-files.md) | Files pane, SFTP transfers |
| [docs/features/application-shell.md](docs/features/application-shell.md) | profiles, sidebar, bookmarks, secrets, panes, broadcast typing |
| [docs/features/shell-integration.md](docs/features/shell-integration.md) | working directory, command marks |
| [docs/features/quick-commands.md](docs/features/quick-commands.md) | quick commands |
| [docs/features/updates.md](docs/features/updates.md) | update check, notice, signed and verified download (rules in the core README) |
| [docs/handover-linux.md](docs/handover-linux.md) | handover from the Linux session: open branches, how features were verified, open decisions |
| [docs/testing.md](docs/testing.md) | self-test, benchmarks, end-to-end scripts, test hooks, CI |
| [docs/status.md](docs/status.md) | earlier status list (partial and missing items) |
| [docs/windows-arm64.md](docs/windows-arm64.md) | Windows state, verification, packaging |
| [docs/ui-design.md](docs/ui-design.md) | UI design proposal |
| [docs/inband-transfer.md](docs/inband-transfer.md) | ZMODEM/XMODEM/YMODEM/trzsz decisions |
| [docs/TRACKER.md](docs/TRACKER.md) | what is done, in flight and next |
| Crate READMEs | [core](crates/nekoterm-core/README.md), [store](crates/nekoterm-store/README.md), [setup](crates/nekoterm-setup/README.md) |

## Contributing

One branch and one pull request per feature; `main` is protected and CI must be green. Read
[CLAUDE.md](CLAUDE.md) for the working rules and checks before a pull request, and
[docs/TRACKER.md](docs/TRACKER.md) for what is claimed and what comes next.

## License

NekoTerm is source-available under the [PolyForm Noncommercial License 1.0.0](LICENSE): free to use,
change and share for personal and other non-commercial purposes. Commercial use needs the owner's
permission. This is not an open-source licence.

`third_party/` keeps its upstream licenses, and [docs/licences.md](docs/licences.md) lists dependency licenses.
