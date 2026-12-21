# Bookmark editor and vault flow fixes from scrub 3 (A3-7, B4-1, B5-2, F9, F13)

- Session: Windows
- Branch: `fix/scrub3-editor-vault`
- State: in review
- Started: 2026-12-20
- Replaces: new
- Follows: none
- PR: <number, once opened>

What changed:

- A3-7: Save & Connect with a typed password and no vault (or a locked one) saves the bookmark and
  opens the master password dialog at once; the retry after it stores the password and connects.
  The button says "Create master password..." or "Unlock..." (`VaultNeed`). Cancel right after the
  save does not ask "Discard changes?" (`close_asks`).
- B4-1: one word, "Inherited", for an empty Theme, Font family, Font size and Profile in the
  editor, with the value that applies and its source (profile, default profile, Settings), worked out
  by the store's own `profiles::resolve` (`editor/inherit.rs`).
- B5-2: the "Save <address> as a bookmark?" bar has Save (makes the bookmark at once, the typed login
  password goes to the vault through the usual path) and "Edit first..." (the old editor path).
- F9: `ConfirmSpec.cancel_label`; the quick command and bookmark editor discard questions say
  "Keep editing". F13: a new inline jump host's Port is empty with the placeholder 22.

Tests: pure unit tests next to each change (see the commits). Not covered: the gpui tests (they do
not run on Windows), the on-screen look, and the Save bar click in the running app. A password typed
for a connection is not carried into a connect without the vault ("connect for this session only"):
that needs changes in the connect path and the remote desktop views.

## Follow-ups

- The editor's Inherited text is read when the editor opens and when the profile choice or the
  profile list changes; a change of the Settings value while the editor is open shows on the next open.
- Docs-scrub2-followups rows F9 and F13 are done by this branch.
- The "Create master password..." / "Unlock..." label comes from the vault state seen when the save
  failed (`SaveRetry::AfterUnlock.need`), not re-read at each draw: the vault changes only through
  the dialog that button opens (which clears the retry state) and a change made elsewhere shows on
  the next save attempt, which asks again. Reading the vault on every draw would put store access in
  the render path for no visible gain.
- Closing the editor with the password still waiting for the vault asks "Its password was not saved.
  Close anyway?" (starts on Keep editing); the form-changed question is unchanged.
