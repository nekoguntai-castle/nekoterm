#!/bin/bash
# Serial tabs, headless (Xvfb + lavapipe), with a pseudo-terminal pair standing in for the device
# (scripts/pty_device.py: a symlink "ttyFAKE0" that can be unplugged and replugged) and a THROWAWAY
# data directory seeded by `cargo test seed_stream_bookmarks`.
#
#   scripts/e2e-serial.sh [output-dir]      (default: target/e2e-serial)
#
# What the tab shows is checked through its text session log (on for this run) and what reached the device
# through the device's rx.log; screenshots are saved for the eye. A pty cannot show DTR/RTS/BREAK moving
# a wire, nor real USB unplugging: those are not verified here.
#   A. open from a bookmark; device output appears; typed text reaches the device; no local echo.
#   B. local echo: the typed text is drawn (Echo event) but is not in the session log and still reaches the device.
#   C. unplug and replug: NekoTerm's own notice lines appear (distinct from device text, not in the log);
#      input typed while the link is down is not replayed.
#   D. DTR, RTS, BREAK and the baud menu in the bar do not crash the app (a pty refuses some of them: the tab says so).
#   E. closing the tab releases the port.
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/target/e2e-serial}
rm -rf "$OUT"; mkdir -p "$OUT/logs" "$OUT/dev"
export PATH="$HOME/.cargo/bin:$PATH"
. "$ROOT/scripts/lib-e2e.sh"
LOGS="$OUT/logs"
python3 "$ROOT/scripts/pty_device.py" "$OUT/dev" >"$OUT/device.out" 2>&1 & DEVICE=$!
wait_for "$OUT/device.out" READY 10 || { echo "device did not start"; cat "$OUT/device.out"; exit 1; }
DEV="$OUT/dev/ttyFAKE0"
CTL="$OUT/dev/ctl"
RX="$OUT/dev/rx.log"
send() { echo "send $1" >> "$CTL"; sleep 0.8; }
seed NEKOTERM_SEED_TELNET_PORT=23 NEKOTERM_SEED_SERIAL_PORT="$DEV" NEKOTERM_SEED_LOG_DIR="$LOGS" NEKOTERM_SEED_LOG_MODE=text
# Bar buttons (window coordinates of a 1000x640 window; see the screenshots).
BAR_Y=43
pts() { ls -l /proc/$APP/fd 2>/dev/null | grep -c '/dev/pts/'; }

start_app
shot a00-start

# --- A: open from a bookmark
pick SerialPty 2.0
shot a01-serial-open
LOGA="$LOGS/serial_SerialPty.log"
send 'hello from the device\r\n'
send 'second line\r\n'
$XI type "ls -l"; key Return 1.0
shot a02-device-text-and-typing
check "A: the device's text was logged" 'wait_for "$LOGA" "hello from the device" 6'
check "A: the typed command reached the device" 'wait_for "$RX" "ls -l" 6'
check "A: no escape sequences in the text log" '! grep -aqP "\x1b" "$LOGA"'
check "A: without local echo the typed text is not in the log" '! grep -aq "ls -l" "$LOGA"'
check "A: the port is open (the app holds a pty)" '[ "$(pts)" -ge 1 ]'

# --- C: unplug and replug
echo unplug >> "$CTL"; sleep 2.0
shot c03-unplugged
$XI type "typed-while-away"; key Return 0.8
echo replug >> "$CTL"; sleep 3.0
shot c04-replugged
send 'back again\r\n'
shot c05-after-replug
check "C: after the replug the device's text arrives again" 'wait_for "$LOGA" "back again" 8'
check "C: NekoTerm's notices are not in the session log" '! grep -aqi "NekoTerm" "$LOGA"'
check "C: the text typed while the link was down was not replayed" '! grep -aq "typed-while-away" "$RX"'
$XI type "after-replug"; key Return 1.0
check "C: typing works again after the replug" 'wait_for "$RX" "after-replug" 6'

# --- D: bar controls do not crash (positions are those of the 1000x640 window)
shot d06-bar
for X in 755 817 876 950; do
  $XI click $((WX+X)) $((WY+BAR_Y)); sleep 0.8
  shot "d07-click-$X"
done
key Escape 0.3
$XI click $((WX+600)) $((WY+300)); sleep 0.5
check "D: the app is still running after DTR, RTS, BREAK and the baud menu" alive

# --- B: local echo (the first tab is closed first: a port is open once)
key ctrl+shift+w 1.0; key Return 1.5
pick SerialEcho 2.0
shot b08-echo-tab
$XI type "echoed-text"; sleep 1.0
shot b09-echo-shown
LOGB="$LOGS/serial_SerialEcho.log"
check "B: the typed text reached the device" 'wait_for "$RX" "echoed-text" 6'
send 'device-reply\r\n'
check "B: the device text was logged" 'wait_for "$LOGB" "device-reply" 6'
check "B: the local echo is not in the session log (it is not output)" '! grep -aq "echoed-text" "$LOGB"'

# --- E: closing the tab releases the port
BEFORE=$(pts)
key ctrl+shift+w 1.0
shot e10-close-confirm
key Return 1.5   # the question starts on Close
AFTER=$(pts)
check "E: closing the serial tabs released the ports" '[ "$AFTER" -lt "$BEFORE" ]'
check "the app survived" alive
stop_app
echo quit >> "$CTL"
[ "$FAIL" = 0 ] && echo "e2e-serial: all passed" || echo "e2e-serial: FAILED"
exit "$FAIL"
