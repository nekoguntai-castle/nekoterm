#!/bin/bash
# Remote Desktop (VNC + RDP Classic + RDP Graphics) end-to-end test, headless (Xvfb + lavapipe)
# with synthetic XTest input, a THROWAWAY data directory and HOME, an isolated (nonexistent)
# session bus, and the remote-desktop fixture (TigerVNC, x11vnc, xrdp, FreeRDP shadow).
#
#   scripts/e2e-remote-desktop.sh [output-dir]    (default: target/e2e-remote-desktop)
#
# Exercises:
#   1. VNC Fixture (TigerVNC): unlock throwaway vault, connect, receive frames, verify screenshot
#      contains the rendered reference pattern (not blank/black), cycle VNC quality preset, close tab.
#   2. RDP Classic (xrdp, gfx=false): connect with saved password & self-signed TOFU pin, receive
#      frames, verify screenshot contains the rendered reference pattern, close tab.
#   3. RDP Graphics (xrdp, gfx=true): connect with MS-RDPEGFX enabled, receive frames, verify
#      screenshot contains the rendered reference pattern, close tab.
# The shots must also be looked at by eye.
set -u
[ "${NEKOTERM_E2E_REAL_BUS:-0}" = 1 ] || export DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/target/e2e-remote-desktop}
rm -rf "$OUT"; mkdir -p "$OUT"
export PATH="$HOME/.cargo/bin:$PATH"
E2E_WIN_RE=1000x640 E2E_READY_SIDEBAR=1 E2E_READY_SECS=10
. "$ROOT/scripts/lib-e2e.sh"

FIXTURE="$ROOT/crates/nekoterm-core/tests/fixture/rd-fixture.sh"
cleanup_extra() { bash "$FIXTURE" stop >/dev/null 2>&1; }
eval "$(bash "$FIXTURE" start)" || { echo "FAIL: rd fixture failed to start"; exit 1; }

( cd "$ROOT" && \
  NEKOTERM_DATA_DIR="$DATA" \
  NEKOTERM_SEED_TIGERVNC_PORT="$TIGERVNC_PORT" \
  NEKOTERM_SEED_XRDP_PORT="$XRDP_PORT" \
  NEKOTERM_SEED_VNC_PASSWORD="$VNC_PASSWORD" \
  NEKOTERM_SEED_RDP_USER="$RDP_USER" \
  NEKOTERM_SEED_RDP_PASSWORD="$RDP_PASSWORD" \
  timeout 900 cargo test -q --release -p nekoterm-seed seed_rd_bookmarks -- --ignored ) \
  >"$OUT/seed.log" 2>&1 || { cat "$OUT/seed.log"; exit 1; }

export PYTHONUSERBASE="${PYTHONUSERBASE:-$HOME/.local}"
export HOME="$OUT/home"; mkdir -p "$HOME"

# Verify a rendered remote-desktop screenshot contains real pattern.png pixels (not blank/black):
# checks that the canvas region has non-black pixels from at least 3 of the 4 solid-color quadrants
# (red, green, blue, yellow) of tests/fixture/rd/pattern.py.
has_pattern_pixels() {
  python3 -W ignore - "$1" <<'PY'
import sys
from PIL import Image

im = Image.open(sys.argv[1]).convert("RGB")
w, h = im.size
# Canvas area: to the right of sidebar (~240px) and below tab+control bar (~90px).
crop = im.crop((min(260, w // 3), min(95, h // 4), w - 12, h - 12))
red = green = blue = yellow = bright = 0
for r, g, b in crop.getdata():
    if r + g + b > 90:
        bright += 1
    if r > 170 and g < 90 and b < 90:
        red += 1
    elif g > 150 and r < 90 and b < 110:
        green += 1
    elif b > 170 and r < 80 and g < 130:
        blue += 1
    elif r > 190 and g > 170 and b < 90:
        yellow += 1
quads = sum(1 for c in (red, green, blue, yellow) if c >= 200)
if bright < 5000 or quads < 3:
    print(f"pattern check failed: bright={bright} red={red} green={green} blue={blue} yellow={yellow}", file=sys.stderr)
    sys.exit(1)
PY
}

# Read the last logged center (x y) of an E2E_EVENT rd_btn with given id.
rd_btn_xy() {
  awk -v id="id=$1" '
    /E2E_EVENT rd_btn / && index($0, id) {
      x=""; y=""
      for (i = 1; i <= NF; i++) {
        if ($i ~ /^x=/) x = substr($i, 3)
        if ($i ~ /^y=/) y = substr($i, 3)
      }
      if (x != "" && y != "") last = x " " y
    }
    END { if (last != "") print last }
  ' "$OUT/app.log"
}

close_rd_tab() {
  local port=$1
  key ctrl+shift+w 0.8
  if [ "$(conns "$port")" != "0" ]; then
    key Return 0.8
  fi
  for _ in $(seq 40); do
    [ "$(conns "$port")" = "0" ] && return 0
    sleep 0.2
  done
  return 1
}

start_app

# --- 1. VNC Fixture (unlock vault on first connect, verify frame pixels & quality preset switch)
C0=$(log_count "E2E_EVENT rd_connected=VNC")
F0=$(log_count "E2E_EVENT rd_frame=1")
pick "VNC Fixture" 1.0
# Vault is locked at start; unlock once for all three bookmarks.
$XI type "$MASTER"; key Return 1.0
check "VNC Fixture connected" 'wait_log_gt "E2E_EVENT rd_connected=VNC" "$C0" 30'
check "VNC Fixture received frame" 'wait_log_gt "E2E_EVENT rd_frame=1" "$F0" 30'
sleep 0.8
shot_png v01-vnc
check "VNC screenshot renders non-blank reference pattern" 'has_pattern_pixels "$OUT/v01-vnc.png"'

# Cycle VNC quality preset by clicking the Quality chip in the control bar.
Q0=$(log_count "E2E_EVENT rd_quality=")
BTN_XY=$(rd_btn_xy "rd-vnc-quality")
check "VNC quality button bounds reported" '[ -n "$BTN_XY" ]'
if [ -n "$BTN_XY" ]; then
  read -r BX BY <<< "$BTN_XY"
  $XI click $((WX + BX)) $((WY + BY))
  check "VNC quality preset changed on click" 'wait_log_gt "E2E_EVENT rd_quality=" "$Q0" 10'
  sleep 0.4
fi
check "VNC tab closed cleanly" 'close_rd_tab "$TIGERVNC_PORT"'

# --- 2. RDP Classic (xrdp, gfx=false)
C0=$(log_count "E2E_EVENT rd_connected=RDP")
F0=$(log_count "E2E_EVENT rd_frame=1")
pick "RDP Classic" 1.0
check "RDP Classic connected" 'wait_log_gt "E2E_EVENT rd_connected=RDP" "$C0" 30'
check "RDP Classic received frame" 'wait_log_gt "E2E_EVENT rd_frame=1" "$F0" 30'
sleep 1.2
shot_png r01-classic
check "RDP Classic screenshot renders non-blank reference pattern" 'has_pattern_pixels "$OUT/r01-classic.png"'
check "RDP Classic tab closed cleanly" 'close_rd_tab "$XRDP_PORT"'

# --- 3. RDP Graphics (xrdp, gfx=true)
C0=$(log_count "E2E_EVENT rd_connected=RDP")
F0=$(log_count "E2E_EVENT rd_frame=1")
pick "RDP Graphics" 1.0
check "RDP Graphics connected" 'wait_log_gt "E2E_EVENT rd_connected=RDP" "$C0" 30'
check "RDP Graphics received frame" 'wait_log_gt "E2E_EVENT rd_frame=1" "$F0" 30'
sleep 1.2
shot_png r02-gfx
check "RDP Graphics screenshot renders non-blank reference pattern" 'has_pattern_pixels "$OUT/r02-gfx.png"'
check "RDP Graphics tab closed cleanly" 'close_rd_tab "$XRDP_PORT"'

stop_app
exit $FAIL
