#!/bin/bash
# Run `nekoterm --selftest` headless: Xvfb + lavapipe (software Vulkan), poke
# the window so gpui paints without a window manager, take a screenshot after
# the coloured-text step, and leave result.json / screenshot.png in the output
# directory.
#
#   scripts/selftest.sh [output-dir]      (default: target/selftest)
#
# Needs: Xvfb, xwininfo, xprop, xwd, python3 with Pillow, and the lavapipe
# Vulkan driver (mesa-vulkan-drivers).
set -u
# Never reach the developer's real keyring from a test (a locked one waits for an unlock dialog);
# NEKOTERM_E2E_REAL_BUS=1 keeps the session bus.
[ "${NEKOTERM_E2E_REAL_BUS:-0}" = 1 ] || export DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/target/selftest}
BIN=${NEKOTERM_BIN:-$ROOT/target/release/nekoterm}
mkdir -p "$OUT"
rm -f "$OUT"/result.json "$OUT"/step1.ready "$OUT"/screenshot.* "$OUT"/wait-screenshot
touch "$OUT/wait-screenshot"

export VK_ICD_FILENAMES=${VK_ICD_FILENAMES:-/usr/share/vulkan/icd.d/lvp_icd.json}
# A throwaway data directory: the app opens its store at startup and must never touch the real user data.
rm -rf "$OUT/data"; export NEKOTERM_DATA_DIR=${NEKOTERM_DATA_DIR_OVERRIDE:-$OUT/data}
# Fades off: a screenshot never catches a dialog halfway in.
export NEKOTERM_REDUCE_MOTION=1
# What the script types must not land in the history file of the person running it. Bash and zsh keep a
# HISTFILE they inherit, unless a start-up file sets its own.
export HISTFILE="$OUT/shell-history"

# Pick a free display number.
N=$((90 + RANDOM % 500))
while [ -e "/tmp/.X11-unix/X$N" ]; do N=$((N + 1)); done
export DISPLAY=:$N
Xvfb "$DISPLAY" -screen 0 1280x800x24 -noreset >"$OUT/xvfb.log" 2>&1 &
XVFB=$!
cleanup() { kill "${POKER:-0}" 2>/dev/null; kill "$XVFB" 2>/dev/null; }
trap cleanup EXIT
for _ in $(seq 50); do [ -e "/tmp/.X11-unix/X$N" ] && break; sleep 0.1; done
# The socket file can exist before Xvfb accepts connections; the app panics ("Failed to initialize X11
# client") if it starts too early. Wait until the server answers (scripts/lib-xvfb.sh).
. "$ROOT/scripts/lib-xvfb.sh"; ensure_xvfb || exit 1

"$BIN" ${NEKOTERM_SELFTEST_ARGS:-} --selftest "$OUT" >"$OUT/app.log" 2>&1 &
APP=$!

find_window() { xwininfo -root -tree 2>/dev/null | grep -E '1000x640' | grep -oE '0x[0-9a-f]+' | head -1; }

# Without a window manager the window does not paint until it gets an X event.
W=""
for _ in $(seq 100); do
  W=$(find_window)
  [ -n "$W" ] && break
  sleep 0.1
done
if [ -z "$W" ]; then echo "selftest: window never appeared" >&2; kill "$APP" 2>/dev/null; cat "$OUT/app.log" >&2; exit 1; fi
xprop -id "$W" -set WM_NAME poke
[ -n "${SELFTEST_FOCUS:-}" ] && python3 "$ROOT/scripts/xinput.py" focus "$W"
# Keep poking: with no window manager, X events are what wake gpui's frame loop.
( while kill -0 "$APP" 2>/dev/null; do xprop -id "$W" -set WM_NAME poke 2>/dev/null; sleep 0.1; done ) &
POKER=$!

# Wait for the coloured-text step, then screenshot.
for _ in $(seq 400); do
  [ -e "$OUT/step1.ready" ] && break
  kill -0 "$APP" 2>/dev/null || break
  sleep 0.1
done
if [ -e "$OUT/step1.ready" ]; then
  xwd -id "$W" -out "$OUT/screenshot.xwd" 2>>"$OUT/app.log" \
    && python3 "$ROOT/scripts/xwd2png.py" "$OUT/screenshot.xwd" "$OUT/screenshot.png" \
    && rm -f "$OUT/screenshot.xwd"
fi
touch "$OUT/screenshot.taken"

wait "$APP"
STATUS=$?
rm -f "$OUT/wait-screenshot"
echo "nekoterm exit status: $STATUS"
[ -e "$OUT/result.json" ] && cat "$OUT/result.json"
exit "$STATUS"
