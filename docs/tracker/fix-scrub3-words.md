# One word per thing: Settings paths, data folder, LOG mark, one-line keychain messages, labels

- Session: Windows
- Branch: `fix/scrub3-words`
- State: in review
- Started: 2026-12-20
- Replaces: new
- Follows: none
- PR: (placeholder)

Scrub 3 stream 8 (B3-2/B6-1, B6-2 with D13, B6-3, B4-2 + A2-4, B1-17, B6-4 to B6-9, B4-7).

- **B3-2/B6-1:** every message that names a Settings page uses `Settings > <page title>` with a title from `SECTIONS`
  (AI assistant, Connections, Security, Updates and sync). The keychain texts point at Menu > Passwords, keys and hosts >
  Saved passwords... (the shortest way). `words_guard` scans the source and fails on a name that is not a page.
- **B6-2 (D13):** "profile" stays for Settings > Profiles. The whole data set is "data folder" in the start-up
  failure question ("Use a temporary, empty data folder"), the temporary bar, the vault and JSON view messages. The
  `--profile` option, stored keys and the single-instance messages are unchanged.
- **B6-3:** the logging mark on a tab, in the status bar and on the toolbar is LOG; CAST stays for the .cast recording.
- **B4-2 + A2-4 + B1-17:** a keychain that does not answer, is not running, was cancelled, is still waiting or is not available is one short line (`app::keychain_brief`, at most 70 characters). The toast is "Saved passwords are unavailable: The system keychain did not answer." and the lasting status keeps the same reason. The password prompt line is "Saved passwords are not being used: <reason> See Menu > Passwords, keys and hosts > Saved passwords..." (at most 165 characters, the reason cut at 70). A save that fails for that reason says "Could not save the password. <reason>" and withdraws the offer (`OfferResult::Unavailable`) instead of repeating the sentence. The wait bar is one line
  ("Waiting for the system keychain. Unlock it there if it asks.").
- **B6-4/B6-5/B6-7/B6-8:** "group" (not folder) in the label messages; "Private tab" in Files, pins, fleet diff and split
  messages; "separate" connection; "Log what I type", "startup input", "port forwards", "this computer".
- **B6-6:** panels read "Show or hide ..." in the palette (AI assistant, widgets drawer, broadcast Fleet Diff); "toggle" still finds them.
- **B6-9:** the remote desktop Disconnect chip has a tip: "Disconnect: the tab stays so you can Reconnect".
- **B4-7:** "Remove" for pinned certificates and X11 and agent-forwarding trust rows; "User name", "Serial port", "Baud
  rate", "Log in with" and "SSH agent" in the quick connect bar, Edit and retry, editor and hop form; one host message.
- **Import / export** has a row in the app Menu (Setup group), so the allow-list line `no-way-in | import_export` is gone.
  No e2e script clicks the app Menu rows.
- Docs: `docs/features/telnet-serial-logging.md` (LOG), `docs/usage.md`.

Tests: `words_guard.rs` (source scans for Settings paths, "profile", Private/separate/group, REC, Revoke/Forget; keychain
line lengths; the menu entry), updated unit tests next to changed strings. Not covered: how any of it looks on a screen; the
"Use a temporary, empty data folder" button is wider than before and `e2e-paths.sh` step 7 clicks it by position (Linux run).

## Follow-ups

- The Settings page "Keybindings" is still called "Keyboard shortcuts" in its dialog (B6-8).
- "Import bookmarks..." (sidebar, Welcome) opens the Import tab of Import / export; it was kept (it names what the click starts on).
