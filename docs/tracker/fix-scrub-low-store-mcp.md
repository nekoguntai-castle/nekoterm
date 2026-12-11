# Bug scrub 1, fix PR 9 (first half): low findings in store, SSH auth and MCP

- Session: Windows
- Branch: `fix/scrub-low-store-mcp`
- State: in review
- Started: 2026-12-10
- Replaces: new
- Follows: none
- PR: <number, once opened>

Findings fixed: A-4, C-2, C-3, C-4, C-6, F-3, F-4, F-5, F-6 (bug scrub 1). Each has a failing test
committed before its fix.

- A-4: when the key cap (5 attempts) is reached the tried list says "key limit of 5 reached; the
  remaining keys were not tried". Preferring agent keys that match an `IdentityFile` is not done.
- C-2: native import skips bookmarks, groups and themes whose id fails `valid_id` (reported as invalid);
  `bookmarks::validate` refuses such ids for every write path.
- C-3: `Vault::change_master_password_report` leaves a row that does not open under the old key
  exactly as it is (not deleted) and returns its key; the Secrets dialog says how many stay unreadable.
- C-4: `Store::bulk_create_in_new_group` and `bulk_create` make the SSH-config import one transaction.
- C-6: native import files are capped at 64 MiB (was 256 MiB). No bookmark-count cap.
- F-3: `MCP_INITIALIZE_TIMEOUT` is 45 s (first `npx -y` / `uvx` run downloads the server).
- F-4: stdin writes run on a writer thread; no ack within `MCP_WRITE_TIMEOUT` (10 s) kills the child.
- F-5: `parse_mcp_servers_lenient` keeps valid entries; invalid ones are shown in the dialog and kept
  in the stored text on save; an unreadable list is never written over.
- F-6: the AI context keeps the last 8 KiB of the output with an "[earlier output omitted]" marker.

## Follow-ups

- A-4: order agent keys so those matching `IdentityFile` go first.
- C-6: a bookmark-count cap on native import.
