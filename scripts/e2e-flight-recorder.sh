#!/bin/bash
# Flight recorder end-to-end test, headless (Xvfb + lavapipe) with synthetic XTest input, a
# THROWAWAY data directory and HOME, and an isolated (nonexistent) session bus. No fixture needed.
#
#   scripts/e2e-flight-recorder.sh [output-dir]      (default: target/e2e-flight-recorder)
#
# The timeline is read the way a user gets it out: "Copy Markdown", pasted into a file.
#   1. Commands are recorded with their exit status.
#   2. A password typed at a no-echo prompt, and that command's text, are not in it; a token is redacted.
#   3. "Clear timeline" empties it.
#   4. Nothing recorded reaches the data directory or the app's log, also after the app has quit.
# The shots must be looked at by eye.
set -u
[ "${NEKOTERM_E2E_REAL_BUS:-0}" = 1 ] || export DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/target/e2e-flight-recorder}
rm -rf "$OUT"; mkdir -p "$OUT"
export LC_ALL=C.UTF-8
export PYTHONUSERBASE="${PYTHONUSERBASE:-$HOME/.local}"
export HOME="$OUT/home"; mkdir -p "$HOME"
# Every prompt adds a line to $OUT/prompts, so the script waits for the shell instead of guessing.
printf 'PS1="\\$ "\nunset HISTFILE\ntty > "%s/tty"\nPROMPT_COMMAND='"'"'echo >> "%s/prompts"'"'"'\n. "%s"\n' \
  "$OUT" "$OUT" "$ROOT/assets/shell-integration/nekoterm.bash" > "$HOME/.bashrc"
E2E_WIN_RE=1000x640
. "$ROOT/scripts/lib-e2e.sh"
export OUT
run() { $XI seq type "$1" key Return sleep "${2:-0.5}"; }
prompts() { wc -l 2>/dev/null < "$OUT/prompts" || echo 0; }
# wait_for WHAT CONDITION: up to 15 s; then time for the app to take in what the shell printed.
wait_for() {
  for _ in $(seq 150); do eval "$2" && { sleep 0.8; return 0; }; sleep 0.1; done
  echo "FAIL: waited in vain for $1"; FAIL=1; return 1
}
# run_done COMMAND: run it and wait for the next prompt.
run_done() { local n; n=$(prompts); run "$1" 0; wait_for "the prompt after: $1" "[ \$(prompts) -gt $n ]"; }
# A program reads hidden input: no echo, but whole lines (the shell's own line editor has neither).
reads_hidden() { local t; t=$(stty -a -F "$(cat "$OUT/tty")" 2>/dev/null); [[ $t == *" -echo "* && $t == *" icanon"* ]]; }
palette() { $XI seq key ctrl+shift+p sleep 0.6 type "$1" sleep 0.5 key Return sleep "${2:-1}"; }
click() { $XI click $((WX + $1)) $((WY + $2)); sleep "${3:-0.4}"; }
# timeline NAME: with the drawer open, Copy Markdown, then paste it into $OUT/NAME through the terminal.
timeline() {
  click 262 621 0.6
  click 600 200 0.3
  run "cat > \"\$OUT/$1\"" 0.5
  $XI seq key ctrl+shift+v sleep 0.9 key Return sleep 0.9 key Return sleep 0.2 key ctrl+d sleep 0.6
}
has() { grep -qF -- "$2" "$OUT/$1"; }

start_app
wait_for "the first prompt" '[ "$(prompts)" -gt 0 ]'
run_done "echo hello-recorder"
run_done "ls /nope-recorder"
run "read -s X" 0
wait_for "the hidden prompt" reads_hidden
run_done "s3cret-typed-word"
run_done "echo token=abcdef1234567890"
palette "toggle flight recorder" 1.2
shot f01-timeline
timeline first.md
check "the copied timeline is Markdown with text in it ($(wc -l < "$OUT/first.md") lines)" '[ "$(wc -l < "$OUT/first.md")" -gt 5 ]'
check "a command is in the timeline" 'has first.md "echo hello-recorder"'
check "its output is in the timeline" '[ "$(grep -cF hello-recorder "$OUT/first.md")" -ge 2 ]'
check "a failed command is in the timeline" 'has first.md "ls /nope-recorder"'
check "a command that read hidden input is marked" 'grep -qi "hidden input" "$OUT/first.md"'
check "the text typed at the hidden prompt is not there" '! has first.md s3cret-typed-word'
check "the token is redacted" 'has first.md "[REDACTED]" && ! has first.md abcdef1234567890'

click 937 621 0.6
shot f02-cleared
click 600 200 0.3
run_done "echo after-clear"
timeline second.md
check "a command after Clear timeline is recorded" 'has second.md "echo after-clear"'
check "Clear timeline removed the earlier commands" '! has second.md hello-recorder'

stop_app
check "nothing recorded is in the data directory" '! grep -raqE "hello-recorder|nope-recorder|s3cret-typed-word|abcdef1234567890" "$DATA"'
check "nothing recorded is in the app's log" '! grep -aqE "hello-recorder|nope-recorder|s3cret-typed-word|abcdef1234567890" "$OUT/app.log"'
exit $FAIL
