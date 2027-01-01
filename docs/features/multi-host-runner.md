# Multi-host runner

Runs one command on several SSH bookmarks without opening a tab for each, and compares the results.
Open it from the side toolbar's More menu or the command palette ("Multi-host runner...").

## Use

1. Type a command, or pick one from **Quick commands**.
2. Select hosts. The list can be filtered by text, folder, environment and tag. A run takes 128 hosts
   at most.
3. Set how many hosts run at once (1 to 32, default 8) and the time limit per host (default 30 s).
4. Select **Run** and check the question, which lists the command and the hosts.

Each host shows its status, time and output. **Diff** compares a host with a baseline, which is the
most common result or a host you choose. Results can be copied, exported as Markdown, JSON or CSV, or
opened in the Fleet Diff drawer. Secrets that NekoTerm recognises are removed from all of these.

## Rules

- **Host keys** are always checked strictly, on jump hosts too, whatever the bookmark or ssh_config
  says. A key that is not in known_hosts, or has changed, fails that host. Connect to it in a tab once
  to check and save the key.
- **Nothing is asked during a run.** Saved passwords and the SSH agent are used. A host that needs
  other input fails by itself. Locked saved passwords have to be unlocked before the run starts.
- **Watch only:** a host with a Watch only pane open in any window is left out.
- **PROD:** hosts marked as production need the danger confirmation, which can also leave them out,
  and the command rules for production apply.
- The bookmark, its PROD mark and Watch only are checked again just before each host starts. If one
  changed after the question, that host is not run.
- **Closing** the dialog or the window stops the run: hosts still waiting never start. Hiding the
  window does not stop it.

## Limits

- Stopping or a time-out closes the connection. It cannot end a command that has already started on the
  server, so such a host shows "(may still be running)", and a retry names it.
  The runner remembers this for the same command and host while the dialog is open, not after it closes.
- A server that closes the connection's channel while a command keeps running looks like a normal end.
- Each host keeps up to 64 KiB of output.
- A connection is shared with an open tab only if that tab also checks host keys strictly. Otherwise
  the runner signs in again.
- If the system keychain is locked, the desktop may show its own unlock window during a run.
- Results opened in the Fleet Diff drawer can be read by MCP clients that may read Fleet Diff.

## Code and tests

`nekoterm-core/src/ssh/multi_exec.rs` (the engine, no UI), and in `nekoterm/src`: `multi_runner.rs`
(selection, rules, exports), `multi_runner_connect.rs` (checks and sign-in per host) and
`multi_runner_ui.rs` (the dialog). `scripts/e2e-multi-runner.sh` runs it against the SSH fixture.
