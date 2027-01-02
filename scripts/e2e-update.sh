#!/bin/bash
# Update check, notice, details dialog and verified download, headless (Xvfb + lavapipe), against a local
# throwaway release server (scripts/update_server.py) and a throwaway signing key. No SSH fixture needed.
#
#   scripts/e2e-update.sh [output-dir]      (default: target/e2e-update)
#
# Uses a build with the cargo feature `update-test-hooks` (built into target/update-hooks, so the release
# binary other scripts use is not touched; set NEKOTERM_BIN to use another one). That build talks to the
# local server over plain http on loopback, trusts the throwaway key besides the built-in one, pretends to
# be Windows x64 so the Install path exists on Linux, and "runs" the installer by writing its path to a log.
#
#   A. the automatic check at start: exactly one request (User-Agent NekoTerm/<version>, no other header
#      but Host and Accept), the notice is announced, and nothing was downloaded.
#   B. Details (from the notice) shows the notes with control and bidi characters written out; Later
#      hides the notice and stores nothing.
#   C. the manual check (palette) opens Details at once; Skip stores the version.
#   D. a restart: the automatic check finds the skipped version and does not announce it; the manual check
#      still shows it.
#   E. Install with a bad signature (one byte changed after signing): a plain refusal, no file left in
#      `updates`, no installer started.
#   F. Install with the good file: verified; the quit question comes first (Cancel starts nothing); then
#      Install and close + Quit starts the installer (its path is logged), the app exits, and the file is
#      the signed one.
#   G. "Check for updates automatically" off: no request at all (the server sees none); the manual check
#      still works.
#   H. no published release (the lookup answers 404): "no newer version", not a failed check.
#   R. a symbolic link named `updates`: the link goes, what it points to survives.
#   I. the installer cannot be started: the failure is logged, the pending row is gone, the file is
#      dropped, the app closes by itself.
# Every check is a log line, a stored row, the server's request log or a file; screenshots are saved for the eye.
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=$(realpath -m "${1:-$ROOT/target/e2e-update}")
rm -rf "$OUT"; mkdir -p "$OUT"
export PATH="$HOME/.cargo/bin:$PATH"
export DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent
HOOKS_TARGET="$ROOT/target/update-hooks"
if [ -z "${NEKOTERM_BIN:-}" ]; then
  ( cd "$ROOT" && CARGO_TARGET_DIR="$HOOKS_TARGET" cargo build -q --release -p nekoterm --features update-test-hooks ) || { echo "build failed"; exit 1; }
  export NEKOTERM_BIN="$HOOKS_TARGET/release/nekoterm"
fi
. "$ROOT/scripts/lib-e2e.sh"

# --- the throwaway release server and its files
PORT=$(python3 -c "import socket; s=socket.socket(); s.bind(('127.0.0.1',0)); print(s.getsockname()[1])")
SRV="$OUT/srv"; mkdir -p "$SRV"
( cd "$ROOT" && CARGO_TARGET_DIR="$HOOKS_TARGET" NEKOTERM_UPDATE_FIXTURE_DIR="$SRV" NEKOTERM_UPDATE_FIXTURE_BASE="http://127.0.0.1:$PORT" cargo test -q --release -p nekoterm-core --features update-test-hooks --test update_fixture -- --ignored >"$OUT/fixture.log" 2>&1 ) || { cat "$OUT/fixture.log"; exit 1; }
[ -s "$SRV/api.json" ] && [ -s "$SRV/pub.txt" ] || { echo "FATAL: the fixture was not written"; exit 1; }
echo good > "$SRV/scenario"
python3 "$ROOT/scripts/update_server.py" "$PORT" "$SRV" >"$OUT/server.log" 2>&1 & SERVER=$!
cleanup_extra() { kill "$SERVER" 2>/dev/null; }
for _ in $(seq 50); do python3 -c "import socket; socket.create_connection(('127.0.0.1',$PORT),1)" 2>/dev/null && break; sleep 0.1; done
: > "$SRV/requests.log"

export NEKOTERM_UPDATE_TEST_BASE="http://127.0.0.1:$PORT" NEKOTERM_UPDATE_TEST_KEY="$(cat "$SRV/pub.txt")"
export NEKOTERM_UPDATE_TEST_TARGET=windows-x64 NEKOTERM_UPDATE_TEST_DELAY_MS=1000
export NEKOTERM_UPDATE_TEST_INSTALLER_LOG="$OUT/installer.log"
APP_VERSION=$(sed -n 's/^version *= *"\(.*\)"/\1/p' "$ROOT/crates/nekoterm/Cargo.toml" | head -1)
APP_VERSION_RE=$(printf '%s' "$APP_VERSION" | sed 's/\./\\./g')
# The update channel follows the build by default: a release candidate reads the release list,
# a final build reads releases/latest.
case "$APP_VERSION" in
  *-*) API='/repos/nekoguntai-castle/nekoterm/releases?per_page=10' ;;
  *) API=/repos/nekoguntai-castle/nekoterm/releases/latest ;;
esac
echo "app version $APP_VERSION, release lookup $API"
DL=/nekoguntai-castle/nekoterm/releases/download/v9.9.0/
LOG="$OUT/app.log"

api_requests() { grep -c "^$API " "$SRV/requests.log"; }
downloads() { grep -c "^$DL" "$SRV/requests.log"; }
count_log() { grep -ac -- "$1" "$LOG"; }
# Rows of the throwaway database (read-only; the running app has it open, WAL allows readers).
dbq() { python3 -I -c "import sqlite3,sys; c=sqlite3.connect('file:'+sys.argv[1]+'?mode=ro',uri=True); r=c.execute(sys.argv[2]).fetchone(); print('' if r is None else r[0])" "$DATA/nekoterm.db" "$1" 2>/dev/null; }
dbw() { python3 -I -c "import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); c.execute(sys.argv[2]); c.commit()" "$DATA/nekoterm.db" "$1"; }
palette_check() { key ctrl+shift+p 0.8; $XI type "check for updates"; sleep 0.5; key Return 1.5; }
click() { $XI click $((WX+$1)) $((WY+$2)); sleep "${3:-0.6}"; }

# --- A: the automatic check at start
start_app
wait_for "$LOG" "update: found 9.9.0" 15
shot a1-notice
check "A: exactly one request to the release lookup" '[ "$(api_requests)" = 1 ]'
check "A: nothing was downloaded (no click yet)" '[ "$(downloads)" = 0 ]'
check "A: the request carries User-Agent NekoTerm/$APP_VERSION and only Host, Accept and User-Agent" 'grep "^$API " "$SRV/requests.log" | grep -q "UA=NekoTerm/$APP_VERSION_RE HEADERS=accept,host,user-agent$"'
check "A: the newer version was announced" 'grep -aq "update: found 9.9.0 (announced: true" "$LOG"'
check "A: no details dialog yet" '[ "$(count_log "details opened")" = 0 ]'
check "A: no file in the updates folder" '[ -z "$(ls -A "$DATA/updates" 2>/dev/null)" ]'

# --- B: Details from the notice, then Later
click 204 49
shot b1-details
check "B: Details opened" '[ "$(count_log "details opened for 9.9.0")" = 1 ]'
check "B: the notes show control and bidi characters written out" 'grep -a "details opened" "$LOG" | grep -aF "\\u{1b}" | grep -aqF "\\u{202e}"'
check "B: the notes as shown hold no control or invisible character (counted by the app on what it draws)" 'grep -a "details opened" "$LOG" | grep -aq "notes_unsafe=0,"'
key Return 0.8
check "B: Later (the default button) was chosen" '[ "$(count_log "update: later")" = 1 ]'
check "B: Later stores nothing" '[ -z "$(dbq "SELECT value FROM settings WHERE key=\"update.skipped_version\"")" ]'
shot b2-after-later

# --- C: the manual check, then Skip
# The stored time of the last check is removed first, so a value found afterwards was written by THIS check.
dbw "DELETE FROM settings WHERE key='update.last_check'"
T0=$(date +%s)
palette_check
check "C: the manual check made a request" '[ "$(api_requests)" = 2 ]'
check "C: the manual check opened Details" '[ "$(count_log "details opened for 9.9.0")" = 2 ]'
shot c1-details
key Tab 0.3; key Return 0.8
check "C: Skip was logged" 'grep -aq "update: skipped 9.9.0" "$LOG"'
sleep 1
check "C: the skipped version is stored" '[ "$(dbq "SELECT value FROM settings WHERE key=\"update.skipped_version\"")" = "\"9.9.0\"" ]'
check "C: the manual check stored the time of the last check (the row was deleted before it)" 'LC=$(dbq "SELECT value FROM settings WHERE key=\"update.last_check\""); [ -n "$LC" ] && [ "$LC" -ge "$T0" ]'
stop_app

# --- D: restart; the automatic check does not announce the skipped version, the manual one shows it
dbw "DELETE FROM settings WHERE key='update.last_check'"
start_app
# A shell idle at its prompt is not asked about: give it something running, so the install in E and F
# asks its quit question.
$XI type "sleep 600"; key Return 0.5
# The stable channel finds the one release and does not announce it; the release-candidate channel
# leaves the skipped version out of the choice, so it finds nothing newer.
case "$APP_VERSION" in
  *-*) D_LINE="update: no newer version (only the skipped one)" ;;
  *) D_LINE="update: found 9.9.0 (announced: false" ;;
esac
wait_for "$LOG" "$D_LINE" 15
check "D: the automatic check ran again" '[ "$(api_requests)" = 3 ]'
check "D: the skipped version was not announced ($D_LINE)" 'grep -aqF "$D_LINE" "$LOG"'
check "D: no Details dialog opened by it" '[ "$(count_log "details opened")" = 2 ]'
shot d1-no-notice
palette_check
check "D: the manual check made a request" '[ "$(api_requests)" = 4 ]'
check "D: the manual check shows the skipped version" '[ "$(count_log "details opened for 9.9.0")" = 3 ]'
shot d2-manual-after-skip

# --- E: Install with a bad signature (a byte changed after signing)
echo bad > "$SRV/scenario"
FAIL_E0=$(count_log "update download failed")
key shift+Tab 0.3; key Return 0.2
wait_log_gt "update download failed" "$FAIL_E0" 15; sleep 1.0
shot e1-refused
check "E: the download was started by the click" 'grep -aq "update: download started" "$LOG"'
check "E: the file was refused" 'grep -aq "update download failed: .*refused" "$LOG"'
check "E: the refusal is in plain words" 'grep -a "update download failed" "$LOG" | grep -aq "The downloaded file was refused and deleted: the signature does not match the file"'
check "E: no file is left in the updates folder" '[ -z "$(ls -A "$DATA/updates" 2>/dev/null)" ]'
check "E: nothing was verified or started" '! grep -aq "installer verified" "$LOG" && [ ! -s "$OUT/installer.log" ]'

# --- F: the good file; the quit question comes first
echo good > "$SRV/scenario"
M2_F0=$(count_log "E2E_EVENT modals n=2")
key Return 0.2
wait_log_gt "E2E_EVENT modals n=2" "$M2_F0" 15; sleep 0.5
shot f1-quit-question
check "F: the installer was verified" 'grep -aq "update: installer verified" "$LOG"'
check "F: the quit question is asked before anything starts" '[ ! -s "$OUT/installer.log" ] && alive'
key Escape 0.6
check "F: Cancel on the question starts nothing and the app stays" '[ ! -s "$OUT/installer.log" ] && alive'
shot f2-ready
M2_F1=$(count_log "E2E_EVENT modals n=2")
key Return 0.2
wait_log_gt "E2E_EVENT modals n=2" "$M2_F1" 15; sleep 0.4
shot f3-quit-question-again
key Return 0.3   # the question starts on "Install and close"
for _ in $(seq 100); do ! alive && [ -s "$OUT/installer.log" ] && break; sleep 0.1; done
check "F: the installer was started after the question (its path is logged)" '[ -s "$OUT/installer.log" ] && grep -aq "update: installer started" "$LOG"'
INST=$(head -1 "$OUT/installer.log" 2>/dev/null)
check "F: the path is the signed file in the updates folder" '[ "$INST" = "$DATA/updates/NekoTerm-Setup-9.9.0-x64.exe" ] && cmp -s "$INST" "$SRV/good/NekoTerm-Setup-9.9.0-x64.exe"'
check "F: the app quit" '! alive'
APP=""
RESTORE="$DATA/update-restore.json"
check "F: the tabs were saved for the restart (file present, for version 9.9.0)" '[ -s "$RESTORE" ] && grep -q "\"version\":\"9.9.0\"" "$RESTORE" && grep -q "\"tabs\":\[{" "$RESTORE"'
check "F: they were saved before the installer started" 'S1=$(grep -an "update: saved 1 tab(s) for the restart into 9.9.0" "$LOG" | head -1 | cut -d: -f1); S2=$(grep -an "update: installer started" "$LOG" | head -1 | cut -d: -f1); [ -n "$S1" ] && [ -n "$S2" ] && [ "$S1" -lt "$S2" ]'
check "F: the file holds no password-like field" '! grep -qiE "password|passphrase|secret" "$RESTORE"'

# --- S: the restart after the update (simulated: the fake installer does not change the running version,
# so the file's version is set to the one running, as a real update would have made it)
python3 -I - "$RESTORE" "$APP_VERSION" <<'PY'
import json, sys, time
p, v = sys.argv[1], sys.argv[2]
d = json.load(open(p))
d["version"] = v
d["created"] = int(time.time())
json.dump(d, open(p, "w"))
PY
REOPEN0=$(count_log "update: reopening 1 tab(s) after the update")
start_app
wait_for "$LOG" "update: reopening 1 tab(s) after the update" 15
shot s1-whats-new
check "S: the saved tabs were used" '[ "$(count_log "update: reopening 1 tab(s) after the update")" = $((REOPEN0 + 1)) ]'
check "S: the file was deleted after use" '[ ! -e "$RESTORE" ]'
stop_app
# A second start finds nothing: it applies once.
start_app
sleep 1.2
check "S: a second start does not reopen anything" '[ "$(count_log "update: reopening 1 tab(s) after the update")" = $((REOPEN0 + 1)) ]'
stop_app
# A file older than a day is ignored and removed.
python3 -I - "$RESTORE" "$APP_VERSION" <<'PY'
import json, sys, time
p, v = sys.argv[1], sys.argv[2]
json.dump({"format": 1, "created": int(time.time()) - 90000, "version": v, "title": "", "notes": "old", "tabs": []}, open(p, "w"))
PY
start_app
wait_for "$LOG" "were ignored (Stale)" 15
check "S: a file older than a day was ignored" 'grep -aq "were ignored (Stale)" "$LOG"'
check "S: and removed" '[ ! -e "$RESTORE" ]'
# A file for another version is ignored and removed.
python3 -I - "$RESTORE" <<'PY'
import json, sys, time
json.dump({"format": 1, "created": int(time.time()), "version": "9.9.9", "title": "", "notes": "x", "tabs": []}, open(sys.argv[1], "w"))
PY
stop_app
start_app
wait_for "$LOG" "were ignored (OtherVersion)" 15
check "S: a file for another version was ignored" 'grep -aq "were ignored (OtherVersion)" "$LOG"'
check "S: and removed" '[ ! -e "$RESTORE" ]'
stop_app
APP=""

# --- G: the setting off: no request at all
BEFORE=$(api_requests)
AUTO_BEFORE=$(count_log "check started (automatic)")
dbw "INSERT OR REPLACE INTO settings(key,value,updated_at) VALUES('check_updates','false',0)"
dbw "DELETE FROM settings WHERE key='update.last_check'"
start_app
sleep 3.5
shot g1-setting-off
check "G: with the setting off the server saw no request" '[ "$(api_requests)" = "$BEFORE" ]'
check "G: no automatic check was started" '[ "$(count_log "check started (automatic)")" = "$AUTO_BEFORE" ]'
palette_check
check "G: the manual check still works" '[ "$(api_requests)" = $((BEFORE + 1)) ]'
stop_app
dbw "DELETE FROM settings WHERE key='check_updates'"

# --- H: no published release (the lookup answers 404): "up to date", not an error
echo norelease > "$SRV/scenario"
dbw "DELETE FROM settings WHERE key='update.skipped_version'"
BEFORE_H=$(api_requests)
NOREL=$(count_log "update: no newer version")
FAILS_H=$(count_log "update check failed")
start_app
palette_check
shot h1-no-release
check "H: the manual check made a request" '[ "$(api_requests)" -gt "$BEFORE_H" ]'
check "H: no published release (a 404 on releases/latest, an empty release list) is 'no newer version'" '[ "$(count_log "update: no newer version")" -gt "$NOREL" ]'
check "H: it is not logged as a failed check" '[ "$(count_log "update check failed")" = "$FAILS_H" ]'
stop_app
echo good > "$SRV/scenario"

# --- R: a symbolic link named `updates` is replaced, and what it points to is left alone
mkdir -p "$OUT/precious/sub"; echo keep > "$OUT/precious/keep.txt"; echo deep > "$OUT/precious/sub/deep.txt"
rm -rf "$DATA/updates"; ln -s "$OUT/precious" "$DATA/updates"
start_app
for _ in $(seq 50); do [ ! -L "$DATA/updates" ] && break; sleep 0.1; done
check "R: the link target kept its file and its sub-folder" '[ -f "$OUT/precious/keep.txt" ] && [ -f "$OUT/precious/sub/deep.txt" ]'
check "R: the link itself is gone (start-up clean-up removed the entry, not what it points to)" '[ ! -L "$DATA/updates" ]'
stop_app

# --- I: the installer cannot be started: no half state, the row is gone, the app closes
rm -rf "$DATA/updates"
INSTALLS=$(wc -l < "$OUT/installer.log" 2>/dev/null || echo 0)
VERIFIED0=$(count_log "update: installer verified")
SAVED0=$(count_log "update: saved")
export NEKOTERM_UPDATE_TEST_INSTALLER_FAIL=1
start_app
$XI type "sleep 600"; key Return 0.5   # a running session, so the quit question comes
palette_check
M2_I0=$(count_log "E2E_EVENT modals n=2")
key shift+Tab 0.3; key Return 0.2
wait_log_gt "E2E_EVENT modals n=2" "$M2_I0" 15; sleep 0.5
check "I: the installer was verified" '[ "$(count_log "update: installer verified")" -gt "$VERIFIED0" ]'
FAIL_I0=$(count_log "update: the installer could not be started")
key Return 0.2
wait_log_gt "update: the installer could not be started" "$FAIL_I0" 15; sleep 0.3
shot i1-spawn-failed
check "I: the failed start is logged in plain words" 'grep -aq "update: the installer could not be started" "$LOG"'
check "I: nothing was written to the installer log" '[ "$(wc -l < "$OUT/installer.log" 2>/dev/null || echo 0)" = "$INSTALLS" ]'
check "I: the tabs were saved before the installer was tried" '[ "$(count_log "update: saved")" -gt "$SAVED0" ]'
check "I: and the saved tabs file was removed again" '[ ! -e "$RESTORE" ]'
check "I: the pending-update row was removed again" '[ -z "$(dbq "SELECT value FROM settings WHERE key=\"update.pending_version\"")" ]'
check "I: the failed installer file was dropped" '[ -z "$(ls -A "$DATA/updates" 2>/dev/null)" ]'
for _ in $(seq 150); do alive || break; sleep 0.2; done
check "I: the app closed by itself after telling the person" '! alive'
APP=""
unset NEKOTERM_UPDATE_TEST_INSTALLER_FAIL


# --- W: the What's new tab (once per update; a seeded profile is stamped as already run, see nekoterm-seed)
# A separate profile folder for each case (the log is the same file; wn_opened counts the new lines).
WN_LINE="whats-new: opening the notes for $APP_VERSION"
wn_start() { # wn_start NAME: start the app on the profile folder $OUT/NAME
  DATA="$OUT/$1"; export NEKOTERM_DATA_DIR="$DATA"; WN0=$(count_log "$WN_LINE")
  start_app; sleep 1.2
}
wn_stop() { stop_app; DATA="$OUT/data"; export NEKOTERM_DATA_DIR="$DATA"; }
wn_opened() { echo $(( $(count_log "$WN_LINE") - WN0 )); } # What's new tabs opened since wn_start
# 1. a fresh install (no settings, no bookmarks): nothing opens, the version is remembered
mkdir -p "$OUT/wn-fresh"
wn_start wn-fresh
shot w1-fresh-install
check "W: a fresh install opens no What's new tab" '[ "$(wn_opened)" = 0 ]'
check "W: and remembers the running version" '[ "$(dbq "SELECT value FROM settings WHERE key=\"last_run_version\"")" = "\"$APP_VERSION\"" ]'
wn_stop
# 2. a profile from a build that did not store the version (rc.2): a settings row, no last_run_version
( cd "$ROOT" && NEKOTERM_SEED_JSON='{"check_updates":false}' NEKOTERM_DATA_DIR="$OUT/wn-old" cargo test -q --release -p nekoterm-seed seed_settings_json -- --ignored >"$OUT/seed-wn.log" 2>&1 ) || { cat "$OUT/seed-wn.log"; exit 1; }
DATA="$OUT/wn-old"
check "W: a seeded profile is stamped as already run" '[ "$(dbq "SELECT value FROM settings WHERE key=\"last_run_version\"")" = "\"$APP_VERSION\"" ]'
dbw "DELETE FROM settings WHERE key='last_run_version'"
wn_start wn-old
shot w2-update-from-rc2
check "W: an existing profile with no stored version opens the tab, once" '[ "$(wn_opened)" = 1 ]'
check "W: and remembers the running version" '[ "$(dbq "SELECT value FROM settings WHERE key=\"last_run_version\"")" = "\"$APP_VERSION\"" ]'
wn_stop
wn_start wn-old
check "W: the next start opens nothing" '[ "$(wn_opened)" = 0 ]'
wn_stop
# 3. an older stored version opens it again
DATA="$OUT/wn-old"; dbw "UPDATE settings SET value='\"0.0.1\"' WHERE key='last_run_version'"
wn_start wn-old
shot w3-older-stored-version
check "W: an older stored version opens the tab" '[ "$(wn_opened)" = 1 ]'
wn_stop

echo
[ "$FAIL" = 0 ] && echo "ALL OK" || echo "SOME CHECKS FAILED (see $OUT)"
exit "$FAIL"
