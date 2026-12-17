# PuTTY .ppk keys, and a read-only key list in Settings > Security

- Session: Windows
- Branch: `feat/putty-keys-and-key-list`
- State: in review
- Started: 2026-12-17
- Replaces: new
- Follows: none
- PR: <number, once opened>

Critique #17 (v0.2.1 critique, findings F12 and F13).

(a) `.ppk` keys. The vendored russh already reads PuTTY keys (format 2 and 3, RSA, Ed25519, ECDSA,
passphrase-encrypted ones included, with the MAC checked before the key is returned), through the
`ssh-key` crate's `ppk` feature, so no parser was written. What was missing was the glue:
an encrypted `.ppk` failed with "private key is encrypted" and was skipped instead of asking for the
passphrase, a wrong passphrase was reported as another error, and the key inspection (fingerprint,
`IdentitiesOnly` matching, the editor's key check) did not know the format. Now:
`key_info::parse_ppk_header` reads the plain header (version, encryption, comment, public key) without
touching secrets; `inspect_key_file` and `extract_public_key_from_path` use it; `load_key` asks for
the passphrase when the header says so and treats a MAC mismatch after a passphrase as "wrong
passphrase". The four importers (PuTTY, MobaXterm, Tabby, Electerm) no longer warn about `.ppk`.

Tests (nekoterm-core, `--features ssh`): `key_info::ppk_tests` (4) and `auth::tests::*ppk*` (6).
Test vectors: published known-answer files from the `ssh-key` crate's test examples (Apache-2.0 or
MIT, in `crates/nekoterm-core/src/ssh/testdata/ppk/`; passphrase "123"): Ed25519 v3, ECDSA P-256 v3,
RSA 3072 v2 and v3, each plain and encrypted (v2 SHA-1, v3 Argon2id; both AES-256-CBC), and a
test-only encoder (`ssh/ppk_fixture.rs`, written from the PuTTY format description) for plain v2 and v3
files of Ed25519 and ECDSA P-256, P-384 and P-521 (the published set has no P-384/P-521). The
importer test now expects no `.ppk` warning.
The key_info tests failed against a stub before the change; the auth tests were written together with
the fix and were not run against unfixed code.

Not covered: encrypted P-384/P-521 and Ed25519 v2 (no encoder for encrypted files, no published file);
DSA `.ppk` loads only where russh's DSA support does; an end-to-end login with a `.ppk` against a
real server (needs Docker).

(b) Key list. Settings > Security > SSH keys has one row, "View keys...", next to "Generate SSH key..."; it opens a window (`DialogKind::Keys`, `keys_ui.rs`) that lists, read-only, the private key files in `~/.ssh` named `id_*` and those saved bookmarks (and their inline jump hosts) point at, then the keys the SSH agent offers (Windows OpenSSH agent pipe or Pageant), each with type, bits, SHA256 fingerprint, comment, passphrase yes/no and a Copy public key button. "Generate SSH key..." stays the row above it. Core: `ssh/key_list.rs` (`list_key_files`, `list_agent_keys`, `KeyEntry::keygen_line`); app: `keys_ui.rs` (what is gathered, row texts, the window). The files are read and the agent is asked only when the window opens (not on every visit to the page); a store that cannot be reached shows "Could not read the key list." instead of waiting forever. Comments from files and the agent are reduced to one line of plain text before they go into the copied public key (a line break there would add a second line to an `authorized_keys` file). At most 64 files and 200 agent keys are listed ("and N more in the SSH agent"). Nothing is decrypted: public part from the sibling `.pub`, the OpenSSH or PuTTY header, or a key with no passphrase.

Review fixes: a .ppk's header is checked before the decoder runs: an Argon2 cost above 256 MiB, 64 passes or 16 lanes, an `Encryption` other than `none` and `aes256-cbc`, and format 1 files are refused with a plain sentence and no passphrase question. For a .ppk only an incorrect MAC means "wrong passphrase"; any other error after a good MAC is "damaged or not supported".

Tests: `ssh::key_list::tests` (core; new code, so no failing run beforehand) including a fingerprint and `ssh-keygen -l` line checked against SHA-256 and base64 computed in the test from fixed key bytes; `settings_ui::key_list::tests` (5, app). Only a screen shows the layout of the list (row wrapping, long paths); the lead takes the screenshots. The Settings e2e scripts click by position; the Security page's rows above the list are unchanged, so no coordinates moved (the scripts were not run: they run on Linux CI).

Not covered: the agent part was not run against a live agent here; no per-row "used by" (which bookmarks use a key); the list is not live (read again on each visit to the page).

## Follow-ups

- The `ssh-key` crate's .ppk path (`ppk.rs`) does not zeroize the passphrase string, the derived keys or the decrypted private blob it holds while decoding. NekoTerm does not patch the dependency; the same goes for the passphrase String that `decode_secret_key` takes. Revisit with an upstream fix or a vendored copy.
- Importers cannot tell a format 1 .ppk (they read settings from another machine, not the key file), so there is no import-time warning for it; opening such a file in a connection says "old format (version 1) or damaged".
- A "used by" column (which bookmarks use each key) and adding a key to the agent from the list.
- Converting a `.ppk` to an OpenSSH key (export) is not offered.
