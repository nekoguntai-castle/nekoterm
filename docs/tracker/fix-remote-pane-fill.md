# SSH, telnet and serial tabs see-through

- Branch: fix/remote-pane-fill
- State: in review
- PR: not opened yet

The SSH pane (`ssh_view.rs`) and the telnet/serial pane (`streams/view.rs`) painted their theme background fully opaque behind the terminal, so with Translucent or any opacity below 100% a remote tab stayed solid while a local shell was see-through (the owner's original report: "the shell window for a session doesn't have the opacity"). Their fill now follows the window opacity, and is left out behind a live terminal in a see-through window (the terminal paints its own fill; two layers would look solid). `TermSettings::host_fill`, unit-tested.
