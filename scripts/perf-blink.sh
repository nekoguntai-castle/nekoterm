#!/bin/bash
# Cost of the blinking cursor on an idle, focused window (headless, software rendering: the
# numbers say nothing about a GPU). Starts the app with `cursor_blink` on in a throwaway data
# directory, lets it settle, then samples per-thread CPU time over a window of idle time and
# counts the frames the app painted (NEKOTERM_PERF=1 prints one `PERF paint` per terminal frame).
#
#   scripts/perf-blink.sh [output-dir] [blink|noblink]     (default: target/perf-blink, blink)
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/target/perf-blink}
MODE=${2:-blink}
BIN=${NEKOTERM_BIN:-$ROOT/target/release/nekoterm}
SECS=${BLINK_SECONDS:-6}
rm -rf "$OUT"; mkdir -p "$OUT"
export PATH="$HOME/.cargo/bin:$PATH"
export NEKOTERM_DATA_DIR="$OUT/data"
if [ "$MODE" = blink ]; then
  NEKOTERM_SEED_JSON='{"cursor_blink":true}' cargo test -q --release -p nekoterm-seed seed_settings_json -- --ignored >"$OUT/seed.log" 2>&1 || { cat "$OUT/seed.log"; exit 1; }
else
  NEKOTERM_SEED_JSON='{"cursor_blink":false}' cargo test -q --release -p nekoterm-seed seed_settings_json -- --ignored >"$OUT/seed.log" 2>&1 || { cat "$OUT/seed.log"; exit 1; }
fi
export VK_ICD_FILENAMES=${VK_ICD_FILENAMES:-/usr/share/vulkan/icd.d/lvp_icd.json}
export SHELL=/bin/bash
N=$((90 + RANDOM % 500)); while [ -e "/tmp/.X11-unix/X$N" ]; do N=$((N + 1)); done
export DISPLAY=:$N
Xvfb "$DISPLAY" -screen 0 1280x800x24 -noreset >"$OUT/xvfb.log" 2>&1 & XVFB=$!
trap 'kill $APP $XVFB 2>/dev/null' EXIT
for _ in $(seq 50); do [ -e "/tmp/.X11-unix/X$N" ] && break; sleep 0.1; done
# The socket file can exist before Xvfb accepts connections; the app panics ("Failed to initialize X11
# client") if it starts too early. Wait until the server answers (scripts/lib-xvfb.sh).
. "$ROOT/scripts/lib-xvfb.sh"; ensure_xvfb || exit 1
NEKOTERM_PERF=1 NEKOTERM_NO_WELCOME=1 "$BIN" >"$OUT/app.log" 2>&1 & APP=$!
W=""; for _ in $(seq 150); do W=$(xwininfo -root -tree | grep -E '1000x640' | grep -oE '0x[0-9a-f]+' | head -1); [ -n "$W" ] && break; sleep 0.1; done
[ -z "$W" ] && { echo "no window"; cat "$OUT/app.log"; exit 1; }
# No window manager: X events are what wake gpui's frame loop, so poke now and then (slowly: each
# poke is itself a repaint request, so it is only done outside the measured window).
python3 "$ROOT/scripts/xinput.py" focus "$W"
for _ in 1 2 3 4 5 6; do xprop -id "$W" -set WM_NAME poke; sleep 0.3; done
sleep "${BLINK_SETTLE:-2}"
cpu_threads() { python3 - "$APP" <<'PY'
import os, sys
pid = sys.argv[1]
tck = os.sysconf("SC_CLK_TCK")
out = {}
for t in os.listdir(f"/proc/{pid}/task"):
    try:
        comm = open(f"/proc/{pid}/task/{t}/comm").read().strip()
        f = open(f"/proc/{pid}/task/{t}/stat").read().rsplit(")", 1)[1].split()
        ticks = int(f[11]) + int(f[12])
    except Exception:
        continue
    g = "software_renderer" if comm.startswith("llvmpipe") else comm
    out[g] = out.get(g, 0) + ticks / tck
print("|".join(f"{k}={v:.3f}" for k, v in sorted(out.items())))
PY
}
frames() { grep -c "^PERF first-terminal-frame\|^PERF terminal-paint" "$OUT/app.log"; }
B=$(cpu_threads); F0=$(grep -c "^PERF" "$OUT/app.log")
sleep "$SECS"
A=$(cpu_threads); F1=$(grep -c "^PERF" "$OUT/app.log")
python3 - "$B" "$A" "$SECS" "$F0" "$F1" "$MODE" <<'PY'
import sys
b = dict(kv.rsplit("=", 1) for kv in sys.argv[1].split("|")); a = dict(kv.rsplit("=", 1) for kv in sys.argv[2].split("|"))
secs = float(sys.argv[3]); mode = sys.argv[6]
tot = 0.0; rows = []
for k in a:
    d = float(a[k]) - float(b.get(k, 0))
    tot += d
    if d >= 0.01:
        rows.append((k, d))
print(f"mode={mode} window={secs}s total_cpu={tot:.3f}s ({100*tot/secs:.1f}% of one core)")
print("  busiest threads:", ", ".join(f"{k} {d:.3f}s" for k, d in sorted(rows, key=lambda r: -r[1])[:6]))
PY
echo "perf lines during the window: $((F1 - F0))"
