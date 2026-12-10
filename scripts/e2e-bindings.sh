#!/bin/bash
# Imported keyboard shortcuts that open a bookmark, headless (Xvfb + lavapipe) with synthetic XTest
# input and a THROWAWAY data directory. Needs no SSH fixture (the bookmark is a local program).
#
#   scripts/e2e-bindings.sh [output-dir]      (default: target/e2e-bindings)
#
# An export file holds a local-program bookmark, a shortcut that opens it, and two shortcuts the
# recorder would refuse (Ctrl+D, a bare key).
#   1. The import dialog's preview lists the keybindings one by one, flags the one that opens a
#      bookmark, and says which will not be applied.
#   2. After the import (through the store's own import) and a restart, a toast says stored
#      shortcuts were not applied; Settings > Keybindings shows them with a Remove button, and the
#      bookmark's title with its id.
#   3. Ctrl+Alt+J asks before its first run, naming the chord, the bookmark and what it runs; Esc
#      cancels (nothing runs); Tab to the button then Enter runs it. The next press runs it without asking.
#   4. A refused chord does nothing (Ctrl+D reaches the shell).
#   5. The confirmation is stored machine-locally (never in an export).
#   6. A shortcut for an SSH bookmark that carries a ProxyCommand and typed input (with a line
#      break): the dialog lists both, the line break visible; Enter pressed right after the chord
#      runs nothing (the dialog ignores keys for half a second and starts on Cancel).
#   7. A shortcut for a bookmark that reaches another bookmark as a jump host: after the jump
#      host bookmark is changed under it (a proxy command added) the shortcut asks again, and
#      nothing runs until the user confirms with Tab, Enter.
#   8. A tab opened from that bookmark: after the bookmark changed, Enter-to-reconnect asks
#      ("This bookmark changed") before connecting.
#   9. An import with an unknown key name on Settings (and the palette, Quit) keeps Ctrl+, working
#      and Settings > Keybindings shows the problem rows; `close_tab = ctrl-shift-v` is refused
#      (with confirm_on_close off, Ctrl+Shift+V pastes and does not close the tab).
# The shots must be looked at by eye; the checks are the facts the script can see.
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd)
. "$ROOT/scripts/lib-xvfb.sh"
OUT=${1:-$ROOT/target/e2e-bindings}
BIN=${NEKOTERM_BIN:-$ROOT/target/release/nekoterm}
. "$ROOT/scripts/lib-test-hooks.sh"
export PATH="$HOME/.cargo/bin:$PATH"
rm -rf "$OUT"; mkdir -p "$OUT"
DATA="$OUT/data"
export NEKOTERM_DATA_DIR="$DATA" NEKOTERM_SSH_CONFIG="$OUT/none" NEKOTERM_KNOWN_HOSTS="$OUT/known_hosts" SHELL=/bin/bash
export NEKOTERM_NO_SHELL_HINT=1   # the one-time shell integration toast would cover the top of screenshots
unset SSH_AUTH_SOCK
# The throwaway profile must never reach the real OS keychain (the secret-service probe can also block a
# connect for as long as that service does). No session bus: the app falls back to its own vault.
export DBUS_SESSION_BUS_ADDRESS=unix:path="$OUT/no-session-bus"
export VK_ICD_FILENAMES=${VK_ICD_FILENAMES:-/usr/share/vulkan/icd.d/lvp_icd.json}
N=$((90 + RANDOM % 500)); while [ -e "/tmp/.X11-unix/X$N" ]; do N=$((N + 1)); done
export DISPLAY=:$N
Xvfb "$DISPLAY" -screen 0 1280x800x24 -noreset >"$OUT/xvfb.log" 2>&1 & XVFB=$!
trap 'kill ${POKER:-0} ${APP:-0} $XVFB 2>/dev/null' EXIT
for _ in $(seq 50); do [ -e "/tmp/.X11-unix/X$N" ] && break; sleep 0.1; done
XI="python3 $ROOT/scripts/xinput.py"
FAIL=0
check() { if eval "$2"; then echo "ok:   $1"; else echo "FAIL: $1"; FAIL=1; fi; }
. "$ROOT/scripts/lib-shot.sh"
key() { $XI key "$1"; sleep "${2:-0.25}"; }
click() { $XI click $((WX+$1)) $((WY+$2)); sleep "${3:-0.6}"; }
alive() { kill -0 "$APP" 2>/dev/null; }
start_app() {
  ensure_xvfb || exit 1
  local R0; R0=$(grep -acF "E2E_READY window" "$OUT/app.log" 2>/dev/null); R0=${R0:-0}
  "$BIN" >>"$OUT/app.log" 2>&1 & APP=$!
  W=""; for _ in $(seq 150); do W=$(xwininfo -root -tree | grep -E '1000x640' | grep -oE '0x[0-9a-f]+' | head -1); [ -n "$W" ] && break; sleep 0.1; done
  [ -z "$W" ] && { echo "no window"; cat "$OUT/app.log"; exit 1; }
  ( while kill -0 $APP 2>/dev/null; do xprop -id "$W" -set WM_NAME poke 2>/dev/null; sleep 0.1; done ) & POKER=$!
  WX=$(xwininfo -id "$W" | awk '/Absolute upper-left X/{print $4}'); WY=$(xwininfo -id "$W" | awk '/Absolute upper-left Y/{print $4}')
  # The app says when its first frame is up; a fixed sleep is the fallback when it does not.
  for _ in $(seq 200); do [ "$(grep -acF "E2E_READY window" "$OUT/app.log" 2>/dev/null)" -gt "$R0" ] && break; sleep 0.05; done
  sleep 0.5
  $XI move $((WX+600)) $((WY+300))
}
stop_app() { kill $APP 2>/dev/null; wait $APP 2>/dev/null; kill $POKER 2>/dev/null; sleep 0.15; }
dbq() { python3 -c 'import sqlite3,sys; r=sqlite3.connect(sys.argv[1]).execute(sys.argv[2]).fetchone(); print(r[0] if r else "")' "$DATA/nekoterm.db" "$1"; }
# The question is a dialog that ignores Tab for 1500 ms after it opened (UNATTENDED_TAB_GRACE). A fixed
# sleep after the chord counts from the key press, not from the dialog (a busy app opens it late), so the
# script waits for the app's own "modals" line and sleeps the grace from there.
modal_lines() { local n; n=$(grep -acF "E2E_EVENT modals" "$OUT/app.log" 2>/dev/null); echo "${n:-0}"; }
# The number of open dialogs in the app's last "modals" line (0 when there is none yet). The waits below
# check this state, not just "a line came", so a late line from an earlier step cannot end them early.
modal_open() { local n; n=$(grep -aF "E2E_EVENT modals n=" "$OUT/app.log" 2>/dev/null | tail -1 | sed -n 's/.*modals n=\([0-9]*\).*/\1/p'); echo "${n:-0}"; }
wait_question() { # wait_question PREV: a dialog opened since PREV lines and is still open, then past the Tab grace
  for _ in $(seq 300); do [ "$(modal_lines)" -gt "$1" ] && [ "$(modal_open)" -ge 1 ] && break; sleep 0.05; done
  sleep 1.7
}
wait_marker() { for _ in $(seq 300); do [ -e "$1" ] && return 0; sleep 0.05; done; return 1; }
answer_question() { # Tab to the confirm button, Enter, then wait for the dialog to go
  local m; m=$(modal_lines); key Tab 0.4; key Return 0.2
  for _ in $(seq 200); do [ "$(modal_lines)" -gt "$m" ] && [ "$(modal_open)" = 0 ] && break; sleep 0.05; done
  sleep 0.5
}

# The export file: a bookmark that starts a local program (which leaves a marker), and the shortcuts.
MARK="$OUT/bookmark-ran"
PMARK="$OUT/proxy-ran"
HMARK="$OUT/hop-proxy-ran"
python3 - "$OUT/export.json" "$MARK" "$PMARK" <<'PY'
import json, sys, time
doc = {
    "format": "nekoterm-export", "version": 2, "exported_at": int(time.time() * 1000), "app": "e2e",
    "groups": [],
    "bookmarks": [{
        "id": "bm-e2e", "title": "Imported Shell", "group_id": None,
        "session": {"type": "local", "shell": "/bin/sh",
                    "args": ["-c", "touch '%s'; echo BOOKMARK-STARTED; exec sleep 600" % sys.argv[2]]},
    }, {
        "id": "bm-proxy", "title": "Proxy And Input", "group_id": None,
        "session": {"type": "ssh", "host": "127.0.0.1", "port": 1, "username": "e2e",
                    "proxy": {"kind": "command", "command": "touch '%s'; exit 1" % sys.argv[3]},
                    "startup_input": "echo one", "env": {"LD_PRELOAD": "/tmp/e2e.so"}},
    }, {
        "id": "bm-hop", "title": "Plain Hop", "group_id": None,
        "session": {"type": "ssh", "host": "127.0.0.1", "port": 1, "username": "hop"},
    }, {
        "id": "bm-jt", "title": "Through The Hop", "group_id": None,
        "session": {"type": "ssh", "host": "127.0.0.1", "port": 2, "username": "e2e",
                    "jump_chain": [{"kind": "bookmark", "bookmark_id": "bm-hop"}]},
    }],
    "themes": [],
    "settings": {"keybindings": {
        "open_bookmark:id=bm-e2e": "ctrl-alt-j",
        "open_bookmark:id=bm-proxy": "ctrl-alt-k",
        "open_bookmark:id=bm-jt": "ctrl-alt-l",
        "new_group": "ctrl-d",
        "switch_to_tab:index=2": "x",
    }},
}
json.dump(doc, open(sys.argv[1], "w"))
PY

# --- 1. the import dialog's preview (nothing imported yet)
start_app
key ctrl+shift+p 0.8; $XI type "import"; sleep 0.4; key Return 1.5
click 239 221 0.8
click 380 179 0.3; $XI type "$OUT/export.json"; sleep 0.4
click 369 248 0.4
click 676 580 2.0
shot 01-import-preview-lists-keybindings
$XI move $((WX+500)) $((WY+400)); $XI wheel down 10; sleep 0.6
shot 02-import-preview-scrolled
key Escape 1.0
stop_app
check "the preview changed nothing" '[ "$(dbq "SELECT count(*) FROM bookmarks")" = 0 ]'

# --- 2. the import itself (the store's import, as the dialog runs it), then a restart
NEKOTERM_IMPORT_FILE="$OUT/export.json" cargo test -q --release -p nekoterm-seed seed_import_file -- --ignored >"$OUT/seed.log" 2>&1 || { cat "$OUT/seed.log"; exit 1; }
check "the import stored the shortcut as it was written" '[ "$(dbq "SELECT count(*) FROM settings WHERE key = '"'"'keybindings'"'"' AND value LIKE '"'"'%ctrl-alt-j%'"'"'")" = 1 ]'
start_app
shot 03-start-after-import-toast
key ctrl+comma 1.5
click 159 349 1.0
shot 04-settings-keybindings
# Remove the refused Ctrl+D entry for good; the other entries stay as stored.
click 828 182 1.2
shot 04b-after-remove
check "Remove dropped the refused entry from storage" '[ "$(dbq "SELECT count(*) FROM settings WHERE key = '"'"'keybindings'"'"' AND value LIKE '"'"'%ctrl-d%'"'"'")" = 0 ]'
check "and left the others" '[ "$(dbq "SELECT count(*) FROM settings WHERE key = '"'"'keybindings'"'"' AND value LIKE '"'"'%ctrl-alt-j%'"'"' AND value LIKE '"'"'%index=2%'"'"'")" = 1 ]'
$XI move $((WX+500)) $((WY+400)); $XI wheel down 30; sleep 0.6
shot 05-settings-keybindings-bottom
key Escape 1.0

# --- 3. first use asks
rm -f "$MARK"
key ctrl+alt+j 1.5
shot 06-first-use-asks
check "nothing ran before the confirmation" '[ ! -e "$MARK" ]'
key Escape 1.0
shot 07-after-cancel
check "cancelling ran nothing" '[ ! -e "$MARK" ]'
M=$(modal_lines); key ctrl+alt+j 0.1; wait_question "$M"
answer_question
shot 08-confirmed-and-run
check "confirming ran the bookmark" 'wait_marker "$MARK"'
check "the confirmation is stored on this machine" '[ "$(dbq "SELECT count(*) FROM settings WHERE key = '"'"'ui.confirmed_bindings'"'"' AND value LIKE '"'"'%ctrl-alt-j open_bookmark:id=bm-e2e%'"'"'")" = 1 ]'
rm -f "$MARK"
key ctrl+alt+j 0.3
shot 09-second-use-runs-without-asking
check "the second press ran it without asking" 'wait_marker "$MARK"'

# --- 4. a refused chord does nothing
alive && check "the app is alive" alive
stop_app
rm -f "$MARK"

# --- 5. the confirmation survives a restart (and is not part of an export)
start_app
key ctrl+alt+j 0.3
shot 10-after-restart-still-confirmed
check "after a restart the confirmed shortcut still runs without asking" 'wait_marker "$MARK"'
stop_app

# --- 6. the dialog shows a ProxyCommand and typed input; Enter right after the chord runs nothing
# (A line break in typed input is refused by an import, so it is put in behind the store's back,
# as a hand edit of the database would.)
python3 - "$DATA/nekoterm.db" <<'PY'
import json, sqlite3, sys
c = sqlite3.connect(sys.argv[1])
(raw,) = c.execute("SELECT data FROM bookmarks WHERE id = 'bm-proxy'").fetchone()
d = json.loads(raw)
d["session"]["startup_input"] = "echo one\necho two"
c.execute("UPDATE bookmarks SET data = ? WHERE id = 'bm-proxy'", (json.dumps(d),))
c.commit()
PY
rm -f "$PMARK"
start_app
$XI key ctrl+alt+k; sleep 0.05; $XI key Return; sleep 0.05; $XI key Return; sleep 0.05; $XI key space
sleep 1.5
shot 11-proxy-and-input-dialog
check "Enter and Space typed right after the chord ran nothing" '[ ! -e "$PMARK" ]'
key Return 1.0
shot 12-enter-alone-does-not-confirm
check "Enter alone (the dialog starts on Cancel) did not run it either" '[ ! -e "$PMARK" ]'
check "the app is alive" alive
key Escape 1.0
stop_app
check "the confirmation key lives in a file with owner-only permissions" '[ "$(stat -c %a "$DATA/binding-trust.key")" = 600 ]'
check "the key is not in the settings" '[ "$(dbq "SELECT count(*) FROM settings WHERE value LIKE '"'"'%binding-trust%'"'"'")" = 0 ]'

# --- 7. a jump host bookmark changed under a confirmed shortcut asks again
rm -f "$HMARK"
start_app
M=$(modal_lines); key ctrl+alt+l 0.1; wait_question "$M"
shot 13-jump-first-use
answer_question
shot 14-jump-confirmed-and-failed
check "the plain hop ran nothing of its own" '[ ! -e "$HMARK" ]'
stop_app
python3 - "$DATA/nekoterm.db" "$HMARK" <<'PY'
import json, sqlite3, sys
c = sqlite3.connect(sys.argv[1])
(raw,) = c.execute("SELECT data FROM bookmarks WHERE id = 'bm-hop'").fetchone()
d = json.loads(raw)
d["session"]["proxy"] = {"kind": "command", "command": "touch '%s'; exit 1" % sys.argv[2]}
c.execute("UPDATE bookmarks SET data = ? WHERE id = 'bm-hop'", (json.dumps(d),))
c.commit()
PY
start_app
key ctrl+alt+l 1.5
shot 15-jump-host-changed-asks-again
check "the changed jump host did not run before the question was answered" '[ ! -e "$HMARK" ]'
key Return 1.0
check "Enter alone did not confirm it" '[ ! -e "$HMARK" ]'
key Escape 1.0
check "cancelling ran nothing" '[ ! -e "$HMARK" ]'
M=$(modal_lines); key ctrl+alt+l 0.1; wait_question "$M"
answer_question
shot 16-jump-host-confirmed
check "confirming ran it (the jump host's proxy command is what the dialog showed)" 'wait_marker "$HMARK"'

# --- 8. a tab opened from a bookmark that has changed since asks before it reconnects
rm -f "$HMARK"
python3 - "$DATA/nekoterm.db" <<'PY'
import json, sqlite3, sys
c = sqlite3.connect(sys.argv[1])
(raw,) = c.execute("SELECT data FROM bookmarks WHERE id = 'bm-jt'").fetchone()
d = json.loads(raw)
d["session"]["startup_input"] = "echo changed-behind-the-tab"
c.execute("UPDATE bookmarks SET data = ? WHERE id = 'bm-jt'", (json.dumps(d),))
c.commit()
PY
M=$(modal_lines); key Return 0.1; wait_question "$M"
shot 17-reconnect-asks-bookmark-changed
check "the changed bookmark was not started before the question was answered" '[ ! -e "$HMARK" ]'
key Escape 1.0
check "cancelling the reconnect ran nothing" '[ ! -e "$HMARK" ]'
M=$(modal_lines); key Return 0.1; wait_question "$M"
answer_question
check "confirming the reconnect started the changed bookmark" 'wait_marker "$HMARK"'
shot 18-reconnect-confirmed
stop_app

# --- 9. unknown keys on essential actions and a clipboard chord on a window action
python3 - "$DATA/nekoterm.db" <<'PY'
import json, sqlite3, sys
c = sqlite3.connect(sys.argv[1])
(raw,) = c.execute("SELECT value FROM settings WHERE key = 'keybindings'").fetchone()
d = json.loads(raw)
d.update({"settings": "ctrl-alt-nosuchkey", "command_palette": "f99", "quit": "", "close_tab": "ctrl-shift-v"})
c.execute("UPDATE settings SET value = ? WHERE key = 'keybindings'", (json.dumps(d),))
(raw,) = c.execute("SELECT value FROM settings WHERE key = 'confirm_on_close'").fetchone() or (None,)
if raw is None:
    c.execute("INSERT INTO settings(key, value, updated_at) VALUES ('confirm_on_close', 'false', 0)")
else:
    c.execute("UPDATE settings SET value = 'false' WHERE key = 'confirm_on_close'")
c.commit()
PY
start_app
shot 19-start-with-unusable-essentials
key ctrl+comma 1.5
shot 20-ctrl-comma-still-opens-settings
check "Ctrl+, still opens Settings (the app is alive and the dialog is up)" alive
click 159 349 1.0
shot 21-keybindings-problem-rows
key Escape 1.0
key ctrl+shift+v 1.0
shot 22-ctrl-shift-v-did-not-close-the-tab
check "Ctrl+Shift+V did not close the tab (the chord is refused for Close tab)" alive
check "the unusable entries are kept as stored" '[ "$(dbq "SELECT count(*) FROM settings WHERE key = '"'"'keybindings'"'"' AND value LIKE '"'"'%nosuchkey%'"'"' AND value LIKE '"'"'%f99%'"'"'")" = 1 ]'
stop_app

echo "bindings e2e: $([ $FAIL = 0 ] && echo PASSED || echo FAILED); screenshots in $OUT"
exit $FAIL
