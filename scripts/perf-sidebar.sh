#!/bin/bash
# Sidebar performance with 5,000 bookmarks in 200 groups, headless (Xvfb + lavapipe, so software
# rendering: the numbers say nothing about a GPU). Seeds a throwaway database, drives the app with
# synthetic input and reads the `PERF <label> <ms since process start>` lines the app prints when
# NEKOTERM_PERF=1.
#
#   scripts/perf-sidebar.sh [output-dir]      (default: target/perf-sidebar)
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/target/perf-sidebar}
BIN=${NEKOTERM_BIN:-$ROOT/target/release/nekoterm}
rm -rf "$OUT"; mkdir -p "$OUT"
export PATH="$HOME/.cargo/bin:$PATH"
NEKOTERM_DATA_DIR="$OUT/data" cargo test -q -p nekoterm-seed seed_demo_data -- --ignored >"$OUT/seed.log" 2>&1 || { echo "seeding failed"; cat "$OUT/seed.log"; exit 1; }
export VK_ICD_FILENAMES=${VK_ICD_FILENAMES:-/usr/share/vulkan/icd.d/lvp_icd.json}
N=$((90 + RANDOM % 500)); while [ -e "/tmp/.X11-unix/X$N" ]; do N=$((N + 1)); done
export DISPLAY=:$N
Xvfb "$DISPLAY" -screen 0 1280x800x24 -noreset >"$OUT/xvfb.log" 2>&1 & XVFB=$!
trap 'kill ${POKER:-0} ${APP:-0} $XVFB 2>/dev/null' EXIT
for _ in $(seq 50); do [ -e "/tmp/.X11-unix/X$N" ] && break; sleep 0.1; done
# The socket file can exist before Xvfb accepts connections; the app panics ("Failed to initialize X11
# client") if it starts too early. Wait until the server answers (scripts/lib-xvfb.sh).
. "$ROOT/scripts/lib-xvfb.sh"; ensure_xvfb || exit 1
XI="python3 $ROOT/scripts/xinput.py"
NEKOTERM_PERF=1 NEKOTERM_DATA_DIR="$OUT/data" "$BIN" >"$OUT/app.log" 2>&1 & APP=$!
W=""; for _ in $(seq 150); do W=$(xwininfo -root -tree | grep -E '1000x640' | grep -oE '0x[0-9a-f]+' | head -1); [ -n "$W" ] && break; sleep 0.1; done
[ -z "$W" ] && { echo "no window"; cat "$OUT/app.log"; exit 1; }
( while kill -0 $APP 2>/dev/null; do xprop -id "$W" -set WM_NAME poke 2>/dev/null; sleep 0.1; done ) & POKER=$!
$XI focus "$W"
shot() { xwd -id "$W" -out "$OUT/$1.xwd" && python3 "$ROOT/scripts/xwd2png.py" "$OUT/$1.xwd" "$OUT/$1.png" && rm -f "$OUT/$1.xwd"; }
rss() { awk '/VmRSS/{print $2}' /proc/$APP/status; }
WX=$(xwininfo -id "$W" | awk '/Absolute upper-left X/{print $4}'); WY=$(xwininfo -id "$W" | awk '/Absolute upper-left Y/{print $4}')
sleep 4
echo "rss_idle_kib_after_start $(rss)" >>"$OUT/notes.txt"
shot 01-seeded-sidebar
$XI move $((WX+120)) $((WY+300))
echo "mark toggle-hide" >>"$OUT/notes.txt"; $XI key ctrl+shift+b; sleep 1.2
echo "mark toggle-show" >>"$OUT/notes.txt"; $XI key ctrl+shift+b; sleep 1.2
$XI key ctrl+shift+e; sleep 0.5; $XI key Down; sleep 0.4
echo "mark expand-group" >>"$OUT/notes.txt"; $XI key Right; sleep 1.2
shot 02-group-expanded
echo "mark scroll-start" >>"$OUT/notes.txt"; $XI wheel down 40; sleep 1.0; echo "mark scroll-end" >>"$OUT/notes.txt"
shot 03-scrolled
echo "rss_kib_after_scroll $(rss)" >>"$OUT/notes.txt"
$XI key ctrl+shift+l; sleep 0.6
for c in h o s t - 1 9 9 - 2; do echo "mark key-$c" >>"$OUT/notes.txt"; $XI type "$c"; sleep 0.5; done
shot 04-search-results
echo "rss_kib_after_search $(rss)" >>"$OUT/notes.txt"
kill $APP 2>/dev/null; wait $APP 2>/dev/null
python3 - "$OUT" <<'PY'
import sys, re
out = sys.argv[1]
lines = [l.split() for l in open(out + "/app.log") if l.startswith("PERF ")]
ev = [(l[1], float(l[-1]), " ".join(l[2:-1])) for l in lines]
def first(label, after=0.0):
    for lab, t, extra in ev:
        if lab == label and t >= after:
            return t, extra
    return None, None
t_store, _ = first("store-opened"); t_frame, _ = first("first-terminal-frame"); t_rows, e = first("sidebar-rows-ready")
t_render, _ = first("sidebar-paint", t_rows or 0)
print(f"process start -> first terminal frame: {t_frame} ms")
print(f"process start -> store opened + settings loaded: {t_store} ms")
print(f"process start -> {e} sidebar rows built: {t_rows} ms; first sidebar paint after that: {t_render}")
# the shell stamps marks in wall time; measure relative events by label order instead
rows = [(i, lab, t, ex) for i, (lab, t, ex) in enumerate(ev)]
def span(a, b):
    ta = [t for _, lab, t, ex in rows if lab == a]
    tb = [t for _, lab, t, ex in rows if lab == b]
    return ta, tb
hide = [t for _, lab, t, _ in rows if lab == "sidebar-hide"]; show = [t for _, lab, t, _ in rows if lab == "sidebar-show"]
for t0 in show:
    nxt = [t for _, lab, t, _ in rows if lab == "sidebar-paint" and t >= t0]
    print(f"show sidebar: toggle -> first sidebar paint {round(nxt[0]-t0, 2) if nxt else None} ms")
# expand: the toggle keystroke is traced ("sidebar-toggle"); the latency is from there to the rows being
# rebuilt with more rows than at the start, and on to the next sidebar paint. (Absolute timestamps
# since process start are not latencies.)
base = int(e.split()[0]) if e else 0
toggles = [t for lab, t, _ in ev if lab == "sidebar-toggle"]
for lab, t, ex in ev:
    if lab == "sidebar-rows-ready" and ex and int(ex.split()[0]) > base:
        t0 = max([x for x in toggles if x <= t], default=None)
        nxt = [t2 for l2, t2, _ in ev if l2 == "sidebar-paint" and t2 >= t]
        lat = round(t - t0, 2) if t0 is not None else None
        print(f"expand group: toggle -> rows rebuilt ({ex} rows) {lat} ms; -> sidebar painted {round(nxt[0]-t0, 2) if (nxt and t0 is not None) else None} ms")
        break
# search keystrokes: search-start -> rows-ready (query result applied) -> next render
last_start = None
res = []
for lab, t, ex in ev:
    if lab == "search-start":
        last_start = (t, ex)
    elif lab == "sidebar-rows-ready" and last_start:
        nxt = [t2 for l2, t2, _ in ev if l2 == "sidebar-paint" and t2 >= t]
        res.append((last_start[1], round(t - last_start[0], 2), round(nxt[0] - last_start[0], 2) if nxt else None, ex))
        last_start = None
for q, applied, painted, ex in res:
    print(f"search '{q}': keystroke handled -> rows ready {applied} ms, -> sidebar painted {painted} ms ({ex} rows)")
renders = [t for lab, t, _ in ev if lab == "sidebar-render"]
print("sidebar renders total:", len(renders))
PY
cat "$OUT/notes.txt" | grep rss
