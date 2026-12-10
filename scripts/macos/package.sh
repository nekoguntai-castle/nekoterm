#!/usr/bin/env bash
# Package a built macOS nekoterm binary into NekoTerm.app and a compressed
# drag-to-Applications disk image:
#   NekoTerm-<version>-macos-<arch>.dmg (+ .sha256)
#
# Optional Apple Developer signing & notarization (activated only when env vars
# are set; falls back cleanly to ad-hoc codesigning so local and dry-run builds
# work without Apple Developer credentials):
#   CODESIGN_IDENTITY         Developer ID Application identity (if unset: ad-hoc `-`)
#   APPLE_NOTARY_PROFILE      keychain profile name for `xcrun notarytool submit`
#   -- or --
#   APPLE_ID + APPLE_TEAM_ID + APPLE_APP_PASSWORD
#   -- or --
#   APPLE_API_KEY_PATH + APPLE_API_KEY_ID + APPLE_API_ISSUER_ID
#
# Usage:
#   scripts/macos/package.sh --arch <arm64|x64> --bin <path> --out-dir <dir> \
#     [--version <ver>] [--icon <icns>] [--notices <file>] [--skip-notices] \
#     [--allow-unchecked] [--verify-dmg]
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
ARCH=""
BIN=""
OUT_DIR=""
VERSION=""
ICON=""
NOTICES=""
SKIP_NOTICES=0
ALLOW_UNCHECKED=0
VERIFY_DMG=0

while [ "$#" -gt 0 ]; do
  case "$1" in
    --arch)            ARCH=$2; shift 2 ;;
    --bin)             BIN=$2; shift 2 ;;
    --out-dir)         OUT_DIR=$2; shift 2 ;;
    --version)         VERSION=$2; shift 2 ;;
    --icon)            ICON=$2; shift 2 ;;
    --notices)         NOTICES=$2; shift 2 ;;
    --skip-notices)    SKIP_NOTICES=1; shift ;;
    --allow-unchecked) ALLOW_UNCHECKED=1; shift ;;
    --verify-dmg)      VERIFY_DMG=1; shift ;;
    -h|--help)
      sed -n '2,22p' "$0"
      exit 0 ;;
    *)
      echo "package.sh: unknown argument: $1" >&2; exit 2 ;;
  esac
done

[ -n "$ARCH" ] || { echo "package.sh: --arch is required (arm64 or x64)" >&2; exit 2; }
[ -n "$BIN" ] || { echo "package.sh: --bin is required" >&2; exit 2; }
[ -n "$OUT_DIR" ] || { echo "package.sh: --out-dir is required" >&2; exit 2; }
[ -f "$BIN" ] || { echo "package.sh: binary not found: $BIN" >&2; exit 1; }

case "$ARCH" in
  arm64) TRIPLE="aarch64-apple-darwin" ;;
  x64)   TRIPLE="x86_64-apple-darwin" ;;
  *)     echo "package.sh: --arch must be arm64 or x64 (got '$ARCH')" >&2; exit 2 ;;
esac

if [ -z "$VERSION" ]; then
  VERSION=$(awk '
    /^\[package\]/ { in_pkg = 1; next }
    /^\[/ { in_pkg = 0 }
    in_pkg && /^version[[:space:]]*=/ {
      sub(/^[^"]*"/, "")
      sub(/".*$/, "")
      print
      exit
    }
  ' "$ROOT/crates/nekoterm/Cargo.toml")
fi
if ! [[ "$VERSION" =~ ^([0-9]+\.[0-9]+\.[0-9]+)(-rc\.([1-9][0-9]*))?$ ]]; then
  echo "package.sh: version '$VERSION' is not X.Y.Z or X.Y.Z-rc.N" >&2
  exit 1
fi
BASE_VERSION="${BASH_REMATCH[1]}"
RC_NUM="${BASH_REMATCH[3]:-}"
# CFBundleVersion must be strictly numeric dot-separated integers for Apple notarization/LaunchServices.
if [ -n "$RC_NUM" ]; then
  BUNDLE_VERSION="${BASE_VERSION}.${RC_NUM}"
else
  BUNDLE_VERSION="${BASE_VERSION}"
fi

# 1. Verify binary architecture, no update test hooks, and exact version string.
CHECK_ARGS=(--bin "$BIN" --arch "$ARCH" --version "$VERSION")
if [ "$ALLOW_UNCHECKED" -eq 1 ]; then
  CHECK_ARGS+=(--allow-unchecked)
fi
"$ROOT/scripts/macos/check-bin-version.sh" "${CHECK_ARGS[@]}"
BIN_SHA=$(shasum -a 256 "$BIN" | awk '{print $1}')

WORK=$(mktemp -d "${TMPDIR:-/tmp}/nekoterm-pkg.XXXXXX")
MOUNT_POINT=""
cleanup() {
  if [ -n "$MOUNT_POINT" ] && [ -d "$MOUNT_POINT" ]; then
    hdiutil detach "$MOUNT_POINT" -quiet -force >/dev/null 2>&1 || true
  fi
  rm -rf "$WORK"
}
trap cleanup EXIT

STAGE="$WORK/dmg-root"
APP="$STAGE/NekoTerm.app"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources/licenses" "$STAGE/licenses"

# 2. Copy binary and re-check SHA-256 against verified bytes.
cp "$BIN" "$APP/Contents/MacOS/nekoterm"
chmod 755 "$APP/Contents/MacOS/nekoterm"
COPIED_SHA=$(shasum -a 256 "$APP/Contents/MacOS/nekoterm" | awk '{print $1}')
if [ "$COPIED_SHA" != "$BIN_SHA" ]; then
  echo "package.sh: binary hash changed while copying into NekoTerm.app" >&2
  exit 1
fi

# 3. Render Info.plist and validate with plutil.
sed \
  -e "s|@SHORT_VERSION@|${VERSION}|g" \
  -e "s|@BUNDLE_VERSION@|${BUNDLE_VERSION}|g" \
  "$ROOT/packaging/macos/Info.plist.in" >"$APP/Contents/Info.plist"
plutil -lint "$APP/Contents/Info.plist" >/dev/null

# 4. Bundle icon (.icns).
if [ -n "$ICON" ]; then
  [ -f "$ICON" ] || { echo "package.sh: --icon not found: $ICON" >&2; exit 1; }
  cp "$ICON" "$APP/Contents/Resources/NekoTerm.icns"
else
  "$ROOT/scripts/macos/make-icon.sh" --out "$APP/Contents/Resources/NekoTerm.icns"
fi

# 5. Shell integration assets.
if [ -d "$ROOT/assets/shell-integration" ]; then
  cp -R "$ROOT/assets/shell-integration" "$APP/Contents/Resources/shell-integration"
fi

# 6. Licences (NekoTerm LICENSE + macOS third-party Rust notices).
cp "$ROOT/LICENSE" "$APP/Contents/Resources/licenses/NekoTerm-LICENSE.txt"
cp "$ROOT/LICENSE" "$STAGE/licenses/NekoTerm-LICENSE.txt"
if [ "$SKIP_NOTICES" -eq 0 ]; then
  if [ -n "$NOTICES" ]; then
    [ -f "$NOTICES" ] || { echo "package.sh: --notices not found: $NOTICES" >&2; exit 1; }
    cp "$NOTICES" "$APP/Contents/Resources/licenses/THIRD-PARTY-RUST.txt"
  else
    python3 "$ROOT/scripts/gen-third-party.py" --platform macos \
      --target "$TRIPLE" \
      --output "$APP/Contents/Resources/licenses/THIRD-PARTY-RUST.txt"
  fi
  cp "$APP/Contents/Resources/licenses/THIRD-PARTY-RUST.txt" "$STAGE/licenses/THIRD-PARTY-RUST.txt"
fi

# 7. README and Applications symlink in DMG root.
cp "$ROOT/packaging/macos/README.txt" "$STAGE/README.txt"
ln -s /Applications "$STAGE/Applications"

# 8. Code-sign NekoTerm.app (Developer ID + hardened runtime if configured, else ad-hoc).
if [ -n "${CODESIGN_IDENTITY:-}" ]; then
  echo "signing NekoTerm.app with Developer ID identity"
  codesign \
    --force \
    --options runtime \
    --timestamp \
    --entitlements "$ROOT/packaging/macos/entitlements.plist" \
    --sign "$CODESIGN_IDENTITY" \
    "$APP"
  codesign --verify --deep --strict --verbose=2 "$APP"
else
  echo "signing NekoTerm.app ad-hoc (CODESIGN_IDENTITY not set)"
  codesign --force --deep --sign - "$APP"
  codesign --verify --deep --strict "$APP"
fi

# 9. Build compressed read-only DMG.
mkdir -p "$OUT_DIR"
DMG_NAME="NekoTerm-${VERSION}-macos-${ARCH}.dmg"
DMG_PATH="$(cd "$OUT_DIR" && pwd)/${DMG_NAME}"
TMP_DMG="$WORK/${DMG_NAME}"

hdiutil create \
  -volname "NekoTerm ${VERSION}" \
  -srcfolder "$STAGE" \
  -ov \
  -format UDZO \
  -imagekey zlib-level=9 \
  "$TMP_DMG" >/dev/null

# 10. Optionally sign and notarize the DMG when Apple Developer credentials are configured.
if [ -n "${CODESIGN_IDENTITY:-}" ]; then
  echo "signing ${DMG_NAME}"
  codesign --force --timestamp --sign "$CODESIGN_IDENTITY" "$TMP_DMG"
  codesign --verify --verbose=2 "$TMP_DMG"

  NOTARY_ARGS=()
  if [ -n "${APPLE_NOTARY_PROFILE:-}" ]; then
    NOTARY_ARGS=(--keychain-profile "$APPLE_NOTARY_PROFILE")
  elif [ -n "${APPLE_API_KEY_PATH:-}" ] && [ -n "${APPLE_API_KEY_ID:-}" ] && [ -n "${APPLE_API_ISSUER_ID:-}" ]; then
    NOTARY_ARGS=(--key "$APPLE_API_KEY_PATH" --key-id "$APPLE_API_KEY_ID" --issuer "$APPLE_API_ISSUER_ID")
  elif [ -n "${APPLE_ID:-}" ] && [ -n "${APPLE_TEAM_ID:-}" ] && [ -n "${APPLE_APP_PASSWORD:-}" ]; then
    NOTARY_ARGS=(--apple-id "$APPLE_ID" --team-id "$APPLE_TEAM_ID" --password "$APPLE_APP_PASSWORD")
  fi

  if [ "${#NOTARY_ARGS[@]}" -gt 0 ]; then
    echo "submitting ${DMG_NAME} for Apple notarization"
    xcrun notarytool submit "$TMP_DMG" "${NOTARY_ARGS[@]}" --wait
    xcrun stapler staple "$TMP_DMG"
    xcrun stapler validate "$TMP_DMG"
  else
    echo "skipping notarization (no APPLE_NOTARY_PROFILE / API key / APPLE_ID credentials set)"
  fi
fi

mv -f "$TMP_DMG" "$DMG_PATH"

# 11. Write .sha256 sidecar (matches release.ps1 convention; not published on GitHub where .minisig covers it).
DMG_SHA=$(shasum -a 256 "$DMG_PATH" | awk '{print $1}')
printf '%s  %s\n' "$DMG_SHA" "$DMG_NAME" >"${DMG_PATH}.sha256"

# 12. Optional mount-and-inspect verification.
if [ "$VERIFY_DMG" -eq 1 ]; then
  MOUNT_POINT="$WORK/mnt"
  mkdir -p "$MOUNT_POINT"
  hdiutil attach "$DMG_PATH" -mountpoint "$MOUNT_POINT" -nobrowse -readonly -quiet
  [ -d "$MOUNT_POINT/NekoTerm.app" ] || { echo "package.sh: verify failed: NekoTerm.app missing in DMG" >&2; exit 1; }
  [ -x "$MOUNT_POINT/NekoTerm.app/Contents/MacOS/nekoterm" ] || { echo "package.sh: verify failed: executable missing in DMG" >&2; exit 1; }
  [ -f "$MOUNT_POINT/NekoTerm.app/Contents/Info.plist" ] || { echo "package.sh: verify failed: Info.plist missing in DMG" >&2; exit 1; }
  [ -f "$MOUNT_POINT/NekoTerm.app/Contents/Resources/NekoTerm.icns" ] || { echo "package.sh: verify failed: NekoTerm.icns missing in DMG" >&2; exit 1; }
  [ -f "$MOUNT_POINT/NekoTerm.app/Contents/Resources/licenses/NekoTerm-LICENSE.txt" ] || { echo "package.sh: verify failed: LICENSE missing in DMG" >&2; exit 1; }
  if [ "$SKIP_NOTICES" -eq 0 ]; then
    [ -s "$MOUNT_POINT/NekoTerm.app/Contents/Resources/licenses/THIRD-PARTY-RUST.txt" ] || { echo "package.sh: verify failed: THIRD-PARTY-RUST.txt missing in DMG" >&2; exit 1; }
  fi
  [ -L "$MOUNT_POINT/Applications" ] || { echo "package.sh: verify failed: Applications symlink missing in DMG" >&2; exit 1; }
  [ "$(readlink "$MOUNT_POINT/Applications")" = "/Applications" ] || { echo "package.sh: verify failed: Applications symlink wrong target" >&2; exit 1; }
  [ -f "$MOUNT_POINT/README.txt" ] || { echo "package.sh: verify failed: README.txt missing in DMG" >&2; exit 1; }
  plutil -lint "$MOUNT_POINT/NekoTerm.app/Contents/Info.plist" >/dev/null
  codesign --verify --deep --strict "$MOUNT_POINT/NekoTerm.app"
  hdiutil detach "$MOUNT_POINT" -quiet
  MOUNT_POINT=""
  echo "  verified DMG contents and code signature: ${DMG_NAME}"
fi

DMG_SIZE=$(stat -f '%z' "$DMG_PATH")
echo "wrote ${DMG_PATH} (${DMG_SIZE} bytes, sha256 ${DMG_SHA})"
