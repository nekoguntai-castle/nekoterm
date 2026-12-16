# Implicit-state audit 5 phase 2: connect, RDP, reload

- Session: Windows
- Branch: `fix/audit5-p2-connect-rdp-reload`
- State: in review
- Started: 2026-12-16
- Replaces: new
- Follows: none
- PR: (not opened yet)

Plan items 15, 17 and 18 of audit 5 (findings B1, B5, G1, G2). One commit per item.

## Item 15 (B1, B5): left-behind note

The connect-time note "No saved password ... may still be in the other storage" now looks at the
password, the key passphrase, the proxy password and each inline jump host's password and
passphrase (`left_behind_candidates`), and names what is missing in one note. Its once-per-session
claim is keyed on bookmark and storage kind (`claim_key`) and is cleared on a storage switch
(`reset_left_behind`, called from `Root::notify_storage_changed`).
Tests: `the_left_behind_note_names_every_kind_of_secret_left_in_the_other_store`,
`the_secrets_a_connect_looks_for_cover_hops_passphrase_and_proxy`,
`the_left_behind_note_is_shown_once_per_bookmark_and_storage_per_session`,
`a_storage_switch_makes_the_left_behind_note_news_again` (all run on Windows).
Not covered: secrets of jump hosts that are other bookmarks (`JumpHost::Bookmark`); a key
passphrase has no record, so the store reports it as nowhere unless the keychain is asked (the
documented limit); the note is still made only while the vault is in use.

## Item 17 (G1): negotiated RDP security

`RemoteDesktopEvent::Connected` carries `security: Option<NegotiatedSecurity>` (`Nla` or `Tls`;
`None` for VNC). The RDP strip shows a "NLA" or "TLS only" chip with a tooltip. The last security
per bookmark, host and port is kept in the machine-local setting `ui.rdp_last_security`
(`rdp_security.rs`, written like the pins, in the store's write transaction, not exported or
synced); a bookmark that used NLA and now gets plain TLS shows one notice. Connecting is unchanged.
Tests: `rdp_security::tests::*` (6), `the_negotiated_security_is_named_and_only_a_downgrade_is_announced`,
core `Connected.security` assertions in the RDP (`Tls` after `run_after_transport`, `Nla` under
`PROTOCOL_HYBRID`) and VNC (`None`) engine tests.
Not covered: no gpui test of the chip or of the notice from the event (gpui tests do not run on
Windows); the notice is not repeated when the store write fails.

## Item 18 (G2): failed settings reload

`reload_all` reads settings and themes with `read_with_one_retry` (each failure is logged to
stderr, one retry after 250 ms). A reload that fails twice is warned about once per outage with a
toast (`ReloadHealth`, held in `AppRuntime`), until a read works again. Windows keep the settings
they have, as before.
Tests: `reload_health_tests::*` (3).
Not covered: the toast path itself (needs a live window); the read generation of a failed reload
is still never applied (a later reload supersedes it, as before).

## Follow-ups

- none yet
