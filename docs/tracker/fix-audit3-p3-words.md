# Audit 3 words stream: counts and words say what they count, guesses show as guesses

- Session: Windows
- Branch: `fix/audit3-p3-words`
- State: in review
- Started: 2026-12-10
- Replaces: new
- Follows: none

- Item 19 (N6, N7, N9, N10, N11, S10, S11, S9): counts and words. Fleet Diff badge names panes
  not compared and exit-code-only matches; transfer counts say "in all windows" and how many are
  paused; the hidden-files count follows the filter; the broadcast chip and bar share one count;
  "Copy last output" says why it copied nothing; a trigger flood says "+N more alerts"; the Tabby
  importer warns for each port forward it skips.
- Item 20 (S7, S8): guesses shown as guesses. A backslash-continued command is read whole when no
  prompt marks exist; a Production pane whose firewall has to guess shows "limited" (driven by
  whether the read used a prompt mark, not by whether marks were ever seen); the port-forwards
  dialog says "from bookmark" or "this session only" (read from the store when it opens) and can
  save a session-only forward to the bookmark.
- Review fixes: the pre-Enter check runs on the cursor row alone, the joined text and every row
  suffix (output ending in a backslash cannot hide the command); only an odd number of trailing
  backslashes continues a line; the shield tokenizer drops backslash-newline; saved-forward dedupe
  ignores the name; `last_output` has its own reason for a reset screen.

Not run here: the gpui `cfg(not(windows))` tests (CI).

## Follow-ups

- A notification flood with no later notification still leaves no trace (nothing carries the count).
