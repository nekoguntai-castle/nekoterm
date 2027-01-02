#!/bin/bash
# Passwords from an external password manager, end to end, headless (Xvfb + lavapipe) against the
# docker SSH fixture, with a THROWAWAY data directory and HOME. The manager is `pass`, played by a
# stand-in on PATH with its own store folder: no real tool and no real secret is involved.
#
#   scripts/e2e-external-passwords.sh [output-dir]      (default: target/e2e-external-passwords)
#
#   1. The manager is switched on in Settings > Security > Password managers; the setting persists.
#   2. An imported bookmark asks before it connects: Cancel looks nothing up and connects nowhere,
#      "Allow and connect" logs in with the looked-up password, and the next connection does not ask.
#   3. Retargeted outside the editor (an import), it asks again, with no lookup before the answer.
#   4. A reference saved in the editor connects without the question.
#   5. Splitting the connected pane (shared connection) looks nothing up.
#   6. A failed lookup asks for the password; the one saved in NekoTerm for the bookmark is not sent.
#   7. A slow lookup ends, with its child process, when the tab is closed.
#   8. A refused looked-up password leads to the password question and no save offer.
#   9. The looked-up password is in no log, data file or process argument.
# The WORDING of the dialogs, of "Waiting for pass", of the reason and of "refused" is not read by
# the script (the window has no text to read): look at the shots.
set -u
[ "${NEKOTERM_E2E_REAL_BUS:-0}" = 1 ] || export DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/target/e2e-external-passwords}
rm -rf "$OUT"; mkdir -p "$OUT"
export PATH="$HOME/.cargo/bin:$PATH"
E2E_WIN_RE=1000x640
. "$ROOT/scripts/lib-e2e.sh"

PASS_LOG="$OUT/pass.log"; : > "$PASS_LOG"
# Is the process still running (a zombie has ended)?
running() { local s; s=$(awk '/^State:/{print $2}' "/proc/$1/status" 2>/dev/null); [ -n "$s" ] && [ "$s" != Z ]; }
cleanup_extra() {
  [ -n "${SAMPLER:-}" ] && kill "$SAMPLER" 2>/dev/null
  # A stand-in or its sleep that the app did not end (only the pids the stand-in logged).
  local p; for p in $(grep -oE '(pid|child)=[0-9]+' "$PASS_LOG" 2>/dev/null | cut -d= -f2); do
    tr '\0' ' ' 2>/dev/null < "/proc/$p/cmdline" | grep -qE "$OUT/bin/pass|^sleep 600 " && kill "$p" 2>/dev/null
  done
  bash "$ROOT/crates/nekoterm-core/tests/fixture/fixture.sh" stop >/dev/null 2>&1
}
eval "$(NEKOTERM_FIXTURE_MODERN_ONLY=1 bash "$ROOT/crates/nekoterm-core/tests/fixture/fixture.sh" start)" || { echo "FAIL: fixture"; exit 1; }

# --- the profile: the vault with Alpha, Bravo (saved passwords) and Typed (none), then an import
seed_run() { ( cd "$ROOT" && env "${@:2}" timeout 900 cargo test -q --release -p nekoterm-seed "$1" -- --ignored ) >"$OUT/seed.log" 2>&1 || { cat "$OUT/seed.log"; echo "FAIL: $1"; exit 1; }; }
# import_bookmarks IMPORTED_HOST: the bookmarks that name a `pass` entry, as an import brings them.
import_bookmarks() {
  python3 -I - "$OUT/export.json" "$PORT_MODERN" "$1" <<'PY'
import json, sys, time, uuid
port, host = int(sys.argv[2]), sys.argv[3]
def bm(i, title, host, entry=None):
    b = {"id": i, "title": title, "group_id": None,
         "session": {"type": "ssh", "host": host, "port": port, "username": "tester", "auth_order": ["password"]}}
    if entry:
        b["external_refs"] = [["password", "pass://" + entry]]
    return b
json.dump({"format": "nekoterm-export", "version": 2, "exported_at": int(time.time() * 1000), "app": "e2e",
           "groups": [], "themes": [], "bookmarks": [
               bm("bm-ext", "Imported", host, "e2e/good"),
               bm("bm-slow", "Sluggish", "127.0.0.1", "e2e/slow"),
               bm("bm-wrong", "Mistaken", "127.0.0.1", "e2e/wrong"),
               # (the seed helper insists on at least one new bookmark per import)
               bm(str(uuid.uuid4()), "Zz filler", "127.0.0.1")]}, open(sys.argv[1], "w"))
PY
  seed_run seed_import_file NEKOTERM_IMPORT_FILE="$OUT/export.json" NEKOTERM_DATA_DIR="$DATA"
}
seed_run seed_vault_bookmarks NEKOTERM_DATA_DIR="$DATA" NEKOTERM_SEED_PORT="$PORT_MODERN" NEKOTERM_SEED_PASSWORD="$PASSWORD"
import_bookmarks 127.0.0.1
# Built now, while HOME is still the real one: the retargeting import runs after HOME has moved.
REAL_HOME=$HOME

cat > "$OUT/ssh_config" <<CFG
Host *
  PreferredAuthentications password
  IdentityAgent none
  IdentitiesOnly yes
CFG
export NEKOTERM_SSH_CONFIG="$OUT/ssh_config" NEKOTERM_KNOWN_HOSTS="$OUT/known_hosts"
unset SSH_AUTH_SOCK PASSWORD_STORE_DIR
for _ in $(seq 25); do ssh-keyscan -p "$PORT_MODERN" 127.0.0.1 2>/dev/null | grep -v '^#' > "$OUT/known_hosts"; [ -s "$OUT/known_hosts" ] && break; sleep 0.2; done
sed -n 's/^\[127\.0\.0\.1\]/[localhost]/p' "$OUT/known_hosts" > "$OUT/known_hosts.localhost"   # the retargeted name
cat "$OUT/known_hosts.localhost" >> "$OUT/known_hosts"
export PYTHONUSERBASE="${PYTHONUSERBASE:-$HOME/.local}"
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
export HOME="$OUT/home"; mkdir -p "$HOME/.password-store/e2e" "$OUT/bin"; printf 'PS1="\\$ "\nunset HISTFILE\n' > "$HOME/.bashrc"
# The app wants <store>/<entry>.gpg to be a file; the stand-in "decrypts" good.gpg by printing it.
for e in good slow fail wrong; do : > "$HOME/.password-store/e2e/$e.gpg"; done
printf '%s' "$PASSWORD" > "$HOME/.password-store/e2e/good.gpg"
cat > "$OUT/bin/pass" <<'SH'
#!/bin/bash
# Stand-in for `pass show -- ENTRY`: logs every call (time, pid, arguments), answers by entry name.
echo "$(date +%s.%N) pid=$$ args=$*" >> "$PASS_LOG"
case "${3:-}" in
  e2e/good) cat "$PASSWORD_STORE_DIR/e2e/good.gpg"; echo ;;
  e2e/wrong) echo "not-the-password" ;;
  e2e/fail) echo "gpg: decryption failed: No secret key" >&2; exit 2 ;;
  e2e/slow) sleep 600 & echo "child=$!" >> "$PASS_LOG"; wait ;;
  *) echo "Error: not in the password store." >&2; exit 1 ;;
esac
SH
chmod +x "$OUT/bin/pass"
export PASS_LOG PATH="$OUT/bin:$PATH"

# --- 9 (watching): the arguments of every process started under this script, every few ms. The
# password is read from a file, and xinput.py is left out (this script types the password with it).
printf '%s\n' "$PASSWORD" > "$OUT/password.pat"
cat > "$OUT/sampler.py" <<'PY'
import os, sys, time
root, pat, out = int(sys.argv[1]), open(sys.argv[2], "rb").read().strip(), sys.argv[3]
seen = set()
def ppid(p):
    return int(open("/proc/%d/stat" % p, "rb").read().rsplit(b")", 1)[1].split()[1])
def mine(p):
    while p > 1:
        if p == root:
            return True
        p = ppid(p)
    return False
while True:
    for d in os.listdir("/proc"):
        if not d.isdigit() or int(d) == os.getpid():
            continue
        try:
            args = open("/proc/%s/cmdline" % d, "rb").read()
            kind = None
            if pat in args and b"scripts/xinput.py" not in args:
                kind = "canary" if b"e2e-canary" in args else "LEAK"
            elif b"/bin/pass\0show\0" in args:
                kind = "standin"
            if kind and (d, kind) not in seen and mine(int(d)):
                seen.add((d, kind))
                open(out, "a").write("%s pid=%s\n" % (kind, d))
        except (OSError, ValueError, IndexError):
            pass
    time.sleep(0.005)
PY
: > "$OUT/argv.log"
python3 -I "$OUT/sampler.py" $$ "$OUT/password.pat" "$OUT/argv.log" & SAMPLER=$!

# --- helpers
click() { $XI click $((WX + $1)) $((WY + $2)) ${3:-}; sleep 0.3; }
calls() { local n; n=$(grep -c ' args=' "$PASS_LOG"); echo "${n:-0}"; }
last_call() { grep ' args=' "$PASS_LOG" | tail -1 | sed 's/.* args=//'; }
logins() { local n; n=$(docker exec "$BASTION_CONTAINER" sh -c "grep -c '$1 password' /tmp/sshd_2201.conf.log 2>/dev/null || true" | tr -d '\r\n'); echo "${n:-0}"; }
accepted() { logins Accepted; }
failed() { logins Failed; }
dbq() { python3 -I -c 'import sqlite3,sys; r=sqlite3.connect("file:"+sys.argv[1]+"?mode=ro",uri=True).execute(sys.argv[2]).fetchone(); print(r[0] if r else "")' "$DATA/nekoterm.db" "$1"; }
until_true() { for _ in $(seq $(( ${2:-15} * 10 ))); do eval "$1" && return 0; sleep 0.1; done; return 1; }
# Counters of app events: `mark` before the action, `came WHAT` waits for a new one.
CONNECTED="E2E_EVENT ssh_state=connected" PROMPT="E2E_EVENT ssh_prompt kind=password" QUESTION="E2E_EVENT modals n=1"
mark() { c0=$(log_count "$CONNECTED"); p0=$(log_count "$PROMPT"); q0=$(log_count "$QUESTION"); n0=$(calls); a0=$(accepted); f0=$(failed); }
came() { local prev; case "$1" in "$CONNECTED") prev=$c0 ;; "$PROMPT") prev=$p0 ;; *) prev=$q0 ;; esac; wait_log_gt "$1" "$prev" "${2:-20}"; }
new() { [ "$(log_count "$1")" -gt "$2" ]; }
modals_now() { grep -a "E2E_EVENT modals n=" "$OUT/app.log" | tail -1 | sed 's/.*n=//'; }
modals_are() { until_true "[ \"\$(modals_now)\" = $1 ]" 10; }
# The question ignores Tab for 1.5 s after it opened; Cancel has the keyboard.
allow() { sleep 1.7; key Tab 0.3; key Return 0.1; }
restart() { stop_app; start_app; }
open_bm() { pick "$1" 0.2; }
# Pixels of the amber the app writes a lookup's reason in, inside the password card.
amber() { python3 -c 'import sys
from PIL import Image
im = Image.open(sys.argv[1]).convert("RGB").crop((340, 250, 970, 450))
print(sum(1 for y in range(im.height) for x in range(im.width) if all(abs(a-b) <= 14 for a, b in zip(im.getpixel((x, y)), (229, 196, 112)))))' "$OUT/$1.png"; }
# Pixels that are not terminal background where the "save this password?" bar has its question (bottom left
# of the tab; the "Shared" chip of a shared connection sits bottom right).
bar() { python3 -c 'import sys
from PIL import Image
im = Image.open(sys.argv[1]).convert("RGB").crop((305, 595, 600, 635))
print(sum(1 for y in range(im.height) for x in range(im.width) if max(abs(a-b) for a, b in zip(im.getpixel((x, y)), (30, 30, 30))) > 12))' "$OUT/$1.png"; }
# The Password managers window (through the settings search), scrolled to its last section, pass.
open_managers() {
  mark; key ctrl+comma 0.2; modals_are 1; sleep 0.5
  $XI type "password managers"; sleep 0.5; key Return 0.8
  click 350 492; modals_are 2; sleep 0.8
  $XI move $((WX + 500)) $((WY + 350)); $XI wheel down 30; sleep 0.8
}
checkbox_on() { python3 -c 'import sys
from PIL import Image
im = Image.open(sys.argv[1]).convert("RGB").crop((201, 451, 216, 466))
sys.exit(0 if sum(1 for y in range(15) for x in range(15) if (lambda p: p[2] > 150 and p[2] - p[0] > 90)(im.getpixel((x, y)))) > 60 else 1)' "$OUT/$1.png"; }
# edit_to_entry BOOKMARK ENTRY: in the editor, "From a password manager..." (pass), entry, Enter to save.
# The vault is locked here, so the editor shows no "Remove the saved one" box (it would be one more stop).
edit_to_entry() {
  key ctrl+shift+l 0.4; $XI type "$1"; sleep 0.6; key Down 0.3
  click 60 85 3; key Down 0.2; key Down 0.2; key Return 0.2   # context menu: Edit...
  modals_are 1; sleep 1.2
  for _ in $(seq 7); do key Tab 0.1; done      # the button under the password field
  key Return 0.6                                              # the keyboard is now in "Entry"
  $XI type "$2"; sleep 0.4
}
saved_ref() { dbq "select data from bookmarks where title='$1'" | grep -qF "[\"password\",\"pass://$2\"]"; }

# --- 1. switching pass on
start_app
check "1: pass is not switched on in a new profile" '[ -z "$(dbq "select value from settings where key=\"ui.ext_secrets\"")" ]'
open_managers
shot_png s01-managers-off
check "1: the box is not ticked before" '! checkbox_on s01-managers-off'
click 208 458
shot s02-managers-pass-ticked
click 775 588
modals_are 1
check "1: Save stored pass as switched on" 'until_true "dbq \"select value from settings where key=\\\"ui.ext_secrets\\\"\" | grep -qF \"pass\\\\\\\":{\\\\\\\"enabled\\\\\\\":true\""'
restart
open_managers
shot_png s03-managers-after-restart
check "1: after a restart the box is still ticked" 'checkbox_on s03-managers-after-restart'
key Escape 0.5; key Escape 0.5
modals_are 0

# --- 2. the imported bookmark asks first
mark
open_bm Imported
came "$QUESTION"; sleep 0.8
shot s04-question
check "2: the imported bookmark asks before it connects" 'new "$QUESTION" $q0'
check "2: nothing was looked up while it asks" '[ "$(calls)" = "$n0" ]'
key Return 0.2                                               # Cancel
modals_are 0; sleep 1.5
shot s05-cancelled
check "2: Cancel: the stand-in was not called" '[ "$(calls)" = 0 ]'
check "2: Cancel: no connection and no login" '[ "$(conns "$PORT_MODERN")" = 0 ] && [ "$(accepted)" = "$a0" ] && [ "$(failed)" = "$f0" ]'
mark
open_bm Imported
came "$QUESTION"
check "2: after Cancel it asks again" 'new "$QUESTION" $q0'
allow
came "$CONNECTED"; sleep 0.4
shot s06-connected
check "2: Allow and connect looked the password up once (pass show -- e2e/good)" '[ "$(calls)" = $((n0 + 1)) ] && [ "$(last_call)" = "show -- e2e/good" ]'
check "2: and logged in to the fixture with it" '[ "$(accepted)" = $((a0 + 1)) ] && [ "$(failed)" = "$f0" ]'

# --- 5. a split of the connected pane shares the connection
T=/tmp/extpw-$$
$XI type "tty > $T-1"; key Return 0.5
mark
key ctrl+shift+d 0.2
came "$CONNECTED"; sleep 1.0
$XI type "tty > $T-2"; key Return 1.0
shot s07-split
tty_of() { docker exec "$BASTION_CONTAINER" cat "$1" 2>/dev/null; }
check "5: the split opened a second shell on the server" 'until_true "[ -n \"\$(tty_of $T-2)\" ]" 5 && [ "$(tty_of $T-1)" != "$(tty_of $T-2)" ]'
check "5: with no further lookup" '[ "$(calls)" = "$n0" ]'
check "5: and no further login (shared connection)" '[ "$(accepted)" = "$a0" ]'

# --- 2 (continued). the next connection does not ask
restart
mark
open_bm Imported
came "$CONNECTED"; sleep 0.4
shot s08-second-connection
check "2: a second connection does not ask" '! new "$QUESTION" $q0'
check "2: it looks the password up again and logs in" '[ "$(calls)" = $((n0 + 1)) ] && [ "$(accepted)" = $((a0 + 1)) ]'

# --- 3. retargeted outside the editor
stop_app
HOME=$REAL_HOME; import_bookmarks localhost; HOME="$OUT/home"
start_app
mark
open_bm Imported
came "$QUESTION"; sleep 1.5
shot s09-retargeted-asks-again
check "3: after the host changed outside the editor it asks again" 'new "$QUESTION" $q0'
check "3: with no lookup and no login before the answer" '[ "$(calls)" = "$n0" ] && [ "$(accepted)" = "$a0" ] && [ "$(failed)" = "$f0" ]'
allow
came "$CONNECTED"; sleep 0.5
check "3: allowed, it looks up and logs in" '[ "$(calls)" = $((n0 + 1)) ] && [ "$(accepted)" = $((a0 + 1)) ]'

# --- 4. a reference saved in the editor
edit_to_entry Alpha e2e/good
shot s10-editor-reference
mark
key Return 0.2
modals_are 0; sleep 0.8
check "4: the editor saved the reference" 'saved_ref Alpha e2e/good'
check "4: saving looked nothing up" '[ "$(calls)" = "$n0" ]'
mark
key Return 0.2                                               # connect the selected row
came "$CONNECTED"; sleep 0.5
shot s11-editor-saved-connects
check "4: it connects without the question" '! new "$QUESTION" $q0'
check "4: with the looked-up password" '[ "$(calls)" = $((n0 + 1)) ] && [ "$(accepted)" = $((a0 + 1)) ]'

# --- 6. a failing lookup; Bravo also has a password saved in NekoTerm
restart
edit_to_entry Bravo e2e/fail
key Return 0.2
modals_are 0; sleep 0.8
check "6: Bravo has a saved password and now names a failing entry" 'saved_ref Bravo e2e/fail && [ -n "$(dbq "select owner from vault_secrets where owner=(select id from bookmarks where title=\"Bravo\")")" ]'
restart
mark
open_bm Bravo
came "$PROMPT"; sleep 0.8
shot_png s12-lookup-failed
check "6: the failed lookup ends in the password question" 'new "$PROMPT" $p0 && [ "$(calls)" = $((n0 + 1)) ] && [ "$(last_call)" = "show -- e2e/fail" ]'
check "6: the question shows a reason line ($(amber s12-lookup-failed) amber pixels)" '[ "$(amber s12-lookup-failed)" -gt 100 ]'
check "6: the saved password was not sent: no login, accepted or refused, before typing" '[ "$(accepted)" = "$a0" ] && [ "$(failed)" = "$f0" ]'
$XI type "$PASSWORD"; key Return 0.1
came "$CONNECTED"; sleep 1.0
shot_png s13-typed-after-failure
check "6: the typed password logs in" '[ "$(accepted)" = $((a0 + 1)) ]'
check "6: no offer to save it ($(bar s13-typed-after-failure) pixels in the bar strip)" '[ "$(bar s13-typed-after-failure)" -lt 200 ]'

# --- control for the two pixel checks: a bookmark with no reference has no reason line, and IS offered a save
restart
mark
open_bm Typed
came "$PROMPT"; sleep 1.0
shot_png s14-control-plain-prompt
check "control: an ordinary password question has no reason line ($(amber s14-control-plain-prompt) amber pixels)" '[ "$(amber s14-control-plain-prompt)" -le 100 ]'
$XI type "$PASSWORD"; key Return 0.1
came "$CONNECTED"; sleep 1.0
shot_png s15-control-save-offer
check "control: without a reference the save offer does show ($(bar s15-control-save-offer) pixels)" '[ "$(bar s15-control-save-offer)" -ge 200 ]'

# --- 8. a wrong looked-up password
mark
open_bm Mistaken
came "$QUESTION"; allow
came "$PROMPT"; sleep 0.8
shot_png s16-refused
check "8: the refused password leads to the password question" 'new "$PROMPT" $p0 && [ "$(last_call)" = "show -- e2e/wrong" ]'
check "8: it was sent once and refused" '[ "$(failed)" = $((f0 + 1)) ] && [ "$(accepted)" = "$a0" ]'
check "8: the question shows a reason line ($(amber s16-refused) amber pixels)" '[ "$(amber s16-refused)" -gt 100 ]'
$XI type "$PASSWORD"; key Return 0.1
came "$CONNECTED"; sleep 1.0
shot_png s17-refused-then-typed
check "8: the typed password logs in" '[ "$(accepted)" = $((a0 + 1)) ]'
check "8: no offer to save ($(bar s17-refused-then-typed) pixels in the bar strip)" '[ "$(bar s17-refused-then-typed)" -lt 200 ]'

# --- 7. a slow lookup, ended by closing the tab
mark
open_bm Sluggish
came "$QUESTION"; allow
until_true 'grep -q "^child=" "$PASS_LOG"' 15
STANDIN=$(grep 'args=show -- e2e/slow' "$PASS_LOG" | tail -1 | sed 's/.*pid=\([0-9]*\).*/\1/')
CHILD=$(grep '^child=' "$PASS_LOG" | tail -1 | cut -d= -f2)
STARTED=$(grep 'args=show -- e2e/slow' "$PASS_LOG" | tail -1 | cut -d' ' -f1)
sleep 1.0
shot s18-waiting-for-pass
check "7: while waiting, the stand-in and its child run" 'running "${STANDIN:-x}" && running "${CHILD:-x}"'
key ctrl+shift+w 0.2
until_true '! running "${STANDIN:-x}" && ! running "${CHILD:-x}"' 5
AFTER=$(awk -v a="$STARTED" -v b="$(date +%s.%N)" 'BEGIN{printf "%.1f", b - a}')
sleep 0.5
shot s19-tab-closed
check "7: closing the tab ended the stand-in" '[ -n "$STANDIN" ] && ! running "$STANDIN"'
check "7: and its child process" '[ -n "$CHILD" ] && ! running "$CHILD"'
check "7: by the close, not by the time-out (gone ${AFTER} s after the call)" '! running "${STANDIN:-x}" && awk -v a="$AFTER" "BEGIN{exit !(a < 12)}"'
check "7: the app is still running" alive

# --- 9. where the password is not
stop_app
bash -c 'sleep 1; :' e2e-canary "$PASSWORD" & CANARY=$!
until_true 'grep -q "^canary " "$OUT/argv.log"' 5
wait "$CANARY"
check "9: the argument watcher does see a password in arguments (canary) and saw the stand-in run" 'grep -q "^canary " "$OUT/argv.log" && grep -q "^standin " "$OUT/argv.log"'
check "9: no process had the password in its arguments" '! grep -q "^LEAK" "$OUT/argv.log"'
check "9: the stand-in was never given it as an argument" '! grep -aqF -f "$OUT/password.pat" "$PASS_LOG"'
check "9: the app's log does not contain it" '[ -s "$OUT/app.log" ] && ! grep -aqF -f "$OUT/password.pat" "$OUT/app.log"'
check "9: no file of the data folder contains it" '[ -s "$DATA/nekoterm.db" ] && ! grep -raqF -f "$OUT/password.pat" "$DATA"'
docker exec "$BASTION_CONTAINER" sh -c "rm -f $T-1 $T-2" >/dev/null 2>&1

echo "external passwords e2e: $([ $FAIL = 0 ] && echo PASSED || echo FAILED); screenshots in $OUT"
exit $FAIL
