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

* The letters work only while the session is down. A live session never loses a key, and while a connection is being made
  (including a reconnect) the banner is gone and the letters are not active, so a reconnect cannot be started twice.
* Only the focused pane's banner takes the letters; a banner in another pane is not touched by typing.
* Key repeat does nothing: hold R and one reconnect happens at most (and none during the back-off wait of telnet and serial tabs).
* Ctrl, Alt and the platform key are never taken, so shortcuts keep working.
* The banner is derived from the session state. When a new connection starts, the banner and an open form are gone with it.

## Edit and retry

E opens a small form in the banner with the host, port and user name (telnet: host and port, and the login name when the tab has
a login automation; serial: the device). Enter retries in the same tab, Esc goes back to the banner. The values are checked first
(no spaces, control characters or `@`, port 1 to 65535).

* It is a one-off. A bookmark tab does not change its bookmark; the banner says so.
* The saved password is not sent to an edited login (it belongs to the saved destination), and no "save this password" offer is
  made for it. You are asked for the password as for any new login.
* Private tabs work the same way; nothing is saved for them.
* R after an edited attempt reconnects the bookmark as saved.
