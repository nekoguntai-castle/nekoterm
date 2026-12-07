#!/usr/bin/env bash
# Refuse a Linux nekoterm binary that must not be packaged: wrong architecture,
# built with the update test hooks, or reporting a version other than expected.
#
# Mirrors scripts/macos/check-bin-version.sh:
#   1. ELF architecture check (64-bit little-endian ELF for x86_64 or aarch64).
#   2. Static byte scan: must NOT contain NEKOTERM_UPDATE_TEST_*.
#   3. Dynamic check: `<bin> --version` must print exactly `nekoterm <version>`
#      and must NOT mention "test hooks". If the host cannot execute the binary
#      (e.g. cross-built arm64 on x86_64), fail unless --allow-unchecked.
#   4. Re-hash the file to guard against concurrent modification (TOCTOU).
#
# Usage:
#   scripts/linux/check-bin-version.sh --bin <path> --arch <x64|arm64> [--version <ver>] [--allow-unchecked]
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
BIN=""
ARCH=""
VERSION=""
ALLOW_UNCHECKED=0
SKIP_STATIC_SCAN=0

while [ "$#" -gt 0 ]; do
  case "$1" in
    --bin)
      [ "$#" -ge 2 ] || { echo "check-bin-version.sh: --bin requires a path" >&2; exit 2; }
      BIN=$2; shift 2 ;;
    --arch)
      [ "$#" -ge 2 ] || { echo "check-bin-version.sh: --arch requires x64 or arm64" >&2; exit 2; }
      ARCH=$2; shift 2 ;;
    --version)
      [ "$#" -ge 2 ] || { echo "check-bin-version.sh: --version requires a value" >&2; exit 2; }
      VERSION=$2; shift 2 ;;
    --allow-unchecked)
      ALLOW_UNCHECKED=1; shift ;;
    --skip-static-scan)
      # Test only: verify the dynamic --version check catches hooks by itself.
      SKIP_STATIC_SCAN=1; shift ;;
    -h|--help)
      echo "usage: $0 --bin <path> --arch <x64|arm64> [--version <ver>] [--allow-unchecked]"
      exit 0 ;;
    *)
      echo "check-bin-version.sh: unknown argument: $1" >&2; exit 2 ;;
  esac
done

[ -n "$BIN" ] || { echo "check-bin-version.sh: --bin is required" >&2; exit 2; }
[ -f "$BIN" ] || { echo "check-bin-version.sh: binary not found: $BIN" >&2; exit 1; }
[ -n "$ARCH" ] || { echo "check-bin-version.sh: --arch is required" >&2; exit 2; }

case "$ARCH" in
  x64)   WANT_ELF="x86_64" ;;
  arm64) WANT_ELF="aarch64" ;;
  *)     echo "check-bin-version.sh: --arch must be x64 or arm64 (got '$ARCH')" >&2; exit 2 ;;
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
if ! [[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-rc\.[1-9][0-9]*)?$ ]]; then
  echo "check-bin-version.sh: version '$VERSION' is not X.Y.Z or X.Y.Z-rc.N" >&2
  exit 1
fi

HASH_BEFORE=$(sha256sum "$BIN" | awk '{print $1}')

# 1. ELF architecture check.
GOT_ARCH=$(python3 - "$BIN" <<'PY'
import struct, sys
with open(sys.argv[1], "rb") as f:
    hdr = f.read(20)
if len(hdr) < 20 or hdr[:4] != b"\x7fELF":
    sys.stderr.write(f"not an ELF binary: {sys.argv[1]}\n")
    sys.exit(1)
ei_class, ei_data = hdr[4], hdr[5]
if ei_class != 2 or ei_data != 1:
    sys.stderr.write(f"unexpected ELF class/endianness ({ei_class}, {ei_data})\n")
    sys.exit(1)
(e_machine,) = struct.unpack("<H", hdr[18:20])
names = {62: "x86_64", 183: "aarch64"}
print(names.get(e_machine, f"unknown({e_machine})"))
PY
) || {
  echo "check-bin-version.sh: $BIN is not a valid 64-bit ELF binary" >&2
  exit 1
}
if [ "$GOT_ARCH" != "$WANT_ELF" ]; then
  echo "check-bin-version.sh: architecture mismatch: $BIN is '$GOT_ARCH', expected '$WANT_ELF'" >&2
  exit 1
fi

# 2. Static scan: refuse any build containing NEKOTERM_UPDATE_TEST_* strings.
if [ "$SKIP_STATIC_SCAN" -eq 0 ]; then
  if LC_ALL=C grep -a -q -e "NEKOTERM_UPDATE_TEST_" -e "NEKOTERM_FILES_RATE_LIMIT" -e "NEKOTERM_OFFER_SECONDS" -e "NEKOTERM_AUTOLOCK_SECONDS" -e "NEKOTERM_NO_SHELL_HINT" -e "NEKOTERM_NO_WELCOME" "$BIN"; then
    echo "check-bin-version.sh: REFUSING to package $BIN: it contains test-hook names (NEKOTERM_UPDATE_TEST_*, NEKOTERM_FILES_RATE_LIMIT, NEKOTERM_OFFER_SECONDS, NEKOTERM_AUTOLOCK_SECONDS, NEKOTERM_NO_SHELL_HINT, NEKOTERM_NO_WELCOME). Build without --features update-test-hooks or test-hooks." >&2
    exit 1
  fi
fi

# 3. Dynamic check: ask `<bin> --version`.
HOST_ARCH=$(uname -m)
if [ "$HOST_ARCH" != "$WANT_ELF" ]; then
  MSG="$BIN is $WANT_ELF and this host is $HOST_ARCH (cannot execute), so '--version' was NOT checked (static test-hooks scan passed)."
  if [ "$ALLOW_UNCHECKED" -eq 0 ]; then
    echo "check-bin-version.sh: $MSG Pass --allow-unchecked to accept that." >&2
    exit 1
  fi
  echo "WARNING: check-bin-version.sh: $MSG (--allow-unchecked)" >&2
  echo "  ok  $BIN ($WANT_ELF, static scan only; sha256 $HASH_BEFORE)"
  exit 0
fi

OUT=$("$BIN" --version 2>&1) || {
  echo "check-bin-version.sh: '$BIN --version' failed (output: $OUT)" >&2
  exit 1
}
OUT=$(printf '%s' "$OUT" | tr -d '\r' | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//')

case "$OUT" in
  *"test hooks"*)
    echo "check-bin-version.sh: REFUSING to package $BIN: built with update test hooks (--version says: $OUT)." >&2
    exit 1
    ;;
esac

if [ "$OUT" != "nekoterm $VERSION" ]; then
  echo "check-bin-version.sh: REFUSING to package $BIN: --version says '$OUT', expected 'nekoterm $VERSION'." >&2
  exit 1
fi

# 4. Re-hash to confirm the file did not change while being checked.
HASH_AFTER=$(sha256sum "$BIN" | awk '{print $1}')
if [ "$HASH_BEFORE" != "$HASH_AFTER" ]; then
  echo "check-bin-version.sh: $BIN changed while it was being checked" >&2
  exit 1
fi

echo "  ok  $BIN ($WANT_ELF) reports '$OUT' (no test hooks; sha256 $HASH_AFTER)"
