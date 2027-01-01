# Flight recorder

A timeline for each tab: shell commands, file operations, connection events, approved AI and MCP
actions, and your own notes. Open it from the side toolbar's More menu or the command palette ("Toggle
flight recorder"). It shares the bottom drawer with Fleet diff, so only one of them is open at a time.

## Use

- Filter by kind, by **Failed only** or by text. Select an entry to see its details.
- **Jump to scrollback** scrolls the terminal to a command.
- **Add note** puts a note of your own in the timeline.
- **Undo** is offered for a rename and for a save in the built-in editor.
- **Export postmortem...** and **Copy Markdown** write the timeline out as Markdown.
- **Save as Quick Command...** saves the selected commands. Check the text for passwords first.

Commands appear only with [shell integration](shell-integration.md) on. File operations and connection
events do not need it.

## Privacy

- The timeline is kept in memory only. It is gone when the tab closes, and nothing is written to disk
  unless you export it.
- When a command reads hidden input, such as a password, neither the command nor its output is kept.
- Secrets that NekoTerm recognises are removed when an entry is stored. No such list is complete, so
  read an export before you share it.
- In a Private tab, exports leave out the host's known names and address, and commands cannot be saved
  as a Quick Command.
- Whether input is hidden is checked when NekoTerm reads the shell's output. If it falls behind on a
  busy computer, a command that ran just before a hidden prompt can be stored as hidden too.

## Undo

Undo runs only on the connection the change was made on, and only if the remote file has not changed
since. A renamed file is compared by type, size and time, which cannot tell a replacement with the same
values apart. Undo is not available while the host is Watch only, and it asks first if the host is
locked as production.

## Limits

500 entries per tab, of which at most 200 are file operations. 4 KiB or 64 lines of output per command.
16 undo copies per tab, 256 KiB each and 2 MiB together. The oldest go first.

## Code and tests

In `nekoterm/src`: `flight_recorder.rs` (the timeline and exports), `flight_recorder_panel.rs` (the
drawer), `root/flight.rs` (what is recorded, undo) and `files/flight_undo.rs`.
`scripts/e2e-flight-recorder.sh` runs it in the app.
