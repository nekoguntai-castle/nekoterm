# macOS packaging and release workflow

Back to [building.md](building.md).

## Release assets

When a `v<X.Y.Z>` or `v<X.Y.Z-rc.N>` tag is pushed on GitHub, `.github/workflows/release.yml`
builds macOS (`arm64`, `x64`) and Linux (`x64`, `arm64`) and keeps them as run artifacts with SHA-256 manifests; it
signs and publishes nothing. On the release machine, `scripts/windows/add-unix-release-assets.ps1` downloads them,
checks them against the manifests, and signs them with the project's minisign release key (key id
`EA8BA53E8E3CAB99`, trusted comment `file:<name> version:<version>`) next to the Windows files, and
`publish-github-release.ps1 -MacOsArches arm64,x64 -LinuxArches x64,arm64` publishes all assets under the same GitHub
release. See "Release workflow (GitHub)" in `docs/windows-arm64.md`.

macOS release assets:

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
workflow does (the DMGs are minisign-signed on the release machine by `add-unix-release-assets.ps1`).

## Deep links

`packaging/macos/Info.plist.in` declares `CFBundleURLTypes` for the `ssh` and `telnet` URL schemes
(see [deep-links.md](deep-links.md)).
