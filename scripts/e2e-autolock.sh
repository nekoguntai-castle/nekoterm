#!/bin/bash
# Vault auto-lock end-to-end test (split from scripts/e2e-paths.sh), headless (Xvfb + lavapipe),
# THROWAWAY data directory seeded by `cargo test seed_vault_bookmarks`.
#
#   scripts/e2e-autolock.sh [output-dir]      (default: target/e2e-autolock)
#
#   auto-lock: activity keeps the vault unlocked past the idle timeout, then once idle the vault
#   locks once (NEKOTERM_AUTOLOCK_SECONDS=5 overrides the 1-minute duration in test-hooks builds),
#   one toast, no repeat, and a connect afterwards asks for the master password.
# Needs no SSH fixture. The shots must be looked at by eye; the checks are the facts the script can see.
set -u
# Never reach the developer's real keyring from a test (a locked one waits for an unlock dialog);
# NEKOTERM_E2E_REAL_BUS=1 keeps the session bus.
[ "${NEKOTERM_E2E_REAL_BUS:-0}" = 1 ] || export DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/target/e2e-autolock}
rm -rf "$OUT"; mkdir -p "$OUT"
export PATH="$HOME/.cargo/bin:$PATH"
E2E_WIN_RE=1000x640 E2E_WIN_TRIES=150 E2E_WIN_SLEEP=0.1 E2E_SETTLE=1.2
. "$ROOT/scripts/lib-e2e.sh"
cleanup_extra() { kill ${PROBE:-} 2>/dev/null; }
python3 - "$OUT/probe.port" "$OUT/probe.count" <<'PY' &
import os, socket, sys
port_file, count_file = sys.argv[1], sys.argv[2]
s = socket.socket()
s.bind(("127.0.0.1", 0))
s.listen(8)
tmp = port_file + ".tmp"
with open(tmp, "w") as f:
    f.write(str(s.getsockname()[1]))
os.replace(tmp, port_file)
n = 0
while True:
    c, _ = s.accept()
    c.close()
    n += 1
    tmp_c = count_file + ".tmp"
    with open(tmp_c, "w") as f:
        f.write(str(n))
    os.replace(tmp_c, count_file)
PY
PROBE=$!
for _ in $(seq 50); do [ -s "$OUT/probe.port" ] && break; sleep 0.1; done
PROBE_PORT=$(cat "$OUT/probe.port" 2>/dev/null)
[ -n "$PROBE_PORT" ] || { echo "probe failed to bind"; exit 1; }
NEKOTERM_DATA_DIR="$DATA" NEKOTERM_SEED_PORT="$PROBE_PORT" NEKOTERM_SEED_PASSWORD="dummy-password" \
  cargo test -q --release -p nekoterm-seed seed_vault_bookmarks -- --ignored >"$OUT/seed.log" 2>&1 || { cat "$OUT/seed.log"; exit 1; }
NEKOTERM_SEED_JSON='{"auto_lock_minutes":1}' NEKOTERM_DATA_DIR="$DATA" \
  cargo test -q --release -p nekoterm-seed seed_settings_json -- --ignored >>"$OUT/seed.log" 2>&1 || { cat "$OUT/seed.log"; exit 1; }
cat > "$OUT/ssh_config" <<CFG
Host *
  PreferredAuthentications password
  IdentityAgent none
  IdentitiesOnly yes
CFG
export NEKOTERM_SSH_CONFIG="$OUT/ssh_config" NEKOTERM_KNOWN_HOSTS="$OUT/known_hosts"
export NEKOTERM_AUTOLOCK_SECONDS=5 # shorten the 1-minute idle duration (test-hooks builds only)
unset SSH_AUTH_SOCK

# --- auto-lock: activity keeps it unlocked; once idle, one lock after 5 s, one toast, no repeat
start_app
$XI seq key ctrl+shift+p sleep 0.6 type "saved pass" sleep 0.4 key Return sleep 1.5
$XI seq key Tab sleep 0.3 key Return sleep 1.2
$XI seq type "$MASTER" key Return sleep 2.5
shot 35-unlocked-before-the-idle-minute
key Escape 0.6
# Keep the app busy past the 5 s idle timeout (4 x 1.8 s = ~7.2 s): the vault must stay unlocked.
for _ in 1 2 3 4; do sleep 1.8; $XI key space; done
$XI seq key ctrl+shift+l sleep 0.4 type "Alpha" sleep 0.5 key Down sleep 0.3 key Return sleep 0.4
for _ in $(seq 50); do [ "$(cat "$OUT/probe.count" 2>/dev/null || echo 0)" -ge 1 ] && break; sleep 0.2; done
P0=$(cat "$OUT/probe.count" 2>/dev/null || echo 0)
check "activity kept the vault unlocked: Alpha connected without unlock (>= 1 TCP connection, got $P0)" '[ "$P0" -ge 1 ]'
# Reset idle clock, then let the 5 s idle timeout expire once and verify no repeat toast.
$XI move $((WX+601)) $((WY+300))
sleep 2.0
shot 36-just-before-the-lock
sleep 5.0
shot 37-locked-after-idle-toast
sleep 5.0
shot 38-no-second-toast
$XI seq key ctrl+shift+l sleep 0.4 type "Bravo" sleep 0.5 key Down sleep 0.3 key Return sleep 1.5
shot 38b-connect-asks-for-the-master-password-because-it-locked
check "auto-lock blocked Bravo from connecting without unlock (TCP connections stayed at $P0)" '[ "$(cat "$OUT/probe.count" 2>/dev/null || echo 0)" = "$P0" ]'
$XI seq type "$MASTER" key Return sleep 0.4
for _ in $(seq 50); do [ "$(cat "$OUT/probe.count" 2>/dev/null || echo 0)" -gt "$P0" ] && break; sleep 0.2; done
check "unlocking the dialog resumed Bravo's connection attempt (TCP connections > $P0)" '[ "$(cat "$OUT/probe.count" 2>/dev/null || echo 0)" -gt "$P0" ]'
key Escape 0.6
check "auto-lock left the app running" alive
stop_app

echo "autolock e2e: $([ $FAIL = 0 ] && echo PASSED || echo FAILED); screenshots in $OUT"
exit $FAIL
