# Status

Back to the [README](../README.md) · Live engineering tracker: [TRACKER.md](TRACKER.md) · Future releases: [ROADMAP.md](ROADMAP.md).

This page summarizes what is working and verified in the `v0.1.1` codebase, along with known limits and unverified areas. Where details differ, [TRACKER.md](TRACKER.md) is the authoritative engineering record.

## Working and verified

- **Linux x86_64 (Xvfb/lavapipe + Docker SSH/Telnet fixtures + E2E suite)**:
  - Local PTY sessions (with async-signal-safe spawn and `pidfd` wakeups), shell discovery, OSC 133 command marks, sticky prompt, duration badges, semantic output selection, inline graphics (Kitty, Sixel, iTerm2), asciinema `.cast` export, Kitty keyboard protocol, font ligatures, write-only-by-default OSC 52 clipboard, OSC 9/777/99 notifications, and keyword highlights/triggers.
  - SSH client (`russh` 0.66.1 with post-quantum kex, connection sharing/multiplexing, agent forwarding with host-key consent, X11 forwarding, live port-forward tunnels, jump hosts, SOCKS5/HTTP proxies, ProxyCommand, `known_hosts` manager, `~/.ssh/config` discovery/import, keygen & `ssh-copy-id`, remote resource monitor, Docker/Kubernetes shell discovery).
  - Dual-pane dockable Files / SFTP browser (This computer, Server, History) with per-terminal remote place memory, Follow terminal folder, directory compare & 5-preset sync, cross-restart SFTP resume ledger, edit-in-local-editor, `chmod`, pinned remote folders, drag-and-drop onto terminal panes, and in-band ZMODEM/XMODEM/YMODEM/trzsz transfers.
  - Telnet (with login automation) and Serial tabs, plus session logging (password-prompt redaction, rotation).
  - Native pure-Rust RDP (TLS-only) and VNC panes with `rdp://` and `vnc://` deep links.
  - Workspace shell: custom title bar or system title bar, dockable icon rail (all four edges or floating), left/right/bottom docks and own-window views, tiled and floating/cascaded splits, arrange/snap presets, multi-window with tab tear-off/re-attach, cross-tab/window broadcast typing, Quick Commands v2, saved workspace layouts, opt-in session restore, live-preview theme editor, window transparency/backdrops, background images, and `en`/`ja` translations.
  - Security, Prod Shield & migration: destination-bound secrets in the encrypted Argon2id + XChaCha20-Poly1305 vault (and D-Bus secret service harness), Prod Shield (Pre-Enter command firewall, Observe Mode read-only lock, cross-environment broadcast guard + per-pane opt-out, SFTP Prod-Lock), previewed competitor bookmark/theme importers (PuTTY, MobaXterm, Tabby, Electerm, Windows Terminal), first-run Welcome tab, `sftp://` deep links, Private tabs, local-first encrypted sync (`nekoterm-sync-v1`) with 3-way conflict preview and optional watch-folder auto-sync, minisign-verified update checks, opt-in AI assistant drawer, and read-only `nekoterm --mcp` stdio server.
- **Windows ARM64 & Windows x64**:
  - Verified on the Windows ARM64 test machine: ConPTY backend (bundled Microsoft ConPTY components with kernel32 fallback, job-object teardown with detached GUI survival), shell discovery (`pwsh`, Windows PowerShell, `cmd`, WSL, Git Bash), SSH + OpenSSH named-pipe agent / Pageant / ProxyCommand, `known_hosts` and vault owner-only DACLs, live Windows Credential Manager round-trip (`NEKOTERM_REAL_KEYCHAIN_TESTS=1`), X11 forwarding against VcXsrv, `--selftest` latency and rendering on GPU hardware, on-screen UI verification (main-window bounds persistence across restart at 200% DPI, Quick Connect RDP TLS-only guidance, Settings → Terminal Mouse presets, Settings → Window Language labels, split panes + docked Files), single-instance hand-over, and per-user packaging (`Setup`, portable single-file exe, `.zip`).
  - Windows x64 builds in CI and passes package/install smoke tests under ARM64 emulation.

## Known limits and unverified areas in `v0.1.1`

- **Unsigned binaries**: Windows and macOS binaries are not yet Authenticode-signed or Apple-notarized (planned for `v0.2.0`), so SmartScreen and Gatekeeper warn on first launch; downloads are signed with minisign (`packaging/minisign.pub`).
- **RDP TLS-only**: `CredSSP` / NLA (Network Level Authentication) is planned for `v0.2.0`; Windows hosts requiring NLA are not supported in `v0.1.1`.
- **macOS hardware verification**: macOS `.dmg` packages (with `Cmd` keybindings, `libproc` CWD tracking, deep links, and `.dmg` in-place updater support) are compiled and DMG-verified in `.github/workflows/release.yml`, while platform-independent updater/deep-link logic is unit-tested on Linux CI; running and testing on physical Apple hardware remains unverified.
- **Other OS keychains & CJK IME**: live Windows Credential Manager round-trip is verified on Windows 11 ARM64 (`NEKOTERM_REAL_KEYCHAIN_TESTS=1`); Linux and macOS CI/unit tests exercise the encrypted vault and private fake secret-service harnesses rather than live Linux/macOS keychains; IME preedit and composition are unit-tested and have had limited real-world testing with physical CJK IMEs.
- **Serial hardware & non-OpenSSH servers**: serial tabs are tested against PTY pairs rather than physical serial adapters; SSH/SFTP and Telnet suites run primarily against OpenSSH and busybox `telnetd`.
- **Live in-place self-updates**: tested end-to-end against local hook fixtures; live signed self-upgrades on installed Windows, macOS, and Linux binaries need post-tag real-world validation.
- **Minor input & emulation bounds**: `urxvt` (1015) mouse encoding is not exposed by `alacritty_terminal`; double/dotted/dashed underlines draw as a single underline; `gpui` does not distinguish keypad digits/Enter from main-keyboard keys in application keypad mode.
