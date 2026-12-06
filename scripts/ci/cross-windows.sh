#!/bin/bash
# Cross-check the whole workspace for the Windows targets from a Linux host.
#
#   scripts/ci/cross-windows.sh [--target <triple>]... [target ...]
#
# Default targets: CROSS_TARGETS (space-separated) if set and non-empty, else
# aarch64-pc-windows-msvc x86_64-pc-windows-msvc.
# For each target it runs, over every workspace member (whatever exists on the
# branch: nekoterm-core, nekoterm, and nekoterm-store once it is merged):
#
#   cargo xwin check  --workspace --all-targets      (tests and benches compile)
#   cargo xwin clippy --workspace --all-targets -- -D warnings
#   cargo xwin clippy -p nekoterm-core --features "inband ssh" --all-targets -- -D warnings
#
# and FAILS if any warning is reported in our own crates (`--> crates/...`),
# in addition to any compile error. This only proves the code COMPILES for
# Windows. Nothing here runs a Windows binary.
#
# Requirements on PATH (not installed by this script):
#   cargo-xwin (cargo install cargo-xwin), clang + lld-link + llvm-lib
#   (LLVM >= 17; `--cross-compiler clang` is used, so no clang-cl wrapper is
#   needed), and rustup targets (this script adds them with rustup when missing).
#   scripts/ci/apt-deps.sh cross and scripts/ci/setup-xwin.sh install them on Debian 13.
#
# MICROSOFT LICENCE. With `--cross-compiler clang` cargo-xwin downloads a
# Windows sysroot (MSVC CRT, Windows SDK headers and import libraries, all
# architectures, several GB) into a cache (XWIN_CACHE_DIR, default
# ~/.cache/cargo-xwin) and accepts the licences on your behalf. The sysroot is
# a repackaging of Microsoft's CRT and SDK published on GitHub by the
# trcrsired/windows-msvc-sysroot project (this script pins the release by URL and
# scripts/ci/xwin-sysroot.sha256 records both that URL and the checksum a run is verified against),
# and Microsoft's terms apply to it:
#   https://go.microsoft.com/fwlink/?LinkId=2086102  (Visual Studio / MSVC)
#   https://go.microsoft.com/fwlink/?LinkId=2086103  (Windows SDK)
# Their use is limited to building Windows software. To make that acceptance an
# explicit decision, the script refuses to trigger a first download unless
# NEKOTERM_ACCEPT_MS_SDK_LICENSE=1 is set (CI sets it once, in the job
# definition, after the licences were read). An already populated cache needs no
# variable.
#
# Environment:
#   CROSS_TARGETS                       space-separated target list when no target args are passed
#   XWIN_CACHE_DIR                      cache location (cargo-xwin's own variable; defaults to /opt/xwin-sdk when baked, else ~/.cache/cargo-xwin)
#   NEKOTERM_ACCEPT_MS_SDK_LICENSE=1    allow the first download, see above
#   CROSS_SKIP_CLIPPY=1                 only `check`, no clippy
#   CROSS_VERIFY_SYSROOT=0              skip the sysroot checksum and cache-release check (local runs only; CI always checks); =force re-hashes even a baked /opt/xwin-sdk
#   XWIN_MSVC_SYSROOT_DOWNLOAD_URL      sysroot release to download (default: the pinned "url" line)
#   CROSS_BUILD=1                       also `cargo xwin build -p nekoterm` (debug) per target
#   CARGO_TARGET_DIR                    use a RAM disk or a scratch directory for the (large) output
#
# Known sysroot quirk: bundled SQLite (nekoterm-store) includes <Windows.h> and
# the sysroot is case-sensitive on Linux. If a C compile fails on
# "Windows.h file not found", add a symlink in the cache:
#   ln -s windows.h "$XWIN_CACHE_DIR/windows-msvc-sysroot/windows-msvc-sysroot/include/Windows.h"
# (this script does that itself when the file is missing).
set -uo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
cd "$ROOT" || exit 2

die() { echo "cross-windows: $*" >&2; exit 2; }

TARGETS=()
while [ $# -gt 0 ]; do
  case "$1" in
    --target)
      [ $# -ge 2 ] || die "--target requires a value"
      TARGETS+=("$2")
      shift 2
      ;;
    --target=*)
      TARGETS+=("${1#--target=}")
      shift
      ;;
    -h|--help)
      echo "usage: $0 [--target <triple>]... [target ...]" >&2
      exit 0
      ;;
    -*)
      die "unknown option: $1"
      ;;
    *)
      TARGETS+=("$1")
      shift
      ;;
  esac
done

if [ ${#TARGETS[@]} -eq 0 ] && [ -n "${CROSS_TARGETS:-}" ]; then
  read -r -a TARGETS <<< "$CROSS_TARGETS"
fi
[ ${#TARGETS[@]} -eq 0 ] && TARGETS=(aarch64-pc-windows-msvc x86_64-pc-windows-msvc)

for target in "${TARGETS[@]}"; do
  case "$target" in
    aarch64-pc-windows-msvc|x86_64-pc-windows-msvc) ;;
    *) die "unsupported target '$target' (expected aarch64-pc-windows-msvc or x86_64-pc-windows-msvc)" ;;
  esac
done

for tool in cargo cargo-xwin clang lld-link llvm-lib rustup; do
  command -v "$tool" >/dev/null 2>&1 || die "$tool not found on PATH"
done

BAKED_SDK=${CROSS_BAKED_XWIN_DIR:-/opt/xwin-sdk}
if [ -z "${XWIN_CACHE_DIR+x}" ] && [ -f "$BAKED_SDK/windows-msvc-sysroot/DONE" ]; then
  export XWIN_CACHE_DIR="$BAKED_SDK"
fi
CACHE=${XWIN_CACHE_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/cargo-xwin}

# The licence gate is checked for every requested target, not once for "a cache directory
# exists": the cache must have finished downloading (DONE marker) and hold the import libraries
# of the target's architecture. Layout: windows-msvc-sysroot/windows-msvc-sysroot/lib/<arch>-unknown-windows-msvc.
SYSROOT="$CACHE/windows-msvc-sysroot"
cache_has_arch() {
  local a=$1
  [ -f "$SYSROOT/DONE" ] && [ -n "$(ls -A "$SYSROOT/windows-msvc-sysroot/lib/$a-unknown-windows-msvc" 2>/dev/null)" ]
}
for target in "${TARGETS[@]}"; do
  arch=${target%%-*}
  if ! cache_has_arch "$arch" && [ "${NEKOTERM_ACCEPT_MS_SDK_LICENSE:-}" != "1" ]; then
    die "the Windows SDK cache at $CACHE has no $arch libraries (needed for $target). cargo-xwin would download the MSVC CRT and Windows SDK sysroot and accept Microsoft's licences for you (see the header of this script). Set NEKOTERM_ACCEPT_MS_SDK_LICENSE=1 to proceed."
  fi
done
# Used by scripts/ci/test-cross-gate.sh: stop after the gate.
[ "${CROSS_GATE_ONLY:-0}" = "1" ] && { echo "cross-windows: licence gate passed for ${TARGETS[*]}"; exit 0; }

# The sysroot release is pinned by URL (the "url" line of scripts/ci/xwin-sysroot.sha256), not
# left to cargo-xwin. Without it cargo-xwin asks the GitHub API for the newest release and, when
# that call fails (rate limit, or a GITHUB_TOKEN that is not a GitHub token, as on Forgejo
# runners), silently falls back to a release built into cargo-xwin: two machines then get
# different sysroots from the same command. XWIN_MSVC_SYSROOT_DOWNLOAD_URL is cargo-xwin's own
# override; set it yourself to try another release.
PIN_FILE="$ROOT/scripts/ci/xwin-sysroot.sha256"
PINNED_URL=$(sed -n 's/^url[[:space:]][[:space:]]*//p' "$PIN_FILE" | head -n1 | tr -d '[:space:]')
[ -n "$PINNED_URL" ] || die "no 'url' line in ${PIN_FILE#"$ROOT"/}"
export XWIN_MSVC_SYSROOT_DOWNLOAD_URL=${XWIN_MSVC_SYSROOT_DOWNLOAD_URL:-$PINNED_URL}
# cargo-xwin reuses any finished cache and writes the URL it downloaded into DONE: a cache from
# another release is reported here, by name, before the checksum check would fail on it.
if [ "${CROSS_VERIFY_SYSROOT:-1}" != "0" ] && [ -f "$SYSROOT/DONE" ]; then
  CACHED_URL=$(tr -d '[:space:]' <"$SYSROOT/DONE")
  [ "$CACHED_URL" = "$XWIN_MSVC_SYSROOT_DOWNLOAD_URL" ] ||
    die "the Windows SDK cache at $SYSROOT holds $CACHED_URL, not the pinned $XWIN_MSVC_SYSROOT_DOWNLOAD_URL. Delete that directory to download the pinned release, or set CROSS_VERIFY_SYSROOT=0 to use it anyway (local runs only)."
fi

# llvm-lib is the archiver for the C dependencies (ring, sqlite).
export AR_aarch64_pc_windows_msvc=${AR_aarch64_pc_windows_msvc:-llvm-lib}
export AR_x86_64_pc_windows_msvc=${AR_x86_64_pc_windows_msvc:-llvm-lib}

LOG=$(mktemp)
trap 'rm -f "$LOG"' EXIT
FAILED=0
VERIFIED=

run() {
  echo "+ $*"
  "$@" 2>&1 | tee -a "$LOG"
  return "${PIPESTATUS[0]}"
}

installed_targets=$(rustup target list --installed 2>/dev/null || true)
for target in "${TARGETS[@]}"; do
  case "
$installed_targets
" in
    *"
$target
"*) ;;
    *) rustup target add "$target" >/dev/null 2>&1 || die "cannot add rustup target $target" ;;
  esac
  echo "=== $target ==="
  : > "$LOG"
  # If the sysroot is not populated yet, run a small crate with no C deps first so cargo-xwin
  # downloads the sysroot before we verify it and apply the case-sensitivity symlink for bundled
  # SQLite. On a warm cache we skip this extra Cargo invocation.
  if ! cache_has_arch "${target%%-*}"; then
    run cargo xwin check --cross-compiler clang --target "$target" -p nekoterm-core || FAILED=1
  fi
  # The sysroot exists now: stop unless it is the recorded one (once per run is enough).
  if [ "${CROSS_VERIFY_SYSROOT:-1}" != "0" ] && [ -z "$VERIFIED" ]; then
    PINNED_SHA=$(grep -E '^[0-9a-f]{64}[[:space:]]*$' "$PIN_FILE" 2>/dev/null | head -n1 | tr -d '[:space:]')
    BAKED_SHA=""
    if [ "${CROSS_VERIFY_SYSROOT:-1}" != "force" ] && [ "$CACHE" = "$BAKED_SDK" ] && [ -f "$SYSROOT/VERIFIED_SHA256" ]; then
      BAKED_SHA=$(tr -d '[:space:]' <"$SYSROOT/VERIFIED_SHA256")
    fi
    if [ -n "$PINNED_SHA" ] && [ "$BAKED_SHA" = "$PINNED_SHA" ] && [ -f "$SYSROOT/DONE" ] && [ "$(tr -d '[:space:]' <"$SYSROOT/DONE")" = "$XWIN_MSVC_SYSROOT_DOWNLOAD_URL" ]; then
      echo "cross-windows: using pre-verified baked Windows sysroot ($BAKED_SHA)"
    else
      scripts/ci/verify-xwin-sysroot.sh "$SYSROOT/windows-msvc-sysroot" || die "Windows sysroot checksum check failed"
    fi
    VERIFIED=1
  fi
  INC="$SYSROOT/windows-msvc-sysroot/include"
  if [ -f "$INC/windows.h" ] && [ ! -e "$INC/Windows.h" ]; then ln -s windows.h "$INC/Windows.h" 2>/dev/null || true; fi
  # Clippy is a superset of check; enabling nekoterm-core/inband here checks the whole workspace
  # (including the in-band transfer engine and all tests/benches) in a single pass.
  if [ "${CROSS_SKIP_CLIPPY:-0}" != "1" ]; then
    run cargo xwin clippy --cross-compiler clang --target "$target" --workspace --features nekoterm-core/inband --all-targets -- -D warnings || FAILED=1
  else
    run cargo xwin check --cross-compiler clang --target "$target" --workspace --features nekoterm-core/inband --all-targets || FAILED=1
  fi
  if [ "${CROSS_BUILD:-0}" = "1" ]; then
    run cargo xwin build --cross-compiler clang --target "$target" -p nekoterm || FAILED=1
  fi
  # Any warning that points into one of our crates fails the run (cargo replays cached warnings).
  if grep -E '^\s+--> (crates|scripts)/' "$LOG" >/dev/null 2>&1; then
    echo "cross-windows: warnings in our crates for $target:" >&2
    grep -E -B3 '^\s+--> crates/' "$LOG" | grep -E '^(warning|error)|-->' >&2
    FAILED=1
  fi
done

if [ "$FAILED" -ne 0 ]; then
  echo "cross-windows: FAILED (compile errors or warnings; see above)" >&2
  exit 1
fi
echo "cross-windows: OK for ${TARGETS[*]} (compiles; nothing was run on Windows)"
