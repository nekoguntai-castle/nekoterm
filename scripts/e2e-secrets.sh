#!/bin/bash
# Secrets lifecycle regression test, headless (Xvfb + lavapipe) against the docker SSH fixture,
# with a THROWAWAY data directory seeded by `cargo test seed_vault_bookmarks`.
#
#   scripts/e2e-secrets.sh [output-dir]      (default: target/e2e-secrets)
#
# Each scenario starts a fresh app on the same data directory, so one failing scenario (or a
# crash) does not hide the others. Each fails on the code before the secrets rework:
#   A. quick connect `user:password@host` is refused: the password appears nowhere (window title,
#      tab title, history, log) and nothing connects.
#   B. a connect that waited for an unlock and was cancelled must not start later, when the vault
#      is unlocked for a different purpose (the saved-passwords manager).
#   C. locking the vault removes the saved password from open tabs: reconnecting a dropped tab asks
#      for the master password instead of logging in with the saved one.
#   D. the "save this password?" offer after a typed login is a notice bar inside the tab: it does
#      not take the keyboard, so a command typed right after login still reaches the shell, and Enter
#      does not confirm it.
#   E–I. (moved to scripts/e2e-secrets-offers.sh)
#   K. a bookmark whose host is an ssh_config alias (no user, default port) connects with the config's HostName, Port and
#      User and logs in with its saved password; when the config then sends the alias elsewhere the saved password is
#      not sent (it is bound to the resolved destination).
#   L. a password saved before bindings carried a digest is not used, and the saved-passwords list marks it.
#   M. another process changes the master password while the app has the vault open: the next use locks the vault
#      instead of using the stale key, and unlocking with the new master password works.
# The shots must be looked at by eye.
set -u
# Never reach the developer's real keyring from a test (a locked one waits for an unlock dialog);
# NEKOTERM_E2E_REAL_BUS=1 keeps the session bus.
[ "${NEKOTERM_E2E_REAL_BUS:-0}" = 1 ] || export DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/target/e2e-secrets}
rm -rf "$OUT"; mkdir -p "$OUT"
export PATH="$HOME/.cargo/bin:$PATH"
E2E_WIN_RE=1000x640 E2E_WIN_TRIES=150 E2E_WIN_SLEEP=0.05 E2E_READY_SIDEBAR=1
. "$ROOT/scripts/lib-e2e.sh"
eval "$(bash "$ROOT/crates/nekoterm-core/tests/fixture/fixture.sh" start)" || { echo "fixture failed"; exit 1; }
NEKOTERM_DATA_DIR="$DATA" NEKOTERM_SEED_PORT="$PORT_MODERN" NEKOTERM_SEED_PASSWORD="$PASSWORD" \
  cargo test -q --release -p nekoterm-seed seed_vault_bookmarks -- --ignored >"$OUT/seed.log" 2>&1 || { cat "$OUT/seed.log"; exit 1; }
cat > "$OUT/ssh_config" <<CFG
Host *
  PreferredAuthentications password
  IdentityAgent none
  IdentitiesOnly yes
CFG
export NEKOTERM_SSH_CONFIG="$OUT/ssh_config" NEKOTERM_KNOWN_HOSTS="$OUT/known_hosts"
unset SSH_AUTH_SOCK
accepted() { docker exec "$BASTION_CONTAINER" sh -c "grep -c 'Accepted password' /tmp/sshd_2201.conf.log 2>/dev/null || true" | tr -d '\r\n'; }
connections() { ss -Htnp state established "( dport = :$PORT_MODERN )" 2>/dev/null | grep -c "pid=$APP,"; }
until_ok() { for _ in $(seq $(( ${2:-15} * 10 ))); do eval "$1" >/dev/null 2>&1 && return 0; sleep 0.1; done; return 1; }

# --- A: a password in the quick-connect address
start_app
shot a00-start
$XI seq key ctrl+shift+g sleep 0.5 type "bob:hunter2@127.0.0.1:$PORT_MODERN" sleep 0.2 key Return sleep 0.8
shot a01-quick-userpass-refused
TITLE=$(xprop -id "$W" _NET_WM_NAME 2>/dev/null)
check "A: the window title does not contain the typed password" '! echo "$TITLE" | grep -q hunter2'
check "A: nothing connected with it" '[ "$(connections)" = 0 ]'
check "A: the log does not contain it" '! grep -aq hunter2 "$OUT/app.log"'
check "A: the history does not contain it" '! grep -aq hunter2 "$DATA/nekoterm.db"'
check "A: the server saw no login for that user" '! docker exec "$BASTION_CONTAINER" sh -c "grep -q hunter2 /tmp/sshd_2201.conf.log" 2>/dev/null'
key Escape 0.3
stop_app

# --- B: cancel an unlock that a connect waited for, then unlock for another purpose
start_app
$XI seq key ctrl+shift+e sleep 0.3 key Down sleep 0.2
shot b02-sidebar-selection
key Return 0.8
shot b03-unlock-dialog-for-alpha
key Escape 0.4
shot b04-unlock-cancelled
$XI seq key ctrl+shift+p sleep 0.4 type "saved pass" sleep 0.3 key Return sleep 0.8
shot b05-secrets-manager
$XI seq key Tab sleep 0.2 key Return sleep 0.6
shot b06-unlock-for-the-manager
M1_EV=$(log_count "E2E_EVENT modals n=1")
$XI seq type "$MASTER" key Return
wait_log_gt "E2E_EVENT modals n=1" "$M1_EV" 15; sleep 0.3
shot b07-manager-unlocked
check "B: the app is still running" alive
check "B: unlocking for the saved-passwords manager did not start the cancelled connection" '[ "$(connections)" = 0 ]'
key Escape 0.4
shot b08-manager-closed
stop_app

# --- C: lock the vault; a dropped tab must ask for the master password to reconnect
start_app
$XI seq key ctrl+shift+e sleep 0.3 key Down sleep 0.2 key Return sleep 0.8
shot c09-unlock-to-connect
HK_EV=$(log_count "E2E_EVENT ssh_prompt kind=host_key")
$XI seq type "$MASTER" key Return
wait_log_gt "E2E_EVENT ssh_prompt kind=host_key" "$HK_EV" 15; sleep 1.25
shot c10-host-key-prompt
CONN_EV=$(log_count "E2E_EVENT ssh_state=connected")
$XI key y
wait_log_gt "E2E_EVENT ssh_state=connected" "$CONN_EV" 15
until_ok '[ "$(accepted)" -ge 1 ]' 10; sleep 0.2
shot c11-connected-with-saved-password
ACC1=$(accepted)
check "C: the saved password logged in without a password prompt" '[ "$ACC1" -ge 1 ]'
$XI seq key ctrl+shift+p sleep 0.4 type "lock the" sleep 0.3 key Return sleep 0.6
shot c12-locked-while-connected
END_EV=$(log_count "E2E_EVENT ssh_state=ended")
docker exec "$BASTION_CONTAINER" sh -c "pkill -9 -f 'sshd-session.*tester'" >/dev/null 2>&1
wait_log_gt "E2E_EVENT ssh_state=ended" "$END_EV" 15; sleep 1.25
shot c13-session-dropped
key Return 1.0
shot c14-reconnect-needs-the-master-password
check "C: reconnecting after the lock did not log in with a remembered password" '[ "$(accepted)" = "$ACC1" ]'
CONN_EV=$(log_count "E2E_EVENT ssh_state=connected")
$XI seq type "$MASTER" key Return
wait_log_gt "E2E_EVENT ssh_state=connected" "$CONN_EV" 15
until_ok '[ "$(accepted)" -gt "$ACC1" ]' 10; sleep 0.2
shot c15-reconnected-after-unlock
check "C: after the unlock the same tab reconnected" '[ "$(accepted)" -gt "$ACC1" ]'
stop_app

# --- D: a typed password that works is offered in a notice bar; the next command still reaches the shell
docker exec "$BASTION_CONTAINER" sh -c "rm -f /home/*/f4-ok" >/dev/null 2>&1
start_app
PW_EV=$(log_count "E2E_EVENT ssh_prompt kind=password")
$XI seq key ctrl+shift+l sleep 0.3 type "Typed" sleep 0.4 key Down sleep 0.2 key Return
wait_log_gt "E2E_EVENT ssh_prompt kind=password" "$PW_EV" 15; sleep 0.25
shot d16-typed-bookmark-password-prompt
CONN_EV=$(log_count "E2E_EVENT ssh_state=connected")
$XI seq type "$PASSWORD" key Return
wait_log_gt "E2E_EVENT ssh_state=connected" "$CONN_EV" 15; sleep 0.4
$XI seq type "touch f4-ok" key Return
until_ok 'docker exec "$BASTION_CONTAINER" sh -c "ls /home/*/f4-ok"' 10
shot d17-offer-bar-and-command
check "D: the command typed right after login reached the shell" 'docker exec "$BASTION_CONTAINER" sh -c "ls /home/*/f4-ok" >/dev/null 2>&1'
key Return 0.4
shot d18-enter-did-not-confirm-the-offer
$XI click $((WX+950)) $((WY+612)); sleep 0.4
shot d19-not-now
stop_app

# --- helpers for scenarios K and M
failed_logins() { docker exec "$BASTION_CONTAINER" sh -c "grep -c 'Failed password' /tmp/sshd_2201.conf.log 2>/dev/null || true" | tr -d '\r\n'; }
reseed() {
  rm -rf "$DATA"
  NEKOTERM_DATA_DIR="$DATA" NEKOTERM_SEED_PORT="$PORT_MODERN" NEKOTERM_SEED_PASSWORD="$PASSWORD" \
    cargo test -q --release -p nekoterm-seed seed_vault_bookmarks -- --ignored >"$OUT/seed.log" 2>&1 || { cat "$OUT/seed.log"; exit 1; }
}

# --- K: a bookmark whose host is an ssh_config alias connects with what the config says (HostName, Port, User:
# the bookmark has none of them), and its saved password is bound to that resolved destination: when the config
# sends the alias somewhere else the saved password is not used.
cat > "$OUT/ssh_config" <<CFG
Host alias-box
  HostName 127.0.0.1
  Port $PORT_MODERN
  User tester
Host *
  PreferredAuthentications password
  IdentityAgent none
  IdentitiesOnly yes
CFG
rm -rf "$DATA"
NEKOTERM_DATA_DIR="$DATA" NEKOTERM_SEED_PORT="$PORT_MODERN" NEKOTERM_SEED_PASSWORD="$PASSWORD" NEKOTERM_SEED_ALIAS=alias-box \
  cargo test -q --release -p nekoterm-seed seed_vault_bookmarks -- --ignored >"$OUT/seed.log" 2>&1 || { cat "$OUT/seed.log"; exit 1; }
rm -f "$OUT/known_hosts"
K0=$(accepted)
start_app
$XI seq key ctrl+shift+l sleep 0.3 type "Aliased" sleep 0.4 key Down sleep 0.2 key Return sleep 0.8
shot k70-alias-unlock
HK_EV=$(log_count "E2E_EVENT ssh_prompt kind=host_key")
$XI seq type "$MASTER" key Return
wait_log_gt "E2E_EVENT ssh_prompt kind=host_key" "$HK_EV" 15; sleep 1.25
shot k71-alias-host-key-prompt
CONN_EV=$(log_count "E2E_EVENT ssh_state=connected")
$XI key y
wait_log_gt "E2E_EVENT ssh_state=connected" "$CONN_EV" 15
until_ok '[ "$(accepted)" -gt "$K0" ]' 10; sleep 0.2
shot k72-alias-connected-with-the-saved-password
check "K: the alias bookmark logged in with its saved password (HostName, Port and User came from ssh_config)" '[ "$(accepted)" -gt "$K0" ]'
check "K: the host key was recorded for the resolved address" 'grep -q "^\[127.0.0.1\]:$PORT_MODERN ssh-" "$OUT/known_hosts"'
K1=$(accepted)
KF1=$(failed_logins)
sed -i 's/User tester/User somebody-else/' "$OUT/ssh_config"
PW_EV=$(log_count "E2E_EVENT ssh_prompt kind=password")
$XI seq key ctrl+shift+e sleep 0.3 key Return
wait_log_gt "E2E_EVENT ssh_prompt kind=password" "$PW_EV" 15; sleep 0.3
shot k73-config-changed-the-saved-password-is-not-used
check "K: after ssh_config changed the user, the saved password was not sent" '[ "$(accepted)" = "$K1" ]'
check "K: nor was it tried and refused by the server" '[ "$(failed_logins)" = "$KF1" ]'
stop_app

# --- L: a password saved before bindings carried a digest is not used, the connection says so, and the saved-passwords
# list marks it instead of promising it will be used.
rm -rf "$DATA"
NEKOTERM_DATA_DIR="$DATA" NEKOTERM_SEED_PORT="$PORT_MODERN" NEKOTERM_SEED_PASSWORD="$PASSWORD" NEKOTERM_SEED_LEGACY=1 \
  cargo test -q --release -p nekoterm-seed seed_vault_bookmarks -- --ignored >"$OUT/seed.log" 2>&1 || { cat "$OUT/seed.log"; exit 1; }
cat > "$OUT/ssh_config" <<CFG
Host *
  PreferredAuthentications password
  IdentityAgent none
  IdentitiesOnly yes
CFG
L0=$(accepted)
start_app
$XI seq key ctrl+shift+l sleep 0.3 type "Legacy" sleep 0.4 key Down sleep 0.2 key Return sleep 0.8
PW_EV=$(log_count "E2E_EVENT ssh_prompt kind=password")
$XI seq type "$MASTER" key Return
wait_log_gt "E2E_EVENT ssh_prompt kind=password" "$PW_EV" 15; sleep 0.3
shot l80-legacy-host-key-or-password-prompt
check "L: the password saved before digests was not used for the login" '[ "$(accepted)" = "$L0" ]'
$XI seq key Escape sleep 0.4 key ctrl+shift+p sleep 0.4 type "saved pass" sleep 0.3 key Return sleep 0.8
shot l81-manager-marks-the-unusable-password
key Escape 0.4
stop_app

# --- M: another process changes the master password while the app has the vault open. The app finds out when it next
# uses the key: it is locked like any other lock (a toast says why, an unlock is asked for) and nothing is done with the
# old key.
reseed
start_app
$XI seq key ctrl+shift+p sleep 0.4 type "saved pass" sleep 0.3 key Return sleep 0.8
$XI seq key Tab sleep 0.2 key Return sleep 0.6
M1_EV=$(log_count "E2E_EVENT modals n=1")
$XI seq type "$MASTER" key Return
wait_log_gt "E2E_EVENT modals n=1" "$M1_EV" 15; sleep 0.3
shot m90-unlocked-manager
NEKOTERM_DATA_DIR="$DATA" NEKOTERM_SEED_NEWMASTER="another long passphrase 42" cargo test -q --release -p nekoterm-seed rekey_vault -- --ignored >"$OUT/rekey.log" 2>&1 || { cat "$OUT/rekey.log"; FAIL=1; }
M0=$(accepted)
key Escape 0.4
$XI seq key ctrl+shift+l sleep 0.3 type "Alpha" sleep 0.4 key Down sleep 0.2 key Return sleep 1.0
shot m91-after-the-vault-was-re-keyed-elsewhere
check "M: nothing logged in with the saved password while the key was stale" '[ "$(accepted)" = "$M0" ]'
CONN_EV=$(log_count "E2E_EVENT ssh_state=connected")
$XI seq type "another long passphrase 42" key Return
wait_log_gt "E2E_EVENT ssh_state=connected" "$CONN_EV" 15
until_ok '[ "$(accepted)" -gt "$M0" ]' 10; sleep 0.2
shot m92-unlocked-with-the-new-master-password
check "M: after unlocking with the new master password the saved password works" '[ "$(accepted)" -gt "$M0" ]'
stop_app

echo "secrets e2e: $([ $FAIL = 0 ] && echo PASSED || echo FAILED); screenshots in $OUT"
exit $FAIL
