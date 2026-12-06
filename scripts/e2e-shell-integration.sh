#!/bin/bash
# Shell integration end-to-end test, headless (Xvfb + lavapipe) with synthetic XTest input, a
# THROWAWAY data directory and a throwaway HOME (so the real shell start-up files are not read).
# No SSH fixture is needed.
#
#   scripts/e2e-shell-integration.sh [output-dir]      (default: target/e2e-shell-integration)
#
# The bash snippet of assets/shell-integration is sourced by hand in the pane (nothing is injected).
# Scenarios (every pane is a real bash on its own pty):
#   1. Before the snippet: the window title already names the shell's directory (the OS fallback).
#   2. After it: `cd` into a directory with a space; the window title follows ("~" for home).
#   3. A split and a new tab open in that directory (their `pwd` is written by the new shells).
#   4. `true`, `false`, 80 lines of output, `true`: the gutter shows a red mark only for the prompt of
#      `false`; "previous prompt" twice puts that prompt at the top of the view (red mark at the top
#      edge), "next prompt" moves it away again, and past the last prompt the view is at the bottom.
#   5. "Copy the output of the last command" (command palette): the clipboard is pasted into `cat`; the two-line paste asks first and is answered with Paste
#      and compared with the output.
#   6. Hostile reports: an OSC 7 with another host and shell syntax in the path is shown as text
#      (host:path), nothing is run, a split from it does NOT start in that path, a 1 MB report is
#      ignored without a hang, control characters are removed, 3000 reports in a loop leave the last
#      one in the title (rate limited, trailing edge delivered), and the real directory comes back
#      at the next prompt.
#   7. The rule "terminal output never chooses a directory the app acts on", in a pane WITHOUT the
#      snippet: an OSC 7 (no host) and an OSC 9;9 printed by plain output change neither the title nor
#      where a new tab / split starts (both follow the real directory, `cd` included); a report from a
#      foreground program is shown while it runs and gone when it exits; a split made while a program
#      reports a directory that EXISTS locally (file://evil/tmp) still starts in the real directory.
# The bash snippet itself (PS1-rewriting PROMPT_COMMAND, set -u, sourced twice, array, child shells)
# is tested first by scripts/test-shell-snippets.sh under a real interactive bash.
# The screenshots must be looked at by eye.
set -u
# Never reach the developer's real keyring from a test; NEKOTERM_E2E_REAL_BUS=1 keeps the session bus.
[ "${NEKOTERM_E2E_REAL_BUS:-0}" = 1 ] || export DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/target/e2e-shell-integration}
rm -rf "$OUT"; mkdir -p "$OUT"
export PATH="$HOME/.cargo/bin:$PATH"
export LC_ALL=C.UTF-8
# The shells get a throwaway HOME; python keeps finding its user packages (Pillow) in the real one.
export PYTHONUSERBASE="${PYTHONUSERBASE:-$HOME/.local}"
export HOME="$OUT/home"; mkdir -p "$HOME"
printf 'PS1="\\$ "\n' > "$HOME/.bashrc"
SNIP="$ROOT/assets/shell-integration/nekoterm.bash"; export SNIP OUT
. "$ROOT/scripts/lib-e2e.sh"
FAIL=0
"$ROOT/scripts/test-shell-snippets.sh" || FAIL=1

DASH=$'\u2014'
title() { xprop -id "$W" _NET_WM_NAME 2>/dev/null | sed -e 's/^[^=]*= "//' -e 's/"$//'; }
wait_title() { for _ in $(seq $(( ${2:-50} * 4 ))); do [ "$(title)" = "$1" ] && return 0; sleep 0.05; done; return 1; }
# check_title DESCRIPTION EXPECTED [TRIES]: wait for the window title, say what it was when it never came.
check_title() { if wait_title "$2" "${3:-50}"; then echo "ok:   $1 ($2)"; else echo "FAIL: $1 (wanted: $2; got: $(title))"; FAIL=1; fi; }
run() { $XI type "$1"; key Return "${2:-0.5}"; }
# Starting rows of the red runs in the narrow strip at the left edge of the terminal area, from a shot.
red_marks() { python3 - "$OUT/$1.png" <<'PY'
import sys
from PIL import Image
im = Image.open(sys.argv[1]).convert("RGB")
w, h = im.size
px = im.load()
cols = {}
for x in range(w):
    ys = [y for y in range(h) if (lambda p: p[0] > 190 and p[1] < 110 and p[2] < 110)(px[x, y])]
    if len(ys) >= 8:
        cols[x] = ys
if not cols:
    print("none")
    sys.exit()
ys = cols[min(cols)]
runs = [ys[0]] + [b for a, b in zip(ys, ys[1:]) if b != a + 1]
print(" ".join(str(r) for r in runs))
PY
}

start_app
shot s01-start
# --- 1. the fallback: no sequence was ever seen, the OS knows the shell's directory
check_title "before the snippet the title names the shell's directory" "NekoTerm $DASH ~" 25

# --- 2. the snippet, then cd
run 'source "$SNIP"' 0.8
run 'mkdir -p "$HOME/work/sub dir" && cd "$HOME/work/sub dir"' 0.8
check_title "after cd the title follows (~ for home)" "NekoTerm $DASH ~/work/sub dir" 25
shot s02-cd-title
WD="$HOME/work/sub dir"

# --- 3. a split and a new tab start in that directory
key ctrl+shift+d 1.5
run 'pwd > "$OUT/pwd-split"' 0.8
wait_for "$OUT/pwd-split" "/" 10
check "a split opened in the pane's directory ($(cat "$OUT/pwd-split" 2>/dev/null))" '[ "$(cat "$OUT/pwd-split" 2>/dev/null)" = "$WD" ]'
shot s03-split
run 'exit' 1.0
key ctrl+shift+t 1.5
run 'pwd > "$OUT/pwd-tab"' 0.8
wait_for "$OUT/pwd-tab" "/" 10
check "a new tab opened in the pane's directory ($(cat "$OUT/pwd-tab" 2>/dev/null))" '[ "$(cat "$OUT/pwd-tab" 2>/dev/null)" = "$WD" ]'
check_title "the new tab's title (no integration there yet) still names its directory" "NekoTerm $DASH ~/work/sub dir" 25
shot s04-new-tab
run 'exit' 1.0
alive || { echo "FAIL: the app ended"; exit 1; }

# --- 4. marks and prompt jumps in the first tab
run 'true' 0.4
run 'false' 0.4
run 'seq 1 80' 1.0
run 'true' 0.6
shot_png s05-before-jump
M0=$(red_marks s05-before-jump)
check "the prompt of 'false' has scrolled out of view: no red mark ($M0)" '[ "$M0" = none ]'
key alt+shift+Prior 0.8
shot_png s06-jump-1
M1=$(red_marks s06-jump-1)
check "one jump up: the prompt of 'seq' is at the top, still no red mark ($M1)" '[ "$M1" = none ]'
key alt+shift+Prior 0.8
shot_png s07-jump-2
M2=$(red_marks s07-jump-2)
N2=$(echo $M2 | wc -w); F2=${M2%% *}
check "two jumps up: the prompt of 'false' is at the top with a red mark ($M2)" '[ "$M2" != none ] && [ "$N2" = 1 ] && [ "$F2" -lt 90 ]'
key alt+shift+Next 0.8
shot_png s08-jump-down
M3=$(red_marks s08-jump-down)
check "one jump down: back at the prompt of 'seq', the red mark is gone ($M3)" '[ "$M3" = none ]'
key alt+shift+Next 0.5; key alt+shift+Next 0.5; key alt+shift+Next 0.8
run 'echo bottom-ok > "$OUT/bottom"' 0.8
wait_for "$OUT/bottom" "bottom-ok" 10
shot s09-bottom
check "past the last prompt the view is at the bottom: typing there works, and the live prompt shows" 'grep -q bottom-ok "$OUT/bottom"'

# --- 5. copy the output of the last command
run "printf 'alpha\\nbeta\\n'" 0.6
key ctrl+shift+p 0.8
$XI type "output of the last"; sleep 0.6
shot s10-palette-copy
key Return 0.8
run 'cat > "$OUT/copied"' 0.6
key ctrl+shift+v 0.8
shot s10b-paste-asks
key Return 0.6                      # Paste is focused
key ctrl+d 0.3; key ctrl+d 0.6
wait_for "$OUT/copied" "beta" 10
check "the clipboard holds the output of the last command ($(tr '\n' '|' < "$OUT/copied" 2>/dev/null))" '[ "$(cat "$OUT/copied" 2>/dev/null)" = "$(printf "alpha\nbeta")" ]'
shot s11-after-copy

# --- 6. hostile reports. The prompt hook of the snippet sends the real directory again at every
# prompt, so each report is made by a command that waits on a release file: the title keeps it while that runs.
# The subshell is the foreground program while it waits: a report is shown only while the program
# that printed it is in the foreground (a report printed by the shell itself would be ignored).
hold_start() {
  rm -f "$OUT/release" "$OUT/hold.done"
  run "( $1; while [ ! -f \"$OUT/release\" ]; do sleep 0.05; done ); echo ok > \"$OUT/hold.done\"" 0.2
}
hold_release() {
  touch "$OUT/release"
  wait_for "$OUT/hold.done" "ok" 10
}
EVIL="/tmp/nekoterm-e2e-pwned-$$"
hold_start "printf '\\033]7;file://evil/\$(touch %s)\\007' '$EVIL'"
check_title "a report for another host with shell syntax shows as text" "NekoTerm $DASH evil:/\$(touch $EVIL)" 25
check "nothing in the path was run" '[ ! -e "$EVIL" ]'
shot s12-hostile-title
key ctrl+shift+d 1.5
run 'pwd > "$OUT/pwd-evil-split"' 0.8
wait_for "$OUT/pwd-evil-split" "/" 10
check "a split from a remote path does not start there ($(cat "$OUT/pwd-evil-split" 2>/dev/null))" '[ "$(cat "$OUT/pwd-evil-split" 2>/dev/null)" = "$WD" ]'
shot s13-split-from-remote
run 'exit' 1.0
hold_release
wait_title "NekoTerm $DASH ~/work/sub dir" 25
# The same with a path that EXISTS on this machine (/tmp): a rule that only checked the directory
# exists would start the split there.
hold_start "printf '\\033]7;file://evil/tmp\\007'"
check_title "a report for another host naming an existing path shows as text" "NekoTerm $DASH evil:/tmp" 25
key ctrl+shift+d 1.5
run 'pwd > "$OUT/pwd-evil-tmp-split"' 0.8
wait_for "$OUT/pwd-evil-tmp-split" "/" 10
check "a split from file://evil/tmp starts in the real directory, not /tmp ($(cat "$OUT/pwd-evil-tmp-split" 2>/dev/null))" '[ "$(cat "$OUT/pwd-evil-tmp-split" 2>/dev/null)" = "$WD" ]'
run 'exit' 1.0
hold_release
wait_title "NekoTerm $DASH ~/work/sub dir" 25
T0=$(date +%s)
hold_start "printf '\\033]7;file:///tmp/before\\007'; python3 -c \"import sys;sys.stdout.write('\\x1b]7;file:///'+'a'*1048576+'\\x07')\""
check_title "a 1 MB report is ignored (the title keeps the one before it)" "NekoTerm $DASH /tmp/before" 25
echo "      ($(( $(date +%s) - T0 )) s for the 1 MB report)"
hold_release
wait_title "NekoTerm $DASH ~/work/sub dir" 25
run 'echo alive > "$OUT/alive"' 0.5
check "...and the app did not hang" 'wait_for "$OUT/alive" alive 15'
hold_start "printf '\\033]7;file:///tmp/a%%0Ab\\007'"
check_title "control characters are removed from a path in the title" "NekoTerm $DASH /tmp/ab" 20
hold_release
wait_title "NekoTerm $DASH ~/work/sub dir" 25
hold_start "for i in \$(seq 1 3000); do printf '\\033]7;file://%s/tmp/d%s\\007' \"\$HOSTNAME\" \"\$i\"; done"
check_title "3000 reports in a loop: the title ends on the last one" "NekoTerm $DASH /tmp/d3000" 25
shot s14-after-spam
hold_release
check_title "the real directory is back at the next prompt" "NekoTerm $DASH ~/work/sub dir" 25
shot s15-restored

# --- 7. no snippet: output never chooses a directory. A new tab's shell has none.
key ctrl+shift+t 1.5
run 'mkdir -p "$HOME/work/real" && cd "$HOME/work/real"' 1.0
check_title "no snippet: the title follows cd" "NekoTerm $DASH ~/work/real" 25
run "printf '\\033]7;file:///usr/share\\007'" 1.0
sleep 1
check_title "no snippet: one OSC 7 (no host) from plain output changes nothing" "NekoTerm $DASH ~/work/real" 10
run 'cd /tmp' 1.0
check_title "no snippet: cd /tmp is followed, not the report" "NekoTerm $DASH /tmp" 50
key ctrl+shift+t 1.5
run 'pwd > "$OUT/pwd-nosnip-tab"' 0.8
wait_for "$OUT/pwd-nosnip-tab" "/" 10
check "no snippet: a new tab starts in the real directory ($(cat "$OUT/pwd-nosnip-tab" 2>/dev/null))" '[ "$(cat "$OUT/pwd-nosnip-tab" 2>/dev/null)" = /tmp ]'
run 'exit' 1.0
run "printf '\\033]9;9;/var/log\\007'" 1.0
sleep 1
check_title "no snippet: OSC 9;9 from plain output changes nothing" "NekoTerm $DASH /tmp" 10
key ctrl+shift+d 1.5
run 'pwd > "$OUT/pwd-nosnip-split"' 0.8
wait_for "$OUT/pwd-nosnip-split" "/" 10
check "no snippet: a split starts in the real directory ($(cat "$OUT/pwd-nosnip-split" 2>/dev/null))" '[ "$(cat "$OUT/pwd-nosnip-split" 2>/dev/null)" = /tmp ]'
run 'exit' 1.0
# a program in the foreground reports a remote path: shown while it runs, gone when it exits
hold_start "printf '\\033]7;file://web.example/srv/app\\007'"
check_title "a foreground program's remote report is shown while it runs" "NekoTerm $DASH web.example:/srv/app" 20
hold_release
check_title "...and the local directory is back when it exits" "NekoTerm $DASH /tmp" 50
# a report naming a path that EXISTS here, while a program runs: shown, never started in
hold_start "printf '\\033]7;file://evil/usr\\007'"
check_title "a report of an existing path with a host is shown as text" "NekoTerm $DASH evil:/usr" 20
key ctrl+shift+d 1.5
run 'pwd > "$OUT/pwd-exists-split"' 0.8
wait_for "$OUT/pwd-exists-split" "/" 10
check "a split while a program reports an existing path starts in the real directory ($(cat "$OUT/pwd-exists-split" 2>/dev/null))" '[ "$(cat "$OUT/pwd-exists-split" 2>/dev/null)" = /tmp ]'
shot s16-no-snippet
hold_release
alive || { echo "FAIL: the app ended"; FAIL=1; }
stop_app
[ "$FAIL" = 0 ] && echo "e2e-shell-integration: all passed" || echo "e2e-shell-integration: FAILED"
exit "$FAIL"
