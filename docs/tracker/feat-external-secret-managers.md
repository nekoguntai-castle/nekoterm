# Passwords from external secret managers

- Session: Linux
- Branch: `feat/external-secret-managers`
- State: in progress
- Started: 2027-01-01
- Replaces: new
- Follows: none
- PR: pending

A bookmark can name a password in 1Password, Bitwarden, KeePassXC, HashiCorp Vault or `pass` instead of
saving it in NekoTerm. It is looked up when connecting and is never written to disk.

## Rules

- Each manager is off until it is turned on, on each computer. Nothing is started or contacted before.
- A looked-up secret is tied to its destination, like a saved one. A bookmark that was imported, synced
  or pointed at another host asks before its first lookup.
- The bookmark holds only the name of the entry. Database paths, server addresses and tokens stay in
  this computer's settings and secret store.
- No shell. Secrets are never passed as command arguments.

## Checked against the real tools

- `pass show` on a folder exits 0 and prints a listing, so its first line must not be used as a password.
- `bw get password NAME` is a search and can return another item. Read the item and require its id or
  name to match exactly.
- `keepassxc-cli` 2.7.10 accepts `--` and reads the database password from standard input.
- HashiCorp Vault answers 404 for a deleted version, with `data.data` null.
- `op` was checked in its documentation only.
