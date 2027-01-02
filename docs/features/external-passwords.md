# Passwords from a password manager

A bookmark can take a password, a key passphrase or a proxy password from 1Password, Bitwarden,
KeePassXC, HashiCorp Vault or `pass` (not offered on Windows) instead of from NekoTerm's own
saved passwords. The bookmark holds only the names of the entry. The value is looked up when it is
needed and is not saved by NekoTerm.

## Switching a manager on

Settings > Security > **Password managers...**. Every manager is off until you switch it on, and
nothing is started or contacted for one that is off. The settings belong to this computer: they are
never exported or synced. Tokens are kept where saved passwords are kept (system keychain or
encrypted vault). An empty token field keeps what is saved; **Remove** deletes it.

**Test** uses the values on screen. For HashiCorp Vault it asks the server. For 1Password, Bitwarden,
KeePassXC and `pass` it only shows that the program (and the database, key file or store folder) was
found: it does not sign in, open the database or read an entry. Use **Test lookup** in a bookmark for
that.

A saved Vault token belongs to the server it was saved for: scheme, host, port and namespace. After a
change of any of them it is not sent: lookups fail and say so until you enter a token for the new server. If the
vault locks while a token is being typed, the field is cleared and the window says so.

| Manager | What it needs | Settings | Token |
| --- | --- | --- | --- |
| 1Password | the `op` command line tool, signed in or linked to the desktop app | account (optional) | none |
| Bitwarden | the `bw` command line tool, logged in | use `BW_SESSION` from the environment (off) | session key from `bw unlock` |
| KeePassXC | `keepassxc-cli` and a database | database file, key file (optional) | database password (none with a key file only) |
| HashiCorp Vault | a server with a KV secrets engine, HTTPS (HTTP only on this computer) | address, KV version, namespace, use `VAULT_TOKEN` from the environment (off) | Vault token |
| pass | `pass`, and `gpg` able to unlock your key | store folder (default: `PASSWORD_STORE_DIR`, else `~/.password-store`) | none |

## Using an entry in a bookmark

In the bookmark editor, press **From a password manager...** under a password, passphrase or proxy
password (SSH, telnet, RDP, VNC, and hosts typed into a jump chain), pick the manager and fill in
the fields. **Paste a reference** fills them from text such as `op://vault/item/field`.
**Test lookup** reports only "Found" or the error.

A password already saved in NekoTerm stays saved; the editor says it is no longer used and offers
to remove it. Changing a bookmark's type, or removing a jump host, in the editor drops the entries
that have no place any more. An entry that this version cannot use (an unknown manager, more than
512 characters, or a place the bookmark's type does not have) is kept as it is by sync, import,
duplicate and restore, and is never looked up.

"Keep for this tab" is not offered for a password that comes from a manager: every connection asks
the manager again.

## Reference formats

| Manager | Format |
| --- | --- |
| 1Password | `op://vault/item[/section]/field` |
| Bitwarden | `bw://item[#field]`: item id or exact name; `password` (default), `notes` or `field:<name>` |
| KeePassXC | `keepassxc://path/to/entry[#attribute]` (default `Password`) |
| HashiCorp Vault | `vault://mount/path#field` (not `sys`, `auth`, `cubbyhole`, `identity`) |
| pass | `pass://path/to/entry[#field]`: the first line, or the `field: value` line |

At most 512 characters, no control or invisible characters, no part starting with `-`, no `.` or
`..` part.

## When a lookup fails

NekoTerm never uses a password saved in NekoTerm in its place. A connection you are watching says
why in the question that asks you for the password. What you type serves that one attempt; for RDP also when you trust a certificate and NekoTerm connects to the same host again. A failed
lookup of a proxy password asks nothing: the connection ends with the reason, before anything is
sent to the proxy. The multi-host runner and automatic reconnects fail with the reason. In the
editor, **Test connection** stops with the reason. It is there for SSH only; for telnet, RDP and VNC
use **Test lookup**.

## Waiting

A lookup may take 60 seconds with 1Password and `pass` (their apps may ask you something) and 15
seconds with the others. 1Password is asked one lookup at a time, the other managers up to four.
More wait for their turn, for example in a multi-host run; that wait can be cancelled and does not
count as lookup time. Neither the wait nor the lookup counts against a host's time limit in a
multi-host run. A server may still close a login that takes too long.

A refusal is put down to the manager only if the server turned down the password itself. If it took
the password and then refused a one-time code, the manager is not named.

## Approvals

A looked-up password goes only to a destination you approved on this computer. Pressing **Save** in
the editor approves the entries shown there for the destination shown. An entry under a closed
**Advanced** or **Jump hosts** section is not on screen and is not approved. A bookmark that was
imported, synced or duplicated, or whose destination or entry was changed anywhere other than the
editor, asks before the first lookup. When several bookmarks need a yes (a layout, restored tabs),
the questions come one after the other, each for the bookmark as it is at that moment. If the tab
or pane it was for was closed, a message says so and nothing is asked. A tab cannot be moved to
another window between two of these questions. An approval for a key passphrase covers the key path as the
bookmark has it, not the file's content; an empty path means the key that your ssh_config names, or
your default key files. **Test connection** counts as approval for that one test and records
nothing. A saved jump bookmark's own entry must already be approved.

## Limits

- 1Password and Bitwarden have not been tried against real accounts.
- Looked-up values are wiped when NekoTerm drops them, but copies made inside the JSON and HTTP
  libraries cannot be reliably wiped.
- "This computer" means this NekoTerm data folder: a copied data folder carries its settings and
  approvals with it.
