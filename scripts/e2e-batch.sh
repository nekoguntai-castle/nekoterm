#!/bin/bash
# Broadcast typing (batch input) end-to-end test, headless (Xvfb + lavapipe) with synthetic XTest
# input, a THROWAWAY data directory and the SSH fixture (a logged-in pane and a pane at a password
# prompt).
#
#   scripts/e2e-batch.sh [output-dir]      (default: target/e2e-batch)
#
# Every pane is a real shell on its own pty. What went where is proved by files only the receiving
# shell writes (one per tty), by `cat -v` showing the exact bytes a pane received, by the sshd log
# of the fixture, and by pixels of the broadcast colour in the screenshots.
#   1. Three panes, broadcast to the tab: the bar appears; one typed command runs in all three.
#   2. Stop (palette): the bar goes; typing reaches the active pane only.
#   3. An arrow key reaches a pane in application-cursor mode as ESC O A and a pane in normal mode
#      as ESC [ A (each pane encodes with its own modes); Ctrl+C ends the program in all of them.
#   4. A multi-line paste: without broadcast only the active pane gets it; with broadcast one
#      question names the panes, Cancel pastes nothing, Paste goes to all, each by its own
#      bracketed-paste mode.
#   5. A logged-in SSH pane receives broadcast text (checked inside the container).
#   6. A pane at an SSH password prompt (a reconnect that asks again) receives nothing: no failed or accepted login attempt is
#      logged by sshd for text broadcast with Enter, a key typed in the prompt itself reaches no
#      other pane, and the pane says it is not receiving; once it has logged in it receives again.
#   7. Scope all tabs: hidden tabs receive; a zoom hides panes that still receive (the bar says so);
#      a tab created afterwards does not join; the Stop button on the bar ends it.
# Needs the SSH fixture. The shots must be looked at by eye.
set -u
[ "${NEKOTERM_E2E_REAL_BUS:-0}" = 1 ] || export DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/target/e2e-batch}
BIN=${NEKOTERM_BIN:-$ROOT/target/release/nekoterm}
rm -rf "$OUT"; mkdir -p "$OUT"
export PATH="$HOME/.cargo/bin:$PATH"
eval "$(bash "$ROOT/crates/nekoterm-core/tests/fixture/fixture.sh" start)" || { echo "fixture failed"; exit 1; }
DATA="$OUT/data"
NEKOTERM_DATA_DIR="$DATA" NEKOTERM_SEED_PORT="$PORT_MODERN" NEKOTERM_SEED_PASSWORD="$PASSWORD" \
  timeout 600 cargo test -q --release -p nekoterm seed_vault_bookmarks -- --ignored >"$OUT/seed.log" 2>&1 || { cat "$OUT/seed.log"; exit 1; }
cat > "$OUT/ssh_config" <<CFG
Host *
  PreferredAuthentications password
  IdentityAgent none
  IdentitiesOnly yes
CFG
export NEKOTERM_SSH_CONFIG="$OUT/ssh_config" NEKOTERM_KNOWN_HOSTS="$OUT/known_hosts" NEKOTERM_DATA_DIR="$DATA" SHELL=/bin/bash
unset SSH_AUTH_SOCK
MASTER="correct horse battery staple"
export VK_ICD_FILENAMES=${VK_ICD_FILENAMES:-/usr/share/vulkan/icd.d/lvp_icd.json}
N=$((90 + RANDOM % 500)); while [ -e "/tmp/.X11-unix/X$N" ]; do N=$((N + 1)); done
export DISPLAY=:$N
Xvfb "$DISPLAY" -screen 0 1280x800x24 >"$OUT/xvfb.log" 2>&1 & XVFB=$!
trap 'kill ${POKER:-0} ${APP:-0} ${CLIP:-0} $XVFB 2>/dev/null; rm -f "/tmp/batch-$$-"*' EXIT
for _ in $(seq 50); do [ -e "/tmp/.X11-unix/X$N" ] && break; sleep 0.1; done
XI="python3 $ROOT/scripts/xinput.py"
FAIL=0
check() { if eval "$2"; then echo "ok:   $1"; else echo "FAIL: $1"; FAIL=1; fi; }
shot() { xwd -id "$W" -out "$OUT/$1.xwd" 2>/dev/null && python3 "$ROOT/scripts/xwd2png.py" "$OUT/$1.xwd" "$OUT/$1.png" && rm -f "$OUT/$1.xwd"; }
key() { $XI key "$1"; sleep "${2:-0.25}"; }
alive() { kill -0 "$APP" 2>/dev/null; }
wait_for() { for _ in $(seq $(( ${3:-15} * 5 ))); do grep -aqF -- "$2" "$1" 2>/dev/null && return 0; sleep 0.2; done; return 1; }
run() { $XI type "$1"; key Return "${2:-0.4}"; }
pid_alive() { [ -s "$1" ] && kill -0 "$(cat "$1")" 2>/dev/null; }
ident() { run "tty > \"$OUT/t$1\"; echo \$\$ > \"$OUT/pid$1\"" 0.6; wait_for "$OUT/pid$1" "1" 5 || wait_for "$OUT/pid$1" "2" 2; }
# Lines in the file KIND.<tty of pane N> (0 when there is none).
cnt() { local f="$OUT/$1.$(tr / _ < "$OUT/t$2")"; [ -s "$f" ] && wc -l < "$f" || echo 0; }
fileof() { echo "$OUT/$1.$(tr / _ < "$OUT/t$2")"; }
# Pixels of exactly the broadcast colour in a shot.
bcpx() { python3 -W ignore -c "
import sys
from PIL import Image
im = Image.open(sys.argv[1]).convert('RGB')
print(sum(1 for p in im.getdata() if p == (0xd9, 0x46, 0xef)))" "$OUT/$1.png"; }
# Palette entry by typed words (the first match is run).
palette() { key ctrl+shift+p 0.8; $XI type "$1"; sleep 0.6; key Return "${2:-0.8}"; }
failed() { docker exec "$BASTION_CONTAINER" sh -c "grep -c 'Failed password' /tmp/sshd_2201.conf.log 2>/dev/null || true" | tr -d '\r\n'; }
accepted() { docker exec "$BASTION_CONTAINER" sh -c "grep -c 'Accepted password' /tmp/sshd_2201.conf.log 2>/dev/null || true" | tr -d '\r\n'; }
start_app() {
  "$BIN" >>"$OUT/app.log" 2>&1 & APP=$!
  W=""; for _ in $(seq 150); do W=$(xwininfo -root -tree | grep -E '1000x640' | grep -oE '0x[0-9a-f]+' | head -1); [ -n "$W" ] && break; sleep 0.1; done
  [ -z "$W" ] && { echo "no window"; cat "$OUT/app.log"; exit 1; }
  ( while kill -0 $APP 2>/dev/null; do xprop -id "$W" -set WM_NAME poke 2>/dev/null; sleep 0.1; done ) & POKER=$!
  WX=$(xwininfo -id "$W" | awk '/Absolute upper-left X/{print $4}'); WY=$(xwininfo -id "$W" | awk '/Absolute upper-left Y/{print $4}')
  sleep 2.5
  $XI move $((WX+600)) $((WY+300))
}

start_app
shot b00-one-pane
ident 1
key ctrl+shift+d 1.2
ident 2
key ctrl+shift+s 1.2
ident 3
shot b01-three-panes
check "three panes on three ttys" '[ "$(sort -u "$OUT/t1" "$OUT/t2" "$OUT/t3" | wc -l)" = 3 ]'

# --- 1. broadcast to the tab: one command, three shells
palette "broadcast typing to this"
shot b02-broadcast-on
check "the bar and the receiving panes' borders are drawn ($(bcpx b02-broadcast-on) px of the broadcast colour)" '[ "$(bcpx b02-broadcast-on)" -gt 5000 ]'
run "echo M1 >> \"$OUT/bc.\$(tty | tr / _)\"" 1.0
check "typed once, ran in all three (pane 1: $(cnt bc 1), pane 2: $(cnt bc 2), pane 3: $(cnt bc 3))" '[ "$(cnt bc 1)" = 1 ] && [ "$(cnt bc 2)" = 1 ] && [ "$(cnt bc 3)" = 1 ]'

# --- 2. stop: the active pane alone
palette "stop broadcast typing"
shot b03-stopped
check "after Stop no broadcast colour is left ($(bcpx b03-stopped) px)" '[ "$(bcpx b03-stopped)" = 0 ]'
run "echo M2 >> \"$OUT/bc.\$(tty | tr / _)\"" 1.0
check "after Stop only the active pane ran it (pane 1: $(cnt bc 1), pane 2: $(cnt bc 2), pane 3: $(cnt bc 3))" '[ "$(cnt bc 1)" = 1 ] && [ "$(cnt bc 2)" = 1 ] && [ "$(cnt bc 3)" = 2 ]'

# --- 3. each pane encodes with its own modes. Pane 1 application cursor keys, 2 and 3 normal.
key alt+shift+Left 0.5
run "printf '\\033[?1h'; stty -icanon -echo; cat -v > \"$OUT/cv.\$(tty | tr / _)\"" 0.5
key alt+shift+Right 0.5
run "stty -icanon -echo; cat -v > \"$OUT/cv.\$(tty | tr / _)\"" 0.5
key alt+shift+Down 0.5
run "stty -icanon -echo; cat -v > \"$OUT/cv.\$(tty | tr / _)\"" 0.5
palette "broadcast typing to this"
key Up 0.5
$XI type "ab"; sleep 0.6
shot b04-arrow-in-broadcast
check "pane 1 (application cursor keys) got ESC O A ($(cat "$(fileof cv 1)" 2>/dev/null))" 'grep -qF "^[OAab" "$(fileof cv 1)"'
check "pane 2 (normal mode) got ESC [ A ($(cat "$(fileof cv 2)" 2>/dev/null))" 'grep -qF "^[[Aab" "$(fileof cv 2)"'
check "pane 3, the typing one (normal mode) got ESC [ A ($(cat "$(fileof cv 3)" 2>/dev/null))" 'grep -qF "^[[Aab" "$(fileof cv 3)"'
key ctrl+c 0.8
run "stty sane; echo AFTERC >> \"$OUT/bc.\$(tty | tr / _)\"" 1.0
check "Ctrl+C ended the program in every pane and the next command ran in all ($(cnt bc 1) $(cnt bc 2) $(cnt bc 3))" '[ "$(cnt bc 1)" = 2 ] && [ "$(cnt bc 2)" = 2 ] && [ "$(cnt bc 3)" = 3 ]'
palette "stop broadcast typing"

# --- 4. paste
key alt+shift+Left 0.5
run "stty -icanon -echo -icrnl; cat -v > \"$OUT/pf.\$(tty | tr / _)\"" 0.5
key alt+shift+Right 0.5
run "printf '\\033[?2004h'; stty -icanon -echo -icrnl; cat -v > \"$OUT/pf.\$(tty | tr / _)\"" 0.5
key alt+shift+Down 0.5
run "stty -icanon -echo -icrnl; cat -v > \"$OUT/pf.\$(tty | tr / _)\"" 0.5
python3 "$ROOT/scripts/xclip.py" 120 $'L1\nL2' & CLIP=$!
sleep 1.0
key ctrl+shift+v 0.8
check "without broadcast a multi-line paste asks nothing and goes to the active pane only" '[ -s "$(fileof pf 3)" ] && [ ! -s "$(fileof pf 1)" ] && [ ! -s "$(fileof pf 2)" ]'
palette "broadcast typing to this"
key ctrl+shift+v 1.0
shot b05-paste-asks
key Escape 0.8
check "Cancel pasted nothing more ($(wc -c < "$(fileof pf 3)") bytes in pane 3, none in 1 and 2)" '[ ! -s "$(fileof pf 1)" ] && [ ! -s "$(fileof pf 2)" ] && [ "$(wc -c < "$(fileof pf 3)")" -lt 20 ]'
key ctrl+shift+v 1.0
key Tab 0.4; key Return 1.0
shot b06-paste-done
check "one answer pasted into all three, pane 1 in normal mode: $(cat "$(fileof pf 1)")" 'grep -qF "L1^ML2" "$(fileof pf 1)"'
check "pane 2 (bracketed paste on) got the bracket: $(cat "$(fileof pf 2)" | tr -d "\n")" 'grep -qF "^[[200~L1" "$(fileof pf 2)" && grep -qF "L2^[[201~" "$(fileof pf 2)"'
check "pane 3 got it too (once more, after its first)" '[ "$(grep -o L1 "$(fileof pf 3)" | wc -l)" -ge 2 ]'
kill "$CLIP" 2>/dev/null
key ctrl+c 0.8
run "stty sane" 0.4
palette "stop broadcast typing"

# --- 5. a logged-in SSH pane in a tab of its own (with a local pane)
key ctrl+shift+e 0.5; key Down 0.3; key Return 2.5
$XI type "$MASTER"; key Return 3.0
$XI type "yes"; sleep 0.3; key Return 4.0
run "echo SSH-READY-\$((6*7)); hostname" 1.5
key ctrl+shift+d 1.5
ident 4
shot b07-ssh-and-local
palette "broadcast typing to this"
RID=$$
run "echo M5 > /tmp/batch-$RID-m5" 1.5
shot b08-ssh-receives
check "the local pane ran it" '[ -s /tmp/batch-$RID-m5 ]'
check "the SSH pane ran it too (file inside the container)" 'docker exec "$BASTION_CONTAINER" sh -c "cat /tmp/batch-$RID-m5" 2>/dev/null | grep -q M5'
docker exec "$BASTION_CONTAINER" rm -f "/tmp/batch-$RID-m5" >/dev/null 2>&1
palette "stop broadcast typing"

# --- 6. a pane at an SSH password prompt: excluded. The prompt is made last (the server drops the
# logged-in "Typed" pane's connection and Enter reconnects: it asks for the password again) and is
# answered quickly: the server drops a login that waits 30 s.
key ctrl+shift+f 0.4; $XI type "Typed"; sleep 0.6; key Down 0.4; key Return 3.5
$XI type "$PASSWORD"; key Return 4.0
key ctrl+shift+d 1.5
ident 5
key ctrl+shift+s 1.2
ident 6
key alt+shift+Left 0.6
docker exec "$BASTION_CONTAINER" sh -c "pkill -9 -f 'sshd-session.*tester'" >/dev/null 2>&1
sleep 3
key Return 2.0                      # reconnect: the password prompt comes (nothing is saved for it)
key alt+shift+Right 0.6
F0=$(failed); A0=$(accepted)
palette "broadcast typing to this" 0.5
run "echo M6 >> \"$OUT/bc.\$(tty | tr / _)\"" 1.0
run "stty -icanon -echo; cat -v > \"$OUT/pr.\$(tty | tr / _)\"" 0.5
shot b11-prompt-pane-excluded
check "the receiving panes and the bar are drawn ($(bcpx b11-prompt-pane-excluded) px)" '[ "$(bcpx b11-prompt-pane-excluded)" -gt 5000 ]'
check "the two shells ran the command ($(cnt bc 5), $(cnt bc 6))" '[ "$(cnt bc 5)" = 1 ] && [ "$(cnt bc 6)" = 1 ]'
check "sshd saw no login attempt from the prompt pane (failed $F0 -> $(failed), accepted $A0 -> $(accepted))" '[ "$(failed)" = "$F0" ] && [ "$(accepted)" = "$A0" ]'
# A key typed in the prompt itself must reach neither shell; then it answers its own prompt at once
# (Ctrl+A replaces what was typed, the password, Enter) and is back at its terminal.
key alt+shift+Left 0.6
$XI type "PROMPTONLY"; sleep 0.5
shot b14-typed-in-the-prompt
key ctrl+a 0.3; $XI type "$PASSWORD"; key Return 4.0
shot b15a-prompt-answered
check "the pane took its own prompt's answer and logged in (accepted $A0 -> $(accepted))" '[ "$(accepted)" = $((A0 + 1)) ]'
# Ctrl+C now goes to all three (the pane receives again) and ends the two raw readers.
key ctrl+c 0.8
check "text typed in the prompt reached neither shell ($(cat "$(fileof pr 5)" 2>/dev/null) | $(cat "$(fileof pr 6)" 2>/dev/null))" '! grep -q PROMPTONLY "$(fileof pr 5)" "$(fileof pr 6)" 2>/dev/null'
check "...and no failed login attempt was made with it (failed $(failed))" '[ "$(failed)" = "$F0" ]'
run "stty sane; echo M6B > /tmp/batch-$RID-m6" 1.5
shot b15b-back-at-its-terminal-receives
check "the pane that was excluded receives now (file inside the container)" 'docker exec "$BASTION_CONTAINER" sh -c "cat /tmp/batch-$RID-m6" 2>/dev/null | grep -q M6B'
check "...and so do the two local shells" '[ -s /tmp/batch-$RID-m6 ]'
docker exec "$BASTION_CONTAINER" rm -f "/tmp/batch-$RID-m6" >/dev/null 2>&1

# --- 7. all tabs
palette "broadcast typing to all"
shot b15-all-tabs
run "echo M7 >> \"$OUT/bc.\$(tty | tr / _)\"" 1.5
check "scope all reached the hidden first tab: ($(cnt bc 1), $(cnt bc 2), $(cnt bc 3) were 2 2 3 before)" '[ "$(cnt bc 1)" = 3 ] && [ "$(cnt bc 2)" = 3 ] && [ "$(cnt bc 3)" = 4 ]'
check "...and the other tab's local pane, and this tab's two ($(cnt bc 4), $(cnt bc 5), $(cnt bc 6))" '[ "$(cnt bc 4)" = 1 ] && [ "$(cnt bc 5)" = 2 ] && [ "$(cnt bc 6)" = 2 ]'
check "...and no failed login attempt in all" '[ "$(failed)" = "$F0" ]'
key ctrl+Tab 1.0
shot b16-first-tab-still-broadcasting
check "the first tab shows the bar and the borders ($(bcpx b16-first-tab-still-broadcasting) px)" '[ "$(bcpx b16-first-tab-still-broadcasting)" -gt 5000 ]'
key ctrl+shift+z 1.0
shot b17-zoomed-hidden-panes-receive
run "echo M8 >> \"$OUT/bc.\$(tty | tr / _)\"" 1.5
check "a zoom hides panes, they still receive ($(cnt bc 1), $(cnt bc 2), $(cnt bc 3))" '[ "$(cnt bc 1)" = 4 ] && [ "$(cnt bc 2)" = 4 ] && [ "$(cnt bc 3)" = 5 ]'
key ctrl+shift+z 1.0
# A tab created now does not join.
key ctrl+shift+t 1.5
ident 7
shot b18-new-tab-not-joined
run "echo M9 >> \"$OUT/bc.\$(tty | tr / _)\"" 1.2
check "the new tab's pane typed alone ($(cnt bc 7) there; the others unchanged $(cnt bc 1) $(cnt bc 3) $(cnt bc 4))" '[ "$(cnt bc 7)" = 1 ] && [ "$(cnt bc 1)" = 4 ] && [ "$(cnt bc 3)" = 5 ] && [ "$(cnt bc 4)" = 2 ]'
check "the bar is still there ($(bcpx b18-new-tab-not-joined) px)" '[ "$(bcpx b18-new-tab-not-joined)" -gt 2000 ]'
# The Stop button on the bar: below the tab bar, at the right.
$XI click $((WX+962)) $((WY+47)); sleep 0.8
shot b19-stopped-by-the-button
check "the bar's Stop button ended it ($(bcpx b19-stopped-by-the-button) px)" '[ "$(bcpx b19-stopped-by-the-button)" = 0 ]'
check "no password in the app log" '! grep -aq "$PASSWORD" "$OUT/app.log"'
check "the app did not crash" '! grep -aiq "panicked" "$OUT/app.log"'
check "the app is running" alive

kill "$APP" 2>/dev/null; wait "$APP" 2>/dev/null
bash "$ROOT/crates/nekoterm-core/tests/fixture/fixture.sh" stop >/dev/null 2>&1
[ "$FAIL" = 0 ] && echo "ALL OK" || { echo "FAILURES"; exit 1; }
