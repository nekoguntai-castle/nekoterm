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

## Follow-ups

- Converting a `.ppk` to an OpenSSH key (export) is not offered.
