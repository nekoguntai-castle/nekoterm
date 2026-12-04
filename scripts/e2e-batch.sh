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
#   4. A multi-line paste asks first (preview dialog, Paste focused): Enter on Cancel cancels, Enter
#      sends it to the active pane only; "Don't ask again" turns the question off (a later paste goes straight
#      through); with broadcast one
#      question names the panes, Cancel pastes nothing, Paste goes to all, each by its own
#      bracketed-paste mode.
#   5. A logged-in SSH pane receives broadcast text (checked inside the container).
#   6. A pane at an SSH password prompt (a reconnect that asks again) receives nothing: no failed or
#      accepted login attempt is logged by sshd for text broadcast with Enter, and the prompt's field
#      stays empty (the real password alone logs in). Once at its terminal again the pane has LEFT the
#      broadcast for good: what it types (and Ctrl+C) reaches no member; starting broadcast again
#      takes it in.
#   7. Scope all tabs: hidden tabs receive; a zoom hides panes that still receive (the bar says so);
#      a tab created afterwards does not join; the Stop button on the bar ends it.
#   8. A background tab closes (its shell exits) while a tab-scope broadcast runs: the broadcast is
#      still on and a pane made after it began does not join; showing another tab ends it.
#   9. A secret typed in a no-echo pane (`read -s`) is not broadcast to panes at a plain prompt: they
#      leave, and their shell history never saw it.
#  10. A multi-line paste into a no-echo pane asks (counts and a hint, never the text, Paste focused);
#      Cancel pastes nothing.
# Needs the SSH fixture. The shots must be looked at by eye.
set -u
[ "${NEKOTERM_E2E_REAL_BUS:-0}" = 1 ] || export DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/target/e2e-batch}
BIN=${NEKOTERM_BIN:-$ROOT/target/release/nekoterm}
. "$ROOT/scripts/lib-test-hooks.sh"
rm -rf "$OUT"; mkdir -p "$OUT"
export PATH="$HOME/.cargo/bin:$PATH"
eval "$(bash "$ROOT/crates/nekoterm-core/tests/fixture/fixture.sh" start)" || { echo "fixture failed"; exit 1; }
DATA="$OUT/data"
NEKOTERM_DATA_DIR="$DATA" NEKOTERM_SEED_PORT="$PORT_MODERN" NEKOTERM_SEED_PASSWORD="$PASSWORD" \
  timeout 600 cargo test -q --release -p nekoterm-seed seed_vault_bookmarks -- --ignored >"$OUT/seed.log" 2>&1 || { cat "$OUT/seed.log"; exit 1; }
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
Xvfb "$DISPLAY" -screen 0 1280x800x24 >"$OUT/xvfb.log" 2>&1 & XVFB=$!
trap 'kill ${POKER:-0} ${APP:-0} ${CLIP:-0} $XVFB 2>/dev/null; rm -f "/tmp/batch-$$-"*' EXIT
for _ in $(seq 50); do [ -e "/tmp/.X11-unix/X$N" ] && break; sleep 0.1; done
# The socket file can exist before Xvfb accepts connections; the app panics ("Failed to initialize X11
# client") if it starts too early. Wait until the server answers (scripts/lib-xvfb.sh).
. "$ROOT/scripts/lib-xvfb.sh"; ensure_xvfb || exit 1
XI="python3 $ROOT/scripts/xinput.py"
FAIL=0
check() { if eval "$2"; then echo "ok:   $1"; else echo "FAIL: $1"; FAIL=1; fi; }
shot() { xwd -id "$W" -out "$OUT/$1.xwd" 2>/dev/null && python3 "$ROOT/scripts/xwd2png.py" "$OUT/$1.xwd" "$OUT/$1.png" && rm -f "$OUT/$1.xwd"; }
key() { $XI key "$1"; sleep "${2:-0.25}"; }
alive() { kill -0 "$APP" 2>/dev/null; }
wait_for() { for _ in $(seq $(( ${3:-15} * 5 ))); do grep -aqF -- "$2" "$1" 2>/dev/null && return 0; sleep 0.2; done; return 1; }
run() { $XI type "$1"; key Return "${2:-0.4}"; }
pid_alive() { [ -s "$1" ] && kill -0 "$(cat "$1")" 2>/dev/null; }
ident() { run "tty > \"\$O/t$1\"; echo \$\$ > \"\$O/pid$1\"" 0.6; wait_for "$OUT/pid$1" "1" 5 || wait_for "$OUT/pid$1" "2" 2; }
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
  sleep 1.2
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
run "echo M1 >> \"\$O/bc.\$(tty | tr / _)\"" 1.0
check "typed once, ran in all three (pane 1: $(cnt bc 1), pane 2: $(cnt bc 2), pane 3: $(cnt bc 3))" '[ "$(cnt bc 1)" = 1 ] && [ "$(cnt bc 2)" = 1 ] && [ "$(cnt bc 3)" = 1 ]'

# --- 2. stop: the active pane alone
palette "stop broadcast typing"
shot b03-stopped
check "after Stop no broadcast colour is left ($(bcpx b03-stopped) px)" '[ "$(bcpx b03-stopped)" = 0 ]'
run "echo M2 >> \"\$O/bc.\$(tty | tr / _)\"" 1.0
check "after Stop only the active pane ran it (pane 1: $(cnt bc 1), pane 2: $(cnt bc 2), pane 3: $(cnt bc 3))" '[ "$(cnt bc 1)" = 1 ] && [ "$(cnt bc 2)" = 1 ] && [ "$(cnt bc 3)" = 2 ]'

# --- 3. each pane encodes with its own modes. Pane 1 application cursor keys, 2 and 3 normal.
key alt+shift+Left 0.5
run "printf '\\033[?1h'; stty -icanon -echo; cat -v > \"\$O/cv.\$(tty | tr / _)\"" 0.5
key alt+shift+Right 0.5
run "stty -icanon -echo; cat -v > \"\$O/cv.\$(tty | tr / _)\"" 0.5
key alt+shift+Down 0.5
run "stty -icanon -echo; cat -v > \"\$O/cv.\$(tty | tr / _)\"" 0.5
palette "broadcast typing to this"
key Up 0.5
$XI type "ab"; sleep 0.6
shot b04-arrow-in-broadcast
check "pane 1 (application cursor keys) got ESC O A ($(cat "$(fileof cv 1)" 2>/dev/null))" 'grep -qF "^[OAab" "$(fileof cv 1)"'
check "pane 2 (normal mode) got ESC [ A ($(cat "$(fileof cv 2)" 2>/dev/null))" 'grep -qF "^[[Aab" "$(fileof cv 2)"'
check "pane 3, the typing one (normal mode) got ESC [ A ($(cat "$(fileof cv 3)" 2>/dev/null))" 'grep -qF "^[[Aab" "$(fileof cv 3)"'
key ctrl+c 0.8
run "stty sane; echo AFTERC >> \"\$O/bc.\$(tty | tr / _)\"" 1.0
check "Ctrl+C ended the program in every pane and the next command ran in all ($(cnt bc 1) $(cnt bc 2) $(cnt bc 3))" '[ "$(cnt bc 1)" = 2 ] && [ "$(cnt bc 2)" = 2 ] && [ "$(cnt bc 3)" = 3 ]'
palette "stop broadcast typing"

# --- 4. paste
key alt+shift+Left 0.5
run "stty -icanon -echo -icrnl; cat -v > \"\$O/pf.\$(tty | tr / _)\"" 0.5
key alt+shift+Right 0.5
run "printf '\\033[?2004h'; stty -icanon -echo -icrnl; cat -v > \"\$O/pf.\$(tty | tr / _)\"" 0.5
key alt+shift+Down 0.5
run "stty -icanon -echo -icrnl; cat -v > \"\$O/pf.\$(tty | tr / _)\"" 0.5
python3 "$ROOT/scripts/xclip.py" 120 $'L1\nL2' & CLIP=$!
sleep 1.0
# Without broadcast a paste of two lines into one pane asks first (Paste is focused; Shift+Tab is Cancel).
key ctrl+shift+v 1.0
shot b04a-paste-asks-one-pane
check "a multi-line paste into one pane asks first: nothing has reached any pane" '[ ! -s "$(fileof pf 3)" ] && [ ! -s "$(fileof pf 1)" ] && [ ! -s "$(fileof pf 2)" ]'
key shift+Tab 0.4; key Return 0.8
check "Enter on the Cancel button (Shift+Tab from Paste) cancelled: still nothing pasted" '[ ! -s "$(fileof pf 3)" ] && [ ! -s "$(fileof pf 1)" ] && [ ! -s "$(fileof pf 2)" ]'
key ctrl+shift+v 1.0
key Return 1.0
check "Enter (Paste focused) sent it to the active pane only" '[ -s "$(fileof pf 3)" ] && [ ! -s "$(fileof pf 1)" ] && [ ! -s "$(fileof pf 2)" ]'
palette "broadcast typing to this"
key ctrl+shift+v 1.0
shot b05-paste-asks
key Escape 0.8
check "Cancel pasted nothing more ($(wc -c < "$(fileof pf 3)") bytes in pane 3, none in 1 and 2)" '[ ! -s "$(fileof pf 1)" ] && [ ! -s "$(fileof pf 2)" ] && [ "$(wc -c < "$(fileof pf 3)")" -lt 20 ]'
key ctrl+shift+v 1.0
key Return 1.0
shot b06-paste-done
check "one answer pasted into all three, pane 1 (normal mode) exactly: $(cat "$(fileof pf 1)")" '[ "$(cat "$(fileof pf 1)")" = "L1^ML2" ]'
check "pane 2 (bracketed paste on) got the bracket, with the line break sent as one CR as in normal mode, exactly: $(cat "$(fileof pf 2)")" '[ "$(cat "$(fileof pf 2)")" = "^[[200~L1^ML2^[[201~" ]'
check "pane 3 got it once more after its first, exactly: $(cat "$(fileof pf 3)")" '[ "$(cat "$(fileof pf 3)")" = "L1^ML2L1^ML2" ]'
# One line plus its newline to three panes also asks (a console without bracketed paste would run it).
kill "$CLIP" 2>/dev/null
python3 "$ROOT/scripts/xclip.py" 120 $'ONE\n' & CLIP=$!
sleep 1.0
SZ1=$(wc -c < "$(fileof pf 1)"); SZ3=$(wc -c < "$(fileof pf 3)")
key ctrl+shift+v 1.0
shot b06b-one-line-asks
key Escape 0.8
check "a single line with its newline asked too: Cancel left the panes as they were ($SZ1 $SZ3 bytes)" '[ "$(wc -c < "$(fileof pf 1)")" = "$SZ1" ] && [ "$(wc -c < "$(fileof pf 3)")" = "$SZ3" ]'
kill "$CLIP" 2>/dev/null
key ctrl+c 0.8
run "stty sane" 0.4
palette "stop broadcast typing"
# "Don't ask again" (Shift+Tab twice to the box, Space, then Enter, which pastes from the box and never
# toggles it): this paste goes through, the next
# multi-line paste goes straight through with no dialog.
kill "$CLIP" 2>/dev/null
python3 "$ROOT/scripts/xclip.py" 120 $'D1\nD2' & CLIP=$!
sleep 1.0
run "stty -icanon -echo -icrnl; cat -v > \"\$O/pg.\$(tty | tr / _)\"" 0.5
key ctrl+shift+v 1.0
key shift+Tab 0.4; key shift+Tab 0.4; key space 0.4
shot b06c-dont-ask-ticked
key Return 1.0
check "with the box ticked the first paste still went through: $(cat "$(fileof pg 3)" 2>/dev/null)" '[ "$(cat "$(fileof pg 3)")" = "D1^MD2" ]'
key ctrl+shift+v 1.2
check "after Don't ask again a multi-line paste goes straight through, no dialog: $(cat "$(fileof pg 3)" 2>/dev/null)" '[ "$(cat "$(fileof pg 3)")" = "D1^MD2D1^MD2" ]'
kill "$CLIP" 2>/dev/null
key ctrl+c 0.5
run "stty sane" 0.4

# --- 5. a logged-in SSH pane in a tab of its own (with a local pane)
key ctrl+shift+e 0.5; key Down 0.3; key Return 2.5
$XI type "$MASTER"; key Return 3.0
key y 4.0
run "echo SSH-READY-\$((6*7)); hostname" 1.5
palette "right with a local shell" 1.5   # a plain split of an SSH pane is another SSH session now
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
key ctrl+shift+l 0.4; $XI type "Typed"; sleep 0.6; key Down 0.4; key Return 3.5
$XI type "$PASSWORD"; key Return 4.0
palette "right with a local shell" 1.5
ident 5
palette "down with a local shell" 1.2
ident 6
key alt+shift+Left 0.6
docker exec "$BASTION_CONTAINER" sh -c "pkill -9 -f 'sshd-session.*tester'" >/dev/null 2>&1
sleep 3
key Return 2.0                      # reconnect: the password prompt comes (nothing is saved for it)
key alt+shift+Right 0.6
F0=$(failed); A0=$(accepted)
palette "broadcast typing to this" 0.5
run "echo M6 >> \"\$O/bc.\$(tty | tr / _)\"" 1.0
run "stty -icanon -echo; cat -v > \"\$O/pr.\$(tty | tr / _)\"" 0.5
shot b11-prompt-pane-excluded
check "the receiving panes and the bar are drawn ($(bcpx b11-prompt-pane-excluded) px)" '[ "$(bcpx b11-prompt-pane-excluded)" -gt 5000 ]'
check "the two shells ran the command ($(cnt bc 5), $(cnt bc 6))" '[ "$(cnt bc 5)" = 1 ] && [ "$(cnt bc 6)" = 1 ]'
check "sshd saw no login attempt from the prompt pane (failed $F0 -> $(failed), accepted $A0 -> $(accepted))" '[ "$(failed)" = "$F0" ] && [ "$(accepted)" = "$A0" ]'
# Nothing broadcast went into the prompt's field: the real password, typed there, logs in (a field
# that held broadcast text would make it wrong). What is typed in the prompt reaches no shell.
key alt+shift+Left 0.6
$XI type "$PASSWORD"; key Return 4.0
shot b15a-prompt-answered
check "the field was empty: the password alone logged in (accepted $A0 -> $(accepted))" '[ "$(accepted)" = $((A0 + 1)) ]'
# The pane is at its terminal again but it LEFT the broadcast: what it types goes to it alone.
run "echo M6B > /tmp/batch-$RID-m6" 1.5
shot b15b-left-the-broadcast-does-not-rejoin
check "the pane that left types alone: it ran the command (file inside the container)" 'docker exec "$BASTION_CONTAINER" sh -c "cat /tmp/batch-$RID-m6" 2>/dev/null | grep -q M6B'
check "...and the two local shells, still members, did not get it" '[ ! -e /tmp/batch-$RID-m6 ]'
docker exec "$BASTION_CONTAINER" rm -f "/tmp/batch-$RID-m6" >/dev/null 2>&1
# Ctrl+C typed there reaches no member either: their raw readers still run and take what is typed.
key ctrl+c 0.6
key alt+shift+Right 0.6
$XI type "ALIVE5"; sleep 0.6
check "the readers in the local shells were not interrupted (Ctrl+C stayed in the pane that left)" 'grep -q ALIVE5 "$(fileof pr 5)"'
key ctrl+c 0.8
check "what was typed in the prompt reached neither shell, and no password in their files" '! grep -q "$PASSWORD" "$(fileof pr 5)" "$(fileof pr 6)" 2>/dev/null'
check "...and no failed login attempt (failed $(failed))" '[ "$(failed)" = "$F0" ]'
run "stty sane" 0.5
# Starting broadcast again takes the pane in: off, on.
palette "broadcast typing to this" 0.5
palette "broadcast typing to this" 0.5
run "echo M6C > /tmp/batch-$RID-m6c" 1.5
shot b15c-restarted-includes-it
check "started again, the pane is a member: the local shell and the container both ran it" '[ -s /tmp/batch-$RID-m6c ] && docker exec "$BASTION_CONTAINER" sh -c "cat /tmp/batch-$RID-m6c" 2>/dev/null | grep -q M6C'
docker exec "$BASTION_CONTAINER" rm -f "/tmp/batch-$RID-m6c" >/dev/null 2>&1

# --- 7. all tabs
palette "broadcast typing to all"
shot b15-all-tabs
run "echo M7 >> \"\$O/bc.\$(tty | tr / _)\"" 1.5
check "scope all reached the hidden first tab: ($(cnt bc 1), $(cnt bc 2), $(cnt bc 3) were 2 2 3 before)" '[ "$(cnt bc 1)" = 3 ] && [ "$(cnt bc 2)" = 3 ] && [ "$(cnt bc 3)" = 4 ]'
check "...and the other tab's local pane, and this tab's two ($(cnt bc 4), $(cnt bc 5), $(cnt bc 6))" '[ "$(cnt bc 4)" = 1 ] && [ "$(cnt bc 5)" = 2 ] && [ "$(cnt bc 6)" = 2 ]'
check "...and no failed login attempt in all" '[ "$(failed)" = "$F0" ]'
key ctrl+Tab 1.0
shot b16-first-tab-still-broadcasting
check "the first tab shows the bar and the borders ($(bcpx b16-first-tab-still-broadcasting) px)" '[ "$(bcpx b16-first-tab-still-broadcasting)" -gt 5000 ]'
key ctrl+shift+z 1.0
shot b17-zoomed-hidden-panes-receive
run "echo M8 >> \"\$O/bc.\$(tty | tr / _)\"" 1.5
check "a zoom hides panes, they still receive ($(cnt bc 1), $(cnt bc 2), $(cnt bc 3))" '[ "$(cnt bc 1)" = 4 ] && [ "$(cnt bc 2)" = 4 ] && [ "$(cnt bc 3)" = 5 ]'
key ctrl+shift+z 1.0
# A tab created now does not join.
key ctrl+shift+t 1.5
ident 7
shot b18-new-tab-not-joined
run "echo M9 >> \"\$O/bc.\$(tty | tr / _)\"" 1.2
check "the new tab's pane typed alone ($(cnt bc 7) there; the others unchanged $(cnt bc 1) $(cnt bc 3) $(cnt bc 4))" '[ "$(cnt bc 7)" = 1 ] && [ "$(cnt bc 1)" = 4 ] && [ "$(cnt bc 3)" = 5 ] && [ "$(cnt bc 4)" = 2 ]'
check "the bar is still there ($(bcpx b18-new-tab-not-joined) px)" '[ "$(bcpx b18-new-tab-not-joined)" -gt 2000 ]'
# The Stop button on the bar: below the tab bar, at the right.
$XI click $((WX+962)) $((WY+47)); sleep 0.8
shot b19-stopped-by-the-button
check "the bar's Stop button ended it ($(bcpx b19-stopped-by-the-button) px)" '[ "$(bcpx b19-stopped-by-the-button)" = 0 ]'

# --- 8. a background tab closes while a tab-scope broadcast runs, and a pane made later does not join
key ctrl+shift+d 1.5
ident 8
key ctrl+shift+t 1.5
ident 10
run "sleep 14; exit" 0.3
key ctrl+shift+Tab 1.0
palette "broadcast typing to this" 0.5
key ctrl+shift+s 1.5
ident 9
shot b21-late-pane-this-pane-only
key alt+shift+Up 0.6
for _ in $(seq 40); do pid_alive "$OUT/pid10" || break; sleep 0.5; done
sleep 1.0
shot b22-background-tab-closed
check "the background tab's shell exited (it closed)" '! pid_alive "$OUT/pid10"'
check "the broadcast of the shown tab is still on ($(bcpx b22-background-tab-closed) px)" '[ "$(bcpx b22-background-tab-closed)" -gt 2000 ]'
run "echo M10 >> \"\$O/bc.\$(tty | tr / _)\"" 1.2
check "it reached its two members and not the pane made after it began ($(cnt bc 7), $(cnt bc 8), $(cnt bc 9))" '[ "$(cnt bc 7)" = 2 ] && [ "$(cnt bc 8)" = 1 ] && [ "$(cnt bc 9)" = 0 ]'
key ctrl+Tab 1.0
shot b23-switched-tabs
check "showing another tab ended the tab-scope broadcast ($(bcpx b23-switched-tabs) px)" '[ "$(bcpx b23-switched-tabs)" = 0 ]'
key ctrl+shift+Tab 1.0

# --- 9. a secret typed in a no-echo pane is not broadcast to a pane that would show it
run "read -s S; echo got-\$S > \"\$O/secret.out\"" 0.6
palette "broadcast typing to this" 0.5
$XI type "SECRETXYZ"; key Return 1.0
shot b24-secret-not-broadcast
check "the typing pane got its own secret" 'grep -qx "got-SECRETXYZ" "$OUT/secret.out"'
check "the broadcast ended: the two others left, and no broadcast colour is left ($(bcpx b24-secret-not-broadcast) px)" '[ "$(bcpx b24-secret-not-broadcast)" = 0 ]'
key alt+shift+Left 0.6
run "history | grep -c SECRET[X]YZ > \"\$O/h7\"" 0.8
key alt+shift+Right 0.5; key alt+shift+Down 0.6
run "history | grep -c SECRET[X]YZ > \"\$O/h9\"" 0.8
check "neither plain shell saw the secret (history counts: $(cat "$OUT/h7") $(cat "$OUT/h9"))" '[ "$(cat "$OUT/h7")" = 0 ] && [ "$(cat "$OUT/h9")" = 0 ]'
shot b25-after-secret
check "no password in the app log" '! grep -aq "$PASSWORD" "$OUT/app.log"'
check "the app did not crash" '! grep -aiq "panicked" "$OUT/app.log"'
check "the app is running" alive

# --- 10. a multi-line paste into a no-echo pane asks (counts and a hint only), whatever the setting
# (the setting was turned off in section 4): Cancel pastes nothing, so only what is typed answers.
python3 "$ROOT/scripts/xclip.py" 60 $'P1\nP2' & CLIP=$!
sleep 1.0
run "read -s S; echo got-\$S > \"\$O/hp.out\"" 0.6
key ctrl+shift+v 1.0
shot b26-paste-into-password-pane
key shift+Tab 0.4; key Return 0.8
check "Cancel (Shift+Tab from Paste) on the password-pane question pasted nothing: nothing answered the prompt yet" '[ ! -e "$OUT/hp.out" ]'
$XI type "ONLY"; key Return 1.0
check "only what was typed answered the prompt, none of the pasted text ($(cat "$OUT/hp.out" 2>/dev/null))" '[ "$(cat "$OUT/hp.out")" = "got-ONLY" ]'
kill "$CLIP" 2>/dev/null

kill "$APP" 2>/dev/null; wait "$APP" 2>/dev/null
bash "$ROOT/crates/nekoterm-core/tests/fixture/fixture.sh" stop >/dev/null 2>&1
[ "$FAIL" = 0 ] && echo "ALL OK" || { echo "FAILURES"; exit 1; }
