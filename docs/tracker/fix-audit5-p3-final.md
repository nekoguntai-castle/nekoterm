# Implicit-state audit 5, last piece: import fix-ups (D10), tracker drift and the audit 5 fold (B4)

- Session: Windows
- Branch: `fix/audit5-p3-final`
- State: in review
- Started: 2026-12-16
- Replaces: new
- Follows: none
- PR: <number, once opened>

D10: after an import the two settings fix-ups (a material that arrived without an opacity stays
see-through; shortcut approvals whose binding the import removed or changed are dropped) were two
separate writes whose failure was ignored (`let _`). They are now one write (`import_fixups`), and a
failed write adds a warning to the import result (`fixup_warning`, no cause text) that the result
box shows. A sync pull needs no backdrop repair: `ui.window_backdrop` and `ui.window_opacity` are not
on the exchange list (`is_exchanged`, pinned by a test), so a pull cannot bring a material without
an opacity; the shortcut-approval clean-up already runs after a pull.

Tests: `import_export::fixup_tests` (3). The first two failed against stubs (no fix-up done, no
warning) and pass now; the third pins the premise about sync.

B4: `docs/TRACKER.md` rows that still said in flight or in progress for merged work now say merged
(X11 forwarding UI, PR 45; SFTP browser, split panes, batch input and shell integration in Build
order; macOS parity, merged with the v0.1.0 bundle). The audit 5 item files and the audit 4 fold's
own file were folded into a second "Folded item files" section with their PRs; open follow-ups are
carried to "Follow-ups". Two `docs/ui-design.md` slices that said in progress now say merged.

Not covered: the import fix-up write is not made to fail in a test (the store has no fault hook);
the warning wording is pinned only as far as "not repeating the cause".

## Follow-ups

- Fold again once there are more than ten item files; this file is the first to go.
