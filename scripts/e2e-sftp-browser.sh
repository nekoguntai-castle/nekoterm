#!/bin/bash
# GUI end-to-end test for the Files pane (SFTP browser and transfer strip), headless (Xvfb +
# lavapipe) against the docker SSH fixture, with synthetic XTest input and a THROWAWAY data
# directory. The session bus is hidden (DBUS_SESSION_BUS_ADDRESS), so the platform file picker
# is not available and the typed-path dialog is what the script drives.
#
#   scripts/e2e-sftp-browser.sh [output-dir]      (default: target/e2e-sftp-browser)
#
# Scenarios (what is checked is the file on the server or on disk, never the window alone;
# the screenshots must still be looked at by eye):
#   1. `nekoterm ssh fixture`, a folder made through the terminal, then "Open files as a pane"
#      (palette; "Open files for this host" is the side panel's Server view): the Files pane opens as a split with its own login (password prompt), lists the
#      home folder; type-to-find and Enter go into the new folder.
#   2. Upload a local file (Ctrl+U, typed path): its SHA-256 on the server equals the local one.
#   3. Download it back (Ctrl+D, typed folder): the SHA-256 equals.
#   4. A name conflict: the same download again asks; Enter (Skip is the default) keeps the old file
#      byte for byte, and no "keep both" copy appears.
#   5. A 6 MB download, rate limited so it can be paused: paused (the partial file stops growing),
#      resumed, completed with a matching SHA-256.
#   6. Cancel in the middle of a 6 MB download and of a 6 MB upload: no temporary file is left on
#      either side; both rows reach plain "Cancelled" (not stuck on "removing partial files") and
#      Clear finished takes them away.
#   7. Delete a folder with files: the confirmation (it starts on Delete: Return), then the folder is gone.
#   8. A file whose name holds an escape sequence and a right-to-left override is listed as harmless
#      text: the text the row is drawn with (a PERF trace line) is exactly the spelled-out form.
#   9. A 5,000-entry folder lists and scrolls (screenshots, time from the PERF trace).
#  10. The connection is killed in the middle of a 6 MB download: the partial file stays, Enter
#      reconnects the pane (password prompt), the transfer finishes from the partial file by itself (the
#      transfer waits for the connection; there is no click on Retry).
#  10b. A download and an upload that FAIL (the destination folder turns read-only while data flows, so the
#      publishing rename is refused) keep their partial file; Clear removes it, on both sides.
#  12. Closing the pane with a transfer running asks first; yes cancels it and no temporary file is left.
#  13. Quitting with a transfer running asks first, cancels, and the app exits after the clean-up.
#  13b. The same through the window's close button (an X11 WM_DELETE_WINDOW message from scripts/xinput.py).
#  11. A bookmark with a saved password (seeded vault): "Open files" in its sidebar menu connects it in a
#      tab (unlock dialog) and shows the Server view; Ctrl+Shift+Y then opens the docked browser for it
#      through the ordinary flow, and an upload through it works.
set -u
# Never reach the developer's real keyring from a test (a locked one waits for an unlock dialog);
# NEKOTERM_E2E_REAL_BUS=1 keeps the session bus.
[ "${NEKOTERM_E2E_REAL_BUS:-0}" = 1 ] || export DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/target/e2e-sftp-browser}
OUT=$(realpath -m "$OUT")   # absolute: the seeding step runs from another directory
rm -rf "$OUT"; mkdir -p "$OUT/local" "$OUT/dl" "$OUT/dl2"
eval "$(bash "$ROOT/crates/nekoterm-core/tests/fixture/fixture.sh" start)" || { echo "fixture failed"; exit 1; }
cat > "$OUT/ssh_config" <<CFG
Host fixture
  HostName 127.0.0.1
  Port $PORT_MODERN
  User tester
Host *
  PreferredAuthentications password
  IdentityAgent none
  IdentitiesOnly yes
CFG
export NEKOTERM_SSH_CONFIG="$OUT/ssh_config" NEKOTERM_KNOWN_HOSTS="$OUT/known_hosts"
unset SSH_AUTH_SOCK
# The engine's own limiter makes a 3 MB transfer last ~4.2 seconds, long enough to pause/cancel/fail
# even under heavy parallel E2E load while halving /dev/urandom fixture generation cost.
export NEKOTERM_FILES_RATE_LIMIT=${NEKOTERM_FILES_RATE_LIMIT:-750000}
export NEKOTERM_PERF=1
APP_ARGS="ssh fixture"
. "$ROOT/scripts/lib-e2e.sh"
cleanup_extra() { bash "$ROOT/crates/nekoterm-core/tests/fixture/fixture.sh" stop >/dev/null 2>&1; }

srv() { docker exec -i -u tester "$BASTION_CONTAINER" sh -c "$1"; }
srv_sha() { srv "sha256sum '$1' 2>/dev/null" | cut -d' ' -f1; }
local_sha() { sha256sum "$1" 2>/dev/null | cut -d' ' -f1; }
# Wait until a command succeeds, up to N seconds.
until_ok() { for _ in $(seq $(( ${2:-20} * 20 ))); do eval "$1" >/dev/null 2>&1 && return 0; sleep 0.05; done; return 1; }
size_of() { stat -c %s "$1" 2>/dev/null || echo 0; }
accepted() { docker exec "$BASTION_CONTAINER" sh -c "grep -c 'Accepted password' /tmp/sshd_2201.conf.log 2>/dev/null || true" | tr -d '\r\n'; }
goto_dir() {
  local n; n=$(log_count "PERF files-list-done")
  $XI seq key ctrl+l sleep 0.4 type "$1" key Return
  wait_log_gt "PERF files-list-done" "$n" "${2:-15}"
  sleep 0.2
}
wait_local_part() {
  local dir=$1 p
  for _ in $(seq 300); do
    for p in "$dir"/.*.nekopart; do
      if [ -f "$p" ] && [ "$(stat -c %s "$p" 2>/dev/null || echo 0)" -gt 0 ]; then
        sleep 0.6
        return 0
      fi
    done
    sleep 0.05
  done
  return 1
}
wait_srv_part() {
  local dir=$1
  for _ in $(seq 300); do
    if [ -n "$(srv "ls -a '$dir' | grep nekopart")" ]; then
      sleep 0.6
      return 0
    fi
    sleep 0.05
  done
  return 1
}
# Press a key and give the app time.
k() { key "$1" "${2:-0.5}"; }
# Click at window-relative coordinates.
click() { $XI click $((WX+$1)) $((WY+$2)) "${3:-1}"; sleep "${4:-0.6}"; }

# ---- local and server fixtures
head -c 524288 /dev/urandom > "$OUT/local/up.bin"
head -c 3145728 /dev/urandom > "$OUT/local/big-up.bin"
srv 'rm -rf ~/e2e ~/made-here; mkdir -p ~/e2e/many ~/e2e/doomed/sub ~/e2e/evil; head -c 3145728 /dev/urandom > ~/e2e/big30.bin'
srv 'cd ~/e2e/doomed && echo a > a.txt && echo b > sub/b.txt && echo c > sub/c.txt'
srv "cd ~/e2e/many && awk 'BEGIN{for(i=1;i<=5000;i++) printf \"file-%05d.txt\\n\", i}' | xargs -n 500 touch"
srv "cd ~/e2e/evil && touch \"\$(printf 'esc\\033[31mred\\342\\200\\256gpj.exe')\" plain.txt"
check "the fixture has 5000 entries in the big folder" '[ "$(srv "ls ~/e2e/many | wc -l")" = 5000 ]'

A0=$(accepted)
HK_EV=$(log_count "E2E_EVENT ssh_prompt kind=host_key")
start_app
wait_log_gt "E2E_EVENT ssh_prompt kind=host_key" "$HK_EV" 15; sleep 1.4   # YesNoKeys quiet period (1.0s)
shot s00-first-window
PW_EV=$(log_count "E2E_EVENT ssh_prompt kind=password")
$XI key y
wait_log_gt "E2E_EVENT ssh_prompt kind=password" "$PW_EV" 15; sleep 0.25
CONN_EV=$(log_count "E2E_EVENT ssh_state=connected")
$XI seq type "$PASSWORD" key Return
wait_log_gt "E2E_EVENT ssh_state=connected" "$CONN_EV" 15
until_ok '[ "$(accepted)" -gt "$A0" ]' 15; sleep 0.3
# ---- 1. a folder made through the terminal, then Files for this host
$XI seq type 'mkdir ~/made-here && echo hello > ~/made-here/note.txt && echo MADE-OK' key Return
until_ok 'srv "test -f ~/made-here/note.txt"' 10; sleep 0.2
shot s01-terminal
$XI seq key ctrl+shift+p sleep 0.4 type 'Open files as a pane' sleep 0.4
shot s02-palette
PW_EV=$(log_count "E2E_EVENT ssh_prompt kind=password")
$XI key Return
wait_log_gt "E2E_EVENT ssh_prompt kind=password" "$PW_EV" 15; sleep 0.25
shot s03-files-password-prompt
LD0=$(log_count "PERF files-list-done")
$XI seq type "$PASSWORD" key Return
wait_log_gt "PERF files-list-done" "$LD0" 15; sleep 0.3
shot s04-files-home
LD0=$(log_count "PERF files-list-done")
$XI key F5
wait_log_gt "PERF files-list-done" "$LD0" 10; sleep 0.2
$XI type 'made'; sleep 0.4
shot s05-find-made-here
LD0=$(log_count "PERF files-list-done")
$XI key Return
wait_log_gt "PERF files-list-done" "$LD0" 10; sleep 0.2
shot s06-inside-made-here
check "the app log has no password" '! grep -q "$PASSWORD" "$OUT/app.log"'

# ---- 2. upload (typed path: the platform picker is not there)
k ctrl+u 0.8
shot s07-upload-path-dialog
$XI seq type "$OUT/local/up.bin" key Return
until_ok '[ "$(srv_sha /home/tester/made-here/up.bin)" = "$(local_sha "$OUT/local/up.bin")" ]' 25
check "upload: the file on the server has the same SHA-256" '[ "$(srv_sha /home/tester/made-here/up.bin)" = "$(local_sha "$OUT/local/up.bin")" ]'
shot s08-after-upload
check "no temporary file is left on the server after the upload" '[ -z "$(srv "find /home/tester -name \"*.nekopart\"")" ]'

# ---- 3. download it back
LD0=$(log_count "PERF files-list-done")
$XI key F5
wait_log_gt "PERF files-list-done" "$LD0" 10; sleep 0.2
$XI type 'up.bin'; sleep 0.4
k ctrl+d 0.8
shot s09-download-path-dialog
$XI seq type "$OUT/dl" key Return
until_ok '[ "$(local_sha "$OUT/dl/up.bin")" = "$(local_sha "$OUT/local/up.bin")" ]' 25
check "download: the file has the same SHA-256" '[ "$(local_sha "$OUT/dl/up.bin")" = "$(local_sha "$OUT/local/up.bin")" ]'
shot s10-after-download

# ---- 4. a conflict asks; Skip (the default) keeps the old file
STAMP=$(stat -c %Y-%s "$OUT/dl/up.bin")
k ctrl+d 0.8
$XI seq type "$OUT/dl" key Return sleep 1.5
shot s11-conflict-dialog
k Return 1.2
check "conflict: Skip left the old file as it was" '[ "$(stat -c %Y-%s "$OUT/dl/up.bin")" = "$STAMP" ] && [ "$(local_sha "$OUT/dl/up.bin")" = "$(local_sha "$OUT/local/up.bin")" ]'
check "conflict: no copy was made beside it" '[ "$(ls "$OUT/dl" | wc -l)" = 1 ]'
shot s12-after-skip

# ---- 5. a 6 MB download, paused and resumed
goto_dir '/home/tester/e2e'
$XI type 'big30'; sleep 0.4
k ctrl+d 0.8
$XI seq type "$OUT/dl" key Return
wait_local_part "$OUT/dl"
shot s13-big-download-running
click "${BTN_PAUSE_X:-912}" "${BTN_PAUSE_Y:-485}" 1 0.8
PART=$(ls "$OUT"/dl/.big30.bin.*.nekopart 2>/dev/null | head -1)
S1=$(size_of "$PART"); sleep 1.2; S2=$(size_of "$PART")
shot s14-paused
check "pause: a partial file exists and it stopped growing ($S1 -> $S2)" '[ -n "$PART" ] && [ "$S1" -gt 0 ] && [ "$S1" = "$S2" ] && [ ! -e "$OUT/dl/big30.bin" ]'
click "${BTN_PAUSE_X:-912}" "${BTN_PAUSE_Y:-485}" 1 0.3
until_ok '[ -e "$OUT/dl/big30.bin" ]' 30
shot s15-resumed-done
check "resume: the file completed with the same SHA-256" '[ "$(local_sha "$OUT/dl/big30.bin")" = "$(srv_sha /home/tester/e2e/big30.bin)" ]'
check "no temporary file is left in the download folder" '[ -z "$(ls -a "$OUT/dl" | grep nekopart)" ]'

# ---- 6. cancel in the middle, both directions
k ctrl+d 0.8
$XI seq type "$OUT/dl2" key Return
wait_local_part "$OUT/dl2"
CLN0=$(log_count "PERF files-row-cleaned")
click "${BTN_CANCEL_X:-967}" "${BTN_CANCEL_Y:-485}" 1 0.3
wait_log_gt "PERF files-row-cleaned" "$CLN0" 15; sleep 0.2
shot s16-download-cancelled
check "cancel (download): no temporary file and no result file" '[ -z "$(ls -a "$OUT/dl2" | grep -v "^\.\.\?$")" ]'
k ctrl+u 0.8
$XI seq type "$OUT/local/big-up.bin" key Return
wait_srv_part '/home/tester/e2e'
CLN1=$(log_count "PERF files-row-cleaned")
click "${BTN_CANCEL_X:-967}" "${BTN_CANCEL_Y:-485}" 1 0.3
wait_log_gt "PERF files-row-cleaned" "$CLN1" 15; sleep 0.2
shot s17-upload-cancelled
check "cancel (upload): no temporary file and no result file on the server" '[ -z "$(srv "ls -a /home/tester/e2e | grep -E \"big-up|nekopart\"")" ]'

# Both cancelled rows reached plain "Cancelled": the queue was asked whether a clean-up runs (the runs had
# removed their own partial files, so no CleanedUp event comes) and the rows are not stuck on "removing partial
# files" with Clear disabled. Clear finished then takes them away.
check "cancel: both cancelled rows left the clean-up state" '[ "$(log_count "PERF files-row-cleaned")" -ge 2 ]'
CL0=$(log_count "PERF files-row-cleared")
click "${BTN_CLEARALL_X:-947}" "${BTN_CLEARALL_Y:-457}" 1 0.3
wait_log_gt "PERF files-row-cleared" "$CL0" 10; sleep 0.2
shot s17b-cleared
check "cancel: Clear finished took the cancelled rows away" '[ "$(log_count "PERF files-row-cleared")" -gt "$CL0" ]'

# ---- 7. delete a folder with files (the question starts on Delete: Return)
goto_dir '/home/tester/e2e'
$XI type 'doomed'; sleep 0.4
k Delete 0.8
shot s18-delete-confirmation
$XI key Return
until_ok '[ -z "$(srv "ls -d /home/tester/e2e/doomed 2>/dev/null")" ]' 15; sleep 0.2
check "delete: the folder with its files is gone" '[ -z "$(srv "ls -d /home/tester/e2e/doomed 2>/dev/null")" ]'
shot s19-after-delete

# ---- 8. a hostile name
goto_dir '/home/tester/e2e/evil'
until_ok 'grep -aq "PERF files-name-drawn" "$OUT/app.log"' 10; sleep 0.2
shot s20-hostile-name
# The text the row is drawn with is in the trace (NEKOTERM_PERF): neither the escape character nor the
# override is in it, and both are spelled out. Without `safe_name` the raw characters would be there.
DRAWN=$(grep -a "PERF files-name-drawn" "$OUT/app.log" | tail -1 | sed 's/^PERF files-name-drawn //; s/ [0-9.]*$//')
echo "info: the hostile name is drawn as: $DRAWN"
check "the hostile name is drawn as harmless text" '[ "$DRAWN" = "esc⟦ESC⟧[31mred⟦U+202E⟧gpj.exe" ]'
check "the app is still running after listing the hostile name" 'alive'

# ---- 9. 5,000 entries
$XI seq key ctrl+l sleep 0.4 type '/home/tester/e2e/many' key Return
until_ok 'grep -aq "files-list-done entries=5000" "$OUT/app.log"' 20; sleep 0.3
shot s21-5000-entries
k End 0.6
shot s22-5000-entries-end
$XI seq key Prior sleep 0.3 key Prior sleep 0.3
shot s23-5000-entries-pageup
MS=$(awk '/PERF files-list-start/{s=$NF} /PERF files-list-done entries=5000/{printf "%.0f", $NF-s; exit}' "$OUT/app.log")
echo "info: listing 5000 entries took ${MS:-?} ms (PERF trace, software rendering)"
check "the 5000-entry listing completed" 'grep -q "files-list-done entries=5000" "$OUT/app.log"'

# ---- 10. the connection is lost in the middle of a transfer: the pane keeps its queue, reconnects,
#         and the transfer finishes from its partial file
mkdir -p "$OUT/dl3"
goto_dir '/home/tester/e2e'
$XI type 'big30'; sleep 0.4
k ctrl+d 0.8
$XI seq type "$OUT/dl3" key Return
wait_local_part "$OUT/dl3"
END_EV=$(log_count "E2E_EVENT ssh_state=ended")
docker exec "$BASTION_CONTAINER" sh -c "pkill -9 -f 'sshd-session.*tester'" >/dev/null 2>&1
wait_log_gt "E2E_EVENT ssh_state=ended" "$END_EV" 15; sleep 0.25
shot s24-connection-lost
PART3=$(ls "$OUT"/dl3/.big30.bin.*.nekopart 2>/dev/null | head -1)
check "connection lost: the partial file is still there and nothing was published" '[ -n "$PART3" ] && [ ! -e "$OUT/dl3/big30.bin" ]'
sleep 1.25  # LetterGate quiet period (1.0s)
PW_EV=$(log_count "E2E_EVENT ssh_prompt kind=password")
k Return 0.0
wait_log_gt "E2E_EVENT ssh_prompt kind=password" "$PW_EV" 15; sleep 0.25
shot s25-reconnect-password-prompt
LD0=$(log_count "PERF files-list-done")
$XI seq type "$PASSWORD" key Return
wait_log_gt "PERF files-list-done" "$LD0" 15; sleep 0.3
shot s26-reconnected
# No click on Retry: while the pane waits for its connection the transfer waits too (it does not use up
# its automatic retries), and it goes on from the partial file by itself once the pane is back.
until_ok '[ -e "$OUT/dl3/big30.bin" ]' 40
check "reconnect: the transfer finished with the same SHA-256" '[ "$(local_sha "$OUT/dl3/big30.bin")" = "$(srv_sha /home/tester/e2e/big30.bin)" ]'
check "no temporary file is left after the retry" '[ -z "$(ls -a "$OUT/dl3" | grep nekopart)" ]'
shot s28-after-reconnect-transfer
RATE=$(grep "files-transfer-done" "$OUT/app.log" | tail -4)
echo "info: transfers:"; echo "$RATE"

# ---- 10b. a transfer that FAILED keeps its partial file for a retry; Clear removes it first, on both sides.
#           The folder is made read-only while the data flows: the rename that publishes the file is refused.
mkdir -p "$OUT/dl5"
goto_dir '/home/tester/e2e'
$XI type 'big30'; sleep 0.4
FA0=$(log_count "PERF files-transfer-failed")
k ctrl+d 0.8
$XI seq type "$OUT/dl5" key Return
wait_local_part "$OUT/dl5"
chmod 555 "$OUT/dl5"
wait_log_gt "PERF files-transfer-failed" "$FA0" 40
chmod 755 "$OUT/dl5"
shot s27-failed-download
check "failed download: it failed and its partial file is still there" '[ "$(log_count "PERF files-transfer-failed")" -gt "$FA0" ] && [ -n "$(ls -a "$OUT/dl5" | grep nekopart)" ]'
SW0=$(log_count "PERF files-row-swept")
click "${BTN_CLEAR_X:-969}" "${BTN_PAUSE_Y:-485}" 1 0.3
wait_log_gt "PERF files-row-swept" "$SW0" 15; sleep 0.2
shot s27b-failed-download-cleared
check "failed download: Clear removed the partial file and the row" '[ "$(log_count "PERF files-row-swept")" -gt "$SW0" ] && [ -z "$(ls -a "$OUT/dl5" | grep nekopart)" ]'
srv 'mkdir -p ~/e2e/ro'
goto_dir '/home/tester/e2e/ro'
FA1=$(log_count "PERF files-transfer-failed")
k ctrl+u 0.8
$XI seq type "$OUT/local/big-up.bin" key Return
wait_srv_part '/home/tester/e2e/ro'
srv 'chmod 555 ~/e2e/ro'
wait_log_gt "PERF files-transfer-failed" "$FA1" 40
srv 'chmod 755 ~/e2e/ro'
shot s27c-failed-upload
check "failed upload: it failed and its partial file is on the server" '[ "$(log_count "PERF files-transfer-failed")" -gt "$FA1" ] && [ -n "$(srv "ls -a /home/tester/e2e/ro | grep nekopart")" ]'
SW1=$(log_count "PERF files-row-swept")
click "${BTN_CLEAR_X:-969}" "${BTN_PAUSE_Y:-485}" 1 0.3
wait_log_gt "PERF files-row-swept" "$SW1" 15; sleep 0.2
shot s27d-failed-upload-cleared
check "failed upload: Clear removed the partial file on the server" '[ "$(log_count "PERF files-row-swept")" -gt "$SW1" ] && [ -z "$(srv "ls -a /home/tester/e2e/ro | grep nekopart")" ]'

# ---- 12. closing the pane with a transfer running asks first; yes cancels it and the engine removes the
#          partial file (the app waits for that, at most 5 seconds)
k ctrl+u 0.8
$XI seq type "$OUT/local/big-up.bin" key Return
wait_srv_part '/home/tester/e2e/ro'
k ctrl+shift+w 0.8
shot s29-close-pane-asks
$XI seq key Tab sleep 0.3 key Return
until_ok '[ -z "$(srv "ls -a /home/tester/e2e/ro | grep -E \"big-up|nekopart\"")" ]' 15; sleep 0.3
shot s29b-pane-closed
check "close with a running transfer: no temporary file and no result file on the server" '[ -z "$(srv "ls -a /home/tester/e2e | grep -E \"big-up|nekopart\"")" ]'
check "the app is alive after closing the pane" 'alive'

# ---- 13. quitting with a transfer running asks first, cancels, waits for the clean-up and exits
PW_EV=$(log_count "E2E_EVENT ssh_prompt kind=password")
$XI seq key ctrl+shift+p sleep 0.4 type 'Open files as a pane' sleep 0.4 key Return
wait_log_gt "E2E_EVENT ssh_prompt kind=password" "$PW_EV" 15; sleep 0.25
LD0=$(log_count "PERF files-list-done")
$XI seq type "$PASSWORD" key Return
wait_log_gt "PERF files-list-done" "$LD0" 15; sleep 0.2
k ctrl+u 0.8
$XI seq type "$OUT/local/big-up.bin" key Return
wait_srv_part '/home/tester'
k ctrl+shift+q 0.8
shot s29c-quit-asks
$XI seq key Tab sleep 0.3 key Return sleep 0.3
until_ok '! alive' 15
check "quit with a running transfer: the app exited after the confirmation" '! alive'
check "quit: no temporary file and no result file on the server" '[ -z "$(srv "ls -a /home/tester | grep -E \"big-up|nekopart\"")" ]'
APP=""
stop_app

# ---- 13b. the window's close button is a quit request: it asks the same question and waits for the same
#           clean-up (an X11 WM_DELETE_WINDOW client message, which is what a window manager sends)
echo "=== phase 13b" >> "$OUT/app.log"
A0=$(accepted)
PW_EV=$(log_count "E2E_EVENT ssh_prompt kind=password")
start_app
wait_log_gt "E2E_EVENT ssh_prompt kind=password" "$PW_EV" 15; sleep 0.25
CONN_EV=$(log_count "E2E_EVENT ssh_state=connected")
$XI seq type "$PASSWORD" key Return
wait_log_gt "E2E_EVENT ssh_state=connected" "$CONN_EV" 15
until_ok '[ "$(accepted)" -gt "$A0" ]' 15; sleep 0.25
PW_EV=$(log_count "E2E_EVENT ssh_prompt kind=password")
$XI seq key ctrl+shift+p sleep 0.4 type 'Open files as a pane' sleep 0.4 key Return
wait_log_gt "E2E_EVENT ssh_prompt kind=password" "$PW_EV" 15; sleep 0.25
LD0=$(log_count "PERF files-list-done")
$XI seq type "$PASSWORD" key Return
wait_log_gt "PERF files-list-done" "$LD0" 15; sleep 0.2
k ctrl+u 0.8
$XI seq type "$OUT/local/big-up.bin" key Return
wait_srv_part '/home/tester'
$XI close "$W"; sleep 0.8
shot s29d-window-close-asks
check "window close with a running transfer: the app is still there (the question is open)" 'alive'
$XI seq key Tab sleep 0.3 key Return sleep 0.3
until_ok '! alive' 15
check "window close: the app exited after the confirmation" '! alive'
check "window close: no panic in the app log" '! grep -q panicked "$OUT/app.log"'
check "window close: no temporary file and no result file on the server" '[ -z "$(srv "ls -a /home/tester | grep -E \"big-up|nekopart\"")" ]'
APP=""
stop_app

# ---- 11. a bookmark: "Open files" from the sidebar menu uses the ordinary bookmark flow (vault unlock,
#          saved password): it connects the bookmark in a tab, shows the Server view for it and opens the
#          docked browser for that tab's host by itself once the tab is placed
NEKOTERM_DATA_DIR="$OUT/data2" NEKOTERM_SEED_PORT="$PORT_MODERN" NEKOTERM_SEED_PASSWORD="$PASSWORD" \
  cargo test -q --release -p nekoterm-seed seed_vault_bookmarks -- --ignored >"$OUT/seed.log" 2>&1 || { cat "$OUT/seed.log"; FAIL=1; }
export NEKOTERM_DATA_DIR="$OUT/data2"
APP_ARGS=""
unset NEKOTERM_FILES_RATE_LIMIT
srv 'head -c 16777216 /dev/urandom > ~/e2e/big64.bin'
echo "=== phase 11" >> "$OUT/app.log"
A0=$(accepted)
SB_EV=$(log_count "E2E_READY sidebar")
start_app
wait_log_gt "E2E_READY sidebar" "$SB_EV" 15; sleep 0.25
shot s30-bookmarks
# The left panel has no switch bar above the bookmark list any more (the icon rail replaced it): rows start 32 px higher than in rc.4.
click 100 86 3 0.6
shot s31-bookmark-menu
# The menu is Connect, Open files, ...: "Open files" is the second row (26 px rows, 4 px frame): 86 + 4 + 26 + 13 = 129.
click "${MENU_FILES_X:-150}" "${MENU_FILES_Y:-129}" 1 0.8
shot s32-unlock-for-files
LD0=$(log_count "PERF files-list-done")
$XI seq type "$MASTER" key Return
until_ok '[ "$(accepted)" -gt "$A0" ]' 15
# The tab is placed and connects; the bookmark's "Open files" request is waiting for it, so the Server view
# comes up and its browser opens by itself, with the keyboard in it (no key press: Ctrl+Shift+Y inside the
# browser would give the keyboard back to the terminal). The listing is the proof the browser opened.
wait_log_gt "PERF files-list-done" "$LD0" 15; sleep 0.3
shot s33-files-from-bookmark
check "the bookmark's files opened with its saved password: the server saw a new login ($A0 -> $(accepted))" '[ "$(accepted)" -gt "$A0" ]'
# Nothing is typed unless the pane is there (the keys would go to a local shell).
if [ "$(accepted)" -gt "$A0" ]; then
k ctrl+u 0.8
$XI seq type "$OUT/local/up.bin" key Return
until_ok '[ "$(srv_sha /home/tester/up.bin)" = "$(local_sha "$OUT/local/up.bin")" ]' 25
check "upload through the bookmark's Files pane: same SHA-256" '[ "$(srv_sha /home/tester/up.bin)" = "$(local_sha "$OUT/local/up.bin")" ]'
shot s34-bookmark-files-after-upload
# A transfer with no rate limit, measured through the UI: 64 MB down (the PERF trace has the bytes, the
# engine's own running time and every redraw of the pane, which gives the redraws per second while it ran).
mkdir -p "$OUT/dl4"
goto_dir '/home/tester/e2e'
$XI type 'big64'; sleep 0.4
k ctrl+d 0.8
$XI seq type "$OUT/dl4" key Return
until_ok '[ -e "$OUT/dl4/big64.bin" ]' 40
until_ok 'grep -aq "files-transfer-done bytes=16777216" "$OUT/app.log"' 10
shot s35-64mb-download-done
check "16 MB download through the UI: same SHA-256" '[ "$(local_sha "$OUT/dl4/big64.bin")" = "$(srv_sha /home/tester/e2e/big64.bin)" ]'
awk '/=== phase 11/{p=1} p' "$OUT/app.log" > "$OUT/phase11.log"
LINE=$(grep "files-transfer-done bytes=16777216" "$OUT/phase11.log" | tail -1)
if [ -n "$LINE" ]; then
  EL=$(echo "$LINE" | sed 's/.*elapsed_ms=\([0-9]*\).*/\1/'); T=$(echo "$LINE" | awk '{print $NF}')
  RENDERS=$(awk -v t="$T" -v e="$EL" '/PERF files-render/ && $NF >= t - e - 100 && $NF <= t + 100 {n++} END {print n+0}' "$OUT/phase11.log")
  echo "info: 16 MB download through the UI: ${EL} ms by the engine's clock = $(( 16777216 / 1000 / (EL + 1) )) MB/s; $RENDERS redraws of the pane while it ran ($(( RENDERS * 1000 / (EL + 1) )) per second)"
fi
else
  echo "FAIL: no Files pane came up, so the upload and the 64 MB download were not tried"; FAIL=1
fi
# Close the pane with the app: nothing is running, so no question.
check "no password in the app log (bookmark phase)" '! grep -aq "$PASSWORD" "$OUT/app.log"'
check "the app did not crash" '! grep -aiq "panicked" "$OUT/app.log"'
check "the app is alive at the end" 'alive'
stop_app
exit $FAIL
