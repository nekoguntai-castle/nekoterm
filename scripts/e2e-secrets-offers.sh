#!/bin/bash
# Secrets offer and lock-race regression test (split from scripts/e2e-secrets.sh), headless
# (Xvfb + lavapipe) against the docker SSH fixture, with a THROWAWAY data directory seeded by
# `cargo test seed_vault_bookmarks`.
#
#   scripts/e2e-secrets-offers.sh [output-dir]      (default: target/e2e-secrets-offers)
#
# Each scenario starts a fresh app on the same data directory, so one failing scenario (or a
# crash) does not hide the others:
#   E. locking the vault while a connection attempt waits at the host-key prompt wipes what that attempt
#      holds: answering afterwards does not log in with the saved password (lock generation, lease).
#   F. the "Save password" offer is bound to the destination it logged in to: after the bookmark is
#      retargeted, Save stores nothing.
#   G. Save password with a locked vault keeps the offer, goes through the unlock dialog and saves after
#      it; the offer's countdown (NEKOTERM_OFFER_SECONDS) does not run while that dialog is open.
#   H. cancelling that unlock saves nothing and leaves the offer.
#   I. locking the vault while "Save password" is still saving (the database is busy) opens no Unlock dialog for the
#      offer the lock withdrew: the next command reaches the shell.
# The shots must be looked at by eye.
set -u
# Never reach the developer's real keyring from a test (a locked one waits for an unlock dialog);
# NEKOTERM_E2E_REAL_BUS=1 keeps the session bus.
[ "${NEKOTERM_E2E_REAL_BUS:-0}" = 1 ] || export DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/target/e2e-secrets-offers}
BIN=${NEKOTERM_BIN:-$ROOT/target/release/nekoterm}
. "$ROOT/scripts/lib-test-hooks.sh"
rm -rf "$OUT"; mkdir -p "$OUT"
export PATH="$HOME/.cargo/bin:$PATH"
eval "$(bash "$ROOT/crates/nekoterm-core/tests/fixture/fixture.sh" start)" || { echo "fixture failed"; exit 1; }
DATA="$OUT/data"
cat > "$OUT/ssh_config" <<CFG
Host *
  PreferredAuthentications password
  IdentityAgent none
  IdentitiesOnly yes
CFG
export NEKOTERM_SSH_CONFIG="$OUT/ssh_config" NEKOTERM_KNOWN_HOSTS="$OUT/known_hosts" NEKOTERM_DATA_DIR="$DATA" SHELL=/bin/bash
export NEKOTERM_NO_SHELL_HINT=1   # the one-time shell integration toast would cover the top of screenshots
unset SSH_AUTH_SOCK
MASTER="correct horse battery staple"
export VK_ICD_FILENAMES=${VK_ICD_FILENAMES:-/usr/share/vulkan/icd.d/lvp_icd.json}
N=$((90 + RANDOM % 500)); while [ -e "/tmp/.X11-unix/X$N" ]; do N=$((N + 1)); done
export DISPLAY=:$N
Xvfb "$DISPLAY" -screen 0 1280x800x24 >"$OUT/xvfb.log" 2>&1 & XVFB=$!
trap 'kill ${POKER:-} ${APP:-} ${XVFB:-} ${HOLD:-} 2>/dev/null' EXIT
for _ in $(seq 50); do [ -e "/tmp/.X11-unix/X$N" ] && break; sleep 0.1; done
# The socket file can exist before Xvfb accepts connections; the app panics ("Failed to initialize X11
# client") if it starts too early. Wait until the server answers (scripts/lib-xvfb.sh).
. "$ROOT/scripts/lib-xvfb.sh"; ensure_xvfb || exit 1
XI="python3 $ROOT/scripts/xinput.py"
FAIL=0
check() { if eval "$2"; then echo "ok:   $1"; else echo "FAIL: $1"; FAIL=1; fi; }
shot() { xwd -id "$W" -out "$OUT/$1.xwd" 2>/dev/null && python3 "$ROOT/scripts/xwd2png.py" "$OUT/$1.xwd" "$OUT/$1.png" && rm -f "$OUT/$1.xwd"; }
key() { $XI key "$1"; sleep "${2:-0.25}"; }
accepted() { docker exec "$BASTION_CONTAINER" sh -c "grep -c 'Accepted password' /tmp/sshd_2201.conf.log 2>/dev/null || true" | tr -d '\r\n'; }
start_app() {
  ensure_xvfb || exit 1
  "$BIN" >>"$OUT/app.log" 2>&1 & APP=$!
  W=""; for _ in $(seq 150); do W=$(xwininfo -root -tree | grep -E '1000x640' | grep -oE '0x[0-9a-f]+' | head -1); [ -n "$W" ] && break; sleep 0.1; done
  [ -z "$W" ] && { echo "no window"; cat "$OUT/app.log"; exit 1; }
  ( while kill -0 $APP 2>/dev/null; do xprop -id "$W" -set WM_NAME poke 2>/dev/null; sleep 0.1; done ) & POKER=$!
  WX=$(xwininfo -id "$W" | awk '/Absolute upper-left X/{print $4}'); WY=$(xwininfo -id "$W" | awk '/Absolute upper-left Y/{print $4}')
  sleep 1.2
  $XI move $((WX+600)) $((WY+300))
}
stop_app() { kill $APP 2>/dev/null; wait $APP 2>/dev/null; kill $POKER 2>/dev/null; sleep 0.15; }
reseed() {
  rm -rf "$DATA"
  NEKOTERM_DATA_DIR="$DATA" NEKOTERM_SEED_PORT="$PORT_MODERN" NEKOTERM_SEED_PASSWORD="$PASSWORD" \
    cargo test -q --release -p nekoterm-seed seed_vault_bookmarks -- --ignored >"$OUT/seed.log" 2>&1 || { cat "$OUT/seed.log"; exit 1; }
}
# Run a query against the app's database (read-only use; the app keeps running).
dbq() { python3 -I - "$DATA/nekoterm.db" "$1" <<'PY'
import sqlite3, sys
c = sqlite3.connect("file:" + sys.argv[1] + "?mode=ro", uri=True)
for row in c.execute(sys.argv[2]).fetchall():
    print("|".join(str(x) for x in row))
PY
}

# --- E: lock the vault while a connection attempt is waiting at the host-key prompt. The saved
# password was decrypted into the attempt before the lock; answering afterwards must not use it.
reseed; rm -f "$OUT/known_hosts"
start_app
key ctrl+shift+l 0.5; $XI type "Alpha"; sleep 0.8; key Down 0.4; key Return 2.5
$XI type "$MASTER"; key Return 4.0
shot e20-host-key-prompt-saved-password-decrypted
EA0=$(accepted)
key ctrl+shift+p 0.8; $XI type "lock the"; sleep 0.4; key Return 1.5
shot e21-locked-during-the-attempt
sleep 1.5; key y 5.0
shot e22-after-yes-no-saved-password-used
EA1=$(accepted)
check "E: after the lock, answering the host-key prompt did not log in with the saved password" '[ "$EA1" = "$EA0" ]'
$XI type "$PASSWORD"; key Return 4.0
shot e23-typed-password-after-lock
check "E: the attempt went on to ask for the password itself, and the typed one logs in" '[ "$(accepted)" -gt "$EA0" ]'
stop_app

# --- F: the "Save password" offer belongs to the destination that was logged in to. The bookmark is
# retargeted behind the open tab (as an editor save or an Overwrite import would); Save must not store
# the old host's password for the new place.
reseed
start_app
key ctrl+shift+p 0.8; $XI type "saved pass"; sleep 0.4; key Return 1.5
key Tab 0.3; key Return 1.2
$XI type "$MASTER"; key Return 5.0
key Escape 1.0
key ctrl+shift+l 0.5; $XI type "Typed"; sleep 0.8; key Down 0.4; key Return 3.5
$XI type "$PASSWORD"; key Return 4.0
shot f30-offer-bar
python3 -I - "$DATA/nekoterm.db" <<'PY'
import sqlite3, sys, json
c = sqlite3.connect(sys.argv[1])
bid, data = c.execute("select id, data from bookmarks where title='Typed'").fetchone()
d = json.loads(data)
def walk(o):
    if isinstance(o, dict):
        for k, v in o.items():
            if k == "host" and v == "127.0.0.1": o[k] = "retargeted.example.net"
            else: walk(v)
    elif isinstance(o, list):
        for v in o: walk(v)
walk(d)
c.execute("update bookmarks set host='retargeted.example.net', data=? where id=?", (json.dumps(d), bid))
c.commit()
PY
sleep 0.5
$XI click $((WX+850)) $((WY+612)); sleep 2.5
shot f31-after-save-click-on-a-retargeted-bookmark
check "F: no password was saved for a bookmark that now points to another host" '[ -z "$(dbq "select owner from vault_secrets where owner=(select id from bookmarks where title=\"Typed\")")" ]'
stop_app

# --- G: Save password with a locked vault does not throw the password away: the offer stays, Save goes
# through the unlock dialog, and the 8 s countdown (set here; 2 minutes normally) does not run while that
# dialog is open.
reseed
# Host key is already in $OUT/known_hosts from scenario E, so Typed goes straight to the password prompt.
NEKOTERM_OFFER_SECONDS=8 start_app
key ctrl+shift+l 0.5; $XI type "Typed"; sleep 0.8; key Down 0.4; key Return 3.5
$XI type "$PASSWORD"; key Return 4.0
shot g40-offer-with-the-vault-locked
$XI click $((WX+850)) $((WY+612)); sleep 2.0
shot g41-save-asks-for-the-master-password
sleep 11
shot g42-countdown-did-not-run-while-the-dialog-is-open
$XI type "$MASTER"; key Return 6.0
shot g43-saved-after-unlock
check "G: the password was saved once the vault was unlocked" '[ -n "$(dbq "select owner from vault_secrets where owner=(select id from bookmarks where title=\"Typed\")")" ]'
check "G: with a binding to the destination it was saved for" '[ -n "$(dbq "select dest from secret_bindings where owner=(select id from bookmarks where title=\"Typed\")")" ]'
stop_app

# --- H: cancelling that unlock leaves the offer in place (and the countdown, when it runs out, removes it).
reseed
NEKOTERM_OFFER_SECONDS=8 start_app
key ctrl+shift+l 0.5; $XI type "Typed"; sleep 0.8; key Down 0.4; key Return 3.5
$XI type "$PASSWORD"; key Return 4.0
$XI click $((WX+850)) $((WY+612)); sleep 2.0
key Escape 1.5
shot h50-unlock-cancelled-offer-still-there
check "H: nothing was saved by a cancelled unlock" '[ -z "$(dbq "select owner from vault_secrets where owner=(select id from bookmarks where title=\"Typed\")")" ]'
stop_app

# --- I: lock the vault while "Save password" is still saving. The save finds the vault locked when it finally runs;
# the offer is gone by then (the lock withdrew it), so no Unlock dialog may open for it (it used to, and kept the keyboard).
# The database's write lock is held for 3.5 s to keep the save in the background long enough to lock in the middle.
reseed
docker exec "$BASTION_CONTAINER" sh -c "rm -f /home/*/i-ok" >/dev/null 2>&1
start_app
key ctrl+shift+p 0.8; $XI type "saved pass"; sleep 0.4; key Return 1.5
key Tab 0.3; key Return 1.2
$XI type "$MASTER"; key Return 5.0
key Escape 1.0
key ctrl+shift+l 0.5; $XI type "Typed"; sleep 0.8; key Down 0.4; key Return 3.5
$XI type "$PASSWORD"; key Return 4.0
shot i60-offer-bar-vault-unlocked
python3 -I - "$DATA/nekoterm.db" <<'PY' &
import sqlite3, sys, time
c = sqlite3.connect(sys.argv[1], isolation_level=None, timeout=0)
c.execute("BEGIN IMMEDIATE")
time.sleep(4.0)
c.execute("ROLLBACK")
PY
HOLD=$!
sleep 0.8
$XI click $((WX+850)) $((WY+612)); sleep 0.6
shot i61-saving-the-database-is-busy
key ctrl+shift+p 0.8; $XI type "lock the"; sleep 0.4; key Return 0.5
wait $HOLD; sleep 3.0
shot i62-after-the-lock-and-the-late-save-result
$XI type "touch i-ok"; key Return 1.5
check "I: no Unlock dialog opened for an offer that no longer exists (the next command reached the shell)" 'docker exec "$BASTION_CONTAINER" sh -c "ls /home/*/i-ok" >/dev/null 2>&1'
check "I: nothing was saved by the save that raced the lock" '[ -z "$(dbq "select owner from vault_secrets where owner=(select id from bookmarks where title=\"Typed\")")" ]'
stop_app

echo "secrets-offers e2e: $([ $FAIL = 0 ] && echo PASSED || echo FAILED); screenshots in $OUT"
exit $FAIL
