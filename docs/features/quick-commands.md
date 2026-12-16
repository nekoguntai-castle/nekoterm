# Quick commands

Saved text sent to the active pane. Code: `quick_run.rs` (the pure decisions), `root/quick.rs` (delivery), `settings_ui/quick_commands.rs` (the Settings page), `nekoterm-store` `quick_commands.rs` (storage).

**Quick commands** (`quick_run.rs` the pure decisions, `root/quick.rs` the delivery, `settings_ui/quick_commands.rs` the
editor, `nekoterm-store` `quick_commands.rs` the storage): saved text (a name, the text, "press Enter at the end", a
description) managed in Settings, Quick commands (add, edit, duplicate, delete after a question, reorder with the buttons or
Alt+Up / Alt+Down; the text is shown in a monospace multi-line field with the line "In most shells each line runs as it is sent."). Run
from the palette ("Run quick command: <name>", found by name and description) or with the action `run_quick_command:id=<id>`,
which is `external`: a chord bound to it in an imported file asks before its first run, showing the whole text, and the
confirmation is bound to the command's id and content, so an edit asks again. A run sends the text to the ACTIVE pane
through the paste path (the pane's own bracketed-paste mode), then Enter if set. It is **refused with a toast and nothing is
sent** when the pane has ended or is connecting, shows a prompt of the app (password, passphrase, host key, login) or the
program in it asked for a hidden answer. It asks once ("Run 'name' (N lines)?") when the
text has a line break, and a command that came from an import (never reviewed here) asks before its first run whatever it
holds; the reviewed mark follows the content (a text typed over a reviewed command in the app stays reviewed, an edit of an
unreviewed one does not review it, a rename changes nothing, an import that changes the text clears it).
**What the question shows is exactly what is sent, all of it** (`quick_review.rs`, stated at the top of `quick_run.rs`): the
text is listed in a scrolling area, every line, a long line wrapped into continuation rows and never cut, with "N lines, M
characters" above it; runs of spaces are counted (`⟦40 spaces⟧`), tabs are `⟦tab⟧`, and every character that cannot be seen
(controls, other spaces, zero-width and format characters, Hangul fillers, tag characters, variation selectors, a combining mark
with nothing before it) is written as `⟦U+XXXX⟧`. The text is read again at run time and refused as damaged when it breaks the
store's rules; control characters other than line break and tab never reach the pane. A held key never repeats a shortcut
that reaches beyond the window: one press is one run. The palette scrolls so the selected row is always on screen.
Under broadcast it reaches the receivers of a paste, after ONE question naming the count when the text has a line break or
presses Enter (receivers that are not eligible, or whose program asked for a hidden answer, are skipped and the toast says
how many). The command is read from the store by id when it runs; what the question showed is what is sent: if the command was
edited, deleted, or another pane became active while the question was open, nothing is sent and a toast says why. A deleted
command leaves its palette entry or binding harmless: it says "That quick command no longer exists." and offers to remove the
binding. The text is never in a toast, log or error (names and counts only). Not built: variables or prompts in the text,
per-bookmark commands, folders, a side panel, sharing, an `send_text {text, enter}` action (`docs/TRACKER.md`).

**Settings stays in step with the store.** An open Settings, Quick commands list reads again when quick commands change in another window, by a sync pull (manual or automatic) or an import. The editor remembers the stored fields it was filled from, and Save replaces the stored command only if it still has them (`update_quick_command_if_unchanged`, one transaction). If it changed meanwhile, nothing is written: the editor says it was changed somewhere else and offers "Load stored version" (takes the stored fields, dropping what was typed); the next Save replaces it knowingly, and Cancel keeps the other version.
