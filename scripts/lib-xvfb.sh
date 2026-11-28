# Source it (needs DISPLAY, OUT and XVFB, the pid of the Xvfb the script started).
# ensure_xvfb: is Xvfb still accepting connections? A bounded wait; if not, restart it once and say so.
# (The app panics with "Failed to initialize X11 client" when it starts against a dead server.)
ensure_xvfb() {
  local i n=${DISPLAY#:}
  for i in $(seq 25); do xdpyinfo -display "$DISPLAY" >/dev/null 2>&1 && return 0; sleep 0.2; done
  echo "info: Xvfb on $DISPLAY does not answer; restarting it once"
  kill "${XVFB:-}" 2>/dev/null; wait "${XVFB:-}" 2>/dev/null
  rm -f "/tmp/.X11-unix/X$n" "/tmp/.X$n-lock"
  Xvfb "$DISPLAY" -screen 0 1280x800x24 >>"$OUT/xvfb.log" 2>&1 & XVFB=$!
  for i in $(seq 50); do xdpyinfo -display "$DISPLAY" >/dev/null 2>&1 && { echo "info: Xvfb restarted"; return 0; }; sleep 0.2; done
  echo "FAIL: Xvfb on $DISPLAY could not be restarted"; return 1
}
