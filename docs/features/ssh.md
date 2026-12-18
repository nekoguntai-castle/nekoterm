# SSH authentication and FIDO2 hardware security keys

Back to the [README](../../README.md).

NekoTerm connects over SSH using `russh` with modern cryptography by default (including post-quantum key exchange, Ed25519, ECDSA, and RSA-SHA2; SHA-1 RSA and CBC ciphers stay off unless Legacy mode is enabled on the bookmark).

## Authentication methods

Each SSH bookmark controls its authentication order (default: public key, password, keyboard-interactive) and whether to offer keys from the local SSH agent (`Offer keys from the SSH agent`, enabled by default).

- **SSH agent**: tries identities from the configured agent (or the platform default) first, filtered by `IdentitiesOnly` / `IdentityFile` when configured.
- **Key files & OpenSSH certificates**: loads private key files (prompting for a passphrase when encrypted) and sibling `-cert.pub` or explicit certificate files.
- **PuTTY `.ppk` keys**: a `.ppk` file (PuTTY format 2 and 3, RSA, Ed25519 and ECDSA nistp256/384/521, with or without a passphrase) works wherever a key file is accepted: the bookmark key file, quick connect `-i`, `IdentityFile` in `ssh_config` and jump hosts. NekoTerm reads the file directly (no conversion, the file is not changed). Whether it needs a passphrase is read from its plain header, so the question comes once, and a wrong passphrase is told apart from a damaged file by the file's own check value (the MAC, checked before the key is used; a file whose MAC does not match is refused with "incorrect MAC"). The `.ppk` header (the public key, comment, and whether a passphrase is set) is also read without a passphrase for `IdentitiesOnly` matching, the bookmark editor. A file whose header asks for more than 256 MiB, 64 passes or 16 lanes of Argon2, uses a cipher other than `aes256-cbc`, or is in the old format 1 is refused with a plain sentence before any passphrase is asked (only an incorrect MAC counts as a wrong passphrase; another failure after a good MAC says the file is damaged or not supported). The importers for PuTTY, MobaXterm, Tabby and Electerm keep a `.ppk` key path as it is and no longer warn about it.
- **Keyboard-interactive**: displays server-supplied prompts labelled as untrusted server text, with hidden fields when `echo` is false.
- **Password**: supplied from the encrypted vault / OS keychain when bound to the exact destination, or asked interactively in the tab. When something you typed for an earlier method (a keyboard-interactive password round) was refused, the password question that follows says `Password not accepted, try again` on one line (`Not accepted, try again` if that answer was for a code or another question); a refused password at the same question says `Wrong password, try again (2 of 3)`.
- **`ssh_config` problems**: a `Port` line that is not a number from 1 to 65535 (0, 99999, abc) is never turned into port 22. It gets a warning with the file, line and `Host` block, and connecting to that host is refused with the same sentence; a typed `host:0` is refused too. An `Include` reads only regular files of at most 1 MiB; a named pipe, device or larger file a pattern matches is skipped with a warning (a folder the pattern matches is skipped quietly).

## FIDO2 / U2F hardware security keys (`sk-*`)

NekoTerm supports FIDO2 hardware security keys (YubiKey, SoloKey, Titan, Nitrokey, Windows Hello platform authenticators, etc.) for all OpenSSH security-key types:

- `sk-ssh-ed25519@openssh.com`
- `sk-ecdsa-sha2-nistp256@openssh.com`
- `sk-ssh-ed25519-cert-v01@openssh.com`
- `sk-ecdsa-sha2-nistp256-cert-v01@openssh.com`

### How it works

1. **Agent-based signing (`PROTOCOL.u2f`)**: Hardware security keys keep their private cryptographic material inside the hardware authenticator; the file on disk (e.g. `~/.ssh/id_ed25519_sk`) is only a key handle. NekoTerm authenticates FIDO2 keys through your SSH agent, passing the full `PROTOCOL.u2f` signature (including the user-presence flags byte and signature counter) to the server.
2. **Live touch prompt & paused connect timeout**:
   - The touch prompt is shown **only after the server accepts the public key** (`SSH_MSG_USERAUTH_PK_OK`) and requests a signature, so probing keys the server does not accept never triggers a false prompt.
   - While waiting for physical presence (touch/tap/PIN), the tab displays an accent callout (`Touch your security key (<algorithm>, <fingerprint>) — press Esc to cancel`) and **pauses the connection timeout** (`connect_timeout_secs`, default 15 s) for up to **60 seconds** so taking time to reach the key never triggers a spurious connection timeout.
   - Pressing `Esc` cancels the connection attempt cleanly; the touch banner clears unconditionally on signature completion, refusal, timeout, cancellation, or disconnect.
   - Any key comment returned by the SSH agent is treated as untrusted text (control and bidi characters stripped, length capped) and shown separately from NekoTerm's own prompt.
3. **`.pub`-less `IdentitiesOnly` support**: When `IdentitiesOnly` is enabled (or a bookmark points directly at `id_ed25519_sk`), NekoTerm extracts the public key from the `.pub` file, sibling `<key>.pub`, or directly from the unencrypted public header of the OpenSSH private key handle (including passphrase-encrypted key handles, bounded at 64 KiB, with no passphrase prompt).
4. **Actionable skip on direct key-file auth**: If an `sk-*` key handle is configured as a key file and agent auth did not succeed (for example, the agent is off or the key was not loaded), direct key-file authentication detects the security key from its public header before prompting for a passphrase, skips direct signing cleanly, records an actionable message (`hardware security key (<alg>) requires an SSH agent; add it with ssh-add or use an agent such as ssh-agent / Pageant`), and continues to remaining authentication methods.
5. **Bookmark editor inspection**: Selecting or typing a key file in the bookmark editor inspects it off the UI thread (bounded at 64 KiB, no decryption). For FIDO2 keys, the editor displays an inline badge (`Hardware security key (<alg>) — authenticates via SSH agent`) and, if `Offer keys from the SSH agent` is unchecked, a non-blocking warning reminding you to enable it.
6. **`ssh-copy-id` / public key validation**: Built-in public key validation accepts `sk-ssh-ed25519@openssh.com` and `sk-ecdsa-sha2-nistp256@openssh.com` public keys while rejecting shell metacharacters, multiline injection, and control/bidi characters.

### Platform setup

#### Linux

- Use OpenSSH `ssh-agent` (`SSH_AUTH_SOCK`) built with `libfido2` (`ssh-sk-helper`), or a FIDO2-capable agent such as `yubikey-agent`, `gpg-agent`, or a password-manager SSH agent.
- Generate a key with `ssh-keygen -t ed25519-sk` (or `-t ecdsa-sk`), then load it into the agent:
  - Non-resident key handle: `ssh-add ~/.ssh/id_ed25519_sk`
  - Resident (discoverable) key on the token: `ssh-add -K`
- Ensure udev rules allow your user access to `/dev/hidraw*` for your FIDO2 token.

#### Windows

- **Win32-OpenSSH (`\\.\pipe\openssh-ssh-agent`) with Windows Hello**:
  - Windows OpenSSH (8.9+, shipped with Windows 11 or via the Win32-OpenSSH release) integrates with Windows WebAuthn (`webauthn.dll`), so signing with `sk-ssh-ed25519@openssh.com` or `sk-ecdsa-sha2-nistp256@openssh.com` opens the native Windows Hello / Security Key touch or PIN dialog automatically.
  - Load the key into the agent with `ssh-add $env:USERPROFILE\.ssh\id_ed25519_sk`.
  - Note: enabling the built-in Windows `ssh-agent` system service requires administrator rights once.
- **Pageant (no administrator rights required)**:
  - Users running without administrator rights can run a per-user Pageant-compatible agent (PuTTY Pageant, KeePassXC, GPG4Win, etc.).
  - When the default `openssh-ssh-agent` named pipe is absent, NekoTerm automatically falls back to Pageant; you can also set a bookmark's **Agent socket** field to `pageant` explicitly.

#### macOS

- Point `SSH_AUTH_SOCK` (or the bookmark's **Agent socket** field) at a FIDO2-capable SSH agent.
- Note: Apple's bundled `/usr/bin/ssh-agent` does not include `libfido2` support on several macOS versions. Use Homebrew OpenSSH (`brew install openssh`, using its `ssh-keygen` / `ssh-agent` / `ssh-add`) or a FIDO2-capable macOS SSH agent (such as `yubikey-agent`, `Secretive`, or a password-manager SSH agent).

## Key list (Settings > Security > View keys...)

Settings > Security > SSH keys has a row "View keys..." next to "Generate SSH key...". It opens a window that lists, read-only: the private key files in `~/.ssh` named `id_*` (not `.pub` files) and the key files that saved bookmarks and their jump hosts point at, then the keys the SSH agent offers (the configured agent, else the Windows OpenSSH agent pipe or Pageant). Each row shows the file (or the agent key's comment), the type and size, the SHA256 fingerprint as `ssh-keygen -lf` prints it, the comment, and whether a passphrase protects the file, with a "Copy public key" button (one OpenSSH line; line breaks and other control characters in a comment are replaced by spaces so a pasted line is always one key). Nothing is decrypted to make the list: the public part comes from the `.pub` file next to the key, from the public header of an OpenSSH or PuTTY `.ppk` private key, or from a key that has no passphrase. An encrypted legacy PEM without a `.pub` file is listed without a fingerprint, and says so. The files are read, and the agent is asked, when the window opens and not before (file reads are bounded at 64 KiB each and 64 files; at most 200 agent keys are shown, the rest are counted). An agent that is not running is a line of text, not an error.
