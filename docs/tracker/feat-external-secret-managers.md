# Passwords from external secret managers

- Session: Linux
- Branch: `feat/external-secret-managers`
- State: in review
- Started: 2027-01-01
- Replaces: new
- Follows: none
- PR: pending

A bookmark can name a password in 1Password, Bitwarden, KeePassXC, HashiCorp Vault or `pass` instead of
saving it in NekoTerm. It is looked up when connecting and is never written to disk. See
[external passwords](../features/external-passwords.md).

## Rules

- Each manager is off until it is turned on, on each computer. Nothing is started or contacted before.
- A looked-up secret is tied to its destination, like a saved one. A bookmark that was imported, synced
  or pointed at another host asks before its first lookup. The approval is a keyed MAC over bookmark,
  slot, reference and destination, kept on this computer only.
- The bookmark holds only the name of the entry. Database paths, server addresses and tokens stay in
  this computer's settings and secret store. A HashiCorp Vault token is stored with its server.
- A failed lookup never falls back to a password saved in NekoTerm.
- No shell. Secrets are never passed as command arguments.

## Facts that are easy to get wrong

- References are stored as `external_refs`, a list of pairs: older builds drop any key that contains
  "secret" or "password", at any depth, when they import or sync.
- A reference this build cannot read is kept, never looked up. Refusing it would stop the whole sync.
- `serde_json` keeps key order in the full app and sorts keys in `nekoterm-store` built alone, so
  hashes of bookmarks differ between the two.
- `pass show` on a folder exits 0 and prints a listing.
- `bw get password NAME` is a search and can return another item. The item's id or name must match.
- Waiting for a turn must not hold a blocking thread of the SSH runtime (32): host name lookup needs them.
- In the bookmark editor the password field must stay one Tab after "Log in with".

## Tested against the real tools, by hand in containers

KeePassXC 2.7.10, `pass` 1.7.4 and HashiCorp Vault 2.2.3 (KV 1 and 2), with the `#[ignore]`d tests in
`nekoterm-core/src/ext_secrets/real_tool_tests.rs`.

## Not tested

- 1Password and Bitwarden with real accounts (`op` from its documentation, `bw` logged out only).
- Anything on Windows or macOS: it compiles for Windows ARM64 and x64.
- Remote desktop logins with a looked-up password against a real server.

## Follow-ups

- "Save it in NekoTerm instead" on a key passphrase row can leave the keyboard at the top of the form.
- In a large 1Password run a host can wait so long for its turn that its server ends the login.
- Questions wait for each other: a slow system keychain delays the ones behind it.
- A second Reconnect while the first is being prepared can show "was not connected" although it was.
- A test that proves the host comparison of the remote desktop trust grant.
