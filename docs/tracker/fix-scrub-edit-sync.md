# Bug scrub 1: edit save-back, folder sync deletes, fsync on replace, private temp files, session snapshot

- Session: Windows
- Branch: `fix/scrub-edit-sync`
- State: in review
- Started: 2026-12-10
- Replaces: new
- Follows: none
- PR: <number, once opened>

Fixes from the 2026-12-10 bug scrub, each with its failing test committed first:

- B-1: save-back of an edited remote file always compares the content hash first (the file is capped
  at 10 MiB, `RemoteBaseline::needs_content_check`); it used to do so only for a save within 2 s of
  the download. Size and mtime stay as a first check that can only add a conflict. A download whose
  size or mtime moved while it was being read is refused (`RemoteBaseline::from_download`) instead
  of opened with a possibly mixed copy.
- B-2: Compare & Sync deletes carry what the scan saw (`PlannedAction::scanned`); right before a
  local or remote delete the item is looked at again and left alone when its kind (folder, file,
  link), size or mtime changed, and a folder that keeps such a child is left alone quietly
  (`changed_since_scan`, `local_remove_rel_checked`, `remote_delete_scans`, `KeptTracker`). The sync ends with a
  warning toast naming how many items were left alone.
- B-3: Unix `create_private` removes its temporary file when the write or the flush fails.
- B-5: a transfer that replaces an existing file fsyncs the new data before the publishing rename,
  also with the default options (local files and server files).
- G-4: a failed session-snapshot write is logged and its generation is not recorded as written, so
  the same snapshot can be written again (`sync_file_gen`, `remove_gen`).

Notes: verified on Windows ARM64 except B-3 and the Linux-only Edit tests, which run in Linux CI.

## Follow-ups

- B-2: overwrites by Compare & Sync (an upload or download over a file that changed after the scan)
  are not re-checked; only deletes are. The transfer engine would need a per-file expected stamp.
