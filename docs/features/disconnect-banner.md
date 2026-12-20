# The disconnect banner

When a remote session (SSH, telnet, serial, Remote Desktop) ends or fails to connect, the pane keeps its content and shows a banner at the bottom
with the reason in a few words and three actions. Local shells keep their own status line and are not changed.

## The reason

The banner is one line: a mark, the reason in a few words, a "Details" switch, and three buttons. It looks different for each
kind of end, by more than colour:

* A failure: the error colour and a boxed "!".
* A normal end (the server closed the connection, the remote program ended, you cancelled): a calmer colour and a boxed "i".
* A security warning (the server is not provably the one you trusted: a changed or revoked SSH host key, a changed RDP
  certificate): a tinted ground, a heavier top edge and a filled "! Security" tag.

The reason is chosen from the error type, not from the text of a message. Details adds what to check, in plain words,
for the four common failures (host not found, connection refused, connection timed out, password or key not accepted; for
example "Check that the SSH server is running there and that the port number is right") and points at Edit and retry,
which fixes the host, port or user name. A pinned test (`disconnect.rs`) requires each of them to explain itself without
file names such as `known_hosts`.

| Shown | When |
|---|---|
| Password or key not accepted | every authentication method was refused by a server that stayed connected (a link that dies during the login is `Connection lost` instead, and auto-reconnect may retry it) |
| Private key could not be used | wrong passphrase or an unsupported key file |
| Host not found | the name did not resolve |
| Connection refused | the host answered and refused the port |
| Connection timed out | nothing answered in time |
| Host unreachable | no route, or the network is down |
| Host key does not match. Not connected. (security) | the key differs from the one in known_hosts; NekoTerm did not connect (the strict handling is unchanged: a changed key is never accepted by retrying) |
| Host key is revoked. Not connected. (security) | the key is marked as revoked in known_hosts |
| Host key not accepted | the key question was refused |
| Certificate does not match. Not connected. (security) | an RDP server shows another certificate than the one pinned for it |
| Server closed the connection | a normal close from the other side |
| Connection lost | an established connection broke, or broke during the login. When a ProxyCommand ended, the detail says so; a Files-pane transfer that fails because the link died says the connection was lost, not that the server closed SFTP |
| Serial port unplugged / not found / busy or access denied | the device went away, is not there, or another program holds it |
| Jump host N: ... | a jump host failed, with its own reason |

Anything else shows "Connection failed".

### Details

"Details" (closed at first, and closed again by every new attempt) opens the longer text above the line: what the reason means
and what to check (for a changed host key: what it can mean, the fingerprint of the key the server showed, and that Reconnect asks
again before accepting a new key), the detail the system or server gave, attempt counts, a password that Reconnect will send
again, Remote Desktop toggles that differ from the bookmark, and where Reconnect goes. The system's or server's text is untrusted:
control characters are removed, it is cut to a short length, and it is labelled as coming from the system or server, not from
NekoTerm. Details is a click only; it has no key.

## The keys

A plain letter never presses a banner button (text typed as the link drops, or while reading the scrollback, must not open the form and fill its Host field). Alt with the letter does; the buttons show it.

| Key | Action |
|---|---|
| Alt+R | Reconnect (the same as Enter, which still works) |
| Alt+E | Edit host, port and user (the device for serial) and retry in this same tab |

Close (the pane; the tab closes when it was the last pane) is a button only, with no key: it drops the scrollback of the
dead session, which a stray key press (reading it, say) must not do. The pane's own close shortcut still works. A pinned test
(`disconnect.rs`) keeps a bare C from closing, and another keeps every bare letter from acting. Reconnect and Edit are also buttons in the banner. The rules:

* The keys work only while the session is down. A live session never loses a key.
* After Alt+R (or Enter, or the button) the banner says "Reconnecting..." and the keys are inert until the attempt starts, which
  replaces the banner. A reconnect goes through the application, which loads saved secrets and may ask for an unlock; if nothing
  starts within 10 seconds (the unlock was cancelled) the banner comes back. When the application asks first because the bookmark changed since the tab opened, the wait ends at once, so Cancel gives the banner back. An open edit form is never dropped by a late restart,
  because the letters, and so the form, cannot be opened in that window.
* Only the focused pane's banner takes the letters; a banner in another pane is not touched by typing.
* Alt+letter counts only when the banner has been up for a second and no key arrived in the last second (the quiet rule of the host
  key question). Otherwise it is ignored and the banner says "Wait a second, then press it again". Enter, as a reconnect, follows the same rule.
* Panes that dropped on the same SSH connection reconnect together: Reconnect on one of them (button, Alt+R, Enter, menu) reconnects it, and the others of the window that were on that connection follow when it is signed in, over its connection (`reconnect_group.rs`; the followers wait at most 3 minutes, and not at all if the first fails or is cancelled). Files panes and panes of other windows are not taken along.
* A connection attempt that the server closes before login (a stopped server behind a port that still answers, a proxy with nothing behind it) says "Server unreachable: closed before login", not "Connection lost": it was never up. Refused, no route and timed out keep their own words.
* Key repeat does nothing: hold Alt+R and nothing repeats (and telnet and serial tabs also wait out their back-off).
* Ctrl and the platform key are never taken, and Alt only with R or E, so shortcuts keep working.
* The Reconnect question on a live pane is about the connection too. The tab menu's Reconnect, the palette, the keybinding and the toolbar all open the same question (one builder, econnect_pane). On a pane that shares its SSH connection with other tabs or panes it says that Reconnect rejoins that connection (the tunnels on it stay) and has a **Use a separate connection** button. That button gives the pane a connection of its own for good: this reconnect and its later ones (the same as the Shared chip's action; the other tabs keep the shared one). On a pane that is the last user of its connection the question names the port forwards that end with it and that the bookmark, read when the question opens, does not list (up to three and a count), because they end with the connection. If the connection's facts change while the question is open (a tab joins or leaves, a forward is added), answering opens the question again with the new words instead of acting on the old ones. After the next connection (auto-reconnect included) one notice in the pane says which forwards of the last connection did not come back. The banner's Alt+R and Enter do not ask: the session is already down, so there is no live session to end and no forward to name (a reconnect of a pane that shared its connection still rejoins it).
* The banner is derived from the session state. When a new connection starts, the banner and an open form are gone with it.

## Edit and retry

E opens a window, "Edit and retry", named for the pane and host, with a field for the host, port and user name (telnet: host and
port, and the login name when the tab has a login automation; serial: the device; Remote Desktop: host, port and user). The banner
itself never holds a text field. Enter (or Retry) retries in the same tab, Esc (or Cancel) goes back to the banner. The values are
checked first (no spaces, control characters or `@`, port 1 to 65535). A pane that is not the focused one shows the "Needs you"
mark meanwhile.

* It is a one-off: a bookmark is not changed, and the window says so.
* An edited SSH retry keeps the keys, the agent and the jump and proxy route, and nothing else of the bookmark: no startup command,
  no text typed after login, no forwards (remote ones included), no X11, no host key alias, no saved password and no "save this
  password" offer. The host key policy is never looser than "ask". A telnet retry drops the saved login password.
* Host, user and device may not start with a dash.
* Private tabs work the same way; nothing is saved for them.
* After an edit, Alt+R retries the edited target (Details names it: "Reconnect goes to host:port"), for bookmark and quick-connect
  tabs alike, and the session log of that attempt names the edited host. The palette's "Reconnect this tab" (and the tab menu's,
  the keybinding's and the toolbar's) goes to the same edited target, not to the saved bookmark: an edited tab is no longer that
  bookmark's host, so a reconnect of any kind goes to the edited target.
* The key that opens the form is not typed into its first field.

## A changed RDP certificate

The banner's first button is "Review..." instead of Reconnect (Alt+R and Enter do the same): connecting again would only meet the same
certificate. Review opens a window, "Certificate changed", with the fingerprint trusted before and the one shown now side by side.
Cancel is the main button, and Enter and Esc both cancel; only a click on "Trust and reconnect" pins the new certificate and
connects. Review reads the stored pin again when it opens (a certificate another tab already trusted connects at once). The pin is
written only when the reconnect really goes to the same host and port, and only if the stored pin is still the one the window
showed; otherwise the window opens again with the stored value. A cancelled unlock or an edited bookmark host leaves the old pin
and this banner as they were. The banner has no trust button.

## A stored certificate pin that cannot be read

When the pin stored for an RDP host cannot be read (a damaged record or list, an unreadable store), or the first pin cannot be saved (a full list, two different entries for one host), the banner says "Stored certificate pin cannot be used. Not connected." instead of the generic "Connection failed"; Details says which. Nothing was sent. Its first button is "Pinned list..." (Alt+R and Enter do the same) and opens Settings, Security, "Pinned certificates (RDP, VNC)", where the damaged entry is a row with Forget. After that, Reconnect pins the next certificate the server shows. A full list (256 hosts) names the same list.

## A pane too small for the banner

The banner needs its reason on readable lines and its buttons (which wrap onto a second line in a narrow pane). A pane too small
for that (worked out from the banner's own lines at the terminal font size) shows it differently:

* The focused pane shows it as a dialog in the middle of the window, named for the pane and host ("Disconnected · pane 2,
  user@host"), and the pane's border is highlighted. The letters, Enter and the buttons work there as in the pane, under the same
  quiet rule, and act only on that pane's banner. Esc means "not now": the dialog goes and the pane keeps a "Needs you" mark (the letters do nothing then); any key in the pane or a click
  on it brings the banner back.
* Any other pane shows a compact "Needs you" mark (and its tab the attention mark when the tab is in the background); focusing the
  pane opens the dialog.
* When the session comes back or the pane closes while the dialog is open, the dialog closes (with a message when you did not cause
  it). A pane made big enough takes the banner back inside.

See "When the pane is too small for its question" in [usage](../usage.md) for the same rule for host keys and passwords.
