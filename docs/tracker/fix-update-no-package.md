# Update check: no offer without a package for this computer

- Session: Windows
- Branch: `fix/update-no-package`
- State: in review
- Started: 2026-12-17
- Replaces: new
- Follows: none
- PR: none yet

Releases no longer carry macOS packages, and a release can be published before its Linux files
exist. The update check used to offer such a release with no installer and a link to the releases
page. Now, on a system that has package names (Windows, macOS, Linux on x64 or arm64), a newer
release without a usable installer for it is `NoUpdate::NoPackage`: automatic checks say nothing, a
manual check says there is a newer release but no package for this computer. On the
release-candidate list such entries are passed over, so a lower newer version that has a package is
still offered. Systems with no package name at all (other OS or CPU) keep the old offer with no
installer. `UpdateError::NoInstaller` and the download guard are unchanged.

Verified with unit tests in `release.rs`, `tests/update_flow.rs` and `state.rs`. The
`cfg(not(windows))` tests were not run here.

## Follow-ups

- An automatic check that finds `NoPackage` counts as a completed check, so if the missing files are added later the next automatic check comes up to 24 hours later (4 hours on the release-candidate channel); a manual check sees them at once. Releases now upload all files at once, so this was left as it is (review finding, plausible, low).
