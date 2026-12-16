# Implicit-state audit 5 phase 3: AI panel labels (item 20)

- Session: Windows
- Branch: `fix/audit5-p3-ai-labels`
- State: in review
- Started: 2026-12-16
- Replaces: new
- Follows: none
- PR: (set when opened)

Findings G6, G7, G8 of audit 5, one commit each, all in `crates/nekoterm/src/ai_panel.rs`.

## Notes

### G6: terminal context label

The transcript turn said "(with terminal context)" whatever was sent. `attach_context` now returns
the text and whether its start was cut to the 8 KiB limit; the turn says "(with the last 8 KiB of
the terminal context, sent with this message only)" when cut and "(with terminal context, sent with
this message only)" otherwise (later requests carry only the "[terminal context omitted]" marker).
Test: `a_cut_terminal_context_is_labelled_as_cut_and_as_this_message_only` (failed on the old label
before the fix).

### G7: endpoint in the provider-change line and header

When only the endpoint changed, both sides of "Earlier messages were with X; they are not sent to
Y" were the same text. Each side now adds "at scheme://host[:port]" when the endpoints differ; the
header's second line shows the same. `endpoint_origin` drops the path, user name and password (a
token may be in them). Test: `a_provider_change_line_names_the_endpoint_when_only_the_endpoint_changed`
(failed before: identical both sides).

### G8: MCP tool list and output labels

The loaded tool list was keyed by server id only; editing the command or arguments left the old
tools clickable. `LoadedTools` keeps the command and arguments of the listing; the panel shows it
and keeps it in `prune_mcp_tools` only while the server still has them. The output box says
"MCP output from <server> / <tool>". Test: `a_tool_list_is_not_current_after_the_command_or_arguments_change`
(failed before the fix on the command change). The existing gpui tests for MCP loading and output
(`cfg(not(windows))`) were updated for the new types and were NOT run on Windows.

Not covered: none of the labels were seen on screen.

## Follow-ups

- <none yet>
