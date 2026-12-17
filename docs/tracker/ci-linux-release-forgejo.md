# Linux release files built on Forgejo and the release machine; no macOS packages

- Session: Windows
- Branch: `ci/linux-release-forgejo`
- State: in review
- Started: 2026-12-17
- Replaces: docs/TRACKER.md, "GitHub release workflow (build, minisign signing, publish)" row (the GitHub workflow is removed)
- Follows: none
- PR: <number, once opened>

The owner chose (2026-12-17) to build Linux on the Forgejo runners and to drop macOS packages, after GitHub's macOS arm64
runner was repeatedly not available. `scripts/linux/release-build.sh` builds one tarball (Ubuntu 22.04, glibc floor 2.35);
`.forgejo/workflows/release.yml` runs it for x64 on a tag; `scripts/windows/add-linux-release-assets.ps1` takes that file,
builds arm64 in Docker on the release machine, and signs both. `.github/workflows/release.yml`,
`scripts/windows/add-unix-release-assets.ps1`, `scripts/ci/check-release-ref.ps1` and `scripts/ci/hash-manifest.ps1` are
removed. Docs: `docs/windows-arm64.md` "Release workflow", `docs/macos.md`.

## Follow-ups

- Neither Linux file has been run on real Linux hardware.
- macOS 0.2.0 installs are still told about newer versions (no package for them); the update-check change is its own PR.
