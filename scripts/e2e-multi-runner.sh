#!/bin/bash
# Multi-host runner end-to-end test, headless (Xvfb + lavapipe) with synthetic XTest input, a
# THROWAWAY data directory and HOME, an isolated (nonexistent) session bus, and the SSH fixture.
#
#   scripts/e2e-multi-runner.sh [output-dir]      (default: target/e2e-multi-runner)
#
# Three bookmarks lead to one sshd: Alpha and Bravo have a saved password in the vault, Typed has none.
# What ran is proved by a file on the server that only the commands write.
#   1. A locked vault asks for the master password, and then nothing runs by itself.
#   2. The question: Cancel runs nothing.
#   3. Run: both hosts with a saved password run it once; the third fails alone, without a prompt.
#   4. One host at a time: closing the dialog keeps the command from the host still waiting.
#   5. A host key that is not in known_hosts is refused: nothing runs and nothing is added to the file.
# The shots must be looked at by eye.
set -u
[ "${NEKOTERM_E2E_REAL_BUS:-0}" = 1 ] || export DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/target/e2e-multi-runner}
rm -rf "$OUT"; mkdir -p "$OUT"
export PATH="$HOME/.cargo/bin:$PATH"
E2E_WIN_RE=1000x640
. "$ROOT/scripts/lib-e2e.sh"
cleanup_extra() { bash "$ROOT/crates/nekoterm-core/tests/fixture/fixture.sh" stop >/dev/null 2>&1; }
eval "$(NEKOTERM_FIXTURE_MODERN_ONLY=1 bash "$ROOT/crates/nekoterm-core/tests/fixture/fixture.sh" start)" || { echo "FAIL: fixture"; exit 1; }
( cd "$ROOT" && NEKOTERM_SEED_PORT="$PORT_MODERN" NEKOTERM_SEED_PASSWORD="$PASSWORD" \
  timeout 600 cargo test -q --release -p nekoterm-seed seed_vault_bookmarks -- --ignored ) >"$OUT/seed.log" 2>&1 || { cat "$OUT/seed.log"; exit 1; }
cat > "$OUT/ssh_config" <<CFG
Host *
  PreferredAuthentications password
  IdentityAgent none
  IdentitiesOnly yes
CFG
export NEKOTERM_SSH_CONFIG="$OUT/ssh_config" NEKOTERM_KNOWN_HOSTS="$OUT/known_hosts"
unset SSH_AUTH_SOCK
for _ in $(seq 25); do ssh-keyscan -p "$PORT_MODERN" 127.0.0.1 2>/dev/null | grep -v '^#' > "$OUT/known_hosts"; [ -s "$OUT/known_hosts" ] && break; sleep 0.2; done
export PYTHONUSERBASE="${PYTHONUSERBASE:-$HOME/.local}"
export HOME="$OUT/home"; mkdir -p "$HOME"; printf 'PS1="\\$ "\nunset HISTFILE\n' > "$HOME/.bashrc"

MARK=/tmp/multi-run-$$-$RANDOM
docker exec "$BASTION_CONTAINER" sh -c "touch $MARK; chmod 666 $MARK" || { echo "FAIL: no marker file"; exit 1; }
# Lines the commands wrote on the server with the given word.
ran() { docker exec "$BASTION_CONTAINER" sh -c "grep -c '^$1\$' $MARK 2>/dev/null || true" | tr -d '\r\n'; }
until_ran() { for _ in $(seq $(( ${3:-20} * 5 ))); do [ "$(ran "$1")" -ge "$2" ] && return 0; sleep 0.2; done; return 1; }
palette() { $XI seq key ctrl+shift+p sleep 0.6 type "$1" sleep 0.5 key Return sleep "${2:-1}"; }
click() { $XI click $((WX + $1)) $((WY + $2)); sleep "${3:-0.4}"; }
RUN="622 183"   # inside the button with CI's DejaVu and with a narrower window font
m0=0
modals() { m0=$(log_count "E2E_EVENT modals n=$1"); }
# open_with COMMAND HOST...: the dialog with the command typed and the named rows (1, 2, 3) ticked.
open_with() {
  local c=$1 r; shift
  modals 1; palette "multi-host runner" 0.2; wait_log_gt "E2E_EVENT modals n=1" "$m0" 10; sleep 0.8
  $XI type "$c"; sleep 0.3
  for r in "$@"; do click 120 $((283 + 40 * r)) 0.3; done
}
# press_run WHAT: select Run and wait for the next window (the unlock dialog or the question).
press_run() {
  modals 2; click $RUN 0.1; wait_log_gt "E2E_EVENT modals n=2" "$m0" 15; sleep 0.8
  check "Run opened $1" '[ "$(log_count "E2E_EVENT modals n=2")" -gt "$m0" ]'
}

start_app
# --- 1. the locked vault
open_with "echo one >> $MARK" 1 2 3
press_run "the unlock dialog"
shot r01-unlock
modals 1; $XI seq type "$MASTER" key Return; wait_log_gt "E2E_EVENT modals n=1" "$m0" 15; sleep 1
shot r02-unlocked
check "unlocking runs nothing by itself ($(ran one) lines)" '[ "$(ran one)" = 0 ]'

# --- 2. Cancel at the question. The notice under the controls does not move the Run button.
press_run "the question (to cancel it)"
shot r03-question
key Escape 1
check "Cancel at the question ran nothing ($(ran one) lines)" '[ "$(ran one)" = 0 ]'

# --- 3. the run
press_run "the question (three hosts)"
key Return 0.2
until_ran one 2; sleep 2
shot r04-results
check "the two hosts with a saved password each ran it once, the third did not ($(ran one) lines)" '[ "$(ran one)" = 2 ]'
check "no password prompt was opened for the third host" '! grep -aq "E2E_EVENT ssh_prompt" "$OUT/app.log"'
modals 0; key Escape 0.2; wait_log_gt "E2E_EVENT modals n=0" "$m0" 5
check "Escape closed the finished dialog" '[ "$(log_count "E2E_EVENT modals n=0")" -gt "$m0" ]'

# --- 4. one at a time, closed while the first host is still busy
open_with "echo two >> $MARK; sleep 5" 1 2
$XI click $((WX + 300)) $((WY + 183)); $XI seq key ctrl+a sleep 0.1 type "1" sleep 0.3
press_run "the question (one at a time)"
key Return 0.2
until_ran two 1; sleep 0.5
shot r05-busy
click 860 588 1
sleep 7
shot r06-closed
check "closing the dialog kept the waiting host from running it ($(ran two) lines)" '[ "$(ran two)" = 1 ]'

# --- 5. an unknown host key
: > "$OUT/known_hosts"
open_with "echo three >> $MARK" 1 2
press_run "the question (unknown key)"
key Return 4
shot r07-unknown-key
check "an unknown host key is refused: nothing ran ($(ran three) lines)" '[ "$(ran three)" = 0 ]'
check "the key was not added to known_hosts" '[ ! -s "$OUT/known_hosts" ]'
check "the saved password and the master password are not in the log" '! grep -aqF -e "$PASSWORD" -e "$MASTER" "$OUT/app.log"'
docker exec "$BASTION_CONTAINER" rm -f "$MARK" >/dev/null 2>&1
exit $FAIL
