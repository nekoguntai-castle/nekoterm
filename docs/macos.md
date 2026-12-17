# macOS packaging and release workflow

Back to [building.md](building.md).

## Release assets

**Releases carry no macOS packages any more** (owner's decision, 2026-12-17). The GitHub workflow that built them
(`.github/workflows/release.yml`) was removed: GitHub's macOS arm64 runner was repeatedly not available. The releases
from 0.2.0-rc.5 to 0.2.1-rc.6 had macOS files; 0.2.1-rc.7 and later have none. The macOS code and `scripts/macos/`
stay as they are, unbuilt by any CI job; this page describes how the packages were made, for when they come back.
macOS installs of 0.2.0 still check for updates and are told about newer versions that have no package for them.
See "Release workflow" in `docs/windows-arm64.md` for how releases are made now.

macOS release assets (until 0.2.1-rc.6):

- `NekoTerm-<version>-macos-arm64.dmg` (Apple Silicon, `aarch64-apple-darwin`) + `.minisig`
- `NekoTerm-<version>-macos-x64.dmg` (Intel, `x86_64-apple-darwin`) + `.minisig`

Each `.dmg` is a compressed read-only (`UDZO`) disk image containing:

- `NekoTerm.app` (`Contents/MacOS/nekoterm`, `Contents/Info.plist`, `Contents/Resources/NekoTerm.icns`,
  `Contents/Resources/shell-integration/`, `Contents/Resources/licenses/`)
- `Applications` symlink to `/Applications` for drag-to-Applications installation
- `README.txt` and `licenses/` (`NekoTerm-LICENSE.txt` and `THIRD-PARTY-RUST.txt`)

## Prerequisites (local build)

- macOS 13.0 or newer (`MACOSX_DEPLOYMENT_TARGET=13.0`)
- Xcode with the Metal toolchain (`xcrun -sdk macosx metal --version`; if missing, run
  `xcodebuild -downloadComponent MetalToolchain`)
- Rust toolchain matching `rust-toolchain.toml` (with `aarch64-apple-darwin` and/or
  `x86_64-apple-darwin` installed via `rustup target add`)

## Local commands

```bash
# Build and package the Apple Silicon DMG and verify its mounted contents:
scripts/macos/release.sh --arch arm64 --out-dir dist --verify-dmg

# Build and package both Apple Silicon and Intel DMGs:
scripts/macos/release.sh --arch all --out-dir dist --verify-dmg

# Fast self-test of icon generation, binary checks, bundle layout, codesign, and DMG creation:
scripts/macos/test-packaging.sh
```

`scripts/macos/check-bin-version.sh` runs before packaging and refuses any binary with:

- a Mach-O architecture mismatch (`lipo -archs`),
- any embedded `NEKOTERM_UPDATE_TEST_*` hook symbols (static scan), or
- a `--version` output other than `nekoterm <version>` (dynamic check; for cross-built `x64`
  binaries on an Apple Silicon host without Rosetta 2, `--allow-unchecked` accepts the static
  check alone).

## Code signing and notarization

By default (when `CODESIGN_IDENTITY` is not set), `scripts/macos/package.sh` ad-hoc signs
`NekoTerm.app` (`codesign --force --deep --sign -`), which lets the workflow and local builds
produce valid Apple Silicon bundles without Apple Developer credentials.

To enable Developer ID signing and Apple notarization on tagged releases in GitHub Actions,
configure these optional repository secrets:

- `MACOS_CERTIFICATE_P12` — base64-encoded Developer ID Application `.p12` certificate
- `MACOS_CERTIFICATE_PASSWORD` — password for the `.p12` file
- `MACOS_CODESIGN_IDENTITY` — certificate common name (e.g. `Developer ID Application: ...`)
- Optional notarization credentials: `APPLE_ID`, `APPLE_TEAM_ID`, and `APPLE_APP_PASSWORD`
  (or locally: `APPLE_NOTARY_PROFILE` or `APPLE_API_KEY_PATH` / `APPLE_API_KEY_ID` /
  `APPLE_API_ISSUER_ID`)

The `build-macos` job only imports signing credentials on tag pushes (`github.event_name == 'push'`),
deletes the temporary keychain in an `always()` step, and never sees the minisign release key: no job in the
workflow did (the DMGs were minisign-signed on the release machine by `add-unix-release-assets.ps1`, now removed).

## Deep links

`packaging/macos/Info.plist.in` declares `CFBundleURLTypes` for the `ssh` and `telnet` URL schemes
(see [deep-links.md](deep-links.md)).
