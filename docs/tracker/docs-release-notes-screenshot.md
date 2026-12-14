# Screenshot in the release notes

- Session: Windows
- Branch: `docs/release-notes-screenshot`
- State: in review
- Started: 2026-12-14
- Replaces: new
- Follows: `docs/tracker/docs-screenshots.md` (PR 370)
- PR: <set once opened>

The release notes template (`Get-ReleaseNotesText` in `scripts/windows/publish-lib.ps1`, used by
the GitHub and Forgejo publish scripts) now opens with the README's hero screenshot, loaded from
the release's own tag on the GitHub mirror, and a link to the README's Screenshots section.
Releases already published keep their text. Checked by running the function and a new check in
`scripts/windows/test-local-signing.ps1`.

## Follow-ups

- none
