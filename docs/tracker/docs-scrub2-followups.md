# Scrub 2: what is left (findings not fixed, partly done items, follow-ups)

- Session: Windows
- Branch: `docs/scrub2-followups`
- State: in progress
- Started: 2026-12-18
- Replaces: new
- Follows: none
- PR: (not opened yet)

Scrub 2 of 2026-12-18 found 96 findings (A1a to A6, B1, B3), plus A5-1 from the 8 hour soak and S5-1 to S5-5 from the on-screen check. Ten fix streams
are merged. This file lists every Low or Medium finding no stream fixed, what the streams left of the
findings they only partly fixed, and every follow-up the stream files name. Each row is "not started" unless it says otherwise (S5-1 to S5-5 are "done in this PR").
Finding detail is in the scrub 2 findings files (kept outside the repository). Every other Medium finding was fixed.

Severity of a follow-up is "-" when it was not a finding.

## Findings not fixed or only partly fixed

### Connection and SSH core

| ID | Sev | Problem | Fix idea | State |
|---|---|---|---|---|
| A4-5 | Low | Typing into a dead SSH pane is accepted for up to two minutes. SFTP shows 0 B/s with no hint. Stream 6 did not do it. | Patch the vendored russh to expose missed keepalives, then show "no reply from the server for N s" in the pane after the first one. | not started |
| A1a-4 | Low | Replacing a local file fails where the file system cannot fsync. The temp file stays. | Ignore "unsupported" fsync errors when only `replace` asked for fsync, as the remote side does. | not started |
| A1a-6 | Low | A key file the list cannot read shows "no passphrase" and "the key is encrypted" together. | Add a third state "could not be read" and say so in the row. | not started |
| A1a-7 | Low | A wrong .ppk passphrase is found by the text "incorrect MAC" in a dependency error. | Match the error variant, or add a test with a wrong passphrase on the existing encrypted fixtures. | not started |
| A1a-8 | Low | The whole private key file is held as a plain String during login. | Hold it as `Arc<Zeroizing<String>>`. | not started |
| A4-3 | Low | A zero-length data file starts silently as a first run. | Ask first if the file is empty and other history exists, or keep a copy of the last good file at clean exit. | not started |
| A4-6 | Low | Disk-full error names a hidden temp file and an errno. The partial keeps the disk full. | Say "Not enough space on the disk for <file>" with the size needed, and offer to delete the partial. | done in scrub 3 (PR 451, `fix/scrub3-dialogs`) |
| A2-3 | Low | Partly done. The docs and CI now use stable with `RUSTC_BOOTSTRAP=1`. The compiler error in `ssh/agent_forward.rs` on the newest nightly is not fixed. | Box the spawned future as `Pin<Box<dyn Future + Send>>` or name the argument types so the bound is provable. | not started |
| A5-1 | Low | Plain letters typed into a failed SSH pane trigger its banner (E opens Edit and retry, R reconnects). Typing continues after a drop and the text lands in the Host field. | Only Enter and the mouse act on a failed pane. Letters need Alt, or are ignored for 1 to 2 s after the failure shows. | done in scrub 3 (PR 448, `fix/scrub3-reconnect`) |

### Files, transfers, remote edit

| ID | Sev | Problem | Fix idea | State |
|---|---|---|---|---|
| A1a-5 | Low | A scanned remote file without a size can never be deleted by Compare and Sync (counted as changed). | In `changed_since_scan`, skip the size check when the size is unknown, and the time check when there is no time. | not started |
| A1b-2 | Low | Remote edit keys servers by the text after `@`, so unlike labels can miss or collide. | Key by bookmark id or verified host key fingerprint, with the label as fallback. | not started |
| A1b-3 | Low | The kept-file fallback reports failure after the copy has landed, and a duplicate appears next start. | When the copy worked, report it as kept and say the original could not be removed. | not started |
| A1b-4 | Low | A silent receiver-side question skips all later files of the batch with no reason shown. | Put a reason "not asked, the earlier question went unanswered" on the skipped results. | not started |
| A1f-6 | Low | XMODEM, YMODEM and ZMODEM senders report success when the file shrank or grew after it was announced. | Count bytes against the announced size and fail when the file ends early or has more. | not started |
| A1f-7 | Low | A ZCRC request in the middle of a ZMODEM upload repeats a block (the read-ahead is not undone). | Restore the offset to `c.pos + ahead.len()`, or drop the read-ahead as the ZRPOS arm does. Answer ZCRC only in `FileSent`. | not started |

### Profile, secrets, app state

| ID | Sev | Problem | Fix idea | State |
|---|---|---|---|---|
| A1c-2 | Low | The keychain latch is not set for an older profile whose only keychain entries are passphrases, the AI key or the sync passphrase. | Latch also when a non-empty probe of the sync or AI keys is found on leaving the keychain. | not started |
| A1c-3 | Low | The restart file accepts quick-connect text the session file refuses, and is not written with the private-file helpers. | Run `clean_quick_text` in `TabRecord::new` and `parse`. Use the private write. | not started |
| A1c-4 | Low | Part files of a background picture download that died stay until "Remove pack". | Sweep stale parts at the start of `Job::start`. | not started |
| A1c-5 | Low | A URL password that starts with digits and has a slash is not stripped. | Treat it as userinfo when the head is not a plausible host, or prefer stripping for ssh and sftp. | not started |
| A1d-1 | Low | A "wait for the files view" request stays armed for five minutes after the connect fails. | Clear both requests when the dock or connect fails or closes. | not started |
| A1d-2 | Low | Folder and file checks run on the UI thread for user-chosen paths. A slow share freezes the window. | Run them on the background executor and show "Checking...". Count folders off-thread for a drop. | not started |
| A1d-3 | Low | The first-run shell hint is lost for the session if its window closes while the toast is up. | Reset the static when the Root that holds the toast is dropped. | not started |

### Prod Shield

| ID | Sev | Problem | Fix idea | State |
|---|---|---|---|---|
| A1g-14 | Low | Start-up input of a Production bookmark is not checked. It is documented in `docs/usage.md`. | Ask once at connect time when the start-up input hits the firewall. Needs a question in the connect flow. | not started |

### UI and Settings

| ID | Sev | Problem | Fix idea | State |
|---|---|---|---|---|
| B3-13 | Medium | Partly done. File picker failure texts no longer show the system error. Settings footers still differ by page, and the chosen picture is not shown in the preview. | One footer rule for all pages. Show the chosen picture in the preview. | not started |
| B3-12 | Low | Partly done. The Shared chip text is fixed. The chip still sits over "Cancel all" and the Zoomed chip, and counts tabs, not users. | One chip in the pane header. Count users. | not started |
| B1-17 | Low | The disconnected-pane bar and the keychain bar are two lines over the terminal. | Shorten the keychain text to one line, for example "Waiting for the system keychain. Unlock it there, or Cancel." | done in scrub 3 (`fix/scrub3-words`, in review) |
| B3-15 | Low | Copy and paste are Ctrl+Shift+C and Ctrl+Shift+V on Windows. Ctrl+C is an interrupt. | Copy on Ctrl+C when a selection exists. | not started |
| S5-1 | Low | Seen on screen (Windows, 1280x960). The summary beside a closed "Advanced" fold (Background, Terminal) runs past the right edge and is cut mid-word, with no ellipsis. | End it with an ellipsis, or wrap it. | done in this PR |
| S5-2 | Low | Seen on screen. The Appearance preview card's caption overlaps the last preview line ("err: denied"). | Give the caption its own row below the preview. | done in this PR |
| S5-3 | Low | Seen on screen. In a narrow pane the header hides the title, and the pane colour mark sits over the "W" of "Watch only". | Keep the colour mark in its own slot; drop "Watch only" to its icon before it overlaps. | done in this PR |
| S5-4 | Low | Seen on screen. Transfer history with nothing in it says "No transfers yet" in its header and "No finished transfers yet." in its body (R1: one message). | Keep one of the two. | done in this PR |
| S5-5 | Low | Seen on screen. Deleting one folder asks "Delete 1 item?", then the status says "Deleted 2 items." (the folder and the file in it). | Count what the user picked in both, or say "1 folder (2 items)". | done in this PR |

## Follow-ups from the streams

| ID | Sev | Problem | Fix idea | State |
|---|---|---|---|---|
| F1 | - | The Files tab strip in a narrow left panel cuts "This computer", "Server" and "Transfer history". | Shorten or scroll the tab strip. | not started |
| F2 | - | The shell-integration toast wraps to two lines and covers the sidebar search. | One brief line. Move or shorten it. | not started |
| F3 | - | The sidebar Layouts footer shows only with the Bookmarks panel. | Show it with every panel, or give it another way in. | not started |
| F4 | - | "Reconnect all" opens each connection's usual questions one after another. | One shared question for host key or password for all of them. | done in scrub 3 (PR 448, `fix/scrub3-reconnect`) |
| F5 | - | The B3-17 "Save as bookmark?" fix was not seen on screen. The screenshot in the finding shows an older bookmark for another port. | Look again on a screen. | not started |
| F6 | - | The Keybindings page keeps its first fold open because e2e scripts click its rows. | Close every fold by default. Update `scripts/e2e-paths.sh` (needs a Linux run). | not started |
| F7 | - | The Appearance theme list is not bounded (the Quick commands and Profiles lists neither). | Give the list its own scroll area. | not started |
| F8 | - | The Settings page height test is an estimate. The UI guard dump has no page height guard. | Add a content-height probe to `settings_ui/layout_sweep.rs` (Linux only). | not started |
| F9 | - | The "Discard changes?" question has Discard and Cancel buttons. "Keep editing" was wanted. `ConfirmSpec` has no cancel label. | Add `cancel_label` to `ConfirmSpec` and use "Keep editing" in the quick command question. | done in scrub 3 (PR 452, `fix/scrub3-editor-vault`) |
| F10 | - | Import and export file paths in Settings (Updates and sync) are typed fields with a picker beside them. | Make them picker-only, as the picture and sync file are. | not started |
| F11 | - | B3-7: the one-time toast on the first quit after the setting change was not checked. | Check it on a screen. | not started |
| F12 | - | The palette entry "New quick command" (B3-6) was left to stream 8 and is not confirmed. | Check it exists and closes Settings when saved. | not started |
| F13 | - | An inline jump host's own Port field (`HopForm`) is still prefilled with 22. | Empty with "22" as the placeholder, as in B3-14. | done in scrub 3 (PR 452, `fix/scrub3-editor-vault`) |
| F14 | - | A sync that deletes a password does not delete it from the shared file or other computers. | Add a choice to do that, and a model of it. | not started |
| F15 | - | `specs/Sync.tla` (`DelSecret`, `Kept`, `KeptDeleteStays`) has not been run in TLC. | Run TLC where Java is available. | not started |
| F16 | - | `ssh other-host 'rm -rf /'` is not looked into by Prod Shield (the other host is not marked Production). | Document it, or look into `ssh` command text for rules. | not started |
| F17 | - | Multi-line SQL typed over several lines is judged line by line (a `WHERE` on the next line does not clear the first line). | Join continuation lines before the check. | not started |
| F18 | - | Keys of a multi-key sequence written by a path other than `type_input` or `View::send` are not in the typed-line record. | Route those writes through the record. | not started |
| F19 | - | The "PROD limited" badge can flicker in a pager or editor started from a shell. Left as is under D7. | Decide whether to smooth it. | not started |
| F20 | - | A2-2: the main `~/.ssh/config` file itself is still read whole. | Add a size cap if wanted. | not started |
| F21 | - | gpui 0.2.2 keeps the X11 client state borrowed across `should_close` and `close`. Other callbacks that reach the platform from there could panic the same way. | Upstream fix: drop the borrow before calling them. | not started |
| F22 | - | The crash report has no backtrace (release builds have no symbols). | Add a redacted short one if release builds ever keep symbols. | not started |
| F23 | - | Fuzz: no regression seeds for the fixed A2-1 and A2-2 crashes. The `ssh_config` target still keeps the scratch-directory `Include` filter. | Add `fuzz/seeds/<target>/` inputs, then let the target allow `Include` outside the scratch directory. | done in scrub 3 (PR 446, `test/scrub3-fuzz`) |
| F24 | - | Fuzz: `bookmark_import` runs at about 76 execs/s because the store opens per input. | Add a parser-only target. | done in scrub 3 (PR 446, `test/scrub3-fuzz`) |
| F25 | - | Fuzz: corpus caches may grow. | Run `cargo fuzz cmin` weekly if they do. | not started |
| F26 | - | Fuzz and build-only workflows have not run on the CI server. Cache keys and the `cargo-fuzz` cache path are unverified. | Watch the first runs and fix. A repeated 10 s timeout on `term_stream` on an idle runner is a real finding. | not started |
| F27 | - | UI guards: rows for inline controls, the Files bar "..." menu, `like` twins and the dialog place table are hand-kept. A new inline control nobody recorded is not noticed. | Derive them from the code where possible. | not started |
| F28 | - | Remote desktop: horizontal wheel events are not forwarded (RDP wheel flag, VNC buttons 6 and 7). | Forward them. | done in scrub 3 (PR 453, `fix/scrub3-rd-view`) |
| F29 | - | VNC: Ctrl+Alt with a mouse click does not carry the two modifiers (A1f-8 trade-off). | Carry them for clicks when both were held before the click. | not started |
| F30 | - | RDP fast-path output (0x0405) is off. | Try it against a real Windows server, xrdp and FreeRDP, then turn it on. | not started |
| F31 | - | Remote desktop was tested only on mock servers: liveness probe, Unicode keys, AltGr, wheel sizes, paste notice. | Check against a real Windows RDP server, xrdp, TigerVNC and x11vnc. | not started |

## Notes

- On-screen check on Windows (2026-12-18, build of 9f24999a, one window at 1280x960): the app Menu with its groups and the Text size submenu (back row and Escape), the terminal menu, Settings (focus in search, Tab and arrow keys through the page list, Background style cards and picture row, Advanced fold), the bookmark menu, the bookmark delete question (Enter deletes), an SSH connect, Split right and Split down on the same host with the "Shared connection reused." notice once, the pane header (Watch only, Float, Dock, Snap), the Files Server view and its delete question (Enter deletes) and Transfer history all worked as intended. A too-narrow Split right shows a one-line notice instead. S5-1 to S5-5 were found there. B3-12 (Shared chip over "Cancel all") and F1 (Files tab strip cut) were seen as described. Not looked at on screen: reconnect, Prod Shield, the vault questions, remote desktop.
- Count at writing: 1 Medium (partly done) and 30 Low findings, and 31 follow-ups. The rows now number 31 Low (S5-1 to S5-5 included); S5-1 to S5-5 are done in this PR, so 26 Low remain open.
- Scrub 3 (2026-12-20) closed A4-6, A5-1, B1-17, F4, F9, F13, F23, F24 and F28 (State column names the merged PR, or the branch for B1-17; the item files `fix-scrub3-*.md` and `test-scrub3-fuzz.md` say how). F5, F11 and F12 still need a look on a screen; the scrub 3 leftovers are in `scrub3-followups.md`.
