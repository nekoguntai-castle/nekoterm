# Mosh and Eternal Terminal

A terminal session that survives a laptop's sleep, a change of network or a lost connection. NekoTerm has both
clients built in. The server runs the ordinary `mosh-server` or Eternal Terminal server (`etserver` and `etterminal`).
NekoTerm starts the session over SSH, closes that SSH connection and then talks to the server directly.

## Choosing it

- In the bookmark editor, under **Options**, choose **Session**: SSH, Mosh or Eternal Terminal.
- In quick connect, choose **Session** for an SSH address.
- On the command line: `nekoterm ssh --mosh user@host` or `nekoterm ssh --et user@host`.

The bookmark can also set:

| Field | Meaning |
| --- | --- |
| UDP ports (Mosh) | The port, or the range such as `60000:61000`, the server picks from. Your firewall must let it in |
| Server port (Eternal Terminal) | The TCP port of `etserver`, 2022 unless changed |
| Server program | The path of `mosh-server` or `etterminal` when it is not on the host's `PATH` |
| Session address | Where the session goes when it is not the address SSH used, for example behind a jump host |

Logging in is plain SSH: the same keys, passwords, jump hosts, proxy and host key checks. Mosh needs UDP to reach the
server, and Eternal Terminal needs its TCP port; a jump host or proxy carries only the login.

## What the server needs

- Mosh: `mosh-server` and a UTF-8 locale. A port of the UDP range open in the firewall.
- Eternal Terminal: `etserver` running and its TCP port open, and `etterminal` for the user.

## What is different from plain SSH

| | Mosh | Eternal Terminal |
| --- | --- | --- |
| Scrollback | none: only what is on screen. Use `tmux` or `less` on the server | as usual |
| Lines that scrolled by while away | may be missing, also in the session log | none missing |
| Port, X11 and agent forwarding | off | off |
| Files pane | works, over an SSH connection of its own | the same |
| tmux control mode, in-band file transfer | not available | as usual |
| A new tab or split | a new session | a new session |
| Restored tabs | start a new session | start a new session |

Saved port forwards are not started. After connecting, the tab offers **Open forwards over SSH**, which opens a plain
SSH tab with them. The multi-host runner and the MCP tools that run commands always use plain SSH.

## When the connection is lost

The tab says how long nothing has come from the server. A Mosh or Eternal Terminal session then waits; NekoTerm does
not reconnect it. After a minute a Mosh tab offers **Start a new session**. The old server keeps waiting for a client
that will not return: stop it on the server if you do not want it there.

If nothing answers when the session starts, the tab says which address and port did not answer, and offers **Try
again** and **Connect with plain SSH**.

## Safety

- The key of a session is passed over SSH, kept in memory only and wiped when the session ends. It is not logged.
- A bookmark that was imported or changed elsewhere asks before it runs, and shows the server program and the session
  address it sets.
- A bookmark made by a newer NekoTerm with a session this one does not know is not connected.

## Limits

- The Eternal Terminal client speaks protocol 6; tested against server 7.1.1. Mosh was tested against `mosh-server`
  1.4.0.
- No `mosh://` links.
- Quick-connect history keeps the address, not the Session choice.
- `--mosh` and `--et` are not passed to a NekoTerm of an older version that is already running.
- Only Linux has been run. Nothing was run on Windows or macOS.
