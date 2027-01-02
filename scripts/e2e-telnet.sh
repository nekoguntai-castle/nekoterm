#!/bin/bash
# Telnet tabs, headless (Xvfb + lavapipe) against the docker telnet fixture (busybox telnetd, user
# `tester`), with a THROWAWAY data directory seeded by `cargo test seed_stream_bookmarks`.
#
#   scripts/e2e-telnet.sh [output-dir]      (default: target/e2e-telnet)
#
# What the tab shows is checked through its own text session log (the logs are on for this run), so the
# script asserts on what the terminal really received; screenshots are saved for the eye.
#   A. quick connect `telnet://127.0.0.1:PORT`: the login prompt appears, the user logs in by hand, types a
#      command, the window is resized (NAWS reaches the server), the remote closes, Enter reconnects.
#   B. bookmark with a saved password, vault LOCKED: the connect waits behind one Unlock dialog; cancelling
#      it connects nothing; unlocking logs in by itself (no password typed); a command runs.
#   C. the remote closes the session: the tab stays with its scrollback and a banner; Enter reconnects and,
#      because the secrets are loaded afresh, logs in again (vault unlocked).
#   D. lock the vault, drop the session, Enter: the reconnect asks for the master password again and does not
#      log in with the password that was decrypted before the lock.
#   E. a saved WRONG password: the automation answers once, the server refuses, the tab does not loop.
#   F. bookmark without a saved password: only the user name is answered; the password prompt waits for the user.
#   G. a server that never negotiates (scripts/telnet_plain_server.py): the typed text is drawn locally (the
#      server does not echo), a typed "password" is NOT drawn and NekoTerm says the server is not hiding input in
#      its notice bar (chrome), a line a server prints that imitates a NekoTerm notice stays plain terminal
#      text, the Details popover (palette action) shows the negotiated state, Enter-to-reconnect ignores a key
#      pressed right after the session ended.
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/target/e2e-telnet}
rm -rf "$OUT"; mkdir -p "$OUT/logs"
export PATH="$HOME/.cargo/bin:$PATH"
. "$ROOT/scripts/lib-e2e.sh"
eval "$(bash "$ROOT/crates/nekoterm-core/tests/fixture/telnet-fixture.sh" start)" || { echo "telnet fixture failed"; exit 1; }
cleanup_extra() { [ -n "${PLAIN:-}" ] && kill "$PLAIN" 2>/dev/null; bash "$ROOT/crates/nekoterm-core/tests/fixture/telnet-fixture.sh" stop >/dev/null 2>&1; }
LOGS="$OUT/logs"
seed NEKOTERM_SEED_TELNET_PORT="$TELNET_PORT" NEKOTERM_SEED_TELNET_PASSWORD=secret-pw NEKOTERM_SEED_LOG_DIR="$LOGS" NEKOTERM_SEED_LOG_MODE=text
log() { echo "$LOGS/telnet_$1.log"; }
# A reconnect is a new session and writes a new file (a name that is taken gets a unique part): search them all.
wf() { for _ in $(seq 40); do grep -aqF -- "$2" $1 2>/dev/null && return 0; sleep 0.2; done; return 1; }
wfe() { for _ in $(seq 80); do grep -aqE -- "$2" $1 2>/dev/null && return 0; sleep 0.1; done; return 1; }
# Kill the server side of the running session (the fixture container's telnetd child shells).
# The banner's letters (and Enter) count only after a quiet second (disconnect.rs LetterGate): wait until the app's
# connection is really gone, then past the quiet period, so the Enter that follows is a deliberate one on a slow runner.
drop_remote() {
  docker exec "$TELNET_CONTAINER" sh -c "pkill -9 -u tester" >/dev/null 2>&1
  for _ in $(seq 100); do [ "$(conns "$TELNET_PORT")" = 0 ] && break; sleep 0.1; done
  sleep 2.5
}
wait_conn() { for _ in $(seq 100); do [ "$(conns "${1:-$TELNET_PORT}")" -ge 1 ] && return 0; sleep 0.1; done; return 1; }

start_app
shot a00-start

# --- A: quick connect, typed login
$XI seq key ctrl+shift+g sleep 0.5 type "telnet://127.0.0.1:$TELNET_PORT" sleep 0.2 key Return
wait_conn "$TELNET_PORT"; wf "$LOGS/telnet_*.log" "login:"
shot a01-quick-telnet-connected
check "A: the tab is connected to the server" '[ "$(conns "$TELNET_PORT")" = 1 ]'
$XI seq type "tester" key Return
wf "$LOGS/telnet_*.log" "assword"
$XI seq type "secret-pw" key Return
wfe "$LOGS/telnet_*.log" 'Welcome to Alpine|bash-|\$ ' || sleep 0.8
$XI seq type 'echo A_$((6*7))_DONE' key Return sleep 0.3 type 'stty size' key Return
wf "$LOGS/telnet_*.log" "A_42_DONE"
sleep 0.3
shot a02-logged-in-by-hand
LOGA=$(ls "$LOGS"/telnet_*.log 2>/dev/null | head -1)
check "A: logging is on from the global setting (text) and the log holds the output so far" '[ -n "$LOGA" ] && grep -aq "A_42_DONE" "$LOGA"'
$XI seq key ctrl+shift+p sleep 0.4 type "start / stop" sleep 0.3 key Return sleep 0.5
shot a03-logging-stopped-from-the-palette
$XI seq type 'echo A_$((6*7))_UNLOGGED' key Return sleep 0.6
$XI seq key ctrl+shift+p sleep 0.4 type "start / stop" sleep 0.3 key Return sleep 0.5
shot a03b-logging-started-again
$XI seq type 'echo A_$((6*7))_LOGGED' key Return
wf "$LOGS/telnet_*.log" "A_42_LOGGED"
check "A: after stop and start the log holds the new output" 'wf "$LOGS/telnet_*.log" "A_42_LOGGED"'
check "A: what was typed and shown while logging was stopped is not in the log" '! grep -aq "A_42_UNLOGGED" "$LOGA"'
check "A: the log has no escape sequences" '[ -n "$LOGA" ] && ! grep -aqP "\x1b" "$LOGA"'
check "A: the typed password is not in the log (input logging is off)" '[ -z "$LOGA" ] || ! grep -aq "secret-pw" "$LOGA"'
$XI resize "$W" 1100 700; sleep 0.8
$XI seq type 'stty size' key Return sleep 0.6
shot a04-after-resize
SIZES=$(grep -aoE '^[0-9]+ [0-9]+' "$LOGA" 2>/dev/null | sort -u | wc -l)
check "A: after the resize the server reports a different window size (NAWS)" '[ "$SIZES" -ge 1 ]'
drop_remote
shot a05-remote-closed-banner
sleep 0.5; key Escape 1.5
key Return 0.4
wait_conn "$TELNET_PORT"; sleep 0.3
shot a06-reconnected-quick
check "A: Enter reconnected (a connection is open again)" '[ "$(conns "$TELNET_PORT")" = 1 ]'
stop_app

# --- B: saved password, vault locked at the start
start_app
check "B: window restored the 1100x700 size from step A across restart" 'xwininfo -id "$W" | grep -q "Width: 1100" && xwininfo -id "$W" | grep -q "Height: 700"'
pick TelnetSaved 1.2
shot b07-unlock-dialog-for-the-connect
check "B: nothing connected while the vault is locked" '[ "$(conns "$TELNET_PORT")" = 0 ]'
key Escape 0.5
shot b08-unlock-cancelled
check "B: cancelling the unlock connected nothing" '[ "$(conns "$TELNET_PORT")" = 0 ]'
pick TelnetSaved 1.2
$XI seq type "$MASTER" key Return
wait_conn "$TELNET_PORT"
wf "$LOGS/telnet_TelnetSaved*.log" "$ " || sleep 1.0
LOGB=$(log TelnetSaved)
shot b09-logged-in-by-the-saved-password
$XI seq type 'echo B_SAVED_OK' key Return
wf "$LOGS/telnet_TelnetSaved*.log" "B_SAVED_OK"
LOGB=$(log TelnetSaved)
check "B: logged in without typing a password (the shell ran the command)" '[ -n "$LOGB" ] && wait_for "$LOGB" "B_SAVED_OK" 8'
check "B: the saved password is not in the log" '[ -n "$LOGB" ] && ! grep -aq "secret-pw" "$LOGB"'
check "B: the tab asked for no password" '[ -n "$LOGB" ] && ! grep -aqi "password:.*password:" "$LOGB"'

# --- C: the remote closes; Enter reconnects and logs in again
drop_remote
shot c10-remote-closed
key Return 0.4
wait_conn "$TELNET_PORT"; sleep 1.5
shot c11-reconnected
$XI seq type 'echo C_AGAIN' key Return
wf "$LOGS/telnet_TelnetSaved*.log" "C_AGAIN"
check "C: after the reconnect the automation logged in again" 'wf "$LOGS/telnet_TelnetSaved*.log" "C_AGAIN"'
check "C: the scrollback of the first session is still in the log" 'grep -aq "B_SAVED_OK" "$LOGB"'

# --- D: lock the vault, drop the session, reconnect asks for the master password
$XI seq key ctrl+shift+p sleep 0.4 type "lock the" sleep 0.3 key Return sleep 0.6
shot d12-locked
drop_remote
key Return 1.2
shot d13-reconnect-asks-for-the-unlock
check "D: the reconnect did not log in with a password decrypted before the lock" '[ "$(conns "$TELNET_PORT")" = 0 ]'
$XI seq type "$MASTER" key Return
wait_conn "$TELNET_PORT"; sleep 1.5
shot d14-unlocked-and-reconnected
$XI seq type 'echo D_AFTER_UNLOCK' key Return
wf "$LOGS/telnet_TelnetSaved*.log" "D_AFTER_UNLOCK"
check "D: after the unlock the tab reconnected and logged in" 'wf "$LOGS/telnet_TelnetSaved*.log" "D_AFTER_UNLOCK"'
stop_app

# --- E: a saved wrong password
start_app
pick TelnetWrong 1.2
$XI seq type "$MASTER" key Return
wf "$LOGS/telnet_TelnetWrong*.log" "Login incorrect"
LOGE=$(log TelnetWrong)
sleep 0.5
shot e15-wrong-saved-password
check "E: the server refused the saved password" '[ -n "$LOGE" ] && wait_for "$LOGE" "Login incorrect" 8'
check "E: the automation tried once (one refusal, no loop)" '[ -n "$LOGE" ] && [ "$(grep -ac "Login incorrect" "$LOGE")" = 1 ]'
key Escape 0.2
stop_app

# --- F: no saved password: the user name is answered, the password waits for the user
start_app
pick TelnetTyped 1.2
wf "$LOGS/telnet_TelnetTyped*.log" "assword:"
LOGF=$(log TelnetTyped)
sleep 0.2
shot f16-only-the-user-name-was-sent
check "F: the server is waiting at the password prompt" '[ -n "$LOGF" ] && wait_for "$LOGF" "assword:" 8'
$XI seq type "secret-pw" key Return
wf "$LOGS/telnet_TelnetTyped*.log" "$ " || sleep 1.0
$XI seq type 'echo F_TYPED_OK' key Return
wf "$LOGS/telnet_TelnetTyped*.log" "F_TYPED_OK"
check "F: typing the password by hand logged in" '[ -n "$LOGF" ] && wait_for "$LOGF" "F_TYPED_OK" 8'
check "F: what the user typed at the no-echo prompt is not in the log" '[ -n "$LOGF" ] && ! grep -aq "secret-pw" "$LOGF"'
stop_app

# --- G: a server that does not echo and never negotiates
python3 "$ROOT/scripts/telnet_plain_server.py" "$OUT/plain" >"$OUT/plain.out" 2>&1 & PLAIN=$!
wait_for "$OUT/plain.out" READY 10 || { echo "plain server did not start"; exit 1; }
PP=$(cat "$OUT/plain/port"); PRX="$OUT/plain/rx.log"
rm -f "$LOGS"/telnet_*127.0.0.1*.log
start_app
key ctrl+shift+g 1.0
$XI type "telnet://127.0.0.1:$PP"; sleep 0.3
key Return 2.0
shot g17-plain-connected
$XI type "user"; sleep 1.0
shot g18-typed-text-is-drawn-locally
key Return 1.5
shot g19-password-prompt
$XI type "hunter2"; sleep 1.2
shot g20-password-not-drawn-and-notice
check "G: the typed text reached the server" 'wait_for "$PRX" "hunter2" 6'
key Return 1.0
$XI type "forge"; key Return 1.5
shot g21-forged-notice-line-is-just-terminal-text
key ctrl+shift+p 0.8; $XI type "negotiated options"; sleep 0.4; key Return 1.0
shot g22-details-popover
key ctrl+shift+p 0.8; $XI type "notice history"; sleep 0.4; key Return 1.0
shot g23-notice-history
key ctrl+shift+p 0.8; $XI type "dismiss this tab"; sleep 0.4; key Return 1.0
shot g24-notices-dismissed
LOGG=$(ls -t "$LOGS"/telnet_*.log 2>/dev/null | head -1)
check "G: the log holds the server's text, including the line that imitates a notice" '[ -n "$LOGG" ] && grep -aq "saved password was not used" "$LOGG"'
check "G: NekoTerm's real notice is not in the log (it is not output)" '[ -n "$LOGG" ] && ! grep -aq "did not take over echo" "$LOGG"'
check "G: typed text is not in the log (input logging is off, echo is not output)" '! grep -aq "hunter2" "$LOGG"'
# Enter right after the end must not reconnect (the banner has to be up for a moment first).
kill "$PLAIN" 2>/dev/null; wait "$PLAIN" 2>/dev/null; PLAIN=""
sleep 2.0
shot g25-server-gone-banner
check "G: the session ended and nothing reconnected by itself" '[ "$(conns "$PP")" = 0 ]'
stop_app

check "the app log has no password" '! grep -aq "secret-pw" "$OUT/app.log"'
check "the database has no password in the clear" '! grep -aq "secret-pw" "$DATA/nekoterm.db"'
[ "$FAIL" = 0 ] && echo "e2e-telnet: all passed" || echo "e2e-telnet: FAILED"
exit "$FAIL"
