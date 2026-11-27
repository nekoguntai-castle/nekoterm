#!/bin/bash
# Verify the Windows sysroot that cargo-xwin downloaded against the checksum recorded in
# scripts/ci/xwin-sysroot.sha256.
#
#   scripts/ci/verify-xwin-sysroot.sh <sysroot dir> [checksum file]
#
# <sysroot dir> is the tree holding include/ and lib/ (cross-windows.sh passes
# $XWIN_CACHE_DIR/windows-msvc-sysroot/windows-msvc-sysroot). The hash covers the relative path
# and content of every regular file (symlinks, such as the Windows.h fix, are left out), sorted
# bytewise, so it does not depend on the machine, the time or the download order.
#
# Why a checksum: cargo-xwin fetches the newest release of the sysroot repackaging, and the
# sysroot is several GB, so the repository records what the CI runs were verified against.
# If upstream moves, the job fails here instead of silently building against a different SDK.
#
# Exit: 0 match, 1 mismatch or no recorded value (both print the computed value), 2 usage error.
set -uo pipefail

DIR=${1:-}
FILE=${2:-$(cd "$(dirname "$0")" && pwd)/xwin-sysroot.sha256}
[ -d "$DIR" ] || { echo "verify-xwin-sysroot: no sysroot directory '$DIR'" >&2; exit 2; }

want=$(grep -E '^[0-9a-f]{64}[[:space:]]*$' "$FILE" 2>/dev/null | head -n1 | tr -d '[:space:]')
got=$(cd "$DIR" && find . -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum | sha256sum | cut -d' ' -f1)
n=$(cd "$DIR" && find . -type f | wc -l)
[ "$n" -gt 0 ] || { echo "verify-xwin-sysroot: no files under $DIR" >&2; exit 2; }
[ -n "$got" ] || { echo "verify-xwin-sysroot: could not hash $DIR" >&2; exit 2; }

if [ -z "$want" ]; then
  cat >&2 <<MSG
verify-xwin-sysroot: no checksum recorded in ${FILE#"$PWD"/}.
Computed for the sysroot cargo-xwin just downloaded:
  $got
To accept it, put exactly that line (after the comments) into the file and commit it. Review
what you are accepting first: this is Microsoft's CRT and Windows SDK, repackaged by a third party.
MSG
  exit 1
fi
if [ "$got" != "$want" ]; then
  cat >&2 <<MSG
verify-xwin-sysroot: the Windows sysroot does not match ${FILE#"$PWD"/}.
  recorded: $want
  computed: $got
cargo-xwin fetched different content than the one this repository was verified against (upstream
published a new release, or the cache is damaged). To accept the new sysroot deliberately, replace
the recorded line with the computed value and commit it; the CI cache key changes with the file.
MSG
  exit 1
fi
echo "verify-xwin-sysroot: OK ($got)"
