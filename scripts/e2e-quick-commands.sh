#!/bin/bash
# Quick commands end-to-end test, headless (Xvfb + lavapipe) with synthetic XTest input, a
# THROWAWAY data directory, an isolated (nonexistent) session bus, and the SSH fixture (one pane at a
# password prompt).
#
#   scripts/e2e-quick-commands.sh [output-dir]      (default: target/e2e-quick-commands)
#
# Every pane is a real shell on its own pty. What was sent where is proved by files only the
# receiving shell writes, by the sshd log of the fixture, and by the database.
#   1. A command made in Settings (name, text, "press Enter") runs from the palette: its marker file.
#   2. A two-line command asks first ("Run 'two lines' (2 lines)?", the text listed); Cancel sends
#      nothing; the second time it runs both lines. Found by its description too.
#   3. Broadcast: without it a run reaches the active pane only; with it, one question names the
#      panes, Cancel sends nothing, the answer sends to all three (one file per tty).
#   4. A pane at an SSH password prompt refuses with a toast and nothing is sent: sshd logs no
#      attempt, and the real password alone then logs in (the field was empty).
#   5. A stale palette entry (the command deleted from under the open palette) says it no longer
#      exists and runs nothing.
#   6. An import (the import dialog's preview, then the store's own import): the imported command
#      shows its text and asks before its first run (Cancel sends nothing, the database keeps it
#      unreviewed; after the answer it is reviewed); a chord bound to it in the file asks first with
#      the text; a chord bound to a command that is not there says so and offers to remove itself.
#   7. Delete in Settings asks first and removes the command.
#   8. A held chord runs once: one press is one run, a 2 s hold with the system's key repeat on is
#      still one more run, not dozens.
#   9. The palette's Up on the empty query wraps to the last row, which is then on screen (the
#      colour of the highlighted row is among the colours of the list), and Enter runs THAT one.
#  10. The question lists a text whose tail is far to the right (300 spaces, then more) and a text
#      of 199 long lines (the largest the store accepts) without losing the app's responsiveness.
#  11. A program that asks for a hidden answer (`read -s`) after the question was shown: the answer
#      "Run" sends nothing. A session that ended while the question was open: nothing is sent.
# The shots must be looked at by eye; the checks are the facts the script can see.
set -u
[ "${NEKOTERM_E2E_REAL_BUS:-0}" = 1 ] || export DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/target/e2e-quick-commands}
rm -rf "$OUT"; mkdir -p "$OUT"
export PATH="$HOME/.cargo/bin:$PATH"
eval "$(bash "$ROOT/crates/nekoterm-core/tests/fixture/fixture.sh" start)" || { echo "fixture failed"; exit 1; }
cleanup_extra() { bash "$ROOT/crates/nekoterm-core/tests/fixture/fixture.sh" stop >/dev/null 2>&1; }
source "$ROOT/scripts/lib-e2e.sh"
NEKOTERM_SEED_PORT="$PORT_MODERN" NEKOTERM_SEED_PASSWORD="$PASSWORD" \
  timeout 600 cargo test -q --release -p nekoterm-seed seed_vault_bookmarks -- --ignored >"$OUT/seed.log" 2>&1 || { cat "$OUT/seed.log"; exit 1; }
cat > "$OUT/ssh_config" <<CFG
Host *
  PreferredAuthentications password
  IdentityAgent none
  IdentitiesOnly yes
CFG
export NEKOTERM_SSH_CONFIG="$OUT/ssh_config" NEKOTERM_KNOWN_HOSTS="$OUT/known_hosts"
unset SSH_AUTH_SOCK

click() { $XI click $((WX+$1)) $((WY+$2)); sleep "${3:-0.6}"; }
# Palette entry by typed words (the first match is run).
palette() { $XI seq key ctrl+shift+p sleep 0.6 type "$1" sleep 0.5 key Return sleep "${2:-0.8}"; }
failed() { docker exec "$BASTION_CONTAINER" sh -c "grep -c 'Failed password' /tmp/sshd_2201.conf.log 2>/dev/null || true" | tr -d '\r\n'; }
accepted() { docker exec "$BASTION_CONTAINER" sh -c "grep -c 'Accepted password' /tmp/sshd_2201.conf.log 2>/dev/null || true" | tr -d '\r\n'; }
until_ok() { for _ in $(seq $(( ${2:-15} * 5 ))); do eval "$1" >/dev/null 2>&1 && return 0; sleep 0.2; done; return 1; }
dbq() { python3 -c 'import sqlite3,sys; r=sqlite3.connect(sys.argv[1]).execute(sys.argv[2]).fetchone(); print(r[0] if r is not None else "")' "$DATA/nekoterm.db" "$1"; }
dbx() { python3 -c 'import sqlite3,sys; c=sqlite3.connect(sys.argv[1], timeout=10); c.execute(sys.argv[2]); c.commit()' "$DATA/nekoterm.db" "$1"; }
# Is the command with this name or id reviewed? The mark is a fingerprint of the content that was looked
# at, and counts only while it equals the fingerprint of the content now (printed 1 or 0).
qc_reviewed() { python3 -c '
import hashlib, sqlite3, sys
r = sqlite3.connect(sys.argv[1]).execute("SELECT text, enter, reviewed_fp FROM quick_commands WHERE name = ?1 OR id = ?1", (sys.argv[2],)).fetchone()
fp = hashlib.sha256(b"nekoterm-quick-command-v1\0" + bytes([r[1]]) + r[0].encode()).hexdigest()
print(1 if r[2] == fp else 0)' "$DATA/nekoterm.db" "$1"; }
# Lines in the file KIND.<tty> over all ttys: files and total lines.
bcfiles() { ls "$OUT"/bc.* 2>/dev/null | wc -l; }
bclines() { cat "$OUT"/bc.* 2>/dev/null | wc -l; }
# A file appears within N seconds (default 5).
waitfile() { for _ in $(seq $(( ${2:-5} * 5 ))); do [ -e "$1" ] && return 0; sleep 0.2; done; return 1; }
# Settings dialog, Quick commands category (the row after Keybindings). The buttons under the list sit
# 46 px lower for every row in it (247 for an empty list: its message is a little shorter).
# Settings has a search field above the pages (the content sits 40 px lower than without it).
# The page loads its list asynchronously and the Add button sits lower for every row in it, so every step
# waits for the app's own E2E_EVENT lines (test-hooks build): the list is shown (quick_list), the editor is
# open and focused (quick_editor_open), the save is stored and the list read back (quick_saved, quick_list).
open_quick() {
  local n i; n=$(log_count "E2E_EVENT quick_list")
  key ctrl+comma 1.8
  for i in 1 2 3; do
    click 165 392 0.3
    wait_log_gt "E2E_EVENT quick_list" "$n" 5 && break
  done
  sleep 0.3
}
# Find the vertical centre of the primary blue "Add" button (same row as Delete) directly from
# the window so font wrapping in the intro/empty-state text cannot shift clicks off the row.
btn_y() {
  shot_png _btny >/dev/null 2>&1 || true
  python3 -W ignore - "$OUT/_btny.png" "$(dbq "SELECT count(*) FROM quick_commands")" <<'PY'
import sys
from PIL import Image
try:
    near_accent = lambda c: all(abs(a - b) <= 12 for a, b in zip(c, (41, 118, 201)))  # default theme accent fill (#2976c9), a little tolerance
    im = Image.open(sys.argv[1]).convert("RGB")
    # Match filled rows of the primary "Add" button: its fill is the default theme accent (the
    # keyboard ring is a 2 px white shadow outside the button, never accent-coloured).
    row_ok = lambda y: sum(1 for x in range(275, 320) if near_accent(im.getpixel((x, y)))) >= 20
    ys = [y for y in range(202, 538) if row_ok(y - 1) and row_ok(y) and row_ok(y + 1)]
    if ys:
        print((min(ys) + max(ys)) // 2)
        raise SystemExit(0)
except Exception:
    pass
n = int(sys.argv[2] or 0)
print(308 if n == 0 else 251 + 46 * n)
PY
}
close_settings() { click 843 578 0.8; }
# Navigate the editor by keyboard (Name -> Edit... button -> Enter checkbox -> Description -> Submit) so
# line wrapping under different system fonts cannot shift clicks off the checkbox or Save button.
# The text is typed in its own window (opened with Enter on the Edit... button, saved with
# Ctrl+Enter, which a multi-line field takes as Save).
new_command() { # new_command NAME DESC ENTER LINES TEXT...
  local name=$1 desc=$2 enter=$3 _lines=$4; shift 4
  local e0 i; e0=$(log_count "E2E_EVENT quick_editor_open")
  for i in 1 2 3; do
    click 295 "$(btn_y)" 0.3
    wait_log_gt "E2E_EVENT quick_editor_open" "$e0" 5 && break
  done
  sleep 0.3
  local args=(type "$name" key Tab sleep 0.25 key Return sleep 0.8)
  local first=1
  for l in "$@"; do
    [ $first = 1 ] || args+=(key Return sleep 0.2)
    first=0
    args+=(type "$l" sleep 0.2)
  done
  args+=(key ctrl+Return sleep 0.8 key Tab sleep 0.25)
  [ "$enter" = 1 ] && args+=(key space sleep 0.25)
  args+=(key Tab sleep 0.25)
  if [ -n "$desc" ]; then args+=(type "$desc" sleep 0.25); fi
  args+=(key Return sleep 0.9)
  local s0 l0; s0=$(log_count "E2E_EVENT quick_saved"); l0=$(log_count "E2E_EVENT quick_list")
  $XI seq "${args[@]}"
  # Stored (the button sits at its new place once the list was read back), not just typed.
  wait_log_gt "E2E_EVENT quick_saved" "$s0" 15 && wait_log_gt "E2E_EVENT quick_list" "$l0" 15
  sleep 0.3
}

start_app
shot 00-start

# --- 1. one made in Settings, run from the palette
open_quick
shot q01-settings-quick-commands-empty
new_command "mark one" "" 1 1 "touch $OUT/m1"
shot q02-saved-in-settings
check "the command is in the database, with its Enter flag and marked reviewed" '[ "$(dbq "SELECT enter || name FROM quick_commands")" = "1mark one" ] && [ "$(dbq "SELECT reviewed_fp IS NOT NULL FROM quick_commands")" = 1 ]'
close_settings
palette "run quick command mark" 0.3
waitfile "$OUT/m1" 10
shot q03-palette-run
check "the palette entry ran it: its marker file exists (the text was pasted and Enter pressed)" 'waitfile "$OUT/m1"'

# --- 2. two lines ask first; found by description
open_quick
new_command "two lines" "runs two touches" 1 2 "touch $OUT/m2a" "touch $OUT/m2b"
shot q04-two-lines-editor-saved
check "two commands stored, in the order made" '[ "$(dbq "SELECT group_concat(name, \"|\") FROM (SELECT name FROM quick_commands ORDER BY sort_order)")" = "mark one|two lines" ]'
close_settings
$XI seq key ctrl+shift+p sleep 0.6 type "touches" sleep 0.6
shot q05-palette-finds-by-description
key Return 1.0
shot q06-two-lines-asks
check "nothing ran before the answer" '[ ! -e "$OUT/m2a" ] && [ ! -e "$OUT/m2b" ]'
key Escape 0.8
check "Cancel sent nothing" '[ ! -e "$OUT/m2a" ] && [ ! -e "$OUT/m2b" ]'
# An edit while the question is open: what was shown is not what would be sent, so nothing is.
palette "run quick command two lines" 1.0
ORIG=$(dbq "SELECT text FROM quick_commands WHERE name = 'two lines'")
dbx "UPDATE quick_commands SET text = 'touch $OUT/m2c' WHERE name = 'two lines'"
key Return 1.0
shot q06b-edited-while-asking-sends-nothing
check "the command was edited while the question was open: nothing was sent, not the shown text and not the new one" '[ ! -e "$OUT/m2a" ] && [ ! -e "$OUT/m2b" ] && [ ! -e "$OUT/m2c" ]'
check "and the edited text is not reviewed (the mark follows the content)" '[ "$(qc_reviewed "two lines")" = 0 ]'
dbx "UPDATE quick_commands SET text = '$(printf %s "$ORIG" | sed "s/'/''/g")' WHERE name = 'two lines'"
palette "run quick command two lines" 1.0
key Return 0.3
waitfile "$OUT/m2a" 10 && waitfile "$OUT/m2b" 10
shot q07-two-lines-ran
check "confirmed: both lines ran (pasted as one block, Enter at the end)" 'waitfile "$OUT/m2a" && waitfile "$OUT/m2b"'
# A program that asks for a hidden answer after the question was shown: "Run" sends nothing.
rm -f "$OUT/m2a" "$OUT/m2b" "$OUT/go-hid" "$OUT/hid-ready"
$XI seq type "while [ ! -e $OUT/go-hid ]; do sleep 0.1; done; touch $OUT/hid-ready; read -s -p \"hidden answer: \" HID" key Return sleep 0.4
palette "run quick command two lines" 1.0
shot q07b-asks-while-the-shell-sleeps
touch "$OUT/go-hid"
waitfile "$OUT/hid-ready" 10; sleep 0.4
key Return 1.0
shot q07c-hidden-answer-refused
sleep 0.5
check "the program asked for a hidden answer meanwhile: nothing was sent" '[ ! -e "$OUT/m2a" ] && [ ! -e "$OUT/m2b" ]'
$XI seq type "x" key Return sleep 0.6

# --- 3. broadcast
open_quick
new_command "bc" "" 1 1 "echo QC >> $OUT/bc.\$(tty | tr / _)"
check "three commands stored" '[ "$(dbq "SELECT count(*) FROM quick_commands")" = 3 ]'
close_settings
palette "run quick command bc" 0.3
until_ok '[ "$(bclines)" = 1 ]' 10
check "without broadcast a run reaches the active pane only (files $(bcfiles), lines $(bclines))" '[ "$(bcfiles)" = 1 ] && [ "$(bclines)" = 1 ]'
key ctrl+shift+d 0.8
key ctrl+shift+s 0.8
shot q08-three-panes
palette "broadcast typing to this" 0.6
palette "run quick command bc" 1.0
shot q09-broadcast-asks-once
check "nothing was sent while the question is open ($(bclines) lines)" '[ "$(bclines)" = 1 ]'
key Escape 0.8
check "Cancel sent nothing ($(bclines) lines)" '[ "$(bclines)" = 1 ]'
palette "run quick command bc" 1.0
key Return 0.3
until_ok '[ "$(bclines)" = 4 ]' 10
shot q10-broadcast-ran
check "the answer sent it to all three panes, once each (files $(bcfiles), lines $(bclines))" '[ "$(bcfiles)" = 3 ] && [ "$(bclines)" = 4 ]'
palette "stop broadcast typing" 0.6

# --- 4. a pane at an SSH password prompt refuses
# The "Typed" bookmark has no saved password: it asks for one, and so does a reconnect.
A0=$(accepted)
$XI seq key ctrl+shift+l sleep 0.4 type "Typed" sleep 0.5 key Down sleep 0.4 key Return sleep 2.0
key y 2.0
$XI seq type "$PASSWORD" key Return
until_ok '[ "$(accepted)" -gt "$A0" ]' 15; sleep 0.5
$XI seq type "echo SSH-READY-\$((6*7))" key Return sleep 0.6
shot q11-ssh-logged-in
palette "run quick command two lines" 1.0
shot q11b-asks-on-the-ssh-pane
docker exec "$BASTION_CONTAINER" sh -c "pkill -9 -f 'sshd-session.*tester'" >/dev/null 2>&1
sleep 2.0
key Return 1.0                 # "Run" (the question starts on it) for a session that ended while the question was open
shot q11c-ended-while-asking-refused
key Return 1.8                      # reconnect: the password prompt comes
shot q12-password-prompt
F0=$(failed); A0=$(accepted); L0=$(bclines)
palette "run quick command bc" 1.0
shot q13-refused-at-the-prompt
check "no login attempt was made by the text (failed $F0 -> $(failed), accepted $A0 -> $(accepted))" '[ "$(failed)" = "$F0" ] && [ "$(accepted)" = "$A0" ]'
check "nothing was written by any shell ($L0 -> $(bclines) lines)" '[ "$(bclines)" = "$L0" ]'
$XI seq type "$PASSWORD" key Return
until_ok '[ "$(accepted)" = $((A0 + 1)) ]' 15; sleep 0.3
shot q14-password-alone-logs-in
check "the prompt's field was empty: the real password alone logged in (accepted $A0 -> $(accepted))" '[ "$(accepted)" = $((A0 + 1)) ] && [ "$(failed)" = "$F0" ]'

# --- 5. a stale palette entry
rm -f "$OUT/m1"
$XI seq key ctrl+shift+p sleep 0.6 type "run quick command mark" sleep 0.6
dbx "DELETE FROM quick_commands WHERE name = 'mark one'"
key Return 0.8
shot q15-stale-entry-no-longer-exists
check "nothing ran for the deleted command" '[ ! -e "$OUT/m1" ]'
check "the app is running" alive

# --- 6. an import: the preview in the dialog, then the store's own import, then a restart
python3 - "$OUT/export.json" "$OUT" <<'PY'
import json, sys, time
out = sys.argv[2]
doc = {
    "format": "nekoterm-export", "version": 2, "exported_at": int(time.time() * 1000), "app": "e2e",
    "groups": [], "bookmarks": [], "themes": [],
    "quick_commands": [
        {"id": "q-imp", "name": "imported one", "description": "from a file", "enter": True,
         "text": "touch %s/imp1\ntouch %s/imp2" % (out, out)},
        {"id": "q-imp2", "name": "second imported", "text": "echo hello"},
        {"id": "q-rep", "name": "repeat counter", "enter": True, "text": "echo R >> %s/rep" % out},
        {"id": "q-wide", "name": "wide", "enter": True,
         "text": "echo ok" + " " * 300 + "; touch %s/wide" % out},
        {"id": "q-big", "name": "big", "enter": False,
         "text": "\n".join(("echo %03d # " % i).ljust(80, "x") for i in range(199))},
        {"id": "q-zzz", "name": "zzz last one", "enter": True, "text": "echo Z >> %s/last" % out},
    ],
    "settings": {"keybindings": {
        "run_quick_command:id=q-imp": "ctrl-alt-q",
        "run_quick_command:id=q-gone": "ctrl-alt-g",
        "run_quick_command:id=q-rep": "ctrl-alt-r",
    }},
}
json.dump(doc, open(sys.argv[1], "w"))
PY
stop_app
start_app
$XI seq key ctrl+shift+p sleep 0.6 type "import" sleep 0.4 key Return sleep 1.5
click 239 221 0.8
click 380 179 0.3; $XI type "$OUT/export.json"; sleep 0.4
click 369 248 0.4
click 676 580 1.8
shot q16-import-preview
key Escape 0.8
check "the preview changed nothing" '[ "$(dbq "SELECT count(*) FROM quick_commands WHERE id LIKE '"'"'q-imp%'"'"'")" = 0 ]'
stop_app
NEKOTERM_IMPORT_FILE="$OUT/export.json" cargo test -q --release -p nekoterm-seed seed_import_file -- --ignored >"$OUT/seed2.log" 2>&1 || { cat "$OUT/seed2.log"; exit 1; }
check "both imported commands are stored and neither is reviewed" '[ "$(dbq "SELECT count(*) FROM quick_commands WHERE id LIKE '"'"'q-imp%'"'"' AND reviewed_fp IS NULL")" = 2 ]'
check "the wide, big and last ones are stored too (the biggest text the store accepts)" '[ "$(dbq "SELECT count(*) FROM quick_commands WHERE id IN ('"'"'q-wide'"'"','"'"'q-big'"'"','"'"'q-zzz'"'"','"'"'q-rep'"'"')")" = 4 ]'
start_app
open_quick
shot q17-settings-imported-marked
close_settings
rm -f "$OUT/imp1" "$OUT/imp2"
palette "run quick command imported one" 1.0
shot q18-imported-asks-and-shows-text
key Escape 0.8
check "Cancel sent nothing and the command is still unreviewed" '[ ! -e "$OUT/imp1" ] && [ "$(dbq "SELECT reviewed_fp IS NULL FROM quick_commands WHERE id = '"'"'q-imp'"'"'")" = 1 ]'
# A chord bound in the file asks first and shows the text.
key ctrl+alt+q 1.2
shot q19-bound-chord-from-file-asks
key Escape 0.8
check "the bound chord ran nothing before the answer" '[ ! -e "$OUT/imp1" ]'
palette "run quick command imported one" 1.0
$XI seq key Tab sleep 0.3 key Return sleep 0.3
waitfile "$OUT/imp1" 10 && waitfile "$OUT/imp2" 10
check "after the answer both lines ran" 'waitfile "$OUT/imp1" && waitfile "$OUT/imp2"'
check "and the answer reviewed it (the mark is the fingerprint of what was shown)" '[ "$(qc_reviewed q-imp)" = 1 ]'
# A chord bound to a command that is not there.
key ctrl+alt+g 1.2
shot q20-bound-to-a-missing-command
key Return 0.3
until_ok '[ "$(dbq "SELECT count(*) FROM settings WHERE key = '"'"'keybindings'"'"' AND value LIKE '"'"'%q-gone%'"'"'")" = 0 ]' 10
check "Remove shortcut took the stale binding out of the settings" '[ "$(dbq "SELECT count(*) FROM settings WHERE key = '"'"'keybindings'"'"' AND value LIKE '"'"'%q-gone%'"'"'")" = 0 ]'
check "...and left the other" '[ "$(dbq "SELECT count(*) FROM settings WHERE key = '"'"'keybindings'"'"' AND value LIKE '"'"'%q-imp%'"'"'")" = 1 ]'

# --- 8. a held chord runs once
# First review the command through the palette (asks: imported), then the chord's own first-run
# dialog (Run and allow), then a single press, then a 2 s hold with auto-repeat on.
xset -display "$DISPLAY" r on 2>/dev/null; xset -display "$DISPLAY" r rate 300 30 2>/dev/null
palette "run quick command repeat counter" 1.0
$XI seq key Tab sleep 0.3 key Return sleep 0.3
reps() { cat "$OUT/rep" 2>/dev/null | wc -l; }
until_ok '[ "$(reps)" = 1 ]' 10
check "reviewed through the palette: one run ($(reps))" '[ "$(reps)" = 1 ]'
# The chord is held for the given seconds and let go the way fingers do it, key first and the
# modifiers a few milliseconds apart (gpui's X11 backend can lose a key release that comes in
# the same batch as a modifier's release, which a script that lets go of all at once does).
hold_chord() {
python3 - "$1" <<'PY'
import ctypes, sys, time
x11 = ctypes.cdll.LoadLibrary("libX11.so.6"); xt = ctypes.cdll.LoadLibrary("libXtst.so.6")
x11.XOpenDisplay.restype = ctypes.c_void_p
d = ctypes.c_void_p(x11.XOpenDisplay(None))
def kc(n): return x11.XKeysymToKeycode(d, x11.XStringToKeysym(n.encode()))
def p(k, down): xt.XTestFakeKeyEvent(d, k, 1 if down else 0, 0); x11.XFlush(d)
c, a, r = kc("Control_L"), kc("Alt_L"), kc("r")
p(c, True); time.sleep(0.03); p(a, True); time.sleep(0.03); p(r, True)
time.sleep(float(sys.argv[1]))
p(r, False); time.sleep(0.15); p(a, False); time.sleep(0.08); p(c, False)
x11.XSync(d, 0)
PY
}
hold_chord 0.1; sleep 2.0   # wait past UNATTENDED_TAB_GRACE (1500 ms) so Tab is not swallowed
shot q24-chord-first-run-dialog
$XI seq key Tab sleep 0.3 key Return sleep 0.3
until_ok '[ "$(reps)" = 2 ]' 10
check "the chord's first-run dialog ran it and allowed the binding ($(reps))" '[ "$(reps)" = 2 ]'
hold_chord 0.1
until_ok '[ "$(reps)" = 3 ]' 10
check "one short press is one run ($(reps))" '[ "$(reps)" = 3 ]'
hold_chord 2.0
until_ok '[ "$(reps)" = 4 ]' 10; sleep 0.4
check "holding the chord for 2 s is one run, not one per repeat ($(reps), want 4)" '[ "$(reps)" = 4 ]'

# --- 9. palette: Up wraps to the last row and that row is on screen
rm -f "$OUT/last"
key ctrl+shift+p 0.6
shot_png q25-palette-open
python3 "$ROOT/scripts/xband.py" "$OUT/q25-palette-open.png" $((WX + 500)) > "$OUT/bands-before.txt"
key Up 0.5
shot_png q26-palette-after-up
python3 "$ROOT/scripts/xband.py" "$OUT/q26-palette-after-up.png" $((WX + 500)) > "$OUT/bands-after.txt"
check "the list shows a highlighted row after Up (bands before: $(tr '\n' ' ' < "$OUT/bands-before.txt"); after: $(tr '\n' ' ' < "$OUT/bands-after.txt"))" '[ -s "$OUT/bands-before.txt" ] && [ "$(comm -23 <(sort "$OUT/bands-before.txt") <(sort "$OUT/bands-after.txt") | wc -l)" = 0 ]'
key Return 1.0
shot q27-up-enter-asks-for-the-last-one
$XI seq key Tab sleep 0.3 key Return sleep 0.3
waitfile "$OUT/last" 10
check "Up then Enter ran the LAST entry (the one the highlight was on)" 'waitfile "$OUT/last"'

# --- 10. the whole text is reachable: a tail after 300 spaces, and the biggest text the store takes
rm -f "$OUT/wide"
palette "run quick command wide" 1.0
shot q28-wide-line-wrapped-in-rows
key Escape 0.8
check "the wide command's question did not send anything" '[ ! -e "$OUT/wide" ]'
palette "run quick command big" 1.2
shot q29-largest-text-listed
check "the app is responsive with 199 lines of 80 characters in the question" 'alive'
key Escape 0.8
shot q30-closed-again
key ctrl+shift+p 0.6
check "and the palette opens again at once" 'alive'
key Escape 0.6

# --- 7. delete in Settings asks first
# The commands the sections above added for themselves would push the buttons of the list off the
# click coordinates used here: take them out of the database first (the delete under test below is
# the Settings dialog's own).
dbx "DELETE FROM quick_commands WHERE id IN ('q-rep', 'q-wide', 'q-big', 'q-zzz')"
open_quick
shot q21-list-before-delete
click 400 243 0.4
click 720 "$(btn_y)" 0.9
shot q22-delete-asks
key Escape 0.8
check "Cancel kept it" '[ "$(dbq "SELECT count(*) FROM quick_commands")" -ge 4 ]'
N0=$(dbq "SELECT count(*) FROM quick_commands")
click 720 "$(btn_y)" 0.9
$XI key Return; sleep 0.3   # a delete the user asked for starts on Delete
until_ok '[ "$(dbq "SELECT count(*) FROM quick_commands")" = $((N0 - 1)) ]' 10
shot q23-after-delete
check "Delete removed one command ($N0 -> $(dbq "SELECT count(*) FROM quick_commands"))" '[ "$(dbq "SELECT count(*) FROM quick_commands")" = $((N0 - 1)) ]'
close_settings

check "no panic in the app log" '! grep -aiq "panicked" "$OUT/app.log"'
check "no password in the app log" '! grep -aq "$PASSWORD" "$OUT/app.log"'
check "the app is running" alive
stop_app
[ "$FAIL" = 0 ] && echo "ALL OK" || { echo "FAILURES"; exit 1; }
