#!/bin/bash
# End-to-end input test under Xvfb + lavapipe: starts a normal nekoterm window,
# types into it with XTest, opens and switches tabs with the keyboard shortcuts,
# selects text with the mouse, scrolls, and writes screenshots to the output
# directory (default target/e2e). Inspect the PNGs by eye; the script only
# asserts that the app exits 0 after `exit` in the last tab, that mouse reports
# reach a full-screen program (scripts/mouse_probe.py) and that the wheel there
# produces reports, not arrow keys.
set -u
# Never reach the developer's real keyring from a test (a locked one waits for an unlock dialog);
# NEKOTERM_E2E_REAL_BUS=1 keeps the session bus.
[ "${NEKOTERM_E2E_REAL_BUS:-0}" = 1 ] || export DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/target/e2e}
BIN=${NEKOTERM_BIN:-$ROOT/target/release/nekoterm}
. "$ROOT/scripts/lib-test-hooks.sh"
mkdir -p "$OUT"; rm -f "$OUT"/*.png "$OUT"/*.xwd
export VK_ICD_FILENAMES=${VK_ICD_FILENAMES:-/usr/share/vulkan/icd.d/lvp_icd.json}
# A throwaway data directory: the app opens its store at startup and must never touch the real user data.
rm -rf "$OUT/data"; export NEKOTERM_DATA_DIR=${NEKOTERM_DATA_DIR_OVERRIDE:-$OUT/data}
export NEKOTERM_NO_SHELL_HINT=1   # the one-time shell integration toast would cover the top of screenshots
N=$((90 + RANDOM % 500)); while [ -e "/tmp/.X11-unix/X$N" ]; do N=$((N + 1)); done
export DISPLAY=:$N
Xvfb "$DISPLAY" -screen 0 1280x800x24 >"$OUT/xvfb.log" 2>&1 & XVFB=$!
trap 'kill ${POKER:-0} $XVFB 2>/dev/null' EXIT
for _ in $(seq 50); do [ -e "/tmp/.X11-unix/X$N" ] && break; sleep 0.1; done
# The socket file can exist before Xvfb accepts connections; the app panics ("Failed to initialize X11
# client") if it starts too early. Wait until the server answers (scripts/lib-xvfb.sh).
. "$ROOT/scripts/lib-xvfb.sh"; ensure_xvfb || exit 1
XI="python3 $ROOT/scripts/xinput.py"
"$BIN" >"$OUT/app.log" 2>&1 & APP=$!
W=""; for _ in $(seq 100); do W=$(xwininfo -root -tree | grep -E '1000x640' | grep -oE '0x[0-9a-f]+' | head -1); [ -n "$W" ] && break; sleep 0.1; done
[ -z "$W" ] && { echo "no window"; exit 1; }
( while kill -0 $APP 2>/dev/null; do xprop -id "$W" -set WM_NAME poke 2>/dev/null; sleep 0.1; done ) & POKER=$!
shot() { xwd -id "$W" -out "$OUT/$1.xwd" && python3 "$ROOT/scripts/xwd2png.py" "$OUT/$1.xwd" "$OUT/$1.png" && rm -f "$OUT/$1.xwd"; }
WX=$(xwininfo -id "$W" | awk '/Absolute upper-left X/{print $4}'); WY=$(xwininfo -id "$W" | awk '/Absolute upper-left Y/{print $4}')
sleep 2
$XI move $((WX+500)) $((WY+300)); sleep 0.3
# The left panel is part of the window now: collapse it (Ctrl+Shift+B) so the terminal geometry below is the old one, less the 38 px icon rail (the x coordinates below start after it).
$XI key ctrl+shift+b; sleep 1.2
$XI type 'echo KEYTEST_one; seq 1 150 | tail -n 3'; $XI key Return; sleep 1
$XI key ctrl+shift+t; sleep 1.5
$XI type 'echo second tab; cd /tmp'; $XI key Return; sleep 0.5
$XI type 'ls --color=auto /usr/share/fonts/truetype'; $XI key Return; sleep 1
shot 1-two-tabs
$XI key ctrl+shift+Tab; sleep 0.7
shot 2-back-on-first
$XI key ctrl+Tab; sleep 0.3
$XI type 'seq 1 200'; $XI key Return; sleep 1
$XI wheel up 5; sleep 0.7
shot 3-scrolled-back
$XI key shift+Next; sleep 0.3
$XI key shift+Next; sleep 0.3
$XI type 'echo typing-snaps-to-bottom'; $XI key Return; sleep 0.8
$XI drag $((WX+46)) $((WY+585)) $((WX+458)) $((WY+585)); sleep 0.7
shot 4-selection
$XI key ctrl+shift+c; sleep 0.3; $XI move $((WX+500)) $((WY+300))
$XI type 'echo PASTED:'; $XI key ctrl+shift+v; $XI key Return; sleep 0.8
shot 5-pasted
# Mouse reporting in a real full-screen program: the probe enables 1002 + SGR + alternate scroll.
FAILS=0
check() { if eval "$2"; then echo "PASS  $1"; else echo "FAIL  $1"; FAILS=$((FAILS+1)); fi; }
cp "$ROOT/scripts/mouse_probe.py" /tmp/nt_probe.py; PLOG=/tmp/nt_probe.log; rm -f $PLOG
$XI type "export MOUSE_PROBE_LOG=$PLOG; python3 /tmp/nt_probe.py"; $XI key Return; sleep 1.2
$XI click $((WX+300)) $((WY+200)) 1; sleep 0.4
$XI click $((WX+500)) $((WY+260)) 3; sleep 0.4
$XI move $((WX+400)) $((WY+300)); $XI wheel up 2; $XI wheel down 1; sleep 0.4
$XI drag $((WX+238)) $((WY+330)) $((WX+458)) $((WY+330)); sleep 0.5
shot 5a-mouse-probe
$XI shiftdrag $((WX+68)) $((WY+120)) $((WX+438)) $((WY+120)); sleep 0.6
shot 5b-mouse-probe-shift-selects
check "left press reported (SGR code 0)" "grep -q '^mouse 0 [0-9]* [0-9]* press' $PLOG"
check "left release reported" "grep -q '^mouse 0 [0-9]* [0-9]* release' $PLOG"
check "right press reported (SGR code 2)" "grep -q '^mouse 2 [0-9]* [0-9]* press' $PLOG"
check "wheel up reported (SGR code 64)" "grep -q '^mouse 64 ' $PLOG"
check "wheel down reported (SGR code 65)" "grep -q '^mouse 65 ' $PLOG"
check "drag motion reported (SGR code 32)" "grep -q '^mouse 32 ' $PLOG"
check "wheel did not become arrow keys" "! grep -Eq 'x1b(\\[|O)[AB]' $PLOG"
LINES_BEFORE=$(wc -l < $PLOG)
$XI shiftdrag $((WX+68)) $((WY+150)) $((WX+438)) $((WY+150)); sleep 0.4
check "shift+drag is not reported (local selection)" "[ $LINES_BEFORE -eq \$(wc -l < $PLOG) ]"
$XI type q; sleep 0.8
shot 5c-probe-quit
# less --mouse: a stock pager that takes the wheel through mouse reports.
$XI type 'seq 1 300 | less --mouse'; $XI key Return; sleep 1
$XI move $((WX+400)) $((WY+300)); $XI wheel down 6; sleep 0.8
shot 5d-less-mouse-scrolled
$XI type q; sleep 0.5
$XI key ctrl+shift+w; sleep 0.8
# a shell idle at its prompt with nothing else running closes without a question
shot 6-one-tab-left
$XI resize "$W" 700 420; sleep 1.5
$XI type 'stty size'; $XI key Return; sleep 0.8
shot 7-resized
$XI type 'exit'; $XI key Return
for _ in $(seq 50); do kill -0 $APP 2>/dev/null || break; sleep 0.2; done
if kill -0 $APP 2>/dev/null; then echo "FAIL: app still running after last tab exited"; kill $APP; exit 1; fi
wait $APP; STATUS=$?; echo "app exit status: $STATUS"
[ "$FAILS" -eq 0 ] || { echo "$FAILS check(s) failed"; exit 1; }
exit $STATUS
