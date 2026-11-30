# The disconnect banner

When a remote session (SSH, telnet, serial) ends or fails to connect, the pane keeps its content and shows a banner at the bottom
with the reason in plain words and three actions. Local shells keep their own status line and are not changed.

## The reason

The banner is coloured by what happened: the error colour for a failure, a calmer colour for a normal end (the server closed the
connection, the remote program ended, you cancelled). The reason is chosen from the error type, not from the text of a message:

| Shown | When |
|---|---|
| Wrong password or key not accepted | every authentication method was refused |
| The private key could not be used | wrong passphrase or an unsupported key file |
| Host not found | the name did not resolve |
| Connection refused | the host answered and refused the port |
| Timed out | nothing answered in time |
| The host cannot be reached | no route, or the network is down |
| Host key changed | the key differs from the one in known_hosts; NekoTerm did not connect (the strict handling is unchanged: a changed key is never accepted by retrying) |
| The host key was not accepted / is marked as revoked | the key question was refused, or the key is revoked |
| The server closed the connection | a normal close from the other side |
| The connection was lost | an established connection broke |
| Serial port unplugged / not found / in use | the device went away, is not there, or another program holds it |
| Jump host N: ... | a jump host failed, with its own reason |

Anything else shows "The connection failed" and, under it, the detail the system or server gave. That text is untrusted: control
characters are removed, it is cut to a short length, and it is labelled as coming from the system or server, not from NekoTerm.

## The letters

| Key | Action |
|---|---|
| R | Reconnect (the same as Enter, which still works) |
| E | Edit host, port and user (the device for serial) and retry in this same tab |
| C | Close the pane (the tab closes when it was the last pane) |

Each letter is also a button in the banner. The rules:

* The letters work only while the session is down. A live session never loses a key.
* After R (or Enter, or the button) the banner says "Reconnecting..." and the letters are inert until the attempt starts, which
  replaces the banner. A reconnect goes through the application, which loads saved secrets and may ask for an unlock; if nothing
  starts within 10 seconds (the unlock was cancelled) the banner comes back. When the application asks first because the bookmark changed since the tab opened, the wait ends at once, so Cancel gives the banner back. An open edit form is never dropped by a late restart,
  because the letters, and so the form, cannot be opened in that window.
* Only the focused pane's banner takes the letters; a banner in another pane is not touched by typing.
* A letter counts only when the banner has been up for a second and no key arrived in the last second (the quiet rule of the host
  key question). Otherwise it is ignored and the banner says "Wait a moment", so "cd" or "clear" typed as the link dropped cannot
  close the pane or open the form. Enter, as a reconnect, follows the same rule.
* Key repeat does nothing: hold R and nothing repeats (and telnet and serial tabs also wait out their back-off).
* Ctrl, Alt and the platform key are never taken, so shortcuts keep working.
* The banner is derived from the session state. When a new connection starts, the banner and an open form are gone with it.

## Edit and retry

E opens a small form in the banner with the host, port and user name (telnet: host and port, and the login name when the tab has
a login automation; serial: the device). Enter retries in the same tab, Esc goes back to the banner. The values are checked first
(no spaces, control characters or `@`, port 1 to 65535).

* It is a one-off: a bookmark is not changed, and the banner says so.
* An edited SSH retry keeps the keys, the agent and the jump and proxy route, and nothing else of the bookmark: no startup command,
  no text typed after login, no forwards (remote ones included), no X11, no host key alias, no saved password and no "save this
  password" offer. The host key policy is never looser than "ask". A telnet retry drops the saved login password.
* Host, user and device may not start with a dash.
* Private tabs work the same way; nothing is saved for them.
* After an edit, R retries the edited target (the button names it: "Reconnect to host:port"), for bookmark and quick-connect tabs
  alike, and the session log of that attempt names the edited host. The palette's "Reconnect this tab" still reconnects the bookmark
  as saved.
* The key that opens the form is not typed into its first field.

## A pane too small for the banner

The banner needs its reason on readable lines and its buttons (which wrap onto a second line in a narrow pane). A pane too small
for that (worked out from the banner's own lines at the terminal font size) shows it differently:

* The focused pane shows it as a dialog in the middle of the window, named for the pane and host ("Disconnected · pane 2,
  user@host"), and the pane's border is highlighted. The letters, Enter and the buttons work there as in the pane, under the same
  quiet rule, and act only on that pane's banner. Esc means "not now": the dialog goes and the pane keeps a "Needs you" mark (the letters do nothing then); any key in the pane or a click
  on it brings the banner back. With the edit form open, Esc goes back to the banner first.
* Any other pane shows a compact "Needs you" mark (and its tab the attention mark when the tab is in the background); focusing the
  pane opens the dialog.
* When the session comes back or the pane closes while the dialog is open, the dialog closes (with a message when you did not cause
  it). A pane made big enough takes the banner back inside.

See "When the pane is too small for its question" in [usage](../usage.md) for the same rule for host keys and passwords.
