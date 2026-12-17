# Bookmark editor opens on the basics, the rest is folded

- Session: Windows
- Branch: `feat/bookmark-editor-short`
- State: in review
- Started: 2026-12-17
- Replaces: new
- Follows: none
- PR: (to be filled in)

New-user critique of v0.2.1, item #2 (E4, V1, V13).

What changed:

- A new SSH bookmark opens on Title, Type, Host, Port, User name and one "Log in with" choice
  (Automatic, Password, Key file, SSH agent) with the rows it needs: Password (where it is kept, Show what
  I type), Key file with Browse, the key passphrase. The choice only sets the stored method list and the
  agent switch (`form::set_auth_choice`); key file, certificate, agent socket and saved secrets are not
  touched. A bookmark with a custom method order shows no choice selected and says where to edit it.
- Details, Appearance, Session log and Advanced are folds, closed for a new and for a saved bookmark
  (chosen: stay folded, show a one-line summary of what is set, for example "Jump host: bastion · 2
  forwards"; Save or Test opens the fold holding the field that stopped it). Advanced (SSH) holds the
  login method order, certificate, agent and agent socket, jump hosts, proxy, keepalive, legacy
  algorithms, X11, agent forwarding, terminal type (with a short list), start directory, startup input,
  environment and port forwarding. A local shell opens on Title, Type, Shell; its Advanced holds
  arguments, start folder (with Browse), startup input and environment.
- V13: the user name is optional for an SSH bookmark, as in quick connect. The tab asks for it after
  the host key (`connect::mapping::endpoint_of_session` sets `ask_user` when neither the bookmark nor
  ssh_config names a user). No saved password is loaded for such a bookmark (`connect::flow`), because a
  saved password belongs to a user name. The line under the form that names the first problem has its
  height reserved, so the form does not move when it appears; field messages stay under their field.
- `scripts/lib-editor.sh`: the Tab walk to the Password field is now 2 stops from User name (no
  fold to open).

Tests: unit tests in `editor/form.rs` (basics per type, auth choice and rows, fold summaries, folds
per type, which fold holds which field, user optional) and `connect/mapping.rs` (empty user asks).
Not covered: how it looks (screens are checked by the lead), the gpui layout (no gpui test), and
e2e scripts (Linux only): `e2e-app.sh` and `e2e-keychain-wait.sh` use the changed Tab walk; `e2e-app.sh`
also clicks the Unlock button by pixel and crops the Host/User rows for a no-red check.
Telnet, serial, RDP and VNC still show their whole connection section and fold only Details,
Appearance and Session log.

## Follow-ups

- Split the telnet, serial, RDP and VNC connection sections into basics and Advanced.
- A bookmark with no user name has no saved password; the editor still shows the Password row for it.
