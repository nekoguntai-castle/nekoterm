# Bug scrub: low batch, terminal and platform findings

- Session: Windows
- Branch: `fix/scrub-low-term-platform`
- State: in review
- Started: 2026-12-10
- Replaces: new
- Follows: none
- PR: not opened yet

Fixes from the first bug scrub (second half of the low batch). Each has a regression test that
was committed and seen failing before the fix.

- D-3: link hover keeps a shared reference to each cell's hyperlink instead of copying its URI
  while the terminal lock is held.
- D-4: a name-collision question nobody answered is not asked again for the rest of the batch
  (one timeout per sink, not one per file).
- D-7: the patched alacritty `Row` no longer panics on `IndexMut` or range indexing past the end
  of a compacted history row (vendored patch file and note updated).
- E-2: the Linux and macOS update scripts start the old version again when the update fails
  after the app has exited.
- E-3: the `xdg-open` fallback for "edit locally" opens only text types (allow-list) and refuses
  the rest when no GUI `$VISUAL`/`$EDITOR` is set.
- E-4: "Edit as JSON" opens the file in an editor, not through the file manager.
- E-5: the PTY writer thread is woken when the child ends by itself.

E-2 (Linux script test), E-3 (the `editor_command_with` test) and E-5 run only on Unix; they
have not run on the Windows development machine, only on Linux CI.

## Follow-ups

- D-4: an "apply to all" answer and an asynchronous question would remove the wait for the
  first unanswered question too.
