# Scrub 3 dialogs: Import opens on Import, Sync dialog layout, full-disk and offline transfer messages, damaged sync file

- Session: Windows
- Branch: `fix/scrub3-dialogs`
- State: in review
- Started: 2026-12-20
- Replaces: new (also the A4-6 row in `docs/tracker/docs-scrub2-followups.md`)
- Follows: none
- PR: (placeholder)

Scrub 3 stream 7. Items:

- B3-1: "Import bookmarks..." (sidebar, Welcome) opens the Import / export dialog on the Import tab with the file field focused (`DialogKind::ImportBookmarks`, `StartTab`). The palette entry still opens on Export. Clicking a tab focuses its file field. The Import placeholder says "Path to the file to import".
- A2-1 + B1-8: the Sync dialog's error (and the "Decrypting..." note) is drawn under the scrolling form, next to the buttons, so it cannot be cut off. The column and field holders no longer ask for `w_full` (a percentage under a parent whose width is not settled left the fields at their 120 px minimum).
- A2-2 + A4-6: `SftpError::LocalDiskFull` (from `ErrorKind::StorageFull`) and `SftpError::no_space()` (local disk, or the server's generic failure on write / close / fsync). The failed row names the file and the room still needed when the size is known, and its button reads "Remove partial file" (the old Remove, which already deletes the partial file).
- A2-3: while the Files pane is offline, a line above its status line says how many transfers wait for the connection (the transfer list under the disconnect banner was out of sight).
- A2-5: `SyncError::Damaged` (not JSON, cut short, bad encoding). The dialog says "The sync file is damaged or incomplete: <file name>. ..." and no longer shows the parser's text. There is no Details pattern in this dialog, so the parser text is not shown anywhere (it stays in the error's Debug/Display for logs).

Tests: unit tests in `nekoterm-core` (`a_full_disk_is_told_apart_from_other_failures`), `nekoterm-store` (`a_garbled_or_cut_short_sync_file_is_damaged_not_a_parser_message`), the app (`a_full_disk_names_the_file_the_room_and_offers_to_remove_the_partial_file`, `an_offline_pane_says_what_transfer_is_waiting`, `a_damaged_sync_file_says_so_with_its_name_and_not_the_parsers_text`, `the_import_entries_open_on_import_and_the_export_entries_on_export`, dialogs `can_open` / `backdrop_dismisses`). gpui tests that need Linux (`the_error_line_is_on_screen_and_the_fields_use_the_dialog_width`, `import_bookmarks_opens_on_import_with_the_file_field_focused`) were written but not run on Windows.

Not covered: the real field width and error position on screen (a screenshot in the Linux container), a full disk against a real tmpfs, the automatic sync's message (it has no file name: it calls `describe_sync_error`), and whether other SFTP servers answer a full disk with something other than the generic failure.

## Follow-ups

- The sync preview step and the Failed step still use `w_full` columns; they hold no fields.
- The Files pane's own transfer list sits under the disconnect banner (`ssh_view.rs` draws the banner over the pane); the one-line summary works around it. Reserving the banner's height in the pane would fix the cause.

Review round (same branch): the server's "disk full" is shown as fact only after `statvfs@openssh.com` showed no room (`SftpError::ServerFull`, made in `engine.rs`); otherwise "The server refused the write. It may be out of room". `plain_error` handles a full disk in every place (folder files, tree report, retry row, upload toast, remote edit). `ErrorKind::QuotaExceeded` is the local case. `Row::clear_error` clears the text and `no_space` together. `SyncError::Damaged` only for JSON syntax/EOF and bad base64; JSON of another shape is `InvalidFile`. Palette entry `import_bookmarks`. The offline line counts running, queued and retrying rows only. The allow-list line `no-way-in | import_export` is debt: Export alone has no menu entry.
