# Shared helpers for the telnet, serial and logging end-to-end scripts (source it, do not run it).
# Expects ROOT and OUT; sets up a throwaway data directory, Xvfb with software Vulkan, and gives
# start_app / stop_app / shot / key / check / pick (open a bookmark from the sidebar by name).
#
# The window must be looked at by eye: every script saves numbered screenshots in $OUT.
. "$ROOT/scripts/lib-xvfb.sh"
BIN=${NEKOTERM_BIN:-$ROOT/target/release/nekoterm}
. "$ROOT/scripts/lib-test-hooks.sh"
DATA="$OUT/data"
# NEKOTERM_NO_SHELL_HINT: the one-time shell integration toast would cover the top of screenshots.
export NEKOTERM_DATA_DIR="$DATA" SHELL=/bin/bash NEKOTERM_NO_SHELL_HINT=1
export VK_ICD_FILENAMES=${VK_ICD_FILENAMES:-/usr/share/vulkan/icd.d/lvp_icd.json}
N=$((90 + RANDOM % 500)); while [ -e "/tmp/.X11-unix/X$N" ]; do N=$((N + 1)); done
export DISPLAY=:$N
Xvfb "$DISPLAY" -screen 0 1280x800x24 -noreset >"$OUT/xvfb.log" 2>&1 & XVFB=$!
cleanup_lib() {
  for p in "${POKER:-}" "${APP:-}" "${XVFB:-}" "${DEVICE:-}"; do [ -n "$p" ] && kill "$p" 2>/dev/null; done
  type cleanup_extra >/dev/null 2>&1 && cleanup_extra
  return 0
}
trap cleanup_lib EXIT
for _ in $(seq 50); do [ -e "/tmp/.X11-unix/X$N" ] && break; sleep 0.1; done
XI="python3 $ROOT/scripts/xinput.py"
MASTER="correct horse battery staple"
FAIL=0
check() { if eval "$2"; then echo "ok:   $1"; else echo "FAIL: $1"; FAIL=1; fi; }
. "$ROOT/scripts/lib-shot.sh"
key() { $XI key "$1"; sleep "${2:-0.25}"; }
alive() { [ -n "${APP:-}" ] && kill -0 "$APP" 2>/dev/null; }
seed() { # seed [VAR=value ...]: write the stream bookmarks into the throwaway data directory
  ( cd "$ROOT" && env "$@" NEKOTERM_DATA_DIR="$DATA" cargo test -q --release -p nekoterm-seed seed_stream_bookmarks -- --ignored >"$OUT/seed.log" 2>&1 ) || { cat "$OUT/seed.log"; exit 1; }
}
start_app() {
  ensure_xvfb || exit 1
  local r0; r0=$(log_count "E2E_READY window")
  "$BIN" ${APP_ARGS:-} >>"$OUT/app.log" 2>&1 & APP=$!
  W=""; for _ in $(seq 300); do W=$(xwininfo -root -tree | grep -E '1000x640|1100x700' | grep -oE '0x[0-9a-f]+' | head -1); [ -n "$W" ] && break; sleep 0.05; done
  [ -z "$W" ] && { echo "no window"; cat "$OUT/app.log"; exit 1; }
  ( while kill -0 $APP 2>/dev/null; do xprop -id "$W" -set WM_NAME poke 2>/dev/null; sleep 0.1; done ) & POKER=$!
  WX=$(xwininfo -id "$W" | awk '/Absolute upper-left X/{print $4}'); WY=$(xwininfo -id "$W" | awk '/Absolute upper-left Y/{print $4}')
  if wait_log_gt "E2E_READY window" "$r0" 5; then sleep 0.2; else sleep 1.0; fi
  $XI move $((WX+600)) $((WY+300))
}
stop_app() {
  [ -n "${APP:-}" ] || return 0
  kill "$APP" 2>/dev/null; wait "$APP" 2>/dev/null; kill "${POKER:-}" 2>/dev/null; APP=""; sleep 0.15
}
# Open a bookmark from the sidebar by (part of its) name: search, move into the list, Enter.
pick() {
  key ctrl+shift+l 0.4
  $XI type "$1"; sleep 0.6
  key Down 0.4
  key Return "${2:-1.5}"
}
# Established TCP connections of the app to a port.
conns() { ss -Htnp state established "( dport = :$1 )" 2>/dev/null | grep -c "pid=$APP,"; }
# Wait until a file contains a string (fixed), up to N seconds.
wait_for() { for _ in $(seq $(( ${3:-20} * 20 ))); do grep -aqF -- "$2" "$1" 2>/dev/null && return 0; sleep 0.05; done; return 1; }
# Count lines matching a fixed string in app.log.
log_count() { local n; n=$(grep -acF -- "$1" "$OUT/app.log" 2>/dev/null); echo "${n:-0}"; }
# Wait until app.log has more than PREV lines matching a fixed string, up to N seconds.
wait_log_gt() {
  local pat=$1 prev=${2:-0} secs=${3:-20}
  for _ in $(seq $(( secs * 20 ))); do
    [ "$(log_count "$pat")" -gt "$prev" ] && return 0
    sleep 0.05
  done
  return 1
}
# Wait until a file exists, up to N seconds.
wait_file() {
  local path=$1 secs=${2:-15}
  for _ in $(seq $(( secs * 20 ))); do
    [ -e "$path" ] && return 0
    sleep 0.05
  done
  return 1
}
