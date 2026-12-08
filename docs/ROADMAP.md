# NekoTerm Roadmap

Back to the [README](../README.md) · Live engineering status: [TRACKER.md](TRACKER.md).

This document outlines the `v0.1.0` release baseline and the planned feature milestones for subsequent releases.

## `v0.1.0` — First Official Release (Shipped)

`v0.1.0` establishes NekoTerm's core architecture and ships all six planned release waves:

- **Core platform**: native Rust application with GPU-rendered UI (`gpui`), `alacritty_terminal` emulation, UI-agnostic session/protocol library (`nekoterm-core`), and SQLite persistence with an encrypted secrets vault (`nekoterm-store`).
- **Wave 1 — Terminal ergonomics & core unlocks**: overlay scrollbar, per-pane font zoom, OSC 8 and wrapped plain-URL clicking, bell/DECSCUSR cursor parity, command palette quick-switcher, tab strip overflow & menu actions, shell/WSL picker, `~/.ssh/config` host discovery & import, live SSH port-forwarding Tunnels manager, and in-band transfers (ZMODEM, XMODEM, YMODEM, trzsz).
- **Wave 2 — SSH, SFTP & snippets**: SSH connection sharing across splits and Files views, opt-in `ForwardAgent` with host-key-bound consent, write-only-by-default OSC 52 clipboard, OSC 9/777/99 notifications, Kitty keyboard protocol (`CSI u`), font ligatures, SFTP edit-in-place and `chmod`, SSH/Telnet auto-reconnect, `known_hosts` manager, and Quick Commands v2 (`{{placeholder}}` variables, folders, scoping).
- **Wave 3 — Workspace, sync & cross-platform parity**: saved workspace layouts & opt-in session restore, multi-window support with tab tear-off/re-attach and cross-window broadcast, macOS parity (`Cmd` keybindings, `libproc` CWD, deep links, `.dmg` packaging & updater), and local-first encrypted file sync (`nekoterm-sync-v1`, 3-way conflict preview, optional watch-folder auto-sync).
- **Wave 4 — Custom chrome, toolbar & advanced layouts**: custom title bar with tab strip (including Windows 11 Snap Layouts) and system title bar option, customizable global toolbar (drag-and-drop editing, widgets, Send Text), floating/cascaded panes, drag-to-rearrange drop zones, arrange presets, snap zones, and unfocused pane dimming.
- **Wave 5 — Power-user terminal & ops extras**: inline graphics (Kitty graphics, Sixel, iTerm2), OSC 133 semantic output blocks (click-to-select, sticky prompt, duration badges), asciinema `.cast` recording/export, keyword highlight & trigger rules, built-in SSH keygen & `ssh-copy-id`, opt-in remote resource bar, Docker/Kubernetes container shell discovery, and `en`/`ja` translations.
- **Wave 6 — Remote desktop & AI/MCP**: native pure-Rust TLS-only RDP and VNC panes with `rdp://` and `vnc://` deep links, opt-in provider-agnostic AI assistant drawer (mandatory confirmation before execution), read-only `nekoterm --mcp` stdio server, opt-in MCP client, and widgets panel.
- **Workspace & Files refinements**: dockable view rail (left, right, top, bottom edge, or floating window), left/right/bottom docks and own-window views, per-terminal SFTP place memory, SFTP directory compare & 5-preset sync, cross-restart transfer ledger, main window bounds persistence, Windows Terminal / PuTTY mouse presets, and TLS-only RDP guidance.

### `v0.1.0` verification status

- Windows ARM64 on-screen verification pass and README screenshots: completed.
- Real Windows Credential Manager round-trip (`NEKOTERM_REAL_KEYCHAIN_TESTS=1`): verified on Windows 11 ARM64.
- Linux x86_64 CI, unit tests, and E2E suites: green.
- macOS `.dmg` hardware verification: deferred to post-`v0.1.0` (preview `.dmg` builds remain published via release CI).

---

## `v0.1.1` — Safety & Switching Release (Current)

Shipped in PRs #257–#259 (plus README visual gallery in PR #256), focused on making NekoTerm safer for production operations and effortless to adopt from existing terminal/SSH clients.

### Prod Shield (Active Environment-Aware Guardrails)

- **Pre-Enter command firewall**: client-side inspection before sending commands on `PROD`-tagged or guarded panes, gated behind `DANGER_GRACE` confirmation so destructive commands cannot be fired by reflex.
- **Observe Mode**: one-click read-only pane lock to inspect logs and live output without risking accidental keystrokes or pastes.
- **Cross-environment broadcast guard**: warn or block when starting or maintaining broadcast typing across a mix of `PROD` and `DEV`/`STG` panes.
- **SFTP Prod-Lock**: extra confirmation on `PROD` hosts before delete, overwrite, or mirror-delete operations.

### Competitor Bookmark & Theme Importers

Previewed, non-destructive importers with conflict and trust summaries for:

- **PuTTY** (`.reg` exports and Windows registry sessions)
- **MobaXterm** (`.mxtsessions`)
- **Tabby** (`config.yaml`)
- **Electerm**
- **Windows Terminal** (`settings.json`)

### First-Run Welcome Tab & `v0.1.0` Follow-ups

- **First-run Welcome Tab**: guided onboarding for quick connect, bookmark/theme import, shell integration setup, and appearance presets.
- **`v0.1.0` follow-ups**:
  - `sftp://` deep-link support.
  - Telnet connect-timeout and TCP keepalive fields in the bookmark editor.
  - Per-pane broadcast opt-out toggles in the pane header menu.
  - Keyboard navigation across docked left/right/bottom panel views.

---

## `v0.2.0` — Remote Ops & Distribution Release

Focused on full-compatibility Windows remote desktop, multi-host operations, hardware-backed SSH, and trusted distribution channels.

### RDP CredSSP/NLA, Clipboard & Dynamic Resize (Implemented in `v0.2.0` Track 1)

- Pure-Rust **CredSSP / NLA (Network Level Authentication)** (`v6` with `v2`–`v4` fallback, NTLMv2 with MIC and EPA channel bindings, zero new crates) plus per-bookmark Security Mode (`Auto`, `NLA only`, `TLS only`; plaintext RDP always refused).
- Text-only **CLIPRDR** clipboard redirection (`Off` / `Manual` / `Bidirectional`, Private tabs clamped to `Manual`, View-only blocks outbound clipboard, SHA-256 ping-pong loop prevention, no background OS-clipboard polling).
- Dynamic desktop resize via **`drdynvc` / `DisplayControl`** DVC and full **Deactivation-Reactivation** sequence with debounced pane-resize tracking and an `Auto-resize` control-strip toggle. The client always asks for the resize channel (a server that gives it an unusable channel id still connects, without dynamic resize; the chip's tooltip says why it is unavailable); Auto-resize only decides at run time whether the desktop follows the pane. The session reports what it did with every resize request (sent, already at that size, unsupported, view-only, replaced, cancelled, or no answer from the server within 10 seconds), so a request always ends; each request carries an id, so an outcome for an earlier request (even of the same size) cannot end a newer one. A sent layout is answered only by a resize to the size it asked for; a resize to another size (the answer to an earlier layout, or the server's own) keeps it waiting, so a size the server clamps is declined after the 10 second wait, not at once. A resize the server starts on its own (a real size change) is followed back to the pane size. A pane size the server clamped, or that the server's area limit scales down to the current size, is not asked for again until the server changes size on its own, the pane changes size, or Auto-resize or View-only is switched off and on. Turning Auto-resize off or View-only on also drops a resize the session had queued; if the session's command queue is full at that moment, the cancel is kept as owed and sent on the next tick, before any new resize request. The strip's Auto-resize, View-only and Scale toggles belong to the tab: a tab starts with the bookmark's settings and keeps what the strip shows through Reconnect and Edit and retry. A Reconnect in an open tab does not pick up a View-only (or other toggle) edited in the bookmark meanwhile; only a new tab does. Auto-resize is RDP-only.

### Live Broadcast "Fleet Diff"

- Aggregate OSC 133 command exit codes and normalized output across broadcast panes.
- Automatically highlight outlier hosts and show inline diffs against the majority output.

### Code Signing & Package Managers

- **Windows Authenticode** code signing and **Apple Developer ID** signing + notarization to eliminate SmartScreen and Gatekeeper warnings.
- Official distribution manifests for **winget**, **Scoop**, **Homebrew Cask**, **AUR**, and **Flatpak**.

### Hardware Keys & Dynamic Host Discovery

- **FIDO2 hardware security keys**: `sk-ssh-ed25519` / YubiKey verification across platforms.
- **Dynamic host discovery**: integration with Tailscale, AWS SSM / EC2, and local VM inventory sources.

### Power-User Session Features

- **`tmux -CC` control mode** integration.
- **Mosh** and **Eternal Terminal** resilient session support.
- **SFTP inline remote file quick-preview** without leaving the browser.

---

## `v0.3.0+` — Workflow Intelligence & Ecosystem

### Unified Session "Flight Recorder"

- Local-only, secret-redacted per-session timeline linking:
  - OSC 133 commands, exit codes, and durations,
  - SFTP edit-in-place pre-edit snapshots (with one-click **SFTP Undo**), and
  - Active port-forward events.
- One-click export of a session timeline to a **redacted Markdown postmortem** or a **parameterized Quick Command / Runbook**.

### Extended Automation & Ecosystem

- Richer opt-in MCP and CLI control surface for scripted workflows.
- Expanded locale coverage beyond English and Japanese.
- Evaluation of **SPICE** remote desktop support.

---

## Positioning & Design Principles

- **Niche**: native Rust GPU-rendered terminal performance combined with a complete remote-ops suite (SSH, SFTP, Telnet/Serial, RDP/VNC), security-by-construction (destination-bound secrets, host-key-bound consent, untrusted server text sanitization, Private tabs), and local-first zero telemetry.
- **Deliberate non-goals**:
  - **No Electron or webview**: all UI and protocol handling stay native Rust.
  - **No mandatory cloud or account**: bookmarks, secrets, layouts, and encrypted sync remain strictly under user control.
