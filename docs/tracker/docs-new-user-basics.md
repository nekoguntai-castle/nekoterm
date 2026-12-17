# New-user basics: README and usage current, Welcome teaches the basics

- Session: Windows
- Branch: `docs/new-user-basics`
- State: in review
- Started: 2026-12-17
- Replaces: new
- Follows: none
- PR: (to be filled in)

Critique items #13, #14, #15 (v0.2.1 new-user critique).

- #13: README.md describes v0.2.1 (no v0.1.1 limits, NLA works, binaries not Authenticode-signed, downloads minisign-signed, Files wording). docs/usage.md gets a "Getting started" section at the top and quick connect lists SSH, Telnet, Serial, RDP and VNC as the app does. docs/status.md, windows-arm64.md and macos.md are left to another PR.
- #14: the Welcome tab has a Basics panel (Copy, Paste with "or right-click", Find, Split) whose keys come from the live keymap (`notice_view::welcome_basics`; the clipboard keys from `term_menu::clipboard_chords`, Cmd on macOS). The sidebar empty state keeps New bookmark and Import bookmarks (same words as the Welcome card); its Quick connect button and Quick connect tip are gone, the Files tip stays. The Welcome card reads "Quick connect".
- #15: a "Reopen my tabs next time" check box on the Welcome tab writes the same key as Settings, Window (`layouts_ui::set_reopen_tabs`, key `ui.startup_restore`; on = last_session, off removes the key; while a saved layout is chosen the box is disabled with a note and changes nothing). If the store write fails or the store is not open, the value is rolled back and a toast says it was not saved. The default stays off. Settings row is now "When NekoTerm starts" with "New shell / Reopen my tabs / Saved layout" (the registry choice label too) and a plain description. The stored key and values are unchanged.
- Tests: `notice_view::tests` (basics for the Windows/Linux and macOS key sets, rebound and unbound keys, stop count, shared wording), `layouts_ui::tests::the_welcome_switch_writes_the_key_settings_reads`. Also the rollback and saved-layout cases in `layouts_ui::tests`. Ran on Windows: `-p nekoterm --lib` (2599 passed), fmt, clippy. The rollback in `Root::set_reopen_tabs` itself is not run by a test (needs a window).
- Not covered: how the Basics panel and check box look and wrap on screen; the Welcome and sidebar are not clicked by any e2e script (checked), so no coordinates moved. The compact one-line empty state above the Files view now shows New and Import bookmarks instead of New and Quick connect. The control is a check box (the app has no switch widget). The README platform table says Linux and macOS packages are not published yet (0.2.1 shipped Windows only).

## Follow-ups

- Offer "Reopen my tabs next time?" at the first quit with several tabs (E7 alternative).
- First-run copy/paste hint when Ctrl+V or Ctrl+C-with-selection is pressed (E1), and replacing the shell-integration toast (E12).
