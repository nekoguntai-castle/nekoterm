# PuTTY .ppk test files

Known-answer files for the `.ppk` tests in `ssh/key_info.rs`, `ssh/auth.rs` and `ssh/key_list.rs`.
They are copied unchanged from the test examples of the `ssh-key` crate (RustCrypto, version
0.7.0-rc.13, `tests/examples/`), which is licensed Apache-2.0 OR MIT.

- `id_ed25519.ppk`, `id_ecdsa_p256.ppk`, `id_rsa_3072.ppk` (format 3) and `id_rsa_3072.ppk2` (format 2):
  not encrypted.
- `*_enc.ppk`, `*_enc.ppk2`: the same keys encrypted with the passphrase `123` (format 3: Argon2id,
  AES-256-CBC, HMAC-SHA-256; format 2: SHA-1 key derivation, AES-256-CBC, HMAC-SHA-1).
- The comment of the Ed25519 and ECDSA files is `user@example.com`.

These are throwaway keys published with that crate. Never use them for anything but tests.
