#!/bin/bash
# tmux control mode ("Open tmux session as tabs") end-to-end test, headless (Xvfb + lavapipe) with
# synthetic XTest input, a THROWAWAY data directory and a PRIVATE tmux server. No fixture is needed:
# the tab is a local shell tab, and the checks ask tmux itself what it holds.
#
#   scripts/e2e-tmux.sh [output-dir]      (default: target/e2e-tmux)
#
# The private server: TMUX_TMPDIR points into the output directory before the app starts, so the
# `tmux -CC new-session -A -s main` the app types in its shell uses a socket of its own, and so do
# this script's `tmux list-windows -t main` calls. The server is killed when the script ends.
# The setting "tmux control mode" is set to Auto (the banner "Attach native tabs" is skipped; the
# Ask banner is covered by the unit tests of the app).
#   1. Attach: the palette entry "Open tmux session as tabs" starts the session `main`; tmux lists
#      it with one window and one control-mode client (the app).
#   2. New window: a click on "+" at the right end of the second tab row; tmux lists two windows.
#   3. Close window: Ctrl+Shift+W on that window's tab (the call its x makes) and Return on the "Close this tab?" question; tmux lists one again.
#   4. Detach: a click on "Detach tmux" in the Overview; the session is still in `tmux list-sessions`,
#      its client is gone, and the tab is a plain shell again (typing in it works).
#   5. Attach again: the same session, still one window; a click on + makes a second window again.
# Positions: the second row's "+" is a fixed square at the right edge of the window, the Overview
# item the first item of that row; the Detach button is found by its red fill in a screenshot (the
# only red thing in the Overview). The screenshots must be looked at by eye.
set -u
[ "${NEKOTERM_E2E_REAL_BUS:-0}" = 1 ] || export DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/target/e2e-tmux}
rm -rf "$OUT"; mkdir -p "$OUT"
export LC_ALL=C.UTF-8
export HOME="$OUT/home"; mkdir -p "$HOME"
printf 'PS1="\\$ "\n' > "$HOME/.bashrc"

# tmux 3.2 or newer is what the feature needs; fail clearly when this machine has less (or none).
command -v tmux >/dev/null || { echo "FAIL: tmux is not installed (the feature needs 3.2 or newer)"; exit 1; }
TV=$(tmux -V | sed -n 's/^tmux [a-z-]*\([0-9][0-9]*\.[0-9][0-9]*\).*/\1/p')
case "$TV" in
  [3-9].*|[1-9][0-9].*) [ "$(printf '%s\n3.2\n' "$TV" | sort -V | head -1)" = 3.2 ] || TV="" ;;
  *) TV="" ;;
esac
[ -n "$TV" ] || { echo "FAIL: $(tmux -V): the feature needs tmux 3.2 or newer"; exit 1; }
echo "info: $(tmux -V)"

# The private server, in a folder of its own under /tmp (a socket path is limited to about 107
# bytes, which a deep CI workspace under $OUT could pass).
export TMUX_TMPDIR
TMUX_TMPDIR=$(mktemp -d /tmp/nt-tmx.XXXXXX) || { echo "FAIL: no folder for the tmux socket"; exit 1; }
chmod 700 "$TMUX_TMPDIR"
unset TMUX TMUX_PANE
cleanup_extra() { tmux kill-server >/dev/null 2>&1; rm -rf "$TMUX_TMPDIR"; return 0; }

export OUT                                # the shell in the tab writes marker files there
. "$ROOT/scripts/lib-e2e.sh"

# wait_cond EXPR [SECS]: wait until a shell expression holds.
wait_cond() { for _ in $(seq $(( ${2:-15} * 10 ))); do eval "$1" && return 0; sleep 0.1; done; return 1; }
wids() { tmux list-windows -t main -F '#{window_id}' 2>/dev/null; }
nwin() { tmux list-windows -t main 2>/dev/null | wc -l; }
nclients() { tmux list-clients -t main 2>/dev/null | wc -l; }
run() { $XI type "$1"; key Return "${2:-0.5}"; }
set_mode_auto() { python3 - "$DATA/nekoterm.db" <<'PY'
import sqlite3, sys
c = sqlite3.connect(sys.argv[1])
c.execute("INSERT OR REPLACE INTO settings(key, value, updated_at) VALUES ('ui.tmux_cc_mode', '\"auto\"', 0)")
c.commit()
PY
}
# Centre of the red pixels of the window (the Danger button), read from an xwd dump without Pillow.
red_centre() { xwd -id "$W" -out "$OUT/red.xwd" 2>/dev/null; python3 - "$OUT/red.xwd" <<'PY'
import struct, sys
d = open(sys.argv[1], "rb").read()
h = struct.unpack(">25I", d[:100])
hs, w, ht, bo, bpp, bpl, rm, gm, bm, ncol = h[0], h[4], h[5], h[7], h[11], h[12], h[14], h[15], h[16], h[19]
off = hs + ncol * 12
bpx = bpp // 8
xs = ys = n = 0
sh = lambda m: (m & -m).bit_length() - 1
rs, gs, bs = sh(rm), sh(gm), sh(bm)
for y in range(100, ht):
    row = off + y * bpl
    for x in range(w):
        v = int.from_bytes(d[row + x * bpx: row + x * bpx + bpx], "little" if bo == 0 else "big")
        r, g, b = (v & rm) >> rs, (v & gm) >> gs, (v & bm) >> bs
        if r > 140 and r > g + 60 and r > b + 60:
            xs += x; ys += y; n += 1
print(f"{xs // n} {ys // n} {n}" if n >= 200 else "none")
PY
}

start_app; stop_app
set_mode_auto || { echo "FAIL: could not set the tmux control mode"; exit 1; }
start_app
WIDTH=$(xwininfo -id "$W" | awk '/Width:/{print $2}')
ROW_Y=$((WY + 30 + 14))                 # the second tab row: under the 30 px tab row, 26 px high
PLUS_X=$((WX + WIDTH - 13))             # "+" is a 26 px square at the right end of that row
OVERVIEW_X=$((WX + 45))
shot t01-start

# --- 1. attach
key ctrl+shift+p 0.8
$XI type "Open tmux session as tabs"; sleep 0.6
shot t02-palette
key Return 1.0
check "attach: tmux has the session main with one window" 'wait_cond "[ \"\$(tmux list-sessions -F \"#{session_name}\" 2>/dev/null)\" = main ] && [ \"\$(nwin)\" = 1 ]" 20'
check "attach: the app is one control-mode client of it" 'wait_cond "[ \"\$(tmux list-clients -t main -F \"#{client_control_mode}\" 2>/dev/null)\" = 1 ]" 15'
sleep 1.0
shot t03-attached

# --- 2. new window: the "+" of the second row
FIRST=$(wids)
$XI click $PLUS_X $ROW_Y; sleep 0.8
check "new window: a click on + made a second tmux window" 'wait_cond "[ \"\$(nwin)\" = 2 ]" 15'
NEW=$(wids | grep -vxF "$FIRST")
check "new window: it is the window tmux shows now ($NEW)" '[ -n "$NEW" ] && [ "$(tmux display-message -p -t main "#{window_id}")" = "$NEW" ]'
shot t04-new-window

# --- 3. close the window that is shown (the new one): Ctrl+Shift+W is the x of its tab
key ctrl+shift+w 0.8
shot t05a-close-asks
key Return 1.0                          # the question "Close this tab?" has Close tab focused
check "close window: tmux is back to one window, the first one (the new one closed)" 'wait_cond "[ \"\$(wids)\" = \"\$FIRST\" ]" 15'
check "close window: the session and the app's client are still there" '[ "$(nclients)" = 1 ]'
shot t05-closed-window

# --- 4. detach: the Overview, then its "Detach tmux" button
$XI click $OVERVIEW_X $ROW_Y; sleep 1.0
shot t06-overview
RC=none
for _ in 1 2 3 4 5; do RC=$(red_centre); [ "$RC" != none ] && break; sleep 1; done
check "detach: the Detach tmux button is on screen ($RC)" '[ "$RC" != none ]'
[ "$RC" != none ] || exit 1
set -- $RC
$XI click "$((WX + $1))" "$((WY + $2))"; sleep 1.0
check "detach: the app's client is gone" 'wait_cond "[ \"\$(nclients)\" = 0 ]" 15'
check "detach: the session main is still running with its window" '[ "$(tmux list-sessions -F "#{session_name}" 2>/dev/null)" = main ] && [ "$(nwin)" = 1 ]'
shot t07-detached
run 'echo shell-back > "$OUT/back"' 0.8
check "detach: the tab is a plain shell again (typing works)" 'wait_for "$OUT/back" shell-back 10'

# --- 5. attach again: the same session, and its second row works
key ctrl+shift+p 0.8
$XI type "Open tmux session as tabs"; sleep 0.6
key Return 1.0
check "attach again: the app is a client of the same session" 'wait_cond "[ \"\$(nclients)\" = 1 ] && [ \"\$(nwin)\" = 1 ]" 20'
sleep 1.0
$XI click $PLUS_X $ROW_Y; sleep 0.8
check "attach again: + makes a second window (the second row is back)" 'wait_cond "[ \"\$(nwin)\" = 2 ]" 15'
shot t08-second-attach
alive || { echo "FAIL: the app ended"; FAIL=1; }
[ "$FAIL" = 0 ] || exit 1
exit 0
