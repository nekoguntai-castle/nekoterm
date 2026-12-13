# Disconnect banner: one short line, Details, security warning, edit form in a window

- Session: Windows
- Branch: `fix/reconnect-brief`
- State: in progress
- Started: 2026-12-12
- Replaces: new (owner's rc.6 testing: the reconnect messages were too wordy)
- Follows: none
- PR: <number, once opened>

The banner at the bottom of a remote tab that is down (SSH, telnet, serial, RDP, VNC) follows
one rule: a mark, a few words, and at most three buttons (Reconnect, Edit and retry, Close).

- Headlines are a few words (`disconnect::Reason::headline`); the longer explanation
  (`Reason::explain`), the system's or server's own text (marked as theirs), attempt counts,
  password notes, toggle differences and the reconnect target sit behind a closed "Details"
  switch (`Down::details_open`, reset with every new attempt).
- A changed or revoked SSH host key and a changed RDP certificate are `Tone::Security`: a
  tinted ground, a heavier edge and a filled "! Security" tag, so they differ from an ordinary
  failure by more than colour. The SSH reason now keeps the fingerprint the server showed.
- "Edit and retry" opens a window (`pane_question::Kind::EditRetry`); the banner never holds
  a text field. Its hint is a few short lines.
- A changed RDP certificate: R, Enter and the first button open "Review…", a window
  (`Kind::CertReview`) with both fingerprints side by side. Cancel is the main button and what
  Enter and Esc do; only a click on "Trust and reconnect" pins the new certificate. The banner
  itself no longer has a trust button.

## Follow-ups

- Details has no key of its own (click only).
