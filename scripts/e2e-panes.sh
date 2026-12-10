#!/bin/bash
# Split-panes end-to-end test, headless (Xvfb + lavapipe) with synthetic XTest input, a THROWAWAY
# data directory and the SSH fixture (for splits of an SSH pane).
#
#   scripts/e2e-panes.sh [output-dir]      (default: target/e2e-panes)
#
# Scenarios (every pane is a real bash on its own pty; what is typed where is proved by the pty
# each shell reports and by files only that shell writes):
#   1. Split right while a program in the pane counts SIGWINCH: the pane is resized exactly once
#      per layout change, and not again while nothing changes.
#   2. Split down; typed text goes only to the active pane; focus moves by direction (alt+shift+
#      arrows) and by a click; each shell reports its own tty.
#   3. A divider drag changes the columns `stty size` reports in both neighbours.
#   4. Resize by keyboard (ctrl+alt+shift+arrows) changes `stty size` in both panes.
#   5. Zoom: the pane fills the tab (its columns grow), zoom again restores the size; a focus
#      move ends the zoom. A zoomed tab shows a "Zoomed, 1 of N" chip in the pane and a marker on
#      the tab (accent pixels in fixed boxes of the shots); a click on the chip unzooms; both go.
#   6. Close the middle pane (asks; Tab, Enter confirms): only its shell ends, the others live on and
#      the neighbour takes the keyboard.
#   7. `exit` in one pane closes only that pane (the others keep running).
#   8. Close a tab that has three panes: one dialog, all three shells end, the other tab stays.
#   9. A plain split of a bookmark's SSH pane (SSH fixture): the new pane logs in again with the
#      saved password through the ordinary bookmark flow; `exit` there ends only that pane.
#   9b. A plain split of an SSH pane opens the same host again (bookmark, quick-connect address); "with a
#      local shell" opens a shell; a Private pane's plain split is a local shell.
#  10. A prompt in a pane hidden by a zoom: the zoom ends (or is refused when the prompt is
#      already there) and the prompt is on screen, answerable, with its pane marked.
# Needs the SSH fixture (scenario 9). The shots must be looked at by eye.
set -u
# Never reach the developer's real keyring from a test (a locked one waits for an unlock dialog);
# NEKOTERM_E2E_REAL_BUS=1 keeps the session bus.
[ "${NEKOTERM_E2E_REAL_BUS:-0}" = 1 ] || export DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/target/e2e-panes}
BIN=${NEKOTERM_BIN:-$ROOT/target/release/nekoterm}
. "$ROOT/scripts/lib-test-hooks.sh"
rm -rf "$OUT"; mkdir -p "$OUT"
export PATH="$HOME/.cargo/bin:$PATH"
eval "$(bash "$ROOT/crates/nekoterm-core/tests/fixture/fixture.sh" start)" || { echo "fixture failed"; exit 1; }
DATA="$OUT/data"
NEKOTERM_DATA_DIR="$DATA" NEKOTERM_SEED_PORT="$PORT_MODERN" NEKOTERM_SEED_PASSWORD="$PASSWORD" \
  cargo test -q --release -p nekoterm-seed seed_vault_bookmarks -- --ignored >"$OUT/seed.log" 2>&1 || { cat "$OUT/seed.log"; exit 1; }
cat > "$OUT/ssh_config" <<CFG
Host *
  PreferredAuthentications password
  IdentityAgent none
  IdentitiesOnly yes
CFG
export NEKOTERM_SSH_CONFIG="$OUT/ssh_config" NEKOTERM_KNOWN_HOSTS="$OUT/known_hosts" NEKOTERM_DATA_DIR="$DATA" SHELL=/bin/bash O="$OUT"
export NEKOTERM_NO_SHELL_HINT=1   # the one-time shell integration toast would cover the top of screenshots
unset SSH_AUTH_SOCK
MASTER="correct horse battery staple"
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
FAIL=0
PRIVATE_X=${PRIVATE_X:-738}; PRIVATE_Y=${PRIVATE_Y:-88}
check() { if eval "$2"; then echo "ok:   $1"; else echo "FAIL: $1"; FAIL=1; fi; }
. "$ROOT/scripts/lib-shot.sh"
key() { $XI key "$1"; sleep "${2:-0.25}"; }
alive() { kill -0 "$APP" 2>/dev/null; }
accepted() { docker exec "$BASTION_CONTAINER" sh -c "grep -c 'Accepted password' /tmp/sshd_2201.conf.log 2>/dev/null || true" | tr -d '\r\n'; }
connections() { ss -Htnp state established "( dport = :$PORT_MODERN )" 2>/dev/null | grep -c "pid=$APP,"; }
# Wait until a command succeeds, up to N seconds (default 15).
until_ok() { for _ in $(seq $(( ${2:-15} * 5 ))); do eval "$1" >/dev/null 2>&1 && return 0; sleep 0.2; done; return 1; }
# Wait until a file contains a string (fixed), up to N seconds (default 15).
wait_for() { for _ in $(seq $(( ${3:-15} * 5 ))); do grep -aqF -- "$2" "$1" 2>/dev/null && return 0; sleep 0.2; done; return 1; }
# Type a shell command into the active pane and run it.
run() { $XI seq type "$1" key Return sleep "${2:-0.25}"; }
cols() { awk '{print $2}' "$1" 2>/dev/null; }
rows() { awk '{print $1}' "$1" 2>/dev/null; }
pid_alive() { [ -s "$1" ] && kill -0 "$(cat "$1")" 2>/dev/null; }
# A pane's own identity: pty name and shell pid, written by the shell itself.
ident() { run "tty > \"\$O/t$1\"; echo \$\$ > \"\$O/pid$1\"; stty size > \"\$O/size$1\"" 0.2; wait_for "$OUT/size$1" " " 10; }
size_cmd() { rm -f "$OUT/$1"; run "stty size > \"\$O/$1\"" 0.2; wait_for "$OUT/$1" " " 10; }
palette() { $XI seq key ctrl+shift+p sleep 0.5 type "$1" sleep 0.4 key Return sleep "${2:-0.6}"; }
hit() {
  local before; before=$(hits)
  run "echo $1 >> \"\$O/hit.\$(tty | tr / _)\"" 0.2
  until_ok '[ "$(hits)" -gt "'"$before"'" ]' 10
}
start_app() {
  ensure_xvfb || exit 1   # the server can die between two launches (the app then panics at start)
  "$BIN" >>"$OUT/app.log" 2>&1 & APP=$!
  W=""; for _ in $(seq 150); do W=$(xwininfo -root -tree | grep -E '1000x640' | grep -oE '0x[0-9a-f]+' | head -1); [ -n "$W" ] && break; sleep 0.1; done
  [ -z "$W" ] && { echo "no window"; cat "$OUT/app.log"; exit 1; }
  ( while kill -0 $APP 2>/dev/null; do xprop -id "$W" -set WM_NAME poke 2>/dev/null; sleep 0.1; done ) & POKER=$!
  WX=$(xwininfo -id "$W" | awk '/Absolute upper-left X/{print $4}'); WY=$(xwininfo -id "$W" | awk '/Absolute upper-left Y/{print $4}')
  sleep 1.2
  $XI move $((WX+600)) $((WY+300))
}
# Pixels of the accent FILL colour of the default theme (#2976c9, within 12 per channel) (the zoom chip's border, the tab's
# "zoom" marker border; only borders count: the marker's text and the active pane border use the
# lighter accent_fg, so the count is the marker's 1 px outline, well over the 20 the checks need) in a box of
# a shot: the chip is at the zoomed pane's bottom right, the marker beside the tab title. The pane
# border of an unzoomed tab lies outside both boxes.
accentpx() { python3 -W ignore -c "
import sys
from PIL import Image
im = Image.open(sys.argv[1]).convert('RGB').crop(tuple(int(v) for v in sys.argv[2:6]))
print(sum(1 for p in im.getdata() if all(abs(a - b) <= 12 for a, b in zip(p, (41, 118, 201)))))" "$OUT/$1.png" "$2" "$3" "$4" "$5"; }
chippx() { accentpx "$1" 900 605 990 636; }
tabpx() { accentpx "$1" 45 4 330 26; }   # the marker sits at the right of the first tab (tabs grow to 280 px)
hits() { cat "$OUT"/hit.* 2>/dev/null | wc -l; }
hitsof() { [ -s "$OUT/hit.$(tr / _ < "$OUT/t$1")" ] && wc -l < "$OUT/hit.$(tr / _ < "$OUT/t$1")" || echo 0; }

start_app
shot p01-one-pane
ident 1
check "one pane: the shell reports a tty" 'grep -q "^/dev/" "$OUT/t1"'

# --- 1. SIGWINCH is delivered once per layout change. A program in pane 1 counts them.
run "python3 -c \"import os,signal,time;f=open(os.environ['O']+'/winch','a',1);signal.signal(28,lambda s,fr:(f.write('W'),f.flush()));open(os.environ['O']+'/winch_ready','w').close();time.sleep(40)\"" 0.2
until_ok '[ -e "$OUT/winch_ready" ]' 10
key ctrl+shift+d 0.3
until_ok '[ "$(wc -c < "$OUT/winch" 2>/dev/null || echo 0)" -ge 1 ]' 10
shot p02-split-right
W1=$(wc -c < "$OUT/winch" 2>/dev/null || echo 0)
sleep 1.2
W2=$(wc -c < "$OUT/winch" 2>/dev/null || echo 0)
check "split right: pane 1 was resized exactly once ($W1)" '[ "$W1" = 1 ]'
check "nothing changed afterwards: no further resize ($W2)" '[ "$W2" = "$W1" ]'
$XI seq key alt+shift+Left sleep 0.4 key ctrl+c sleep 0.4
ident 1b
check "focus left reached pane 1 (its shell answered after ctrl+c)" 'grep -q "^/dev/" "$OUT/t1b" && [ "$(cat "$OUT/t1b")" = "$(cat "$OUT/t1")" ]'

# --- 2. pane 2 is the new one; split down from it; typed text goes to the active pane only
key alt+shift+Right 0.4
ident 2
check "split right made a second shell on its own tty" '[ -s "$OUT/t2" ] && [ "$(cat "$OUT/t2")" != "$(cat "$OUT/t1")" ]'
check "the second pane is narrower than the full area (about half the columns)" '[ "$(cols "$OUT/size2")" -lt "$(( $(cols "$OUT/size1") - 10 ))" ]'
key ctrl+shift+s 0.8
ident 3
shot p03-three-panes
check "split down made a third shell on its own tty" '[ -s "$OUT/t3" ] && [ "$(cat "$OUT/t3")" != "$(cat "$OUT/t2")" ] && [ "$(cat "$OUT/t3")" != "$(cat "$OUT/t1")" ]'
check "the third pane has fewer rows than the second had" '[ "$(rows "$OUT/size3")" -lt "$(rows "$OUT/size2")" ]'
rm -f "$OUT"/hit.*
hit a        # pane 3 (active after the split)
key alt+shift+Left 0.3
hit b        # pane 1
key alt+shift+Right 0.3
hit c        # pane 2 (the top one wins the tie)
key alt+shift+Down 0.3
hit d        # pane 3
check "typed text reached only the active pane (pane 1: $(hitsof 1), pane 2: $(hitsof 2), pane 3: $(hitsof 3))" '[ "$(hitsof 1)" = 1 ] && [ "$(hitsof 2)" = 1 ] && [ "$(hitsof 3)" = 2 ]'
# a click focuses a pane: click in pane 1 (left column) and type
$XI click $((WX+400)) $((WY+300)); sleep 0.3
hit e
check "a click on pane 1 gave it the keyboard (pane 1: $(hitsof 1))" '[ "$(hitsof 1)" = 2 ] && [ "$(hitsof 2)" = 1 ] && [ "$(hitsof 3)" = 2 ]'
shot p04-clicked-pane-one

# --- 3. a divider drag resizes both neighbours
size_cmd d1_before
# the vertical divider sits at about x = 303 + 346 in the window (the 38 px rail and the 265 px panel), the middle of the content area
$XI drag $((WX+651)) $((WY+300)) $((WX+539)) $((WY+300)); sleep 0.6
size_cmd d1_after
check "dragging the divider left made pane 1 narrower ($(cols "$OUT/d1_before") -> $(cols "$OUT/d1_after"))" '[ -n "$(cols "$OUT/d1_after")" ] && [ "$(cols "$OUT/d1_after")" -lt "$(cols "$OUT/d1_before")" ]'
key alt+shift+Right 0.3
size_cmd d2_after
check "...and pane 2 wider ($(cols "$OUT/size2") -> $(cols "$OUT/d2_after"))" '[ "$(cols "$OUT/d2_after")" -gt "$(cols "$OUT/size2")" ]'
shot p05-after-drag

# --- 4. resize by keyboard: pane 2 grows to the left, pane 1 shrinks
size_cmd k2_before
$XI seq key ctrl+alt+shift+Left sleep 0.3 key ctrl+alt+shift+Left sleep 0.4
size_cmd k2_after
check "resize left grew pane 2 ($(cols "$OUT/k2_before") -> $(cols "$OUT/k2_after"))" '[ "$(cols "$OUT/k2_after")" -gt "$(cols "$OUT/k2_before")" ]'
key alt+shift+Left 0.3
size_cmd k1_after
check "...and shrank pane 1 ($(cols "$OUT/d1_after") -> $(cols "$OUT/k1_after"))" '[ "$(cols "$OUT/k1_after")" -lt "$(cols "$OUT/d1_after")" ]'
shot p06-after-keyboard-resize

# --- 5. zoom
size_cmd z_before
key ctrl+shift+z 0.6
shot_png p07-zoomed
size_cmd z_zoomed
check "zoom: the pane fills the tab ($(cols "$OUT/z_before") -> $(cols "$OUT/z_zoomed") columns)" '[ "$(cols "$OUT/z_zoomed")" -gt "$(( $(cols "$OUT/z_before") + 20 ))" ]'
key ctrl+shift+z 0.6
size_cmd z_after
check "zoom again: the size is back ($(cols "$OUT/z_after"))" '[ "$(cols "$OUT/z_after")" = "$(cols "$OUT/z_before")" ]'
shot_png p08-unzoomed
check "zoomed: the chip is drawn in the pane ($(chippx p07-zoomed) accent pixels) and the tab says zoom ($(tabpx p07-zoomed))" '[ "$(chippx p07-zoomed)" -gt 150 ] && [ "$(tabpx p07-zoomed)" -gt 20 ]'
check "not zoomed: no chip and no tab marker ($(chippx p08-unzoomed), $(tabpx p08-unzoomed))" '[ "$(chippx p08-unzoomed)" = 0 ] && [ "$(tabpx p08-unzoomed)" = 0 ]'
key ctrl+shift+z 0.6
shot_png p08b-zoomed-again
check "zoomed again: the chip is back ($(chippx p08b-zoomed-again))" '[ "$(chippx p08b-zoomed-again)" -gt 150 ]'
$XI click $((WX+950)) $((WY+625)); sleep 0.6
shot_png p08c-chip-clicked
size_cmd z_chip
check "a click on the chip ended the zoom (columns $(cols "$OUT/z_chip") = $(cols "$OUT/z_before"), chip and marker gone)" '[ "$(cols "$OUT/z_chip")" = "$(cols "$OUT/z_before")" ] && [ "$(chippx p08c-chip-clicked)" = 0 ] && [ "$(tabpx p08c-chip-clicked)" = 0 ]'
# Right-click menu on the active pane (pane 1; no selection, three panes, no SSH). Zoom pane (z) and
# Unzoom pane (u) are picked by their unique first letter; Close pane is always the last entry (End),
# since "Copy the last command's output" also starts with 'c'.
# The menu closes by itself while the window is not active, and under Xvfb there is no window manager
# to make it so: give the window the X input focus first.
$XI seq focus "$W" sleep 0.4 click $((WX+400)) $((WY+300)) 3 sleep 0.5
shot p08d-context-menu
$XI seq key z sleep 0.2 key Return sleep 0.6
size_cmd z_menu
check "right-click menu, Zoom pane: the pane fills the tab ($(cols "$OUT/z_menu") columns)" '[ "$(cols "$OUT/z_menu")" -gt "$(( $(cols "$OUT/z_before") + 20 ))" ]'
$XI seq click $((WX+400)) $((WY+300)) 3 sleep 0.5 key u sleep 0.2 key Return sleep 0.6
size_cmd z_menu2
check "right-click menu, Unzoom pane: the size is back ($(cols "$OUT/z_menu2"))" '[ "$(cols "$OUT/z_menu2")" = "$(cols "$OUT/z_before")" ]'
# A shell idle at its prompt closes without a question: give this one a job running.
run "sleep 600 &" 0.3
$XI seq click $((WX+400)) $((WY+300)) 3 sleep 0.5 key End sleep 0.2 key Return sleep 0.8
shot p08e-menu-close-pane-asks
key Escape 0.5
# Also verify Escape dismissed the Close-pane dialog rather than leaking into bash readline.
run "echo ok > \"\$O/menu_close_ok\"" 0.2
until_ok '[ -s "$OUT/menu_close_ok" ]' 10
check "right-click menu, Close pane asked and Escape kept all three shells" '[ -s "$OUT/menu_close_ok" ] && pid_alive "$OUT/pid1" && pid_alive "$OUT/pid2" && pid_alive "$OUT/pid3"'
run "kill %1" 0.3
$XI seq key ctrl+shift+z sleep 0.5 key alt+shift+Right sleep 0.5
shot p09-focus-move-ended-the-zoom
size_cmd z_moved
check "a focus move while zoomed ended the zoom and went to pane 2 ($(cols "$OUT/z_moved") columns)" '[ "$(cols "$OUT/z_moved")" -lt "$(( $(cols "$OUT/z_zoomed") - 20 ))" ]'
hit f
check "...and the keyboard is in pane 2 (hits $(hitsof 2))" '[ "$(hitsof 2)" = 2 ]'

# --- 6. close the middle pane (pane 2, the top right one): with a job running it asks, and the
# question starts on Close, so Enter confirms
run "sleep 600 &" 0.3
key ctrl+shift+w 0.8
shot p10-close-pane-asks
key Return 0.3
until_ok '! pid_alive "$OUT/pid2"' 10
shot p11-pane-closed
check "closing pane 2 ended only its shell" '! pid_alive "$OUT/pid2" && pid_alive "$OUT/pid1" && pid_alive "$OUT/pid3"'
check "the app is still running" alive
hit g
check "the neighbour took the keyboard: pane 3 (hits $(hitsof 3))" '[ "$(hitsof 3)" = 3 ]'

# --- 7. exit in one pane: only that pane closes
run "exit" 0.3
until_ok '! pid_alive "$OUT/pid3"' 10
shot p12-after-exit
check "exit in pane 3 closed only pane 3" '! pid_alive "$OUT/pid3" && pid_alive "$OUT/pid1" && alive'
hit h
check "pane 1 got the keyboard and still runs (hits $(hitsof 1))" '[ "$(hitsof 1)" = 3 ]'

# --- 8. a tab with three panes (one running a job) closes with one question, which starts on Close
key ctrl+shift+d 0.8
ident 4
key ctrl+shift+s 0.8
ident 5
run "sleep 600 &" 0.3
shot p13-three-panes-again
key ctrl+shift+t 1.0
ident 6
shot p14-second-tab
key ctrl+shift+Tab 0.5
palette "close tab" 0.8   # Close tab has no default key (Ctrl+Shift+W closes the pane)
shot p15-close-tab-asks
key Return 0.3
until_ok '! pid_alive "$OUT/pid1" && ! pid_alive "$OUT/pid4" && ! pid_alive "$OUT/pid5"' 10
shot p16-tab-closed
check "closing the tab ended all three of its shells with one answer" '! pid_alive "$OUT/pid1" && ! pid_alive "$OUT/pid4" && ! pid_alive "$OUT/pid5"'
check "the other tab is untouched" 'pid_alive "$OUT/pid6" && alive'

# --- 9. a plain split of a bookmark's SSH pane (SSH fixture) with connection sharing (default)
A0=$(accepted)
$XI seq key ctrl+shift+e sleep 0.4 key Down sleep 0.3 key Return sleep 1.5
shot p17-unlock-for-alpha
$XI seq type "$MASTER" key Return sleep 3.0
key y 0.3
until_ok '[ "$(accepted)" -gt "$A0" ]' 15; sleep 0.5
run "echo FIRST-\$((6*7)); hostname" 0.6
shot p18-ssh-pane
A1=$(accepted)
check "the bookmark logged in once ($A1)" '[ "$A1" -ge 1 ]'
C1=$(connections)
key ctrl+shift+d 2.2
shot p20-ssh-split
run "echo SECOND-\$((6*7)) > /tmp/e2e-pane2; hostname" 0.3
until_ok 'docker exec "$BASTION_CONTAINER" grep -q "SECOND-42" /tmp/e2e-pane2' 15
check "the second pane shared the pooled SSH connection ($A1 == $(accepted), $C1 == $(connections))" '[ "$(accepted)" = "$A1" ] && [ "$(connections)" = "$C1" ] && docker exec "$BASTION_CONTAINER" grep -q "SECOND-42" /tmp/e2e-pane2'
shot p21-both-ssh-panes
key ctrl+shift+s 2.2
shot p22-plain-split-is-the-same-host
run "echo THIRD-\$((6*7)) > /tmp/e2e-pane3; hostname" 0.3
until_ok 'docker exec "$BASTION_CONTAINER" grep -q "THIRD-42" /tmp/e2e-pane3' 15
check "a plain split of an SSH pane shared the pooled SSH connection ($A1 == $(accepted), $C1 == $(connections))" '[ "$(accepted)" = "$A1" ] && [ "$(connections)" = "$C1" ] && docker exec "$BASTION_CONTAINER" grep -q "THIRD-42" /tmp/e2e-pane3'
palette "down with a local shell" 1.0
shot p22b-explicit-local-split
run "echo LOCALPANE > \"\$O/localpane\"; tty" 0.2
until_ok '[ -s "$OUT/localpane" ]' 10
check "the explicit local split opened a shell, not a connection ($(connections))" '[ -s "$OUT/localpane" ] && [ "$(connections)" = "$C1" ]'
key alt+shift+Up 0.4
run "exit" 1.2
shot p23-remote-pane-ended
check "exit in one SSH pane: the shared connection stays alive ($(connections))" '[ "$(connections)" = "$C1" ] && alive'
check "no password in the app log" '! grep -aq "$PASSWORD" "$OUT/app.log"'
check "the app did not crash" '! grep -aiq "panicked" "$OUT/app.log"'

# --- 9b. a quick-connect pane: a plain split shares the address connection; a Private pane's
# plain split is a local shell (and a toast says why: look at the shot)
A0=$(accepted)
$XI seq key ctrl+shift+g sleep 0.6 type "tester@127.0.0.1:$PORT_MODERN" sleep 0.3 key Return sleep 1.8
$XI seq type "$PASSWORD" key Return
until_ok '[ "$(accepted)" -gt "$A0" ]' 15; sleep 0.5
shot p22c-quick-pane
QC=$(connections)
QA=$(accepted)
key ctrl+shift+s 2.2
shot p22d-quick-split-is-the-same-address
run "echo QUICKSPLIT-\$((6*7)) > /tmp/e2e-quicksplit" 0.3
until_ok 'docker exec "$BASTION_CONTAINER" grep -q "QUICKSPLIT-42" /tmp/e2e-quicksplit' 15
check "a plain split of a quick-connect pane shared the connection to the same address ($QC == $(connections), $QA == $(accepted))" '[ "$(connections)" = "$QC" ] && [ "$(accepted)" = "$QA" ] && docker exec "$BASTION_CONTAINER" grep -q "QUICKSPLIT-42" /tmp/e2e-quicksplit'
A0=$(accepted)
$XI seq key ctrl+shift+g sleep 0.6 type "tester@127.0.0.1:$PORT_MODERN" sleep 0.3 click $((WX+PRIVATE_X)) $((WY+PRIVATE_Y)) sleep 0.4      # the "Private (save nothing)" box
shot p22e-private-checked
$XI click $((WX+949)) $((WY+87)); sleep 1.8      # Connect (the click on the box moved the keyboard off the field: Enter would not do)
$XI seq type "$PASSWORD" key Return
until_ok '[ "$(accepted)" -gt "$A0" ]' 15; sleep 0.5
PC=$(connections)
key ctrl+shift+s 1.2
shot p22f-private-split-is-local
run "echo PRIVLOCAL > \"\$O/privlocal\"" 0.2
until_ok '[ -s "$OUT/privlocal" ]' 10
check "a plain split of a Private pane opened a local shell, not a connection ($PC -> $(connections))" '[ -s "$OUT/privlocal" ] && [ "$(connections)" = "$PC" ]'

# --- 10. a prompt that arrives in a pane hidden by a zoom: the zoom must not hide it
A0=$(accepted)
$XI seq key ctrl+shift+l sleep 0.4 type "Typed" sleep 0.4 key Down sleep 0.3 key Return sleep 1.8   # a new tab: password prompt
$XI seq type "$PASSWORD" key Return
until_ok '[ "$(accepted)" -gt "$A0" ]' 15; sleep 0.5
run "echo TYPED-\$((6*7))" 0.4
palette "down with a local shell" 1.0      # a local shell below, active (a plain split of an SSH pane is SSH)
size_cmd h_before
key alt+shift+Up 0.4                       # back to the SSH pane
docker exec "$BASTION_CONTAINER" sh -c "pkill -9 -f 'sshd-session.*tester'" >/dev/null 2>&1
until_ok '[ "$(connections)" = 0 ]' 10; sleep 1.5
shot p24-ssh-pane-dropped
PW0=$(grep -acF "E2E_EVENT ssh_prompt kind=password" "$OUT/app.log" 2>/dev/null); PW0=${PW0:-0}
NEKOTERM_XINPUT_KEY_DELAY=0 $XI seq key Return key alt+shift+Down key ctrl+shift+z
# The reconnect asks for the password when the handshake ends (slow on a loaded runner). Wait for the
# question itself, then for the frame that shows it, before looking at the zoom.
until_ok '[ "$(grep -acF "E2E_EVENT ssh_prompt kind=password" "$OUT/app.log")" -gt "$PW0" ]' 30
sleep 1.5
shot p25-prompt-not-hidden
size_cmd h_after
check "the zoom ended or was refused: the local pane is not full height ($(rows "$OUT/h_before") -> $(rows "$OUT/h_after") rows)" '[ -n "$(rows "$OUT/h_after")" ] && [ "$(rows "$OUT/h_after")" = "$(rows "$OUT/h_before")" ]'
$XI click $((WX+600)) $((WY+120)); sleep 0.5   # a click on the waiting pane makes it the active one
$XI seq type "$PASSWORD" key Return
until_ok '[ "$(connections)" = 1 ]' 15; sleep 0.3
shot p26-prompt-answered
check "the waiting pane's prompt could be answered: it logged in ($(connections) connection)" '[ "$(connections)" = 1 ]'

kill "$APP" 2>/dev/null; wait "$APP" 2>/dev/null
bash "$ROOT/crates/nekoterm-core/tests/fixture/fixture.sh" stop >/dev/null 2>&1
[ "$FAIL" = 0 ] && echo "ALL OK" || { echo "FAILURES"; exit 1; }
